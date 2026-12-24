extern crate std;

use super::*;
use std::collections::HashMap;
use std::vec::Vec;

const CHAIN: u32 = 0x8000_0000;

fn engine_type(kind: u32) -> u32 {
    kind << 2 | 3 | CHAIN
}
fn data(inst: u32) -> u32 {
    inst << 26 | 1 | CHAIN
}
fn enum_intr(intr: u32) -> u32 {
    intr << 15 | 8 | 2
}

/// Synthetic GP102-like table: GR on bit 12, LCE0..4 on bits 5, 6, 7, 10, 11.
fn ptop() -> Vec<u32> {
    let mut t = std::vec![engine_type(0), data(0), enum_intr(12)];
    for (inst, intr) in [(0, 5), (1, 6), (2, 7), (3, 10), (4, 11)] {
        t.extend([engine_type(0x13), data(inst), enum_intr(intr)]);
    }
    t.extend([engine_type(0x0e), data(0), 2]);
    t.resize(64, 0);
    t
}

#[derive(Default)]
struct Mock {
    regs: HashMap<u32, u32>,
    writes: Vec<(u32, u32)>,
}

impl Mock {
    fn set(&mut self, a: u32, v: u32) {
        self.regs.insert(a, v);
    }
    fn wrote(&self, a: u32) -> Vec<u32> {
        self.writes
            .iter()
            .filter(|w| w.0 == a)
            .map(|w| w.1)
            .collect()
    }
}

impl Bar0 for Mock {
    fn rd(&mut self, a: u32) -> u32 {
        *self.regs.get(&a).unwrap_or(&0)
    }
    fn wr(&mut self, a: u32, v: u32) {
        self.writes.push((a, v));
        if a == GR_NONSTALL_STATUS || (CE_INTR_STATUS..CE_INTR_STATUS + 9 * CE_STRIDE).contains(&a)
        {
            let cur = self.rd(a);
            self.regs.insert(a, cur & !v);
        }
    }
}

/// Registers with plain write semantics plus W1C on `NV_PFIFO_INTR_0`.
struct FifoMock(HashMap<u32, u32>);
impl Bar0 for FifoMock {
    fn rd(&mut self, a: u32) -> u32 {
        *self.0.get(&a).unwrap_or(&0)
    }
    fn wr(&mut self, a: u32, v: u32) {
        if a == PFIFO_INTR_0 {
            let cur = self.rd(a);
            self.0.insert(a, cur & !v);
        } else {
            self.0.insert(a, v);
        }
    }
}

#[test]
fn enable_pfifo_interrupts_writes_the_fifo_load_enables() {
    let mut m = FifoMock(HashMap::new());
    m.0.insert(PFIFO_CFG0, 0x3);
    m.0.insert(PFIFO_INTR_0, u32::MAX);
    for pbdma in 0..3u32 {
        m.0.insert(0x4_013c + pbdma * 0x2000, u32::MAX);
    }
    let (before, after, pbdma_before) = enable_pfifo_interrupts(&mut m);
    assert_eq!(
        (before, after, pbdma_before),
        (0, PFIFO_INTR_ENABLE_MASK, 0)
    );
    assert_eq!(m.rd(PFIFO_INTR_EN_0), PFIFO_INTR_ENABLE_MASK);
    assert_eq!(m.rd(PFIFO_SCHEDULER_REG), PFIFO_SCHEDULER_MASK);
    assert_eq!(m.rd(PFIFO_INTR_0), 0);
    for pbdma in 0..3u32 {
        let base = 0x40000 + pbdma * 0x2000;
        assert_eq!(m.rd(base + 0x10c), 0xffff_f7ff);
        assert_eq!(m.rd(base + 0x13c), 0xffff_f7ff);
        assert_eq!(m.rd(base + 0x108), u32::MAX);
        assert_eq!(m.rd(base + 0x148), u32::MAX);
        assert_eq!(m.rd(base + 0x14c), u32::MAX);
    }
    assert_eq!(m.rd(0x40000 + 3 * 0x2000 + 0x10c), 0, "PBDMA 3 left alone");
}

#[test]
fn enable_pfifo_interrupts_clamps_the_pbdma_count() {
    let mut m = FifoMock(HashMap::new());
    m.0.insert(PFIFO_CFG0, 0xff);
    let _ = enable_pfifo_interrupts(&mut m);
    let last = 0x40000 + 13 * 0x2000;
    assert_eq!(m.rd(last + 0x10c), 0xffff_f7ff, "PBDMA 13 enabled");
    assert_eq!(m.rd(last + 0x2000 + 0x10c), 0, "PBDMA 14 not touched");
}

