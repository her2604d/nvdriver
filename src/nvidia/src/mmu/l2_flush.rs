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

/// Returns `true` if `pte` is a valid MMU v2 coherent-sysmem PTE with GPU L2 caching enabled
/// (`VALID=1`, `APERTURE=SYSTEM_COHERENT (2)`, `VOL=0`).
#[inline]
pub const fn is_cached_sysmem_pte(pte: u64) -> bool {
    (pte & 1) != 0 && ((pte >> 1) & 3) == 2 && (pte & 8) == 0
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::cell::RefCell;
    use std::vec::Vec;

    use super::*;
    use crate::uvm::mmu_v2::make_pte_4k;
    use crate::uvm::va_space::Protection;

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
        assert_eq!(err_ff, Err(FlushError::DeviceLost { reg: NV_UFLUSH_FB_FLUSH }));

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
        assert_eq!(decode_fb_flush_gpu_cache(&buf), Err(STATUS_INVALID_ARGUMENT));

        // Address-array mode with count > 500 -> INVALID_ARGUMENT.
        buf[FLUSH_PARAMS_FLAGS_OFF..FLUSH_PARAMS_FLAGS_OFF + 4]
            .copy_from_slice(&(APERTURE_SYSTEM_MEMORY | (1 << 3)).to_le_bytes());
        buf[FLUSH_PARAMS_ADDR_COUNT_OFF..FLUSH_PARAMS_ADDR_COUNT_OFF + 4]
            .copy_from_slice(&501u32.to_le_bytes());
        assert_eq!(decode_fb_flush_gpu_cache(&buf), Err(STATUS_INVALID_ARGUMENT));
    }

    #[test]
    fn is_cached_sysmem_pte_distinguishes_cached_sysmem_from_volatile_and_vram() {
        let cached_sys = make_pte_4k(0x1_2345_6000, false, Protection::ReadWriteAtomic, true);
        let uncached_sys = make_pte_4k(0x1_2345_6000, false, Protection::ReadWriteAtomic, false);
        let cached_vram = make_pte_4k(0x1_2345_6000, true, Protection::ReadWriteAtomic, true);
        assert!(is_cached_sysmem_pte(cached_sys));
        assert!(!is_cached_sysmem_pte(uncached_sys));
        assert!(!is_cached_sysmem_pte(cached_vram));
        assert!(!is_cached_sysmem_pte(0));
    }
}
