"""A fault on a page held by an unconfirmed preferred-GPU retirement retries that retirement from the fault.

HMM H4f-3b/c: a preferred-GPU policy ioctl unmaps the pages not resident on the preferred GPU and, when the TLB
invalidate is not confirmed, holds the page with its `pref_retire` bit set until a later policy ioctl or the tree's
end. `nv_rs_uvm_hmm_map` now retries that retirement for the faulted page alone (the same retry
`nv_rs_uvm_hmm_pref_retire_range` makes from the ioctl): once confirmed the hold is gone and the page maps; while it
is still unconfirmed the fault is queued for the next pass instead of being answered NotManaged. A held page without
the bit, and a kept or lost tree's pending page (whose bit is dropped as `nv_rs_uvm_hmm_pref_retry_pending` does),
keep answering the fault as before.
"""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"


def struct_def(source, name):
    match = re.search(rf"(?m)^struct {name} \{{.*?^\}};", source, flags=re.S)
    if match is None:
        raise AssertionError(f"struct {name} not found in {SOURCE}")
    return match.group()


def map_def(source):
    match = re.search(r"(?ms)^static u64 nv_rs_uvm_hmm_map\(.*?^\}$", source)
    if match is None:
        raise AssertionError(f"nv_rs_uvm_hmm_map not found in {SOURCE}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

#define PAGE_SHIFT 12
#define NV_RS_HMM_BLOCK_PAGES 512
#define NV_RS_HMM_MAPPED 1u
#define NV_RS_HMM_NOT_MAPPED 0u
#define NV_RS_HMM_WRITTEN 2u
#define READ_ONCE(x) (x)
#define DECLARE_BITMAP(name, bits) unsigned long name[((bits) + 63) / 64]

static bool test_bit(unsigned long nr, const unsigned long *addr)
{
    return (addr[nr / 64] & (1UL << (nr % 64))) != 0;
}
static void set_bit(unsigned long nr, unsigned long *addr) { addr[nr / 64] |= 1UL << (nr % 64); }
static void clear_bit(unsigned long nr, unsigned long *addr) { addr[nr / 64] &= ~(1UL << (nr % 64)); }

struct list_head { struct list_head *next, *prev; };
struct mm_struct { int unused; };
struct nv_rs_hmm_notifier;
struct nv_rs_hmm_devmem;
struct nv_rs_hmm_migration;
struct nv_rs_uvm_handle { bool mm_alive; };

struct nv_rs_hmm_pte_slot {
    u64 pte;
    u32 gpu_id;
};

struct nv_rs_uvm_deferred;

struct nv_rs_hmm_block {
    struct list_head link;
    u64 start;
    u64 end;
    u32 gpu_id;
    u64 va_space;
    const void *mm;
    struct nv_rs_hmm_notifier *notifier;
    void *dev;
    u64 pfn[NV_RS_HMM_BLOCK_PAGES];
    u64 dma[NV_RS_HMM_BLOCK_PAGES];
    struct nv_rs_hmm_pte_slot slot[NV_RS_HMM_BLOCK_PAGES];
    DECLARE_BITMAP(mapped, NV_RS_HMM_BLOCK_PAGES);
    DECLARE_BITMAP(held, NV_RS_HMM_BLOCK_PAGES);
    u64 stale_dma[NV_RS_HMM_BLOCK_PAGES];
    u64 stale_pfn[NV_RS_HMM_BLOCK_PAGES];
    u64 dev_pfn[NV_RS_HMM_BLOCK_PAGES];
    bool kept;
    unsigned int invalidating;
    bool lost;
    bool retiring;
    struct list_head retire_link;
    DECLARE_BITMAP(pref_retire, NV_RS_HMM_BLOCK_PAGES);
};

struct nv_rs_uvm_deferred {
    struct nv_rs_uvm_handle *va;
    struct mm_struct *mm;
    struct nv_rs_hmm_block *block;
    u32 gpu_id;
    u64 va_space;
    u64 addr;
    bool write;
    bool migrations;
    bool migrate;
    int err;
    u64 pfn;
    unsigned long seq;
    u64 stale;
    struct nv_rs_hmm_devmem *devmem;
    struct nv_rs_hmm_migration *mig;
    u64 vid;
    bool vid_held;
    bool migrated;
    bool migrate_ok;
};

/* what the retirement stub does for the retried page: confirm clears the hold and drops the page as
 * nv_rs_uvm_hmm_page_drop does; otherwise nothing, as an unconfirmed TLB invalidate leaves it */
static bool retire_confirms;
static unsigned retire_calls, retire_first, retire_last, retire_gpu;
static unsigned pfn_puts, page_replaces, stale_drops, tlb_invalidates;
static bool tlb_confirms;
static unsigned resolved_calls, resolved_requeues;
static u64 resolved_dma;
static u32 resolved_result;
static u64 dma_next;
static bool pfn_writable;

static bool nv_rs_uvm_hmm_pref_retire_range(struct nv_rs_hmm_block *block, u64 first, u64 last, u32 gpu_id,
                                            bool fresh)
{
    u64 page;

    assert(!fresh);
    retire_calls++;
    retire_first = (unsigned)first;
    retire_last = (unsigned)last;
    retire_gpu = gpu_id;
    if (retire_confirms) {
        for (page = first; page <= last; page++) {
            if (test_bit(page, block->pref_retire) && test_bit(page, block->held)) {
                if (block->pfn[page])
                    pfn_puts++;
                clear_bit(page, block->pref_retire);
                clear_bit(page, block->held);
                clear_bit(page, block->mapped);
                block->dma[page] = 0;
                block->pfn[page] = 0;
            }
        }
        return !test_bit(first, block->pref_retire);
    }
    return !test_bit(first, block->pref_retire);
}

static bool nv_rs_uvm_hmm_tlb_invalidate(u32 gpu_id)
{
    (void)gpu_id;
    tlb_invalidates++;
    return tlb_confirms;
}

static void nv_rs_uvm_hmm_stale_drop(struct nv_rs_hmm_block *block, u64 page)
{
    (void)block;
    (void)page;
    stale_drops++;
}

static void nv_rs_uvm_hmm_page_replaced(struct nv_rs_hmm_block *block, u64 page, u64 dma, u64 pfn)
{
    (void)block;
    (void)page;
    (void)dma;
    (void)pfn;
    page_replaces++;
}

static u64 nv_rs_hmm_dma_map(u32 gpu_id, u64 pfn, void **dev)
{
    (void)gpu_id;
    (void)pfn;
    *dev = (void *)0x1234;
    return dma_next;
}

static void nv_rs_hmm_dma_unmap(void *dev, u64 dma)
{
    (void)dev;
    (void)dma;
}

static bool nv_rs_hmm_pfn_writable(u64 pfn)
{
    (void)pfn;
    return pfn_writable;
}

static bool nv_rs_uvm_hmm_policy_migrates(u32 gpu_id, u64 va_space, u64 address)
{
    (void)gpu_id;
    (void)va_space;
    (void)address;
    return false;
}

static u32 nv_rs_uvm_hmm_resolved(u32 gpu_id, u64 va_space, u64 address, bool write, u64 dma, bool video,
                                  bool writable, bool requeue, struct nv_rs_hmm_pte_slot *slot)
{
    (void)gpu_id;
    (void)va_space;
    (void)address;
    (void)write;
    (void)video;
    (void)writable;
    (void)slot;
    resolved_calls++;
    if (requeue)
        resolved_requeues++;
    resolved_dma = dma;
    return resolved_result;
}
"""

DEF = map_def(SOURCE.read_text(encoding="utf-8"))

CHECKS = r"""
static struct nv_rs_hmm_block blk;
static struct nv_rs_uvm_handle va = { .mm_alive = true };
static struct nv_rs_uvm_deferred def;

static void reset_state(void)
{
    memset(&blk, 0, sizeof(blk));
    blk.gpu_id = 3;
    blk.pfn[5] = 0x5000;
    blk.dma[5] = 0x9000;
    set_bit(5, blk.held);
    set_bit(5, blk.pref_retire);
    def.va = &va;
    def.block = &blk;
    def.gpu_id = 3;
    def.va_space = 0x77;
    def.addr = 0x1000000 + 5 * 0x1000;
    def.write = true;
    def.pfn = 0x6001;
    def.migrate_ok = true;
    retire_confirms = true;
    tlb_confirms = true;
    pfn_writable = true;
    dma_next = 0xa000;
    resolved_result = NV_RS_HMM_WRITTEN;
    retire_calls = retire_first = retire_last = retire_gpu = 0;
    pfn_puts = page_replaces = stale_drops = tlb_invalidates = 0;
    resolved_calls = resolved_requeues = 0;
    resolved_dma = 0;
}

int main(void)
{
    /* 1. a held page with pref_retire: the fault retries the retirement of that one page; confirmed, the hold is
     * gone and the page is mapped below as usual */
    reset_state();
    nv_rs_uvm_hmm_map(&def);
    assert(retire_calls == 1 && retire_first == 5 && retire_last == 5 && retire_gpu == 3);
    assert(pfn_puts == 1);
    assert(resolved_calls == 1 && resolved_requeues == 0);
    assert(resolved_dma == 0xa000);
    assert(test_bit(5, blk.mapped) && blk.dma[5] == 0xa000 && blk.pfn[5] == 0x6001);
    assert(!test_bit(5, blk.held) && !test_bit(5, blk.pref_retire));

    /* 2. the retirement still unconfirmed: the page stays held, the fault is queued for the next pass (requeue)
     * instead of answered NotManaged, and no mapping is written */
    reset_state();
    retire_confirms = false;
    nv_rs_uvm_hmm_map(&def);
    assert(retire_calls == 1 && retire_first == 5 && retire_last == 5);
    assert(pfn_puts == 0);
    assert(resolved_calls == 1 && resolved_requeues == 1 && resolved_dma == 0);
    assert(test_bit(5, blk.held) && test_bit(5, blk.pref_retire));
    assert(!test_bit(5, blk.mapped) && blk.dma[5] == 0x9000 && blk.pfn[5] == 0x5000);

    /* 3. a held page without pref_retire (another retirement's hold): no retry, the fault fails as before */
    reset_state();
    clear_bit(5, blk.pref_retire);
    nv_rs_uvm_hmm_map(&def);
    assert(retire_calls == 0);
    assert(resolved_calls == 1 && resolved_requeues == 0 && resolved_dma == 0);
    assert(test_bit(5, blk.held) && pfn_puts == 0);

    /* 4. a kept tree's pending page: the bit is dropped as nv_rs_uvm_hmm_pref_retry_pending does, the hold stays
     * and the fault fails (no retry, no requeue loop) */
    reset_state();
    blk.kept = true;
    nv_rs_uvm_hmm_map(&def);
    assert(retire_calls == 0);
    assert(resolved_calls == 1 && resolved_requeues == 0 && resolved_dma == 0);
    assert(test_bit(5, blk.held) && !test_bit(5, blk.pref_retire));

    /* 5. a lost tree's pending page: same */
    reset_state();
    blk.lost = true;
    nv_rs_uvm_hmm_map(&def);
    assert(retire_calls == 0);
    assert(resolved_calls == 1 && resolved_requeues == 0 && resolved_dma == 0);
    assert(test_bit(5, blk.held) && !test_bit(5, blk.pref_retire));

    printf("held fault checks ok\n");
    return 0;
}
"""


class HmmHeldFaultTest(unittest.TestCase):
    def test_map_retries_a_pending_preferred_retirement_from_the_fault(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "hmm-held-fault.c"
            binary = Path(tmp) / "hmm-held-fault"
            src.write_text(
                "\n".join(
                    [
                        FIXTURE,
                        DEF,
                        CHECKS,
                    ]
                ),
                encoding="utf-8",
            )
            subprocess.run(
                ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-function", str(src), "-o", str(binary)],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=10)


if __name__ == "__main__":
    unittest.main()
