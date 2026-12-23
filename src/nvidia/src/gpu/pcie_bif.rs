//! PCIe Gen1–Gen5 Link Speed Switching & ASPM Controller (`OBJBIF`).
//!
//! Implements GV100–Blackwell XVE/XP PCIe link status inspection, dynamic Gen1–Gen5
//! target link speed programming, and ASPM L0s/L1 control (`RMEnableASPMAtLoad`,
//! `RMDisableGpuASPMFlags`, `RMBifAggressiveAspm`, `RMAspmL1War3729821`).

use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_PBUS_PCIE_CAP` (Nouveau `nvkm/subdev/pci/gf100.c:36-60`: bit 0 = PCIe gen2+, bit 7 = full-speed cap).
pub const NV_PBUS_PCIE_CAP: u32 = 0x0002_241c;
/// `NV_XVE_LINK_CAPABILITIES` (PCIe capability Link Capabilities mirrored in BAR0; `[3:0]` = max speed).
pub const NV_XVE_LINK_CAPABILITIES: u32 = 0x0008_8084;
/// `NV_XVE_LINK_CONTROL_STATUS` (PCIe capability Link Control/Status mirrored in BAR0).
pub const NV_XVE_LINK_CONTROL_STATUS: u32 = 0x0008_8088;
/// `NV_XVE_LINK_CONTROL_STATUS_2` (Target Link Speed in bits `[3:0]`).
pub const NV_XVE_LINK_CONTROL_STATUS_2: u32 = 0x0008_80a8;
/// `NV_XVE_PRIV_XV_0` (ASPM CYAs / L0s & L1 hardware disables).
pub const NV_XVE_PRIV_XV_0: u32 = 0x0008_8150;
/// `NV_XP_DL_CYA_1` (`gv100_link.rs:62-63`: bit 2 set while XP LTSSM speed switch is in flight).
pub const NV_XP_DL_CYA_1: u32 = 0x0008_b8c0;
/// `NV_XP_PL_LINK_CONFIG_0(0)` (Kepler–Volta XP physical-layer speed/width & LTSSM directive;
/// Nouveau `nvkm/subdev/pci/gk104.c:127-147`, `gv100_link.rs:68-142`).
pub const NV_XP_PL_LINK_CONFIG_0: u32 = 0x0008_c040;
/// `NV_XP_DL_MGR_0` (Nouveau `nvkm/subdev/pci/gk104.c:29,62,114`: bit 2 = gen2+, `[17:16]` = cap, `[21:20]` = hw max).
pub const NV_XP_DL_MGR_0: u32 = 0x0008_c1c0;

pub const LINK_CTRL_RETRAIN_BIT: u32 = 1 << 5;
pub const LINK_STATUS_TRAINING_BIT: u32 = 1 << 27;
pub const LINK_CTRL_ASPM_MASK: u32 = 0x3;
/// `NV_XVE_PRIV_XV_0` bits `[8:7]`: mask ASPM L0s/L1 while switching PCIe link rate (`gv100_link.rs:58-61`).
pub const XVE_PRIV_XV_0_CYA_ASPM_MASK: u32 = 0x180;
pub const XP_DL_CYA_1_SPEED_CHANGE_BIT: u32 = 1 << 2;
pub const XP_LINK_CONFIG_DIRECTIVE_MASK: u32 = 0x1f;
pub const XP_LINK_CONFIG_DIRECTIVE_CHANGE_SPEED: u32 = 0x1;
pub const XP_LINK_CONFIG_MAX_LINK_RATE_MASK: u32 = 0x000c_0000;
pub const XP_LINK_CONFIG_TARGET_WIDTH_MASK: u32 = 0x0070_0000;
pub const PBUS_PCIE_CAP_GEN2_FULL_MASK: u32 = 0x81;

/// Standard PCIe link generations (encoded 1..=5 in `LINK_STATUS[19:16]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PcieSpeed {
    Gen1 = 1,
    Gen2 = 2,
    Gen3 = 3,
    Gen4 = 4,
    Gen5 = 5,
}

impl PcieSpeed {
    pub const fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Gen1),
            2 => Some(Self::Gen2),
            3 => Some(Self::Gen3),
            4 => Some(Self::Gen4),
            5 => Some(Self::Gen5),
            _ => None,
        }
    }

    pub const fn from_u32(raw: u32) -> Option<Self> {
        if raw > u8::MAX as u32 {
            return None;
        }
        Self::from_raw(raw as u8)
    }

    /// Raw transfer rate per lane in MT/s.
    pub const fn mega_transfers_per_second(self) -> u32 {
        match self {
            Self::Gen1 => 2_500,
            Self::Gen2 => 5_000,
            Self::Gen3 => 8_000,
            Self::Gen4 => 16_000,
            Self::Gen5 => 32_000,
        }
    }

    /// Whole GT/s per lane, rounded down. Use `mega_transfers_per_second` for Gen1's 2.5 GT/s.
    pub const fn gts(self) -> u8 {
        (self.mega_transfers_per_second() / 1_000) as u8
    }
}

/// Resolves the upstream root port / bridge maximum supported PCIe generation (`PCI_EXP_LNKCAP_SLS`),
/// falling back to `fallback` when no upstream PCIe bridge is present (e.g. a virtualized root bus).
#[inline]
pub const fn resolve_upstream_max_speed(upstream_raw: u32, fallback: PcieSpeed) -> PcieSpeed {
    if upstream_raw == 6 {
        PcieSpeed::Gen5
    } else if upstream_raw >= 1 && upstream_raw <= 5 {
        match PcieSpeed::from_raw(upstream_raw as u8) {
            Some(s) => s,
            None => fallback,
        }
    } else {
        fallback
    }
}

pub const PCIE_GEN_NO_TOUCH: u32 = u32::MAX;

/// Resolves the effective `force_pcie_gen` setting for `(domain, bus, dev, func)`:
/// returns a matching entry from `force_pcie_gen_map` (including explicit `0` to disable on
/// a specific GPU/riser), otherwise falls back to the global `force_pcie_gen` parameter (#168).
#[inline]
pub fn effective_pcie_gen_for_bdf(
    global_gen: u32,
    map_spec: &[u8],
    domain: u16,
    bus: u8,
    dev: u8,
    func: u8,
) -> u32 {
    if !map_spec.is_empty() {
        if let Some(val) =
            crate::gpu::hbm_clock::parse_bdf_clock_override_bytes(map_spec, domain, bus, dev, func)
        {
            return if val == 0 { PCIE_GEN_NO_TOUCH } else { val };
        }
    }
    global_gen
}

/// Applies an opt-in PCIe link-speed override with upstream bridge coordination:
/// - Validates `req_gen` in `u32` before narrowing (rejecting out-of-range values like `258`).
/// - Clamps to `min(device_max, upstream_max)`.
/// - Saves the upstream bridge's original `PCI_EXP_LNKCTL2_TLS` before raising it, and
///   restores the saved upstream target if link retraining fails.
pub fn apply_pcie_gen_override_with_upstream<R: RegisterIo>(
    req_gen: u32,
    device_max: PcieSpeed,
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> u32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    delay_us: impl FnMut(u32),
) -> Option<(PcieSpeed, PcieSpeed, PcieSpeed)> {
    let requested = PcieSpeed::from_u32(req_gen)?;
    if requested < PcieSpeed::Gen2 {
        return None;
    }
    let upstream_max = resolve_upstream_max_speed(upstream_raw, device_max);
    let effective = requested.min(device_max).min(upstream_max);
    if effective < PcieSpeed::Gen2 {
        return None;
    }
    let bif = PcieBifState::new(device_max);
    let before = bif.read_link_status(io).ok()?.speed;
    if before >= effective {
        return Some((before, effective, before));
    }
    let prev_upstream = get_upstream_tls();
    let _ = set_upstream_tls(effective as u32);
    match bif.force_link_speed_with_retrain(io, requested, upstream_max, delay_us) {
        Ok((before, after)) => Some((before, effective, after)),
        Err(_) => {
            if (1..=6).contains(&prev_upstream) && prev_upstream != effective as u32 {
                let _ = set_upstream_tls(prev_upstream);
            }
            None
        }
    }
}

/// Result of an XP physical-layer PCIe link speed transition (`NV_XP_PL_LINK_CONFIG_0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XpLinkSwitchOutcome {
    pub before: PcieSpeed,
    pub target: PcieSpeed,
    pub after: PcieSpeed,
    pub width: u8,
    pub changed: bool,
    pub saved_upstream_tls: Option<u32>,
    pub saved_registers: Option<[u32; 3]>,
}

/// Encodes `NV_XP_PL_LINK_CONFIG_0[19:18]` (`MAX_LINK_RATE`) for Gen1–Gen3
/// (Nouveau `nvkm/subdev/pci/gk104.c:132-143`, `gv100_link.rs:76-82`).
pub const fn xp_rate_bits(speed: PcieSpeed) -> Option<u32> {
    match speed {
        PcieSpeed::Gen1 => Some(0x0008_0000),
        PcieSpeed::Gen2 => Some(0x0004_0000),
        PcieSpeed::Gen3 => Some(0x0000_0000),
        PcieSpeed::Gen4 | PcieSpeed::Gen5 => None,
    }
}

/// Encodes `NV_XP_PL_LINK_CONFIG_0[22:20]` (`TARGET_LINK_WIDTH`) for standard PCIe widths
/// (`gv100_link.rs:83-91`).
pub const fn xp_width_bits(lanes: u8) -> Option<u32> {
    match lanes {
        1 => Some(0x0070_0000),
        2 => Some(0x0060_0000),
        4 => Some(0x0050_0000),
        8 => Some(0x0040_0000),
        16 => Some(0x0000_0000),
        _ => None,
    }
}

/// Decodes maximum XP-supported PCIe speed from `NV_XP_DL_MGR_0` (`0x8c1c0`) and
/// `NV_PBUS_PCIE_CAP` (`0x2241c`), matching Nouveau `nvkm/subdev/pci/{gk104,gf100}.c`.
pub fn decode_xp_max_speed(dl_mgr_0: u32, pbus_cap: u32) -> PcieSpeed {
    if dl_mgr_0 == u32::MAX || pbus_cap == u32::MAX {
        return PcieSpeed::Gen1;
    }
    if (pbus_cap & PBUS_PCIE_CAP_GEN2_FULL_MASK) != PBUS_PCIE_CAP_GEN2_FULL_MASK
        || (dl_mgr_0 & 0x4) == 0
    {
        return PcieSpeed::Gen1;
    }
    let hw_max = match (dl_mgr_0 >> 20) & 0x3 {
        0 => PcieSpeed::Gen3,
        1 => PcieSpeed::Gen2,
        _ => PcieSpeed::Gen1,
    };
    let adv_cap = match (dl_mgr_0 >> 16) & 0x3 {
        3 => PcieSpeed::Gen3,
        2 => PcieSpeed::Gen2,
        _ => PcieSpeed::Gen1,
    };
    hw_max.min(adv_cap)
}

