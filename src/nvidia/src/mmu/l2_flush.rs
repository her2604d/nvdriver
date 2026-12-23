//! GPU L2 cache flush and system-memory eviction (`NV_UFLUSH_*` BAR0 registers).
//!
//! Verified by MMIO trace on GP102 (GTX 1080 Ti, stock 580.178.04) and NVIDIA's
//! open-gpu-kernel-modules (`dev_flush.h`, `kern_mem_sys_gm107.c`):
//! evicting GPU-cacheable system memory writes `1` and polls `(val & 0x3) == 0`
//! (`PENDING` | `OUTSTANDING`) in order on:
//!   1. `NV_UFLUSH_FB_FLUSH` (`0x70000`)
//!   2. `NV_UFLUSH_L2_FLUSH_DIRTY` (`0x70010`)
//!   3. `NV_UFLUSH_L2_SYSMEM_INVALIDATE` (`0x70004`)

use nv_rs_abi::NvStatus;

pub const NV_UFLUSH_FB_FLUSH: u32 = 0x0007_0000;
pub const NV_UFLUSH_L2_SYSMEM_INVALIDATE: u32 = 0x0007_0004;
pub const NV_UFLUSH_L2_PEERMEM_INVALIDATE: u32 = 0x0007_0008;
pub const NV_UFLUSH_L2_CLEAN_COMPTAGS: u32 = 0x0007_000c;
pub const NV_UFLUSH_L2_FLUSH_DIRTY: u32 = 0x0007_0010;

pub const UFLUSH_TRIGGER: u32 = 1;
pub const UFLUSH_BUSY_MASK: u32 = 0x3;

/// Operation bitmask shared with `nv_rs_rmapi_os_flush_gpu_cache(gpu_id, op_mask)`.
pub const OP_FB_FLUSH: u32 = 1 << 0;
pub const OP_L2_FLUSH_DIRTY: u32 = 1 << 1;
pub const OP_L2_SYSMEM_INVALIDATE: u32 = 1 << 2;
pub const OP_L2_PEERMEM_INVALIDATE: u32 = 1 << 3;
pub const OP_L2_CLEAN_COMPTAGS: u32 = 1 << 4;

/// Full sysmem L2 write-back + invalidate sequence (`0x70000` -> `0x70010` -> `0x70004`).
pub const OP_EVICT_SYSMEM: u32 = OP_FB_FLUSH | OP_L2_FLUSH_DIRTY | OP_L2_SYSMEM_INVALIDATE;

const NV2080_CTRL_FB_FLUSH_GPU_CACHE_MAX_ADDRESSES: u32 = 500;
const FLUSH_PARAMS_ADDR_COUNT_OFF: usize = 4000;
const FLUSH_PARAMS_FLAGS_OFF: usize = 4016;
const FLUSH_PARAMS_MIN_LEN: usize = 4020;

const APERTURE_VIDEO_MEMORY: u32 = 0;
const APERTURE_SYSTEM_MEMORY: u32 = 1;
const APERTURE_PEER_MEMORY: u32 = 2;
const APERTURE_DIRTY_MEMORY: u32 = 3;
const APERTURE_COMPTAG_MEMORY: u32 = 4;

const STATUS_INVALID_ARGUMENT: NvStatus = NvStatus(0x1f);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushError {
    DeviceLost { reg: u32 },
    Timeout { reg: u32, last_val: u32 },
}

