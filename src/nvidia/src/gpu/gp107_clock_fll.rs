//! GP107 PMU frequency-locked loop descriptors from BIT C v2.

use super::{
    gp107_clock_domains::ClockDomains, gp107_voltage, pmu_pmgr::write_boardobjgrp_e32_header,
    rom_bit,
};
use nv_rs_abi::NvStatus;

const HEADER_BYTES: usize = 0x30;
const RECORD_BYTES: usize = 0x40;
pub const GROUP_BYTES: usize = HEADER_BYTES + 32 * RECORD_BYTES;
// GP107 _nv020616rm initializes a 450 mV LUT and uses the chip's 10 mV step.
pub const LUT_MIN_UV: u32 = 450_000;
pub const LUT_STEP_UV: u32 = 10_000;
pub const LUT_POINTS: u8 = (800_000 / LUT_STEP_UV) as u8;
const MAX_COEFFICIENT: u16 = 0x1ff;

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
    serialize_group_inner(rom, domains, out, false)
}

/// P106-090 (GP106, 5 SM) exposes only GPC FLL controller 4; the VBIOS table
/// still lists the absent controller 3 as the GPC master.
///
/// [O] P106-090 BIST/strap exposes a single GPC (5 SM) and the PMU rejects a
/// group naming controller 3. Drop that row, compact the surviving slots and
/// re-master the domain. [O] Verified live on P106-090: class 4 loads, class 6
/// boost reads back the requested FLL point (`4c4701b3`).
pub fn serialize_group_gp106(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    serialize_group_inner(rom, domains, out, true)
}

fn index_for_slot(single_gpc: bool, record_index: usize, next_index: &mut usize) -> usize {
    if single_gpc {
        let index = *next_index;
        *next_index += 1;
        index
    } else {
        record_index
    }
}

fn serialize_group_inner(
    rom: &[u8],
    domains: &ClockDomains<'_>,
    out: &mut [u8],
    single_gpc: bool,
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
    for (record_index, record) in records.chunks_exact(stride).enumerate() {
        if record[0] == 0 {
            continue;
        }
        if record[0] != 1
            || record[5] == u8::MAX
            || record[6] == u8::MAX
            || record[7] & 0x1f == 0
            || record[8] != 0
            || record[11..13] == [0, 0]
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let domain_index = record[1] & 0x1f;
        // These are the GP107 GPC2CLK, XBAR2CLK and SYS2CLK FLLs.
        if !matches!(domain_index, 0 | 1 | 3) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if single_gpc && record[2] == 3 {
            continue;
        }
        // GP107 keeps the VBIOS entry index for every row (including gaps);
        // GP106 compacts after dropping controller 3.
        let index = index_for_slot(single_gpc, record_index, &mut next_index);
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
        row[5] = record[7] & 0x1f;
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
        row[0x23] = (record[7] >> 5) & 1;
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

    #[test]
    fn gp106_fll_group_drops_absent_gpc_controller_3() {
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
        // Clocks table @ 0x300, FLL table @ 0x400.
        rom[0x208..0x20c].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x210..0x214].copy_from_slice(&0x0400u32.to_le_bytes());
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
        // FLL table v0x10: 6-byte header, two 15-byte records for controllers
        // 3 (absent) and 4 (present), both on GPC domain 0.
        rom[0x400..0x406].copy_from_slice(&[0x10, 6, 15, 2, 0, 0]);
        for (row, controller) in [(0usize, 3u8), (1, 4)] {
            let rec = 0x406 + row * 15;
            rom[rec] = 1;
            rom[rec + 1] = 0;
            rom[rec + 2] = controller;
            rom[rec + 3] = 1;
            rom[rec + 5] = 1;
            rom[rec + 6] = 1;
            rom[rec + 7] = 3;
            rom[rec + 8] = 0;
            rom[rec + 9] = 0x22;
            rom[rec + 10] = 0x33;
            rom[rec + 11] = 0x40;
            rom[rec + 12] = 0x00;
            rom[rec + 13] = 0x10;
            rom[rec + 14] = 0x27;
        }
        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut full = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group(&rom, &domains, &mut full), Ok(()));
        assert_eq!(full[4], 2);
        assert_eq!(full[HEADER_BYTES + 4], 3);
        assert_eq!(full[HEADER_BYTES + RECORD_BYTES + 4], 4);
        assert!(frequency_scale(&full, 0x1000, Some(3)).is_ok());
        assert!(frequency_scale(&full, 0x1000, Some(4)).is_ok());

        let mut gp106 = [0u8; GROUP_BYTES];
        assert_eq!(serialize_group_gp106(&rom, &domains, &mut gp106), Ok(()));
        assert_eq!(gp106[4], 1);
        assert_eq!(gp106[HEADER_BYTES + 4], 4);
        assert_eq!(gp106[HEADER_BYTES + RECORD_BYTES], 0);
        assert!(frequency_scale(&gp106, 0x1000, Some(3)).is_err());
        assert!(frequency_scale(&gp106, 0x1000, Some(4)).is_ok());
        // The surviving GPC controller is re-mastered and broadcasts to itself.
        assert_eq!(gp106[HEADER_BYTES + 0x28], 1);
        assert_eq!(gp106[0x0c], 1);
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
}
