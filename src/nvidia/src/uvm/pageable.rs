//! HMM H3 pageable GPU mappings (`uvm_hmm.c`, `uvm_va_space_mm.c`).
//!
//! A pageable mapping is one 4 KiB page of a process's `malloc()`/`mmap()` memory that a
//! replayable GPU fault populated through `hmm_range_fault()`: the `struct page` reference kept
//! alive (`page`), the DMA address written into the GPU page table (`dma`), and the
//! `mmu_interval_notifier` (`notifier`) under which it was faulted. An invalidation of that
//! notifier over `[start, end]` must drop every mapping of the token in the range before the
//! CPU can reuse the VA.
//!
//! Stock keeps these per `uvm_va_block_t`; nvidia_rs keeps a fixed table per kernel process
//! and the decision rules here, so the core is testable without the kernel adapter.

pub const PAGE_4K: u64 = 4096;

/// One 4 KiB pageable mapping of one VA space (`owner`, the `KernelFile` address) on one GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageableMapping {
    /// Address of the VA space's `KernelFile` state (`SysmemPageTree::owner`).
    pub owner: u64,
    pub gpu_id: u32,
    pub va: u64,
    /// `nv_rs_uvm_cpu_to_dma(file.gpu_id, cpu)` at fault time (0 when unknown).
    pub dma: u64,
    /// CPU address of the page (`page_address(hmm_pfn_to_page(pfn))`). It keys the
    /// `nv_rs_uvm_cpu_to_dma` mapping whose page reference and DMA mapping stay until
    /// the mapping is invalidated or its VA space is destroyed.
    pub cpu: u64,
    /// Token of the `mmu_interval_notifier` whose range contains `va`: the registered
    /// `mm` handle of the VA space. A CPU unmap/mprotect of the range invalidates
    /// the mapping through it.
    pub notifier: u64,
    /// Opaque `SysmemPageTree::token` the PTE is mapped in.
    pub tree: u64,
    /// The VMA was writable when the page was faulted in (`HMM_PFN_REQ_WRITE`).
    pub writable: bool,
}

/// What the fault path must do for a pageable address after looking up an existing mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultDecision {
    /// The page is already mapped (and writable if the fault needs a write). `dma` is the
    /// entry that is already in the GPU page table; only the replay is needed.
    AlreadyMapped { dma: u64 },
    /// Call `hmm_range_fault()` on the page; `write` says whether `HMM_PFN_REQ_WRITE` is
    /// needed. A read-only existing mapping that a write fault hits is re-faulted (`write`
    /// true) to upgrade it.
    Populate { write: bool },
    /// The fault cannot be serviced through HMM (unmapped address, pinned/special VMA).
    Cancel,
}

/// The fault servicing decision of one pageable page.
///
/// Stock's pageable access is read-only until a write fault arrives; an existing writable
/// mapping satisfies both read and write faults; an existing read-only mapping satisfies a
/// read fault but a write fault re-faults the page with `HMM_PFN_REQ_WRITE`.
pub fn decide_fault(existing: Option<&PageableMapping>, fault_write: bool) -> FaultDecision {
    match existing {
        Some(mapping) if mapping.writable || !fault_write => {
            FaultDecision::AlreadyMapped { dma: mapping.dma }
        }
        Some(_) => FaultDecision::Populate { write: true },
        None => FaultDecision::Populate { write: fault_write },
    }
}

/// Half-open `[start, end)` ranges overlap.
pub fn ranges_overlap(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

/// `mmu_interval_notifier` invalidation callback range test: `start`/`end` are inclusive, as
/// `nv_rs_hmm_invalidate` passes them (`range->end - 1`, or `range->end` for `ULONG_MAX`).
pub fn invalidated_by(va: u64, start: u64, end_inclusive: u64) -> bool {
    start <= va && va <= end_inclusive
}

/// Why a mapping left the table; the caller unmaps its GPU PTE and drops `page` in every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmapReason {
    /// `mmu_interval_notifier` invalidation over the mapping's VA (`mmu_interval` callback).
    CpuInvalidation { seq: u64 },
    /// The VA space was destroyed (`KernelFile::release`).
    VaSpaceDestroyed,
    /// The VMA's mapping was replaced by a write upgrade (`decide_fault` -> `Populate`).
    Upgrade,
}

