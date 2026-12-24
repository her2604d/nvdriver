//! GTX 1080 Ti / GP102 engine interrupts for the Pascal runtime: the engines' non-stall interrupts
//! as RM events, and prompt service of the PMC stall bank (PGRAPH and PFIFO). Pure decision logic
//! over [`Bar0`]; the kernel side (`kernel/gp102_events.rs`) owns the MSI vector, RM event posting,
//! locks, and bring-up notes.
//!
//! Adapted from dcr000's GP100 fix (`c32b2ccf`). Registers (Nouveau v6.8, shared across GP10x):
//! - `NV_PMC_INTR(0)` `0x100` stall, `NV_PMC_INTR(1)` `0x104` non-stall; enables read back at
//!   `0x140`/`0x144`, set at `0x160`/`0x164`, cleared at `0x180`/`0x184`
//!   (`nvkm/subdev/mc/gp100.c` `gp100_mc_intr_update`, `gf100_mc_intr_stat`).
//! - One PMC bit per engine from `NV_PTOP_DEVICE_INFO` `0x22700`
//!   (`nvkm/subdev/top/gk104.c` `gk104_top_oneinit`: GR type 0, LCE type `0x13`).
//! - GR non-stall status `0x400120` bit 1, write 1 to clear; enabled by `0x400124 = 2` in
//!   `gp107_gr.rs` (`nvkm/engine/gr/gf100.c` `gf100_gr_init`).
//! - LCE `i` status `0x104410 + 0x80 * i`, bit 1 `NONBLOCKPIPE`, write 1 to clear; enable
//!   `0x10440c + 0x80 * i` (`nvkm/engine/ce/gp100.c` `gp100_ce_intr`).
//! - MSI re-arm `NV_XVE` `0x88704 = 0` (`nvkm/subdev/pci/gp100.c` `gp100_pci_msi_rearm`).

pub const PMC_INTR_STALL: u32 = 0x100;
pub const PMC_INTR_NONSTALL: u32 = 0x104;
pub const PMC_INTR_EN_STALL: u32 = 0x140;
pub const PMC_INTR_EN_NONSTALL: u32 = 0x144;
pub const PMC_INTR_EN_SET_STALL: u32 = 0x160;
pub const PMC_INTR_EN_SET_NONSTALL: u32 = 0x164;
pub const PMC_INTR_EN_CLEAR_STALL: u32 = 0x180;
pub const PMC_INTR_EN_CLEAR_NONSTALL: u32 = 0x184;
pub const MSI_REARM: u32 = 0x8_8704;
pub const PTOP_DEVICE_INFO: u32 = 0x2_2700;
pub const GR_NONSTALL_STATUS: u32 = 0x40_0120;
pub const GR_NONSTALL_ENABLE: u32 = 0x40_0124;
pub const CE_INTR_ENABLE: u32 = 0x10_440c;
pub const CE_INTR_STATUS: u32 = 0x10_4410;
pub const CE_STRIDE: u32 = 0x80;
pub const NONSTALL_BIT: u32 = 2;
/// `NV_PMC_INTR(0)` PFIFO bit (`NV_PMC_INTR_0_PFIFO`), also bit 8 of the stall enable/status bank.
/// It rolls up `NV_PFIFO_INTR_0`, including PBDMA `DEVICE` traps (`NV_PPBDMA_INTR_0_DEVICE`): a
/// channel host-class method stalls the PBDMA until the host clears the `NV_PPBDMA_METHOD` slots.
pub const PFIFO_STALL_BIT: u32 = 1 << 8;
/// `NV_PFIFO_INTR_0` (`0x2100`), `NV_PFIFO_INTR_EN_0` (`0x2140`) and
/// `NV_PFIFO_CFG0` (`0x2004`, low byte = `NUM_PBDMA`, the same word the FIFO load reads as
/// `pbdma_count`). Not `0x204`, which is the separate PBDMA enable-mask register. The signed
/// Pascal runtime never ran the RM FIFO StateLoad that enables these, so PFIFO never
/// asserted its PMC bit.
pub const PFIFO_INTR_0: u32 = 0x2100;
pub const PFIFO_INTR_EN_0: u32 = 0x2140;
pub const PFIFO_SCHEDULER_REG: u32 = 0x2528;
pub const PFIFO_CFG0: u32 = 0x2004;
/// `NV_PFIFO_INTR_PBDMA_ID_STATUS__SIZE_1`: PBDMAs of the GP10x FIFO (14).
pub const PFIFO_MAX_PBDMAS: u8 = 14;
/// What the original's FIFO StateLoad writes (`_nv027984rm` -> `fifo::init::initialize_interrupts`):
/// every PFIFO interrupt except the non-stall bit 31 (`PDB_PROP_GPU_ALTERNATE_TREE_ENABLED`
/// policy), and the scheduler mask.
pub const PFIFO_INTR_ENABLE_MASK: u32 = 0x7fff_ffff;
pub const PFIFO_SCHEDULER_MASK: u32 = 0x8000_0000;
/// `NV_PPBDMA_INTR_EN_0(0)` (`0x4010c`, stride `0x2000`).
pub const PBDMA_INTR_EN_0: u32 = 0x4_010c;
pub const MAX_LCE: usize = 9;
/// GP102 exposes CE0..CE3 (2 shared GRCEs + 2 async CEs, matching `kernel_ce::default_for_arch`).
pub const GP102_CE_PRESENT: u32 = 0x0f;

