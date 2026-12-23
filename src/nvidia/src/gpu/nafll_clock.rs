//! Live NAFLL clock decode for pre-GSP GPUs.
//!
//! GP10x (`boot0` architecture `0x130`, implementation != 0) uses a 405 MHz
//! reference divided by 32 for its FLL output (`405 MHz / 32` per NDIV step);
//! GP100 and GV100 use the 7.5 MHz step. Raw request/status words come from
//! the four NAFLL domains (`GPC` `0x13_2a58`, `XBAR` `0x13_6458`, `SYS`
//! `0x13_6e58`, `NVD` `0x13_6658`).
//!
//! The raw word is the NAFLL `SW_FREQ_REQ` request, not the realized clock: on
//! GP102 at P0 it reads one NDIV step above the clock `nvidia-smi` reports
//! (`[O]` Tesla P40 `0x13_2a58` = `0x1020_07a5`, ndiv 122 -> 1 544 062 kHz).
use super::chip_arch::BootId;

/// Decode a raw NAFLL request/status word (`+0x58`) into 1x clock kHz.
pub fn decode_nafll_khz(boot0: u32, raw_reg: u32) -> Option<u32> {
    if (raw_reg >> 20) == 0xbad || raw_reg == u32::MAX {
        return None;
    }
    let ndiv = (raw_reg >> 4) & 0x1ff;
    if ndiv == 0 || ndiv > 300 {
        return None;
    }
    let boot_id = BootId::decode(boot0, 0);
    if boot_id.boot0_arch == 0x130 && boot_id.boot0_impl != 0x0 {
        Some(ndiv.saturating_mul(405_000) / 32)
    } else if ndiv >= 40 {
        Some(ndiv.saturating_mul(7_500))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_gp10x_and_gp100_gv100_steps() {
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
    }

    #[test]
    fn rejects_bad_and_out_of_range_registers() {
        let gp102_boot0 = 0x1320_00a1;
        assert_eq!(decode_nafll_khz(gp102_boot0, 0 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 301 << 4), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, 0xbadf_1100), None);
        assert_eq!(decode_nafll_khz(gp102_boot0, u32::MAX), None);
        let gp100_boot0 = 0x1300_00a1;
        assert_eq!(decode_nafll_khz(gp100_boot0, 39 << 4), None);
    }

    #[test]
    fn p106_090_idle_gpc_word_decodes_to_139_mhz() {
        // Stock P106-090 at P8 (idle): 0x13_2a58 = 0x3020_00bd -> ndiv 11.
        assert_eq!(decode_nafll_khz(0x1360_00a1, 0x3020_00bd), Some(139_218));
    }

    #[test]
    fn p40_gp102_idle_and_p0_gpc_words_decode() {
        let gp102_boot0 = 0x1320_00a1;
        // [O] Tesla P40 (GP102) at P8 idle: 0x13_2a58 = 0x1020_02b5 -> ndiv 43.
        assert_eq!(decode_nafll_khz(gp102_boot0, 0x1020_02b5), Some(544_218));
        // [O] Tesla P40 (GP102) at P0: 0x13_2a58 = 0x1020_07a5 -> ndiv 122, one
        // NDIV step above the clock nvidia-smi reports (SW_FREQ_REQ word).
        assert_eq!(decode_nafll_khz(gp102_boot0, 0x1020_07a5), Some(1_544_062));
    }

    #[test]
    fn p8_p0_classification_uses_ndiv_74_ceiling_for_gp10x() {
        use crate::rmapi::gpu::GpuFacts;
        let gp102 = 0x1320_00a1;
        let gp106 = 0x1360_00a1;
        let gp107 = 0x1370_00a1;
        let gp100 = 0x1300_00a1;
        let gv100 = 0x1400_00a1;

        assert_eq!(GpuFacts::p8_ceiling_khz(gp102), 936_562);
        assert_eq!(GpuFacts::p8_ceiling_khz(gp107), 936_562);
        assert_eq!(GpuFacts::p8_ceiling_khz(gp100), 555_000);
        assert_eq!(GpuFacts::p8_ceiling_khz(gv100), 555_000);

        // [E] idle desktop GP107 in P8: GP107 SW_FREQ_REQ ndiv 48 -> 607.5 MHz.
        let gp107_idle = decode_nafll_khz(gp107, 48 << 4).unwrap();
        assert_eq!(gp107_idle, 607_500);
        assert_eq!(GpuFacts::pstate_index_for(false, gp107_idle, gp107), 8);

        // [O] Tesla P40 P8 ndiv 43 stays P8, P0 ndiv 122 is P0.
        let p40_p8 = decode_nafll_khz(gp102, 0x1020_02b5).unwrap();
        assert_eq!(GpuFacts::pstate_index_for(false, p40_p8, gp102), 8);
        let p40_p0 = decode_nafll_khz(gp102, 0x1020_07a5).unwrap();
        assert_eq!(GpuFacts::pstate_index_for(false, p40_p0, gp102), 0);

        // [O] P106-090 P8 ndiv 11 stays P8.
        let p106_p8 = decode_nafll_khz(gp106, 0x3020_00bd).unwrap();
        assert_eq!(GpuFacts::pstate_index_for(false, p106_p8, gp106), 8);

        // Non-GP10x keeps the 555 MHz cutoff (GV100 ndiv 74 = 555 MHz is P0).
        assert_eq!(GpuFacts::pstate_index_for(false, 555_000, gv100), 0);
        assert_eq!(GpuFacts::pstate_index_for(true, 1_500_000, gv100), 8);
    }
}
