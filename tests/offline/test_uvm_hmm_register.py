"""The whole-mm HMM policy notifier is registered at most once, and the disabled adapter keeps the same types.

HMM H4f-3b/c: `UVM_INITIALIZE` decides to register the VA space's whole-mm policy notifier under its
locks and calls `nv_rs_hmm_register_mm` after unlocking, while a fault worker may call
`nv_rs_hmm_register_mm_try` for the same embedded notifier in that gap.  The registration helpers
therefore recheck the caller's registration flag under the mmap write lock and register the notifier
exactly once.  The non-HMM fallback definitions must keep the header's parameter list (the header is
included outside the kernel configuration guard).
"""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/hmm_adapter.c"
HEADER = ROOT / "kernel-open/nvidia/hmm_adapter.h"


def extract(text, name):
    match = re.search(rf"(?ms)^int {name}\(.*?^\}}$", text)
    if match is None:
        raise AssertionError(f"{name} not found")
    return match.group()


PRIMARY_FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

#include "hmm_adapter.h"

struct mm_struct { int mmap_lock; int write_locks; };
struct mmu_notifier { int id; };
struct nv_rs_hmm_block;
struct nv_rs_hmm_devmem;
struct nv_rs_hmm_root;
struct nv_rs_hmm_migration;

#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))

static int lock_held;
static int null_regs, mn_regs;
static int null_result, mn_result;

static void mmap_write_lock(struct mm_struct *mm)
{
    assert(lock_held == 0);
    lock_held = 1;
    mm->write_locks++;
}

static int down_write_trylock(void *lock)
{
    int *held = lock;

    assert(lock_held == 0);
    if (*held)
        return 0;
    *held = 1;
    lock_held = 1;
    return 1;
}

static void mmap_write_unlock(struct mm_struct *mm)
{
    assert(lock_held == 1);
    lock_held = 0;
    mm->mmap_lock = 0;
}

static int __mmu_notifier_register(struct mmu_notifier *mn, struct mm_struct *mm)
{
    (void)mm;
    assert(lock_held == 1);
    if (!mn) {
        null_regs++;
        return null_result;
    }
    mn_regs++;
    assert(mn->id == 7);
    return mn_result;
}
"""

PRIMARY_CHECKS = r"""
int main(void)
{
    struct mm_struct mm = { 0 };
    struct mmu_notifier mn = { .id = 7 };
    bool on = false;

    assert(nv_rs_hmm_register_mm(&mm, &mn, &on) == 0);
    assert(on && null_regs == 1 && mn_regs == 1 && !lock_held && mm.write_locks == 1);

    /* a second caller sees the flag under the write lock and registers nothing */
    assert(nv_rs_hmm_register_mm(&mm, &mn, &on) == 0);
    assert(on && null_regs == 1 && mn_regs == 1 && !lock_held && mm.write_locks == 2);

    /* the non-sleeping helper refuses a held mmap lock before touching the flag or the lists */
    struct mm_struct mm2 = { .mmap_lock = 1 };
    struct mmu_notifier mn2 = { .id = 7 };
    bool on2 = false;

    assert(nv_rs_hmm_register_mm_try(&mm2, &mn2, &on2) == -EBUSY);
    assert(!on2 && null_regs == 1 && mn_regs == 1 && !lock_held);
    mm2.mmap_lock = 0;
    assert(nv_rs_hmm_register_mm_try(&mm2, &mn2, &on2) == 0);
    assert(on2 && null_regs == 2 && mn_regs == 2 && !lock_held);
    assert(nv_rs_hmm_register_mm_try(&mm2, &mn2, &on2) == 0);
    assert(on2 && null_regs == 2 && mn_regs == 2 && !lock_held);

    /* the first registration fails: the flag stays clear and a retry registers both */
    struct mm_struct mm3 = { 0 };
    struct mmu_notifier mn3 = { .id = 7 };
    bool on3 = false;

    null_result = -ENOMEM;
    assert(nv_rs_hmm_register_mm(&mm3, &mn3, &on3) == -ENOMEM);
    assert(!on3 && null_regs == 3 && mn_regs == 2 && !lock_held);
    null_result = 0;
    assert(nv_rs_hmm_register_mm(&mm3, &mn3, &on3) == 0);
    assert(on3 && null_regs == 4 && mn_regs == 3 && !lock_held);

    /* the notifier registration fails: the flag stays clear and a retry registers it */
    struct mm_struct mm4 = { 0 };
    struct mmu_notifier mn4 = { .id = 7 };
    bool on4 = false;

    mn_result = -ENOMEM;
    assert(nv_rs_hmm_register_mm(&mm4, &mn4, &on4) == -ENOMEM);
    assert(!on4 && null_regs == 5 && mn_regs == 4 && !lock_held);
    mn_result = 0;
    assert(nv_rs_hmm_register_mm(&mm4, &mn4, &on4) == 0);
    assert(on4 && null_regs == 6 && mn_regs == 5 && !lock_held);

    assert(nv_rs_hmm_register_mm(NULL, &mn, &on) == -EINVAL);
    assert(nv_rs_hmm_register_mm(&mm4, &mn4, NULL) == -EINVAL);
    assert(nv_rs_hmm_register_mm_try(NULL, &mn, &on) == -EINVAL);
    assert(nv_rs_hmm_register_mm_try(&mm4, &mn4, NULL) == -EINVAL);
    assert(null_regs == 6 && mn_regs == 5);

    printf("hmm register checks ok\n");
    return 0;
}
"""

FALLBACK_FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdio.h>

#include "hmm_adapter.h"

#ifndef EOPNOTSUPP
#define EOPNOTSUPP 95
#endif

struct mm_struct;
struct mmu_notifier;
struct nv_rs_hmm_notifier {
    u64 cookie;
};

static int unused_types_check(void)
{
    struct nv_rs_hmm_notifier n = { 0 };

    return (int)n.cookie;
}
"""

