//! GP107 CLK frequency-controller descriptors from the VBIOS.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x20;
const RECORD_BYTES: usize = 0xe0;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;

/// Serialize the legacy one-rail frequency-controller table parsed by
/// _nv000184rm and uploaded by _nv019994rm. Additional controller modes
/// and nonzero optional gains are outside this table format.
pub fn serialize_group(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_inner(rom, domains, out, None)
}

/// P106-090 (GP106, 5 SM) has a single GPC, and the controller that serves it is 3 on
/// some cards and 4 on others; the VBIOS frequency-controller table still lists both.
/// Drop the record of the absent controller (`controller` is the one probed on this
/// card) while keeping the remaining rows at their VBIOS entry indices, matching
/// _nv000184rm's slot assignment.
pub fn serialize_group_gp106(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
    controller: u8,
) -> Result<(), NvStatus> {
    serialize_group_inner(rom, domains, out, Some(controller))
}

fn write(out: &mut [u8], offset: usize, bytes: &[u8]) {
    for (target, source) in out[offset..offset + bytes.len()].iter_mut().zip(bytes) {
        *target = core::hint::black_box(*source);
    }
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
    // nvgpu@1ae0167 bios.h:38,969-989 defines 34-byte vbios_fct_1x_entry; GP106 uses 42-byte.
    let (header, records, stride) = gp107_voltage::table_v10(rom, clock, 0x18, 6, 34)?;
    if header.len() != 6 || !matches!(stride, 34 | 42) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let zero = core::hint::black_box(0);
    for byte in out.iter_mut() {
        *byte = core::hint::black_box(zero);
    }
    let mut mask = 0u32;
    let mut controller_ids = 0u32;
    for (index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        if record[0] & 0x0f != 1 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        // Stock _nv000184rm keeps the VBIOS entry index as the boardobj slot
        // even when an entry is skipped, so leave gaps in the group.
        // Only the GPC domain (index 0) has the single-GPC controller choice; the
        // XBAR (controller 2) and SYS (controller 0) rows always stay.
        if single_gpc.is_some_and(|controller| record[1] == 0 && record[2] != controller) {
            continue;
        }
        let id = record[2];
        let parts_freq_mode = record[3] & 0x3;
        if record[3] & !0x3 != 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let id_bit = 1u32
            .checked_shl(u32::from(id))
            .filter(|id| controller_ids & id == 0)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        controller_ids |= id_bit;
        let domain = domains
            .domains()
            .find(|domain| domain.index == record[1])
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if domain.program_range.is_none() {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let volt_delta_min = i32::from_le_bytes(record[0x12..0x16].try_into().unwrap());
        let volt_delta_max = i32::from_le_bytes(record[0x16..0x1a].try_into().unwrap());
        if volt_delta_max < volt_delta_min {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let base = HEADER_BYTES + index * RECORD_BYTES;
        let row = &mut out[base..base + RECORD_BYTES];
        row[0] = 1;
        row[5] = id;
        row[6] = parts_freq_mode;
        row[7] = 0; // bdisable

        // clk_domain
        write(row, 8, &domain.api_mask.to_le_bytes());
        // nv_pmu_clk_clk_freq_controller_boardobj_set fields:
        write(row, 0xc, &record[0x1a..0x1e]); // vmin above/below (param7)
        write(row, 0x10, &record[0x1e..0x22]); // hyst pos/neg (param8)

        // nv_pmu_clk_clk_freq_controller_pi_boardobj_set fields:
        write(row, 0x24, &record[0x06..0x0a]); // prop_gain (param2)
        write(row, 0x28, &record[0x0a..0x0e]); // integ_gain (param3)
        write(row, 0x2c, &record[0x0e..0x12]); // integ_decay (param4)
        write(row, 0x30, &record[0x12..0x16]); // volt_delta_min (param5)
        write(row, 0x34, &record[0x16..0x1a]); // volt_delta_max (param6)
        row[0x38] = record[0x04]; // slowdown_pct_min
        row[0x39] = record[0x05] & 1; // bpoison
        if stride >= 42 {
            // 42-byte records carry param9/param10 after the 34-byte 1x entry.
            row[0x3a] = record[0x26];
            write(row, 0x3c, &record[0x27..0x29]);
            row[0x3e] = record[0x22];
            write(row, 0x40, &record[0x23..0x25]);
        } else {
            // _nv000184rm defaults the missing extension fields to 0xff/0.
            row[0x3a] = 0xff;
            row[0x3e] = 0xff;
        }
        mask |= 1 << index;
    }
    if mask == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    write_boardobjgrp_e32_header(out, 6, (32 - mask.leading_zeros()) as u8, mask);
    out[1] = u8::MAX;
    out[0xc] = header[4];
    out[0xd] = header[5];
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    #[ignore = "requires the board ROM and the NVIDIA PMU controller group"]
    fn gp107_frequency_controllers_match_stock() {
        let rom = std::fs::read(std::env::var("GP107_BOARD_ROM").unwrap()).unwrap();
        let captures =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let stock = std::fs::read(captures.join("group_0d_06_07cfa0.bin")).unwrap();
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut actual = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut actual), Ok(()));
        assert_eq!(actual.len(), stock.len());
        for (offset, (actual, stock)) in actual.into_iter().zip(stock).enumerate() {
            assert_eq!(actual, stock, "Controller at {offset:#x}");
        }
    }

    #[test]
    fn freq_controller_accepts_34_and_42_byte_records_and_rejects_other_strides() {
        let make_rom = |stride: u8, extra_22: u8, extra_26: u8| {
            let mut rom = std::vec![0u8; 0x600];
            let bit = 0x100usize;
            rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
            rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
            rom[bit + 8] = 12;
            rom[bit + 9] = 6;
            rom[bit + 10] = 1;
            let sum = rom[bit..bit + 11]
                .iter()
                .fold(0u8, |acc, &b| acc.wrapping_add(b));
            rom[bit + 11] = 0u8.wrapping_sub(sum);
            let tok = bit + 12;
            rom[tok] = b'C';
            rom[tok + 1] = 2;
            rom[tok + 2..tok + 4].copy_from_slice(&0x20u16.to_le_bytes());
            rom[tok + 4..tok + 6].copy_from_slice(&0x0200u16.to_le_bytes());
            // Clocks table @ 0x300, FreqCtrl table @ 0x400.
            rom[0x208..0x20c].copy_from_slice(&0x0300u32.to_le_bytes());
            rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());

            // Clocks table: ver=0x10, hsz=7, esz=9, cnt=9, hal=2, sample=200ms.
            rom[0x300..0x307].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xc8, 0x00]);
            let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
            for (idx, usage) in usages.into_iter().enumerate() {
                let off = 0x307 + idx * 9;
                rom[off] = usage;
                if usage != 0 {
                    rom[off + 1] = 0;
                    rom[off + 2] = 1;
                }
            }

            // FreqCtrl table: ver=0x10, hsz=6, esz=stride, cnt=1, period=0x000a.
            rom[0x400..0x406].copy_from_slice(&[0x10, 6, stride, 1, 0x0a, 0x00]);
            let rec = 0x406usize;
            rom[rec] = 1; // PI controller
            rom[rec + 1] = 0; // GPC domain
            rom[rec + 2] = 3; // GPC0 controller ID
            rom[rec + 3] = 1; // freq mode
            rom[rec + 5] = 1; // poison
            rom[rec + 0x1a] = 0x4c;
            if usize::from(stride) >= 42 {
                rom[rec + 0x22] = extra_22;
                rom[rec + 0x26] = extra_26;
            }
            rom
        };

        let rom34 = make_rom(34, 0, 0);
        let domains34 = ClockDomains::from_rom(&rom34).unwrap();
        let mut out34 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom34, &domains34, &mut out34), Ok(()));
        assert_eq!(out34[HEADER_BYTES], 1);
        assert_eq!(out34[HEADER_BYTES + 5], 3);
        assert_eq!(out34[HEADER_BYTES + 0xc], 0x4c);
        assert_eq!(out34[HEADER_BYTES + 0x3a], 0xff);
        assert_eq!(out34[HEADER_BYTES + 0x3e], 0xff);
        assert_eq!(&out34[HEADER_BYTES + 0x3c..HEADER_BYTES + 0x3e], &[0, 0]);
        assert_eq!(&out34[HEADER_BYTES + 0x40..HEADER_BYTES + 0x42], &[0, 0]);

        let rom42 = make_rom(42, 0x12, 0x34);
        let domains42 = ClockDomains::from_rom(&rom42).unwrap();
        let mut out42 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom42, &domains42, &mut out42), Ok(()));
        assert_eq!(out42[HEADER_BYTES + 0x3a], 0x34);
        assert_eq!(out42[HEADER_BYTES + 0x3e], 0x12);
        assert_eq!(&out42[HEADER_BYTES + 0x3c..HEADER_BYTES + 0x3e], &[0, 0]);
        assert_eq!(&out42[HEADER_BYTES + 0x40..HEADER_BYTES + 0x42], &[0, 0]);

        let rom36 = make_rom(36, 0, 0);
        let domains36 = ClockDomains::from_rom(&rom36).unwrap();
        let mut out36 = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom36, &domains36, &mut out36),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // P106-090 (GP106) 42-byte records pad the five extra bytes with 0xff.
        let mut rom42ff = make_rom(42, 0xff, 0xff);
        for offset in [0x23usize, 0x24, 0x25] {
            rom42ff[0x406 + offset] = 0xff;
        }
        let domains42ff = ClockDomains::from_rom(&rom42ff).unwrap();
        let mut out42ff = [0u8; GROUP_BYTES];
        assert_eq!(
            serialize_group(&rom42ff, &domains42ff, &mut out42ff),
            Ok(())
        );
        assert_eq!(out42ff[HEADER_BYTES + 0x3a], 0xff);
        assert_eq!(out42ff[HEADER_BYTES + 0x3e], 0xff);
        assert_eq!(&out42ff[HEADER_BYTES + 0x3c..HEADER_BYTES + 0x3e], &[0, 0]);
        assert_eq!(
            &out42ff[HEADER_BYTES + 0x40..HEADER_BYTES + 0x42],
            &[0xff, 0xff]
        );
    }

    #[test]
    fn gp106_frequency_controllers_keep_only_the_present_gpc_controller() {
        // Two 42-byte records: controller 3 (absent on single-GPC GP106) and
        // controller 4 (present). Slot indices follow the VBIOS entry index.
        let mut rom = std::vec![0u8; 0x600];
        let bit = 0x100usize;
        rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 1;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);
        let tok = bit + 12;
        rom[tok] = b'C';
        rom[tok + 1] = 2;
        rom[tok + 2..tok + 4].copy_from_slice(&0x20u16.to_le_bytes());
        rom[tok + 4..tok + 6].copy_from_slice(&0x0200u16.to_le_bytes());
        rom[0x208..0x20c].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x218..0x21c].copy_from_slice(&0x0400u32.to_le_bytes());
        rom[0x300..0x307].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xc8, 0x00]);
        let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
        for (idx, usage) in usages.into_iter().enumerate() {
            let off = 0x307 + idx * 9;
            rom[off] = usage;
            if usage != 0 {
                rom[off + 1] = 0;
                rom[off + 2] = 1;
            }
        }
        rom[0x400..0x406].copy_from_slice(&[0x10, 6, 42, 4, 0x0a, 0x00]);
        // Rows: GPC controller 3, GPC controller 4, XBAR controller 2 (domain 1),
        // SYS controller 0 (domain 3). Only the GPC row follows the single-GPC choice.
        for (row, domain, controller) in [(0usize, 0u8, 3u8), (1, 0, 4), (2, 1, 2), (3, 3, 0)] {
            let rec = 0x406 + row * 42;
            rom[rec] = 1;
            rom[rec + 1] = domain;
            rom[rec + 2] = controller;
            rom[rec + 3] = 1;
            rom[rec + 5] = 1;
            rom[rec + 0x1a] = 0x4c;
            for off in 0x22..=0x26 {
                rom[rec + off] = 0xff;
            }
        }
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut out = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group_gp106(&rom, &domains, &mut out, 4), Ok(()));
        assert_eq!(out[4], 4); // header: slot count up to the highest populated slot
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 0b1110); // slots 1..3
        assert_eq!(out[HEADER_BYTES + 5], 0); // slot 0 (controller 3) is empty
        assert_eq!(out[HEADER_BYTES + 0xe0 + 5], 4); // controller 4 at slot 1
        assert_eq!(out[HEADER_BYTES + 2 * 0xe0 + 5], 2); // XBAR row kept
        assert_eq!(out[HEADER_BYTES + 3 * 0xe0 + 5], 0); // SYS row kept
        assert_eq!(out[HEADER_BYTES + 0xe0 + 0x3a], 0xff);
        assert_eq!(out[HEADER_BYTES + 0xe0 + 0x3e], 0xff);
        assert_eq!(
            &out[HEADER_BYTES + 0xe0 + 0x40..HEADER_BYTES + 0xe0 + 0x42],
            &[0xff, 0xff]
        );

        // The same VBIOS on a card whose single GPC is controller 3 keeps the other row.
        let mut out3 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group_gp106(&rom, &domains, &mut out3, 3), Ok(()));
        assert_eq!(out3[4], 4);
        assert_eq!(u32::from_le_bytes(out3[8..12].try_into().unwrap()), 0b1101); // slots 0, 2, 3
        assert_eq!(out3[HEADER_BYTES + 5], 3); // controller 3 at slot 0
        assert_eq!(out3[HEADER_BYTES + 0xe0 + 5], 0); // slot 1 (controller 4) is empty
        assert_eq!(out3[HEADER_BYTES + 2 * 0xe0 + 5], 2); // XBAR row kept
        assert_eq!(out3[HEADER_BYTES + 3 * 0xe0 + 5], 0); // SYS row kept
    }
}