/// Executes the requested `NV_UFLUSH_*` operations in hardware order with a bounded poll
/// per register. Any I/O error or `0xffff_ffff` read aborts with [`FlushError::DeviceLost`];
/// exhausting `max_polls` with busy bits set aborts with [`FlushError::Timeout`].
pub fn flush_regs<R, W>(
    op_mask: u32,
    max_polls: u32,
    mut read32: R,
    mut write32: W,
) -> Result<(), FlushError>
where
    R: FnMut(u32) -> Result<u32, ()>,
    W: FnMut(u32, u32) -> Result<(), ()>,
{
    const STEPS: [(u32, u32); 5] = [
        (OP_FB_FLUSH, NV_UFLUSH_FB_FLUSH),
        (OP_L2_FLUSH_DIRTY, NV_UFLUSH_L2_FLUSH_DIRTY),
        (OP_L2_SYSMEM_INVALIDATE, NV_UFLUSH_L2_SYSMEM_INVALIDATE),
        (OP_L2_PEERMEM_INVALIDATE, NV_UFLUSH_L2_PEERMEM_INVALIDATE),
        (OP_L2_CLEAN_COMPTAGS, NV_UFLUSH_L2_CLEAN_COMPTAGS),
    ];

    for &(bit, reg) in &STEPS {
        if (op_mask & bit) == 0 {
            continue;
        }
        if write32(reg, UFLUSH_TRIGGER).is_err() {
            return Err(FlushError::DeviceLost { reg });
        }
        let mut last_val = UFLUSH_TRIGGER;
        let mut done = false;
        for _ in 0..max_polls {
            let val = match read32(reg) {
                Ok(v) if v != u32::MAX => v,
                _ => return Err(FlushError::DeviceLost { reg }),
            };
            last_val = val;
            if (val & UFLUSH_BUSY_MASK) == 0 {
                done = true;
                break;
            }
        }
        if !done {
            return Err(FlushError::Timeout { reg, last_val });
        }
    }
    Ok(())
}

