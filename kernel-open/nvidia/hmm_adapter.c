// SPDX-License-Identifier: MIT
/* HMM / mm association helpers for the nvidia_rs UVM node (HMM H2 and H3).
 * The Rust UVM core owns the state machine; these calls take and drop the kernel's
 * mm_struct references at the points stock uvm_va_space_mm.c does:
 *   mm_grab_current  <-> uvm_va_space_mm_register (mmgrab)
 *   mm_get_not_zero  <-> uvm_api_mm_initialize    (mmget_not_zero)
 *   mm_put           <-> uvm_release_mm           (mmput)
 *   mm_drop          <-> uvm_va_space_mm_unregister (mmdrop)
 * All mm operations run in process context under the UVM lock in uvm_node.c.
 *
 * H3 trial: one mmu_interval_notifier per VA-space mm covers the whole user VA
 * range [0, TASK_SIZE). Its invalidate() runs with mmap_lock held and may sleep,
 * and forwards the invalidated VA range to the Rust pageable mapping table, which
 * unmaps the GPU PTEs before the CPU can reuse the address. The fault worker holds
 * the mmap read lock of every registered mm while a service pass runs (trylock
 * only, outside the RM node and UVM locks), so hmm_range_fault() runs with its
 * documented lock contract.
 */
#include <linux/mm.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/types.h>
#include <linux/hmm.h>
#include <linux/mmu_notifier.h>
#include <linux/slab.h>
#include <linux/list.h>
#include <linux/mutex.h>
#include <linux/errno.h>
#include <linux/mmap_lock.h>
#include <linux/version.h>
#include <linux/workqueue.h>
#include <asm/processor.h>

/* MMs whose mmap read lock one fault-worker pass can hold; the worker is a single
 * delayed work item, so one static set. */
#define NV_RS_HMM_MAX_MMS 16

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

/* Registered once per VA-space mm (UVM_INITIALIZE holds mmap_write_lock, as stock
 * uvm_va_space_mm_register does): a whole-mm mmu_interval_notifier whose token is
 * the mm handle the pageable mapping table stores. */
struct nv_rs_hmm_mm_notifier {
    struct list_head node;
    struct mmu_interval_notifier mni;
    u64 mm;
    /* VA spaces holding this mm; the whole-mm notifier goes when the last one does. */
    unsigned int refs;
};

static LIST_HEAD(nv_rs_hmm_notifiers);
static LIST_HEAD(nv_rs_hmm_pending_remove);
static DEFINE_MUTEX(nv_rs_hmm_notifiers_lock);

static void nv_rs_hmm_remove_work_fn(struct work_struct *work);
static DECLARE_WORK(nv_rs_hmm_remove_work, nv_rs_hmm_remove_work_fn);

extern void nv_rs_uvm_hmm_invalidate_with_locks(u64 token, u64 start, u64 end, u64 seq);

static bool nv_rs_hmm_invalidate(struct mmu_interval_notifier *mni,
                                 const struct mmu_notifier_range *range,
                                 unsigned long cur_seq)
{
    struct nv_rs_hmm_mm_notifier *n =
        container_of(mni, struct nv_rs_hmm_mm_notifier, mni);
    unsigned long end = range->end == ULONG_MAX ? range->end : range->end - 1;

    /* As radeon_mn_invalidate / amdgpu_hmm_invalidate_gfx: an unblockable range
     * (atomic context) cannot take the RM node/UVM mutexes; report that sleeping
     * was required so the caller retries in blockable context. */
    if (!mmu_notifier_range_blockable(range))
        return false;
    mmu_interval_set_seq(mni, cur_seq);
    /* invalidate() may sleep; the Rust side takes the RM node lock and the UVM lock
     * (mmap_lock -> RM node -> UVM order) and unmaps every pageable GPU PTE in
     * [range->start, end] before returning. */
    nv_rs_uvm_hmm_invalidate_with_locks(n->mm, range->start, end, cur_seq);
    return true;
}

static const struct mmu_interval_notifier_ops nv_rs_hmm_notifier_ops = {
    .invalidate = nv_rs_hmm_invalidate,
};

int nv_rs_hmm_mm_register_notifiers(u64 handle)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)handle;
    struct nv_rs_hmm_mm_notifier *n, *e;
    int ret;

    if (!mm)
        return -EINVAL;
    n = kzalloc(sizeof(*n), GFP_KERNEL_ACCOUNT);
    if (!n)
        return -ENOMEM;
    n->mm = handle;
    n->refs = 1;
    INIT_LIST_HEAD(&n->node);

    mutex_lock(&nv_rs_hmm_notifiers_lock);
    list_for_each_entry(e, &nv_rs_hmm_notifiers, node) {
        if (e->mm == handle) {
            /* Same mm: its whole-mm notifier already covers this VA space too. */
            e->refs++;
            mutex_unlock(&nv_rs_hmm_notifiers_lock);
            kfree(n);
            return 0;
        }
    }
    ret = mmu_interval_notifier_insert_locked(&n->mni, mm, 0, TASK_SIZE,
                                              &nv_rs_hmm_notifier_ops);
    if (ret == 0)
        list_add_tail(&n->node, &nv_rs_hmm_notifiers);
    mutex_unlock(&nv_rs_hmm_notifiers_lock);
    if (ret)
        kfree(n);
    return ret;
}