/// Applies a pre-GSP (Kepler/Maxwell/Pascal/Volta XP-block) PCIe link-speed transition via
/// `NV_XP_PL_LINK_CONFIG_0` (`0x8c040`), integrating `#168`'s `force_pcie_gen` /
/// `force_pcie_gen_map`, upstream bridge `LNKCAP` clamping, and `LNKCTL2` save/restore.
///
/// - `req_gen == 0` with `auto_max == false`: untouched (`Ok(None)`, zero MMIO/bridge writes).
/// - `req_gen == 0` with `auto_max == true`: negotiates up to the intersection of hardware and
///   BIOS caps (`device_max`, `xve_lnkcap`, `upstream_max`, `xp_cap`, `xve_lnkctl2`, and
///   upstream `LNKCTL2.TLS`) without modifying upstream bridge `LNKCTL2` or downshifting.
/// - `req_gen == 1`: explicit Gen1 pin (no upstream `LNKCTL2` write; zero MMIO writes if already
///   Gen1; downshifts via XP if currently faster).
/// - `req_gen in 2..=5`: explicit `#168` override clamped to hardware caps (`Gen3`, `device_max`,
///   `xve_lnkcap`, `upstream_max`, `xp_cap`); raises upstream bridge `LNKCTL2.TLS` only when
///   lower than `target`, restoring it if XP training fails or on teardown.
/// - `req_gen == PCIE_GEN_NO_TOUCH`: explicit per-device opt-out, untouched.
/// - Other `req_gen > 5`: rejected (`Err(NvStatus(0x1f))`) without touching hardware.
#[allow(clippy::too_many_arguments)]
pub fn apply_xp_pcie_gen_override_with_upstream<R: RegisterIo>(
    req_gen: u32,
    auto_max: bool,
    device_max: PcieSpeed,
    upstream_raw: u32,
    get_upstream_tls: impl FnOnce() -> u32,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
    recovery: &mut Option<XpLinkSwitchOutcome>,
) -> Result<Option<XpLinkSwitchOutcome>, NvStatus> {
    if req_gen == PCIE_GEN_NO_TOUCH || (req_gen == 0 && !auto_max) {
        return Ok(None);
    }
    if req_gen > 5 {
        return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
    }
    if req_gen != 1 && upstream_raw != 0 && !(1..=6).contains(&upstream_raw) {
        return if req_gen == 0 {
            Ok(None)
        } else {
            Err(NvStatus(0x5b))
        };
    }
    let initial_cfg = wait_xp_idle(io, &mut delay_us)?;
    let lcs = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
    let xve_lnkcap = io.read32(NV_XVE_LINK_CAPABILITIES)?;
    let xve_lnkctl2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
    let dl_mgr_0 = io.read32(NV_XP_DL_MGR_0)?;
    let pbus_cap = io.read32(NV_PBUS_PCIE_CAP)?;
    if lcs == u32::MAX
        || xve_lnkcap == u32::MAX
        || xve_lnkctl2 == u32::MAX
        || dl_mgr_0 == u32::MAX
        || pbus_cap == u32::MAX
    {
        return Err(NvStatus(0x5b)); // NV_ERR_OPERATING_SYSTEM
    }
    let before = PcieSpeed::from_raw(((lcs >> 16) & 0xf) as u8).ok_or(NvStatus(0x40))?;
    let width = ((lcs >> 20) & 0x3f) as u8;
    let upstream_max = resolve_upstream_max_speed(upstream_raw, device_max);
    let ep_cap = PcieSpeed::from_raw((xve_lnkcap & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
    let xp_cap = decode_xp_max_speed(dl_mgr_0, pbus_cap);
    let hw_ceiling = PcieSpeed::Gen3
        .min(device_max)
        .min(ep_cap)
        .min(upstream_max)
        .min(xp_cap);
    let bif = PcieBifState::new(device_max.min(PcieSpeed::Gen3));

    let prev_upstream = get_upstream_tls();
    let target = if req_gen == 0 {
        if prev_upstream != 0 && !(1..=6).contains(&prev_upstream) {
            return Ok(None);
        }
        let xve_tls = PcieSpeed::from_raw((xve_lnkctl2 & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
        hw_ceiling
            .min(xve_tls)
            .min(resolve_upstream_max_speed(prev_upstream, hw_ceiling))
            .max(before)
    } else {
        PcieSpeed::from_u32(req_gen)
            .ok_or(NvStatus(0x1f))?
            .min(hw_ceiling)
    };
    if before == target {
        return Ok(Some(XpLinkSwitchOutcome {
            before,
            target,
            after: before,
            width,
            changed: false,
            saved_upstream_tls: None,
            saved_registers: None,
        }));
    }

    let registers = [
        initial_cfg,
        io.read32(NV_XVE_PRIV_XV_0)?,
        io.read32(NV_XP_DL_CYA_1)?,
    ];
    if registers.contains(&u32::MAX) {
        return Err(NvStatus(0x5b));
    }
    let mut saved = XpLinkSwitchOutcome {
        before,
        target,
        after: before,
        width,
        changed: true,
        saved_upstream_tls: None,
        saved_registers: Some(registers),
    };
    *recovery = Some(saved);
    if req_gen != 0
        && before < target
        && (1..=6).contains(&prev_upstream)
        && prev_upstream < target as u32
    {
        saved.saved_upstream_tls = Some(prev_upstream);
        *recovery = Some(saved);
        if set_upstream_tls(target as u32) != 0 {
            if set_upstream_tls(prev_upstream) == 0 {
                *recovery = None;
            }
            return Err(NvStatus(0x5b));
        }
    }
    match bif.switch_xp_link_speed(io, target, delay_us) {
        Ok(mut out) => {
            out.saved_upstream_tls = saved.saved_upstream_tls;
            out.saved_registers = saved.saved_registers;
            *recovery = Some(out);
            Ok(Some(out))
        }
        Err(status) => {
            if let Some(prev) = saved.saved_upstream_tls {
                if set_upstream_tls(prev) != 0 {
                    return Err(NvStatus(0x5b));
                }
            }
            Err(status)
        }
    }
}

/// Restores a previously changed XP PCIe link speed and any saved upstream bridge `LNKCTL2.TLS`.
pub fn restore_xp_pcie_link_with_upstream<R: RegisterIo>(
    saved: XpLinkSwitchOutcome,
    device_max: PcieSpeed,
    mut set_upstream_tls: impl FnMut(u32) -> i32,
    io: &mut R,
    mut delay_us: impl FnMut(u32),
) -> Result<XpLinkSwitchOutcome, NvStatus> {
    let bif = PcieBifState::new(device_max.min(PcieSpeed::Gen3));
    let res = bif.switch_xp_link_speed(io, saved.before, &mut delay_us);
    let mut cleanup = Ok(());
    if let Some([cfg, xv0, b8c0]) = saved.saved_registers {
        cleanup = wait_xp_idle(io, &mut delay_us)
            .and_then(|_| write_xp_verified(io, NV_XP_PL_LINK_CONFIG_0, cfg));
        let dl = write_xp_verified(io, NV_XP_DL_CYA_1, b8c0);
        let aspm = write_xp_verified(io, NV_XVE_PRIV_XV_0, xv0);
        cleanup = cleanup.and(dl).and(aspm);
    }
    if let Some(prev_tls) = saved.saved_upstream_tls {
        if set_upstream_tls(prev_tls) != 0 {
            return Err(NvStatus(0x5b));
        }
    }
    cleanup?;
    let out = res?;
    wait_xp_idle(io, &mut delay_us)?;
    let lcs = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
    if lcs == u32::MAX || (lcs >> 16) & 0xf != saved.before as u32 {
        return Err(NvStatus(0x65));
    }
    Ok(out)
}

fn write_xp_verified(io: &mut impl RegisterIo, reg: u32, value: u32) -> Result<(), NvStatus> {
    io.write32(reg, value)?;
    if io.read32(reg)? != value {
        return Err(NvStatus(0x5b));
    }
    Ok(())
}

fn wait_xp_idle(io: &mut impl RegisterIo, delay_us: &mut impl FnMut(u32)) -> Result<u32, NvStatus> {
    for _ in 0..200 {
        let cfg = io.read32(NV_XP_PL_LINK_CONFIG_0)?;
        if cfg != u32::MAX && cfg & XP_LINK_CONFIG_DIRECTIVE_MASK == 0 {
            return Ok(cfg);
        }
        delay_us(50);
    }
    Err(NvStatus(0x65))
}

/// PCIe Active State Power Management (ASPM) mode (`LINK_CONTROL[1:0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AspmMode {
    Disabled = 0,
    L0s = 1,
    L1 = 2,
    L0sL1 = 3,
}

/// Live PCIe link telemetry (`0x208018*` `NV2080_CTRL_CMD_BUS_GET_PCI_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieLinkStatus {
    pub speed: PcieSpeed,
    pub width: u8,
    pub aspm: AspmMode,
}

/// Per-GPU `OBJBIF` PCIe link & ASPM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieBifState {
    pub max_speed: PcieSpeed,
    pub aspm_l1_war_3729821: bool,
    pub disable_aspm_flags: u32,
}

impl Default for PcieBifState {
    fn default() -> Self {
        Self::new(PcieSpeed::Gen3)
    }
}

impl PcieBifState {
    pub const fn new(max_speed: PcieSpeed) -> Self {
        Self {
            max_speed,
            aspm_l1_war_3729821: false,
            disable_aspm_flags: 0,
        }
    }

    /// Reads current PCIe link speed, negotiated lane width, and ASPM mode from `NV_XVE_LINK_CONTROL_STATUS`.
    pub fn read_link_status(&self, io: &mut impl RegisterIo) -> Result<PcieLinkStatus, NvStatus> {
        let reg = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        let raw_speed = ((reg >> 16) & 0xf) as u8;
        let width = ((reg >> 20) & 0x3f) as u8;
        let aspm = match (reg & LINK_CTRL_ASPM_MASK) as u8 {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        };
        let speed = PcieSpeed::from_raw(raw_speed).unwrap_or(PcieSpeed::Gen1);
        Ok(PcieLinkStatus { speed, width, aspm })
    }

    /// Programs target PCIe generation in `NV_XVE_LINK_CONTROL_STATUS_2` and triggers link retrain.
    pub fn set_target_speed(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
    ) -> Result<(), NvStatus> {
        if target > self.max_speed {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let cur2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        let next2 = (cur2 & !0xf) | (target as u32);
        io.write32(NV_XVE_LINK_CONTROL_STATUS_2, next2)?;
        let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)
    }

    fn wait_for_link_training_clear(
        io: &mut impl RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), NvStatus> {
        for _ in 0..200 {
            let st = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            if (st & LINK_STATUS_TRAINING_BIT) == 0 {
                return Ok(());
            }
            delay_us(500);
        }
        Err(NvStatus(0x65)) // NV_ERR_TIMEOUT
    }

    fn retrain_to_effective_speed(
        &self,
        io: &mut impl RegisterIo,
        before: PcieSpeed,
        effective: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        let orig_lcs2 = io.read32(NV_XVE_LINK_CONTROL_STATUS_2)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS_2,
            (orig_lcs2 & !0xf) | (effective as u32),
        )?;
        let mut retrain_triggered = false;
        let result = (|| {
            let cur1 = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
            io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT)?;
            retrain_triggered = true;
            Self::wait_for_link_training_clear(io, &mut delay_us)?;
            let after = self.read_link_status(io)?.speed;
            Ok((before, after))
        })();
        if result.is_err() {
            // Once the target write succeeds, restore the original target on
            // any subsequent error; issue a rollback retrain strobe only if
            // restoring `orig_lcs2` succeeded and a retrain was already kicked off.
            if io.write32(NV_XVE_LINK_CONTROL_STATUS_2, orig_lcs2).is_ok() && retrain_triggered {
                if let Ok(cur1) = io.read32(NV_XVE_LINK_CONTROL_STATUS) {
                    let _ = io.write32(NV_XVE_LINK_CONTROL_STATUS, cur1 | LINK_CTRL_RETRAIN_BIT);
                }
            }
        }
        result
    }

    /// Forces a target PCIe generation (`#168`: mining card Gen1->Gen2 / legacy host Gen3),
    /// clamping to `min(self.max_speed, upstream_max)`, polling `LINK_STATUS_TRAINING_BIT` to
    /// completion, and attempting to restore the original target on subsequent failure.
    pub fn force_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        let before = self.read_link_status(io)?.speed;
        let effective = requested.min(self.max_speed).min(upstream_max);
        if before >= effective {
            return Ok((before, before));
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
    }

    /// Transitions the PCIe link in EITHER direction (`Gen3 -> Gen1` on P8 idle or
    /// `Gen1 -> Gen3` on wake, `#397`), clamping to `min(self.max_speed, upstream_max)`.
    /// Also returns the single baseline speed read on entry (`Some(before)`) when a
    /// subsequent step fails so callers never lose the restoration baseline.
    pub fn transition_link_speed_with_retrain_tracked(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), (NvStatus, Option<PcieSpeed>)> {
        let lcs0 = io
            .read32(NV_XVE_LINK_CONTROL_STATUS)
            .map_err(|st| (st, None))?;
        let entry_speed =
            PcieSpeed::from_raw(((lcs0 >> 16) & 0xf) as u8).unwrap_or(PcieSpeed::Gen1);
        let effective = requested.min(self.max_speed).min(upstream_max);
        let before = if (lcs0 & LINK_STATUS_TRAINING_BIT) != 0 {
            // Never report a no-op match or mid-training baseline while an earlier
            // (e.g. rollback) retrain is still in flight: wait for training to settle
            // and use the settled pre-change speed as `before`.
            Self::wait_for_link_training_clear(io, &mut delay_us)
                .map_err(|st| (st, Some(entry_speed)))?;
            self.read_link_status(io)
                .map_err(|st| (st, Some(entry_speed)))?
                .speed
        } else {
            entry_speed
        };
        if before == effective {
            return Ok((before, before));
        }
        self.retrain_to_effective_speed(io, before, effective, delay_us)
            .map(|(_, after)| (before, after))
            .map_err(|st| (st, Some(before)))
    }

    /// Transitions the PCIe link in EITHER direction (`Gen3 -> Gen1` on P8 idle or
    /// `Gen1 -> Gen3` on wake, `#397`), clamping to `min(self.max_speed, upstream_max)`.
    pub fn transition_link_speed_with_retrain(
        &self,
        io: &mut impl RegisterIo,
        requested: PcieSpeed,
        upstream_max: PcieSpeed,
        delay_us: impl FnMut(u32),
    ) -> Result<(PcieSpeed, PcieSpeed), NvStatus> {
        self.transition_link_speed_with_retrain_tracked(io, requested, upstream_max, delay_us)
            .map_err(|(st, _)| st)
    }

    /// Switches PCIe Gen1–Gen3 link speed through the GPU's XP physical layer
    /// (`NV_XP_PL_LINK_CONFIG_0` `0x8c040` LTSSM `CHANGE_SPEED` directive), masking ASPM
    /// CYAs (`0x88150`) and setting `0x8b8c0` bit 2 for the duration of the transition.
    /// Restores temporary controls and the original rate/width on failure once XP is idle.
    /// Pending directives fail closed; callers retain recovery state (`gv100_link.rs:46-148`,
    /// Nouveau `nvkm/subdev/pci/gk104.c:127-147`).
    pub fn switch_xp_link_speed(
        &self,
        io: &mut impl RegisterIo,
        target: PcieSpeed,
        mut delay_us: impl FnMut(u32),
    ) -> Result<XpLinkSwitchOutcome, NvStatus> {
        if target > self.max_speed {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let rate_bits = xp_rate_bits(target).ok_or(NvStatus(0x1f))?;
        let initial_cfg = wait_xp_idle(io, &mut delay_us)?;
        let lcs = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        if lcs == u32::MAX {
            return Err(NvStatus(0x5b)); // NV_ERR_OPERATING_SYSTEM
        }
        let before = PcieSpeed::from_raw(((lcs >> 16) & 0xf) as u8).ok_or(NvStatus(0x40))?;
        let width = ((lcs >> 20) & 0x3f) as u8;
        let width_bits = xp_width_bits(width).ok_or(NvStatus(0x40))?;
        if before == target {
            return Ok(XpLinkSwitchOutcome {
                before,
                target,
                after: before,
                width,
                changed: false,
                saved_upstream_tls: None,
                saved_registers: None,
            });
        }

        let saved_xv0 = io.read32(NV_XVE_PRIV_XV_0)?;
        let saved_b8c0 = io.read32(NV_XP_DL_CYA_1)?;
        if saved_xv0 == u32::MAX || saved_b8c0 == u32::MAX {
            return Err(NvStatus(0x5b));
        }

        let switch_res: Result<(PcieSpeed, u8), NvStatus> = (|| {
            io.write32(NV_XVE_PRIV_XV_0, saved_xv0 | XVE_PRIV_XV_0_CYA_ASPM_MASK)?;
            io.write32(NV_XP_DL_CYA_1, saved_b8c0 | XP_DL_CYA_1_SPEED_CHANGE_BIT)?;
            let target_cfg = (initial_cfg
                & !(XP_LINK_CONFIG_MAX_LINK_RATE_MASK | XP_LINK_CONFIG_TARGET_WIDTH_MASK))
                | rate_bits
                | width_bits;
            let mut written = false;
            for _ in 0..200 {
                io.write32(NV_XP_PL_LINK_CONFIG_0, target_cfg)?;
                let actual = io.read32(NV_XP_PL_LINK_CONFIG_0)?;
                if actual == target_cfg {
                    written = true;
                    break;
                }
                delay_us(50);
            }
            if !written {
                return Err(NvStatus(0x65));
            }

            let trigger = (target_cfg & !XP_LINK_CONFIG_DIRECTIVE_MASK)
                | XP_LINK_CONFIG_DIRECTIVE_CHANGE_SPEED;
            let mut observed = before;
            let mut reached = false;
            let mut final_width = width;
            for _ in 0..11 {
                wait_xp_idle(io, &mut delay_us)?;
                io.write32(NV_XP_PL_LINK_CONFIG_0, trigger)?;
                let mut settled = false;
                for _ in 0..1000 {
                    let v = io.read32(NV_XP_PL_LINK_CONFIG_0)?;
                    if v != u32::MAX && (v & XP_LINK_CONFIG_DIRECTIVE_MASK) == 0 {
                        settled = true;
                        break;
                    }
                    delay_us(50);
                }
                if !settled {
                    return Err(NvStatus(0x65));
                }
                let st = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
                if st != u32::MAX {
                    if let Some(spd) = PcieSpeed::from_raw(((st >> 16) & 0xf) as u8) {
                        observed = spd;
                        if spd == target {
                            final_width = ((st >> 20) & 0x3f) as u8;
                            reached = true;
                            break;
                        }
                    }
                }
            }
            if !reached {
                return Err(NvStatus(0x65));
            }
            Ok((observed, final_width))
        })();

        let dl_restore = write_xp_verified(io, NV_XP_DL_CYA_1, saved_b8c0);
        let aspm_restore = write_xp_verified(io, NV_XVE_PRIV_XV_0, saved_xv0);
        let rollback = if switch_res.is_err() || dl_restore.is_err() || aspm_restore.is_err() {
            wait_xp_idle(io, &mut delay_us)
                .and_then(|_| write_xp_verified(io, NV_XP_PL_LINK_CONFIG_0, initial_cfg))
        } else {
            Ok(())
        };
        rollback.and(dl_restore).and(aspm_restore)?;
        let (after, final_width) = switch_res?;
        Ok(XpLinkSwitchOutcome {
            before,
            target,
            after,
            width: final_width,
            changed: after != before,
            saved_upstream_tls: None,
            saved_registers: None,
        })
    }

    /// Configures PCIe ASPM mode while respecting `RMDisableGpuASPMFlags` and `RMAspmL1War3729821`.
    pub fn configure_aspm(
        &self,
        io: &mut impl RegisterIo,
        requested: AspmMode,
    ) -> Result<AspmMode, NvStatus> {
        let mut bits = requested as u32;
        if self.aspm_l1_war_3729821 || (self.disable_aspm_flags & 0x2) != 0 {
            bits &= !0x2; // mask L1
        }
        if (self.disable_aspm_flags & 0x1) != 0 {
            bits &= !0x1; // mask L0s
        }
        let cur = io.read32(NV_XVE_LINK_CONTROL_STATUS)?;
        io.write32(
            NV_XVE_LINK_CONTROL_STATUS,
            (cur & !LINK_CTRL_ASPM_MASK) | bits,
        )?;
        Ok(match bits {
            1 => AspmMode::L0s,
            2 => AspmMode::L1,
            3 => AspmMode::L0sL1,
            _ => AspmMode::Disabled,
        })
    }
}

