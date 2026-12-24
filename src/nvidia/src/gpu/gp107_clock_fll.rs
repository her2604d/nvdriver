//! GP107 PMU frequency-locked loop descriptors from BIT C v2.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use nv_rs_abi::NvStatus;

/// GPC clock controllers on the GP102 board path: six on GP102, the first four on GP104 (four
/// GPCs; `PMC_BOOT_0` architecture/implementation `0x134`).
pub const fn gpc_fll_count(boot0: u32) -> usize {
    if (boot0 >> 20) & 0x1ff == 0x134 {
        4
    } else {
        6
    }
}

/// FLL request readback has confirmed every GPC controller the chip has (GP104 skips the rows
/// its VBIOS table does not list, so it must still end with all four read).
pub const fn gpc_readback_complete(boot0: u32, gpc_controllers_read: usize) -> bool {
    gpc_controllers_read == gpc_fll_count(boot0)
}

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;
// GP107 _nv020616rm initializes a 450 mV LUT and uses the chip's 10 mV step.
pub const LUT_MIN_UV: u32 = 450_000;
pub const LUT_STEP_UV: u32 = 10_000;
pub const LUT_POINTS: u8 = (800_000 / LUT_STEP_UV) as u8;
const MAX_COEFFICIENT: u16 = 0x1ff;
pub const FLL_LOCK_ENABLED: u32 = 0x0001_0001;

// Inactive baselines match verbatim; active ones allow DEVINIT->PMU mode/flag shifts if ndiv and mode (1|3) stay valid.
pub fn fll_request_matches(expected: u32, actual: u32) -> bool {
    if expected == actual {
        return true;
    }
    let expected_ndiv = (expected >> 4) & 0x1ff;
    let actual_ndiv = (actual >> 4) & 0x1ff;
    let expected_mode = (expected >> 2) & 3;
    let actual_mode = (actual >> 2) & 3;
    expected_ndiv != 0
        && actual_ndiv == expected_ndiv
        && matches!(expected_mode, 1 | 3)
        && matches!(actual_mode, 1 | 3)
}