/* remove() may wait for an in-flight invalidate callback, which itself takes the RM
 * node lock and the UVM lock; defer it to a work item so it never runs under those
 * locks (mm_drop runs with both held). The notifier's own mmgrab keeps the mm alive
 * until remove() drops it. */
static void nv_rs_hmm_remove_work_fn(struct work_struct *work)
{
    struct nv_rs_hmm_mm_notifier *n;

    (void)work;
    for (;;) {
        mutex_lock(&nv_rs_hmm_notifiers_lock);
        if (list_empty(&nv_rs_hmm_pending_remove)) {
            mutex_unlock(&nv_rs_hmm_notifiers_lock);
            return;
        }
        n = list_first_entry(&nv_rs_hmm_pending_remove,
                             struct nv_rs_hmm_mm_notifier, node);
        list_del_init(&n->node);
        mutex_unlock(&nv_rs_hmm_notifiers_lock);
        mmu_interval_notifier_remove(&n->mni);
        kfree(n);
    }
}

/* Module exit: no VA space may keep a notifier registered. The UVM locks are not held. */
void nv_rs_hmm_notifiers_shutdown(void)
{
    struct nv_rs_hmm_mm_notifier *n, *tmp;
    LIST_HEAD(dead);

    flush_work(&nv_rs_hmm_remove_work);
    mutex_lock(&nv_rs_hmm_notifiers_lock);
    list_splice_init(&nv_rs_hmm_notifiers, &dead);
    list_splice_init(&nv_rs_hmm_pending_remove, &dead);
    mutex_unlock(&nv_rs_hmm_notifiers_lock);
    list_for_each_entry_safe(n, tmp, &dead, node) {
        list_del_init(&n->node);
        mmu_interval_notifier_remove(&n->mni);
        kfree(n);
    }
}

static void nv_rs_hmm_mm_defer_remove(u64 handle)
{
    struct nv_rs_hmm_mm_notifier *e;

    mutex_lock(&nv_rs_hmm_notifiers_lock);
    list_for_each_entry(e, &nv_rs_hmm_notifiers, node) {
        if (e->mm == handle && --e->refs == 0) {
            list_move_tail(&e->node, &nv_rs_hmm_pending_remove);
            schedule_work(&nv_rs_hmm_remove_work);
            break;
        }
    }
    mutex_unlock(&nv_rs_hmm_notifiers_lock);
}

void nv_rs_hmm_mm_drop(u64 handle)
{
    struct mm_struct *mm = (struct mm_struct *)(unsigned long)handle;

    if (!mm)
        return;
    nv_rs_hmm_mm_defer_remove(handle);
    mmdrop(mm);
}

/* Drop the notifier of a VA space's mm when the VA space is destroyed; the mmgrab the
 * adapter's registration took is released by mmu_interval_notifier_remove(), the file
 * handle's own reference is dropped by the C side. */
void nv_rs_hmm_mm_unregister_notifiers(u64 handle)
{
    if (handle)
        nv_rs_hmm_mm_defer_remove(handle);
}

/* hmm_range_fault() on [start, start + pages * PAGE_SIZE) of the notifier's mm.
 * Caller holds the notifier mm's mmap read lock and the UVM lock (the update lock
 * whose `mmu_interval_read_retry` check below must not race invalidate()). Returns
 * 0 or a negative errno (-EBUSY: retry with a fresh sequence). */
static int nv_rs_hmm_range_fault_on(struct nv_rs_hmm_mm_notifier *n,
                                    u64 start, u64 pages, bool write,
                                    u64 *pfns)
{
    struct hmm_range range;
    unsigned long seq;
    u64 i;
    int ret;

    if (!pages)
        return -EINVAL;
    for (i = 0; i < pages; i++)
        pfns[i] = write ? HMM_PFN_REQ_WRITE : 0;
    range.notifier = &n->mni;
    range.start = (unsigned long)start;
    range.end = (unsigned long)(start + pages * PAGE_SIZE);
    range.hmm_pfns = (unsigned long *)pfns;
    range.default_flags = HMM_PFN_REQ_FAULT;
    range.pfn_flags_mask = HMM_PFN_REQ_WRITE;
    range.dev_private_owner = NULL;
    seq = mmu_interval_read_begin(&n->mni);
    range.notifier_seq = seq;
    ret = hmm_range_fault(&range);
    if (!ret && mmu_interval_read_retry(&n->mni, seq))
        ret = -EBUSY;
    return ret;
}

