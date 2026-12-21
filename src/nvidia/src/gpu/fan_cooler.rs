//! Fan 2.0 / 3.0 PWM Cooler & Acoustic Policy Controller (`OBJFAN` / `RmFan2XOverride`).
//!
//! Reads and programs NVIDIA hardware PWM fan duty cycle (`NV_THERM_PWM0` / `NV_THERM_PWM1`),
//! tachometer RPM (`NV_PMGR_TACH0`), zero-RPM fan-stop hysteresis, and linear thermal
//! fan curves for GeForce/Quadro/workstation cards and Linux `hwmon` (`pwm1`/`fan1_input`).

use crate::gpu::hbm_clock::is_bus_error;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_THERM_PWM0` shared/active thermal fan PWM period register (`0x200d8`;
/// verified in 580.178.04 `_nv059252rm` / `_nv059264rm`: `[12:0]` = period,
/// bit `24` = active/shared).
pub const NV_THERM_PWM0_SHARED: u32 = 0x0002_00d8;
/// `NV_THERM_PWM1` shared/active thermal fan PWM duty register (`0x200dc`;
/// verified in 580.178.04 `_nv059252rm`: `[12:0]` = duty high-time).
pub const NV_THERM_PWM1_SHARED: u32 = 0x0002_00dc;
/// Bit 24 of `NV_THERM_PWM0_SHARED`: shared/active PWM output enable (`_nv059264rm`).
pub const PWM0_SHARED_ACTIVE_BIT: u32 = 1 << 24;
const PWM_SHARED_MASK: u32 = 0x1fff;

/// Decodes live fan PWM duty cycle from `NV_THERM_PWM0_SHARED` (`0x200d8`) and
/// `NV_THERM_PWM1_SHARED` (`0x200dc`) as a `UFXP16_16` fraction in `0..=0x10000`
/// (matching `NV2080_CTRL_FAN_COOLER_STATUS_ACTIVE_PWM` `levelCurrent`/`levelTarget`).
///
/// Returns `None` on PRI errors, when `PWM0` bit 24 is clear (e.g., headless
/// passively cooled boards), or when the period field is zero.
pub fn read_live_pwm_fxp16(pwm0: u32, pwm1: u32) -> Option<u32> {
    if is_bus_error(pwm0) || is_bus_error(pwm1) {
        return None;
    }
    if (pwm0 & PWM0_SHARED_ACTIVE_BIT) == 0 {
        return None;
    }
    let period = pwm0 & PWM_SHARED_MASK;
    if period == 0 {
        return None;
    }
    let duty = (pwm1 & PWM_SHARED_MASK).min(period);
    let fxp = ((u64::from(duty) << 16) + u64::from(period) / 2) / u64::from(period);
    Some((fxp as u32).min(0x1_0000))
}

/// `NV_THERM_PWM0` (PWM period in clock ticks).
pub const NV_THERM_PWM0: u32 = 0x0002_00e0;
/// `NV_THERM_PWM1` (PWM high-time duty cycle; bit 31 = trigger/setting_new).
pub const NV_THERM_PWM1: u32 = 0x0002_00e4;
/// `NV_PMGR_TACH0` (fan tachometer pulse period register).
pub const NV_PMGR_TACH0: u32 = 0x0000_e728;

pub const PWM1_SETTING_NEW_BIT: u32 = 1 << 31;

/// Fan operating policy mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanMode {
    AutoCurve,
    ManualPercent(u8),
}

/// Fan 2.0 / 3.0 cooler & acoustic curve state (`RmFan2XOverride`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanCoolerState {
    pub mode: FanMode,
    pub zero_rpm_stop_temp_c: u8,
    pub zero_rpm_start_temp_c: u8,
    pub max_temp_c: u8,
    pub min_duty_pct: u8,
    pub max_duty_pct: u8,
    pub current_duty_pct: u8,
    pub fan_running: bool,
}

impl Default for FanCoolerState {
    fn default() -> Self {
        Self::new()
    }
}

impl FanCoolerState {
    pub const fn new() -> Self {
        Self {
            mode: FanMode::AutoCurve,
            zero_rpm_stop_temp_c: 45,
            zero_rpm_start_temp_c: 55,
            max_temp_c: 83,
            min_duty_pct: 30,
            max_duty_pct: 100,
            current_duty_pct: 0,
            fan_running: false,
        }
    }

    /// Evaluates the acoustic/thermal fan curve with zero-RPM hysteresis for `temp_c`
    /// and returns the target duty cycle percentage (`0..=100`).
    pub fn evaluate_curve(&mut self, temp_c: u8) -> u8 {
        if let FanMode::ManualPercent(pct) = self.mode {
            let clamped = pct.min(100);
            self.current_duty_pct = clamped;
            self.fan_running = clamped > 0;
            return clamped;
        }
        if !self.fan_running {
            if temp_c < self.zero_rpm_start_temp_c {
                self.current_duty_pct = 0;
                return 0;
            }
            self.fan_running = true;
        } else if temp_c <= self.zero_rpm_stop_temp_c {
            self.fan_running = false;
            self.current_duty_pct = 0;
            return 0;
        }

        let max_duty = self.max_duty_pct.min(100);
        let min_duty = self.min_duty_pct.min(max_duty);
        if temp_c >= self.max_temp_c {
            self.current_duty_pct = max_duty;
            return max_duty;
        }
        let span_t = u32::from(self.max_temp_c.saturating_sub(self.zero_rpm_start_temp_c)).max(1);
        let delta_t = u32::from(temp_c.saturating_sub(self.zero_rpm_start_temp_c));
        let span_d = u32::from(max_duty.saturating_sub(min_duty));
        let duty =
            (u32::from(min_duty) + (delta_t * span_d) / span_t).min(u32::from(max_duty)) as u8;
        self.current_duty_pct = duty;
        duty
    }

    /// Programs hardware `NV_THERM_PWM1` duty cycle (`0..=100%`) relative to `NV_THERM_PWM0` period.
    pub fn apply_pwm_duty(
        &mut self,
        io: &mut impl RegisterIo,
        duty_pct: u8,
    ) -> Result<(), NvStatus> {
        let pct = duty_pct.min(100);
        let raw_pwm0 = io.read32(NV_THERM_PWM0)?;
        if raw_pwm0 == u32::MAX {
            return Err(NvStatus(0x0f)); // NV_ERR_GPU_IS_LOST
        }
        let period = raw_pwm0 & 0x7fff_ffff;
        let effective_period = if period == 0 { 1000 } else { period };
        let hi = ((u64::from(effective_period) * u64::from(pct)) / 100) as u32;
        io.write32(NV_THERM_PWM1, PWM1_SETTING_NEW_BIT | (hi & 0x7fff_ffff))?;
        self.current_duty_pct = pct;
        self.fan_running = pct > 0;
        Ok(())
    }

    /// Reads current fan tachometer RPM from `NV_PMGR_TACH0`.
    pub fn read_tach_rpm(&self, io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
        let raw = io.read32(NV_PMGR_TACH0)?;
        if raw == u32::MAX {
            return Err(NvStatus(0x0f)); // NV_ERR_GPU_IS_LOST
        }
        let period = raw & 0x00ff_ffff;
        if period == 0 {
            return Ok(0);
        }
        // Standard 2-pulses-per-rev tachometer @ 108 MHz reference: RPM = (60 * 108_000_000) / (2 * period).
        Ok((3_240_000_000u64 / u64::from(period)) as u32)
    }
}

/// `NV_PGC6_SCI_FAN_CFG0` (`0x0011_8f10`; verified in stock `580.178.04` `_nv051586rm` / `_nv051329rm`).
pub const NV_PGC6_SCI_FAN_CFG0: u32 = 0x0011_8f10;
/// Bit 27 of `NV_PGC6_SCI_FAN_CFG0`: SCI fan controller enabled (`_nv051586rm` `test $0x8000000`).
pub const SCI_FAN_CFG0_ENABLE: u32 = 1 << 27;
/// Volta DCB GPIO pin wired to `SCI_FAN` (`_nv051586rm` `cmp $0x10, %r14d`).
pub const SCI_FAN_GPIO_PIN: u8 = 16;
/// 24-bit period/duty mask for `PMGR_FAN` / `PMGR_PWM` (`_nv051635rm`).
pub const PMGR_PWM_VALUE_MASK: u32 = 0x00ff_ffff;

/// Validated cached `OBJGPIO` lookup inputs for `_nv051586rm` PWM source resolution.
///
/// Mirrors the two in-memory `OBJGPIO` lookups in stock `580.178.04` `_nv051586rm` without
/// substituting live BAR0 GPIO reads:
/// - `out_hw_enum`: cached `outHwEnum` returned by `_nv029905rm` (populated on DCB 4.1 from
///   `word0[23:16]` via `_nv059910rm -> _nv029906rm`; callers must pass validated cached selector
///   evidence rather than inferring from DCB field names or substituting live GPIO registers).
/// - `pin_enables`: `Some((off_enable, on_enable))` when `_nv030029rm` succeeded for `pin`, or
///   `None` when the enable lookup failed (missing or invalid entry). Keeping lookup success
///   separate from `SCI_FAN` eligibility preserves `_nv051586rm`'s exact `NV_PGC6_SCI_FAN_CFG0`
///   read condition (`out_hw_enum == 0` and enable lookup succeeded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedGpioPwmInput {
    pub pin: u8,
    pub out_hw_enum: u8,
    pub pin_enables: Option<(u8, u8)>,
}

/// Hardware fan PWM generator block (`RM_PMU_PMGR_PWM_SOURCE_*`, verified in stock `580.178.04`
/// `_nv051586rm`, `_nv051343rm`, `_nv051644rm`, and `_nv051645rm`).
///
/// VID voltage-regulator PWM sources (`outHwEnum` `0x5d` -> `4`, `0x57` -> `5`) are intentionally
/// excluded so fan code can never match voltage-regulator PWM hardware (`0x20340..0x2034c`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PwmSource {
    PmgrFan = 1,
    PmgrPwm = 2,
    ThermPwm = 3,
    /// Volta `SCI_FAN` (`0x0a`): GPIO pin 16 with cached `outHwEnum == 0`, `off_enable == 1`,
    /// `on_enable == 1`, and `NV_PGC6_SCI_FAN_CFG0[27]` set (`_nv051586rm`).
    SciFan = 10,
}

impl PwmSource {
    /// Maps a validated cached `OBJGPIO` `outHwEnum` selector to its fan PWM source
    /// (`_nv051586rm`), rejecting VID voltage-regulator PWM (`0x57`/`0x5d`) and unknown values.
    pub const fn from_out_hw_enum(out_hw_enum: u8) -> Option<Self> {
        match out_hw_enum {
            0x59 => Some(Self::PmgrFan),
            0x5c => Some(Self::PmgrPwm),
            0x5e => Some(Self::ThermPwm),
            _ => None,
        }
    }

    /// Whether a DCB GPIO entry satisfies `_nv051586rm`'s static Volta `SCI_FAN` precondition
    /// (`pin == 16 && off_enable == 1 && on_enable == 1`).
    pub const fn is_sci_fan_gpio_eligible(pin: u8, off_enable: u8, on_enable: u8) -> bool {
        pin == SCI_FAN_GPIO_PIN && off_enable == 1 && on_enable == 1
    }

    /// Resolves a cooler's fan PWM source from validated cached `OBJGPIO` lookup evidence
    /// matching stock `580.178.04` `_nv051586rm`:
    ///
    /// - Missing/failed `outHwEnum` lookup (`cached == None`) or out-of-range pin (`pin >= 64`)
    ///   performs zero BAR0 reads and returns `None`.
    /// - Non-zero cached `out_hw_enum` resolves via [`Self::from_out_hw_enum`] with zero BAR0
    ///   reads (excluding VID `0x57`/`0x5d` and unknown values without live GPIO substitution).
    /// - Zero cached `out_hw_enum` performs zero BAR0 reads when `pin_enables` is `None` (failed
    ///   `_nv030029rm` lookup). When `pin_enables` is `Some((off_enable, on_enable))`, reads
    ///   `NV_PGC6_SCI_FAN_CFG0` (`0x118f10`) once before checking `pin == 16`, `off_enable == 1`,
    ///   `on_enable == 1`, and bit 27 (`_nv051586rm` `96db88..96dbc8`), failing closed on I/O
    ///   errors or PRI faults (`is_bus_error`).
    pub fn resolve_from_cached_gpio(
        io: &mut impl RegisterIo,
        cached: Option<CachedGpioPwmInput>,
    ) -> Option<Self> {
        let input = cached?;
        if input.pin >= 64 {
            return None;
        }
        if input.out_hw_enum != 0 {
            return Self::from_out_hw_enum(input.out_hw_enum);
        }
        let (off_enable, on_enable) = input.pin_enables?;
        let sci0 = io.read32(NV_PGC6_SCI_FAN_CFG0).ok()?;
        if !Self::is_sci_fan_gpio_eligible(input.pin, off_enable, on_enable) {
            return None;
        }
        if is_bus_error(sci0) || (sci0 & SCI_FAN_CFG0_ENABLE) == 0 {
            return None;
        }
        Some(Self::SciFan)
    }

    pub const fn is_sci_fan(self) -> bool {
        matches!(self, Self::SciFan)
    }

    /// Raw period/duty bitmask for this PWM block (`_nv051343rm` / `_nv051635rm` / `_nv059254rm`).
    pub const fn value_mask(self) -> u32 {
        match self {
            Self::PmgrFan | Self::PmgrPwm => PMGR_PWM_VALUE_MASK,
            Self::ThermPwm | Self::SciFan => PWM_SHARED_MASK,
        }
    }

    /// Reference clock frequency in Hz (`_nv051343rm` 27 MHz for `SCI_FAN`; `_nv051644rm` /
    /// `_nv051645rm` 108 MHz for `THERM_PWM`, `PMGR_FAN`, and `PMGR_PWM`).
    pub const fn pmu_pwm_clk_hz(self) -> u32 {
        match self {
            Self::SciFan => 27_000_000,
            Self::ThermPwm | Self::PmgrFan | Self::PmgrPwm => 108_000_000,
        }
    }

    /// Whether hardware supports thermal `MAXFAN` override on this source (`ThermPwm` / `SciFan`).
    pub const fn supports_max_fan(self) -> bool {
        matches!(self, Self::ThermPwm | Self::SciFan)
    }

    /// Raw PMU period ticks (`clk_hz / freq_hz`, `_nv051645rm`), returning `None` if `freq_hz == 0`,
    /// the quotient is `0`, or it exceeds [`Self::value_mask`].
    pub const fn pmu_raw_period(self, freq_hz: u32) -> Option<u32> {
        if freq_hz == 0 {
            return None;
        }
        let raw = self.pmu_pwm_clk_hz() / freq_hz;
        if raw == 0 || raw > self.value_mask() {
            None
        } else {
            Some(raw)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockFanRegs {
        pwm0: u32,
        pwm1: u32,
        tach0: u32,
    }

    impl RegisterIo for MockFanRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_THERM_PWM0 => Ok(self.pwm0),
                NV_THERM_PWM1 => Ok(self.pwm1),
                NV_PMGR_TACH0 => Ok(self.tach0),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == NV_THERM_PWM1 {
                self.pwm1 = value;
            }
            Ok(())
        }
    }

    #[test]
    fn fan_zero_rpm_hysteresis_pwm_and_tach_work() {
        let mut regs = MockFanRegs {
            pwm0: 1000,
            pwm1: 0,
            tach0: 1_620_000, // 2000 RPM
        };
        let mut fan = FanCoolerState::new();
        assert_eq!(fan.evaluate_curve(50), 0); // below 55C start threshold
        assert!(fan.evaluate_curve(60) >= 30); // spun up
        assert!(fan.evaluate_curve(50) >= 30); // hysteresis keeps spinning above 45C
        assert_eq!(fan.evaluate_curve(45), 0); // stops at <= 45C

        fan.mode = FanMode::ManualPercent(75);
        let pct = fan.evaluate_curve(40);
        assert_eq!(pct, 75);
        fan.apply_pwm_duty(&mut regs, pct).unwrap();
        assert_eq!(regs.pwm1, PWM1_SETTING_NEW_BIT | 750);
        assert_eq!(fan.read_tach_rpm(&mut regs).unwrap(), 2000);

        // Over-range max_duty_pct is clamped to 100%, and lost GPU reads fail cleanly.
        fan.mode = FanMode::AutoCurve;
        fan.max_duty_pct = 150;
        assert_eq!(fan.evaluate_curve(90), 100);
        regs.pwm0 = u32::MAX;
        regs.tach0 = u32::MAX;
        assert_eq!(fan.apply_pwm_duty(&mut regs, 50), Err(NvStatus(0x0f)));
        assert_eq!(fan.read_tach_rpm(&mut regs), Err(NvStatus(0x0f)));
    }

    #[test]
    fn shared_pwm_decodes_gm200_zero_rpm_and_active_duty() {
        // Physical MSI GeForce GTX 980 Ti (GM200, 10de:17c8 / 1462:3232) idle Zero Frozr:
        // 0x200d8 = 0x0100_00d8 (active, period 216), 0x200dc = 0x0000_0000 (0% duty).
        assert_eq!(read_live_pwm_fxp16(0x0100_00d8, 0x0000_0000), Some(0));
        // 50% duty (108 / 216) -> 0x8000 (UFXP16_16), 100% (216 / 216) -> 0x10000.
        assert_eq!(read_live_pwm_fxp16(0x0100_00d8, 0x0000_006c), Some(0x8000));
        assert_eq!(
            read_live_pwm_fxp16(0x0100_00d8, 0x0000_00d8),
            Some(0x1_0000)
        );
        // Duty above period clamps to 100%.
        assert_eq!(
            read_live_pwm_fxp16(0x0100_00d8, 0x0000_01ff),
            Some(0x1_0000)
        );
        // Headless / inactive PWM (bit 24 clear), zero period, or PRI error yields None.
        assert_eq!(read_live_pwm_fxp16(0x0000_00d8, 0x0000_006c), None);
        assert_eq!(read_live_pwm_fxp16(0x0100_0000, 0x0000_0000), None);
        assert_eq!(read_live_pwm_fxp16(0xbadf_5040, 0x0000_0000), None);
        assert_eq!(read_live_pwm_fxp16(0x0100_00d8, u32::MAX), None);
    }
}

#[cfg(test)]
mod gv100_pwm_source_tests {
    use super::*;

    pub(super) struct RoSciBar0Io {
        pub(super) sci_val: Result<u32, NvStatus>,
        pub(super) other_val: Result<u32, NvStatus>,
        pub(super) sci_reads: u32,
        pub(super) other_reads: u32,
        pub(super) writes: u32,
    }

    impl RoSciBar0Io {
        pub(super) fn new(
            sci_val: Result<u32, NvStatus>,
            other_val: Result<u32, NvStatus>,
        ) -> Self {
            Self {
                sci_val,
                other_val,
                sci_reads: 0,
                other_reads: 0,
                writes: 0,
            }
        }
    }

    impl RegisterIo for RoSciBar0Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == NV_PGC6_SCI_FAN_CFG0 {
                self.sci_reads += 1;
                self.sci_val
            } else {
                self.other_reads += 1;
                self.other_val
            }
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            Err(NvStatus(0x56))
        }
    }

    #[test]
    fn pwm_source_out_hw_enum_exhaustive_and_vid_exclusion() {
        const ACCEPTED: [(u8, PwmSource); 3] = [
            (0x59, PwmSource::PmgrFan),
            (0x5c, PwmSource::PmgrPwm),
            (0x5e, PwmSource::ThermPwm),
        ];
        for raw in 0u8..=u8::MAX {
            let expected = ACCEPTED
                .iter()
                .find_map(|&(code, src)| (code == raw).then_some(src));
            assert_eq!(
                PwmSource::from_out_hw_enum(raw),
                expected,
                "raw=0x{raw:02x}"
            );
        }
        // VID voltage-regulator PWM sources (`0x5d` -> 4, `0x57` -> 5) are excluded.
        assert_eq!(PwmSource::from_out_hw_enum(0x57), None);
        assert_eq!(PwmSource::from_out_hw_enum(0x5d), None);

        // Wire discriminants, clocks, masks, and MAXFAN flags (`[D]` 580.178.04).
        assert_eq!(PwmSource::PmgrFan as u8, 1);
        assert_eq!(PwmSource::PmgrPwm as u8, 2);
        assert_eq!(PwmSource::ThermPwm as u8, 3);
        assert_eq!(PwmSource::SciFan as u8, 10);

        assert!(!PwmSource::PmgrFan.is_sci_fan());
        assert!(!PwmSource::PmgrPwm.is_sci_fan());
        assert!(!PwmSource::ThermPwm.is_sci_fan());
        assert!(PwmSource::SciFan.is_sci_fan());

        assert!(!PwmSource::PmgrFan.supports_max_fan());
        assert!(!PwmSource::PmgrPwm.supports_max_fan());
        assert!(PwmSource::ThermPwm.supports_max_fan());
        assert!(PwmSource::SciFan.supports_max_fan());

        assert_eq!(PwmSource::PmgrFan.value_mask(), PMGR_PWM_VALUE_MASK);
        assert_eq!(PwmSource::PmgrPwm.value_mask(), PMGR_PWM_VALUE_MASK);
        assert_eq!(PwmSource::ThermPwm.value_mask(), 0x1fff);
        assert_eq!(PwmSource::SciFan.value_mask(), 0x1fff);

        assert_eq!(PwmSource::PmgrFan.pmu_pwm_clk_hz(), 108_000_000);
        assert_eq!(PwmSource::PmgrPwm.pmu_pwm_clk_hz(), 108_000_000);
        assert_eq!(PwmSource::ThermPwm.pmu_pwm_clk_hz(), 108_000_000);
        assert_eq!(PwmSource::SciFan.pmu_pwm_clk_hz(), 27_000_000);
    }

    #[test]
    fn pwm_source_pmu_raw_period_boundaries() {
        for src in [
            PwmSource::PmgrFan,
            PwmSource::PmgrPwm,
            PwmSource::ThermPwm,
            PwmSource::SciFan,
        ] {
            assert_eq!(src.pmu_raw_period(0), None);
            assert_eq!(src.pmu_raw_period(src.pmu_pwm_clk_hz()), Some(1));
            assert_eq!(src.pmu_raw_period(src.pmu_pwm_clk_hz() + 1), None);
            assert_eq!(src.pmu_raw_period(u32::MAX), None);
        }

        // Standard 25 kHz PWM frequency: 27 MHz -> 1080 ticks (SCI_FAN), 108 MHz -> 4320 ticks.
        assert_eq!(PwmSource::SciFan.pmu_raw_period(25_000), Some(1080));
        assert_eq!(PwmSource::ThermPwm.pmu_raw_period(25_000), Some(4320));
        assert_eq!(PwmSource::PmgrFan.pmu_raw_period(25_000), Some(4320));
        assert_eq!(PwmSource::PmgrPwm.pmu_raw_period(25_000), Some(4320));

        // Exact 13-bit (0x1fff = 8191) overflow boundaries:
        // SciFan: 27_000_000 / 3_296 = 8191 (ok), / 3_295 = 8194 (> 8191 -> None).
        assert_eq!(PwmSource::SciFan.pmu_raw_period(3_296), Some(0x1fff));
        assert_eq!(PwmSource::SciFan.pmu_raw_period(3_295), None);
        // ThermPwm: 108_000_000 / 13_184 = 8191 (ok), / 13_183 = 8192 (> 8191 -> None).
        assert_eq!(PwmSource::ThermPwm.pmu_raw_period(13_184), Some(0x1fff));
        assert_eq!(PwmSource::ThermPwm.pmu_raw_period(13_183), None);
        // PMGR (24-bit = 16_777_215): 108_000_000 / 7 = 15_428_571 (ok), / 6 = 18_000_000 (None).
        assert_eq!(PwmSource::PmgrFan.pmu_raw_period(7), Some(15_428_571));
        assert_eq!(PwmSource::PmgrFan.pmu_raw_period(6), None);
        assert_eq!(PwmSource::PmgrPwm.pmu_raw_period(7), Some(15_428_571));
        assert_eq!(PwmSource::PmgrPwm.pmu_raw_period(6), None);
    }

    #[test]
    fn sci_fan_cached_gpio_resolution_and_read_order() {
        // Static DCB precondition (`_nv051586rm`): strictly pin 16, off_enable == 1, on_enable == 1.
        for pin in [0u8, 15, 16, 17, 63, 64, 255] {
            for off_en in [0u8, 1, 2, 255] {
                for on_en in [0u8, 1, 2, 255] {
                    assert_eq!(
                        PwmSource::is_sci_fan_gpio_eligible(pin, off_en, on_en),
                        pin == SCI_FAN_GPIO_PIN && off_en == 1 && on_en == 1
                    );
                }
            }
        }

        // Failed outHwEnum lookup (`None`) and out-of-range pins (>= 64) perform zero BAR0 reads.
        let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE), Ok(0));
        assert_eq!(PwmSource::resolve_from_cached_gpio(&mut io, None), None);
        assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));

        for pin in [64u8, 255] {
            let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE), Ok(0));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin,
                        out_hw_enum: 0,
                        pin_enables: Some((1, 1)),
                    }),
                ),
                None
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));
        }

        // Non-zero cached selectors resolve without reading BAR0 (zero GPIO or SCI reads), even
        // when live BAR0 registers would return a conflicting selector (`0x00` or `0x59`).
        for (cached_sel, live_other, expected) in [
            (0x59, 0x00, Some(PwmSource::PmgrFan)),
            (0x5c, 0x59, Some(PwmSource::PmgrPwm)),
            (0x5e, 0x59, Some(PwmSource::ThermPwm)),
            // Cached VID (`0x57`, `0x5d`) and unknown (`0x01`, `0xff`) must never fall back to
            // live GPIO `0x00` / `SCI_FAN` or live `0x59`.
            (0x57, 0x00, None),
            (0x5d, 0x00, None),
            (0x01, 0x00, None),
            (0xff, 0x59, None),
        ] {
            let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(live_other));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin: SCI_FAN_GPIO_PIN,
                        out_hw_enum: cached_sel,
                        pin_enables: Some((1, 1)),
                    }),
                ),
                expected,
                "cached=0x{cached_sel:02x} live_other=0x{live_other:02x}"
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));
        }

        // Cached zero selector with missing/failed enable lookup (`pin_enables == None`) skips
        // `NV_PGC6_SCI_FAN_CFG0` (`_nv051586rm` `96db84..96dbee`): zero BAR0 reads, None.
        let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(0x59));
        assert_eq!(
            PwmSource::resolve_from_cached_gpio(
                &mut io,
                Some(CachedGpioPwmInput {
                    pin: SCI_FAN_GPIO_PIN,
                    out_hw_enum: 0,
                    pin_enables: None,
                }),
            ),
            None
        );
        assert_eq!((io.sci_reads, io.other_reads, io.writes), (0, 0, 0));

        // Cached zero selector with successful enable lookup reads `NV_PGC6_SCI_FAN_CFG0` once
        // BEFORE checking pin == 16 and off_enable == on_enable == 1 (`_nv051586rm` `96db88..96dbb8`),
        // without ever reading live GPIO registers.
        for (pin, enables) in [
            (0u8, (1u8, 1u8)),
            (15, (1, 1)),
            (17, (1, 1)),
            (63, (1, 1)),
            (SCI_FAN_GPIO_PIN, (0, 1)),
            (SCI_FAN_GPIO_PIN, (1, 0)),
            (SCI_FAN_GPIO_PIN, (0, 0)),
            (SCI_FAN_GPIO_PIN, (2, 1)),
        ] {
            let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(0x59));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin,
                        out_hw_enum: 0,
                        pin_enables: Some(enables),
                    }),
                ),
                None,
                "pin={pin} enables={enables:?}"
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (1, 0, 0));
        }

        // Eligible pin 16 (`off_enable == 1`, `on_enable == 1`): requires bit 27 on a non-fault
        // word (`0xbadf_5040`, `0xbad0_0000`, and `u32::MAX` all have bit 27 set and must fail).
        for bad_sci in [
            Ok(0x0000_0438),
            Ok(0x07ff_ffff),
            Ok(0xbad0_0000),
            Ok(0xbadf_5040),
            Ok(u32::MAX),
            Err(NvStatus(0x0f)),
        ] {
            let mut io = RoSciBar0Io::new(bad_sci, Ok(0x59));
            assert_eq!(
                PwmSource::resolve_from_cached_gpio(
                    &mut io,
                    Some(CachedGpioPwmInput {
                        pin: SCI_FAN_GPIO_PIN,
                        out_hw_enum: 0,
                        pin_enables: Some((1, 1)),
                    }),
                ),
                None
            );
            assert_eq!((io.sci_reads, io.other_reads, io.writes), (1, 0, 0));
        }

        // Valid Volta SCI_FAN resolution (Quadro GV100 / TITAN V): cached zero selector is not
        // overridden by conflicting live GPIO (`0x59`), performs 1 SCI_FAN_CFG0 read, 0 writes.
        let mut io = RoSciBar0Io::new(Ok(SCI_FAN_CFG0_ENABLE | 0x0438), Ok(0x59));
        assert_eq!(
            PwmSource::resolve_from_cached_gpio(
                &mut io,
                Some(CachedGpioPwmInput {
                    pin: SCI_FAN_GPIO_PIN,
                    out_hw_enum: 0,
                    pin_enables: Some((1, 1)),
                }),
            ),
            Some(PwmSource::SciFan)
        );
        assert_eq!((io.sci_reads, io.other_reads, io.writes), (1, 0, 0));
    }
}
