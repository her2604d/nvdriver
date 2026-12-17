//! Pascal voltage groups derived from the board VBIOS.
//!
//! The GP107 PMU uses the class 0x13 E32 device group at 0x1e4b50.
//! _nv000275rm reads the BIT P v2 device table and _nv051645rm calculates
//! each PWM period from the selected clock source. The PMU-facing record
//! has a different layout from the host object and the GV100 serializer.

use super::{pmu_pmgr::write_boardobjgrp_e32_header, rom_bit, rom_descriptors, rom_validate};
use crate::le;
use nv_rs_abi::NvStatus;

const CLASS_DEVICE: u8 = 0x13;
const CLASS_RAIL: u8 = 0x12;
const CLASS_POLICY: u8 = 0x14;
const RAIL_POINTER: usize = 0x68;
const DEVICE_POINTER: usize = 0x6c;
const POLICY_POINTER: usize = 0x70;
const DEVICES_OFFSET: usize = 0x10;
const DEVICE_BYTES: usize = 0x40;
pub const DEVICE_GROUP_BYTES: usize = DEVICES_OFFSET + 32 * DEVICE_BYTES;
pub const RAIL_GROUP_BYTES: usize = 0x20 + 32 * 0x50;
pub const POLICY_GROUP_BYTES: usize = 0x10 + 32 * 0x20;
pub const GROUP_BYTES: usize = DEVICE_GROUP_BYTES + RAIL_GROUP_BYTES + POLICY_GROUP_BYTES;

/// GP107 source 4 names PTHERM VID PWM channel zero.
pub const VID_PERIOD_REGISTER: u32 = 0x20340;
pub const VID_DUTY_REGISTER: u32 = 0x20344;
pub const VID_TRIGGER: u32 = 1 << 31;
const VID_COUNT: u32 = 0xfff;

pub struct ThermalVid {
    settle_us: u16,
    period: u32,
    min_uv: u32,
    max_uv: u32,
    base_uv: u32,
    scale_uv: u32,
}

impl ThermalVid {
    pub fn from_groups(groups: &[u8]) -> Result<Self, NvStatus> {
        if groups.len() != GROUP_BYTES || !le::idx::eq(&groups[..3], &[1, 0xff, CLASS_DEVICE]) {
            return Err(invalid());
        }
        let rail = DEVICE_GROUP_BYTES + 0x20;
        let start = DEVICES_OFFSET + usize::from(groups[rail + 0x10]) * DEVICE_BYTES;
        let row = groups
            .get(start..start + DEVICE_BYTES)
            .filter(|_| start < DEVICE_GROUP_BYTES)
            .ok_or_else(invalid)?;
        let read = |offset| {
            u32::from_le_bytes([
                row[offset],
                row[offset + 1],
                row[offset + 2],
                row[offset + 3],
            ])
        };
        if row[0] != 3 || read(0x28) != 4 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let period = read(0x1c);
        let min_uv = read(0xc);
        let max_uv = read(0x10);
        let base_uv = read(0x20);
        let scale_uv = read(0x24);
        if period == 0
            || period > VID_COUNT
            || min_uv == 0
            || min_uv > base_uv
            || base_uv > max_uv
            || scale_uv == 0
            || scale_uv > max_uv - base_uv
        {
            return Err(invalid());
        }
        Ok(Self {
            settle_us: u16::try_from(read(0x08)).map_err(|_| invalid())?,
            period,
            min_uv,
            max_uv,
            base_uv,
            scale_uv,
        })
    }

    /// Voltage Device Table 1.x settle_time_us for the selected PWM regulator.
    pub fn settle_us(&self) -> u32 {
        u32::from(self.settle_us)
    }

    pub fn expected_duty(&self, uv: u32) -> Result<u32, NvStatus> {
        let offset = uv.checked_sub(self.base_uv).ok_or_else(invalid)?;
        if !(self.min_uv..=self.max_uv).contains(&uv) || offset > self.scale_uv {
            return Err(invalid());
        }
        let scaled = u64::from(offset) * u64::from(self.period);
        let scale = u64::from(self.scale_uv);
        // _nv000275rm stores base + floor(duty * scale / period) for each positive-slope VID.
        // Invert that table and reject voltages between adjacent entries.
        let duty = scaled.div_ceil(scale) as u32;
        if self.voltage_at_duty(duty) != uv {
            return Err(invalid());
        }
        Ok(duty)
    }