#[test]
fn enable_pfifo_interrupts_zero_pbdmas_leaves_pbdma_registers_alone() {
    let mut m = FifoMock(HashMap::new());
    m.0.insert(PFIFO_CFG0, 0);
    let (before, after, pbdma_before) = enable_pfifo_interrupts(&mut m);
    assert_eq!(
        (before, after, pbdma_before),
        (0, PFIFO_INTR_ENABLE_MASK, 0)
    );
    assert_eq!(m.rd(0x40000 + 0x10c), 0);
    assert_eq!(m.rd(0x40000 + 0x13c), 0);
}

fn routing() -> Routing {
    let t = ptop();
    Routing::from_ptop(|i| t[i as usize], GP102_CE_PRESENT)
}

#[test]
fn ptop_decodes_gr_and_gp102_present_lces_only() {
    let r = routing();
    assert_eq!(r.gr_bit, 12);
    assert_eq!(&r.ce_bit[..5], &[5, 6, 7, 10, u32::MAX]);
    assert!(r.ce_bit[4..].iter().all(|&b| b == u32::MAX));
    assert_eq!(
        r.nonstall_mask(),
        1 << 12 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10
    );
    assert_eq!(r.gr_stall_mask(), 1 << 12);
    assert_eq!(r.stall_mask(), 1 << 12 | PFIFO_STALL_BIT);
}

#[test]
fn ptop_all_ones_or_empty_decodes_nothing() {
    let r = Routing::from_ptop(|_| u32::MAX, GP102_CE_PRESENT);
    assert_eq!(r, Routing::NONE);
    assert_eq!(r.nonstall_mask(), 0);
    assert_eq!(r.gr_stall_mask(), 0);
    assert_eq!(r.stall_mask(), PFIFO_STALL_BIT);
    let r = Routing::from_ptop(|_| 0, GP102_CE_PRESENT);
    assert_eq!(r, Routing::NONE);
}

#[test]
fn top_clears_gr_and_ce_sources_and_reports_slots() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, 2);
    m.set(CE_INTR_STATUS + 3 * CE_STRIDE, 2 | 1);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0 | 1 << slot_of_lce(3));
    assert_eq!(t.stuck, 0);
    assert_eq!(m.wrote(GR_NONSTALL_STATUS), [2]);
    assert_eq!(m.wrote(CE_INTR_STATUS + 3 * CE_STRIDE), [2]);
    assert_eq!(m.rd(CE_INTR_STATUS + 3 * CE_STRIDE), 1);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
    assert!(m.wrote(PMC_INTR_EN_CLEAR_STALL).is_empty());
    assert!(m.wrote(MSI_REARM).is_empty());
}

#[test]
fn top_shared_gr_and_ce_bit_is_not_marked_stuck_when_one_clears() {
    let mut r = Routing::NONE;
    r.gr_bit = 12;
    r.ce_bit[0] = 12;
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 1 << SLOT_GR0);
    assert_eq!(t.stuck, 0);
    assert!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL).is_empty());
}

#[test]
fn top_masks_a_bit_whose_source_shows_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 7);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert!(t.claimed);
    assert_eq!(t.slots, 0);
    assert_eq!(t.stuck, 1 << 7);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_NONSTALL), [1 << 7]);
}

#[test]
fn top_ignores_bits_outside_the_mask_and_unclaimed_interrupts() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_NONSTALL, 1 << 11 | 1 << 12);
    m.set(GR_NONSTALL_STATUS, 2);
    let t = top(&mut m, &r, 1 << 5 | 1 << 6 | 1 << 7 | 1 << 10, 0);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_masks_our_stall_bits_for_the_thread_and_foreign_ones_for_good() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12 | PFIFO_STALL_BIT | 1 << 24);
    m.set(PMC_INTR_EN_STALL, 1 << 12 | PFIFO_STALL_BIT | 1 << 24);
    let t = top(&mut m, &r, r.nonstall_mask(), r.stall_mask());
    assert!(t.claimed && t.stall);
    assert_eq!(t.foreign, 1 << 24);
    assert_eq!(
        m.wrote(PMC_INTR_EN_CLEAR_STALL),
        [1 << 12 | PFIFO_STALL_BIT, 1 << 24]
    );
}