/// [`PageableTable::insert`] had no free slot for a new mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageableTableFull;

/// Fixed-capacity table of pageable mappings (`PageableTable::N` entries).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageableTable<const N: usize> {
    entries: [Option<PageableMapping>; N],
}

impl<const N: usize> Default for PageableTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PageableTable<N> {
    pub const fn new() -> Self {
        Self { entries: [None; N] }
    }

    pub fn find(&self, owner: u64, gpu_id: u32, va: u64) -> Option<&PageableMapping> {
        self.entries
            .iter()
            .flatten()
            .find(|m| m.owner == owner && m.gpu_id == gpu_id && m.va == va)
    }

    pub fn find_mut(&mut self, owner: u64, gpu_id: u32, va: u64) -> Option<&mut PageableMapping> {
        self.entries
            .iter_mut()
            .flatten()
            .find(|m| m.owner == owner && m.gpu_id == gpu_id && m.va == va)
    }

    /// Adds a mapping. An existing mapping for the same `(owner, gpu_id, va)` is replaced and
    /// returned, so the caller can put its page reference before the new mapping is used.
    /// `Err(PageableTableFull)` when the table is full.
    pub fn insert(
        &mut self,
        mapping: PageableMapping,
    ) -> Result<Option<PageableMapping>, PageableTableFull> {
        for slot in self.entries.iter_mut() {
            if let Some(existing) = slot.as_mut() {
                if existing.owner == mapping.owner
                    && existing.gpu_id == mapping.gpu_id
                    && existing.va == mapping.va
                {
                    return Ok(Some(core::mem::replace(existing, mapping)));
                }
            }
        }
        for slot in self.entries.iter_mut() {
            if slot.is_none() {
                *slot = Some(mapping);
                return Ok(None);
            }
        }
        Err(PageableTableFull)
    }

    /// Removes the mapping for `(owner, gpu_id, va)`.
    pub fn remove(&mut self, owner: u64, gpu_id: u32, va: u64) -> Option<PageableMapping> {
        for slot in self.entries.iter_mut() {
            if slot.is_some_and(|m| m.owner == owner && m.gpu_id == gpu_id && m.va == va) {
                return slot.take();
            }
        }
        None
    }

    /// Removes and hands to `unmap` every mapping of `notifier` over the inclusive VA interval.
    /// Returns how many mappings were invalidated.
    pub fn invalidate_notifier(
        &mut self,
        notifier: u64,
        start: u64,
        end_inclusive: u64,
        seq: u64,
        unmap: &mut impl FnMut(PageableMapping, UnmapReason),
    ) -> usize {
        let mut count = 0;
        for slot in self.entries.iter_mut() {
            let matches = slot.is_some_and(|m| {
                m.notifier == notifier && invalidated_by(m.va, start, end_inclusive)
            });
            if matches {
                if let Some(mapping) = slot.take() {
                    unmap(mapping, UnmapReason::CpuInvalidation { seq });
                    count += 1;
                }
            }
        }
        count
    }

    /// Removes and hands to `unmap` every mapping of a VA space (its `KernelFile` release).
    pub fn remove_owner(
        &mut self,
        owner: u64,
        unmap: &mut impl FnMut(PageableMapping, UnmapReason),
    ) -> usize {
        let mut count = 0;
        for slot in self.entries.iter_mut() {
            if slot.is_some_and(|m| m.owner == owner) {
                if let Some(mapping) = slot.take() {
                    unmap(mapping, UnmapReason::VaSpaceDestroyed);
                    count += 1;
                }
            }
        }
        count
    }

    pub fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Splits a faulting `[va, va + pages * PAGE_4K)` into the 4 KiB pages a pageable fault needs.
/// `None` when `va` is not 4 KiB aligned or the span overflows.
pub fn page_range(va: u64, pages: u32) -> Option<(u64, u64)> {
    if va & (PAGE_4K - 1) != 0 || pages == 0 {
        return None;
    }
    let len = u64::from(pages).checked_mul(PAGE_4K)?;
    let end = va.checked_add(len)?;
    Some((va, end))
}