    fn voltage_at_duty(&self, duty: u32) -> u32 {
        self.base_uv + (u64::from(duty) * u64::from(self.scale_uv) / u64::from(self.period)) as u32
    }

    /// Read the PWM command delivered to the regulator when its trigger
    /// has cleared. This is independent of the PMU's cached rail voltage.
    pub fn readback(&self, period: u32, duty: u32) -> Result<(u32, u32), NvStatus> {
        let bus_error = |word| word == u32::MAX || word & 0xfff0_0000 == 0xbad0_0000;
        if bus_error(period)
            || bus_error(duty)
            || period & VID_COUNT != self.period
            || duty & VID_TRIGGER != 0
            || duty & VID_COUNT > self.period
        {
            return Err(invalid());
        }
        let duty = duty & VID_COUNT;
        Ok((duty, self.voltage_at_duty(duty)))
    }
}

fn invalid() -> NvStatus {
    NvStatus::INVALID_ARGUMENT
}

pub(super) fn token_v2(rom: &[u8], bit: u32, id: rom_bit::BitTokenId) -> Result<&[u8], NvStatus> {
    let token = rom_bit::find_bit_token(rom, bit, id)?
        .filter(|token| token.data_version == 2)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let start = token.data_ptr as usize;
    rom.get(start..start.saturating_add(usize::from(token.data_size)))
        .ok_or_else(invalid)
}

pub(super) fn table_v10<'a>(
    rom: &'a [u8],
    power: &[u8],
    pointer: usize,
    min_header: usize,
    min_record: usize,
) -> Result<(&'a [u8], &'a [u8], usize), NvStatus> {
    let address = u32::from_le_bytes(
        power
            .get(pointer..pointer + 4)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?,
    ) as usize;
    let data = rom
        .get(address..)
        .filter(|_| address != 0)
        .ok_or_else(invalid)?;
    let &[0x10, header, stride, count, ..] = data else {
        return Err(NvStatus::NOT_SUPPORTED);
    };
    let (header, stride, count) = (usize::from(header), usize::from(stride), usize::from(count));
    if header < min_header || stride < min_record || count == 0 || count > 32 {
        return Err(invalid());
    }
    let end = header + stride * count;
    Ok((
        data.get(..header).ok_or_else(invalid)?,
        data.get(header..end).ok_or_else(invalid)?,
        stride,
    ))
}

fn le24(field: &[u8]) -> u32 {
    u32::from_le_bytes([field[0], field[1], field[2], 0])
}

fn word(row: &mut [u8], offset: usize, value: u32) {
    for (byte, source) in row[offset..offset + 4].iter_mut().zip(value.to_le_bytes()) {
        *byte = core::hint::black_box(source);
    }
}

fn e32_header(out: &mut [u8], class: u8, mask: u32) {
    let slots = (32 - mask.leading_zeros()) as u8;
    write_boardobjgrp_e32_header(out, class, slots, mask);
    out[1] = 0xff;
}

fn has_thermal_vid_pwm(rom: &[u8]) -> Result<bool, NvStatus> {
    let dcb = rom.get(0x36..0x38).ok_or_else(invalid)?;
    let dcb = usize::from(u16::from_le_bytes([dcb[0], dcb[1]]));
    let header = rom.get(dcb..dcb + 12).ok_or_else(invalid)?;
    if header[0] != 0x41
        || header[1] < 12
        || !le::idx::eq(&header[6..10], &[0xcb, 0xbd, 0xdc, 0x4e])
    {
        return Ok(false);
    }
    let gpio = usize::from(u16::from_le_bytes([header[10], header[11]]));
    let table = rom.get(gpio..).filter(|_| gpio != 0).ok_or_else(invalid)?;
    let &[0x41, header, count, 5, ..] = table else {
        return Ok(false);
    };
    let start = usize::from(header);
    let rows = table
        .get(start..start + 5 * usize::from(count))
        .ok_or_else(invalid)?;
    if header < 6 {
        return Ok(false);
    }
    // GP107 uses the GPIO fallback. _nv059995rm converts DCB tag 0x81
    // to the internal VID selector 0x78. Pin 0 with the PWM_1 mux is
    // the board wiring that selects the thermal VID PWM source.
    let mut vid = rows.as_chunks::<5>().0.iter().filter(|row| row[1] == 0x81);
    Ok(vid
        .next()
        .is_some_and(|row| row[0] & 0x7f == 0 && row[2] == 0x5d && row[3] & 0x80 != 0)
        && vid.next().is_none())
}