/// `NV_XVE_LINK_CAP_2_MIRROR` is the BAR0 mirror of the PCIe `LnkCap2` register
/// (XVE mirror base `0x0008_8000` + PCIe capability offsets `0x0C` LnkCap / `0x2C` LnkCap2).
/// The register set below is the community P104/P106 Pascal Gen2 flow
/// (`DaZuiZZZZ/P106-Unlock-Gen2` `src/P106Gen2x4.cs`, `skbskhud/p104-unlock-v3`), `[D]`
/// community decode rather than a stock RM symbol. The closed 580.178.04 driver has no
/// equivalent declaration-latch sequence: in its `nv-kernel.o_binary`
/// (sha256 `5269a23f…`) the only XVE writers of `0x8841c` are `_nv017281rm` (0x105ae0)
/// and `_nv017283rm` (0x10cc10); they program the word for their own link transitions
/// with masks on bits 13/14/16..23/29..31 (`0xC0006000`, `0xBFFFDFFF`, `0xFFF0FFFF`,
/// `0xFF8FFFFF`, `0xC0000000`, …), never the latch bits 11/12/14/15
/// (`0xA800` set / `0x5000` clear) used here; stock never writes `0x8872c` (LTSSM) and
/// changes the mirrored `LnkCtl2` `0x880a8` instead of the `0x8e110`/`0x8e120` XP3G
/// override pair. The latch therefore stays an opt-in community decode, not a stock
/// derivation: mining Pascal VBIOS leaves the endpoint declaring 2.5 GT/s only
/// (`LnkCap2` SLSV = `0x02`), so any XVE/XP retrain is clamped at Gen1 until the
/// declaration is written. `[O]` verified on P106-090 (GP106): the latch turns
/// `LnkCap2` `0x02 -> 0x06` (2.5 + 5.0 GT/s) and the 5.0 GT/s request trains `LnkSta`
/// from 2.5 GT/s x4 to 5.0 GT/s x4.
pub const NV_XVE_LINK_CAP_2_MIRROR: u32 = 0x0008_80A4;
/// `NV_XVE_PRIV_MISC_1` declaration latch: set bits 11/13/15, clear 12/14 (bit 15 is the
/// Gen2 declaration latch across resets).
pub const NV_XVE_PRIV_MISC_1: u32 = 0x0008_841C;
/// `NV_VSEC_HIER`: clear bit 12, set bit 0 as part of the latch.
pub const NV_VSEC_HIER: u32 = 0x0008_8610;
/// XP LTSSM control register: write `6` after the latch.
pub const NV_XP_LTSSM_CONTROL: u32 = 0x0008_872C;
/// `NV_XP_LINK_CONFIG_0`: `SPEED[19:18]` (0 = 8 GT/s, 1 = 5.0 GT/s, 2 = 2.5 GT/s), bit 0 request.
pub const NV_XP_LINK_CONFIG_0: u32 = 0x0008_C040;
/// XP3G override / value registers used by the declaration latch.
pub const NV_XP3G_OVR0: u32 = 0x0008_E110;
pub const NV_XP3G_OVR3: u32 = 0x0008_E11C;
pub const NV_XP3G_VAL0: u32 = 0x0008_E120;
pub const NV_XP3G_VAL3: u32 = 0x0008_E12C;

const LNK_CAP2_SLSV_2_5: u32 = 1 << 1;
const LNK_CAP2_SLSV_5_0: u32 = 1 << 2;
const PRIV_MISC1_SET: u32 = (1 << 11) | (1 << 13) | (1 << 15);
const PRIV_MISC1_CLEAR: u32 = (1 << 12) | (1 << 14);
const VSEC_HIER_CLEAR: u32 = 1 << 12;
const VSEC_HIER_SET: u32 = 1;
const LTSSM_DECLARATION: u32 = 6;
const LINK_CONFIG_SPEED_MASK: u32 = 0x3 << 18;
const LINK_CONFIG_SPEED_5_0: u32 = 1 << 18;
const LINK_CONFIG_REQUEST: u32 = 1;
const XP3G_OVR0_VALUE: u32 = 1;
const XP3G_OVR3_VALUE: u32 = 4;
const XP3G_VAL0_VALUE: u32 = 0;
const XP3G_VAL3_VALUE: u32 = 0x0020_0000;

