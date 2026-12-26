"""An mm invalidation drops the HMM range policy of the range it unmaps.

HMM H4f-3b/c: stock clears the policy nodes of an HMM va_block over a range on MMU_NOTIFY_UNMAP / MMU_NOTIFY_CLEAR
(`hmm_invalidate` -> `uvm_va_block_munmap_region` -> `uvm_va_policy_clear`, [OGKM 615] `uvm_hmm.c:502-503`,
`uvm_va_block.c:9604`, `uvm_va_policy.c:374-414`). The whole-mm notifier `nv_rs_uvm_hmm_policy_mn_invalidate`
registered with a VA space's pageable access does it for the VA space's policy table: only UNMAP and CLEAR clear, the
inclusive span `[start, end)` is handed to `nv_rs_uvm_hmm_policy_clear` with `nv_rs_uvm_lock` held, and a
non-blockable range (the OOM reaper) or an empty one does nothing.
"""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/uvm_node.c"


def function(source, name):
    match = re.search(rf"(?ms)^static [^\n]*\b{name}\(.*?^\}}$", source)
    if match is None:
        raise AssertionError(f"{name} not found in {SOURCE}")
    return match.group()


def ops(source):
    match = re.search(r"(?ms)^static const struct mmu_notifier_ops nv_rs_uvm_hmm_policy_mn_ops = \{.*?^\};", source)
    if match is None:
        raise AssertionError("ops not found in {SOURCE}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

#define container_of(ptr, type, member) ((type *)(void *)((char *)(ptr) - offsetof(type, member)))
#define MMU_NOTIFY_UNMAP 1
#define MMU_NOTIFY_CLEAR 2
#define MMU_NOTIFY_MIGRATE 3
#define MMU_NOTIFY_PROTECTION_VMA 4
#define MMU_NOTIFY_SOFT_DIRTY 5
#define MMU_NOTIFY_EXCLUSIVE 6

struct mmu_notifier;
struct mmu_notifier_range;
struct mmu_notifier_ops {
    int (*invalidate_range_start)(struct mmu_notifier *, const struct mmu_notifier_range *);
};
struct mmu_notifier { const struct mmu_notifier_ops *ops; };
struct mmu_notifier_range {
    unsigned int event;
    unsigned long start, end;
    unsigned int flags;
};
static bool blockable;
static bool mmu_notifier_range_blockable(const struct mmu_notifier_range *range)
{
    (void)range;
    return blockable;
}

/* the notifier is placed first in the handle so container_of lands on the same object */
struct nv_rs_uvm_handle {
    struct mmu_notifier hmm_policy_mn;
    void *state;
};

static bool uvm_locked;
static void mutex_lock(void *m) { (void)m; assert(!uvm_locked); uvm_locked = true; }
static void mutex_unlock(void *m) { (void)m; assert(uvm_locked); uvm_locked = false; }
static int nv_rs_uvm_lock;

static unsigned clears;
static void *cleared_state;
static u64 cleared_start, cleared_end;
static void nv_rs_uvm_hmm_policy_clear(void *file, u64 start, u64 end)
{
    assert(uvm_locked);
    clears++;
    cleared_state = file;
    cleared_start = start;
    cleared_end = end;
}
"""

CHECKS = r"""
int main(void)
{
    static struct nv_rs_uvm_handle va;
    struct mmu_notifier_range r = { 0 };
    int dummy = 42;

    va.state = &dummy;
    va.hmm_policy_mn.ops = &nv_rs_uvm_hmm_policy_mn_ops;
    assert(nv_rs_uvm_hmm_policy_mn_ops.invalidate_range_start == nv_rs_uvm_hmm_policy_mn_invalidate);

    /* UNMAP: the whole [start, end) range goes inclusive, under the UVM lock, which is released again */
    blockable = true;
    r.event = MMU_NOTIFY_UNMAP;
    r.start = 0x2000;
    r.end = 0x4000;
    assert(nv_rs_uvm_hmm_policy_mn_invalidate(&va.hmm_policy_mn, &r) == 0);
    assert(clears == 1 && cleared_state == &dummy && cleared_start == 0x2000 && cleared_end == 0x3fff);
    assert(!uvm_locked);

    /* CLEAR (madvise DONTNEED / truncate): same */
    r.event = MMU_NOTIFY_CLEAR;
    r.start = 0x7000;
    r.end = 0x7001;
    assert(nv_rs_uvm_hmm_policy_mn_invalidate(&va.hmm_policy_mn, &r) == 0);
    assert(clears == 2 && cleared_start == 0x7000 && cleared_end == 0x7000);

    /* every other event leaves the policy alone, and takes no lock */
    r.start = 0x2000;
    r.end = 0x4000;
    for (unsigned int ev = MMU_NOTIFY_MIGRATE; ev <= MMU_NOTIFY_EXCLUSIVE; ev++) {
        r.event = ev;
        assert(nv_rs_uvm_hmm_policy_mn_invalidate(&va.hmm_policy_mn, &r) == 0);
        assert(clears == 2 && !uvm_locked);
    }

    /* a non-blockable range (the OOM reaper) skips the clear; an empty one too */
    r.event = MMU_NOTIFY_UNMAP;
    blockable = false;
    assert(nv_rs_uvm_hmm_policy_mn_invalidate(&va.hmm_policy_mn, &r) == 0);
    assert(clears == 2 && !uvm_locked);
    blockable = true;
    r.start = 0x4000;
    assert(nv_rs_uvm_hmm_policy_mn_invalidate(&va.hmm_policy_mn, &r) == 0);
    assert(clears == 2 && !uvm_locked);

    printf("policy unmap checks ok\n");
    return 0;
}
"""


class HmmPolicyUnmapTest(unittest.TestCase):
    def test_unmap_and_clear_drop_the_policy_over_the_range(self):
        source = SOURCE.read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "hmm-policy-unmap.c"
            binary = Path(tmp) / "hmm-policy-unmap"
            src.write_text(
                "\n".join(
                    [
                        FIXTURE,
                        function(source, "nv_rs_uvm_hmm_policy_mn_invalidate"),
                        ops(source),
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