fn pwm_device(record: &[u8], row: &mut [u8]) -> Result<(), NvStatus> {
    // Logic rail, direct VID sources and positive PWM slopes. Other rail
    // types and external GPIO selection require their own board providers.
    if record[0] != 2 || record[1] != 0 || record[7] != 0xff || record[15] != 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let (source, source_hz) = match record[11] {
        0 => (4, 108_000_000u32),
        1 => (14, 27_000_000),
        2 => (16, 27_000_000),
        _ => return Err(NvStatus::NOT_SUPPORTED),
    };
    let requested_hz = le24(&record[4..7]);
    let period = source_hz
        .checked_div(requested_hz)
        // Source 4 is read back through the 12-bit thermal VID counter.
        .filter(|n| *n != 0 && (source != 4 || *n <= VID_COUNT))
        .ok_or_else(invalid)?;
    let delay = u32::from(u16::from_le_bytes([record[2], record[3]]));
    let min_uv = le24(&record[8..11]);
    let max_uv = le24(&record[12..15]);
    let base_uv = le24(&record[16..19]);
    let scale_uv = u32::from_le_bytes(record[20..24].try_into().map_err(|_| invalid())?);
    if min_uv == 0
        || min_uv > base_uv
        || base_uv > max_uv
        || scale_uv == 0
        || scale_uv > max_uv - base_uv
        || record[19] > 1
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let step_uv = scale_uv / period;
    if step_uv == 0 {
        return Err(invalid());
    }
    row[0] = 3;
    word(row, 0x08, delay);
    word(row, 0x0c, min_uv);
    word(row, 0x10, max_uv);
    word(row, 0x14, step_uv);
    word(row, 0x1c, period);
    word(row, 0x20, base_uv);
    word(row, 0x24, scale_uv);
    word(row, 0x28, source);
    row[0x2c] = 0xff;
    word(row, 0x30, u32::MAX);
    Ok(())
}

struct RailDevices {
    normal: u8,
    attached: u32,
}