pub const SLOT_GR0: u32 = 0;
pub const fn slot_of_lce(lce: usize) -> u32 {
    1 + lce as u32
}

pub const STORM_WINDOW_NS: u64 = 100_000_000;
pub const STORM_LIMIT: u32 = 20_000;
pub const STALL_LIMIT: u32 = 500;
/// Bounded back-to-back GR stall re-service passes before parking a stubborn bit.
pub const MAX_STALL_RETRIES: u32 = 4;

pub mod mode {
    pub const NONSTALL: u32 = 1;
    pub const GR_STALL: u32 = 2;
}

/// Bring-up notes `0x4c47_03c0..0x4c47_03df` (separate from GP100's `0x4c47_03e0..0x4c47_03f0`).
pub mod note {
    pub const PFIFO_INTR_EN_BEFORE: u32 = 0x4c47_03c0;
    pub const PFIFO_INTR_EN_AFTER: u32 = 0x4c47_03c1;
    pub const PBDMA0_INTR_EN_BEFORE: u32 = 0x4c47_03c2;
    pub const START: u32 = 0x4c47_03d0;
    pub const NONSTALL_MASK: u32 = 0x4c47_03d1;
    pub const STALL_MASK: u32 = 0x4c47_03d2;
    pub const EN_STALL_BEFORE: u32 = 0x4c47_03d3;
    pub const EN_NONSTALL_BEFORE: u32 = 0x4c47_03d4;
    pub const SOURCE_ENABLES: u32 = 0x4c47_03d5;
    pub const IRQS: u32 = 0x4c47_03d7;
    pub const POSTS: u32 = 0x4c47_03d8;
    pub const SEEN: u32 = 0x4c47_03d9;
    pub const STALL_SERVICED: u32 = 0x4c47_03da;
    pub const FLAGS: u32 = 0x4c47_03db;
    pub const STUCK: u32 = 0x4c47_03dc;
    pub const FOREIGN: u32 = 0x4c47_03dd;
    pub const EN_NONSTALL_AFTER: u32 = 0x4c47_03de;
    pub const EN_STALL_AFTER: u32 = 0x4c47_03df;
}

pub mod flags {
    pub const TRIPPED: u32 = 1;
    pub const STALL_PARKED: u32 = 2;
    pub const POST_DEFERRED: u32 = 4;
    pub const STALL_LOCK_BUSY: u32 = 8;
    pub const STALL_STORM: u32 = 16;
}

pub trait Bar0 {
    fn rd(&mut self, offset: u32) -> u32;
    fn wr(&mut self, offset: u32, value: u32);
}

