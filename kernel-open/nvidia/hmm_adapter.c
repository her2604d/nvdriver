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
#include <linux/hmm.h>
#include <linux/mmu_notifier.h>
#include <linux/slab.h>
#include <linux/errno.h>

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

/* Registered once per VA space (called under mmap_write_lock, as stock
 * uvm_va_space_mm_register does): attaches the mm's notifier subscription
 * object. Freed with the mm_struct; there is no unregister counter. */
int nv_rs_hmm_mm_register_notifiers(u64 handle)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)handle;

    if (!mm)
        return -EINVAL;
    return __mmu_notifier_register(NULL, mm);
}

/* One mmu_interval_notifier over a pageable range a GPU fault populated. */
struct nv_rs_hmm_notifier {
    struct mmu_interval_notifier mni;
    u64 token;
};

extern void nv_rs_uvm_hmm_invalidate(u64 token, unsigned long start,
                                     unsigned long end, unsigned long seq);

static bool nv_rs_hmm_invalidate(struct mmu_interval_notifier *mni,
                                 const struct mmu_notifier_range *range,
                                 unsigned long cur_seq)
{
    struct nv_rs_hmm_notifier *n =
        container_of(mni, struct nv_rs_hmm_notifier, mni);

    if (range->event == MMU_NOTIFY_SOFT_DIRTY || range->event == MMU_NOTIFY_RELEASE)
        return true;
    nv_rs_uvm_hmm_invalidate(n->token,
                             range->start,
                             range->end == ULONG_MAX ? range->end : range->end - 1,
                             cur_seq);
    mmu_interval_set_seq(mni, cur_seq);
    return true;
}

static const struct mmu_interval_notifier_ops nv_rs_hmm_notifier_ops = {
    .invalidate = nv_rs_hmm_invalidate,
};

u64 nv_rs_hmm_notifier_create(u64 mm_handle, u64 token, u64 start, u64 length)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)mm_handle;
    struct nv_rs_hmm_notifier *n;

    if (!mm || !length || (start & (PAGE_SIZE - 1)) || (length & (PAGE_SIZE - 1)))
        return 0;
    n = kzalloc(sizeof(*n), GFP_KERNEL_ACCOUNT);
    if (!n)
        return 0;
    n->token = token;
    if (mmu_interval_notifier_insert(&n->mni, mm, start, length,
                                     &nv_rs_hmm_notifier_ops)) {
        kfree(n);
        return 0;
    }
    return (u64)(unsigned long)n;
}

void nv_rs_hmm_notifier_destroy(u64 handle)
{
    struct nv_rs_hmm_notifier *n = (struct nv_rs_hmm_notifier *)(unsigned long)handle;

    if (!n)
        return;
    mmu_interval_notifier_remove(&n->mni);
    kfree(n);
}

/* hmm_range_fault() on [start, start + pages * PAGE_SIZE) of the notifier's mm.
 * pfns[] is the caller's array of `pages` entries (in/out hmm_pfns). Returns 0 and
 * the read-begin sequence in *seq_out, or a negative errno (-EBUSY: retry). */
int nv_rs_hmm_range_fault(u64 notifier_handle, u64 start, u64 pages, u64 write,
                          u64 *pfns, u64 *seq_out)
{
    struct nv_rs_hmm_notifier *n =
        (struct nv_rs_hmm_notifier *)(unsigned long)notifier_handle;
    struct hmm_range range;
    unsigned long seq;
    u64 i;
    int ret;

    if (!n || !pfns || !pages || !seq_out)
        return -EINVAL;
    if (start & (PAGE_SIZE - 1))
        return -EINVAL;
    for (i = 0; i < pages; i++)
        pfns[i] = write ? (HMM_PFN_REQ_FAULT | HMM_PFN_REQ_WRITE) : HMM_PFN_REQ_FAULT;
    range.notifier = &n->mni;
    range.start = (unsigned long)start;
    range.end = (unsigned long)(start + pages * PAGE_SIZE);
    range.hmm_pfns = (unsigned long *)pfns;
    range.default_flags = 0;
    range.pfn_flags_mask = HMM_PFN_REQ_FAULT | HMM_PFN_REQ_WRITE;
    range.dev_private_owner = NULL;
    seq = mmu_interval_read_begin(&n->mni);
    range.notifier_seq = seq;
    *seq_out = seq;
    ret = hmm_range_fault(&range);
    if (!ret && mmu_interval_read_retry(&n->mni, seq))
        ret = -EBUSY;
    return ret;
}

/* CPU address of a valid hmm_pfns entry (0 when not HMM_PFN_VALID). */
u64 nv_rs_hmm_pfn_to_cpu(u64 pfn)
{
    unsigned long flags = (unsigned long)pfn;

    if (!(flags & HMM_PFN_VALID) || (flags & (HMM_PFN_ERROR | HMM_PFN_P2PDMA |
                                              HMM_PFN_P2PDMA_BUS)))
        return 0;
    return (u64)(unsigned long)page_address(hmm_pfn_to_page(flags));
}

/* H3 trial: pin the page at `va` of the mm's VMA in place (FOLL_WRITE when the fault writes)
 * and return the struct page reference and its CPU address. The caller unpins with
 * nv_rs_hmm_unpin_page() when the GPU PTE is removed. */
int nv_rs_hmm_pin_mm_page(u64 mm_handle, u64 va, bool write, u64 *page_out, u64 *cpu_out)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)mm_handle;
    struct page *page = NULL;
    unsigned int flags = write ? FOLL_WRITE : 0;
    long n;

    if (!mm || !page_out || !cpu_out)
        return -EINVAL;
    n = pin_user_pages_remote(mm, (unsigned long)(va & PAGE_MASK), 1, flags, &page, NULL);
    if (n != 1)
        return n < 0 ? (int)n : -EFAULT;
    *page_out = (u64)(unsigned long)page;
    *cpu_out = (u64)(unsigned long)page_address(page);
    return 0;
}

void nv_rs_hmm_unpin_page(u64 page)
{
    struct page *p = (struct page *)(unsigned long)page;

    if (p)
        unpin_user_page(p);
}