fn serialize_devices(rom: &[u8], power: &[u8], out: &mut [u8]) -> Result<RailDevices, NvStatus> {
    let (_, records, stride) = table_v10(rom, power, DEVICE_POINTER, 4, 24)?;
    if stride != 24 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let mut mask = 0u32;
    let mut indices = [u8::MAX; 3];
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        let start = DEVICES_OFFSET + index * DEVICE_BYTES;
        pwm_device(record, &mut out[start..start + DEVICE_BYTES])?;
        let slot = &mut indices[usize::from(record[11])];
        if *slot != u8::MAX {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        *slot = index as u8;
        mask |= 1 << index;
    }
    let [normal, _, boot] = indices;
    if normal == u8::MAX {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    e32_header(out, CLASS_DEVICE, mask);
    Ok(RailDevices {
        normal,
        attached: mask & !1u32.checked_shl(u32::from(boot)).unwrap_or(0),
    })
}

fn programmable_clocks(rom: &[u8], bit: u32) -> Result<u32, NvStatus> {
    let token = token_v2(rom, bit, rom_bit::BitTokenId::Clock)?;
    let (_, records, stride) = table_v10(rom, token, 8, 7, 9)?;
    if stride != 9 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let mut mask = 0;
    for (index, record) in records.chunks_exact(stride).enumerate() {
        match record[0] {
            0 => {}
            1 | 2 => mask |= 1 << index,
            _ => return Err(NvStatus::NOT_SUPPORTED),
        }
    }
    if mask == 0 {
        Err(NvStatus::NOT_SUPPORTED)
    } else {
        Ok(mask)
    }
}

fn serialize_rail(
    rom: &[u8],
    power: &[u8],
    devices: RailDevices,
    clocks: u32,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let (header, record, stride) = table_v10(rom, power, RAIL_POINTER, 5, 11)?;
    if record.len() != 11 || stride != 11 || header[4] != 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    e32_header(out, CLASS_RAIL, 1);
    word(out, 0x10, 1);
    let row = &mut out[0x20..0x70];
    row[0] = 2;
    for (offset, selector) in [4, 5, 6, 9, 10].into_iter().enumerate() {
        let value = record[selector];
        row[6 + 2 * offset] = value;
        if value == u8::MAX {
            row[7 + 2 * offset] = u8::MAX;
        }
    }
    row[0x10] = devices.normal;
    row[0x11] = devices.normal;
    row[0x12] = u8::MAX;
    row[0x13] = u8::MAX;
    // The legacy PMU rail serializer retains the operation-2 device
    // association in the mask and leaves the two optional indices unset.
    word(row, 0x18, devices.attached);
    word(row, 0x1c, clocks);
    row[0x3d] = 1; // LOGIC
    word(row, 0x46, u32::MAX);
    Ok(())
}

fn serialize_policy(rom: &[u8], power: &[u8], out: &mut [u8]) -> Result<(), NvStatus> {
    let (header, record, stride) = table_v10(rom, power, POLICY_POINTER, 5, 9)?;
    // One single-rail policy for LOGIC. The PERF core policy selects slot 0.
    if record.len() != 9 || stride != 9 || header[4] != 0 || !le::idx::eq(&record[..2], &[1, 0]) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    e32_header(out, CLASS_POLICY, 1);
    out[0x10] = 1;
    Ok(())
}

/// Serialize the legacy device, rail and policy groups for a single LOGIC
/// rail with the GP107 thermal VID GPIO wiring.
pub fn serialize_groups(rom: &[u8], out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(invalid());
    }
    if !has_thermal_vid_pwm(rom)? {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let bit = rom_bit::locate(rom, 0).map_err(|_| invalid())?;
    if bit.status != NvStatus::OK {
        return Err(bit.status);
    }
    let power = token_v2(rom, bit.offset, rom_bit::BitTokenId::Perf)?;
    let clocks = programmable_clocks(rom, bit.offset)?;
    let zero = core::hint::black_box(0);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let (device, rest) = out.split_at_mut(DEVICE_GROUP_BYTES);
    let (rail, policy) = rest.split_at_mut(RAIL_GROUP_BYTES);
    let devices = serialize_devices(rom, power, device)?;
    serialize_rail(rom, power, devices, clocks, rail)?;
    serialize_policy(rom, power, policy)?;
    Ok(())
}

/// Assemble the runtime VBIOS image from a raw BAR0 PROM dump: image 0
/// followed by the first `0xe0` (NV data) extension image; a `0x03` UEFI
/// image in between is skipped. That pairing is the one stock `_nv059989rm`
/// computes in `rom_tail::security_size` (primary `0x00` vs `0xe0` entry),
/// and it is the layout the board VBIOS parser reads ([O] P106-090).
///
/// The image walk is the decoded stock CPU-image parser `_nv060125rm`
/// (NPDE override `_nv000307rm`) in `rom_descriptors::parse_owned_gv100`,
/// borrowed in place the way `gr_bringup.rs` uses it so moving the descriptor
/// list cannot emit a copy routine. The per-image checksum is therefore
/// stock's (over the PCIR `blocks * 512` length), together with the NPDE
/// `next_blocks`/`last` override and the `0x70` ISBN extension check. This
/// function only adds the image-0 vendor/code check, the bound PCI device ID
/// match on the PCIR header and the `0xe0` pairing.
pub fn assemble_prom_image(prom: &[u8], out: &mut [u8], device: u16) -> Result<usize, NvStatus> {
    // Same 7-image storage bound as `gr_bringup.rs`'s `MAX_IMAGES`; this is
    // also the walk's capacity limit (a PROM with more images fails with
    // `Capacity`), and larger `Descriptors<N>` values make the array
    // init/return lower to memset/memcpy, which the kernel module gate forbids.
    const MAX_IMAGES: usize = 7;
    // Borrowed where the parser returned it: moving the list would call the
    // compiler's copy routine (AGENTS.md section 4 kernel-object constraint).
    let parsed = rom_descriptors::parse_owned_gv100::<MAX_IMAGES>(prom);
    let Ok(list) = &parsed else {
        return Err(invalid());
    };
    let entries = list.entries();
    let Some(image0) = entries.first() else {
        return Err(invalid());
    };
    let base = list.image_base;
    let base_usize = base as usize;
    let image0_size = image0.bytes as usize;
    let image0_end = base_usize.checked_add(image0_size).ok_or_else(invalid)?;
    let header = base
        .checked_add(u32::from(
            rom_validate::word(prom, base.checked_add(0x18).ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
        ))
        .ok_or_else(invalid)?;
    // The identity header must lie inside the primary image copied below, the
    // way the merge-base ROM path rejects a header outside the legacy image.
    let header_usize = header as usize;
    let header_end = header_usize.checked_add(0x18).ok_or_else(invalid)?;
    if header_usize < base_usize || header_end > image0_end {
        return Err(invalid());
    }
    let vendor = rom_validate::word(prom, header.checked_add(4).ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let pci_device = rom_validate::word(prom, header.checked_add(6).ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    if vendor != 0x10de || pci_device != device || image0.code_type != 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let tail_start = match entries.iter().skip(1).find(|entry| entry.code_type == 0xe0) {
        Some(entry) => Some(
            base.checked_add(entry.relative_offset)
                .ok_or_else(invalid)? as usize,
        ),
        None => None,
    };
    let last = entries.last().ok_or_else(invalid)?;
    let total_end = base
        .checked_add(last.relative_offset)
        .and_then(|start| start.checked_add(last.bytes))
        .ok_or_else(invalid)? as usize;
    let tail_len = tail_start.map_or(0, |addr| total_end.saturating_sub(addr));
    let total = image0_size.checked_add(tail_len).ok_or_else(invalid)?;
    if total > out.len() {
        return Err(NvStatus::INSUFFICIENT_RESOURCES);
    }
    le::idx::copy(
        &mut out[..image0_size],
        prom.get(base_usize..image0_end).ok_or_else(invalid)?,
    );
    if let Some(addr) = tail_start {
        le::idx::copy(
            &mut out[image0_size..total],
            prom.get(addr..total_end).ok_or_else(invalid)?,
        );
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn thermal_vid_accepts_only_voltages_in_the_pwm_table() {
        for scale_uv in [1_000_000u32, 1_000_001, 1_000_119] {
            let vid = ThermalVid {
                settle_us: 0,
                period: 160,
                min_uv: 300_000,
                max_uv: 300_000 + scale_uv,
                base_uv: 300_000,
                scale_uv,
            };
            for duty in 0..=vid.period {
                let uv = vid.base_uv + duty * scale_uv / vid.period;
                assert_eq!(vid.readback(vid.period, duty), Ok((duty, uv)));
                assert_eq!(vid.expected_duty(uv), Ok(duty));
                assert_eq!(vid.expected_duty(uv + 1), Err(invalid()));
            }
        }
    }

    #[test]
    fn thermal_vid_pwm_period_must_fit_its_register() {
        let mut record = [0u8; 24];
        let mut row = [0; DEVICE_BYTES];
        record[0] = 2;
        record[7] = 0xff;
        record[8..11].copy_from_slice(&300_000u32.to_le_bytes()[..3]);
        record[12..15].copy_from_slice(&1_300_000u32.to_le_bytes()[..3]);
        record[16..19].copy_from_slice(&300_000u32.to_le_bytes()[..3]);
        record[20..24].copy_from_slice(&1_000_000u32.to_le_bytes());
        for (frequency, expected) in [(26_368u32, Ok(())), (26_367, Err(invalid()))] {
            record[4..7].copy_from_slice(&frequency.to_le_bytes()[..3]);
            assert_eq!(pwm_device(&record, &mut row), expected);
        }
        assert_eq!(
            u32::from_le_bytes(row[0x1c..0x20].try_into().unwrap()),
            VID_COUNT
        );
    }

    #[test]
    #[ignore = "requires the GP107 board ROM and a PMU capture from NVIDIA's driver"]
    fn gp107_vbios_groups_match_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let dir = std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let mut output = [0u8; GROUP_BYTES];
        assert_eq!(serialize_groups(&rom, &mut output), Ok(()));
        let vid = ThermalVid::from_groups(&output).unwrap();
        assert_eq!(vid.settle_us(), 128);
        for (uv, duty) in [(668_750, 59), (706_250, 65), (743_750, 71)] {
            assert_eq!(vid.expected_duty(uv), Ok(duty));
            assert_eq!(vid.readback(160, duty), Ok((duty, uv)));
        }
        assert_eq!(vid.readback(160, VID_TRIGGER | 65), Err(invalid()));
        assert_eq!(vid.readback(0xbadf_1100, 0xbadf_1100), Err(invalid()));
        let (devices, rest) = output.split_at(DEVICE_GROUP_BYTES);
        let (rail, policy) = rest.split_at(RAIL_GROUP_BYTES);
        for (name, output) in [
            ("group_0e_13_1e4b50.bin", devices),
            ("group_0e_12_1e5770.bin", rail),
            ("group_0e_14_1e5360.bin", policy),
        ] {
            let capture = std::fs::read(dir.join(name)).unwrap();
            assert_eq!(output.len(), capture.len());
            for (offset, (actual, stock)) in output.iter().zip(capture).enumerate() {
                assert_eq!(*actual, stock, "{name} at {offset:#x}");
            }
        }
    }

    fn fix_checksum(image: &mut [u8]) {
        let sum = image.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte));
        let last = image.len() - 1;
        image[last] = image[last].wrapping_sub(sum);
    }

    fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn assemble_prom_image_skips_uefi_and_appends_nv_data() {
        let mut prom = std::vec![0u8; 4 * 512];
        // Image 0: PCI legacy image, NPDE next_blocks=1, last stays 0.
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        put_u16(&mut prom, 0x18, 0x20);
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0x09, 0x1c]);
        put_u16(&mut prom, 0x2a, 0x18);
        put_u16(&mut prom, 0x30, 1);
        prom[0x40..0x44].copy_from_slice(b"NPDE");
        put_u16(&mut prom, 0x44, 0x100);
        put_u16(&mut prom, 0x46, 0x0b);
        put_u16(&mut prom, 0x48, 1);
        prom[0x100] = 0xaa;
        fix_checksum(&mut prom[..512]);

        let i1 = 512;
        prom[i1..i1 + 2].copy_from_slice(&0xaa55u16.to_le_bytes());
        put_u16(&mut prom, i1 + 0x18, 0x20);
        prom[i1 + 0x20..i1 + 0x24].copy_from_slice(b"PCIR");
        put_u16(&mut prom, i1 + 0x2a, 0x18);
        put_u16(&mut prom, i1 + 0x30, 1);
        prom[i1 + 0x34] = 0x03;
        prom[i1 + 0x35] = 0x80;
        prom[i1 + 0x40..i1 + 0x44].copy_from_slice(b"NPDE");
        put_u16(&mut prom, i1 + 0x44, 0x100);
        put_u16(&mut prom, i1 + 0x46, 0x0b);
        put_u16(&mut prom, i1 + 0x48, 1);
        prom[i1 + 0x100] = 0xbb;

        let i2 = 1024;
        prom[i2..i2 + 2].copy_from_slice(&0x4e56u16.to_le_bytes());
        put_u16(&mut prom, i2 + 0x18, 0x20);
        prom[i2 + 0x20..i2 + 0x24].copy_from_slice(b"NPDS");
        put_u16(&mut prom, i2 + 0x2a, 0x18);
        put_u16(&mut prom, i2 + 0x30, 1);
        prom[i2 + 0x34] = 0xe0;
        prom[i2 + 0x40..i2 + 0x44].copy_from_slice(b"NPDE");
        put_u16(&mut prom, i2 + 0x44, 0x100);
        put_u16(&mut prom, i2 + 0x46, 0x0b);
        put_u16(&mut prom, i2 + 0x48, 1);
        prom[i2 + 0x100] = 0xcc;
        fix_checksum(&mut prom[i2..i2 + 512]);

        let i3 = 1536;
        prom[i3..i3 + 2].copy_from_slice(&0x4e56u16.to_le_bytes());
        put_u16(&mut prom, i3 + 0x18, 0x20);
        prom[i3 + 0x20..i3 + 0x24].copy_from_slice(b"NPDS");
        put_u16(&mut prom, i3 + 0x2a, 0x18);
        put_u16(&mut prom, i3 + 0x30, 1);
        prom[i3 + 0x34] = 0x70;
        prom[i3 + 0x35] = 0x80;
        prom[i3 + 0x38..i3 + 0x3c].copy_from_slice(b"ISBN");
        prom[i3 + 0x100] = 0xdd;
        fix_checksum(&mut prom[i3..i3 + 512]);

        let mut out = std::vec![0u8; 4 * 512];
        assert_eq!(assemble_prom_image(&prom, &mut out, 0x1c09), Ok(3 * 512));
        assert_eq!(out[0x100], 0xaa);
        assert_eq!(out[512 + 0x100], 0xcc);
        assert_eq!(out[1024 + 0x100], 0xdd);
    }

    #[test]
    fn assemble_prom_image_single_image_and_rejects_non_nvidia() {
        let mut prom = std::vec![0u8; 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        put_u16(&mut prom, 0x18, 0x20);
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0xba, 0x1c]);
        put_u16(&mut prom, 0x2a, 0x18);
        put_u16(&mut prom, 0x30, 1);
        prom[0x35] = 0x80;
        prom[0x80] = 0x5a;
        fix_checksum(&mut prom);

        let mut out = std::vec![0u8; 512];
        assert_eq!(assemble_prom_image(&prom, &mut out, 0x1cba), Ok(512));
        assert_eq!(out[0x80], 0x5a);
        prom[0x24..0x26].copy_from_slice(&[0x02, 0x10]);
        fix_checksum(&mut prom);
        assert_eq!(
            assemble_prom_image(&prom, &mut out, 0x1cba),
            Err(NvStatus::NOT_SUPPORTED)
        );
    }

    #[test]
    fn assemble_prom_image_rejects_other_device() {
        let mut prom = std::vec![0u8; 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        put_u16(&mut prom, 0x18, 0x20);
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0xba, 0x1c]);
        put_u16(&mut prom, 0x2a, 0x18);
        put_u16(&mut prom, 0x30, 1);
        prom[0x35] = 0x80;
        prom[0x80] = 0x5a;
        fix_checksum(&mut prom);
        let mut out = std::vec![0u8; 512];
        assert_eq!(
            assemble_prom_image(&prom, &mut out, 0x1c09),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(assemble_prom_image(&prom, &mut out, 0x1cba), Ok(512));
    }

    #[test]
    fn assemble_prom_image_rejects_header_outside_primary_image() {
        let mut prom = std::vec![0u8; 2048];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        // PCIR header at 0x420, beyond the 512-byte image 0 declared below.
        put_u16(&mut prom, 0x18, 0x420);
        prom[0x420..0x424].copy_from_slice(b"PCIR");
        prom[0x424..0x428].copy_from_slice(&[0xde, 0x10, 0x09, 0x1c]);
        put_u16(&mut prom, 0x42a, 0x18);
        put_u16(&mut prom, 0x430, 1);
        put_u16(&mut prom, 0x30, 1);
        prom[0x35] = 0x80;
        fix_checksum(&mut prom[..512]);
        let mut out = std::vec![0u8; 512];
        assert_eq!(assemble_prom_image(&prom, &mut out, 0x1c09), Err(invalid()));
    }

    #[test]
    fn assemble_prom_image_rejects_bad_image_checksum() {
        let mut prom = std::vec![0u8; 512];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        put_u16(&mut prom, 0x18, 0x20);
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0x09, 0x1c]);
        put_u16(&mut prom, 0x2a, 0x18);
        put_u16(&mut prom, 0x30, 1);
        prom[0x35] = 0x80;
        prom[0x80] = 0x5a;
        fix_checksum(&mut prom);
        prom[0x80] ^= 0x01;
        let mut out = std::vec![0u8; 512];
        assert_eq!(assemble_prom_image(&prom, &mut out, 0x1c09), Err(invalid()));
    }

    #[test]
    fn assemble_prom_image_checksums_over_pcir_length() {
        // PCIR blocks=2 (1024 bytes) but NPDE next_blocks=1 (512): stock
        // _nv060125rm checksums the image over the PCIR length, so a valid
        // PCIR-length checksum must be accepted and the descriptor advance
        // must still follow NPDE next_blocks.
        let mut prom = std::vec![0u8; 1024];
        prom[0..2].copy_from_slice(&0xaa55u16.to_le_bytes());
        put_u16(&mut prom, 0x18, 0x20);
        prom[0x20..0x24].copy_from_slice(b"PCIR");
        prom[0x24..0x28].copy_from_slice(&[0xde, 0x10, 0x09, 0x1c]);
        put_u16(&mut prom, 0x2a, 0x18);
        put_u16(&mut prom, 0x30, 2);
        prom[0x40..0x44].copy_from_slice(b"NPDE");
        put_u16(&mut prom, 0x44, 0x100);
        put_u16(&mut prom, 0x46, 0x0b);
        put_u16(&mut prom, 0x48, 1);
        prom[0x4a] = 0x80;
        prom[0x80] = 0x5a;
        fix_checksum(&mut prom);

        let mut out = std::vec![0u8; 1024];
        assert_eq!(assemble_prom_image(&prom, &mut out, 0x1c09), Ok(512));
        assert_eq!(out[0x80], 0x5a);
    }
}