pub fn clock_state_matches(
    expected: &[u32; 18],
    observed: &[u32; 18],
    gp102: bool,
    gp106: bool,
) -> bool {
    if observed[0] != expected[0] || observed[1] != expected[1] {
        return false;
    }
    let required = if gp102 { 1 } else { FLL_LOCK_ENABLED };
    let pairs = if gp102 {
        8
    } else if gp106 {
        3
    } else {
        4
    };
    for index in 0..pairs {
        let ctrl_index = 2 + index * 2;
        let expected_ctrl = expected[ctrl_index];
        let actual_ctrl = observed[ctrl_index];
        if actual_ctrl != expected_ctrl {
            return false;
        }
        let expected_req = expected[ctrl_index + 1];
        let actual_req = observed[ctrl_index + 1];
        if expected_ctrl & required == required {
            if !fll_request_matches(expected_req, actual_req) {
                return false;
            }
        } else if actual_req != expected_req {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct FllScale {
    reference_mhz: u32,
    divisor: u32,
}

impl FllScale {
    pub fn coefficient_mhz(self, coefficient: u16) -> u32 {
        (u64::from(coefficient) * u64::from(self.reference_mhz) / u64::from(self.divisor)) as u32
    }

    /// Largest FLL output that does not exceed the requested whole MHz.
    pub fn round_down(self, target_mhz: u16) -> u32 {
        let divisor = u64::from(self.divisor);
        let reference = u64::from(self.reference_mhz);
        let limit = (u64::from(target_mhz) + 1) * divisor;
        // Truncating the quotient permits any numerator strictly below limit.
        let coefficient = ((limit - 1) / reference).min(u64::from(MAX_COEFFICIENT));
        self.coefficient_mhz(coefficient as u16)
    }
}

/// Decode a raw NAFLL request/status word (`+0x58`) into 1x clock kHz.
/// GP10x (`boot0_arch == 0x130 && boot0_impl != 0`) uses 405 MHz / 16 (2x)
/// -> 405 MHz / 32 per ndiv step (live GP102/GP107 VBIOS FLL tables;
/// `nvgpu@1ae0167 bios.h:96-114`); GP100/GV100 retain 7.5 MHz per step.
pub fn decode_nafll_khz(boot0: u32, raw_reg: u32) -> Option<u32> {
    if (raw_reg >> 20) == 0xbad || raw_reg == u32::MAX {
        return None;
    }
    let ndiv = (raw_reg >> 4) & 0x1ff;
    let boot_id = super::chip_arch::BootId::decode(boot0, 0);
    let gp10x = boot_id.boot0_arch == 0x130 && boot_id.boot0_impl != 0x0;
    // GP10x P8 can sit below the 40-step GP100 floor: P106-090 stock idle P8
    // reads 0x3020_00bd (ndiv 11 -> 139 218 kHz).
    if ndiv == 0 || ndiv > 300 || (!gp10x && ndiv < 40) {
        return None;
    }
    if gp10x {
        Some((ndiv * 405_000) / 32)
    } else {
        Some(ndiv * 7_500)
    }
}

pub fn frequency_scale(
    group: &[u8],
    domain: u32,
    controller: Option<u8>,
) -> Result<FllScale, NvStatus> {
    if group.len() != GROUP_BYTES || group[..3] != [1, 1, 4] {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut scale = None;
    for row in group[HEADER_BYTES..].as_chunks::<RECORD_BYTES>().0 {
        let mask = u32::from_le_bytes([row[0x10], row[0x11], row[0x12], row[0x13]]);
        if row[0] != 1 || mask != domain || controller.is_some_and(|id| row[4] != id) {
            continue;
        }
        // Falcon 0x216d7 populates the operands read by the FLL frequency
        // converters at 0x23811 and 0x238bb.
        let reference_mhz = u32::from(u16::from_le_bytes([row[0xa], row[0xb]]));
        let divisor = u32::from(row[5]) * u32::from(u16::from_le_bytes([row[0xc], row[0xd]]));
        if reference_mhz == 0 || divisor == 0 || row[0x25] != 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let value = FllScale {
            reference_mhz,
            divisor,
        };
        if scale.is_some_and(|other| other != value) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        scale = Some(value);
    }
    scale.ok_or(NvStatus::NOT_SUPPORTED)
}

fn write(out: &mut [u8], offset: usize, bytes: &[u8]) {
    for (target, source) in out[offset..offset + bytes.len()].iter_mut().zip(bytes) {
        *target = core::hint::black_box(*source);
    }
}

/// Serialize the Pascal FLL controller table. Two GPCs share their
/// LUT through the first matching controller in the domain.
pub fn serialize_group(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_inner(rom, domains, out, None)
}

/// P106-090 (GP106, 5 SM) exposes a single GPC FLL controller, and which one it is
/// depends on the part: some cards read controller 3, others controller 4. The VBIOS
/// table still lists both; drop the row of the absent controller (`controller` is the
/// one probed on this card) and re-master the remaining controllers so the PMU group
/// matches the silicon.
pub fn serialize_group_gp106(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
    controller: u8,
) -> Result<(), NvStatus> {
    serialize_group_inner(rom, domains, out, Some(controller))
}

fn serialize_group_inner(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
    single_gpc: Option<u8>,
) -> Result<(), NvStatus> {
    if out.len() != GROUP_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let bit = rom_bit::locate(rom, 0).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    if bit.status != NvStatus::OK {
        return Err(bit.status);
    }
    let clock = gp107_voltage::token_v2(rom, bit.offset, rom_bit::BitTokenId::Clock)?;
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x10, 6, 15)?;
    if header.len() != 6 || stride != 15 || header[4..6] != [0, 0] {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let zero = core::hint::black_box(0);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let mut mask = 0u32;
    let mut masters = 0u32;
    let mut dvco_1x = 0u32;
    let mut controller_ids = 0u32;
    let mut domain_master = [u8::MAX; 32];
    let mut broadcast = [0u32; 32];
    let mut next_index = 0usize;
    for record in records.chunks_exact(stride) {
        if record[0] == 0 {
            continue;
        }
        // _nv000238rm reads entry bytes 7..9 as a u16 fll_params and uses
        // only MDIV (bits 0..4) and SKIP_PLDIV_BELOW_DVCO_MIN (bit 5).
        let fll_params = u16::from_le_bytes([record[7], record[8]]);
        let mdiv = (fll_params & 0x1f) as u8;
        let skip_pldiv_below_dvco_min = ((fll_params >> 5) & 1) as u8;
        if record[0] != 1
            || record[5] == u8::MAX
            || record[6] == u8::MAX
            || mdiv == 0
            || record[11..13] == [0, 0]
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain_index = record[1] & 0x1f;
        // These are the GP107 GPC2CLK, XBAR2CLK and SYS2CLK FLLs.
        if !matches!(domain_index, 0 | 1 | 3) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        // Only the GPC domain (index 0) has the single-GPC controller choice; the
        // XBAR (controller 2) and SYS (controller 0) rows always stay.
        if single_gpc.is_some_and(|controller| domain_index == 0 && record[2] != controller) {
            continue;
        }
        let index = next_index;
        next_index += 1;
        let domain = domains
            .domains()
            .find(|d| d.index == domain_index)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let id_bit = 1u32
            .checked_shl(u32::from(record[2]))
            .filter(|id| controller_ids & id == 0)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        controller_ids |= id_bit;
        let bit = 1 << index;
        mask |= bit;
        let master = &mut domain_master[usize::from(domain_index)];
        if *master == u8::MAX {
            *master = index as u8;
            masters |= bit;
        }
        broadcast[usize::from(*master)] |= bit;

        let base = HEADER_BYTES + index * RECORD_BYTES;
        let row = &mut out[base..base + RECORD_BYTES];
        row[0] = 1;
        row[4] = record[2];
        row[5] = mdiv;
        row[6] = record[5];
        row[7] = record[6];
        write(row, 0xa, &record[11..13]);
        row[0xc] = 1;
        write(row, 0x10, &domain.api_mask.to_le_bytes());
        row[0x14] = record[3] & 3;
        row[0x16] = (record[3] >> 2) & 0xf;
        row[0x1c] = 1; // Fixed-frequency regime until firmware activation.
        write(row, 0x1e, &record[13..15]);
        row[0x20] = record[9];
        row[0x22] = record[10];
        row[0x23] = skip_pldiv_below_dvco_min;
        row[0x24] = 1;
        dvco_1x |= u32::from(row[0x23]) << index;
    }
    if mask == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    for (index, attached) in broadcast.into_iter().enumerate() {
        if attached != 0 {
            write(
                out,
                HEADER_BYTES + index * RECORD_BYTES + 0x28,
                &attached.to_le_bytes(),
            );
        }
    }
    write_boardobjgrp_e32_header(out, 4, (32 - mask.leading_zeros()) as u8, mask);
    out[1] = 1;
    write(out, 0xc, &masters.to_le_bytes());
    write(out, 0x10, &LUT_STEP_UV.to_le_bytes());
    write(out, 0x14, &LUT_MIN_UV.to_le_bytes());
    out[0x18] = LUT_POINTS;
    write(out, 0x1c, &mask.to_le_bytes());
    write(out, 0x20, &dvco_1x.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn gp104_has_four_gpc_controllers_and_gp102_six() {
        // PMC_BOOT_0 of a GTX 1070 Ti (GP104, impl 0x134) and a GTX 1080 Ti (GP102, 0x132).
        assert_eq!(super::gpc_fll_count(0x1340_00a1), 4);
        assert_eq!(super::gpc_fll_count(0x1320_00a1), 6);
    }

    #[test]
    fn gp104_readback_needs_all_four_gpc_controllers() {
        assert!(super::gpc_readback_complete(0x1340_00a1, 4));
        assert!(!super::gpc_readback_complete(0x1340_00a1, 3));
        assert!(!super::gpc_readback_complete(0x1340_00a1, 1));
    }

    extern crate std;

    use super::*;

    #[test]
    fn fll_round_down_respects_the_frequency_grid() {
        let scale = FllScale {
            reference_mhz: 405,
            divisor: 16,
        };
        assert_eq!(scale.round_down(6), 0);
        assert_eq!(scale.round_down(25), 25);
        assert_eq!(scale.round_down(50), 50);

        let scale = FllScale {
            reference_mhz: 20,
            divisor: 30,
        };
        // The first excluded coefficient (9) gives 6 MHz.
        assert_eq!(scale.round_down(5), 5);
    }

    #[test]
    fn fll_round_down_stays_within_the_readback_field() {
        let scale = FllScale {
            reference_mhz: 20,
            divisor: 10,
        };
        assert_eq!(scale.round_down(1020), 1020);
        assert_eq!(scale.round_down(1022), 1022);
        assert_eq!(scale.round_down(1024), 1022);
        assert_eq!(scale.round_down(u16::MAX), 1022);
    }

    fn make_fll_rom(headers: [u8; 6], entries: &[[u8; 15]]) -> std::vec::Vec<u8> {
        let mut rom = std::vec![0u8; 0x600];
        let bit = 0x20usize;
        let hdr = &mut rom[bit..bit + 12];
        hdr.copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0]);
        hdr[11] = 0u8.wrapping_sub(hdr.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
        rom[bit + 12..bit + 18].copy_from_slice(&[b'C', 2, 0x14, 0, 0x50, 0]);
        rom[0x58..0x5c].copy_from_slice(&0x80u32.to_le_bytes());
        rom[0x60..0x64].copy_from_slice(&0x120u32.to_le_bytes());

        rom[0x80..0x87].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        for (record, (usage, first, last, master)) in
            rom[0x87..0xd8].as_chunks_mut::<9>().0.iter_mut().zip([
                (1u8, 0u8, 0u8, 0u8),
                (2, 1, 1, 0),
                (1, 3, 3, 0),
                (2, 2, 2, 0),
                (2, 4, 4, 7),
                (0, 0, 0, 0),
                (0, 0, 0, 0),
                (1, 5, 5, 0),
                (2, 4, 4, 2),
            ])
        {
            record[0] = usage;
            record[1] = first;
            record[2] = last;
            record[3] = master;
        }

        rom[0x120..0x126].copy_from_slice(&headers);
        for (idx, entry) in entries.iter().enumerate() {
            let off = 0x126 + idx * 15;
            rom[off..off + 15].copy_from_slice(entry);
        }
        rom
    }

    fn fll_entry(fll_params: [u8; 2]) -> [u8; 15] {
        [
            0x01,
            0x00,
            0x03,
            0x29,
            0x00,
            0x00,
            0x04,
            fll_params[0],
            fll_params[1],
            0x07,
            0x00,
            0x95,
            0x01,
            0x2a,
            0x03,
        ]
    }

    #[test]
    fn fll_params_high_byte_is_reserved_and_does_not_change_the_payload() {
        let header = [0x10, 0x06, 0x0f, 0x01, 0x00, 0x00];
        let zero_high = make_fll_rom(header, &[fll_entry([0xf0, 0x00])]);
        let ff_high = make_fll_rom(header, &[fll_entry([0xf0, 0xff])]);
        let domains = ClockDomains::from_rom(&ff_high).unwrap();
        let mut expected = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&zero_high, &domains, &mut expected), Ok(()));
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&ff_high, &domains, &mut actual), Ok(()));
        assert_eq!(actual, expected);

        let row = &actual[HEADER_BYTES..HEADER_BYTES + RECORD_BYTES];
        assert_eq!(row[0], 1);
        assert_eq!(row[4], 3);
        assert_eq!(row[5], 0x10);
        assert_eq!(row[6], 0);
        assert_eq!(row[7], 4);
        assert_eq!(&row[0x0a..0x0c], &[0x95, 0x01]);
        assert_eq!(
            u32::from_le_bytes([row[0x10], row[0x11], row[0x12], row[0x13]]),
            0x1000
        );
        assert_eq!(row[0x14], 1);
        assert_eq!(row[0x16], 10);
        assert_eq!(&row[0x1e..0x20], &[0x2a, 0x03]);
        assert_eq!(row[0x20], 7);
        assert_eq!(row[0x22], 0);
        assert_eq!(row[0x23], 1);
        assert_eq!(row[0x24], 1);
        assert_eq!(
            u32::from_le_bytes([actual[0x20], actual[0x21], actual[0x22], actual[0x23]]),
            1
        );
    }

    #[test]
    fn gp106_single_gpc_controller_choice_keeps_xbar_and_sys_rows() {
        // GPC controller 3, GPC controller 4, XBAR (domain 1, controller 2) and
        // SYS (domain 3, controller 0). Only the GPC row follows the single-GPC choice.
        let header = [0x10, 0x06, 0x0f, 0x04, 0x00, 0x00];
        let gpc3 = fll_entry([0xf0, 0x00]);
        let mut gpc4 = fll_entry([0xf0, 0x00]);
        gpc4[2] = 4;
        let mut xbar = fll_entry([0xf0, 0x00]);
        xbar[1] = 1;
        xbar[2] = 2;
        let mut sys = fll_entry([0xf0, 0x00]);
        sys[1] = 3;
        sys[2] = 0;
        let rom = make_fll_rom(header, &[gpc3, gpc4, xbar, sys]);
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let ids = |out: &[u8; GROUP_BYTES]| -> std::vec::Vec<u8> {
            (0..4)
                .map(|slot| {
                    let row = &out[HEADER_BYTES + slot * RECORD_BYTES..];
                    if row[0] == 1 {
                        row[4]
                    } else {
                        0
                    }
                })
                .collect()
        };
        let mut with4 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group_gp106(&rom, &domains, &mut with4, 4), Ok(()));
        assert_eq!(ids(&with4), std::vec![4, 2, 0, 0]);
        let mut with3 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group_gp106(&rom, &domains, &mut with3, 3), Ok(()));
        assert_eq!(ids(&with3), std::vec![3, 2, 0, 0]);
    }

    #[test]
    fn fll_params_zero_mdiv_is_rejected_with_any_high_byte() {
        let header = [0x10, 0x06, 0x0f, 0x01, 0x00, 0x00];
        for high in [0x00, 0xff] {
            let rom = make_fll_rom(header, &[fll_entry([0xe0, high])]);
            let domains = ClockDomains::from_rom(&rom).unwrap();
            let mut out = [0u8; GROUP_BYTES];
            assert_eq!(
                serialize_group(&rom, &domains, &mut out),
                Err(NvStatus::NOT_SUPPORTED)
            );
        }
    }

    #[test]
    #[ignore = "requires the board ROM and the NVIDIA FLL group"]
    fn gp107_fll_group_matches_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let stock = std::fs::read(captures.join("group_0d_04_07ebc0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut actual), Ok(()));
        assert_eq!(actual.len(), stock.len());
        for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
            assert_eq!(actual, stock, "FLL at {offset:#x}");
        }
        for (mask, id, coefficient, mhz) in [
            (0x1000, 3, 96, 2430),
            (0x1000, 4, 96, 2430),
            (0x4000, 2, 94, 2379),
            (0x8000, 0, 86, 2176),
        ] {
            let scale = frequency_scale(&actual, mask, Some(id)).unwrap();
            assert_eq!(scale.coefficient_mhz(coefficient), mhz);
        }
    }

    #[test]
    fn decode_nafll_khz_scales_gp10x_and_preserves_gp100_gv100() {
        let gp102_boot0 = 0x1320_00a1;
        let gp107_boot0 = 0x1370_00a1;
        let gp100_boot0 = 0x1300_00a1;
        let gv100_boot0 = 0x1400_00a1;

        assert_eq!(decode_nafll_khz(gp102_boot0, 48 << 4), Some(607_500));
        assert_eq!(decode_nafll_khz(gp102_boot0, 118 << 4), Some(1_493_437));
        assert_eq!(decode_nafll_khz(gp102_boot0, 125 << 4), Some(1_582_031));
        assert_eq!(decode_nafll_khz(gp107_boot0, 96 << 4), Some(1_215_000));
        assert_eq!(decode_nafll_khz(gp100_boot0, 100 << 4), Some(750_000));
        assert_eq!(decode_nafll_khz(gv100_boot0, 100 << 4), Some(750_000));

        assert_eq!(decode_nafll_khz(gp102_boot0, 39 << 4), Some(493_593));
        assert_eq!(decode_nafll_khz(gp102_boot0, 11 << 4), Some(139_218));
        assert_eq!(decode_nafll_khz(gp102_boot0, 301 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 0xbadf_1100), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, u32::MAX), None);
        assert_eq!(decode_nafll_khz(gp100_boot0, 39 << 4), None);
    }

    #[test]
    fn fll_request_matches_devinit_to_pmu_restore_and_rejects_drift() {
        // Observed GP102 DEVINIT -> first PMU restore (ndiv=0x30, mode 3 -> 1, bit 29 1 -> 0, bit 0 0 -> 1).
        assert!(fll_request_matches(0x3020_030c, 0x1020_0305));
        assert!(fll_request_matches(0x1020_0305, 0x1020_0305));
        assert!(fll_request_matches(0x3020_030c, 0x3020_030c));

        // Left-behind boosted clock (ndiv=0x7d vs 0x30) or off-by-one ndiv must fail.
        assert!(!fll_request_matches(0x3020_030c, 0x1020_07d5));
        assert!(!fll_request_matches(0x3020_030c, 0x1020_0315));

        // Invalid/disabled FLL mode (0 or 2) must fail even with matching ndiv.
        assert!(!fll_request_matches(0x3020_030c, 0x1020_0301));
        assert!(!fll_request_matches(0x3020_030c, 0x1020_0309));

        // Uninitialized baseline (ndiv=0 or non-active mode) must match verbatim.
        assert!(fll_request_matches(0x0000_0000, 0x0000_0000));
        assert!(!fll_request_matches(0x0000_0000, 0x0000_0005));
        assert!(fll_request_matches(0x0000_0300, 0x0000_0300));
        assert!(!fll_request_matches(0x0000_0300, 0x0000_0305));
    }

    #[test]
    fn clock_state_matches_preserves_gp107_strictness_and_accepts_gp102_restore() {
        let mut baseline = [0u32; 18];
        baseline[0] = 0x0000_00a0;
        baseline[1] = 0x0000_0040;
        for i in 0..8 {
            baseline[2 + i * 2] = 0x0000_0001;
            baseline[2 + i * 2 + 1] = 0x3020_030c;
        }
        let mut restored = baseline;
        for i in 0..8 {
            restored[2 + i * 2 + 1] = 0x1020_0305;
        }
        assert!(clock_state_matches(&baseline, &restored, true, false));

        // Any single GP102 FLL left at a higher ndiv (including GPC5 at index 7) must fail.
        let mut left_boosted = restored;
        left_boosted[2 + 7 * 2 + 1] = 0x1020_07d5;
        assert!(!clock_state_matches(&baseline, &left_boosted, true, false));

        // VID period or duty mismatch must fail.
        let mut bad_vid = restored;
        bad_vid[1] = 0x0000_0041;
        assert!(!clock_state_matches(&baseline, &bad_vid, true, false));

        // Control register mismatch must fail.
        let mut bad_ctrl = restored;
        bad_ctrl[2] = 0x0000_0000;
        assert!(!clock_state_matches(&baseline, &bad_ctrl, true, false));

        // GP107 requires FLL_LOCK_ENABLED (0x0001_0001) to treat a controller as active.
        let mut gp107_base = [0u32; 18];
        gp107_base[0] = 0x0000_00a0;
        gp107_base[1] = 0x0000_0040;
        for i in 0..4 {
            gp107_base[2 + i * 2] = FLL_LOCK_ENABLED;
            gp107_base[2 + i * 2 + 1] = 0x3020_030c;
        }
        let mut gp107_restored = gp107_base;
        for i in 0..4 {
            gp107_restored[2 + i * 2 + 1] = 0x1020_0305;
        }
        assert!(clock_state_matches(
            &gp107_base,
            &gp107_restored,
            false,
            false
        ));

        // On GP107, if lock bit is absent at baseline, raw request must match verbatim.
        let mut gp107_unlocked = gp107_base;
        gp107_unlocked[2] = 0x0000_0001;
        let mut gp107_unlocked_restored = gp107_restored;
        gp107_unlocked_restored[2] = 0x0000_0001;
        assert!(!clock_state_matches(
            &gp107_unlocked,
            &gp107_unlocked_restored,
            false,
            false
        ));

        // On GP107, losing lock bit at teardown fails even when ndiv matches.
        let mut gp107_lost_lock = gp107_restored;
        gp107_lost_lock[2] = 0x0000_0001;
        assert!(!clock_state_matches(
            &gp107_base,
            &gp107_lost_lock,
            false,
            false
        ));
    }
}
