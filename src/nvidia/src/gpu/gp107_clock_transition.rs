//! Request layout for the GP107 single-rail FLL transition.

use super::{
    gp107_clock_domains::ClockDomains,
    gp107_clock_fll::{self, LUT_POINTS},
    gp107_clock_points::{evaluated_point, VfPair},
    gp107_clock_programs::ClockPrograms,
    gp107_clock_pstate::{ClockBounds, ClockPstates},
};
use nv_rs_abi::NvStatus;

pub const REQUEST_BYTES: usize = 0xd8;

pub(crate) const P106_090_PCI_DEVICE_ID: u16 = 0x1c09;
/// Highest safe P106-090 Boost 3.0 GPC2CLK target, in MHz.
///
/// The P106-090 V/F ladder tops out at 3771 MHz GPC2CLK (1885.5 MHz core) at
/// 1062.5 mV. Raising card 02 to that rung halts its PMU ~3.7 s later. The
/// next V/F rung down is 3746 MHz GPC2CLK (1873 MHz core), which the
/// reference card and stock hold at 1050 mV (cold) or 1062.5 mV (warm). Cap
/// by frequency rather than voltage so the warmed 1873/1062.5 point stays
/// admissible while 1885.5 is excluded at every temperature.
pub const P106_090_MAX_BOOST_GPC2_MHZ: u16 = 3_746;

