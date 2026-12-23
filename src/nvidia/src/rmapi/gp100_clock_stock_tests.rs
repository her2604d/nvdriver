//! Stock-parity regression test for the last two GP100 P-state rows.
//!
//! Pins rows 8 and 9 of the GP100 clock tables to the recorded stock
//! 580.178.04 order (two Tesla P100-PCIE-16GB, dcr000's recordings in
//! PR #713): `0x20809019` position 8 is domain `0x40` with the
//! 648-1080 MHz range, position 9 is domain `0x200000` with 3/3/3.
//! NVML pairs the P0 entries with the domain list by position, so the
//! rows must keep stock's order. No clock values are changed.

use crate::rmapi::nvml_ctrl;
use crate::rmapi::status;
extern crate std;

fn word(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

#[test]
fn gp100_p0_rows_8_and_9_match_the_recorded_domain_order() {
    let mut domains = std::vec![0u8; 10800];
    assert_eq!(nvml_ctrl::clk_domains_info_gp100(&mut domains), status::OK);
    assert_eq!(word(&domains, 0x30 + 0x150 * 8 + 4), 0x40, "domain 8");
    assert_eq!(word(&domains, 0x30 + 0x150 * 9 + 4), 0x20_0000, "domain 9");

    let mut info = std::vec![0u8; 14988];
    assert_eq!(nvml_ctrl::perf_pstates_info_gp100(&mut info), status::OK);
    let mut status_buf = std::vec![0u8; 19724];
    assert_eq!(
        nvml_ctrl::perf_pstates_status_gp100(&mut status_buf),
        status::OK
    );

    for (buf, base) in [(&info, 0x59c), (&status_buf, 0x74c)] {
        let e8 = base + 8 * 0x1c;
        assert_eq!(word(buf, e8), 5, "row 8 flags");
        assert_eq!(word(buf, e8 + 4), 648_000, "row 8 min");
        assert_eq!(word(buf, e8 + 12), 1_080_000, "row 8 max");
        assert_eq!(word(buf, e8 + 20), 810_000, "row 8 nominal");

        let e9 = base + 9 * 0x1c;
        assert_eq!(word(buf, e9), 3, "row 9 flags");
        assert_eq!(word(buf, e9 + 4), 3, "row 9 min");
        assert_eq!(word(buf, e9 + 12), 3, "row 9 max");
        assert_eq!(word(buf, e9 + 20), 3, "row 9 nominal");
    }

    // Status answer (0x74c): the second value of each pair is the status
    // maximum for a range's max slot and 0 for a fixed clock.
    assert_eq!(
        word(&status_buf, 0x74c + 8 * 0x1c + 8),
        648_000,
        "row 8 second min"
    );
    assert_eq!(
        word(&status_buf, 0x74c + 8 * 0x1c + 16),
        1_080_000,
        "row 8 second max"
    );
    assert_eq!(
        word(&status_buf, 0x74c + 8 * 0x1c + 24),
        810_000,
        "row 8 second nominal"
    );
    assert_eq!(
        word(&status_buf, 0x74c + 9 * 0x1c + 8),
        0,
        "row 9 second min"
    );
    assert_eq!(
        word(&status_buf, 0x74c + 9 * 0x1c + 16),
        0,
        "row 9 second max"
    );
    assert_eq!(
        word(&status_buf, 0x74c + 9 * 0x1c + 24),
        0,
        "row 9 second nominal"
    );
}