/// BAR0 values captured before the Gen2 declaration latch so teardown can restore them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieGen2Backup {
    pub priv_misc1: u32,
    pub vsec_hier: u32,
    pub ltssm: u32,
    pub link_config0: u32,
    pub xp3g_ovr0: u32,
    pub xp3g_ovr3: u32,
    pub xp3g_val0: u32,
    pub xp3g_val3: u32,
}

/// Outcome of [`unlock_gen2_declaration`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcieGen2Unlock {
    /// The endpoint already declares 5.0 GT/s in `LnkCap2` (or declares no 2.5 GT/s at
    /// all): nothing was written.
    AlreadyDeclared,
    /// Declaration latched and 5.0 GT/s requested; `backup` restores the BAR0 registers.
    Unlocked(PcieGen2Backup),
}

/// Per-GPU-instance recovery record retained from the Gen2 declaration latch until
/// runtime teardown (or a retry) confirms the pre-change state is restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcieGen2Retained {
    /// BAR0 declaration registers captured before the latch.
    pub backup: PcieGen2Backup,
    /// Original `LnkCtl2.TLS` target of the GPU endpoint (1..=5).
    pub gpu_tls: u32,
    /// Original `LnkCtl2.TLS` target of the upstream bridge, or 0 when no PCIe bridge exists.
    pub upstream_tls: u32,
    /// Effective link speed code read from `NV_XVE_LINK_CONTROL_STATUS` before the latch.
    pub orig_speed: u32,
    /// Identity of the upstream PCIe bridge whose `LnkCtl2` target was captured
    /// (0 = no PCIe bridge existed at capture). Restore refuses to replay the bridge
    /// target into a different bridge.
    pub upstream_key: u64,
}

/// Reads the pre-change BAR0 declaration snapshot without writing any register.
/// Returns `Ok(None)` when the endpoint already declares 5.0 GT/s (or declares no 2.5 GT/s
/// at all), i.e. there is nothing to latch.
pub fn read_gen2_backup<R: RegisterIo>(io: &mut R) -> Result<Option<PcieGen2Backup>, NvStatus> {
    let cap2 = io.read32(NV_XVE_LINK_CAP_2_MIRROR)?;
    if (cap2 & LNK_CAP2_SLSV_2_5) == 0 || (cap2 & LNK_CAP2_SLSV_5_0) != 0 {
        return Ok(None);
    }
    Ok(Some(PcieGen2Backup {
        priv_misc1: io.read32(NV_XVE_PRIV_MISC_1)?,
        vsec_hier: io.read32(NV_VSEC_HIER)?,
        ltssm: io.read32(NV_XP_LTSSM_CONTROL)?,
        link_config0: io.read32(NV_XP_LINK_CONFIG_0)?,
        xp3g_ovr0: io.read32(NV_XP3G_OVR0)?,
        xp3g_ovr3: io.read32(NV_XP3G_OVR3)?,
        xp3g_val0: io.read32(NV_XP3G_VAL0)?,
        xp3g_val3: io.read32(NV_XP3G_VAL3)?,
    }))
}

/// Writes the Gen2 declaration latch using a previously captured [`PcieGen2Backup`].
/// The caller must have retained `backup` before this call so a failed rollback here
/// keeps a recovery record. On a latch readback that does not keep bit 15, this rolls
/// the captured registers back and fails with `NV_ERR_NOT_SUPPORTED` (0x56).
pub fn latch_gen2_declaration<R: RegisterIo>(
    io: &mut R,
    backup: &PcieGen2Backup,
) -> Result<(), NvStatus> {
    let result = (|| {
        io.write32(NV_XP3G_OVR0, XP3G_OVR0_VALUE)?;
        io.write32(NV_XP3G_OVR3, XP3G_OVR3_VALUE)?;
        io.write32(NV_XP3G_VAL0, XP3G_VAL0_VALUE)?;
        io.write32(NV_XP3G_VAL3, XP3G_VAL3_VALUE)?;
        let want_priv = (backup.priv_misc1 | PRIV_MISC1_SET) & !PRIV_MISC1_CLEAR;
        io.write32(NV_XVE_PRIV_MISC_1, want_priv)?;
        if io.read32(NV_XVE_PRIV_MISC_1)? & (1 << 15) == 0 {
            return Err(NvStatus(0x56));
        }
        io.write32(
            NV_VSEC_HIER,
            (backup.vsec_hier & !VSEC_HIER_CLEAR) | VSEC_HIER_SET,
        )?;
        io.write32(NV_XP_LTSSM_CONTROL, LTSSM_DECLARATION)?;
        let link = (backup.link_config0 & !LINK_CONFIG_SPEED_MASK)
            | LINK_CONFIG_SPEED_5_0
            | LINK_CONFIG_REQUEST;
        io.write32(NV_XP_LINK_CONFIG_0, link)?;
        // The persistent speed field must read back as 5.0 GT/s; the request strobe in
        // bit 0 self-clears after sampling and is not required to stay set.
        let readback = io.read32(NV_XP_LINK_CONFIG_0)?;
        if (readback & LINK_CONFIG_SPEED_MASK) != LINK_CONFIG_SPEED_5_0 {
            return Err(NvStatus(0x56));
        }
        Ok(())
    })();
    if let Err(err) = result {
        let _ = restore_gen2_unlock(io, backup);
        return Err(err);
    }
    Ok(())
}

/// Latches the PCIe Gen2 capability declaration on pre-GSP Pascal cards whose VBIOS
/// advertises 2.5 GT/s only, and requests 5.0 GT/s in `NV_XP_LINK_CONFIG_0`.
///
/// The caller still has to program `LnkCtl2.TLS = 2` on the GPU and the upstream bridge
/// and trigger the retrain; this function only changes the GPU's BAR0 XVE/XP registers.
/// Register read/write errors propagate; a latch readback that does not keep bit 15 rolls
/// the captured registers back and fails with `NV_ERR_NOT_SUPPORTED` (0x56).
pub fn unlock_gen2_declaration<R: RegisterIo>(io: &mut R) -> Result<PcieGen2Unlock, NvStatus> {
    let Some(backup) = read_gen2_backup(io)? else {
        return Ok(PcieGen2Unlock::AlreadyDeclared);
    };
    latch_gen2_declaration(io, &backup)?;
    Ok(PcieGen2Unlock::Unlocked(backup))
}

/// Writes one captured BAR0 declaration register back and verifies the value by
/// readback before the restore may be declared complete. `mask` ignores self-clearing
/// strobe bits (the `NV_XP_LINK_CONFIG_0` request bit clears itself after sampling).
/// An acknowledged write that leaves the register unchanged is a failed restore
/// (`NV_ERR_NOT_SUPPORTED`, 0x56), so the caller keeps the recovery record pending.
fn restore_gen2_word<R: RegisterIo>(
    io: &mut R,
    offset: u32,
    value: u32,
    mask: u32,
) -> Result<(), NvStatus> {
    io.write32(offset, value)?;
    let readback = io.read32(offset)?;
    if (readback & mask) != (value & mask) {
        return Err(NvStatus(0x56));
    }
    Ok(())
}

/// Restores the BAR0 registers captured by [`unlock_gen2_declaration`] and verifies
/// each restored word by readback (masked only for the self-clearing request strobe in
/// `NV_XP_LINK_CONFIG_0`). The caller then puts `LnkCtl2.TLS` and the retrain back to
/// their saved targets and clears the record only if both restore steps are confirmed.
pub fn restore_gen2_unlock<R: RegisterIo>(
    io: &mut R,
    backup: &PcieGen2Backup,
) -> Result<(), NvStatus> {
    restore_gen2_word(io, NV_XP3G_OVR0, backup.xp3g_ovr0, u32::MAX)?;
    restore_gen2_word(io, NV_XP3G_OVR3, backup.xp3g_ovr3, u32::MAX)?;
    restore_gen2_word(io, NV_XP3G_VAL0, backup.xp3g_val0, u32::MAX)?;
    restore_gen2_word(io, NV_XP3G_VAL3, backup.xp3g_val3, u32::MAX)?;
    restore_gen2_word(io, NV_XVE_PRIV_MISC_1, backup.priv_misc1, u32::MAX)?;
    restore_gen2_word(io, NV_VSEC_HIER, backup.vsec_hier, u32::MAX)?;
    restore_gen2_word(io, NV_XP_LTSSM_CONTROL, backup.ltssm, u32::MAX)?;
    restore_gen2_word(
        io,
        NV_XP_LINK_CONFIG_0,
        backup.link_config0,
        !LINK_CONFIG_REQUEST,
    )?;
    Ok(())
}