/* CPU address of a valid hmm_pfns entry (0 when not HMM_PFN_VALID). */
static u64 nv_rs_hmm_pfn_cpu(u64 pfn)
{
    unsigned long flags = (unsigned long)pfn;
    unsigned long rejected = HMM_PFN_ERROR;

#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 17, 0)
    /* enum hmm_pfn_flags members added with the P2PDMA HMM API (no #ifdef can
     * test an enum constant). Older kernels do not define or return them. */
    rejected |= HMM_PFN_P2PDMA | HMM_PFN_P2PDMA_BUS;
#endif
    if (!(flags & HMM_PFN_VALID) || (flags & rejected))
        return 0;
    return (u64)(unsigned long)page_address(hmm_pfn_to_page(flags));
}

/* H3 trial: fault the 4 KiB page at `va` of the registered mm in (with `write`
 * permission when asked) and return its CPU address. The caller holds the fault
 * worker's mmap read lock on `mm_handle` and the UVM lock, and after this call
 * maps the page's DMA address in the GPU page tree. The DMA mapping
 * (nv_rs_uvm_cpu_to_dma) keeps the page alive until the pageable mapping is
 * invalidated or its VA space is destroyed. */
int nv_rs_hmm_mm_range_fault(u64 mm_handle, u64 va, bool write, u64 *cpu_out)
{
    struct nv_rs_hmm_mm_notifier *n = NULL, *e;
    u64 pfn = 0, cpu;
    int ret, tries;

    if (!cpu_out || (va & (PAGE_SIZE - 1)))
        return -EINVAL;
    mutex_lock(&nv_rs_hmm_notifiers_lock);
    list_for_each_entry(e, &nv_rs_hmm_notifiers, node) {
        if (e->mm == mm_handle) {
            n = e;
            break;
        }
    }
    mutex_unlock(&nv_rs_hmm_notifiers_lock);
    if (!n)
        return -ENOENT;
    /* n cannot go away here: removal runs under the UVM lock (mm_drop) and this
     * call is made under it (r620_pageable_fault). */
    ret = -EBUSY;
    for (tries = 0; tries < 4 && ret == -EBUSY; tries++)
        ret = nv_rs_hmm_range_fault_on(n, va, 1, write, &pfn);
    if (ret)
        return ret;
    cpu = nv_rs_hmm_pfn_cpu(pfn);
    if (!cpu)
        return -EFAULT;
    *cpu_out = cpu;
    return 0;
}

/* The mms the fault-worker pass takes the mmap read lock on (H3 trial). Locks up to
 * NV_RS_HMM_MAX_MMS registered mms in ascending address order; every acquisition is
 * a trylock and a contended mm releases the whole set and returns -EAGAIN, so this
 * never blocks while holding a partial set. Returns the number locked (0: none). */
static struct mm_struct *nv_rs_hmm_locked_mms[NV_RS_HMM_MAX_MMS];
static int nv_rs_hmm_locked_count;

static void nv_rs_hmm_forget_locked(int count)
{
    while (count > 0) {
        struct mm_struct *mm = nv_rs_hmm_locked_mms[--count];

        mmap_read_unlock(mm);
        mmput(mm);
    }
    nv_rs_hmm_locked_count = 0;
}

int nv_rs_hmm_pageable_mm_locks(void)
{
    struct mm_struct *mms[NV_RS_HMM_MAX_MMS];
    struct nv_rs_hmm_mm_notifier *e;
    int n = 0, i, j;

    mutex_lock(&nv_rs_hmm_notifiers_lock);
    list_for_each_entry(e, &nv_rs_hmm_notifiers, node) {
        if (n < NV_RS_HMM_MAX_MMS)
            mms[n++] = (struct mm_struct *)(unsigned long)e->mm;
    }
    mutex_unlock(&nv_rs_hmm_notifiers_lock);
    for (i = 1; i < n; i++) {
        struct mm_struct *mm = mms[i];

        for (j = i; j > 0 && mms[j - 1] > mm; j--)
            mms[j] = mms[j - 1];
        mms[j] = mm;
    }
    nv_rs_hmm_locked_count = 0;
    for (i = 0; i < n; i++) {
        struct mm_struct *mm = mms[i];

        if (!mmget_not_zero(mm))
            continue;
        if (!mmap_read_trylock(mm)) {
            mmput(mm);
            nv_rs_hmm_forget_locked(nv_rs_hmm_locked_count);
            return -EAGAIN;
        }
        nv_rs_hmm_locked_mms[nv_rs_hmm_locked_count++] = mm;
    }
    return nv_rs_hmm_locked_count;
}

void nv_rs_hmm_pageable_mm_unlocks(int count)
{
    if (count != nv_rs_hmm_locked_count)
        count = nv_rs_hmm_locked_count;
    if (count > 0)
        nv_rs_hmm_forget_locked(count);
}