FALLBACK_CHECKS = r"""
int main(void)
{
    struct mm_struct *mm = NULL;
    struct mmu_notifier *mn = NULL;
    bool on = false;

    assert(unused_types_check() == 0);
    assert(nv_rs_hmm_register_mm(mm, mn, &on) == -EOPNOTSUPP);
    assert(nv_rs_hmm_register_mm_try(mm, mn, &on) == -EOPNOTSUPP);
    assert(!on);
    printf("hmm disabled adapter checks ok\n");
    return 0;
}
"""


def fake_linux_types(directory: Path) -> None:
    linux = directory / "linux"
    linux.mkdir()
    (linux / "types.h").write_text(
        "#include <stdbool.h>\n"
        "typedef unsigned char u8;\n"
        "typedef unsigned short u16;\n"
        "typedef unsigned int u32;\n"
        "typedef unsigned long long u64;\n",
        encoding="utf-8",
    )


class HmmRegisterTest(unittest.TestCase):
    def test_registration_happens_once_under_the_mmap_write_lock(self):
        source = SOURCE.read_text(encoding="utf-8")
        primary = source.split("#else /* no HMM mirror", 1)[0]
        functions = "\n".join(
            [extract(primary, "nv_rs_hmm_register_mm"), extract(primary, "nv_rs_hmm_register_mm_try")]
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmpdir = Path(tmp)
            fake_linux_types(tmpdir)
            src = tmpdir / "hmm-register.c"
            binary = tmpdir / "hmm-register"
            src.write_text(PRIMARY_FIXTURE + "\n" + functions + "\n" + PRIMARY_CHECKS, encoding="utf-8")
            subprocess.run(
                [
                    "cc",
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    f"-I{tmpdir}",
                    f"-I{ROOT / 'kernel-open/nvidia'}",
                    str(src),
                    "-o",
                    str(binary),
                ],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=10)

    def test_disabled_adapter_keeps_the_header_signatures(self):
        source = SOURCE.read_text(encoding="utf-8")
        fallback = source.split("#else /* no HMM mirror", 1)[1]
        functions = "\n".join(
            [extract(fallback, "nv_rs_hmm_register_mm"), extract(fallback, "nv_rs_hmm_register_mm_try")]
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmpdir = Path(tmp)
            fake_linux_types(tmpdir)
            src = tmpdir / "hmm-register-disabled.c"
            binary = tmpdir / "hmm-register-disabled"
            src.write_text(FALLBACK_FIXTURE + "\n" + functions + "\n" + FALLBACK_CHECKS, encoding="utf-8")
            subprocess.run(
                [
                    "cc",
                    "-std=c11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wno-unused-function",
                    f"-I{tmpdir}",
                    f"-I{ROOT / 'kernel-open/nvidia'}",
                    str(src),
                    "-o",
                    str(binary),
                ],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=10)


if __name__ == "__main__":
    unittest.main()