/// Decodes `NV2080_CTRL_CMD_FB_FLUSH_GPU_CACHE` (`0x2080130e`, 4024 B) into an `OP_*` mask.
pub fn decode_fb_flush_gpu_cache(params: &[u8]) -> Result<u32, NvStatus> {
    if params.len() < FLUSH_PARAMS_MIN_LEN {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    let addr_count = u32::from_le_bytes([
        params[FLUSH_PARAMS_ADDR_COUNT_OFF],
        params[FLUSH_PARAMS_ADDR_COUNT_OFF + 1],
        params[FLUSH_PARAMS_ADDR_COUNT_OFF + 2],
        params[FLUSH_PARAMS_ADDR_COUNT_OFF + 3],
    ]);
    let flags = u32::from_le_bytes([
        params[FLUSH_PARAMS_FLAGS_OFF],
        params[FLUSH_PARAMS_FLAGS_OFF + 1],
        params[FLUSH_PARAMS_FLAGS_OFF + 2],
        params[FLUSH_PARAMS_FLAGS_OFF + 3],
    ]);
    let aperture = flags & 0x7;
    let write_back = ((flags >> 3) & 1) != 0;
    let invalidate = ((flags >> 4) & 1) != 0;
    let full_cache = ((flags >> 5) & 1) != 0;
    let fb_flush = ((flags >> 6) & 1) != 0;

    if aperture > APERTURE_COMPTAG_MEMORY {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    if !full_cache && addr_count > NV2080_CTRL_FB_FLUSH_GPU_CACHE_MAX_ADDRESSES {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    if flags == 0 {
        return Ok(0);
    }

    let mut op = if fb_flush { OP_FB_FLUSH } else { 0 };
    match aperture {
        APERTURE_VIDEO_MEMORY => {
            if write_back {
                op |= OP_FB_FLUSH | OP_L2_FLUSH_DIRTY;
            }
        }
        APERTURE_SYSTEM_MEMORY => {
            if write_back {
                op |= OP_FB_FLUSH | OP_L2_FLUSH_DIRTY;
            }
            if invalidate {
                op |= OP_FB_FLUSH | OP_L2_SYSMEM_INVALIDATE;
            }
        }
        APERTURE_PEER_MEMORY => {
            if write_back {
                op |= OP_FB_FLUSH | OP_L2_FLUSH_DIRTY;
            }
            if invalidate {
                op |= OP_FB_FLUSH | OP_L2_PEERMEM_INVALIDATE;
            }
        }
        APERTURE_DIRTY_MEMORY => {
            op |= OP_FB_FLUSH | OP_L2_FLUSH_DIRTY;
        }
        APERTURE_COMPTAG_MEMORY => {
            op |= OP_FB_FLUSH | OP_L2_CLEAN_COMPTAGS;
        }
        _ => return Err(STATUS_INVALID_ARGUMENT),
    }
    Ok(op)
}

/// Returns `true` if `pte` is a valid MMU v2 or v3 coherent-sysmem PTE with GPU L2 caching
/// enabled (`VALID=1`, `APERTURE=SYSTEM_COHERENT (2)`, `VOL/UNCACHED=0`).
#[inline]
pub const fn is_cached_sysmem_pte(pte: u64) -> bool {
    (pte & 1) != 0 && ((pte >> 1) & 3) == 2 && (pte & 8) == 0
}

/// Live count of GPU-cached coherent-sysmem PTEs in a single GPU page-table tree.
///
/// Replaces a sticky boolean so VA-space destroy and module cleanup evict L2 only when at
/// least one cached sysmem PTE is still live in the tree. Uses saturating arithmetic so a
/// mismatch can never overflow-panic in the kernel (`overflow-checks = yes`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CachedSysmemPteCount {
    live: u64,
}

impl CachedSysmemPteCount {
    #[inline]
    pub const fn new() -> Self {
        Self { live: 0 }
    }

    /// Number of currently live cached-sysmem PTEs.
    #[inline]
    pub const fn live(&self) -> u64 {
        self.live
    }

    /// Whether tearing down the page tree still requires an L2 sysmem eviction.
    #[inline]
    pub const fn needs_evict(&self) -> bool {
        self.live != 0
    }

    /// Resets the count when the tree is destroyed.
    #[inline]
    pub fn reset(&mut self) {
        self.live = 0;
    }

    /// Accounts for writing `new_pte` over `old_pte` in one PTE slot (4 KiB leaf or 2 MiB PDE0).
    ///
    /// Returns `true` if a cached sysmem PTE was removed (`old_pte` was cached sysmem and
    /// `new_pte` is not).
    #[inline]
    pub fn record_replace(&mut self, old_pte: u64, new_pte: u64) -> bool {
        match (is_cached_sysmem_pte(old_pte), is_cached_sysmem_pte(new_pte)) {
            (false, true) => {
                self.live = self.live.saturating_add(1);
                false
            }
            (true, false) => {
                self.live = self.live.saturating_sub(1);
                true
            }
            _ => false,
        }
    }

    /// Accounts for clearing one PTE slot (`old_pte` -> `0`).
    ///
    /// Returns `true` if `old_pte` was a cached sysmem PTE.
    #[inline]
    pub fn record_clear(&mut self, old_pte: u64) -> bool {
        self.record_replace(old_pte, 0)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::cell::RefCell;
    use std::vec::Vec;

    use super::*;
    use crate::uvm::mmu_v2::{
        make_pte_4k, make_pte_peer_4k_kind, make_sked_reflected_pte, make_sparse_pte, PAGE_2M,
        PAGE_4K, PTE_KIND_PITCH,
    };
    use crate::uvm::mmu_v3;
    use crate::uvm::va_space::Protection;
    use std::collections::BTreeMap;

    #[test]
    fn evict_sysmem_writes_and_polls_in_hardware_order() {
        let ops: RefCell<Vec<(char, u32, u32)>> = RefCell::new(Vec::new());
        let mut fb_polls = 0u32;
        let res = flush_regs(
            OP_EVICT_SYSMEM,
            16,
            |reg| {
                let val = if reg == NV_UFLUSH_FB_FLUSH && fb_polls == 0 {
                    fb_polls += 1;
                    1
                } else {
                    0
                };
                ops.borrow_mut().push(('R', reg, val));
                Ok(val)
            },
            |reg, val| {
                ops.borrow_mut().push(('W', reg, val));
                Ok(())
            },
        );
        assert_eq!(res, Ok(()));
        assert_eq!(
            *ops.borrow(),
            std::vec![
                ('W', NV_UFLUSH_FB_FLUSH, 1),
                ('R', NV_UFLUSH_FB_FLUSH, 1),
                ('R', NV_UFLUSH_FB_FLUSH, 0),
                ('W', NV_UFLUSH_L2_FLUSH_DIRTY, 1),
                ('R', NV_UFLUSH_L2_FLUSH_DIRTY, 0),
                ('W', NV_UFLUSH_L2_SYSMEM_INVALIDATE, 1),
                ('R', NV_UFLUSH_L2_SYSMEM_INVALIDATE, 0),
            ]
        );
    }

    #[test]
    fn flush_regs_times_out_when_pending_or_outstanding_stays_set() {
        let mut polls = 0u32;
        let err = flush_regs(
            OP_EVICT_SYSMEM,
            5,
            |reg| {
                if reg == NV_UFLUSH_L2_FLUSH_DIRTY {
                    polls += 1;
                    Ok(2) // OUTSTANDING stuck high
                } else {
                    Ok(0)
                }
            },
            |_, _| Ok(()),
        );
        assert_eq!(
            err,
            Err(FlushError::Timeout {
                reg: NV_UFLUSH_L2_FLUSH_DIRTY,
                last_val: 2,
            })
        );
        assert_eq!(polls, 5);
    }

    #[test]
    fn flush_regs_reports_device_lost_on_all_ones_or_io_error() {
        let err_ff = flush_regs(OP_EVICT_SYSMEM, 8, |_| Ok(u32::MAX), |_, _| Ok(()));
        assert_eq!(
            err_ff,
            Err(FlushError::DeviceLost {
                reg: NV_UFLUSH_FB_FLUSH
            })
        );

        let err_wr = flush_regs(
            OP_EVICT_SYSMEM,
            8,
            |_| Ok(0),
            |reg, _| {
                if reg == NV_UFLUSH_L2_SYSMEM_INVALIDATE {
                    Err(())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            err_wr,
            Err(FlushError::DeviceLost {
                reg: NV_UFLUSH_L2_SYSMEM_INVALIDATE,
            })
        );
    }

    #[test]
    fn decode_fb_flush_gpu_cache_maps_flags_and_rejects_invalid() {
        let mut buf = std::vec![0u8; 4024];
        // Zeroed params -> no-op OK.
        assert_eq!(decode_fb_flush_gpu_cache(&buf), Ok(0));

        // Sysmem full-cache write-back + invalidate -> OP_EVICT_SYSMEM.
        let flags = APERTURE_SYSTEM_MEMORY | (1 << 3) | (1 << 4) | (1 << 5);
        buf[FLUSH_PARAMS_FLAGS_OFF..FLUSH_PARAMS_FLAGS_OFF + 4]
            .copy_from_slice(&flags.to_le_bytes());
        assert_eq!(decode_fb_flush_gpu_cache(&buf), Ok(OP_EVICT_SYSMEM));

        // Peermem invalidate only -> FB_FLUSH + L2_PEERMEM_INVALIDATE.
        let flags_peer = APERTURE_PEER_MEMORY | (1 << 4) | (1 << 5);
        buf[FLUSH_PARAMS_FLAGS_OFF..FLUSH_PARAMS_FLAGS_OFF + 4]
            .copy_from_slice(&flags_peer.to_le_bytes());
        assert_eq!(
            decode_fb_flush_gpu_cache(&buf),
            Ok(OP_FB_FLUSH | OP_L2_PEERMEM_INVALIDATE)
        );

        // Comptag aperture -> FB_FLUSH + L2_CLEAN_COMPTAGS.
        let flags_ctag = APERTURE_COMPTAG_MEMORY | (1 << 5);
        buf[FLUSH_PARAMS_FLAGS_OFF..FLUSH_PARAMS_FLAGS_OFF + 4]
            .copy_from_slice(&flags_ctag.to_le_bytes());
        assert_eq!(
            decode_fb_flush_gpu_cache(&buf),
            Ok(OP_FB_FLUSH | OP_L2_CLEAN_COMPTAGS)
        );

        // Invalid aperture (5) -> INVALID_ARGUMENT.
        let flags_bad = 5u32 | (1 << 5);
        buf[FLUSH_PARAMS_FLAGS_OFF..FLUSH_PARAMS_FLAGS_OFF + 4]
            .copy_from_slice(&flags_bad.to_le_bytes());
        assert_eq!(
            decode_fb_flush_gpu_cache(&buf),
            Err(STATUS_INVALID_ARGUMENT)
        );

        // Address-array mode with count > 500 -> INVALID_ARGUMENT.
        buf[FLUSH_PARAMS_FLAGS_OFF..FLUSH_PARAMS_FLAGS_OFF + 4]
            .copy_from_slice(&(APERTURE_SYSTEM_MEMORY | (1 << 3)).to_le_bytes());
        buf[FLUSH_PARAMS_ADDR_COUNT_OFF..FLUSH_PARAMS_ADDR_COUNT_OFF + 4]
            .copy_from_slice(&501u32.to_le_bytes());
        assert_eq!(
            decode_fb_flush_gpu_cache(&buf),
            Err(STATUS_INVALID_ARGUMENT)
        );
    }

    #[test]
    fn is_cached_sysmem_pte_distinguishes_cached_sysmem_from_volatile_and_vram() {
        let cached_sys = make_pte_4k(0x1_2345_6000, false, Protection::ReadWriteAtomic, true);
        let uncached_sys = make_pte_4k(0x1_2345_6000, false, Protection::ReadWriteAtomic, false);
        let cached_vram = make_pte_4k(0x1_2345_6000, true, Protection::ReadWriteAtomic, true);
        let peer_vram = make_pte_peer_4k_kind(
            0x1_2345_6000,
            1,
            Protection::ReadWrite,
            false,
            PTE_KIND_PITCH,
        );
        let sked = make_sked_reflected_pte();
        let sparse = make_sparse_pte();
        assert!(is_cached_sysmem_pte(cached_sys));
        assert!(!is_cached_sysmem_pte(uncached_sys));
        assert!(!is_cached_sysmem_pte(cached_vram));
        assert!(!is_cached_sysmem_pte(peer_vram));
        assert!(!is_cached_sysmem_pte(sked));
        assert!(!is_cached_sysmem_pte(sparse));
        assert!(!is_cached_sysmem_pte(0));

        // MMU v3 preserves VALID=1, APERTURE=SYSTEM_COHERENT(2), PCF.UNCACHED=bit 3.
        assert!(is_cached_sysmem_pte(mmu_v3::from_v2_pte(cached_sys)));
        assert!(!is_cached_sysmem_pte(mmu_v3::from_v2_pte(uncached_sys)));
        assert!(!is_cached_sysmem_pte(mmu_v3::from_v2_pte(cached_vram)));
        assert!(!is_cached_sysmem_pte(mmu_v3::make_sked_reflected_pte()));
        assert!(!is_cached_sysmem_pte(mmu_v3::make_sparse_pte()));
    }

    /// Host model of `SysmemPageTree` (`src/nvidia/kernel/uvm_node.rs`):
    /// maps each 2 MiB PDE0 slot either to a 4 KiB page table (`[u64; 512]`) or a 2 MiB leaf PTE,
    /// using `CachedSysmemPteCount` on every write, level-4 split, clear, and destroy.
    #[derive(Default)]
    struct MockPageTree {
        pde0_2m: BTreeMap<u64, u64>,
        pt_4k: BTreeMap<u64, [u64; 512]>,
        cached_sysmem: CachedSysmemPteCount,
        evictions: u32,
    }

    impl MockPageTree {
        fn pde0_base(va: u64) -> u64 {
            va & !(PAGE_2M - 1)
        }

        fn pte_idx(va: u64) -> usize {
            ((va & (PAGE_2M - 1)) / PAGE_4K) as usize
        }

        fn write_pte_2m(&mut self, va: u64, pte: u64) -> bool {
            let slot = Self::pde0_base(va);
            if self.pt_4k.contains_key(&slot) {
                return false;
            }
            let entry = self.pde0_2m.entry(slot).or_insert(0);
            let old = *entry;
            let _ = self.cached_sysmem.record_replace(old, pte);
            *entry = pte;
            true
        }

        fn write_pte_4k(&mut self, va: u64, pte: u64) {
            let slot = Self::pde0_base(va);
            // Mirrors `find_or_alloc_child(..., level == 4)`: installing a 4 KiB table clears
            // any prior 2 MiB PTE in that PDE0 slot.
            if !self.pt_4k.contains_key(&slot) {
                if let Some(old_2m) = self.pde0_2m.remove(&slot) {
                    let _ = self.cached_sysmem.record_clear(old_2m);
                }
                self.pt_4k.insert(slot, [0u64; 512]);
            }
            let pt = self.pt_4k.get_mut(&slot).unwrap();
            let idx = Self::pte_idx(va);
            let old = pt[idx];
            let _ = self.cached_sysmem.record_replace(old, pte);
            pt[idx] = pte;
        }

        fn map_range_4k(&mut self, base: u64, length: u64, pte: u64) {
            let mut cur = 0u64;
            while cur < length {
                self.write_pte_4k(base + cur, pte);
                cur += PAGE_4K;
            }
            if is_cached_sysmem_pte(pte) {
                self.evictions += 1;
            }
        }

        fn unmap_page_4k(&mut self, va: u64) -> bool {
            let slot = Self::pde0_base(va);
            let Some(pt) = self.pt_4k.get_mut(&slot) else {
                return false;
            };
            let idx = Self::pte_idx(va);
            let old = pt[idx];
            pt[idx] = 0;
            self.cached_sysmem.record_clear(old)
        }

        fn unmap_range(&mut self, base: u64, length: u64) -> bool {
            let mut had_cached = false;
            let mut cur = 0u64;
            while cur < length {
                let va = base + cur;
                if (va & (PAGE_2M - 1)) == 0 && (length - cur) >= PAGE_2M {
                    let slot = Self::pde0_base(va);
                    if let Some(pt) = self.pt_4k.get_mut(&slot) {
                        for entry in pt.iter_mut() {
                            let old = *entry;
                            if self.cached_sysmem.record_clear(old) {
                                had_cached = true;
                            }
                            *entry = 0;
                        }
                    } else if let Some(entry) = self.pde0_2m.get_mut(&slot) {
                        let old = *entry;
                        if self.cached_sysmem.record_clear(old) {
                            had_cached = true;
                        }
                        *entry = 0;
                    }
                    cur += PAGE_2M;
                } else {
                    had_cached |= self.unmap_page_4k(va);
                    cur += PAGE_4K;
                }
            }
            if had_cached {
                self.evictions += 1;
            }
            had_cached
        }

        fn destroy_va_space(&mut self) -> bool {
            let evicted = self.cached_sysmem.needs_evict();
            if evicted {
                self.evictions += 1;
            }
            self.pde0_2m.clear();
            self.pt_4k.clear();
            self.cached_sysmem.reset();
            evicted
        }
    }

    #[test]
    fn cached_range_map_unmap_destroy_skips_redundant_destroy_eviction() {
        let cached = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, true);
        let mut tree = MockPageTree::default();

        // Mirror libcuda's 2 MiB cached semaphore pool: 512 x 4 KiB PTEs on a 2 MiB boundary.
        tree.map_range_4k(0x0000_7f8d_fac0_0000, PAGE_2M, cached);
        assert_eq!(tree.cached_sysmem.live(), 512);
        assert!(tree.cached_sysmem.needs_evict());
        assert_eq!(tree.evictions, 1);

        // Process exit unmaps the pool via the 2 MiB-aligned 4K-table branch and evicts once.
        assert!(tree.unmap_range(0x0000_7f8d_fac0_0000, PAGE_2M));
        assert_eq!(tree.cached_sysmem.live(), 0);
        assert!(!tree.cached_sysmem.needs_evict());
        assert_eq!(tree.evictions, 2);

        // destroy_gpu_va_space sees count == 0 and skips the redundant 3rd eviction.
        assert!(!tree.destroy_va_space());
        assert_eq!(tree.evictions, 2);
    }

    #[test]
    fn cached_range_unaligned_and_2m_huge_unmap_then_destroy_skips_eviction() {
        let cached = make_pte_4k(0x2_0000_0000, false, Protection::ReadWriteAtomic, true);
        let mut tree = MockPageTree::default();

        // Unaligned 4 KiB range (goes through unmap_page_4k) + 2 MiB huge-page PTE.
        tree.map_range_4k(0x0000_0001_0001_0000, 3 * PAGE_4K, cached);
        assert!(tree.write_pte_2m(0x0000_0001_0040_0000, cached));
        assert_eq!(tree.cached_sysmem.live(), 4);

        assert!(tree.unmap_range(0x0000_0001_0001_0000, 3 * PAGE_4K));
        assert_eq!(tree.cached_sysmem.live(), 1);
        // Unmapping the same range a second time is a no-op (no underflow, no eviction).
        let before = tree.evictions;
        assert!(!tree.unmap_range(0x0000_0001_0001_0000, 3 * PAGE_4K));
        assert_eq!(tree.evictions, before);
        assert_eq!(tree.cached_sysmem.live(), 1);

        // Unmap the 2 MiB huge-page PTE via the non-subtable branch.
        assert!(tree.unmap_range(0x0000_0001_0040_0000, PAGE_2M));
        assert_eq!(tree.cached_sysmem.live(), 0);
        assert!(!tree.destroy_va_space());
    }

    #[test]
    fn cached_range_destroyed_without_unmap_does_evict() {
        let cached = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, true);
        let mut tree = MockPageTree::default();

        // 4 KiB cached mappings left live until destroy.
        tree.map_range_4k(0x0000_0002_0000_0000, 4 * PAGE_4K, cached);
        assert_eq!(tree.cached_sysmem.live(), 4);
        assert_eq!(tree.evictions, 1);

        // Partial unmap leaves 2 live cached PTEs -> destroy must still evict.
        assert!(tree.unmap_range(0x0000_0002_0000_0000, 2 * PAGE_4K));
        assert_eq!(tree.cached_sysmem.live(), 2);
        assert_eq!(tree.evictions, 2);

        assert!(tree.destroy_va_space());
        assert_eq!(tree.evictions, 3);
        assert_eq!(tree.cached_sysmem.live(), 0);

        // Reusing the same tree slot starts clean: destroy without new cached PTEs does not evict.
        assert!(!tree.destroy_va_space());
        assert_eq!(tree.evictions, 3);

        // 2 MiB cached huge-page PTE left live until destroy also evicts.
        assert!(tree.write_pte_2m(0x0000_0002_0020_0000, cached));
        assert_eq!(tree.cached_sysmem.live(), 1);
        assert!(tree.destroy_va_space());
        assert_eq!(tree.evictions, 4);
    }

    #[test]
    fn overwrite_cached_with_uncached_or_vram_drops_count() {
        let cached = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, true);
        let cached_ro = make_pte_4k(0x1_0000_1000, false, Protection::ReadOnly, true);
        let uncached = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, false);
        let vram = make_pte_4k(0x0_7fdf_0000, true, Protection::ReadWriteAtomic, true);
        let mut tree = MockPageTree::default();

        // 4 KiB overwrite transitions.
        let va0 = 0x0000_0003_0000_0000;
        let va1 = va0 + PAGE_4K;
        tree.write_pte_4k(va0, cached);
        tree.write_pte_4k(va1, cached);
        assert_eq!(tree.cached_sysmem.live(), 2);

        // Cached -> cached keeps count unchanged.
        tree.write_pte_4k(va0, cached_ro);
        assert_eq!(tree.cached_sysmem.live(), 2);

        // Cached -> uncached sysmem drops count.
        tree.write_pte_4k(va0, uncached);
        assert_eq!(tree.cached_sysmem.live(), 1);

        // Cached -> VRAM drops count to 0.
        tree.write_pte_4k(va1, vram);
        assert_eq!(tree.cached_sysmem.live(), 0);
        assert!(!tree.destroy_va_space());

        // 2 MiB overwrite transitions: cached -> cached (unchanged), cached -> uncached (drops).
        let va_2m = 0x0000_0003_0020_0000;
        assert!(tree.write_pte_2m(va_2m, cached));
        assert_eq!(tree.cached_sysmem.live(), 1);
        assert!(tree.write_pte_2m(va_2m, cached_ro));
        assert_eq!(tree.cached_sysmem.live(), 1);
        assert!(tree.write_pte_2m(va_2m, uncached));
        assert_eq!(tree.cached_sysmem.live(), 0);

        // Splitting a 2 MiB cached PTE by writing a 4 KiB uncached PTE clears the old 2 MiB slot.
        assert!(tree.write_pte_2m(va_2m, cached));
        assert_eq!(tree.cached_sysmem.live(), 1);
        tree.write_pte_4k(va_2m, uncached);
        assert_eq!(tree.cached_sysmem.live(), 0);

        // Splitting a 2 MiB cached PTE by writing a 4 KiB cached PTE keeps live count at 1.
        let va_2m_b = 0x0000_0003_0040_0000;
        assert!(tree.write_pte_2m(va_2m_b, cached));
        assert_eq!(tree.cached_sysmem.live(), 1);
        tree.write_pte_4k(va_2m_b, cached);
        assert_eq!(tree.cached_sysmem.live(), 1);
        assert!(tree.unmap_page_4k(va_2m_b));
        assert_eq!(tree.cached_sysmem.live(), 0);
    }

    #[test]
    fn non_cached_only_tree_never_evicts_at_destroy() {
        let uncached_sys = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, false);
        let cached_vram = make_pte_4k(0x0_7fdf_0000, true, Protection::ReadWriteAtomic, true);
        let peer_vram = make_pte_peer_4k_kind(
            0x0_8000_0000,
            2,
            Protection::ReadWrite,
            false,
            PTE_KIND_PITCH,
        );
        let sked = make_sked_reflected_pte();
        let mut tree = MockPageTree::default();

        tree.map_range_4k(0x0000_0004_0000_0000, 4 * PAGE_4K, uncached_sys);
        tree.map_range_4k(0x0000_0004_0001_0000, 4 * PAGE_4K, cached_vram);
        tree.write_pte_4k(0x0000_0004_0002_0000, peer_vram);
        tree.write_pte_4k(0x0000_0004_0003_0000, sked);
        assert!(tree.write_pte_2m(0x0000_0004_0020_0000, cached_vram));
        assert!(tree.write_pte_2m(0x0000_0004_0040_0000, uncached_sys));

        assert_eq!(tree.cached_sysmem.live(), 0);
        assert!(!tree.cached_sysmem.needs_evict());
        assert!(!tree.unmap_range(0x0000_0004_0000_0000, 2 * PAGE_4K));
        assert!(!tree.destroy_va_space());
        assert_eq!(tree.evictions, 0);
    }

    #[test]
    fn cached_sysmem_counter_saturates_without_overflow_or_underflow() {
        let cached = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, true);
        let uncached = make_pte_4k(0x1_0000_0000, false, Protection::ReadWriteAtomic, false);

        // Underflow saturates at 0 (never panics even with overflow-checks).
        let mut zero = CachedSysmemPteCount::new();
        assert!(zero.record_clear(cached));
        assert_eq!(zero.live(), 0);
        assert!(!zero.needs_evict());
        assert!(zero.record_replace(cached, uncached));
        assert_eq!(zero.live(), 0);

        // Overflow saturates at u64::MAX (never panics even with overflow-checks).
        let mut max = CachedSysmemPteCount { live: u64::MAX };
        assert!(!max.record_replace(0, cached));
        assert_eq!(max.live(), u64::MAX);
        assert!(max.needs_evict());
    }
}