/// Readback-verification for retiring a recovery record whose card was lost and
/// reappeared: true only when the card's own BAR0 declaration registers already
/// equal the pre-latch `backup` (masked only for the self-clearing request strobe)
/// and the link is settled at `orig_speed` (no training in progress, effective
/// speed equal). A changed PCI address is never treated as proof of restoration.
pub fn gen2_declaration_is_restored<R: RegisterIo>(
    io: &mut R,
    backup: &PcieGen2Backup,
    orig_speed: u32,
) -> bool {
    if !(1..=5).contains(&orig_speed) {
        return false;
    }
    let word = |io: &mut R, offset: u32, value: u32, mask: u32| -> bool {
        matches!(io.read32(offset), Ok(read) if (read & mask) == (value & mask))
    };
    if !word(io, NV_XP3G_OVR0, backup.xp3g_ovr0, u32::MAX)
        || !word(io, NV_XP3G_OVR3, backup.xp3g_ovr3, u32::MAX)
        || !word(io, NV_XP3G_VAL0, backup.xp3g_val0, u32::MAX)
        || !word(io, NV_XP3G_VAL3, backup.xp3g_val3, u32::MAX)
        || !word(io, NV_XVE_PRIV_MISC_1, backup.priv_misc1, u32::MAX)
        || !word(io, NV_VSEC_HIER, backup.vsec_hier, u32::MAX)
        || !word(io, NV_XP_LTSSM_CONTROL, backup.ltssm, u32::MAX)
        || !word(
            io,
            NV_XP_LINK_CONFIG_0,
            backup.link_config0,
            !LINK_CONFIG_REQUEST,
        )
    {
        return false;
    }
    matches!(
        io.read32(NV_XVE_LINK_CONTROL_STATUS),
        Ok(status)
            if (status & LINK_STATUS_TRAINING_BIT) == 0
                && ((status >> 16) & 0xf) == orig_speed
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_rates_preserve_gen1_precision_and_whole_gts() {
        for (speed, mt_s, gt_s) in [
            (PcieSpeed::Gen1, 2_500, 2),
            (PcieSpeed::Gen2, 5_000, 5),
            (PcieSpeed::Gen3, 8_000, 8),
            (PcieSpeed::Gen4, 16_000, 16),
            (PcieSpeed::Gen5, 32_000, 32),
        ] {
            assert_eq!(speed.mega_transfers_per_second(), mt_s);
            assert_eq!(speed.gts(), gt_s);
        }
    }

    struct MockBifRegs {
        lcs: u32,
        lcs2: u32,
    }

    impl RegisterIo for MockBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => Ok(self.lcs),
                NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.lcs = value,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2 = value,
                _ => {}
            }
            Ok(())
        }
    }

    struct FaultBifRegs {
        inner: MockBifRegs,
        fail_at: usize,
        calls: usize,
        rollback_writes: usize,
        fail_rollback: bool,
    }

    impl FaultBifRegs {
        fn new(fail_at: usize) -> Self {
            Self {
                inner: MockBifRegs {
                    lcs: (16 << 20) | (1 << 16),
                    lcs2: 0xa1,
                },
                fail_at,
                calls: 0,
                rollback_writes: 0,
                fail_rollback: false,
            }
        }
        fn check(&mut self) -> Result<(), NvStatus> {
            self.calls += 1;
            if self.calls == self.fail_at {
                Err(NvStatus(0x56))
            } else {
                Ok(())
            }
        }
    }

    impl RegisterIo for FaultBifRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.check()?;
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.check()?;
            if offset == NV_XVE_LINK_CONTROL_STATUS_2 && value == 0xa1 {
                self.rollback_writes += 1;
                if self.fail_rollback {
                    return Err(NvStatus(0x1f));
                }
            }
            self.inner.write32(offset, value)
        }
    }

    #[test]
    fn retrain_restores_endpoint_target_after_register_errors() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // LCS read, retrain write, first poll read, final status read.
        for fail_at in 4..=7 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err(NvStatus(0x56)),
            );
            assert_eq!(regs.inner.lcs2, 0xa1, "failure at operation {fail_at}");
            assert_eq!(regs.rollback_writes, 1);
        }
    }

    #[test]
    fn retrain_preserves_original_error_if_rollback_also_fails() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let mut regs = FaultBifRegs::new(6);
        regs.fail_rollback = true;
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {},),
            Err(NvStatus(0x56)),
        );
        assert_eq!(regs.rollback_writes, 1);
    }

    #[test]
    fn retrain_does_not_rollback_before_target_write_succeeds() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for fail_at in 1..=3 {
            let mut regs = FaultBifRegs::new(fail_at);
            assert_eq!(
                bif.force_link_speed_with_retrain(
                    &mut regs,
                    PcieSpeed::Gen3,
                    PcieSpeed::Gen3,
                    |_| {},
                ),
                Err(NvStatus(0x56)),
            );
            assert_eq!(regs.inner.lcs2, 0xa1);
            assert_eq!(regs.rollback_writes, 0);
        }
    }

    #[test]
    fn retrain_register_failure_restores_endpoint_and_bridge_targets() {
        let mut regs = FaultBifRegs::new(7);
        let mut bridge_tls = 1u32;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || 1,
            |v| {
                bridge_tls = v;
                0
            },
            &mut regs,
            |_| {},
        );
        assert_eq!(res, None);
        assert_eq!(bridge_tls, 1);
        assert_eq!(regs.inner.lcs2, 0xa1);
        assert_eq!(regs.rollback_writes, 1);
    }

    #[test]
    fn bif_reads_gen3_x16_switches_speed_and_applies_aspm_war() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (3 << 16), // Gen3 x16
            lcs2: 3,
        };
        let mut bif = PcieBifState::new(PcieSpeed::Gen3);
        let st = bif.read_link_status(&mut regs).unwrap();
        assert_eq!(st.speed, PcieSpeed::Gen3);
        assert_eq!(st.width, 16);

        assert_eq!(
            bif.set_target_speed(&mut regs, PcieSpeed::Gen4),
            Err(NvStatus(0x1f))
        );
        bif.set_target_speed(&mut regs, PcieSpeed::Gen1).unwrap();
        assert_eq!(regs.lcs2 & 0xf, 1);
        assert_ne!(regs.lcs & LINK_CTRL_RETRAIN_BIT, 0);

        bif.aspm_l1_war_3729821 = true;
        let eff = bif.configure_aspm(&mut regs, AspmMode::L0sL1).unwrap();
        assert_eq!(eff, AspmMode::L0s); // L1 masked by WAR 3729821
    }

    #[test]
    fn force_link_speed_upgrades_gen1_to_gen2_and_rolls_back_on_timeout() {
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16), // Gen1 x16
            lcs2: 1,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        let (before, _after) = bif
            .force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen2, PcieSpeed::Gen2, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Stuck LINK_STATUS_TRAINING_BIT must time out and roll back lcs2.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        assert_eq!(
            bif.force_link_speed_with_retrain(&mut stuck, PcieSpeed::Gen3, PcieSpeed::Gen3, |_| {}),
            Err(NvStatus(0x65))
        );
        assert_eq!(stuck.lcs2 & 0xf, 1);
    }

    #[test]
    fn upstream_cap_clamps_target_and_per_bdf_map_overrides_global() {
        // Upstream root port advertising Gen2 clamps a Gen4 request safely to Gen2 (#168).
        assert_eq!(
            resolve_upstream_max_speed(6, PcieSpeed::Gen3),
            PcieSpeed::Gen5
        );
        let upstream = resolve_upstream_max_speed(2, PcieSpeed::Gen4);
        assert_eq!(upstream, PcieSpeed::Gen2);
        assert_eq!(
            resolve_upstream_max_speed(0, PcieSpeed::Gen3),
            PcieSpeed::Gen3
        );
        assert_eq!(
            resolve_upstream_max_speed(99, PcieSpeed::Gen3),
            PcieSpeed::Gen3
        );

        let mut regs = MockBifRegs {
            lcs: (4 << 20) | (1 << 16), // Gen1 x4 mining card
            lcs2: 1,
        };
        let bif = PcieBifState::new(PcieSpeed::Gen4);
        let (before, _) = bif
            .force_link_speed_with_retrain(&mut regs, PcieSpeed::Gen4, upstream, |_| {})
            .unwrap();
        assert_eq!(before, PcieSpeed::Gen1);
        assert_eq!(regs.lcs2 & 0xf, 2);

        // Per-BDF force_pcie_gen_map overrides global setting, including explicit '=0' opt-out.
        let map = b"0000:01:00.0=2, 02:00.0=0, 0001:81:00.0=3";
        assert_eq!(effective_pcie_gen_for_bdf(3, map, 0, 0x01, 0, 0), 2);
        assert_eq!(
            effective_pcie_gen_for_bdf(3, map, 0, 0x02, 0, 0),
            PCIE_GEN_NO_TOUCH
        );
        assert_eq!(effective_pcie_gen_for_bdf(0, map, 1, 0x81, 0, 0), 3);
        assert_eq!(effective_pcie_gen_for_bdf(2, map, 0, 0x03, 0, 0), 2);
    }

    #[test]
    fn override_rejects_u32_overflow_and_restores_upstream_tls_on_retrain_timeout() {
        // Out-of-range u32 (258 -> 2 if truncated to u8) must be rejected without touching regs.
        let mut regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut upstream_tls = 1u32;
        let mut writes = 0u32;
        let init_tls = upstream_tls;
        let res = apply_pcie_gen_override_with_upstream(
            258,
            PcieSpeed::Gen3,
            3,
            || init_tls,
            |v| {
                upstream_tls = v;
                writes += 1;
                0
            },
            &mut regs,
            |_| {},
        );
        assert_eq!(res, None);
        assert_eq!(writes, 0);
        assert_eq!(upstream_tls, 1);
        assert_eq!(regs.lcs2, 1);

        // Link already running faster than effective target (e.g. Gen5 with Gen4 device_max)
        // must not lower the upstream bridge target speed.
        let mut gen5_regs = MockBifRegs {
            lcs: (16 << 20) | (5 << 16), // Gen5 x16
            lcs2: 5,
        };
        let mut gen5_upstream_tls = 5u32;
        let mut gen5_writes = 0u32;
        let gen5_res = apply_pcie_gen_override_with_upstream(
            5,
            PcieSpeed::Gen4,
            5,
            || 5,
            |v| {
                gen5_upstream_tls = v;
                gen5_writes += 1;
                0
            },
            &mut gen5_regs,
            |_| {},
        );
        assert_eq!(
            gen5_res,
            Some((PcieSpeed::Gen5, PcieSpeed::Gen4, PcieSpeed::Gen5))
        );
        assert_eq!(gen5_writes, 0);
        assert_eq!(gen5_upstream_tls, 5);
        assert_eq!(gen5_regs.lcs2, 5);

        // Timed-out retrain must roll back both GPU lcs2 and upstream bridge TLS to Gen1.
        let mut stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let mut bridge_tls = 1u32;
        let init_bridge = bridge_tls;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || init_bridge,
            |v| {
                bridge_tls = v;
                0
            },
            &mut stuck,
            |_| {},
        );
        assert_eq!(res, None);
        assert_eq!(stuck.lcs2 & 0xf, 1);
        assert_eq!(bridge_tls, 1);

        // Successful retrain retains the new upstream bridge TLS.
        let mut ok_regs = MockBifRegs {
            lcs: (16 << 20) | (1 << 16),
            lcs2: 1,
        };
        let mut ok_bridge_tls = 1u32;
        let init_ok_bridge = ok_bridge_tls;
        let res = apply_pcie_gen_override_with_upstream(
            3,
            PcieSpeed::Gen3,
            3,
            || init_ok_bridge,
            |v| {
                ok_bridge_tls = v;
                0
            },
            &mut ok_regs,
            |_| {},
        );
        assert!(res.is_some());
        assert_eq!(ok_bridge_tls, 3);
        assert_eq!(ok_regs.lcs2 & 0xf, 3);
    }

    struct MockXpRegs {
        pbus_cap: u32,
        lnkcap: u32,
        lcs: u32,
        lcs2: u32,
        xv0: u32,
        b8c0: u32,
        link_cfg0: u32,
        dl_mgr0: u32,
        train_to: Option<u32>,
        stuck_directive: bool,
        writes: usize,
        saw_aspm_masked: bool,
        saw_b8c0_bit2: bool,
        saw_trigger: bool,
        triggers: usize,
        fail_read_after_write: bool,
        fail_write: Option<(u32, u32)>,
        reject_cfg: bool,
        reject_write: Option<(u32, u32)>,
        fail_read_at: Option<(u32, usize)>,
        pending_completion: Option<(usize, u32)>,
    }

    impl MockXpRegs {
        fn gp102_gen1_x16() -> Self {
            Self {
                pbus_cap: 0x0000_0081,
                lnkcap: 0x0045_3d03,
                lcs: 0x1101_0140,
                lcs2: 0x001f_0003,
                xv0: 0xe000_0015,
                b8c0: 0x0064_0003,
                link_cfg0: 0x8008_5800,
                dl_mgr0: 0x0003_0036,
                train_to: None,
                stuck_directive: false,
                writes: 0,
                saw_aspm_masked: false,
                saw_b8c0_bit2: false,
                saw_trigger: false,
                triggers: 0,
                fail_read_after_write: false,
                fail_write: None,
                reject_cfg: false,
                reject_write: None,
                fail_read_at: None,
                pending_completion: None,
            }
        }
    }

    impl RegisterIo for MockXpRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.fail_read_at == Some((offset, self.writes)) {
                self.fail_read_at = None;
                return Err(NvStatus(0x5b));
            }
            if self.fail_read_after_write && self.writes >= 3 && offset == NV_XP_PL_LINK_CONFIG_0 {
                self.fail_read_after_write = false;
                return Err(NvStatus(0x5b));
            }
            if offset == NV_XP_PL_LINK_CONFIG_0 {
                if let Some((remaining, speed)) = self.pending_completion {
                    if remaining == 0 {
                        self.link_cfg0 &= !XP_LINK_CONFIG_DIRECTIVE_MASK;
                        self.lcs = (self.lcs & !(0xf << 16)) | (speed << 16);
                        self.pending_completion = None;
                    } else {
                        self.pending_completion = Some((remaining - 1, speed));
                    }
                }
            }
            Ok(match offset {
                NV_PBUS_PCIE_CAP => self.pbus_cap,
                NV_XVE_LINK_CAPABILITIES => self.lnkcap,
                NV_XVE_LINK_CONTROL_STATUS => self.lcs,
                NV_XVE_LINK_CONTROL_STATUS_2 => self.lcs2,
                NV_XVE_PRIV_XV_0 => self.xv0,
                NV_XP_DL_CYA_1 => self.b8c0,
                NV_XP_PL_LINK_CONFIG_0 => self.link_cfg0,
                NV_XP_DL_MGR_0 => self.dl_mgr0,
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            if self.fail_write == Some((offset, value)) {
                self.fail_write = None;
                return Err(NvStatus(0x5b));
            }
            if self.reject_write == Some((offset, value)) {
                return Ok(());
            }
            match offset {
                NV_XVE_PRIV_XV_0 => self.xv0 = value,
                NV_XP_DL_CYA_1 => self.b8c0 = value,
                NV_XP_PL_LINK_CONFIG_0 => {
                    if (value & XP_LINK_CONFIG_DIRECTIVE_MASK)
                        == XP_LINK_CONFIG_DIRECTIVE_CHANGE_SPEED
                    {
                        self.saw_trigger = true;
                        self.triggers += 1;
                        self.saw_aspm_masked =
                            (self.xv0 & XVE_PRIV_XV_0_CYA_ASPM_MASK) == XVE_PRIV_XV_0_CYA_ASPM_MASK;
                        self.saw_b8c0_bit2 = (self.b8c0 & XP_DL_CYA_1_SPEED_CHANGE_BIT) != 0;
                        if self.stuck_directive {
                            self.link_cfg0 = value;
                        } else {
                            self.link_cfg0 = value & !XP_LINK_CONFIG_DIRECTIVE_MASK;
                            let rate_gen = match (value & XP_LINK_CONFIG_MAX_LINK_RATE_MASK) >> 18 {
                                0 => 3,
                                1 => 2,
                                _ => 1,
                            };
                            let next_gen = self.train_to.unwrap_or(rate_gen);
                            self.lcs = (self.lcs & !(0xf << 16)) | (next_gen << 16);
                        }
                    } else if !self.reject_cfg {
                        self.link_cfg0 = value;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn xp_auto_switches_gp102_gen1_to_gen3_and_restores_controls_and_link() {
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let mut up_writes = 0u32;
        let out = apply_xp_pcie_gen_override_with_upstream(
            0,
            true,
            PcieSpeed::Gen3,
            3,
            || 3,
            |_| {
                up_writes += 1;
                0
            },
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            XpLinkSwitchOutcome {
                before: PcieSpeed::Gen1,
                target: PcieSpeed::Gen3,
                after: PcieSpeed::Gen3,
                width: 16,
                changed: true,
                saved_upstream_tls: None,
                saved_registers: Some([0x8008_5800, 0xe000_0015, 0x0064_0003]),
            }
        );
        assert_eq!(up_writes, 0);
        assert!(regs.saw_trigger);
        assert!(regs.saw_aspm_masked);
        assert!(regs.saw_b8c0_bit2);
        assert_eq!(regs.xv0, 0xe000_0015);
        assert_eq!(regs.b8c0, 0x0064_0003);
        assert_eq!(regs.link_cfg0, 0x8000_5800);
        assert_eq!((regs.lcs >> 16) & 0xf, 3);

        // Teardown downshift Gen3 -> Gen1 restores original link speed and controls.
        let down =
            restore_xp_pcie_link_with_upstream(out, PcieSpeed::Gen3, |_| 0, &mut regs, |_| {})
                .unwrap();
        assert_eq!(down.before, PcieSpeed::Gen3);
        assert_eq!(down.after, PcieSpeed::Gen1);
        assert!(down.changed);
        assert_eq!(regs.link_cfg0, 0x8008_5800);
        assert_eq!(regs.xv0, 0xe000_0015);
        assert_eq!(regs.b8c0, 0x0064_0003);
    }

    #[test]
    fn xp_override_respects_auto_opt_out_clamps_and_upstream_tls_coordination() {
        // req_gen=0 with auto_max=false (Volta/Maxwell default) touches nothing.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let res = apply_xp_pcie_gen_override_with_upstream(
            0,
            false,
            PcieSpeed::Gen3,
            3,
            || 3,
            |_| 0,
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap();
        assert_eq!(res, None);
        assert_eq!(regs.writes, 0);

        // Out-of-range u32 (258) rejected without touching hardware or upstream bridge.
        let mut up_writes = 0u32;
        assert_eq!(
            apply_xp_pcie_gen_override_with_upstream(
                258,
                true,
                PcieSpeed::Gen3,
                3,
                || 3,
                |_| {
                    up_writes += 1;
                    0
                },
                &mut regs,
                |_| {},
                &mut None,
            ),
            Err(NvStatus(0x1f))
        );
        assert_eq!(up_writes, 0);
        assert_eq!(regs.writes, 0);

        // Gen2 upstream LNKCAP clamps auto Gen3 card to Gen2.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let out = apply_xp_pcie_gen_override_with_upstream(
            0,
            true,
            PcieSpeed::Gen3,
            2,
            || 3,
            |_| 0,
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen2);
        assert_eq!(regs.link_cfg0, 0x8004_5800);

        // BIOS upstream LNKCTL2=2 clamps auto mode to Gen2 without writing upstream LNKCTL2.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let mut up_writes = 0u32;
        let out = apply_xp_pcie_gen_override_with_upstream(
            0,
            true,
            PcieSpeed::Gen3,
            3,
            || 2,
            |_| {
                up_writes += 1;
                0
            },
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen2);
        assert_eq!(up_writes, 0);

        // BIOS endpoint LnkCtl2=2 clamps auto mode to Gen2.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        regs.lcs2 = 0x001f_0002;
        let out = apply_xp_pcie_gen_override_with_upstream(
            0,
            true,
            PcieSpeed::Gen3,
            3,
            || 3,
            |_| 0,
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen2);

        // Explicit force_pcie_gen=1 keeps Gen1 with zero MMIO/bridge writes.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let out = apply_xp_pcie_gen_override_with_upstream(
            1,
            true,
            PcieSpeed::Gen3,
            3,
            || 3,
            |_| 0,
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert!(!out.changed);
        assert_eq!(regs.writes, 0);

        // Missing PBUS Gen2+ cap clamps to Gen1 with zero writes.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        regs.pbus_cap = 0x01;
        let out = apply_xp_pcie_gen_override_with_upstream(
            0,
            true,
            PcieSpeed::Gen3,
            3,
            || 3,
            |_| 0,
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen1);
        assert_eq!(regs.writes, 0);

        // Explicit force_pcie_gen=3 on a Gen3-capable slot whose upstream bridge LNKCTL2=1
        // raises upstream TLS to 3, switches via XP, and teardown restores both link and TLS=1.
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let mut bridge_tls = 1u32;
        let init_tls = bridge_tls;
        let out = apply_xp_pcie_gen_override_with_upstream(
            3,
            false,
            PcieSpeed::Gen3,
            3,
            || init_tls,
            |v| {
                bridge_tls = v;
                0
            },
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen3);
        assert_eq!(out.saved_upstream_tls, Some(1));
        assert_eq!(bridge_tls, 3);
        let restored = restore_xp_pcie_link_with_upstream(
            out,
            PcieSpeed::Gen3,
            |v| {
                bridge_tls = v;
                0
            },
            &mut regs,
            |_| {},
        )
        .unwrap();
        assert_eq!(restored.after, PcieSpeed::Gen1);
        assert_eq!(bridge_tls, 1);

        // Failed XP switch restores upstream bridge TLS to 1 and rolls back MAX_LINK_RATE.
        let mut stuck = MockXpRegs::gp102_gen1_x16();
        stuck.train_to = Some(2);
        let mut stuck_tls = 1u32;
        let init_stuck = stuck_tls;
        assert_eq!(
            apply_xp_pcie_gen_override_with_upstream(
                3,
                false,
                PcieSpeed::Gen3,
                3,
                || init_stuck,
                |v| {
                    stuck_tls = v;
                    0
                },
                &mut stuck,
                |_| {},
                &mut None,
            ),
            Err(NvStatus(0x65))
        );
        assert_eq!(stuck_tls, 1);
        assert_eq!(
            stuck.link_cfg0 & XP_LINK_CONFIG_MAX_LINK_RATE_MASK,
            0x0008_0000
        );
        assert_eq!(stuck.xv0, 0xe000_0015);
        assert_eq!(stuck.b8c0, 0x0064_0003);
    }

    #[test]
    fn xp_switch_encodes_lane_widths_and_rejects_invalid_width() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for (lanes, expected_bits) in [
            (1u8, 0x0070_0000u32),
            (2, 0x0060_0000),
            (4, 0x0050_0000),
            (8, 0x0040_0000),
            (16, 0x0000_0000),
        ] {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            regs.lcs = (u32::from(lanes) << 20) | (1 << 16);
            let out = bif
                .switch_xp_link_speed(&mut regs, PcieSpeed::Gen3, |_| {})
                .unwrap();
            assert_eq!(out.width, lanes);
            assert_eq!(
                regs.link_cfg0 & XP_LINK_CONFIG_TARGET_WIDTH_MASK,
                expected_bits
            );
        }

        let mut bad = MockXpRegs::gp102_gen1_x16();
        bad.lcs = (12 << 20) | (1 << 16);
        assert_eq!(
            bif.switch_xp_link_speed(&mut bad, PcieSpeed::Gen3, |_| {}),
            Err(NvStatus(0x40))
        );
        assert_eq!(bad.writes, 0);
    }

    #[test]
    fn xp_switch_fails_closed_on_busy_directive_and_dead_bar0() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);

        let mut busy = MockXpRegs::gp102_gen1_x16();
        busy.link_cfg0 = 0x8008_5801;
        assert_eq!(
            bif.switch_xp_link_speed(&mut busy, PcieSpeed::Gen3, |_| {}),
            Err(NvStatus(0x65))
        );
        assert_eq!(busy.writes, 0);

        let mut dead = MockXpRegs::gp102_gen1_x16();
        dead.lcs = u32::MAX;
        assert_eq!(
            bif.switch_xp_link_speed(&mut dead, PcieSpeed::Gen3, |_| {}),
            Err(NvStatus(0x5b))
        );
        assert_eq!(dead.writes, 0);
    }
    #[test]
    fn xp_failures_restore_original_fields_and_report_control_errors() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        for failure in 0..10 {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            // Original programmed width differs from negotiated width.
            regs.link_cfg0 |= 0x0040_0000;
            let original = regs.link_cfg0;
            match failure {
                0 => regs.fail_read_after_write = true,
                1 => regs.fail_write = Some((NV_XP_PL_LINK_CONFIG_0, 0x8000_5800)),
                2 => regs.reject_cfg = true,
                3 => regs.fail_write = Some((NV_XP_DL_CYA_1, regs.b8c0)),
                4 => regs.fail_write = Some((NV_XVE_PRIV_XV_0, regs.xv0)),
                5 => regs.fail_write = Some((NV_XP_DL_CYA_1, regs.b8c0 | 4)),
                6 => regs.reject_write = Some((NV_XP_DL_CYA_1, regs.b8c0)),
                7 => regs.reject_write = Some((NV_XVE_PRIV_XV_0, regs.xv0)),
                8 => regs.fail_read_at = Some((NV_XP_PL_LINK_CONFIG_0, 4)),
                _ => regs.fail_read_at = Some((NV_XVE_LINK_CONTROL_STATUS, 4)),
            }
            assert!(bif
                .switch_xp_link_speed(&mut regs, PcieSpeed::Gen3, |_| {})
                .is_err());
            assert_eq!(regs.link_cfg0, original, "failure {failure}");
            if failure != 3 && failure != 6 {
                assert_eq!(regs.b8c0, 0x0064_0003);
            }
            if failure != 4 && failure != 7 {
                assert_eq!(regs.xv0, 0xe000_0015);
            }
        }
    }

    #[test]
    fn xp_pending_directive_is_not_reissued_and_recovery_is_retained() {
        let mut regs = MockXpRegs::gp102_gen1_x16();
        regs.stuck_directive = true;
        let mut recovery = None;
        assert_eq!(
            apply_xp_pcie_gen_override_with_upstream(
                3,
                false,
                PcieSpeed::Gen3,
                3,
                || 1,
                |_| 0,
                &mut regs,
                |_| {},
                &mut recovery
            ),
            Err(NvStatus(0x65))
        );
        assert_eq!(regs.triggers, 1);
        let saved = recovery.unwrap();
        assert_eq!(saved.before, PcieSpeed::Gen1);
        assert_eq!(saved.saved_upstream_tls, Some(1));
        assert_eq!(saved.saved_registers.unwrap()[0], 0x8008_5800);
        regs.stuck_directive = false;
        regs.link_cfg0 &= !XP_LINK_CONFIG_DIRECTIVE_MASK;
        restore_xp_pcie_link_with_upstream(saved, PcieSpeed::Gen3, |_| 0, &mut regs, |_| {})
            .unwrap();
        assert_eq!((regs.lcs >> 16) & 0xf, 1);
        assert_eq!(regs.link_cfg0, 0x8008_5800);
    }

    #[test]
    fn xp_partial_training_keeps_baseline_until_recovery_succeeds() {
        let mut regs = MockXpRegs::gp102_gen1_x16();
        regs.train_to = Some(2);
        let mut recovery = None;
        assert!(apply_xp_pcie_gen_override_with_upstream(
            3,
            false,
            PcieSpeed::Gen3,
            3,
            || 1,
            |_| 0,
            &mut regs,
            |_| {},
            &mut recovery
        )
        .is_err());
        assert_eq!((regs.lcs >> 16) & 0xf, 2);
        assert_eq!(regs.link_cfg0, 0x8008_5800);
        let saved = recovery.unwrap();
        assert_eq!(saved.before, PcieSpeed::Gen1);
        regs.train_to = None;
        restore_xp_pcie_link_with_upstream(saved, PcieSpeed::Gen3, |_| 0, &mut regs, |_| {})
            .unwrap();
        assert_eq!((regs.lcs >> 16) & 0xf, 1);
    }

    #[test]
    fn xp_bridge_restore_errors_and_partial_setter_failures_retain_baseline() {
        for fail_initial in [false, true] {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            regs.train_to = Some(2);
            let mut recovery = None;
            assert_eq!(
                apply_xp_pcie_gen_override_with_upstream(
                    3,
                    false,
                    PcieSpeed::Gen3,
                    3,
                    || 1,
                    |v| if fail_initial || v == 1 { -1 } else { 0 },
                    &mut regs,
                    |_| {},
                    &mut recovery
                ),
                Err(NvStatus(0x5b))
            );
            let saved = recovery.unwrap();
            assert_eq!(saved.saved_upstream_tls, Some(1));
            regs.train_to = None;
            assert_eq!(
                restore_xp_pcie_link_with_upstream(
                    saved,
                    PcieSpeed::Gen3,
                    |_| -1,
                    &mut regs,
                    |_| {}
                ),
                Err(NvStatus(0x5b))
            );
            restore_xp_pcie_link_with_upstream(saved, PcieSpeed::Gen3, |_| 0, &mut regs, |_| {})
                .unwrap();
            assert_eq!((regs.lcs >> 16) & 0xf, 1);
        }
    }

    #[test]
    fn xp_auto_skips_unknown_bridge_caps_and_map_zero_is_no_touch() {
        for (req, cap, tls) in [
            (0, u32::MAX, 3),
            (0, 3, u32::MAX),
            (PCIE_GEN_NO_TOUCH, 3, 3),
        ] {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            assert_eq!(
                apply_xp_pcie_gen_override_with_upstream(
                    req,
                    true,
                    PcieSpeed::Gen3,
                    cap,
                    || tls,
                    |_| panic!("bridge write"),
                    &mut regs,
                    |_| {},
                    &mut None
                ),
                Ok(None)
            );
            assert_eq!(regs.writes, 0);
        }
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let out = apply_xp_pcie_gen_override_with_upstream(
            0,
            true,
            PcieSpeed::Gen3,
            0,
            || 0,
            |_| panic!("bridge write"),
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen3);
    }
    #[test]
    fn gsp_timeout_restores_tls_even_when_setter_confirmation_failed() {
        let mut regs = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (1 << 16),
            lcs2: 1,
        };
        let mut bridge_writes = [0; 2];
        let mut write_count = 0;
        assert_eq!(
            apply_pcie_gen_override_with_upstream(
                3,
                PcieSpeed::Gen3,
                3,
                || 1,
                |value| {
                    bridge_writes[write_count] = value;
                    write_count += 1;
                    -1
                },
                &mut regs,
                |_| {},
            ),
            None
        );
        assert_eq!(bridge_writes, [3, 1]);
    }

    #[test]
    fn xp_explicit_requires_known_present_bridge_ceiling_except_gen1() {
        for speed in [1, 3] {
            for request in [2, 3] {
                let mut regs = MockXpRegs::gp102_gen1_x16();
                regs.lcs = (regs.lcs & !(0xf << 16)) | (speed << 16);
                assert_eq!(
                    apply_xp_pcie_gen_override_with_upstream(
                        request,
                        false,
                        PcieSpeed::Gen3,
                        u32::MAX,
                        || 3,
                        |_| panic!("bridge write"),
                        &mut regs,
                        |_| {},
                        &mut None,
                    ),
                    Err(NvStatus(0x5b))
                );
                assert_eq!(regs.writes, 0);
            }
        }
        for (request, cap, tls) in [(3, 0, 3), (3, 6, 3), (0, 6, 6)] {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            let out = apply_xp_pcie_gen_override_with_upstream(
                request,
                true,
                PcieSpeed::Gen3,
                cap,
                || tls,
                |_| 0,
                &mut regs,
                |_| {},
                &mut None,
            )
            .unwrap()
            .unwrap();
            assert_eq!(out.after, PcieSpeed::Gen3);
        }
        let mut regs = MockXpRegs::gp102_gen1_x16();
        regs.lcs = (regs.lcs & !(0xf << 16)) | (3 << 16);
        let out = apply_xp_pcie_gen_override_with_upstream(
            1,
            false,
            PcieSpeed::Gen3,
            u32::MAX,
            || 3,
            |_| panic!("bridge write"),
            &mut regs,
            |_| {},
            &mut None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.after, PcieSpeed::Gen1);
    }

    #[test]
    fn xp_auto_selects_target_and_baseline_after_pending_directive() {
        for (settled, expected, changed) in
            [(1, PcieSpeed::Gen2, true), (3, PcieSpeed::Gen3, false)]
        {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            regs.link_cfg0 |= XP_LINK_CONFIG_DIRECTIVE_CHANGE_SPEED;
            regs.pending_completion = Some((2, settled));
            let mut recovery = None;
            let out = apply_xp_pcie_gen_override_with_upstream(
                0,
                true,
                PcieSpeed::Gen3,
                2,
                || 2,
                |_| panic!("bridge write"),
                &mut regs,
                |_| {},
                &mut recovery,
            )
            .unwrap()
            .unwrap();
            assert_eq!(out.after, expected);
            assert_eq!(out.changed, changed);
            assert_eq!(out.before as u32, settled);
            assert_eq!(regs.triggers, usize::from(changed));
        }
    }

    #[test]
    fn xp_restore_waits_for_pending_upgrade_before_restoring_baseline() {
        for completes in [false, true] {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            let saved = XpLinkSwitchOutcome {
                before: PcieSpeed::Gen1,
                target: PcieSpeed::Gen3,
                after: PcieSpeed::Gen1,
                width: 16,
                changed: true,
                saved_upstream_tls: Some(1),
                saved_registers: Some([regs.link_cfg0, regs.xv0, regs.b8c0]),
            };
            regs.link_cfg0 |= XP_LINK_CONFIG_DIRECTIVE_CHANGE_SPEED;
            if completes {
                regs.pending_completion = Some((2, 3));
            }
            let mut bridge_tls = 3;
            let result = restore_xp_pcie_link_with_upstream(
                saved,
                PcieSpeed::Gen3,
                |v| {
                    bridge_tls = v;
                    0
                },
                &mut regs,
                |_| {},
            );
            assert_eq!(bridge_tls, 1);
            if completes {
                assert_eq!(result.unwrap().after, PcieSpeed::Gen1);
                assert_eq!((regs.lcs >> 16) & 0xf, 1);
                assert_eq!(regs.triggers, 1);
            } else {
                assert_eq!(result, Err(NvStatus(0x65)));
                assert_eq!(regs.triggers, 0);
            }
        }
    }

    #[test]
    fn xp_setter_failure_restores_tls_before_return_and_retains_failed_restore() {
        for restore_fails in [false, true] {
            let mut regs = MockXpRegs::gp102_gen1_x16();
            let mut recovery = None;
            let mut writes = [0; 2];
            let mut write_count = 0;
            let result = apply_xp_pcie_gen_override_with_upstream(
                3,
                false,
                PcieSpeed::Gen3,
                3,
                || 1,
                |v| {
                    writes[write_count] = v;
                    write_count += 1;
                    if v == 3 || restore_fails {
                        -1
                    } else {
                        0
                    }
                },
                &mut regs,
                |_| {},
                &mut recovery,
            );
            assert_eq!(result, Err(NvStatus(0x5b)));
            assert_eq!(writes, [3, 1]);
            assert_eq!(recovery.is_some(), restore_fails);
            assert_eq!(regs.writes, 0);
        }
    }
    #[test]
    fn xp_restore_propagates_final_speed_read_failure() {
        let mut regs = MockXpRegs::gp102_gen1_x16();
        let saved = XpLinkSwitchOutcome {
            before: PcieSpeed::Gen1,
            target: PcieSpeed::Gen3,
            after: PcieSpeed::Gen1,
            width: 16,
            changed: true,
            saved_upstream_tls: None,
            saved_registers: Some([regs.link_cfg0, regs.xv0, regs.b8c0]),
        };
        regs.fail_read_at = Some((NV_XVE_LINK_CONTROL_STATUS, 3));
        assert_eq!(
            restore_xp_pcie_link_with_upstream(saved, PcieSpeed::Gen3, |_| 0, &mut regs, |_| {},),
            Err(NvStatus(0x5b))
        );
    }

    #[test]
    fn transition_checks_training_bit_and_skips_rollback_strobe_on_restore_error() {
        let bif = PcieBifState::new(PcieSpeed::Gen3);
        // 1. Even when speed transiently reports Gen3, active training must fail closed
        //    on timeout and preserve `Some(Gen3)` as the recorded baseline.
        let mut training_stuck = MockBifRegs {
            lcs: LINK_STATUS_TRAINING_BIT | (3 << 16),
            lcs2: 3,
        };
        let res = bif.transition_link_speed_with_retrain_tracked(
            &mut training_stuck,
            PcieSpeed::Gen3,
            PcieSpeed::Gen3,
            |_| {},
        );
        assert_eq!(res, Err((NvStatus(0x65), Some(PcieSpeed::Gen3))));

        // 2. If LCS2 restore write fails during rollback, do NOT issue a second retrain strobe.
        struct RestoreFailRegs {
            lcs: u32,
            lcs2: u32,
            lcs2_writes: u32,
            retrain_strobes: u32,
            post_strobe_lcs_reads: u32,
        }
        impl RegisterIo for RestoreFailRegs {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if self.retrain_strobes > 0 {
                            self.post_strobe_lcs_reads += 1;
                            if self.post_strobe_lcs_reads == 1 {
                                return Err(NvStatus(0x20));
                            }
                        }
                        Ok(self.lcs)
                    }
                    NV_XVE_LINK_CONTROL_STATUS_2 => Ok(self.lcs2),
                    _ => Ok(0),
                }
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                match offset {
                    NV_XVE_LINK_CONTROL_STATUS_2 => {
                        self.lcs2_writes += 1;
                        if self.lcs2_writes >= 2 {
                            return Err(NvStatus(0x20));
                        }
                        self.lcs2 = value;
                        Ok(())
                    }
                    NV_XVE_LINK_CONTROL_STATUS => {
                        if (value & LINK_CTRL_RETRAIN_BIT) != 0 {
                            self.retrain_strobes += 1;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }
        let mut rf = RestoreFailRegs {
            lcs: 3 << 16,
            lcs2: 3,
            lcs2_writes: 0,
            retrain_strobes: 0,
            post_strobe_lcs_reads: 0,
        };
        let err = bif.transition_link_speed_with_retrain_tracked(
            &mut rf,
            PcieSpeed::Gen1,
            PcieSpeed::Gen3,
            |_| {},
        );
        assert_eq!(err, Err((NvStatus(0x20), Some(PcieSpeed::Gen3))));
        assert_eq!(rf.lcs2_writes, 2);
        assert_eq!(rf.retrain_strobes, 1);
    }

    struct Gen2Mock {
        cap2: u32,
        priv_misc1: u32,
        vsec_hier: u32,
        ltssm: u32,
        link_config0: u32,
        xp3g_ovr0: u32,
        xp3g_ovr3: u32,
        xp3g_val0: u32,
        xp3g_val3: u32,
        link_status: u32,
        writes: u32,
        latch_sticks: bool,
        stuck_offset: Option<u32>,
    }

    impl Gen2Mock {
        fn new(priv_misc1: u32, link_config0: u32, cap2: u32) -> Self {
            Self {
                cap2,
                priv_misc1,
                vsec_hier: 0,
                ltssm: 0,
                link_config0,
                xp3g_ovr0: 0,
                xp3g_ovr3: 0,
                xp3g_val0: 0,
                xp3g_val3: 0,
                link_status: 0,
                writes: 0,
                latch_sticks: true,
                stuck_offset: None,
            }
        }
    }

    impl RegisterIo for Gen2Mock {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                NV_XVE_LINK_CAP_2_MIRROR => self.cap2,
                NV_XVE_PRIV_MISC_1 => self.priv_misc1,
                NV_VSEC_HIER => self.vsec_hier,
                NV_XP_LTSSM_CONTROL => self.ltssm,
                NV_XP_LINK_CONFIG_0 => self.link_config0,
                NV_XP3G_OVR0 => self.xp3g_ovr0,
                NV_XP3G_OVR3 => self.xp3g_ovr3,
                NV_XP3G_VAL0 => self.xp3g_val0,
                NV_XP3G_VAL3 => self.xp3g_val3,
                NV_XVE_LINK_CONTROL_STATUS => self.link_status,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            if self.stuck_offset == Some(offset) {
                // Acknowledged write that leaves the register unchanged (fault injection).
                return Ok(());
            }
            match offset {
                NV_XVE_PRIV_MISC_1 => {
                    self.priv_misc1 = if self.latch_sticks {
                        value
                    } else {
                        value & !(1 << 15)
                    }
                }
                NV_VSEC_HIER => self.vsec_hier = value,
                NV_XP_LTSSM_CONTROL => self.ltssm = value,
                // Bit 0 is a request strobe that hardware clears after sampling ([O] P106-090:
                // wrote 0x2004_5801, read back 0x2004_5800).
                NV_XP_LINK_CONFIG_0 => self.link_config0 = value & !LINK_CONFIG_REQUEST,
                NV_XP3G_OVR0 => self.xp3g_ovr0 = value,
                NV_XP3G_OVR3 => self.xp3g_ovr3 = value,
                NV_XP3G_VAL0 => self.xp3g_val0 = value,
                NV_XP3G_VAL3 => self.xp3g_val3 = value,
                NV_XVE_LINK_CAP_2_MIRROR => self.cap2 = value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn gen2_unlock_latches_declaration_and_requests_5_0_gts() {
        let mut io = Gen2Mock::new(0xc0b4_0500, 0x2008_5800, 0x02);
        let backup = match unlock_gen2_declaration(&mut io).unwrap() {
            PcieGen2Unlock::Unlocked(backup) => backup,
            PcieGen2Unlock::AlreadyDeclared => panic!("expected Unlocked"),
        };
        assert_eq!(backup.priv_misc1, 0xc0b4_0500);
        assert_eq!(backup.link_config0, 0x2008_5800);
        assert_eq!(io.priv_misc1, 0xc0b4_ad00);
        assert_eq!(io.vsec_hier, 0x1);
        assert_eq!(io.ltssm, 6);
        assert_eq!(io.link_config0, 0x2004_5800);
        assert_eq!(io.xp3g_ovr0, 1);
        assert_eq!(io.xp3g_ovr3, 4);
        assert_eq!(io.xp3g_val0, 0);
        assert_eq!(io.xp3g_val3, 0x0020_0000);
        // 8 register writes plus the PRIV_MISC_1 readback; the LnkCap2 mirror is
        // a hardware view of the latch and is never written by software.
        assert_eq!(io.writes, 8);
        assert_eq!(io.cap2, 0x02);
    }

    #[test]
    fn gen2_unlock_sets_priv_misc1_11_13_15_and_clears_12_14() {
        // DaZuiZZZZ P106-090 baseline value 0xc0b46500: bits 13/14 set, 11/12/15 clear.
        let mut io = Gen2Mock::new(0xc0b4_6500, 0x2008_5800, 0x02);
        assert!(matches!(
            unlock_gen2_declaration(&mut io),
            Ok(PcieGen2Unlock::Unlocked(_))
        ));
        assert_eq!(io.priv_misc1, 0xc0b4_ad00);
    }

    #[test]
    fn gen2_unlock_skips_when_gen2_is_already_declared() {
        let mut io = Gen2Mock::new(0xc0b4_0500, 0x2004_5800, 0x06);
        assert_eq!(
            unlock_gen2_declaration(&mut io),
            Ok(PcieGen2Unlock::AlreadyDeclared)
        );
        assert_eq!(io.writes, 0);
        // A capability without the 2.5 GT/s bit (e.g. a Gen3 card) is left alone too.
        let mut gen3 = Gen2Mock::new(0, 0, 0x0e);
        assert_eq!(
            unlock_gen2_declaration(&mut gen3),
            Ok(PcieGen2Unlock::AlreadyDeclared)
        );
        assert_eq!(gen3.writes, 0);
    }

    #[test]
    fn gen2_unlock_rolls_back_when_the_latch_does_not_stick() {
        let mut io = Gen2Mock::new(0xc0b4_0500, 0x2008_5800, 0x02);
        io.latch_sticks = false;
        assert_eq!(unlock_gen2_declaration(&mut io), Err(NvStatus(0x56)));
        assert_eq!(io.priv_misc1, 0xc0b4_0500);
        assert_eq!(io.vsec_hier, 0);
        assert_eq!(io.ltssm, 0);
        assert_eq!(io.link_config0, 0x2008_5800);
        assert_eq!(io.xp3g_ovr0, 0);
        assert_eq!(io.xp3g_ovr3, 0);
        assert_eq!(io.xp3g_val0, 0);
        assert_eq!(io.xp3g_val3, 0);
    }

    #[test]
    fn gen2_unlock_rolls_back_when_the_speed_field_does_not_stick() {
        // A write to NV_XP_LINK_CONFIG_0 acknowledged without changing the persistent
        // speed field must not be reported as Unlocked: roll back and fail 0x56.
        let mut io = Gen2Mock::new(0xc0b4_0500, 0x2008_5800, 0x02);
        io.stuck_offset = Some(NV_XP_LINK_CONFIG_0);
        assert_eq!(unlock_gen2_declaration(&mut io), Err(NvStatus(0x56)));
        assert_eq!(io.priv_misc1, 0xc0b4_0500);
        assert_eq!(io.vsec_hier, 0);
        assert_eq!(io.ltssm, 0);
        assert_eq!(io.link_config0, 0x2008_5800);
        assert_eq!(io.xp3g_ovr0, 0);
        assert_eq!(io.xp3g_ovr3, 0);
        assert_eq!(io.xp3g_val0, 0);
        assert_eq!(io.xp3g_val3, 0);
    }

    #[test]
    fn restored_gen2_declaration_reads_back_the_backup_at_the_settled_speed() {
        let backup = PcieGen2Backup {
            priv_misc1: 0xc0b4_0500,
            vsec_hier: 0,
            ltssm: 0,
            link_config0: 0x2008_5800,
            xp3g_ovr0: 0,
            xp3g_ovr3: 0,
            xp3g_val0: 0,
            xp3g_val3: 0,
        };
        let mut io = Gen2Mock::new(backup.priv_misc1, backup.link_config0, 0x02);
        io.link_status = (1 << 16) | (4 << 20);
        assert!(gen2_declaration_is_restored(&mut io, &backup, 1));
        // The self-clearing request strobe in bit 0 is not compared.
        io.link_config0 = backup.link_config0 | LINK_CONFIG_REQUEST;
        assert!(gen2_declaration_is_restored(&mut io, &backup, 1));
        // Training in progress or a different settled speed proves nothing.
        io.link_status |= LINK_STATUS_TRAINING_BIT;
        assert!(!gen2_declaration_is_restored(&mut io, &backup, 1));
        io.link_status = 2 << 16;
        assert!(!gen2_declaration_is_restored(&mut io, &backup, 1));
        io.link_status = 1 << 16;
        assert!(gen2_declaration_is_restored(&mut io, &backup, 1));
        // Any declaration register still holding the latched value is not restored.
        io.xp3g_val3 = 0x0020_0000;
        assert!(!gen2_declaration_is_restored(&mut io, &backup, 1));
        io.xp3g_val3 = 0;
        io.priv_misc1 = 0xc0b4_1500;
        assert!(!gen2_declaration_is_restored(&mut io, &backup, 1));
        io.priv_misc1 = backup.priv_misc1;
        // Out-of-range original speed is never accepted as verified.
        assert!(!gen2_declaration_is_restored(&mut io, &backup, 0));
        assert!(gen2_declaration_is_restored(&mut io, &backup, 1));
    }

    #[test]
    fn gen2_restore_refuses_an_acknowledged_write_that_did_not_stick() {
        let mut io = Gen2Mock::new(0xc0b4_0500, 0x2008_5800, 0x02);
        let backup = match unlock_gen2_declaration(&mut io).unwrap() {
            PcieGen2Unlock::Unlocked(backup) => backup,
            PcieGen2Unlock::AlreadyDeclared => panic!("expected Unlocked"),
        };
        assert_eq!(io.priv_misc1, 0xc0b4_ad00);
        io.stuck_offset = Some(NV_XVE_PRIV_MISC_1);
        assert_eq!(restore_gen2_unlock(&mut io, &backup), Err(NvStatus(0x56)));
        // The latch bit is still set although the write "succeeded": the record may
        // not be cleared on this result.
        assert_eq!(io.priv_misc1 & (1 << 15), 1 << 15);
    }

    #[test]
    fn gen2_restore_writes_every_captured_register_back() {
        let mut io = Gen2Mock::new(0xc0b4_0500, 0x2008_5800, 0x02);
        let backup = match unlock_gen2_declaration(&mut io).unwrap() {
            PcieGen2Unlock::Unlocked(backup) => backup,
            PcieGen2Unlock::AlreadyDeclared => panic!("expected Unlocked"),
        };
        restore_gen2_unlock(&mut io, &backup).unwrap();
        assert_eq!(io.priv_misc1, 0xc0b4_0500);
        assert_eq!(io.vsec_hier, 0);
        assert_eq!(io.ltssm, 0);
        assert_eq!(io.link_config0, 0x2008_5800);
        assert_eq!(io.xp3g_ovr0, 0);
        assert_eq!(io.xp3g_ovr3, 0);
        assert_eq!(io.xp3g_val0, 0);
        assert_eq!(io.xp3g_val3, 0);
    }
}