pub const GPC2CLK: u32 = 0x1000;
pub const XBAR2CLK: u32 = 0x4000;
pub const SYS2CLK: u32 = 0x8000;
const GPC_DOMAIN: u8 = 0;
const XBAR_DOMAIN: u8 = 1;
const MEMORY_DOMAIN: u8 = 2;
const SYS_DOMAIN: u8 = 3;
const VIDEO_DOMAIN: u8 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogicRail {
    pub target_uv: u32,
    pub minimum_uv: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FllClocks {
    pub gpc_khz: u32,
    pub xbar_khz: u32,
    pub sys_khz: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperatingPoint {
    pub clocks: FllClocks,
    pub rail: LogicRail,
}

#[derive(Clone, Copy)]
pub enum VoltageAction {
    Validate,
    Set,
}

fn write_u32(out: &mut [u8], offset: usize, value: u32) {
    for (destination, byte) in out[offset..offset + 4].iter_mut().zip(value.to_le_bytes()) {
        *destination = core::hint::black_box(byte);
    }
}

fn initialize(out: &mut [u8; REQUEST_BYTES], unit: u8, function: u8) {
    let zero = core::hint::black_box(0);
    for byte in &mut out[..] {
        *byte = core::hint::black_box(zero);
    }
    out[1] = unit;
    out[2] = function;
}

impl LogicRail {
    fn validate(self) -> Result<(), NvStatus> {
        if self.minimum_uv == 0 || self.target_uv < self.minimum_uv {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn write_record(self, out: &mut [u8], start: usize) {
        // The board has one logic rail at index zero.
        write_u32(out, start + 4, self.target_uv);
        write_u32(out, start + 8, self.minimum_uv);
    }

    /// The validation and apply RPCs use the same single-rail policy list.
    pub fn voltage_request(
        self,
        action: VoltageAction,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        self.validate()?;
        let function = match action {
            VoltageAction::Validate => 5,
            VoltageAction::Set => 2,
        };
        initialize(out, 0x0e, function);
        out[0x10] = 1; // Single-rail voltage policy client.
        out[0x14] = 1; // Active rail count.
        self.write_record(out, 0x18);
        for index in 1..8 {
            out[0x18 + index * 0x18] = u8::MAX;
        }
        Ok(())
    }
}

impl FllClocks {
    /// The three FLLs are programmed in opposite orders on up and down passes.
    pub fn clock_request(
        self,
        rail: LogicRail,
        ascending: bool,
        out: &mut [u8; REQUEST_BYTES],
    ) -> Result<(), NvStatus> {
        rail.validate()?;
        if self.gpc_khz == 0 || self.xbar_khz == 0 || self.sys_khz == 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        initialize(out, 0x0d, 0x0b);
        out[0x10] = 3;
        let (gpc, sys) = if ascending { (0, 2) } else { (2, 0) };
        for (slot, domain, khz) in [
            (gpc, GPC2CLK, self.gpc_khz),
            (1, XBAR2CLK, self.xbar_khz),
            (sys, SYS2CLK, self.sys_khz),
        ] {
            let start = 0x14 + slot * 12;
            write_u32(out, start, domain);
            write_u32(out, start + 4, khz);
        }
        out[0xa4] = 1;
        rail.write_record(out, 0xa8);
        Ok(())
    }
}

fn point_at_or_above(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    domain_index: u8,
    requested_mhz: u16,
) -> Result<(u8, VfPair), NvStatus> {
    let (first, last) = domains
        .domains()
        .find(|domain| domain.index == domain_index)
        .and_then(|domain| domain.program_range)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let mut chosen = None;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if !(first..=last).contains(&program.program_index) {
            return Ok(());
        }
        for index in program.first..=program.last {
            let point = evaluated_point(status, usize::from(index))?;
            if point.frequency_mhz >= requested_mhz
                && chosen.is_none_or(|(_, old): (u8, VfPair)| {
                    (point.frequency_mhz, point.voltage_uv) < (old.frequency_mhz, old.voltage_uv)
                })
            {
                chosen = Some((program.program_index, point));
            }
        }
        Ok(())
    })?;
    chosen.ok_or(NvStatus::NOT_SUPPORTED)
}

fn highest_point_at_or_below(
    domains: &ClockDomains<'_>,
    programs: &ClockPrograms<'_>,
    status: &[u8],
    domain_index: u8,
    max_mhz: u16,
    max_uv: u32,
) -> Result<(u8, VfPair), NvStatus> {
    let (first, last) = domains
        .domains()
        .find(|domain| domain.index == domain_index)
        .and_then(|domain| domain.program_range)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    let mut chosen = None;
    programs.visit_vf_programs(domains, LUT_POINTS, |program| {
        if !(first..=last).contains(&program.program_index) {
            return Ok(());
        }
        for index in program.first..=program.last {
            let point = evaluated_point(status, usize::from(index))?;
            if point.frequency_mhz <= max_mhz
                && point.voltage_uv <= max_uv
                && chosen.is_none_or(|(_, old): (u8, VfPair)| {
                    (point.frequency_mhz > old.frequency_mhz)
                        || (point.frequency_mhz == old.frequency_mhz
                            && point.voltage_uv < old.voltage_uv)
                })
            {
                chosen = Some((program.program_index, point));
            }
        }
        Ok(())
    })?;
    chosen.ok_or(NvStatus::NOT_SUPPORTED)
}

pub(crate) fn rom_pci_device_id(rom: &[u8]) -> Option<u16> {
    let pcir = usize::from(u16::from_le_bytes(rom.get(0x18..0x1a)?.try_into().ok()?));
    let header = rom.get(pcir..pcir.checked_add(8)?)?;
    (header.get(..4)? == b"PCIR").then(|| u16::from_le_bytes([header[6], header[7]]))
}

pub(crate) fn slave_frequency(
    fll: &[u8],
    mask: u32,
    master_mhz: u16,
    ratio: u8,
    bounds: ClockBounds,
) -> Result<u32, NvStatus> {
    let ratio_mhz = u32::from(master_mhz) * u32::from(ratio) / 100;
    let target = ratio_mhz.clamp(u32::from(bounds.min_mhz), u32::from(bounds.max_mhz));
    let frequency = gp107_clock_fll::frequency_scale(fll, mask, None)?.round_down(target as u16);
    if frequency == 0
        || !(u32::from(bounds.min_mhz)..=u32::from(bounds.max_mhz)).contains(&frequency)
    {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    Ok(frequency * 1000)
}

/// Derive GP107's active FLL target using the board's boost request and
/// the actual signed-firmware results. This does not program a clock.
pub fn boost_operating_point(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
) -> Result<OperatingPoint, NvStatus> {
    boost_operating_point_formode(rom, fll, status, false)
}

/// P106-090 has two usable upper points: the VBIOS boost row (~1354 MHz) is
/// the Boost 3.0 rated point, while the highest point within P0 max and
/// <= 1.06875 V (~1885 MHz) is the static GPU Boost target. When the Boost 3.0
/// governor is enabled, start from the VBIOS boost row so its ladder can step
/// up to the top point; otherwise keep the static highest-point behavior.
pub fn boost_operating_point_formode(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    boost3_ladder: bool,
) -> Result<OperatingPoint, NvStatus> {
    let mut stage = 0;
    boost_operating_point_inner(rom, fll, status, boost3_ladder, &mut stage)
}

/// Diagnostic twin of `boost_operating_point_formode`: on failure `stage` names the
/// step that returned NOT_SUPPORTED (1 boost row, 2 active state, 3 GPC point,
/// 4 GPC range, 5 memory point, 6 video point, 7 slave master, 8 slave ratio,
/// 9 slave frequency).
pub fn boost_operating_point_formode_diag(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    boost3_ladder: bool,
    stage: &mut u32,
) -> Result<OperatingPoint, NvStatus> {
    boost_operating_point_inner(rom, fll, status, boost3_ladder, stage)
}

fn boost_operating_point_inner(
    rom: &[u8],
    fll: &[u8],
    status: &[u8],
    boost3_ladder: bool,
    stage: &mut u32,
) -> Result<OperatingPoint, NvStatus> {
    *stage = 1;
    let pstates = ClockPstates::from_rom(rom)?;
    let boost = pstates
        .turbo_boost_clock(0)
        .or_else(|| pstates.boost_clock(0))
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    *stage = 2;
    let active = pstates
        .state_by_id(boost.pstate_id)
        .ok_or(NvStatus::NOT_SUPPORTED)?;
    *stage = 3;
    let domains = ClockDomains::from_rom(rom)?;
    let programs = ClockPrograms::from_rom(rom)?;
    let gpc = active.clocks[usize::from(GPC_DOMAIN)];
    // P106-090 (10de:1c09) exposes GPU Boost headroom above the recorded
    // boost index: stock reaches ~1885 MHz (raw FLL units 3770) while the
    // VBIOS boost row is only 2708 (1354 MHz). Target the highest VBIOS V/F
    // point within the P0 maximum instead of the lower base-boost entry.
    let gpc_point = if rom_pci_device_id(rom) == Some(P106_090_PCI_DEVICE_ID) && !boost3_ladder {
        highest_point_at_or_below(
            &domains,
            &programs,
            status,
            GPC_DOMAIN,
            gpc.max_mhz.min(P106_090_MAX_BOOST_GPC2_MHZ),
            1_068_750,
        )?
    } else {
        *stage = 4;
        let requested_mhz =
            u16::try_from(boost.frequency_mhz).map_err(|_| NvStatus::NOT_SUPPORTED)?;
        if !(gpc.min_mhz..=gpc.max_mhz).contains(&requested_mhz) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        *stage = 3;
        point_at_or_above(&domains, &programs, status, GPC_DOMAIN, requested_mhz)?
    };
    if gpc_point.1.frequency_mhz > gpc.max_mhz {
        *stage = 4;
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // The logic-rail floor also covers the independent video and memory
    // clock programs in NVIDIA's GP107 active descriptor.
    let memory = active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz;
    let video = active.clocks[usize::from(VIDEO_DOMAIN)].max_mhz;
    *stage = 5;
    let memory_point = point_at_or_above(&domains, &programs, status, MEMORY_DOMAIN, memory)?;
    *stage = 6;
    let video_point = point_at_or_above(&domains, &programs, status, VIDEO_DOMAIN, video)?;
    let slave = |domain, mask, stage: &mut u32| {
        *stage = 7;
        let master_index = domains
            .domains()
            .find(|entry| entry.index == domain)
            .and_then(|entry| entry.master_index)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        let (master, point) = match master_index {
            GPC_DOMAIN => gpc_point,
            MEMORY_DOMAIN => memory_point,
            VIDEO_DOMAIN => video_point,
            _ => return Err(NvStatus::NOT_SUPPORTED),
        };
        *stage = 8;
        let ratio = programs
            .slave_ratio(master, domain)
            .ok_or(NvStatus::NOT_SUPPORTED)?;
        *stage = 9;
        slave_frequency(
            fll,
            mask,
            point.frequency_mhz,
            ratio,
            active.clocks[usize::from(domain)],
        )
    };
    let clocks = FllClocks {
        gpc_khz: u32::from(gpc_point.1.frequency_mhz) * 1000,
        xbar_khz: slave(XBAR_DOMAIN, XBAR2CLK, stage)?,
        sys_khz: slave(SYS_DOMAIN, SYS2CLK, stage)?,
    };
    let minimum_uv = memory_point.1.voltage_uv.max(video_point.1.voltage_uv);
    let rail = LogicRail {
        target_uv: gpc_point.1.voltage_uv.max(minimum_uv),
        minimum_uv,
    };
    Ok(OperatingPoint { clocks, rail })
}

/// Restore FLL clocks and logic-rail voltage independently so a failed clock
/// restore never skips voltage restoration. Returns the first error seen.
pub fn restore_clock_and_voltage<C, F, V>(
    ctx: &mut C,
    clock_changed: &mut bool,
    voltage_changed: &mut bool,
    restore_clocks: F,
    restore_voltage: V,
) -> Result<(), NvStatus>
where
    F: FnOnce(&mut C) -> Result<(), NvStatus>,
    V: FnOnce(&mut C) -> Result<(), NvStatus>,
{
    let clock_err = if *clock_changed {
        match restore_clocks(ctx) {
            Ok(()) => {
                *clock_changed = false;
                None
            }
            Err(err) => Some(err),
        }
    } else {
        None
    };
    let voltage_err = if *voltage_changed {
        match restore_voltage(ctx) {
            Ok(()) => {
                *voltage_changed = false;
                None
            }
            Err(err) => Some(err),
        }
    } else {
        None
    };
    match clock_err.or(voltage_err) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::gpu::rom_bit;

    #[test]
    fn gpc_slave_rejects_unrepresentable_pstate_limits() {
        let mut fll = [0; gp107_clock_fll::GROUP_BYTES];
        fll[..3].copy_from_slice(&[1, 1, 4]);
        let xbar = &mut fll[0x30..0x70];
        xbar[0] = 1;
        xbar[5] = 16;
        xbar[0xa..0xc].copy_from_slice(&405u16.to_le_bytes());
        xbar[0xc] = 1;
        xbar[0x10..0x14].copy_from_slice(&XBAR2CLK.to_le_bytes());

        for (min_mhz, max_mhz, expected) in [
            (1, 10, Err(NvStatus::NOT_SUPPORTED)),
            (0, 10, Err(NvStatus::NOT_SUPPORTED)),
            (26, 49, Err(NvStatus::NOT_SUPPORTED)),
            (25, 40, Ok(25_000)),
        ] {
            let bounds = ClockBounds {
                nominal_mhz: min_mhz,
                min_mhz,
                max_mhz,
            };
            assert_eq!(slave_frequency(&fll, XBAR2CLK, 6, 100, bounds), expected);
        }
    }

    #[test]
    #[ignore = "requires GP107 transition requests from NVIDIA's driver"]
    fn gp107_clock_transition_matches_stock() {
        let fixture =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        for (sequence, clocks, rail, ascending) in [
            (
                10,
                [278_000, 1_088_000, 1_088_000],
                [668_750, 668_750],
                false,
            ),
            (
                17,
                [2_430_000, 2_379_000, 2_176_000],
                [743_750, 706_250],
                true,
            ),
            (
                22,
                [1_215_000, 1_215_000, 1_215_000],
                [706_250, 706_250],
                false,
            ),
        ] {
            let clocks = FllClocks {
                gpc_khz: clocks[0],
                xbar_khz: clocks[1],
                sys_khz: clocks[2],
            };
            let rail = LogicRail {
                target_uv: rail[0],
                minimum_uv: rail[1],
            };
            let mut packet = [0u8; REQUEST_BYTES];
            rail.voltage_request(VoltageAction::Validate, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{sequence:03}-0e-05.bin"))).unwrap(),
            );
            let set_number = sequence + if ascending { 2 } else { 1 };
            rail.voltage_request(VoltageAction::Set, &mut packet)
                .unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{set_number:03}-0e-02.bin"))).unwrap(),
            );
            let clock_number = sequence + if ascending { 1 } else { 2 };
            clocks.clock_request(rail, ascending, &mut packet).unwrap();
            assert_eq!(
                packet.as_slice(),
                std::fs::read(fixture.join(std::format!("rpc-{clock_number:03}-0d-0b.bin")))
                    .unwrap(),
            );
        }
    }

    #[test]
    #[ignore = "requires the board ROM, the NVIDIA FLL group, and evaluated clock fixture"]
    fn gp107_boost_operating_point_matches_stock() {
        let file = |name| std::fs::read(std::env::var_os(name).unwrap()).unwrap();
        let mut rom = file("GP107_BOARD_ROM");
        let status = file("GP107_STOCK_VF_STATUS");
        let groups =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_BOARD_GROUPS").unwrap());
        let fll = std::fs::read(groups.join("group_0d_04_07ebc0.bin")).unwrap();
        let point = boost_operating_point(&rom, &fll, &status).unwrap();
        let requests =
            std::path::PathBuf::from(std::env::var_os("GP107_STOCK_CLOCK_REQUESTS").unwrap());
        let expected = std::fs::read(requests.join("rpc-018-0d-0b.bin")).unwrap();
        let mut actual = [0; REQUEST_BYTES];
        point
            .clocks
            .clock_request(point.rail, true, &mut actual)
            .unwrap();
        assert_eq!(actual.as_slice(), expected);

        let bit = rom_bit::locate(&rom, 0).unwrap();
        let token = rom_bit::find_bit_token(&rom, bit.offset, rom_bit::BitTokenId::Clock)
            .unwrap()
            .unwrap();
        let tables = rom_bit::parse_bit_clock_ptrs(&rom, &token).unwrap();
        // VBIOS clock table v0x10 has 7 header bytes and 9 bytes per domain.
        let xbar_master = tables.clocks_table_ptr as usize + 7 + usize::from(XBAR_DOMAIN) * 9 + 3;
        rom[xbar_master] = MEMORY_DOMAIN;
        assert_eq!(
            boost_operating_point(&rom, &fll, &status),
            Err(NvStatus::NOT_SUPPORTED)
        );

        let memory = active_memory_point(&rom, &status);
        // The clock-program table has an 8-byte header and 27-byte entries.
        let program = tables.clock_programming_ptr as usize + 8 + usize::from(memory.0) * 27;
        rom[program] &= 0xf0; // VBIOS usage 0 is a ratio master.
        let ratio = program + 13;
        let memory_ratio = 60;
        rom[ratio..ratio + 3].copy_from_slice(&[XBAR_DOMAIN, memory_ratio, 0]);
        let updated = boost_operating_point(&rom, &fll, &status).unwrap();
        assert_ne!(updated.clocks.xbar_khz, point.clocks.xbar_khz);
        assert_eq!(updated.clocks.gpc_khz, point.clocks.gpc_khz);
        assert_eq!(updated.clocks.sys_khz, point.clocks.sys_khz);
        let scale = gp107_clock_fll::frequency_scale(&fll, XBAR2CLK, None).unwrap();
        assert_eq!(
            updated.clocks.xbar_khz,
            1000 * scale.round_down(
                (u32::from(memory.1.frequency_mhz) * u32::from(memory_ratio) / 100) as u16
            )
        );
    }

    fn active_memory_point(rom: &[u8], status: &[u8]) -> (u8, VfPair) {
        let pstates = ClockPstates::from_rom(rom).unwrap();
        let active = pstates
            .state_by_id(pstates.boost_clock(0).unwrap().pstate_id)
            .unwrap();
        point_at_or_above(
            &ClockDomains::from_rom(rom).unwrap(),
            &ClockPrograms::from_rom(rom).unwrap(),
            status,
            MEMORY_DOMAIN,
            active.clocks[usize::from(MEMORY_DOMAIN)].nominal_mhz,
        )
        .unwrap()
    }

    #[test]
    fn restore_attempts_voltage_even_when_fll_restore_fails() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let fll_err = NvStatus(0x65);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Err(fll_err)
            },
            |log| {
                log.push("volt");
                Ok(())
            },
        );
        assert_eq!(result, Err(fll_err));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(clock_changed);
        assert!(!voltage_changed);
    }

    #[test]
    fn restore_propagates_first_error_when_both_fail_and_clears_on_success() {
        let mut log = std::vec::Vec::new();
        let mut clock_changed = true;
        let mut voltage_changed = true;
        let fll_err = NvStatus(0x65);
        let volt_err = NvStatus(0x40);
        let result = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Err(fll_err)
            },
            |log| {
                log.push("volt");
                Err(volt_err)
            },
        );
        assert_eq!(result, Err(fll_err));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(clock_changed);
        assert!(voltage_changed);

        log.clear();
        let ok = restore_clock_and_voltage(
            &mut log,
            &mut clock_changed,
            &mut voltage_changed,
            |log| {
                log.push("fll");
                Ok(())
            },
            |log| {
                log.push("volt");
                Ok(())
            },
        );
        assert_eq!(ok, Ok(()));
        assert_eq!(log, std::vec!["fll", "volt"]);
        assert!(!clock_changed);
        assert!(!voltage_changed);

        // Voltage-only dirty (e.g. failure during raise before FLL write) skips FLL restore.
        log.clear();
        voltage_changed = true;
        assert_eq!(
            restore_clock_and_voltage(
                &mut log,
                &mut clock_changed,
                &mut voltage_changed,
                |log| {
                    log.push("fll");
                    Ok(())
                },
                |log| {
                    log.push("volt");
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(log, std::vec!["volt"]);
        assert!(!voltage_changed);

        log.clear();
        assert_eq!(
            restore_clock_and_voltage(
                &mut log,
                &mut clock_changed,
                &mut voltage_changed,
                |log| {
                    log.push("fll");
                    Ok(())
                },
                |log| {
                    log.push("volt");
                    Ok(())
                },
            ),
            Ok(())
        );
        assert!(log.is_empty());
    }

    fn p106_090_fixture(warm: bool) -> (std::vec::Vec<u8>, std::vec::Vec<u8>, std::vec::Vec<u8>) {
        let mut rom = std::vec![0u8; 0x1000];
        // PCI config header: PCIR device id 0x1c09 (P106-090).
        rom[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
        rom[0x40..0x44].copy_from_slice(b"PCIR");
        rom[0x46..0x48].copy_from_slice(&P106_090_PCI_DEVICE_ID.to_le_bytes());

        // BIT header @ 0x100, tokens 'P' v2 @ 0x200 and 'C' v2 @ 0x260.
        let bit = 0x100usize;
        rom[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
        rom[bit + 6..bit + 8].copy_from_slice(&0x0100u16.to_le_bytes());
        rom[bit + 8] = 12;
        rom[bit + 9] = 6;
        rom[bit + 10] = 2;
        let sum = rom[bit..bit + 11]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[bit + 11] = 0u8.wrapping_sub(sum);
        let t0 = bit + 12;
        rom[t0] = b'P';
        rom[t0 + 1] = 2;
        rom[t0 + 2..t0 + 4].copy_from_slice(&0x40u16.to_le_bytes());
        rom[t0 + 4..t0 + 6].copy_from_slice(&0x0200u16.to_le_bytes());
        let t1 = t0 + 6;
        rom[t1] = b'C';
        rom[t1 + 1] = 2;
        rom[t1 + 2..t1 + 4].copy_from_slice(&0x20u16.to_le_bytes());
        rom[t1 + 4..t1 + 6].copy_from_slice(&0x0260u16.to_le_bytes());

        // P+0x00 -> PState 5.0 @ 0x300, P+0x38 -> VPState 2.0 @ 0x480
        rom[0x200..0x204].copy_from_slice(&0x0300u32.to_le_bytes());
        rom[0x238..0x23c].copy_from_slice(&0x0480u32.to_le_bytes());
        rom[0x300..0x30a].copy_from_slice(&[0x50, 10, 3, 2, 6, 9, 0, 7, 0, 5]);
        rom[0x30a] = 7;
        rom[0x30a + (3 + 9 * 6)] = 15;
        let mut write_ps_dom = |slot: usize, dom: usize, nom: u16, mn: u16, mx: u16| {
            let co = 0x30a + slot * (3 + 9 * 6) + 3 + dom * 6;
            rom[co..co + 2].copy_from_slice(&nom.to_le_bytes());
            let lim = u32::from(mn) | (u32::from(mx) << 14);
            rom[co + 2..co + 6].copy_from_slice(&lim.to_le_bytes());
        };
        for d in 0..9 {
            write_ps_dom(0, d, 1215, 278, 1215);
            write_ps_dom(1, d, 1215, 278, 3822);
        }
        write_ps_dom(1, 0, 1139, 278, 3822);
        write_ps_dom(1, 1, 1594, 1594, 3695);
        write_ps_dom(1, 3, 1468, 1468, 3417);
        write_ps_dom(1, 7, 1215, 278, 1708);

        // VPState 2.0 @ 0x480: base boost row = 2708 MHz GPC2CLK (1354 MHz SM).
        rom[0x480..0x490].copy_from_slice(&[
            0x20, 0x10, 1, 1, 4, 10, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
        rom[0x490] = 15;
        rom[0x493..0x495].copy_from_slice(&(2708u16 / 4).to_le_bytes());

        // C+0x08 -> ClockDomains @ 0x600, C+0x0c -> ClockPrograms @ 0x680,
        // C+0x10 -> FLL @ 0x700.
        rom[0x268..0x26c].copy_from_slice(&0x0600u32.to_le_bytes());
        rom[0x26c..0x270].copy_from_slice(&0x0680u32.to_le_bytes());
        rom[0x270..0x274].copy_from_slice(&0x0700u32.to_le_bytes());
        rom[0x600..0x607].copy_from_slice(&[0x10, 7, 9, 9, 2, 0xe8, 0x03]);
        let usages = [1u8, 2, 1, 2, 2, 0, 0, 1, 2];
        for (i, u) in usages.into_iter().enumerate() {
            let o = 0x607 + i * 9;
            rom[o] = u;
            if u != 0 {
                let prog = match i {
                    2 => 1u8,
                    7 => 2u8,
                    _ => 0u8,
                };
                rom[o + 1] = prog;
                rom[o + 2] = prog;
            }
            if i == 0 {
                rom[o + 3..o + 5].copy_from_slice(&(-400i16).to_le_bytes());
                rom[o + 5..o + 7].copy_from_slice(&(2400i16).to_le_bytes());
            }
        }
        rom[0x680..0x688].copy_from_slice(&[0x10, 8, 13, 3, 3, 4, 2, 1]);
        let p0 = 0x688usize;
        rom[p0] = 0xa0;
        rom[p0 + 1..p0 + 3].copy_from_slice(&3822u16.to_le_bytes());
        rom[p0 + 13..p0 + 16].copy_from_slice(&[1, 97, 0]);
        rom[p0 + 16..p0 + 19].copy_from_slice(&[3, 90, 0]);
        rom[p0 + 19..p0 + 25].fill(0xff);
        rom[p0 + 25] = 8;
        for extra in 1..3usize {
            let pe = p0 + extra * 27;
            rom[pe] = 0x00;
            rom[pe + 1..pe + 3].copy_from_slice(&1215u16.to_le_bytes());
            rom[pe + 13..pe + 25].fill(0xff);
            rom[pe + 25] = 0; // valid PLL V/F point for memory/video domains
        }

        // FLL @ 0x700: 3 controllers (GPC0 id=3, SYS id=0, XBAR id=2), ref=405, div=16.
        rom[0x700..0x706].copy_from_slice(&[0x10, 6, 15, 3, 0, 0]);
        for (slot, (dom, id)) in [(0u8, 3u8), (3, 0), (1, 2)].into_iter().enumerate() {
            let o = 0x706 + slot * 15;
            rom[o] = 1;
            rom[o + 1] = dom;
            rom[o + 2] = id;
            rom[o + 3] = 0x29;
            rom[o + 5] = 0;
            rom[o + 6] = 6;
            rom[o + 7] = 16;
            rom[o + 11..o + 13].copy_from_slice(&405u16.to_le_bytes());
        }

        let domains = ClockDomains::from_rom(&rom).unwrap();
        let mut fll = std::vec![0u8; gp107_clock_fll::GROUP_BYTES];
        gp107_clock_fll::serialize_group(&rom, &domains, &mut fll).unwrap();

        let mut status = std::vec![0u8; super::super::gp107_clock_points::STATUS_BYTES];
        status[0] = 5;
        status[1] = 0xff;
        status[2] = 5;
        status[4..6].copy_from_slice(&82u16.to_le_bytes());
        let mut set_point = |index: usize, mhz: u16, uv: u32| {
            status[8 + index / 8] |= 1 << (index % 8);
            let off = 0x110 + index * 0xa0;
            status[off] = 3;
            status[off + 12..off + 14].copy_from_slice(&mhz.to_le_bytes());
            status[off + 16..off + 20].copy_from_slice(&uv.to_le_bytes());
        };
        for i in 0..79usize {
            set_point(i, 607 + i as u16 * 40, 850_000 + i as u32 * 2_500);
        }
        // Top V/F rung: 3771 MHz GPC2CLK (1885.5 MHz core) @ 1062.5 mV.
        set_point(78, 3746, if warm { 1_062_500 } else { 1_050_000 });
        set_point(79, 3771, 1_062_500);
        // Memory (index 80) and video (index 81) floor points.
        set_point(80, 2000, 687_500);
        set_point(81, 1708, 687_500);
        (rom, fll, status)
    }

    #[test]
    fn p106_090_without_boost3_caps_below_the_top_rung() {
        let (rom, fll, status) = p106_090_fixture(false);
        // The uncapped V/F selection would indeed choose the halting top rung.
        assert_eq!(
            highest_point_at_or_below(
                &ClockDomains::from_rom(&rom).unwrap(),
                &ClockPrograms::from_rom(&rom).unwrap(),
                &status,
                GPC_DOMAIN,
                3822,
                1_068_750,
            )
            .unwrap()
            .1,
            VfPair {
                frequency_mhz: 3771,
                voltage_uv: 1_062_500,
            }
        );
        let point = boost_operating_point_formode(&rom, &fll, &status, false).unwrap();
        assert_eq!(point.clocks.gpc_khz, 3_746_000);
        assert_eq!(point.rail.target_uv, 1_050_000);
        assert!(point.clocks.gpc_khz <= u32::from(P106_090_MAX_BOOST_GPC2_MHZ) * 1000);

        // A warmed reference card asks 1062.5 mV for the same 1873 MHz rung;
        // a voltage-only cap would drop it, a frequency cap must keep it.
        let (warm_rom, warm_fll, warm_status) = p106_090_fixture(true);
        let warm =
            boost_operating_point_formode(&warm_rom, &warm_fll, &warm_status, false).unwrap();
        assert_eq!(warm.clocks.gpc_khz, 3_746_000);
        assert_eq!(warm.rail.target_uv, 1_062_500);
        assert!(warm.clocks.gpc_khz <= u32::from(P106_090_MAX_BOOST_GPC2_MHZ) * 1000);
    }

    #[test]
    fn p106_090_boost3_ladder_caps_below_the_top_rung() {
        let (rom, fll, status) = p106_090_fixture(false);
        let rated = boost_operating_point_formode(&rom, &fll, &status, true).unwrap();
        assert_eq!(rated.clocks.gpc_khz, 2_727_000);
        let mut ladder = crate::gpu::gp10x_boost3::Boost3Ladder::empty();
        let count = ladder
            .populate_from_curve(
                &rom,
                &fll,
                &status,
                rated,
                0,
                crate::gpu::gp10x_boost3::boost3_voltage_cap_uv(true, 1_068_750),
            )
            .unwrap();
        assert!(count >= 2);
        let cap_idx = ladder.cap_index_for_voltage(
            crate::gpu::gp10x_boost3::boost3_voltage_cap_uv(true, 1_012_500),
        );
        let top = ladder.get(cap_idx).unwrap();
        assert_eq!(top.clocks.gpc_khz, 3_746_000);
        assert_eq!(top.rail.target_uv, 1_050_000);
        assert!(top.clocks.gpc_khz <= u32::from(P106_090_MAX_BOOST_GPC2_MHZ) * 1000);
        for index in 0..=cap_idx {
            assert!(
                ladder.get(index).unwrap().clocks.gpc_khz
                    <= u32::from(P106_090_MAX_BOOST_GPC2_MHZ) * 1000
            );
        }
        let mut governor = crate::gpu::gp10x_boost3::Boost3Governor::new();
        governor.set_full_step(true);
        let target = governor.step(Some(37), Some(56_000), count, cap_idx, 75_000, 83, false);
        let selected = ladder.get(target).unwrap();
        assert_eq!(selected.clocks.gpc_khz, 3_746_000);
        assert!(selected.clocks.gpc_khz <= u32::from(P106_090_MAX_BOOST_GPC2_MHZ) * 1000);
    }
}
