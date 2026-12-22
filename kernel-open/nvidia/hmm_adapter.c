// SPDX-License-Identifier: MIT
/* HMM / mm association helpers for the nvidia_rs UVM node (HMM H2).
 * The Rust UVM core owns the state machine; these calls take and drop the kernel's
 * mm_struct references at the points stock uvm_va_space_mm.c does:
 *   mm_grab_current  <-> uvm_va_space_mm_register (mmgrab)
 *   mm_get_not_zero  <-> uvm_api_mm_initialize    (mmget_not_zero)
 *   mm_put           <-> uvm_release_mm           (mmput)
 *   mm_drop          <-> uvm_va_space_mm_unregister (mmdrop)
 * All mm operations run in process context under the UVM lock in uvm_node.c. */
#include <linux/mm.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/types.h>

u64 nv_rs_hmm_grab_current_mm(void)
{
    struct mm_struct *mm = current->mm;

    if (!mm)
        return 0;
    mmgrab(mm);
    return (u64)(unsigned long)mm;
}

bool nv_rs_hmm_mm_get_not_zero(u64 handle)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)handle;

    return mm && mmget_not_zero(mm);
}

void nv_rs_hmm_mm_put(u64 handle)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)handle;

    if (mm)
        mmput(mm);
}

void nv_rs_hmm_mm_drop(u64 handle)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)handle;

    if (mm)
        mmdrop(mm);
}