#[test]
fn top_services_a_pfifo_only_stall_without_pgraph() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, PFIFO_STALL_BIT);
    let t = top(&mut m, &r, 0, r.stall_mask());
    assert!(t.claimed && t.stall);
    assert_eq!(t.foreign, 0);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_STALL), [r.stall_mask()]);
}

#[test]
fn top_gr_and_ce_nonstall_still_clear_with_pfifo_stall_pending() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, PFIFO_STALL_BIT);
    m.set(PMC_INTR_NONSTALL, 1 << 12 | 1 << 10);
    m.set(GR_NONSTALL_STATUS, 2);
    m.set(CE_INTR_STATUS + 3 * CE_STRIDE, 2);
    let t = top(&mut m, &r, r.nonstall_mask(), r.stall_mask());
    assert!(t.claimed && t.stall);
    assert_eq!(t.slots, 1 << SLOT_GR0 | 1 << slot_of_lce(3));
    assert_eq!(t.stuck, 0);
    assert_eq!(t.foreign, 0);
    assert_eq!(m.wrote(PMC_INTR_EN_CLEAR_STALL), [r.stall_mask()]);
    assert_eq!(m.wrote(GR_NONSTALL_STATUS), [2]);
    assert_eq!(m.wrote(CE_INTR_STATUS + 3 * CE_STRIDE), [2]);
}

#[test]
fn top_stall_bit_is_seen_even_when_the_enable_does_not_read_back() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, 0, r.gr_stall_mask());
    assert!(t.stall);
    assert_eq!(t.foreign, 0);
}

#[test]
fn top_without_stall_service_leaves_a_pending_disabled_stall_bit_alone() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, 1 << 12);
    let t = top(&mut m, &r, r.nonstall_mask(), 0);
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn top_on_a_lost_gpu_does_nothing() {
    let r = routing();
    let mut m = Mock::default();
    m.set(PMC_INTR_STALL, u32::MAX);
    m.set(PMC_INTR_EN_STALL, u32::MAX);
    m.set(PMC_INTR_NONSTALL, u32::MAX);
    let t = top(&mut m, &r, r.nonstall_mask(), r.gr_stall_mask());
    assert_eq!(t, Top::default());
    assert!(m.writes.is_empty());
}

#[test]
fn storm_guard_trips_only_above_the_limit_inside_one_window() {
    let (mut s, mut c) = (0u64, 0u32);
    let t0 = 5_000_000_000u64;
    let mut tripped = false;
    for i in 0..STORM_LIMIT {
        let (ns, nc, trip) = storm_tick(s, c, t0 + u64::from(i));
        s = ns;
        c = nc;
        tripped |= trip;
    }
    assert!(!tripped);
    assert_eq!(c, STORM_LIMIT);
    let (_, _, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS - 1);
    assert!(trip);
    let (ns, nc, trip) = storm_tick(s, c, t0 + STORM_WINDOW_NS);
    assert_eq!((ns, nc, trip), (t0 + STORM_WINDOW_NS, 1, false));
    assert_eq!(storm_tick(t0, 10, t0 - 1), (t0 - 1, 1, false));
}

#[test]
fn stall_guard_has_its_own_lower_limit() {
    let (mut s, mut c) = (0u64, 0u32);
    let mut trips = 0;
    for i in 0..=STALL_LIMIT {
        let (ns, nc, trip) = stall_tick(s, c, 1_000 + u64::from(i));
        s = ns;
        c = nc;
        trips += u32::from(trip);
    }
    assert_eq!(trips, 1);
    const { assert!(STALL_LIMIT < STORM_LIMIT) };
}

#[test]
fn packing() {
    assert_eq!(
        pack_source_enables(2, [7, 0x3f, 1, 0x15]),
        2 | (7 << 6) | (0x3f << 12) | (1 << 18) | (0x15 << 24)
    );
    assert_eq!(pack_seen(0b1011, 70_000), 0xffff_000b);
}

#[test]
fn serves_gp102_gp104_and_gp106_only() {
    use crate::gpu::legacy_hal::chip::ChipId;
    for opt_in in [false, true] {
        assert!(serves_chip(ChipId::Gp102, opt_in));
        assert!(serves_chip(ChipId::Gp106, opt_in));
        assert!(!serves_chip(ChipId::Gp107, opt_in));
    }
    // GP104 reaches the signed runtime at boot clocks too; the MSI service stays opt-in there.
    assert!(serves_chip(ChipId::Gp104, true));
    assert!(!serves_chip(ChipId::Gp104, false));
}