/// GP102/GP104/GP106 signed runtime: enable the PFIFO/PBDMA interrupt sources the boot path left
/// unprogrammed. That path never runs the RM FIFO StateLoad, so `NV_PFIFO_INTR_EN_0` (`0x2140`),
/// the scheduler mask (`0x2528`) and the PBDMA interrupt enables (`0x4010c`) keep their reset
/// values; without them `NV_PFIFO_INTR_0` (`0x2100`) never raises its PMC bit
/// (`NV_PMC_INTR_0_PFIFO`, bit 8), whatever the PMC stall enable says.
///
/// Runs the same leaves as the load (`fifo::init::initialize_interrupts`,
/// `initialize_pbdma_interrupts`) with the `PDB_PROP_GPU_ALTERNATE_TREE_ENABLED` mask policy and
/// the PBDMA count from `NV_PFIFO_CFG0` `0x2004` (low byte, clamped to 14). Returns `(0x2140
/// before, 0x2140 after, 0x4010c(0) before)` for the start notes.
pub fn enable_pfifo_interrupts(io: &mut impl Bar0) -> (u32, u32, u32) {
    use crate::fifo::init::{self, InterruptMasks};
    use crate::gpu::registers::RegisterIo;
    use nv_rs_abi::NvStatus;

    struct BarIo<'a, B: Bar0>(&'a mut B);
    impl<B: Bar0> RegisterIo for BarIo<'_, B> {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(self.0.rd(offset))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.0.wr(offset, value);
            Ok(())
        }
    }

    let before_en = io.rd(PFIFO_INTR_EN_0);
    let before_pbdma = io.rd(PBDMA_INTR_EN_0);
    let pbdmas = (io.rd(PFIFO_CFG0) & 0xff).min(u32::from(PFIFO_MAX_PBDMAS)) as u8;
    let mut bar = BarIo(io);
    let masks = InterruptMasks {
        fifo: PFIFO_INTR_ENABLE_MASK,
        scheduler: PFIFO_SCHEDULER_MASK,
    };
    // Same order as the load: scheduler mask, pending FIFO W1C, enable, then the PBDMAs.
    if init::initialize_interrupts(&mut bar, masks).is_ok() && pbdmas != 0 {
        let _ = init::initialize_pbdma_interrupts(&mut bar, pbdmas);
    }
    let after_en = bar.0.rd(PFIFO_INTR_EN_0);
    (before_en, after_en, before_pbdma)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routing {
    pub gr_bit: u32,
    pub ce_bit: [u32; MAX_LCE],
}

impl Routing {
    pub const NONE: Self = Self {
        gr_bit: u32::MAX,
        ce_bit: [u32::MAX; MAX_LCE],
    };

    pub fn from_ptop(mut read: impl FnMut(u32) -> u32, ce_present: u32) -> Self {
        let mut r = Self::NONE;
        let (mut kind, mut inst, mut intr) = (u32::MAX, 0u32, u32::MAX);
        for i in 0..64 {
            let d = read(i);
            if d == u32::MAX {
                break;
            }
            match d & 3 {
                0 => continue,
                1 => inst = (d >> 26) & 0xf,
                2 => {
                    if d & 8 != 0 {
                        intr = (d >> 15) & 0x1f;
                    }
                }
                _ => kind = (d >> 2) & 0x1fff_ffff,
            }
            if d & 0x8000_0000 != 0 {
                continue;
            }
            if kind == 0 && intr < 32 {
                r.gr_bit = intr;
            } else if kind == 0x13
                && (inst as usize) < MAX_LCE
                && intr < 32
                && ce_present & (1 << inst) != 0
            {
                r.ce_bit[inst as usize] = intr;
            }
            kind = u32::MAX;
            inst = 0;
            intr = u32::MAX;
        }
        r
    }

    pub fn nonstall_mask(&self) -> u32 {
        let mut m = if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        };
        for &b in self.ce_bit.iter() {
            if b < 32 {
                m |= 1 << b;
            }
        }
        m
    }

    pub fn gr_stall_mask(&self) -> u32 {
        if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        }
    }

    /// The PMC stall bits to service from the IRQ thread: the GR bit decoded from PTOP and the
    /// fixed PFIFO bit (`NV_PMC_INTR_0_PFIFO`). PFIFO reports PBDMA device-method traps
    /// (`NV_PPBDMA_INTR_0_DEVICE`), which stall a GL channel until the host clears the
    /// `NV_PPBDMA_METHOD` slots.
    pub fn stall_mask(&self) -> u32 {
        self.gr_stall_mask() | PFIFO_STALL_BIT
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Top {
    pub claimed: bool,
    pub slots: u32,
    pub stuck: u32,
    pub stall: bool,
    pub foreign: u32,
}

/// Hard-IRQ top half: reads both PMC trees, clears non-stall sources in `nonstall_mask`,
/// masks stuck non-stall bits, masks our GR stall bit for the thread, and masks foreign
/// enabled stall bits. Caller re-arms MSI (`MSI_REARM = 0`) after this returns.
pub fn top(io: &mut impl Bar0, routing: &Routing, nonstall_mask: u32, stall_mask: u32) -> Top {
    let mut t = Top::default();
    let stall = io.rd(PMC_INTR_STALL);
    let en0 = io.rd(PMC_INTR_EN_STALL);
    let raw = io.rd(PMC_INTR_NONSTALL);
    if stall == u32::MAX || raw == u32::MAX {
        return t;
    }
    if stall_mask != 0 && stall & stall_mask != 0 {
        io.wr(PMC_INTR_EN_CLEAR_STALL, stall_mask);
        t.stall = true;
        t.claimed = true;
    }
    if en0 != u32::MAX {
        let foreign = stall & en0 & !stall_mask;
        if foreign != 0 {
            io.wr(PMC_INTR_EN_CLEAR_STALL, foreign);
            t.foreign = foreign;
            t.claimed = true;
        }
    }
    let p = raw & nonstall_mask;
    if p == 0 {
        return t;
    }
    t.claimed = true;
    if routing.gr_bit < 32 && p & (1 << routing.gr_bit) != 0 {
        let s = io.rd(GR_NONSTALL_STATUS);
        if s != u32::MAX && s & NONSTALL_BIT != 0 {
            io.wr(GR_NONSTALL_STATUS, NONSTALL_BIT);
            t.slots |= 1 << SLOT_GR0;
        } else {
            t.stuck |= 1 << routing.gr_bit;
        }
    }
    for (i, &b) in routing.ce_bit.iter().enumerate() {
        if b >= 32 || p & (1 << b) == 0 {
            continue;
        }
        let r = CE_INTR_STATUS + CE_STRIDE * i as u32;
        let s = io.rd(r);
        if s != u32::MAX && s & NONSTALL_BIT != 0 {
            io.wr(r, NONSTALL_BIT);
            t.slots |= 1 << slot_of_lce(i);
        } else {
            t.stuck |= 1 << b;
        }
    }
    let cleared = routing_bits_of_slots(routing, t.slots);
    t.stuck &= !cleared;
    if t.stuck != 0 {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, t.stuck);
    }
    t
}

fn routing_bits_of_slots(routing: &Routing, slots: u32) -> u32 {
    let mut m = 0;
    if slots & (1 << SLOT_GR0) != 0 && routing.gr_bit < 32 {
        m |= 1 << routing.gr_bit;
    }
    for (i, &b) in routing.ce_bit.iter().enumerate() {
        if b < 32 && slots & (1 << slot_of_lce(i)) != 0 {
            m |= 1 << b;
        }
    }
    m
}

pub fn rate_tick(start: u64, count: u32, now: u64, window_ns: u64, limit: u32) -> (u64, u32, bool) {
    if count == 0 || now < start || now - start >= window_ns {
        return (now, 1, false);
    }
    let count = count.saturating_add(1);
    (start, count, count > limit)
}

pub fn storm_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STORM_LIMIT)
}

pub fn stall_tick(start: u64, count: u32, now: u64) -> (u64, u32, bool) {
    rate_tick(start, count, now, STORM_WINDOW_NS, STALL_LIMIT)
}

/// Packs GR `0x400124` and CE0..3 `0x10440c`, 6 bits each (bits 5:0 GR, 11:6 CE0 .. 29:24 CE3).
pub fn pack_source_enables(gr: u32, ce: [u32; 4]) -> u32 {
    (gr & 0x3f)
        | (ce[0] & 0x3f) << 6
        | (ce[1] & 0x3f) << 12
        | (ce[2] & 0x3f) << 18
        | (ce[3] & 0x3f) << 24
}

pub fn pack_seen(slots: u32, registered: u32) -> u32 {
    (slots & 0xffff) | registered.min(0xffff) << 16
}

/// Chips whose signed runtime runs this service on an MSI vector: GP102, GP106, and GP104, which
/// share GP102's PMC interrupt layout, FIFO/PBDMA registers and CE0..3 present mask (`0x0f`,
/// `kernel_ce::default_for_arch`). GP104 also reaches the signed runtime without its opt-in (boot
/// clocks), so the service runs there only with `gp104_runtime_boost=1`.
pub const fn serves_chip(
    id: crate::gpu::legacy_hal::chip::ChipId,
    gp104_runtime_boost: bool,
) -> bool {
    use crate::gpu::legacy_hal::chip::ChipId;
    match id {
        ChipId::Gp102 | ChipId::Gp106 => true,
        ChipId::Gp104 => gp104_runtime_boost,
        _ => false,
    }
}

#[cfg(test)]
#[path = "gp102_nonstall_tests.rs"]
mod tests;
