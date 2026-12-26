//! PCI probe's Rust-owned preparation state. This is not engine readiness.
use crate::dma::LinuxDma;
use core::{
    cell::{Cell, UnsafeCell},
    ffi::c_void,
    mem,
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use nv_rs_core::hardware::{self, BootRegisters};
unsafe extern "C" {
    fn nv_rs_pci_retain_devinit_dma(pci: *mut c_void);
    fn nv_rs_pci_drain_removed_dma(pci: *mut c_void) -> i32;
    fn nv_rs_pci_power_get(pci: *mut c_void) -> i32;
    fn nv_rs_pci_power_put(pci: *mut c_void);
    fn nv_rs_gpu_module_get() -> bool;
    fn nv_rs_gpu_module_put();
    fn nv_rs_is_runtime_kthread() -> bool;
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_dsn(pci: *mut c_void) -> u64;
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_pci_dsn_capable(pci: *mut c_void) -> i32;
    fn nv_rs_pci_upstream_bridge_key(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_bridge_locator(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_bridge_dsn(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_bridge_dsn_capable(pci: *mut c_void) -> i32;
    fn nv_rs_pci_link_get_target_gen(
        pci: *mut c_void,
        gpu_tls: *mut u32,
        upstream_tls: *mut u32,
    ) -> i32;
    fn nv_rs_pci_link_set_target_and_retrain(pci: *mut c_void, gpu_tls: u32, upstream_tls: u32) -> i32;
    fn nv_rs_pci_link_restore_target_and_retrain(
        pci: *mut c_void,
        gpu_tls: u32,
        upstream_tls: u32,
    ) -> i32;
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_pci_bar0_info(
        pci: *mut c_void,
        mapped: *mut u64,
        physical: *mut u64,
        bytes: *mut u64,
    ) -> i32;
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProbeInfo {
    pub vendor: u16,
    pub device: u16,
    pub subvendor: u16,
    pub subdevice: u16,
    pub boot0: u32,
    pub boot1: u32,
    pub boot42: u32,
}
/// Immutable facts captured from this driver's actual retained Linux PCI
/// device before publication. The GPU ID is distinct from an RM instance or
/// device-group ID, and from the private generation-tagged storage key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIdentity {
    pub domain: u32,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    pub is_virtfn: bool,
}
impl PciIdentity {
    /// Exact580 gpuGenerate32BitId value and gpuEncodeDomainBusDevice layout.
    /// Function is deliberately not encoded. The original high-domain Hyper-V
    /// diagnostic is a separate registration prerequisite, not executed here.
    pub const fn gpu_id(self) -> u32 {
        ((self.domain & 0xffff) << 16) | ((self.bus as u32) << 8) | self.slot as u32
    }
    pub const fn domain_bus_device(self) -> u64 {
        ((self.domain as u64) << 32) | ((self.bus as u64) << 8) | self.slot as u64
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevinitProgress {
    Fresh,
    Idle,
    LaunchIncomplete,
    BusPending,
    DmaRetained,
}

pub struct KernelGpu {
    // One base reference belongs to the PCI driver until removal's last action.
    lifetime: AtomicU32,
    pm: PmState,
    cleanup: Option<Cleanup>,
    pci: NonNull<c_void>,
    dma: Option<LinuxDma>,
    retained_devinit_dma: Cell<Option<LinuxDma>>,
    devinit_progress: Cell<DevinitProgress>,
    boot: BootRegisters,
    device: u16,
    architecture: u32,
    implementation: u32,
    pci_identity: Option<PciIdentity>,
    pci_dsn: u64,
    gen2_owner_gen: u64,
    // Only the actual operation mutex grants mutable access while leases live.
    // The opaque CPU graph contains no GpuLease back to its own containing GPU.
    software: UnsafeCell<Option<SoftwareOwner>>,
    // Retained stock GP100 HBMPLL coefficient (0 = no pending restore) so a failed
    // shutdown restore or unverified tune cannot drop the factory baseline across opens.
    gp100_hbm_baseline: AtomicU32,
    // Per-instance Gen2 declaration-latch recovery record (BAR0 backup, original target
    // speeds, pre-latch effective speed). Dropped with this GPU instance; a confirmed
    // restore clears it, a failed restore is handed off to the module-lifetime table.
    pcie_gen2_retained: Cell<Option<nv_rs_core::gpu::pcie_bif::PcieGen2Retained>>,
    // Set at probe when a waiting Gen2 recovery record exists at this PCI address but
    // the card identity cannot be verified yet (stored DSN present, incoming DSN
    // unreadable). The next open re-verifies and fails closed while still unresolved.
    pcie_gen2_unresolved: Cell<bool>,
}

/// Exact `nv_pm_action_t` values from 580.178.04 `rm_power_management` (`0x6ee4bd0`)
/// and `_nv000816rm`: `0 = HIBERNATE`, `1 = STANDBY`, `2 = RESUME`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmAction {
    Hibernate = 0,
    Standby = 1,
    Resume = 2,
}

impl PmAction {
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Hibernate),
            1 => Some(Self::Standby),
            2 => Some(Self::Resume),
            _ => None,
        }
    }
}

/// Bitflags in `PmState::flags`, matching 580.178.04 `NV_FLAG_SUSPENDED`,
/// `_nv000816rm` hibernate flag (`lVar8 + 0x1e0`), and `_nv000768rm` RTD3
/// runtime-suspended flag (`OBJGPU + 0x95b`).
pub const PM_FLAG_SUSPENDED: u32 = 1 << 0;
pub const PM_FLAG_HIBERNATED: u32 = 1 << 1;
pub const PM_FLAG_RUNTIME_SUSPENDED: u32 = 1 << 2;
pub const PM_FLAG_RUNTIME_ENGINES_SAVED: u32 = 1 << 3;

/// Resume output flag bits returned to the Linux PCI PM adapter.
pub const PM_RESUME_FLAG_FROM_HIBERNATE: u32 = 1 << 0;
pub const PM_RESUME_FLAG_RESTART_RUNTIME: u32 = 1 << 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuspendDecision {
    /// Device is already suspended; `suspend_count` was incremented (nested S3/S4).
    Nested,
    /// Caller must notify modeset suspend, quiesce engines, and save PCI state.
    Perform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeDecision {
    /// Device is not suspended; no-op.
    AlreadyRunning,
    /// Nested suspend depth decremented but still > 0; stay suspended.
    NestedRemaining,
    /// Caller must restore PCI state, restart engines if requested, finish resume, and notify modeset.
    Perform {
        from_hibernate: bool,
        restart_runtime: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeSuspendDecision {
    Noop,
    Perform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeResumeDecision {
    Noop,
    Perform { restart_runtime: bool },
}

/// Per-GPU S3/S4 + RTD3 dynamic power management state machine.
pub struct PmState {
    flags: AtomicU32,
    suspend_count: AtomicU32,
    transitions: AtomicU32,
}

impl PmState {
    pub const fn new() -> Self {
        Self {
            flags: AtomicU32::new(0),
            suspend_count: AtomicU32::new(0),
            transitions: AtomicU32::new(0),
        }
    }

    /// Evaluates RTD3 preservation policy via `nv_rs_core::gpu::rtd3_pm::Rtd3PmController`
    /// and records the chosen `VramPreservationMode` in `flags[17:16]`
    /// (1 = SelfRefresh, 2 = EvacuateToSysmem).
    pub fn evaluate_rtd3_policy(&self, used_vram_bytes: u64, active_clients: u32) -> u32 {
        let mut ctrl = nv_rs_core::gpu::rtd3_pm::Rtd3PmController::new();
        let mode = match ctrl.evaluate_rtd3_entry(used_vram_bytes, active_clients) {
            Ok(_) => match ctrl.preservation_mode {
                nv_rs_core::gpu::rtd3_pm::VramPreservationMode::None => 0,
                nv_rs_core::gpu::rtd3_pm::VramPreservationMode::SelfRefresh => 1,
                nv_rs_core::gpu::rtd3_pm::VramPreservationMode::EvacuateToSysmem => 2,
            },
            Err(_) => 0,
        };
        let prev = self.flags.load(Ordering::Acquire);
        self.flags.store(
            (prev & !(0x3 << 16)) | ((mode & 0x3) << 16),
            Ordering::Release,
        );
        mode
    }

    pub fn flags(&self) -> u32 {
        self.flags.load(Ordering::Acquire)
    }

    pub fn is_suspended(&self) -> bool {
        self.flags() & PM_FLAG_SUSPENDED != 0
    }

    pub fn is_runtime_suspended(&self) -> bool {
        self.flags() & PM_FLAG_RUNTIME_SUSPENDED != 0
    }

    pub fn suspend_count(&self) -> u32 {
        self.suspend_count.load(Ordering::Acquire)
    }

    pub fn transitions(&self) -> u32 {
        self.transitions.load(Ordering::Acquire)
    }

    /// Mirrors 580.178.04 `nvidia_suspend` (`nv.c:4499-4545`) and `_nv000816rm`.
    pub fn begin_suspend(
        &self,
        action: PmAction,
        runtime_was_active: bool,
    ) -> Result<SuspendDecision, i32> {
        if matches!(action, PmAction::Resume) {
            return Err(-22);
        }
        let cur = self.flags.load(Ordering::Acquire);
        if cur & PM_FLAG_SUSPENDED != 0 {
            let incremented =
                self.suspend_count
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1));
            return match incremented {
                Ok(_) => Ok(SuspendDecision::Nested),
                Err(_) => Err(-75),
            };
        }
        let mut next = PM_FLAG_SUSPENDED;
        if matches!(action, PmAction::Hibernate) {
            next |= PM_FLAG_HIBERNATED;
        }
        if runtime_was_active || (cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0) {
            next |= PM_FLAG_RUNTIME_ENGINES_SAVED;
        }
        self.flags.store(next, Ordering::Release);
        Ok(SuspendDecision::Perform)
    }

    /// Rolls back a failed `begin_suspend`, matching `nv_pmops_suspend`/`nv_pmops_freeze`.
    pub fn rollback_suspend(&self) {
        self.flags.store(0, Ordering::Release);
        self.suspend_count.store(0, Ordering::Release);
    }

    /// Mirrors 580.178.04 `nvidia_resume` (`nv.c:4575-4594`) and `_nv000816rm`.
    pub fn begin_resume(&self) -> ResumeDecision {
        let cur = self.flags.load(Ordering::Acquire);
        if cur & PM_FLAG_SUSPENDED == 0 {
            return ResumeDecision::AlreadyRunning;
        }
        if self
            .suspend_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return ResumeDecision::NestedRemaining;
        }
        ResumeDecision::Perform {
            from_hibernate: cur & PM_FLAG_HIBERNATED != 0,
            restart_runtime: cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0,
        }
    }

    pub fn finish_resume(&self) {
        self.flags.store(0, Ordering::Release);
        self.transitions.fetch_add(1, Ordering::AcqRel);
    }

    /// Mirrors 580.178.04 `rm_transition_dynamic_power(enter=true)` (`0x6ee4ee0`)
    /// and `_nv000768rm`: returns `-EAGAIN` (`-11`) when active leases hold the GPU.
    pub fn runtime_suspend(
        &self,
        active_refs: u32,
        runtime_was_active: bool,
    ) -> Result<RuntimeSuspendDecision, i32> {
        let cur = self.flags.load(Ordering::Acquire);
        if cur & (PM_FLAG_SUSPENDED | PM_FLAG_RUNTIME_SUSPENDED) != 0 {
            return Ok(RuntimeSuspendDecision::Noop);
        }
        if active_refs > 1 {
            return Err(-11);
        }
        let mut next = cur | PM_FLAG_RUNTIME_SUSPENDED;
        if runtime_was_active {
            next |= PM_FLAG_RUNTIME_ENGINES_SAVED;
        }
        self.flags.store(next, Ordering::Release);
        Ok(RuntimeSuspendDecision::Perform)
    }

    /// Mirrors 580.178.04 `rm_transition_dynamic_power(enter=false)` (`0x6ee4ee0`).
    pub fn runtime_resume(&self) -> RuntimeResumeDecision {
        let cur = self.flags.load(Ordering::Acquire);
        if cur & PM_FLAG_SUSPENDED != 0 || cur & PM_FLAG_RUNTIME_SUSPENDED == 0 {
            return RuntimeResumeDecision::Noop;
        }
        let restart_runtime = cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0;
        self.flags.store(0, Ordering::Release);
        self.transitions.fetch_add(1, Ordering::AcqRel);
        RuntimeResumeDecision::Perform { restart_runtime }
    }
}
/// Linear private per-device CPU graph. Finish releases the instance only AFTER
/// graph children and DMA have closed; failed phases retain the exact owner.
pub(crate) struct SoftwareOwner {
    pub allocation: NonNull<c_void>,
    pub operations: &'static SoftwareOperations,
}
pub(crate) struct SoftwareOperations {
    pub close_children: unsafe fn(NonNull<c_void>) -> Result<(), i32>,
    pub finish: unsafe fn(NonNull<c_void>) -> Result<(), i32>,
}
/// Internal OS-mapping facts, not permission to dereference the kernel address.
/// Actual accesses still go through the owning GPU's checked register backend.
pub struct Bar0Mapping {
    pub kernel_base: core::num::NonZeroU64,
    pub physical: u64,
    pub bytes: u64,
}
const REMOVED: u32 = 1 << 30;
const CLOSED: u32 = 1 << 31;
const REFERENCES: u32 = REMOVED - 1;
#[derive(Clone, Copy)]
struct Cleanup {
    owner: *mut c_void,
    destroy: unsafe extern "C" fn(*mut c_void),
    retry: unsafe extern "C" fn(*mut c_void),
    operation: Option<Operation>,
}
#[derive(Clone, Copy)]
struct Operation {
    lock: unsafe extern "C" fn(*mut c_void) -> i32,
    unlock: unsafe extern "C" fn(*mut c_void),
}
/// Owns GPU storage lifetime, not hardware readiness or an operational GPU lock.
/// It intentionally is not Send/Sync. Leaking it retains storage/resources.
/// Final Drop runs in a live module context: active VFS/probe/removal callback
/// or a worker joined by module exit. !Send alone does not establish that rule.
pub struct GpuLease {
    raw: NonNull<KernelGpu>,
    pinned_module: bool,
}
impl GpuLease {
    /// # Safety
    /// The caller retains this exact same-GPU operation guard and does not
    /// expose or recursively borrow the software cell. The descriptor owns its
    /// allocation, retains failed cleanup, and contains no self-pinning lease.
    pub(crate) unsafe fn install_software(
        &self,
        guard: &mut LockedGpuRegisters,
        owner: SoftwareOwner,
    ) -> Result<(), (i32, SoftwareOwner)> {
        unsafe {
            if !guard.matches_gpu(self) {
                return Err((-19, owner));
            }
            let slot = &mut *(*self.raw.as_ptr()).software.get();
            if slot.is_some() {
                return Err((-17, owner));
            }
            *slot = Some(owner);
            Ok(())
        }
    }
    /// # Safety
    /// Same scoped-exclusive operation contract as install_software. The
    /// returned allocation is internal typed storage, never a UAPI pointer.
    pub(crate) unsafe fn software_allocation(
        &self,
        guard: &mut LockedGpuRegisters,
        operations: &'static SoftwareOperations,
    ) -> Result<NonNull<c_void>, i32> {
        unsafe {
            if !guard.matches_gpu(self) || self.removed() {
                return Err(-19);
            }
            let owner = (&*(*self.raw.as_ptr()).software.get()).as_ref().ok_or(-2)?;
            if !core::ptr::eq(owner.operations, operations) {
                return Err(-22);
            }
            Ok(owner.allocation)
        }
    }
    /// Exact retained storage identity, including probe generation. Two live
    /// leases prevent either allocation from being freed/reused. This grants
    /// no readiness and remains true for leases to the same retired owner.
    pub fn same_owner(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
    /// Snapshot under the same operation guard used for initialization. This
    /// metadata does not retain a mapping after the GPU lease is dropped and
    /// must never be copied to a userspace control response.
    pub fn bar0_mapping(&self) -> Result<Bar0Mapping, i32> {
        if self.removed() {
            return Err(-19);
        }
        let (mut mapped, mut physical, mut bytes) = (0, 0, 0);
        let error = unsafe {
            nv_rs_pci_bar0_info(
                (*self.raw.as_ptr()).pci.as_ptr(),
                &mut mapped,
                &mut physical,
                &mut bytes,
            )
        };
        if error != 0 {
            return Err(error);
        }
        Ok(Bar0Mapping {
            kernel_base: core::num::NonZeroU64::new(mapped).ok_or(-19)?,
            physical,
            bytes,
        })
    }
    pub fn pci_identity(&self) -> Result<PciIdentity, i32> {
        if self.removed() {
            return Err(-19);
        }
        unsafe { (*self.raw.as_ptr()).pci_identity.ok_or(-95) }
    }
    pub fn boot(&self) -> Result<BootRegisters, i32> {
        if self.removed() {
            return Err(-19);
        }
        unsafe { Ok((*self.raw.as_ptr()).boot) }
    }
    /// Whether this GPU instance still holds a Gen2 declaration-latch recovery record.
    pub(crate) fn pcie_gen2_backup_pending(&self) -> bool {
        // SAFETY: the lease pins the live KernelGpu storage for the whole call.
        unsafe { (*self.raw.as_ptr()).pcie_gen2_retained.get().is_some() }
    }
    /// Returns any retained GP100 HBMPLL baseline still awaiting verified restore.
    pub(crate) fn gp100_hbm_baseline(&self) -> Option<nv_rs_core::gpu::hbm_clock::HbmCoeff> {
        let raw = unsafe {
            (*self.raw.as_ptr())
                .gp100_hbm_baseline
                .load(Ordering::Acquire)
        };
        if raw == 0 {
            None
        } else {
            Some(nv_rs_core::gpu::hbm_clock::HbmCoeff(raw))
        }
    }
    /// Reserves a module-lifetime baseline retention slot BEFORE any GP100 HBMPLL write.
    /// Returns `false` if the retention table is full (caller must leave the GPU at stock).
    pub(crate) fn reserve_gp100_hbm_slot(&self) -> bool {
        unsafe {
            let Some(id) = (*self.raw.as_ptr()).pci_identity else {
                return false;
            };
            let dsn = nv_rs_pci_dsn((*self.raw.as_ptr()).pci.as_ptr());
            let boot0 = (*self.raw.as_ptr()).boot.boot0;
            reserve_gp100_baseline_slot(id, dsn, boot0)
        }
    }
    /// Releases a previously reserved (uncommitted) GP100 HBMPLL retention slot when no
    /// clock change was applied.
    pub(crate) fn release_unused_gp100_hbm_slot(&self) {
        unsafe {
            if (*self.raw.as_ptr())
                .gp100_hbm_baseline
                .load(Ordering::Acquire)
                != 0
            {
                return;
            }
            if let Some(id) = (*self.raw.as_ptr()).pci_identity {
                clear_retained_gp100_baseline(id);
            }
        }
    }
    /// Records the stock GP100 HBMPLL baseline if no unrestored baseline is already retained.
    pub(crate) fn record_gp100_hbm_baseline(&self, coeff: nv_rs_core::gpu::hbm_clock::HbmCoeff) {
        if coeff.0 == 0 {
            return;
        }
        unsafe {
            let _ = (*self.raw.as_ptr()).gp100_hbm_baseline.compare_exchange(
                0,
                coeff.0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            if let Some(id) = (*self.raw.as_ptr()).pci_identity {
                let dsn = nv_rs_pci_dsn((*self.raw.as_ptr()).pci.as_ptr());
                let boot0 = (*self.raw.as_ptr()).boot.boot0;
                let _ = retain_gp100_baseline_for_identity(id, dsn, boot0, coeff.0);
            }
        }
    }
    /// Clears the retained GP100 HBMPLL baseline once hardware restore has been verified.
    pub(crate) fn clear_gp100_hbm_baseline(&self) {
        unsafe {
            (*self.raw.as_ptr())
                .gp100_hbm_baseline
                .store(0, Ordering::Release);
            if let Some(id) = (*self.raw.as_ptr()).pci_identity {
                clear_retained_gp100_baseline(id);
            }
        }
    }
    /// # Safety
    /// storage is pinned until its installed cleanup callback destroys it.
    /// Caller serializes first lookup with PCI removal/close, or holds another
    /// lease. No whole-object &mut reference may coexist with active leases.
    /// Caller executes in an active module context (file/probe/removal, or an
    /// exit-joined worker); release of the final module reference occurs there.
    pub unsafe fn acquire_pinned(storage: *mut KernelGpu) -> Result<Self, i32> {
        unsafe {
            if !valid(storage) {
                return Err(-22);
            }
            let pin_module = !nv_rs_is_runtime_kthread();
            if pin_module && !nv_rs_gpu_module_get() {
                return Err(-19);
            }
            let counter = &*ptr::addr_of!((*storage).lifetime);
            let acquired = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & (REMOVED | CLOSED) != 0
                    || state & REFERENCES == 0
                    || state & REFERENCES == REFERENCES
                {
                    None
                } else {
                    Some(state + 1)
                }
            });
            if let Err(state) = acquired {
                if pin_module {
                    nv_rs_gpu_module_put();
                }
                return Err(
                    if state & (REMOVED | CLOSED) != 0 || state & REFERENCES == 0 {
                        -19
                    } else {
                        -75
                    },
                );
            }
            if (*storage).cleanup.is_none() {
                release(storage);
                if pin_module {
                    nv_rs_gpu_module_put();
                }
                return Err(-95);
            }
            Ok(Self {
                raw: NonNull::new_unchecked(storage),
                pinned_module: pin_module,
            })
        }
    }
    pub fn try_clone(&self) -> Result<Self, i32> {
        unsafe { Self::acquire_pinned(self.raw.as_ptr()) }
    }
    pub fn hardware_ready(&self) -> bool {
        unsafe {
            let p = self.raw.as_ptr();
            (&*ptr::addr_of!((*p).lifetime)).load(Ordering::Acquire) & (REMOVED | CLOSED) == 0
                && (*p).hardware_ready()
        }
    }
    pub fn matches_pci(&self, pci: *mut c_void) -> bool {
        self.pci_token() == pci
    }
    pub(crate) fn pci_token(&self) -> *mut c_void {
        unsafe { (*self.raw.as_ptr()).pci.as_ptr() }
    }
    pub(crate) fn matches_storage(&self, storage: *mut KernelGpu) -> bool {
        self.raw.as_ptr() == storage
    }
    /// Acquire adapter power before entering the RM thread and API phases.
    /// # Safety
    /// The caller holds the device-open gate. Removal joins that gate before
    /// disabling PCI access. The lease pins the PCI owner through power put.
    pub(crate) unsafe fn with_open_power<R>(&self, body: impl FnOnce() -> R) -> Result<R, i32> {
        unsafe {
            self.identity()?;
            let _power = PowerReference::acquire((*self.raw.as_ptr()).pci)?;
            self.identity()?;
            Ok(body())
        }
    }
    /// Immutable boot-derived architecture/implementation admitted at probe.
    /// GV100 uses raw0x14, not RM control-architecture0x140. This does not prove
    /// PF/VF runtime selection, actual HAL factory construction, or readiness.
    pub fn identity(&self) -> Result<(u32, u32), i32> {
        if self.removed() {
            return Err(-19);
        }
        unsafe {
            let gpu = self.raw.as_ptr();
            Ok(((*gpu).architecture, (*gpu).implementation))
        }
    }
    pub(crate) fn device(&self) -> Result<u16, i32> {
        if self.removed() {
            return Err(-19);
        }
        Ok(unsafe { (*self.raw.as_ptr()).device })
    }
    fn removed(&self) -> bool {
        unsafe {
            (&*ptr::addr_of!((*self.raw.as_ptr()).lifetime)).load(Ordering::Acquire)
                & (REMOVED | CLOSED)
                != 0
        }
    }
    /// Acquire an owned process-context register backend. The GPU cleanup
    /// owner retains its PCI lease until this cloned GPU/module lease drains.
    /// This does not establish engine readiness or acquire a HAL operation lock.
    ///
    /// # Safety
    /// Caller selects the actual physical HAL and holds its operation/access
    /// policy lock for subsequent register sequences. Register writes must be
    /// valid for actual GPU initialization/mapping/IRQ state; this guard grants
    /// lifetime only. Removal must quiesce engines/IRQs before owner teardown.
    /// Preserve an active module execution context through final guard Drop,
    /// exactly as required for the underlying GpuLease.
    pub unsafe fn register_io(&self) -> Result<GpuRegisters, i32> {
        let gpu = self.try_clone()?;
        Ok(GpuRegisters { gpu })
    }
    /// Acquire this owner's process-context sequence mutex and an owned GPU
    /// lease. Removal blocks new acquisitions, then drains this mutex before
    /// marking PCI removed. Recursive acquisition on the same task is forbidden.
    ///
    /// # Safety
    /// Same actual HAL/access-policy and module-context requirements as
    /// register_io. The mutex serializes this owner's operations only; it is
    /// not the original RM global/multi-GPU lock hierarchy or a readiness token.
    /// Must run in sleepable context, with no spinlock or RCU read-side section.
    /// Drop must occur on the acquiring task. Registry/operation/PCI lock order
    /// must be consistent; do not acquire a removal-held registry lock inside.
    pub unsafe fn lock_register_io(&self) -> Result<LockedGpuRegisters, i32> {
        unsafe {
            let registers = self.register_io()?;
            let cleanup = (*registers.gpu.raw.as_ptr()).cleanup.ok_or(-95)?;
            let operation = cleanup.operation.ok_or(-95)?;
            let status = (operation.lock)(cleanup.owner);
            if status != 0 {
                return Err(status);
            }
            // Acquisition may have slept while removal marked GPU removed.
            if registers.gpu.removed() {
                (operation.unlock)(cleanup.owner);
                return Err(-19);
            }
            Ok(LockedGpuRegisters {
                registers,
                owner: cleanup.owner,
                unlock: operation.unlock,
            })
        }
    }
}

pub struct LockedGpuRegisters {
    registers: GpuRegisters,
    owner: *mut c_void,
    unlock: unsafe extern "C" fn(*mut c_void),
}
struct PowerReference(NonNull<c_void>);
impl PowerReference {
    unsafe fn acquire(pci: NonNull<c_void>) -> Result<Self, i32> {
        unsafe {
            let status = nv_rs_pci_power_get(pci.as_ptr());
            if status != 0 {
                return Err(status);
            }
            Ok(Self(pci))
        }
    }
}
impl Drop for PowerReference {
    fn drop(&mut self) {
        unsafe { nv_rs_pci_power_put(self.0.as_ptr()) };
    }
}

impl LockedGpuRegisters {
    /// Execute a sleepable adapter operation under a temporary PCI runtime
    /// power reference. The reference is always released before unlocking.
    /// # Safety
    /// The caller has admitted this device for PCI runtime resume. Hardware
    /// callbacks must not reacquire this operation mutex. This does not
    /// establish GPU engine readiness or implement the RM power policy.
    pub unsafe fn with_power<R>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> R,
    ) -> Result<R, i32> {
        unsafe {
            self.registers.gpu.identity()?;
            let pci = (*self.registers.gpu.raw.as_ptr()).pci;
            let _power = PowerReference::acquire(pci)?;
            self.registers.gpu.identity()?;
            Ok(operation(self))
        }
    }

    /// Exact retained owner identity only; this grants no hardware readiness.
    pub fn matches_gpu(&self, gpu: &GpuLease) -> bool {
        self.registers.gpu.same_owner(gpu)
    }
    pub(crate) fn pci_token(&self) -> *mut c_void {
        self.registers.gpu.pci_token()
    }
    pub(crate) fn devinit_progress(&self) -> &Cell<DevinitProgress> {
        unsafe { &(*self.registers.gpu.raw.as_ptr()).devinit_progress }
    }
    pub(crate) fn retain_devinit_dma(&mut self, dma: LinuxDma) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_devinit_dma.set(Some(dma));
            (*gpu).devinit_progress.set(DevinitProgress::DmaRetained);
            nv_rs_pci_retain_devinit_dma((*gpu).pci.as_ptr());
        }
    }
    pub(crate) fn pcie_gen2_retained(
        &self,
    ) -> Option<nv_rs_core::gpu::pcie_bif::PcieGen2Retained> {
        unsafe { (*self.registers.gpu.raw.as_ptr()).pcie_gen2_retained.get() }
    }
    /// Reserves the recovery slot and one `THIS_MODULE` reference before the first Gen2
    /// latch write. A card without a PCIe DSN (P106-090, `pci_get_dsn` returns 0) also
    /// takes a slot and pin: its record is keyed by PCI location plus `PMC_BOOT_0`,
    /// device ID and upstream bridge identity, adopted only to restore (never to start
    /// a new unlock) and blocks bring-up until restoration is confirmed, so a failed
    /// teardown restore never discards the only snapshot. Returns false when the card
    /// has no PCI identity, or the table is full or the module cannot be pinned (or a
    /// DSN-identified bridge key cannot be replayed), or the bridge DSN state is
    /// unreadable/inconsistent with the bridge key; the caller must then leave the
    /// link untouched.
    pub(crate) fn reserve_pcie_gen2_recovery(
        &mut self,
        upstream_key: u64,
        bridge_dsn: BridgeDsnState,
    ) -> bool {
        // SAFETY: the locked register guard pins this instance's live `KernelGpu` storage;
        // the PCI helpers only read the DSN and bridge identity.
        unsafe {
            let gpu = &*self.registers.gpu.raw.as_ptr();
            let Some(id) = gpu.pci_identity else {
                return false;
            };
            let raw_dsn = if gpu.pci_dsn != 0 {
                gpu.pci_dsn
            } else {
                nv_rs_pci_dsn(gpu.pci.as_ptr())
            };
            // A DSN-capable card whose checked DSN read failed is not treated as a
            // no-DSN card: its reservation is refused before any hardware mutation
            // (defer the unlock until the DSN is readable) so a retained record can
            // always be matched on rebind/retirement. Only a card without DSN
            // capability uses the location-scoped path.
            let dsn = PciDsnState::classify(
                nv_rs_pci_dsn_capable(gpu.pci.as_ptr()) != 0,
                raw_dsn,
            );
            reserve_pcie_gen2_recovery_for_owner_bridge(
                gpu.gen2_owner_gen,
                gp100_bdf_key(id),
                dsn,
                gpu.boot.boot0,
                gpu.device,
                upstream_key,
                bridge_dsn,
                gen2_module_get,
                gen2_module_put,
            )
        }
    }
    /// Whether probe left a waiting Gen2 recovery record at this PCI address whose card
    /// identity could not be verified (stored DSN present, incoming DSN unreadable).
    pub(crate) fn pcie_gen2_unresolved(&self) -> bool {
        unsafe {
            (*self.registers.gpu.raw.as_ptr())
                .pcie_gen2_unresolved
                .get()
        }
    }
    /// Re-verifies the identity of a waiting Gen2 recovery record that could not be
    /// matched at probe (stored DSN present, incoming DSN unreadable). Reads the DSN and
    /// the upstream bridge key again; returns true when the instance may continue (the
    /// record was adopted, or no longer waits for this card) and false while the record
    /// stays unresolved, in which case the caller must fail the open closed. The snapshot
    /// is never applied to an unverified device.
    pub(crate) fn retry_pcie_gen2_identity(&mut self) -> bool {
        // SAFETY: the locked register guard pins this instance's live `KernelGpu` storage;
        // the PCI helpers only read the DSN and bridge identity.
        unsafe {
            let raw = self.registers.gpu.raw.as_ptr();
            if !(*raw).pcie_gen2_unresolved.get() {
                return true;
            }
            let Some(id) = (*raw).pci_identity else {
                return false;
            };
            let pci = (*raw).pci.as_ptr();
            let raw_dsn = nv_rs_pci_dsn(pci);
            let dsn = PciDsnState::classify(nv_rs_pci_dsn_capable(pci) != 0, raw_dsn);
            if let PciDsnState::Readable(value) = dsn {
                (*raw).pci_dsn = value;
            }
            let upstream_key = nv_rs_pci_upstream_bridge_key(pci);
            match adopt_retained_pcie_gen2_with_dsn(
                (*raw).gen2_owner_gen,
                gp100_bdf_key(id),
                dsn,
                (*raw).boot.boot0,
                (*raw).device,
                upstream_key,
            ) {
                Gen2Adopt::Adopted(retained) => {
                    (*raw).pcie_gen2_retained.set(Some(retained));
                    (*raw).pcie_gen2_unresolved.set(false);
                    true
                }
                Gen2Adopt::None => {
                    (*raw).pcie_gen2_unresolved.set(false);
                    true
                }
                Gen2Adopt::Unresolved => false,
            }
        }
    }
    pub(crate) fn store_pcie_gen2_recovery(
        &mut self,
        retained: nv_rs_core::gpu::pcie_bif::PcieGen2Retained,
    ) -> bool {
        unsafe {
            let gpu = &*self.registers.gpu.raw.as_ptr();
            // Where the snapshot lives was decided by `reserve_pcie_gen2_recovery` before
            // any hardware write (a table slot and module pin for a DSN-identified card,
            // instance-local only otherwise). Read the reservation state, not the DSN,
            // so a late live DSN read cannot require a slot that was never reserved.
            if reserved_pcie_gen2_recovery_for_owner(gpu.gen2_owner_gen)
                && !store_pcie_gen2_recovery_for_owner(gpu.gen2_owner_gen, &retained)
            {
                return false;
            }
            gpu.pcie_gen2_retained.set(Some(retained));
            true
        }
    }
    /// Releases an unused reservation (no snapshot stored yet) and its module pin.
    pub(crate) fn cancel_pcie_gen2_recovery(&mut self) {
        unsafe {
            let gpu = &*self.registers.gpu.raw.as_ptr();
            let _ = release_pcie_gen2_recovery_for_owner(
                gpu.gen2_owner_gen,
                gen2_module_put,
            );
        }
    }
    pub(crate) fn clear_pcie_gen2_retained(&mut self) {
        unsafe {
            let gpu = &*self.registers.gpu.raw.as_ptr();
            gpu.pcie_gen2_retained.set(None);
            let _ = release_pcie_gen2_recovery_for_owner(
                gpu.gen2_owner_gen,
                gen2_module_put,
            );
        }
    }
    /// Retires a waiting, module-pinned Gen2 recovery record of this card's verified
    /// DSN captured at another PCI address once the card's own state proves the
    /// recovery obligation is already gone: the BAR0 declaration registers read back
    /// exactly as the pre-latch backup, the endpoint target equals the recorded one,
    /// the bridge (for a record that captured one) is the same DSN-verified bridge
    /// still reading its recorded target, and the link is settled at the original
    /// speed. A changed PCI address alone is never treated as restoration.
    ///
    /// Returns a [`Gen2RetireVerdict`]:
    /// - `CardUnrestored`: a record of this card exists but the card still reads back
    ///   as latched (or its targets could not be read) — the caller must fail bring-up
    ///   closed and the record keeps its pin;
    /// - `Retire`: the record was retired and its pin released (card-side readback
    ///   plus bridge target verified, possibly after the saved port target was written
    ///   back through the restore helper and confirmed by readback when the current
    ///   bridge is the captured one);
    /// - `BridgeUnverifiable`: the card side verified restored but the captured port
    ///   target is not confirmed — the port obligation and its pin are kept (on the
    ///   same bridge the record stays waiting; on a different bridge it is handed off
    ///   to the bridge-obligation table so the card record may be released). Bring-up
    ///   may continue (the card's own state is verified) while note 9 reports it.
    ///
    /// Independent of `pcie_gen2_unlock`.
    pub(crate) fn retire_pcie_gen2_recovery_if_gone(&mut self) -> Gen2RetireVerdict {
        use nv_rs_core::gpu::pcie_bif::gen2_declaration_is_restored;
        // SAFETY: the locked register guard pins this instance's live `KernelGpu`
        // storage; the PCI helpers only read the DSN, bridge identity and targets.
        unsafe {
            let raw = self.registers.gpu.raw.as_ptr();
            let Some(id) = (*raw).pci_identity else {
                return Gen2RetireVerdict::NotOurs;
            };
            let pci = self.pci_token();
            let raw_dsn = if (*raw).pci_dsn != 0 {
                (*raw).pci_dsn
            } else {
                nv_rs_pci_dsn(pci)
            };
            let dsn = PciDsnState::classify(nv_rs_pci_dsn_capable(pci) != 0, raw_dsn);
            if dsn == PciDsnState::Unreadable
                && unreadable_dsn_may_match_waiting_gen2((*raw).boot.boot0, (*raw).device)
            {
                // A moved card's stored DSN cannot be compared while its own DSN
                // read fails; block bring-up until identity is verified instead of
                // continuing with the card-side restore unconfirmed.
                return Gen2RetireVerdict::CardUnrestored;
            }
            let Some(candidate) = waiting_gen2_at_other_address(
                gp100_bdf_key(id),
                dsn.value(),
                (*raw).boot.boot0,
                (*raw).device,
            ) else {
                return Gen2RetireVerdict::NotOurs;
            };
            let (mut gpu_tls, mut upstream_tls) = (0u32, 0u32);
            if nv_rs_pci_link_get_target_gen(pci, &mut gpu_tls, &mut upstream_tls) != 0 {
                // A record of this card exists and the targets could not be read:
                // do not let bring-up continue on an unverified state.
                return Gen2RetireVerdict::CardUnrestored;
            }
            let same_bridge = nv_rs_pci_upstream_bridge_key(pci) == candidate.upstream_key;
            let readback_restored =
                gen2_declaration_is_restored(self, &candidate.backup, candidate.orig_speed);
            let verdict = verify_gen2_retirement(
                &candidate,
                gpu_tls,
                upstream_tls,
                same_bridge,
                readback_restored,
            );
            match verdict {
                Gen2RetireVerdict::Retire => {
                    if retire_waiting_gen2_slot(&candidate, gen2_module_put) {
                        Gen2RetireVerdict::Retire
                    } else {
                        Gen2RetireVerdict::NotOurs
                    }
                }
                Gen2RetireVerdict::BridgeUnverifiable => {
                    // The card side is verified restored; the captured port target is
                    // not. Keep the record (and its pin) until the port target is
                    // confirmed restored — never drop the obligation silently.
                    if same_bridge {
                        // The captured bridge is reachable: write the saved target back
                        // (endpoint target passes as its already-verified value), retrain
                        // and confirm both targets by readback.
                        if gpu_tls == candidate.gpu_tls
                            && candidate.upstream_tls != 0
                            && nv_rs_pci_link_restore_target_and_retrain(
                                pci,
                                candidate.gpu_tls,
                                candidate.upstream_tls,
                            ) == 0
                        {
                            let (mut gpu_now, mut upstream_now) = (0u32, 0u32);
                            if nv_rs_pci_link_get_target_gen(
                                pci,
                                &mut gpu_now,
                                &mut upstream_now,
                            ) == 0
                                && gpu_now == candidate.gpu_tls
                                && upstream_now == candidate.upstream_tls
                            {
                                // Bounded settlement check after the retrain: the record
                                // and its pin are only released once the link settled at
                                // the captured pre-latch speed with training clear.
                                if !wait_gen2_link_settled_io(self, candidate.orig_speed) {
                                    return Gen2RetireVerdict::BridgeUnverifiable;
                                }
                                // SAFETY: `pci` is the lease's live PCI token; the note
                                // helper only logs a dword.
                                nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 5);
                                return if retire_waiting_gen2_slot(
                                    &candidate,
                                    gen2_module_put,
                                ) {
                                    Gen2RetireVerdict::Retire
                                } else {
                                    Gen2RetireVerdict::NotOurs
                                };
                            }
                        }
                        Gen2RetireVerdict::BridgeUnverifiable
                    } else {
                        // The captured bridge is not reachable from this card: hand the
                        // port obligation off to the bridge table (it keeps the pin),
                        // and only then release the card record. If the table is full or
                        // the bridge key unverified, the whole record stays waiting.
                        handoff_waiting_gen2_bridge(&candidate, gen2_module_put);
                        Gen2RetireVerdict::BridgeUnverifiable
                    }
                }
                other => other,
            }
        }
    }
    /// Discharges outstanding port-side Gen2 recovery obligations for this GPU's
    /// upstream bridge — both a handed-off bridge obligation and the not-yet-confirmed
    /// bridge side of any waiting card record on that bridge: the saved port target is
    /// written back through the restore helper with the endpoint target passed as its
    /// current value, confirmed by `LnkCtl2` readback AND a bounded post-retrain
    /// settlement check at no higher than the lower of the endpoint and restored
    /// bridge targets; only then is the obligation/pin released or the waiting record's
    /// bridge side recorded as completed. This runs in the common pre-dispatch open
    /// path, so a successor GPU behind an altered port cannot start ahead of the
    /// restore even when `pcie_gen2_unlock` is disabled.
    ///
    /// Returns [`Gen2BridgeObligationState`]: `NothingPending` lets startup continue
    /// untouched; `Restored` means an obligation was completed (note 5); `Failed`
    /// means an obligation exists for this bridge but could not be confirmed (or its
    /// stored DSN-verified identity cannot be matched because the current bridge DSN
    /// read failed) — the obligation and its pin stay and the caller must fail startup
    /// closed.
    pub(crate) fn restore_pcie_gen2_bridge_obligation(&mut self) -> Gen2BridgeObligationState {
        // SAFETY: the locked register guard pins this instance's live `KernelGpu`
        // storage; the PCI helpers only read/write the validated LnkCtl2 words.
        unsafe {
            let pci = self.pci_token();
            let bridge_key = nv_rs_pci_upstream_bridge_key(pci);
            let bridge_locator = nv_rs_pci_upstream_bridge_locator(pci);
            let bridge_dsn = nv_rs_pci_upstream_bridge_dsn(pci);
            let (table, waiting) =
                pending_gen2_bridge_obligations(bridge_key, bridge_locator, bridge_dsn);
            let mut table_generation = 0u64;
            let saved_tls = match (table, waiting) {
                (Gen2BridgeLookup::None, WaitingBridgeLookup::None) => {
                    return Gen2BridgeObligationState::NothingPending;
                }
                (Gen2BridgeLookup::Unverified, _)
                | (_, WaitingBridgeLookup::Unverified | WaitingBridgeLookup::Ambiguous) => {
                    return Gen2BridgeObligationState::Failed;
                }
                (
                    Gen2BridgeLookup::Pending {
                        upstream_tls,
                        generation,
                        ..
                    },
                    WaitingBridgeLookup::None,
                ) => {
                    table_generation = generation;
                    upstream_tls
                }
                (Gen2BridgeLookup::None, WaitingBridgeLookup::Pending(candidate)) => {
                    candidate.upstream_tls
                }
                (
                    Gen2BridgeLookup::Pending {
                        upstream_tls,
                        orig_speed,
                        generation,
                    },
                    WaitingBridgeLookup::Pending(candidate),
                ) => {
                    if upstream_tls != candidate.upstream_tls
                        || orig_speed != candidate.orig_speed
                    {
                        // Two pending port obligations on one bridge disagree: never
                        // guess which captured target to write.
                        return Gen2BridgeObligationState::Failed;
                    }
                    table_generation = generation;
                    upstream_tls
                }
            };
            let (mut gpu_tls, mut upstream_tls) = (0u32, 0u32);
            if nv_rs_pci_link_get_target_gen(pci, &mut gpu_tls, &mut upstream_tls) != 0
                || !(1..=5).contains(&gpu_tls)
            {
                return Gen2BridgeObligationState::Failed;
            }
            if upstream_tls != saved_tls {
                // Endpoint target passes as its current value; only the port target
                // changes, then both links retrain and the readback confirms.
                if nv_rs_pci_link_restore_target_and_retrain(pci, gpu_tls, saved_tls) != 0 {
                    return Gen2BridgeObligationState::Failed;
                }
                let (mut gpu_now, mut upstream_now) = (0u32, 0u32);
                if nv_rs_pci_link_get_target_gen(pci, &mut gpu_now, &mut upstream_now) != 0
                    || gpu_now != gpu_tls
                    || upstream_now != saved_tls
                {
                    return Gen2BridgeObligationState::Failed;
                }
            }
            // The targets read as saved; the retrain still needs a bounded settlement
            // check before the obligation (and its pin) may be released. A link that
            // trained may settle at any legitimate speed up to the lower of the current
            // endpoint target and the restored bridge target (not at a predecessor's
            // recorded speed). If the link is not yet settled, one restore-helper
            // retrain is attempted first.
            let max_settled = gpu_tls.min(saved_tls);
            if !wait_gen2_link_settled_io_at_most(self, max_settled) {
                if nv_rs_pci_link_restore_target_and_retrain(pci, gpu_tls, saved_tls) != 0
                    || !wait_gen2_link_settled_io_at_most(self, max_settled)
                {
                    return Gen2BridgeObligationState::Failed;
                }
            }
            let mut restored = false;
            if table_generation != 0 {
                restored |= complete_gen2_bridge_obligation(
                    bridge_key,
                    table_generation,
                    gen2_module_put,
                );
            }
            if let WaitingBridgeLookup::Pending(candidate) = waiting {
                if !mark_waiting_gen2_bridge_restored(&candidate, gen2_module_put) {
                    return Gen2BridgeObligationState::Failed;
                }
                restored = true;
            }
            // A newer obligation recorded on this bridge after the snapshot (for
            // example, another GPU completed G1 and a later removal recorded G2)
            // must fail the gate closed rather than report NothingPending.
            let remaining = {
                let guard = Gen2RetentionGuard::lock();
                bridge_has_pending_gen2_recovery_locked(&guard, bridge_key)
            };
            let state = bridge_obligation_gate_state(restored, remaining);
            if state == Gen2BridgeObligationState::Restored {
                // Confirmation is only emitted after recovery actually completed
                // (targets read back restored and the link settled at the saved speed)
                // and no obligation remains for this bridge.
                // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
                nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 5);
            }
            state
        }
    }
    pub(crate) fn probe_inputs(&self) -> Result<(PciIdentity, BootRegisters), i32> {
        Ok((
            self.registers.gpu.pci_identity()?,
            self.registers.gpu.boot()?,
        ))
    }
    pub fn read(&mut self, offset: u32) -> Result<u32, i32> {
        self.registers.read(offset)
    }
    pub fn write(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.registers.write(offset, value)
    }
}
impl Drop for LockedGpuRegisters {
    fn drop(&mut self) {
        // Rust drops registers afterwards: release the embedded C mutex before
        // the final GPU lease can destroy its containing owner/storage.
        unsafe { (self.unlock)(self.owner) }
    }
}
impl nv_rs_core::gpu::registers::RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        self.read(offset).map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        self.write(offset, value)
            .map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
}

/// Owns GPU storage, the transitive PCI lease and module code through every
/// process-context MMIO call. No raw PCI pointer or escaping LinuxPci lease is
/// exposed. Non-Send/non-Sync, like its GpuLease. Same final module-context
/// contract as GpuLease applies to Drop. HAL/RMW serialization stays required.
pub struct GpuRegisters {
    gpu: GpuLease,
}
impl GpuRegisters {
    pub fn read(&mut self, offset: u32) -> Result<u32, i32> {
        if self.gpu.removed() {
            return Err(-19);
        }
        let pci = unsafe { (*self.gpu.raw.as_ptr()).pci.as_ptr() };
        let mut value = 0;
        let status = unsafe { nv_rs_pci_read32(pci, u64::from(offset), &mut value) };
        if status == 0 {
            Ok(value)
        } else {
            Err(status)
        }
    }
    pub fn write(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        if self.gpu.removed() {
            return Err(-19);
        }
        let pci = unsafe { (*self.gpu.raw.as_ptr()).pci.as_ptr() };
        match unsafe { nv_rs_pci_write32(pci, u64::from(offset), value) } {
            0 => Ok(()),
            error => Err(error),
        }
    }
}
impl nv_rs_core::gpu::registers::RegisterIo for GpuRegisters {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        self.read(offset).map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        self.write(offset, value)
            .map_err(|_| nv_rs_abi::NvStatus(0xffff))
    }
}
impl Drop for GpuLease {
    fn drop(&mut self) {
        unsafe {
            release(self.raw.as_ptr());
            if self.pinned_module {
                nv_rs_gpu_module_put();
            }
        }
    }
}
/// Caller consumes exactly one live reference and makes no further storage access.
unsafe fn release(storage: *mut KernelGpu) {
    unsafe {
        let previous = (&*ptr::addr_of!((*storage).lifetime)).fetch_sub(1, Ordering::AcqRel);
        if previous & REFERENCES == 1 && previous & REMOVED != 0 {
            finish_removed(storage);
        }
    }
}
unsafe fn finish_removed(storage: *mut KernelGpu) {
    unsafe {
        if (&*ptr::addr_of!((*storage).lifetime))
            .compare_exchange(
                REMOVED,
                REMOVED | CLOSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        // No live lease or driver reference exists now. Only here may &mut form.
        let result = (&mut *storage).close_resources();
        let cleanup = (*storage).cleanup;
        if result.is_ok() {
            ptr::drop_in_place(storage);
            if let Some(c) = cleanup {
                (c.destroy)(c.owner);
            }
        } else {
            // Transfer a reference to the cleanup worker before scheduling it.
            (&*ptr::addr_of!((*storage).lifetime)).store(REMOVED | 1, Ordering::Release);
            if let Some(c) = cleanup {
                (c.retry)(c.owner);
            }
        }
    }
}
impl KernelGpu {
    /// # Safety
    /// pci is an owning Linux nv_rs_pci lease for the device described by info.
    /// The caller serializes probe/remove and has not enabled engine DMA/IRQs.
    pub unsafe fn prepare(pci: *mut c_void, info: ProbeInfo) -> Result<Self, i32> {
        unsafe {
            if pci.is_null()
                || info.vendor != 0x10de
                || hardware::product(info.device, info.subvendor, info.subdevice).is_none()
            {
                return Err(-19);
            }
            if info.boot0 & info.boot42 == u32::MAX {
                return Err(-19);
            }
            let architecture = (info.boot42 >> 24) & 63;
            let implementation = (info.boot42 >> 20) & 15;
            let soc = hardware::soc_key(info.boot0);
            // Tuple admission does not establish a live HAL factory or hardware
            // state. Never fabricate factory slots/readiness from this match.
            if !hardware::CHIPS.iter().any(|t| {
                if t.soc == 0 {
                    info.boot42 != 0
                        && t.architecture != 0
                        && t.architecture == architecture
                        && t.implementation == implementation
                } else {
                    t.soc == soc
                }
            }) {
                return Err(-95);
            }
            // Original PCI probe begins with a conservative 32-bit DMA mask. A
            // verified chip/platform capability must widen it before wider use.
            let dma = LinuxDma::from_owned_pci(pci, 32).map_err(|e| e.0)?;
            Ok(Self {
                lifetime: AtomicU32::new(1),
                pm: PmState::new(),
                cleanup: None,
                pci: NonNull::new_unchecked(pci),
                dma: Some(dma),
                retained_devinit_dma: Cell::new(None),
                devinit_progress: Cell::new(DevinitProgress::Fresh),
                boot: BootRegisters {
                    boot0: info.boot0,
                    boot1: info.boot1,
                    boot42: info.boot42,
                },
                device: info.device,
                architecture,
                implementation,
                pci_identity: None,
                pci_dsn: 0,
                gen2_owner_gen: NEXT_GEN2_OWNER_GEN.fetch_add(1, Ordering::Relaxed),
                software: UnsafeCell::new(None),
                gp100_hbm_baseline: AtomicU32::new(0),
                pcie_gen2_retained: Cell::new(None),
                pcie_gen2_unresolved: Cell::new(false),
            })
        }
    }
    pub fn close(&mut self) -> Result<(), i32> {
        // For ordinary exclusively-owned Rust values only. Pinned C storage
        // uses nv_rs_gpu_close, which checks references BEFORE forming &mut.
        if self.cleanup.is_some() {
            return Err(-16);
        }
        claim_base_close(&self.lifetime)?;
        let result = self.close_resources();
        if result.is_err() {
            self.lifetime.store(1, Ordering::Release);
        }
        result
    }
    fn close_resources(&mut self) -> Result<(), i32> {
        let pending_hbm = self.gp100_hbm_baseline.load(Ordering::Acquire);
        if pending_hbm != 0 {
            let dsn = unsafe { nv_rs_pci_dsn(self.pci.as_ptr()) };
            let retained = match self.pci_identity {
                Some(id) => retain_gp100_baseline_for_identity(id, dsn, self.boot.boot0, pending_hbm),
                None => false,
            };
            if !retained {
                // Never free the only copy of an unrestored stock coefficient if retention failed.
                return Err(-5);
            }
        }
        if let Some(retained) = self.pcie_gen2_retained.get() {
            let owner = self.gen2_owner_gen;
            if reserved_pcie_gen2_recovery_for_owner(owner) {
                // Hand the reserved slot off to the waiting state (module pin stays held)
                // so a later probe can adopt it; never drop the only recovery copy.
                let handed = store_pcie_gen2_recovery_for_owner(owner, &retained)
                    && handoff_pcie_gen2_recovery_for_owner(owner, gen2_module_put);
                if !handed {
                    return Err(-5);
                }
            } else {
                // Defensive legacy state: a pending snapshot without a reserved slot
                // cannot be handed off; keep the live storage alive instead of
                // discarding the only recovery baseline while restoration is pending.
                return Err(-5);
            }
            self.pcie_gen2_retained.set(None);
        }
        if let Some(owner) = self.software.get_mut().as_ref() {
            unsafe { (owner.operations.close_children)(owner.allocation)? };
        }
        self.close_dma()?;
        if let Some(owner) = self.software.get_mut().as_ref() {
            unsafe { (owner.operations.finish)(owner.allocation)? };
            *self.software.get_mut() = None;
        }
        Ok(())
    }
    fn close_dma(&mut self) -> Result<(), i32> {
        if let Some(dma) = self.retained_devinit_dma.get_mut().as_mut() {
            let status = unsafe { nv_rs_pci_drain_removed_dma(self.pci.as_ptr()) };
            if status != 0 {
                return Err(status);
            }
            unsafe { dma.force_close() }.map_err(|error| error.0)?;
            self.retained_devinit_dma.set(None);
        }
        let Some(dma) = self.dma.take() else {
            return Ok(());
        };
        match dma.close() {
            Ok(()) => Ok(()),
            Err(failure) => {
                self.dma = Some(failure.backend);
                Err(failure.error.0)
            }
        }
    }
    pub const fn hardware_ready(&self) -> bool {
        false
    }
    pub const fn boot(&self) -> BootRegisters {
        self.boot
    }
    pub const fn device(&self) -> u16 {
        self.device
    }
    pub const fn architecture(&self) -> (u32, u32) {
        (self.architecture, self.implementation)
    }
    /// Writes `self` field-by-field into uninitialized `storage` so LLVM never
    /// synthesizes a bulk `memcpy` call (forbidden by the kernel module gate).
    unsafe fn write_into(self, storage: *mut Self) {
        unsafe {
            ptr::write(ptr::addr_of_mut!((*storage).lifetime), self.lifetime);
            ptr::write(ptr::addr_of_mut!((*storage).pm), self.pm);
            ptr::write(ptr::addr_of_mut!((*storage).cleanup), self.cleanup);
            ptr::write(ptr::addr_of_mut!((*storage).pci), self.pci);
            ptr::write(ptr::addr_of_mut!((*storage).dma), self.dma);
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_devinit_dma),
                self.retained_devinit_dma,
            );
            ptr::write(ptr::addr_of_mut!((*storage).devinit_progress), self.devinit_progress);
            ptr::write(ptr::addr_of_mut!((*storage).boot), self.boot);
            ptr::write(ptr::addr_of_mut!((*storage).device), self.device);
            ptr::write(
                ptr::addr_of_mut!((*storage).architecture),
                self.architecture,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).implementation),
                self.implementation,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).pci_identity),
                self.pci_identity,
            );
            ptr::write(ptr::addr_of_mut!((*storage).pci_dsn), self.pci_dsn);
            ptr::write(
                ptr::addr_of_mut!((*storage).gen2_owner_gen),
                self.gen2_owner_gen,
            );
            ptr::write(ptr::addr_of_mut!((*storage).software), self.software);
            ptr::write(
                ptr::addr_of_mut!((*storage).gp100_hbm_baseline),
                self.gp100_hbm_baseline,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).pcie_gen2_retained),
                self.pcie_gen2_retained,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).pcie_gen2_unresolved),
                self.pcie_gen2_unresolved,
            );
        }
    }
}

/// # Safety
/// The C probe exclusively owns valid initialized storage, before publishing
/// any registry entry or exposing a lease. Facts come from its retained PCI
/// device. No lookup or other reference to storage may race this initialization.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_set_probe_identity(
    storage: *mut KernelGpu,
    domain: u32,
    bus: u32,
    slot: u32,
    function: u32,
    flags: u32,
) -> i32 {
    unsafe {
        if !valid(storage) || bus > 255 || slot > 31 || function > 7 || flags & !1 != 0 {
            return -22;
        }
        if (*storage).lifetime.load(Ordering::Acquire) != 1 {
            return -16;
        }
        if (*storage).pci_identity.is_some() {
            return -17;
        }
        let id = PciIdentity {
            domain,
            bus: bus as u8,
            slot: slot as u8,
            function: function as u8,
            is_virtfn: flags & 1 != 0,
        };
        (*storage).pci_identity = Some(id);
        let raw_dsn = nv_rs_pci_dsn((*storage).pci.as_ptr());
        // Classify the endpoint DSN capability and checked read separately so a card
        // without DSN capability (P106-090) stays on the no-DSN path while a DSN-capable
        // card whose read failed fails closed before any hardware mutation.
        let dsn = PciDsnState::classify(nv_rs_pci_dsn_capable((*storage).pci.as_ptr()) != 0, raw_dsn);
        (*storage).pci_dsn = dsn.value();
        let boot0 = (*storage).boot.boot0;
        let device = (*storage).device;
        let upstream_key = nv_rs_pci_upstream_bridge_key((*storage).pci.as_ptr());
        match adopt_retained_pcie_gen2_with_dsn(
            (*storage).gen2_owner_gen,
            gp100_bdf_key(id),
            dsn,
            boot0,
            device,
            upstream_key,
        ) {
            Gen2Adopt::Adopted(retained) => {
                (*storage).pcie_gen2_retained.set(Some(retained));
            }
            Gen2Adopt::Unresolved => {
                // A waiting record exists at this PCI address but its identity cannot be
                // verified yet; the next open re-verifies and fails closed meanwhile.
                (*storage).pcie_gen2_unresolved.set(true);
            }
            Gen2Adopt::None => {}
        }
        let retained = load_retained_gp100_baseline_verified(id, dsn.value(), boot0);
        if retained != 0 {
            let _ = (&*ptr::addr_of!((*storage).gp100_hbm_baseline)).compare_exchange(
                0,
                retained,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        0
    }
}
fn claim_base_close(counter: &AtomicU32) -> Result<(), i32> {
    counter
        .compare_exchange(1, CLOSED, Ordering::AcqRel, Ordering::Acquire)
        .map(|_| ())
        .map_err(|state| if state & CLOSED != 0 { -22 } else { -16 })
}
fn valid<T>(p: *const T) -> bool {
    !p.is_null() && (p as usize).is_multiple_of(mem::align_of::<T>())
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_state_size() -> usize {
    mem::size_of::<KernelGpu>()
}
#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gpu_state_align() -> usize {
    mem::align_of::<KernelGpu>()
}
/// # Safety
/// Pointers refer to correctly sized kernel allocations; storage is uninitialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_prepare(
    pci: *mut c_void,
    info: *const ProbeInfo,
    storage: *mut KernelGpu,
) -> i32 {
    unsafe {
        if !valid(info) || !valid(storage) {
            return -22;
        }
        match KernelGpu::prepare(pci, ptr::read(info)) {
            Ok(gpu) => {
                gpu.write_into(storage);
                0
            }
            Err(error) => error,
        }
    }
}
/// # Safety
/// Same storage/PCI contract as prepare; owner callbacks remain live until the
/// final GPU reference is destroyed, and destroy frees this pinned storage.
/// Optional lock/unlock are supplied as a pair. A nonzero lock result must not
/// retain its mutex; success must remain locked until the matching unlock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_prepare_owned(
    pci: *mut c_void,
    info: *const ProbeInfo,
    storage: *mut KernelGpu,
    owner: *mut c_void,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    retry: Option<unsafe extern "C" fn(*mut c_void)>,
    lock: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
) -> i32 {
    unsafe {
        if !valid(info) || !valid(storage) || owner.is_null() {
            return -22;
        }
        let (Some(destroy), Some(retry)) = (destroy, retry) else {
            return -22;
        };
        let operation = match (lock, unlock) {
            (Some(lock), Some(unlock)) => Some(Operation { lock, unlock }),
            (None, None) => None,
            _ => return -22,
        };
        match KernelGpu::prepare(pci, ptr::read(info)) {
            Ok(mut gpu) => {
                gpu.cleanup = Some(Cleanup {
                    owner,
                    destroy,
                    retry,
                    operation,
                });
                gpu.write_into(storage);
                0
            }
            Err(error) => error,
        }
    }
}
/// # Safety
/// Storage is live through a base reference or lease; caller serializes legacy
/// base close with first lookup. Managed owner storage always returns Busy and
/// must use owner_remove/final-reference cleanup. Unmanaged quiescent storage
/// may be destroyed on success. No &mut is formed on the Busy path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_close(storage: *mut KernelGpu) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        if (*storage).cleanup.is_some() {
            return -16;
        }
        if let Err(e) = claim_base_close(&*ptr::addr_of!((*storage).lifetime)) {
            return e;
        }
        match (&mut *storage).close_resources() {
            Ok(()) => {
                ptr::drop_in_place(storage);
                0
            }
            Err(e) => {
                (&*ptr::addr_of!((*storage).lifetime)).store(1, Ordering::Release);
                e
            }
        }
    }
}
/// # Safety
/// Called only during exclusive probe setup before publishing storage/leases.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_set_cleanup(
    storage: *mut KernelGpu,
    owner: *mut c_void,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    retry: Option<unsafe extern "C" fn(*mut c_void)>,
) -> i32 {
    unsafe {
        if !valid(storage) || owner.is_null() {
            return -22;
        }
        let (Some(destroy), Some(retry)) = (destroy, retry) else {
            return -22;
        };
        if (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire) != 1 {
            return -16;
        }
        if (*storage).cleanup.is_some() {
            return -16;
        }
        ptr::write(
            ptr::addr_of_mut!((*storage).cleanup),
            Some(Cleanup {
                owner,
                destroy,
                retry,
                operation: None,
            }),
        );
        0
    }
}
/// # Safety
/// Driver still owns its base reference. Blocks new acquisitions/readiness.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_mark_removed(storage: *mut KernelGpu) {
    unsafe {
        (&*ptr::addr_of!((*storage).lifetime)).fetch_or(REMOVED, Ordering::AcqRel);
    }
}
/// # Safety
/// PCI/IRQ access has been quiesced/marked removed. Consume the driver base
/// reference exactly once, as the caller's LAST access to its cleanup context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_release_driver(storage: *mut KernelGpu) {
    unsafe {
        nv_rs_gpu_mark_removed(storage);
        release(storage);
    }
}
/// # Safety
/// Called by the serialized cleanup worker holding the retained retry reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_cleanup(storage: *mut KernelGpu) {
    unsafe {
        release(storage);
    }
}

struct DirectPciRegIo(*mut c_void);

impl nv_rs_core::gpu::registers::RegisterIo for DirectPciRegIo {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        let mut value = 0u32;
        if unsafe { nv_rs_pci_read32(self.0, u64::from(offset), &mut value) } != 0 {
            return Err(nv_rs_abi::NvStatus(0x40));
        }
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), nv_rs_abi::NvStatus> {
        if unsafe { nv_rs_pci_write32(self.0, u64::from(offset), value) } != 0 {
            return Err(nv_rs_abi::NvStatus(0x40));
        }
        Ok(())
    }
}

struct RetainedGp100Baseline {
    bdf_key: AtomicU64,
    dsn: AtomicU64,
    boot0: AtomicU32,
    baseline: AtomicU32,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_RETAINED_GP100: RetainedGp100Baseline = RetainedGp100Baseline {
    bdf_key: AtomicU64::new(0),
    dsn: AtomicU64::new(0),
    boot0: AtomicU32::new(0),
    baseline: AtomicU32::new(0),
};

/// Module-lifetime table (32 slots, matching the C runtime owner table) preserving unrestored
/// GP100 stock HBMPLL baselines across PCI removal/re-probe. Recovery on re-probe requires a
/// verified non-zero PCIe Device Serial Number (DSN) and matching `PMC_BOOT_0` so a replacement
/// card at the same PCI BDF can never inherit another card's HBM coefficient.
static RETAINED_GP100_BASELINES: [RetainedGp100Baseline; 32] = [EMPTY_RETAINED_GP100; 32];

const fn gp100_bdf_key(id: PciIdentity) -> u64 {
    (1u64 << 63)
        | ((id.domain as u64) << 16)
        | ((id.bus as u64) << 8)
        | ((id.slot as u64) << 3)
        | (id.function as u64)
}

fn reserve_gp100_baseline_slot(id: PciIdentity, dsn: u64, boot0: u32) -> bool {
    let key = gp100_bdf_key(id);
    for slot in RETAINED_GP100_BASELINES.iter() {
        if slot.bdf_key.load(Ordering::Acquire) == key {
            slot.dsn.store(dsn, Ordering::Release);
            slot.boot0.store(boot0, Ordering::Release);
            return true;
        }
    }
    for slot in RETAINED_GP100_BASELINES.iter() {
        if slot
            .bdf_key
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            slot.dsn.store(dsn, Ordering::Release);
            slot.boot0.store(boot0, Ordering::Release);
            slot.baseline.store(0, Ordering::Release);
            return true;
        }
    }
    false
}

fn retain_gp100_baseline_for_identity(id: PciIdentity, dsn: u64, boot0: u32, baseline: u32) -> bool {
    if baseline == 0 {
        return true;
    }
    let key = gp100_bdf_key(id);
    for slot in RETAINED_GP100_BASELINES.iter() {
        if slot.bdf_key.load(Ordering::Acquire) == key {
            slot.dsn.store(dsn, Ordering::Release);
            slot.boot0.store(boot0, Ordering::Release);
            let _ = slot
                .baseline
                .compare_exchange(0, baseline, Ordering::AcqRel, Ordering::Acquire);
            return true;
        }
    }
    for slot in RETAINED_GP100_BASELINES.iter() {
        if slot
            .bdf_key
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            slot.dsn.store(dsn, Ordering::Release);
            slot.boot0.store(boot0, Ordering::Release);
            slot.baseline.store(baseline, Ordering::Release);
            return true;
        }
    }
    false
}

/// Imports a retained GP100 baseline ONLY when the newly probed device presents a non-zero
/// PCIe Device Serial Number (DSN) matching the retained record and the same `PMC_BOOT_0`.
/// If the driver cannot establish that the card is the same physical device (absent or
/// mismatched DSN, or different silicon), the stale record is rejected and never applied to
/// a replacement GPU.
fn load_retained_gp100_baseline_verified(id: PciIdentity, dsn: u64, boot0: u32) -> u32 {
    let key = gp100_bdf_key(id);
    for slot in RETAINED_GP100_BASELINES.iter() {
        if slot.bdf_key.load(Ordering::Acquire) == key {
            let stored_dsn = slot.dsn.load(Ordering::Acquire);
            let stored_boot0 = slot.boot0.load(Ordering::Acquire);
            if dsn != 0 && stored_dsn == dsn && stored_boot0 == boot0 {
                return slot.baseline.load(Ordering::Acquire);
            }
            // Cannot verify this card is the same physical device (different card or no DSN):
            // reject and retire the stale BDF record so it is never written to a replacement card.
            slot.baseline.store(0, Ordering::Release);
            slot.dsn.store(0, Ordering::Release);
            slot.boot0.store(0, Ordering::Release);
            slot.bdf_key.store(0, Ordering::Release);
            return 0;
        }
    }
    0
}

fn clear_retained_gp100_baseline(id: PciIdentity) {
    let key = gp100_bdf_key(id);
    for slot in RETAINED_GP100_BASELINES.iter() {
        if slot.bdf_key.load(Ordering::Acquire) == key {
            slot.baseline.store(0, Ordering::Release);
            slot.dsn.store(0, Ordering::Release);
            slot.boot0.store(0, Ordering::Release);
            slot.bdf_key.store(0, Ordering::Release);
            return;
        }
    }
}

/// Retries restoring any retained GP100 HBMPLL stock baseline during device teardown
/// while the PCI operation mutex is held and BAR0 is still mapped.
/// Returns `0` when no restore was pending or restore succeeded, or `-5` (`-EIO`) when
/// restore failed (in which case the stock coefficient is persisted in `RETAINED_GP100_BASELINES`
/// so it outlives `KernelGpu` storage across removal/re-probe).
/// # Safety
/// `storage` is a live `KernelGpu` whose owner holds the serialized operation lock
/// before `nv_rs_pci_mark_removed` tears down register access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_gp100_hbm_restore(storage: *mut KernelGpu) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let baseline = (&*ptr::addr_of!((*storage).gp100_hbm_baseline)).load(Ordering::Acquire);
        if baseline == 0 {
            return 0;
        }
        let mut io = DirectPciRegIo((*storage).pci.as_ptr());
        if nv_rs_core::gpu::hbm_clock::restore_hbm_for_profile(
            &mut io,
            &nv_rs_core::gpu::hbm_clock::PROFILE_GP100,
            nv_rs_core::gpu::hbm_clock::HbmCoeff(baseline),
            |us| nv_rs_os_busy_us(us),
        ) {
            (&*ptr::addr_of!((*storage).gp100_hbm_baseline)).store(0, Ordering::Release);
            if let Some(id) = (*storage).pci_identity {
                clear_retained_gp100_baseline(id);
            }
            0
        } else {
            if let Some(id) = (*storage).pci_identity {
                let dsn = nv_rs_pci_dsn((*storage).pci.as_ptr());
                let _ = retain_gp100_baseline_for_identity(
                    id,
                    dsn,
                    (*storage).boot.boot0,
                    baseline,
                );
            }
            -5
        }
    }
}

/// Begin S3 (`action = 1`, Standby) or S4 (`action = 0`, Hibernate) suspend.
/// Returns `1` when caller must perform hardware/modeset suspend, `0` when
/// already suspended (nested refcount incremented), or negative errno.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_suspend_begin(
    storage: *mut KernelGpu,
    action: u32,
    runtime_was_active: bool,
    out_gpu_id: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let Some(pm_action) = PmAction::from_u32(action) else {
            return -22;
        };
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        if !out_gpu_id.is_null() {
            let gpu_id = (*storage).pci_identity.map_or(0, PciIdentity::gpu_id);
            ptr::write(out_gpu_id, gpu_id);
        }
        match (&*ptr::addr_of!((*storage).pm)).begin_suspend(pm_action, runtime_was_active) {
            Ok(SuspendDecision::Nested) => 0,
            Ok(SuspendDecision::Perform) => 1,
            Err(errno) => errno,
        }
    }
}

/// Roll back a failed suspend transition.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_suspend_rollback(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).rollback_suspend();
    }
}

/// Begin S3/S4 resume. Returns `1` when caller must restore PCI/hardware and
/// call `nv_rs_gpu_pm_resume_finish`, `0` for no-op / nested remaining, or `< 0`.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_begin(
    storage: *mut KernelGpu,
    out_flags: *mut u32,
    out_gpu_id: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        if !out_gpu_id.is_null() {
            let gpu_id = (*storage).pci_identity.map_or(0, PciIdentity::gpu_id);
            ptr::write(out_gpu_id, gpu_id);
        }
        match (&*ptr::addr_of!((*storage).pm)).begin_resume() {
            ResumeDecision::AlreadyRunning | ResumeDecision::NestedRemaining => {
                if !out_flags.is_null() {
                    ptr::write(out_flags, 0);
                }
                0
            }
            ResumeDecision::Perform {
                from_hibernate,
                restart_runtime,
            } => {
                if !out_flags.is_null() {
                    let mut flags = 0u32;
                    if from_hibernate {
                        flags |= PM_RESUME_FLAG_FROM_HIBERNATE;
                    }
                    if restart_runtime {
                        flags |= PM_RESUME_FLAG_RESTART_RUNTIME;
                    }
                    ptr::write(out_flags, flags);
                }
                1
            }
        }
    }
}

/// Complete S3/S4 resume after hardware & runtime engines are back online.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_finish(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).finish_resume();
    }
}

/// RTD3 dynamic runtime suspend (`nv_pmops_runtime_suspend` -> `rm_transition_dynamic_power`).
/// Returns `1` to perform D3hot transition, `0` for no-op, `-11` (`-EAGAIN`) if
/// active leases hold the GPU, or negative errno.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_suspend(
    storage: *mut KernelGpu,
    runtime_was_active: bool,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        let refs = state & REFERENCES;
        let pm = &*ptr::addr_of!((*storage).pm);
        let _ = pm.evaluate_rtd3_policy(0, refs);
        match pm.runtime_suspend(refs, runtime_was_active) {
            Ok(RuntimeSuspendDecision::Noop) => 0,
            Ok(RuntimeSuspendDecision::Perform) => 1,
            Err(errno) => errno,
        }
    }
}

/// RTD3 dynamic runtime resume (`nv_pmops_runtime_resume`).
/// Returns `1` when caller must restore D0 and restart runtime engines if
/// `out_flags & PM_RESUME_FLAG_RESTART_RUNTIME`, `0` for no-op, or `< 0`.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_resume(
    storage: *mut KernelGpu,
    out_flags: *mut u32,
) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        match (&*ptr::addr_of!((*storage).pm)).runtime_resume() {
            RuntimeResumeDecision::Noop => {
                if !out_flags.is_null() {
                    ptr::write(out_flags, 0);
                }
                0
            }
            RuntimeResumeDecision::Perform { restart_runtime } => {
                if !out_flags.is_null() {
                    let flags = if restart_runtime {
                        PM_RESUME_FLAG_RESTART_RUNTIME
                    } else {
                        0
                    };
                    ptr::write(out_flags, flags);
                }
                1
            }
        }
    }
}

/// Query whether the GPU is currently in system S3/S4 suspend.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_is_suspended(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        (&*ptr::addr_of!((*storage).pm)).is_suspended()
    }
}


/// Module-lifetime Gen2 recovery lock and owner generation. The lock serializes
/// reservation, adoption and handoff of the Gen2 recovery tables; it is taken in
/// process context under the GPU operation mutex.
static RETAINED_GEN2_LOCK: AtomicBool = AtomicBool::new(false);
static NEXT_GEN2_OWNER_GEN: AtomicU64 = AtomicU64::new(1);

struct Gen2RetentionGuard;
impl Gen2RetentionGuard {
    fn lock() -> Self {
        while RETAINED_GEN2_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
impl Drop for Gen2RetentionGuard {
    fn drop(&mut self) {
        RETAINED_GEN2_LOCK.store(false, Ordering::Release);
    }
}

fn gen2_module_get() -> bool {
    // SAFETY: balances the module reference taken for a Gen2 recovery slot/pin.
    unsafe { nv_rs_gpu_module_get() }
}

fn gen2_module_put() {
    // SAFETY: balances the module reference taken for a Gen2 recovery slot/pin.
    unsafe { nv_rs_gpu_module_put() }
}

const NOTE_LEGACY_PCIE_GEN2_UNLOCK: u32 = 0x4c47_0025;

/// Module-lifetime PCIe Gen2 declaration-latch snapshot retained across PCI removal and
/// module lifetime transitions, mirroring the GV100 recovery reservation pattern.
///
/// Records carrying a non-zero PCIe DSN are keyed by that DSN. A no-DSN card (P106-090,
/// `pci_get_dsn` returns 0) cannot be distinguished from a same-model replacement at the
/// same PCI address, so its record is location-scoped (BDF + `PMC_BOOT_0` + device ID +
/// upstream bridge identity) and is adopted only to restore, never to start a new unlock;
/// a matching record keeps bring-up closed until restoration is confirmed.
struct RetainedGen2Slot {
    occupied: bool,
    reserved: bool,
    module_pinned: bool,
    owner_gen: u64,
    generation: u64,
    bdf_key: u64,
    dsn: u64,
    boot0: u32,
    device: u16,
    upstream_key: u64,
    upstream_locator: u64,
    upstream_dsn: u64,
    upstream_restored: bool,
    gpu_tls: u32,
    upstream_tls: u32,
    orig_speed: u32,
    priv_misc1: u32,
    vsec_hier: u32,
    ltssm: u32,
    link_config0: u32,
    xp3g_ovr0: u32,
    xp3g_ovr3: u32,
    xp3g_val0: u32,
    xp3g_val3: u32,
}

const EMPTY_RETAINED_GEN2_SLOT: RetainedGen2Slot = RetainedGen2Slot {
    occupied: false,
    reserved: false,
    module_pinned: false,
    owner_gen: 0,
    generation: 0,
    bdf_key: 0,
    dsn: 0,
    boot0: 0,
    device: 0,
    upstream_key: 0,
    upstream_locator: 0,
    upstream_dsn: 0,
    upstream_restored: false,
    gpu_tls: 0,
    upstream_tls: 0,
    orig_speed: 0,
    priv_misc1: 0,
    vsec_hier: 0,
    ltssm: 0,
    link_config0: 0,
    xp3g_ovr0: 0,
    xp3g_ovr3: 0,
    xp3g_val0: 0,
    xp3g_val3: 0,
};

struct RetainedGen2Table(UnsafeCell<[RetainedGen2Slot; 32]>);
unsafe impl Sync for RetainedGen2Table {}

/// Capacity (32 slots, matching the GPU registry owner table) and one `THIS_MODULE`
/// reference are reserved BEFORE the first Gen2 latch write for every record. A card
/// with a non-zero PCIe DSN is keyed by that DSN; a card without one (P106-090) is
/// keyed by PCI location plus `PMC_BOOT_0`, device ID and upstream bridge identity and
/// is adopted only to restore, blocking bring-up until restoration is confirmed. Every
/// occupied slot holds exactly one module pin so `rmmod` cannot discard the only copy
/// of a snapshot until adoption and a confirmed restore (or verified reset) releases
/// the pin.
static RETAINED_GEN2_SNAPSHOTS: RetainedGen2Table =
    RetainedGen2Table(UnsafeCell::new([EMPTY_RETAINED_GEN2_SLOT; 32]));

fn gen2_slot_to_retained(slot: &RetainedGen2Slot) -> nv_rs_core::gpu::pcie_bif::PcieGen2Retained {
    nv_rs_core::gpu::pcie_bif::PcieGen2Retained {
        backup: nv_rs_core::gpu::pcie_bif::PcieGen2Backup {
            priv_misc1: slot.priv_misc1,
            vsec_hier: slot.vsec_hier,
            ltssm: slot.ltssm,
            link_config0: slot.link_config0,
            xp3g_ovr0: slot.xp3g_ovr0,
            xp3g_ovr3: slot.xp3g_ovr3,
            xp3g_val0: slot.xp3g_val0,
            xp3g_val3: slot.xp3g_val3,
        },
        gpu_tls: slot.gpu_tls,
        upstream_tls: slot.upstream_tls,
        orig_speed: slot.orig_speed,
        upstream_key: slot.upstream_key,
        upstream_locator: slot.upstream_locator,
        upstream_restored: slot.upstream_restored,
    }
}

fn write_gen2_payload(slot: &mut RetainedGen2Slot, retained: &nv_rs_core::gpu::pcie_bif::PcieGen2Retained) {
    slot.gpu_tls = retained.gpu_tls;
    slot.upstream_tls = retained.upstream_tls;
    slot.orig_speed = retained.orig_speed;
    slot.upstream_locator = retained.upstream_locator;
    slot.upstream_restored = retained.upstream_restored;
    slot.priv_misc1 = retained.backup.priv_misc1;
    slot.vsec_hier = retained.backup.vsec_hier;
    slot.ltssm = retained.backup.ltssm;
    slot.link_config0 = retained.backup.link_config0;
    slot.xp3g_ovr0 = retained.backup.xp3g_ovr0;
    slot.xp3g_ovr3 = retained.backup.xp3g_ovr3;
    slot.xp3g_val0 = retained.backup.xp3g_val0;
    slot.xp3g_val3 = retained.backup.xp3g_val3;
}

/// Outcome of matching a waiting Gen2 recovery record at probe or identity retry.
enum Gen2Adopt {
    /// No waiting record belongs to this PCI address.
    None,
    /// The waiting record matched this card's identity (including a non-zero DSN, or a
    /// location-scoped no-DSN record at the same location/model/bridge) and is now
    /// owned by `owner_gen`.
    Adopted(nv_rs_core::gpu::pcie_bif::PcieGen2Retained),
    /// A waiting record carries a DSN, matches every known identity field and the
    /// incoming DSN is unreadable; the caller fails closed.
    Unresolved,
}

/// PCIe Device Serial Number state of the card: capability absence is distinct from
/// a DSN-capable card whose checked config read failed (both return 0 from the C
/// helper). Only [`Self::Absent`] may take the location-scoped no-DSN path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PciDsnState {
    Absent,
    Unreadable,
    Readable(u64),
}

impl PciDsnState {
    fn classify(capable: bool, value: u64) -> Self {
        if value != 0 {
            Self::Readable(value)
        } else if capable {
            Self::Unreadable
        } else {
            Self::Absent
        }
    }

    fn value(self) -> u64 {
        match self {
            Self::Readable(value) => value,
            Self::Absent | Self::Unreadable => 0,
        }
    }
}

/// PCIe Device Serial Number state of the upstream bridge, mirroring
/// [`PciDsnState`]: capability absence (a genuinely no-DSN bridge, e.g. the
/// P106-090 root port 0000:00:1b.4) is distinct from a DSN-capable bridge whose
/// checked config read failed. Only [`Self::Absent`] may take the location-only
/// key path; [`Self::Unreadable`] is refused before reservation so a transient
/// read failure cannot capture a bridge key that later changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BridgeDsnState {
    Absent,
    Unreadable,
    Readable(u64),
}

impl BridgeDsnState {
    pub(crate) fn classify(capable: bool, value: u64) -> Self {
        if value != 0 {
            Self::Readable(value)
        } else if capable {
            Self::Unreadable
        } else {
            Self::Absent
        }
    }

    pub(crate) fn value(self) -> u64 {
        match self {
            Self::Readable(value) => value,
            Self::Absent | Self::Unreadable => 0,
        }
    }
}

/// Whether a classified bridge DSN state is consistent with `upstream_key` and
/// safe to reserve: unreadable bridge DSNs and key/DSN mismatches are rejected,
/// a genuinely absent bridge DSN must correspond to a location-only key (bit 62
/// clear; also allowed when no bridge is present), and a readable bridge DSN
/// must correspond to a DSN-verified key (bit 62 set).
pub(crate) fn bridge_dsn_identity_usable(upstream_key: u64, bridge_dsn: BridgeDsnState) -> bool {
    match bridge_dsn {
        BridgeDsnState::Unreadable => false,
        BridgeDsnState::Absent => {
            upstream_key == 0 || (upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) == 0
        }
        BridgeDsnState::Readable(value) => {
            value != 0
                && upstream_key != 0
                && (upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0
        }
    }
}

/// Bit 62 of `nv_rs_pci_upstream_bridge_key`: the bridge key carries the bridge's own
/// PCIe DSN (bit 63 marks a present bridge). DSN-identified card records replay a
/// bridge target across removal only for such a key; location-scoped no-DSN records
/// match the exact location-only bridge key instead.
const GEN2_BRIDGE_KEY_DSN_VERIFIED: u64 = 1 << 62;

/// Monotonic generation assigned to each waiting Gen2 record and bridge obligation so a
/// completion clears only the exact obligation it verified, never a later identical one.
static NEXT_GEN2_OBLIGATION_GEN: AtomicU64 = AtomicU64::new(1);

fn next_gen2_obligation_generation() -> u64 {
    loop {
        let generation = NEXT_GEN2_OBLIGATION_GEN.fetch_add(1, Ordering::Relaxed);
        if generation != 0 {
            return generation;
        }
    }
}

/// Reserves a slot (capacity) and one `THIS_MODULE` reference for `owner_gen` before the
/// first Gen2 latch write. A card without a PCIe DSN cannot be told apart from a
/// same-model replacement at the same PCI address, so its record is keyed by PCI
/// location plus `PMC_BOOT_0`, device ID and upstream bridge identity and is adopted
/// only to restore (blocking bring-up until restoration is confirmed), never to start a
/// new unlock. For a DSN-identified card, an upstream bridge without its own PCIe DSN is
/// refused: its target could not be replayed across removal, so the record would be an
/// obligation that can never be adopted. A no-DSN card (P106-090) is location-scoped
/// and may reserve behind a no-DSN bridge, matching that bridge by its location-only
/// key. Refuses without state change when a DSN-identified card has no DSN-verified
/// bridge key, zero owner, zero PCI address, zero `PMC_BOOT_0`, zero device ID, when a
/// verified bridge key's raw DSN read failed, when the table is full, or when the module
/// cannot be pinned. An idempotent call for an owner that already holds a reserved slot
/// releases the extra reference and returns true.
fn reserve_pcie_gen2_recovery_for_owner(
    owner_gen: u64,
    id_key: u64,
    dsn: u64,
    boot0: u32,
    device: u16,
    upstream_key: u64,
    upstream_dsn: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> bool {
    let dsn = if dsn != 0 {
        PciDsnState::Readable(dsn)
    } else {
        PciDsnState::Absent
    };
    reserve_pcie_gen2_recovery_for_owner_dsn(
        owner_gen,
        id_key,
        dsn,
        boot0,
        device,
        upstream_key,
        upstream_dsn,
        module_get,
        module_put,
    )
}

/// State-carrying reservation helper kept for callers/tests that only have the
/// raw bridge DSN. A key carrying bit 62 with a zero raw DSN is classified as an
/// unreadable bridge DSN; an unverified key with a zero raw DSN is a no-DSN
/// bridge (the production caller passes the capability read explicitly).
#[allow(clippy::too_many_arguments)]
fn reserve_pcie_gen2_recovery_for_owner_dsn(
    owner_gen: u64,
    id_key: u64,
    dsn: PciDsnState,
    boot0: u32,
    device: u16,
    upstream_key: u64,
    upstream_dsn: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> bool {
    let bridge_dsn = if upstream_dsn != 0 {
        BridgeDsnState::Readable(upstream_dsn)
    } else if upstream_key != 0 && (upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0 {
        BridgeDsnState::Unreadable
    } else {
        BridgeDsnState::Absent
    };
    reserve_pcie_gen2_recovery_for_owner_bridge(
        owner_gen,
        id_key,
        dsn,
        boot0,
        device,
        upstream_key,
        bridge_dsn,
        module_get,
        module_put,
    )
}

/// True when a waiting, module-pinned location-scoped (no-DSN) Gen2 record exists
/// at `id_key` behind a different bridge key. A card returning at that BDF behind
/// another bridge cannot adopt the record, and without a card DSN no cross-address
/// retirement path can release it, so a new reservation must not overlap it.
fn waiting_no_dsn_gen2_record_at_other_bridge(
    _guard: &Gen2RetentionGuard,
    id_key: u64,
    upstream_key: u64,
) -> bool {
    if id_key == 0 {
        return false;
    }
    // SAFETY: the retention spinlock is held for the whole access.
    let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && !slot.reserved
            && slot.module_pinned
            && slot.dsn == 0
            && slot.bdf_key == id_key
            && slot.upstream_key != upstream_key
    })
}

/// Bridge-DSN-aware reservation helper. A DSN-capable card with an unreadable DSN
/// is refused before any module pin or slot: its unlock is deferred until the DSN
/// is readable, so the retained snapshot is never keyed as a no-DSN location
/// record. A card with no DSN capability (PciDsnState::Absent) is location-scoped
/// and may use a genuinely no-DSN upstream bridge (capability absent, key without
/// bit 62); a bridge whose DSN capability is present but whose checked read failed
/// (BridgeDsnState::Unreadable), or whose key disagrees with its classified DSN
/// state, is refused before any pin, slot or hardware mutation. A readable bridge
/// DSN requires the existing DSN-verified key path.
#[allow(clippy::too_many_arguments)]
fn reserve_pcie_gen2_recovery_for_owner_bridge(
    owner_gen: u64,
    id_key: u64,
    dsn: PciDsnState,
    boot0: u32,
    device: u16,
    upstream_key: u64,
    bridge_dsn: BridgeDsnState,
    module_get: fn() -> bool,
    module_put: fn(),
) -> bool {
    if owner_gen == 0 || id_key == 0 || boot0 == 0 || device == 0 {
        return false;
    }
    if dsn == PciDsnState::Unreadable {
        return false;
    }
    // Classify bridge DSN capability and readability separately before any pin,
    // slot or hardware mutation: unreadable (capability present, zero read) or
    // inconsistent (key/DSN state mismatch) bridge identities are refused, while a
    // genuinely DSN-absent bridge keeps the location-scoped path.
    if !bridge_dsn_identity_usable(upstream_key, bridge_dsn) {
        return false;
    }
    let no_dsn_card = dsn == PciDsnState::Absent;
    let dsn = dsn.value();
    let upstream_dsn = bridge_dsn.value();
    // The known fields stored alongside the record identify the PCI location/model for
    // a no-DSN card and add the per-card DSN when present. A card without a DSN still
    // reserves capacity and a module pin before any hardware write so a failed restore
    // can keep its snapshot pending instead of discarding the only copy.
    // A record carrying a per-card DSN can be matched across removal only while its
    // bridge target is replayed into a bridge whose key carries the bridge's own DSN.
    // A location-scoped no-DSN card (P106-090) cannot be identified across removal by
    // anything other than PCI location/model, and its real root port exposes no PCIe
    // DSN capability either: its record keys the bridge by the same location-only key
    // (BDF and IDs) and is restored only on that exact key, so requiring a
    // DSN-verified bridge would refuse the unlock before any hardware write on that
    // hardware.
    if !no_dsn_card && upstream_key != 0 && (upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) == 0 {
        return false;
    }
    // A port that still owes a Gen2 recovery (a waiting record or a handed-off bridge
    // obligation on this bridge) must be restored first: a successor card must not
    // snapshot an already-altered port as its own rollback baseline.
    if upstream_key != 0 && bridge_has_pending_gen2_recovery(upstream_key) {
        return false;
    }
    // A waiting location-scoped no-DSN record at this same BDF behind a different
    // bridge key cannot be adopted by the returning card and has no DSN-based
    // cross-address retirement path: refuse to overlap a new reservation with it.
    {
        let guard = Gen2RetentionGuard::lock();
        if waiting_no_dsn_gen2_record_at_other_bridge(&guard, id_key, upstream_key) {
            return false;
        }
    }
    if !module_get() {
        return false;
    }
    let outcome: u8 = {
        let _guard = Gen2RetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
        let mut duplicate = false;
        for slot in slots.iter() {
            if slot.occupied && slot.reserved && slot.owner_gen == owner_gen {
                duplicate = true;
                break;
            }
        }
        if duplicate {
            1
        } else if let Some(slot) = slots.iter_mut().find(|slot| !slot.occupied) {
            *slot = RetainedGen2Slot {
                occupied: true,
                reserved: true,
                module_pinned: true,
                owner_gen,
                generation: next_gen2_obligation_generation(),
                bdf_key: id_key,
                dsn,
                boot0,
                device,
                upstream_key,
                upstream_locator: 0,
                upstream_dsn,
                ..EMPTY_RETAINED_GEN2_SLOT
            };
            2
        } else {
            0
        }
    };
    match outcome {
        2 => true,
        1 => {
            module_put();
            true
        }
        _ => {
            module_put();
            false
        }
    }
}

fn store_pcie_gen2_recovery_for_owner(
    owner_gen: u64,
    retained: &nv_rs_core::gpu::pcie_bif::PcieGen2Retained,
) -> bool {
    let _guard = Gen2RetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.reserved && slot.owner_gen == owner_gen {
            // The payload's bridge target belongs to the identity reserved with the slot.
            if slot.upstream_key != retained.upstream_key {
                return false;
            }
            write_gen2_payload(slot, retained);
            return true;
        }
    }
    false
}

/// Claims a handed-off (waiting) snapshot during probe or identity retry. A record with
/// a stored PCIe DSN is adopted only for the same physical card (matching DSN). A record
/// without a DSN is location-scoped: it is adopted only when the current card also has no
/// DSN and every known field matches (BDF, `PMC_BOOT_0`, device ID, upstream bridge
/// identity); it is then restored before any bring-up and keeps bring-up closed until
/// restoration is confirmed, never starting a new unlock. The known fields are compared
/// first: a different BDF, `PMC_BOOT_0`, device ID or upstream bridge key rules the
/// record out for this device (the waiting record and its module pin stay untouched, not
/// unresolved). Only when every known field matches and a stored DSN is present but the
/// incoming DSN is unreadable (0) does the outcome become [`Gen2Adopt::Unresolved`],
/// failing the caller closed; a different non-zero DSN also rules the record out. A
/// claimed slot keeps its module pin and reservation owned by `owner_gen` until a
/// confirmed restore.
fn adopt_retained_pcie_gen2_verified(
    owner_gen: u64,
    id_key: u64,
    dsn: u64,
    boot0: u32,
    device: u16,
    upstream_key: u64,
) -> Gen2Adopt {
    let dsn = if dsn != 0 {
        PciDsnState::Readable(dsn)
    } else {
        PciDsnState::Absent
    };
    adopt_retained_pcie_gen2_with_dsn(
        owner_gen,
        id_key,
        dsn,
        boot0,
        device,
        upstream_key,
    )
}

/// State-carrying adoption helper. A DSN-capable card whose DSN read failed is
/// [`PciDsnState::Unreadable`]: it cannot match a stored DSN (unresolved, fail closed),
/// and it must not adopt a location-scoped no-DSN record either (that record belongs to
/// a card without DSN capability at this address).
fn adopt_retained_pcie_gen2_with_dsn(
    owner_gen: u64,
    id_key: u64,
    dsn: PciDsnState,
    boot0: u32,
    device: u16,
    upstream_key: u64,
) -> Gen2Adopt {
    if owner_gen == 0 || id_key == 0 {
        return Gen2Adopt::None;
    }
    let _guard = Gen2RetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
    let mut unresolved = false;
    for slot in slots.iter_mut() {
        if !(slot.occupied && !slot.reserved && slot.module_pinned) || slot.bdf_key != id_key {
            continue;
        }
        // Known-field mismatches already identify a different device/bridge at this
        // address; they must neither adopt nor block on DSN readability. One case is
        // special: the record's bridge key carries the bridge's own DSN, but this probe
        // could not read a bridge DSN (key unverified). A changed bridge key then cannot
        // rule out adoption on its own; for the same card identity that is unresolved
        // (fail closed), not "not ours".
        let bridge_unverified = slot.upstream_key != upstream_key
            && (slot.upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0
            && (upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) == 0;
        if slot.boot0 != boot0
            || slot.device != device
            || (slot.upstream_key != upstream_key && !bridge_unverified)
        {
            continue;
        }
        // For a DSN-identified card, a bridge target captured on a bridge whose key
        // carries no DSN (BDF and IDs only) is not replayed across removal: a
        // replacement bridge at the same address would produce the same key. A
        // location-scoped no-DSN record is already keyed by PCI location/model and
        // restores only on that exact bridge key, matching the policy that allows its
        // reservation behind the same no-DSN root port.
        if slot.dsn != 0
            && slot.upstream_tls != 0
            && (slot.upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) == 0
        {
            continue;
        }
        if slot.dsn == 0 {
            // Location-scoped no-DSN record: only a card without DSN capability at the
            // same location/model/bridge can restore it. A DSN-capable card (readable or
            // with an unreadable read failure) is a different device, so the waiting
            // record stays untouched and pinned.
            if dsn != PciDsnState::Absent {
                continue;
            }
            if bridge_unverified {
                unresolved = true;
                continue;
            }
            slot.reserved = true;
            slot.owner_gen = owner_gen;
            return Gen2Adopt::Adopted(gen2_slot_to_retained(slot));
        }
        let PciDsnState::Readable(dsn) = dsn else {
            // A stored DSN record and this card has no readable DSN: an absent
            // capability proves a different device; an unreadable read keeps the record
            // pinned and fails closed as unresolved.
            if dsn == PciDsnState::Unreadable {
                unresolved = true;
            }
            continue;
        };
        if dsn != slot.dsn {
            continue;
        }
        if bridge_unverified {
            // Same card, but the bridge identity this time is unverified: the record
            // cannot be replayed without a verified bridge, and silently continuing
            // would run the card with the declaration still latched.
            unresolved = true;
            continue;
        }
        slot.reserved = true;
        slot.owner_gen = owner_gen;
        return Gen2Adopt::Adopted(gen2_slot_to_retained(slot));
    }
    if unresolved {
        Gen2Adopt::Unresolved
    } else {
        Gen2Adopt::None
    }
}

/// Whether `owner_gen` currently holds a reserved module-lifetime Gen2 recovery slot.
fn reserved_pcie_gen2_recovery_for_owner(owner_gen: u64) -> bool {
    let _guard = Gen2RetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
    slots
        .iter()
        .any(|slot| slot.occupied && slot.reserved && slot.owner_gen == owner_gen)
}

/// Marks the owner's reserved slot as waiting for re-probe after removal/close without a
/// confirmed restore. Every record (DSN-identified or location-scoped no-DSN) keeps its
/// payload and `THIS_MODULE` pin for adoption/restore so a failed restore never discards
/// the only snapshot.
fn handoff_pcie_gen2_recovery_for_owner(owner_gen: u64, _module_put: fn()) -> bool {
    let mut found = false;
    {
        let _guard = Gen2RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
        for slot in slots.iter_mut() {
            if slot.occupied && slot.reserved && slot.owner_gen == owner_gen {
                found = true;
                slot.reserved = false;
                break;
            }
        }
    }
    found
}

/// Frees the owner's reserved slot after a confirmed restore (or unused reservation) and
/// releases its `THIS_MODULE` reference. Returns whether a slot was found.
fn release_pcie_gen2_recovery_for_owner(owner_gen: u64, module_put: fn()) -> bool {
    let mut found = false;
    let mut put = false;
    {
        let _guard = Gen2RetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
        for slot in slots.iter_mut() {
            if slot.occupied && slot.reserved && slot.owner_gen == owner_gen {
                put = slot.module_pinned;
                *slot = EMPTY_RETAINED_GEN2_SLOT;
                found = true;
                break;
            }
        }
    }
    if put {
        module_put();
    }
    found
}

/// Decision on a waiting Gen2 recovery record of this card found at another PCI address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gen2RetireVerdict {
    /// No waiting record of this card exists at another PCI address.
    NotOurs,
    /// Readback of the card's own declaration registers equals the pre-latch backup
    /// at the settled original speed, and the recorded targets read back restored:
    /// the record was retired (slot cleared, module pin released).
    Retire,
    /// The record's card side verified restored, but the recorded upstream bridge
    /// target could not be verified (different bridge); the record was retired on
    /// the card-side proof and the caller reports the unverified bridge.
    BridgeUnverifiable,
    /// The record belongs to this card but its own hardware state does not prove the
    /// obligation is gone: bring-up must fail closed with the record still waiting.
    CardUnrestored,
}

/// Outcome of discharging a bridge-side Gen2 obligation at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gen2BridgeObligationState {
    /// No obligation recorded for this GPU's upstream bridge: startup continues.
    NothingPending,
    /// The obligation's saved target was restored, read back and settled at the
    /// captured speed; the obligation and its module pin were released.
    Restored,
    /// An obligation exists for this bridge but could not be confirmed: the
    /// obligation and pin stay and the caller must fail startup closed.
    Failed,
}

/// Final bridge-gate decision: any obligation still present for the bridge after
/// this call fails closed, even when the snapshot this call verified completed.
fn bridge_obligation_gate_state(restored: bool, remaining: bool) -> Gen2BridgeObligationState {
    if remaining {
        Gen2BridgeObligationState::Failed
    } else if restored {
        Gen2BridgeObligationState::Restored
    } else {
        Gen2BridgeObligationState::NothingPending
    }
}

/// Pure decision for retiring a waiting Gen2 record from the readback values.
///
/// - `gpu_tls`/`upstream_tls`: the endpoint and upstream bridge LnkCtl2 targets read
///   now; `same_bridge`: whether the current upstream bridge key equals the recorded
///   one; `readback_restored`: [`nv_rs_core::gpu::pcie_bif::gen2_declaration_is_restored`].
///
/// A changed PCI address is never proof by itself: the card's declaration readback
/// and endpoint target must show the pre-latch state, otherwise `CardUnrestored`
/// (fail closed). With the card side verified, a recorded bridge target must read
/// back restored on the same bridge, else `BridgeUnverifiable` (the card is clean;
/// the bridge is reported, not guessed at).
fn verify_gen2_retirement(
    candidate: &WaitingGen2AtOtherAddress,
    gpu_tls: u32,
    upstream_tls: u32,
    same_bridge: bool,
    readback_restored: bool,
) -> Gen2RetireVerdict {
    if !readback_restored || gpu_tls != candidate.gpu_tls {
        return Gen2RetireVerdict::CardUnrestored;
    }
    if candidate.upstream_tls == 0 || candidate.upstream_restored {
        return Gen2RetireVerdict::Retire;
    }
    if same_bridge && upstream_tls == candidate.upstream_tls {
        Gen2RetireVerdict::Retire
    } else {
        Gen2RetireVerdict::BridgeUnverifiable
    }
}

/// A waiting (handed-off), module-pinned Gen2 recovery record of the probing card's
/// verified DSN captured at another PCI address. The record is selected on identity
/// alone; [`verify_gen2_retirement`] then decides from the card's own readback
/// whether it may be retired (a recorded bridge target on a different bridge is
/// reported as unverifiable rather than guessed at).
#[derive(Clone, Copy, PartialEq, Eq)]
struct WaitingGen2AtOtherAddress {
    owner_gen: u64,
    generation: u64,
    bdf_key: u64,
    dsn: u64,
    boot0: u32,
    device: u16,
    upstream_key: u64,
    upstream_locator: u64,
    upstream_dsn: u64,
    upstream_restored: bool,
    upstream_tls: u32,
    gpu_tls: u32,
    orig_speed: u32,
    backup: nv_rs_core::gpu::pcie_bif::PcieGen2Backup,
}

impl WaitingGen2AtOtherAddress {
    fn matches_waiting_gen2(&self, slot: &RetainedGen2Slot) -> bool {
        slot.occupied && !slot.reserved && slot.module_pinned && waiting_gen2_candidate(slot) == *self
    }
}

fn waiting_gen2_candidate(slot: &RetainedGen2Slot) -> WaitingGen2AtOtherAddress {
    WaitingGen2AtOtherAddress {
        owner_gen: slot.owner_gen,
        generation: slot.generation,
        bdf_key: slot.bdf_key,
        dsn: slot.dsn,
        boot0: slot.boot0,
        device: slot.device,
        upstream_key: slot.upstream_key,
        upstream_locator: slot.upstream_locator,
        upstream_dsn: slot.upstream_dsn,
        upstream_restored: slot.upstream_restored,
        upstream_tls: slot.upstream_tls,
        gpu_tls: slot.gpu_tls,
        orig_speed: slot.orig_speed,
        backup: nv_rs_core::gpu::pcie_bif::PcieGen2Backup {
            priv_misc1: slot.priv_misc1,
            vsec_hier: slot.vsec_hier,
            ltssm: slot.ltssm,
            link_config0: slot.link_config0,
            xp3g_ovr0: slot.xp3g_ovr0,
            xp3g_ovr3: slot.xp3g_ovr3,
            xp3g_val0: slot.xp3g_val0,
            xp3g_val3: slot.xp3g_val3,
        },
    }
}

/// True when a waiting, module-pinned record carrying a card DSN has the same
/// model identity (`PMC_BOOT_0`, device ID) as a DSN-capable card whose own DSN
/// read failed. The record's DSN cannot be compared while the card's is unreadable,
/// so bring-up must stay blocked (fail closed) until identity can be verified. A
/// location-scoped no-DSN record belongs to a card without DSN capability, never
/// to this DSN-capable card.
fn unreadable_dsn_may_match_waiting_gen2(boot0: u32, device: u16) -> bool {
    if boot0 == 0 || device == 0 {
        return false;
    }
    let _guard = Gen2RetentionGuard::lock();
    // SAFETY: the retention spinlock is held for the whole access.
    let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && !slot.reserved
            && slot.module_pinned
            && slot.dsn != 0
            && slot.boot0 == boot0
            && slot.device == device
            && (slot.upstream_key == 0
                || (slot.upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0)
    })
}

/// Finds a waiting, module-pinned Gen2 record of this card (non-zero matching DSN,
/// `PMC_BOOT_0` and device ID). The record may have been captured at another PCI
/// address or behind a different bridge; either mismatch alone never qualifies it for
/// retirement — only the card's own readback and target checks do.
fn waiting_gen2_at_other_address(
    id_key: u64,
    dsn: u64,
    boot0: u32,
    device: u16,
) -> Option<WaitingGen2AtOtherAddress> {
    let _ = id_key;
    if dsn == 0 || boot0 == 0 || device == 0 {
        return None;
    }
    let _guard = Gen2RetentionGuard::lock();
    let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
    slots
        .iter()
        .find(|slot| {
            slot.occupied
                && !slot.reserved
                && slot.module_pinned
                && slot.dsn == dsn
                && slot.boot0 == boot0
                && slot.device == device
                && (slot.upstream_key == 0
                    || (slot.upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0)
        })
        .map(waiting_gen2_candidate)
}

/// Retires the waiting record copied into `candidate` after its recovery obligation
/// was verified gone from the card's own state, and releases its module reference.
/// The slot is cleared only if it is still exactly the same waiting record (owner
/// generation, address, DSN, boot word, device, bridge, targets and backup payload).
fn retire_waiting_gen2_slot(candidate: &WaitingGen2AtOtherAddress, module_put: fn()) -> bool {
    {
        let _guard = Gen2RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
        let Some(slot) = slots.iter_mut().find(|s| candidate.matches_waiting_gen2(s)) else {
            return false;
        };
        *slot = EMPTY_RETAINED_GEN2_SLOT;
    }
    module_put();
    true
}

fn handoff_waiting_gen2_bridge(candidate: &WaitingGen2AtOtherAddress, module_put: fn()) {
    let guard = Gen2RetentionGuard::lock();
    // SAFETY: the same lock protects both tables, including the pin transfer.
    let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
    let Some(slot) = slots.iter_mut().find(|s| candidate.matches_waiting_gen2(s)) else {
        return;
    };
    if slot.upstream_restored {
        return;
    }
    let handoff = record_gen2_bridge_obligation(
        &guard,
        slot.upstream_key,
        slot.upstream_locator,
        slot.upstream_dsn,
        slot.upstream_tls,
        slot.orig_speed,
        slot.generation,
    );
    if handoff == Gen2BridgeObligationHandoff::NotRecorded {
        return;
    }
    *slot = EMPTY_RETAINED_GEN2_SLOT;
    drop(guard);
    if handoff == Gen2BridgeObligationHandoff::AlreadyRecorded {
        module_put();
    }
}

/// A bridge-side Gen2 recovery obligation handed off from a card record whose card
/// was verified restored at another PCI address: the captured port target is kept
/// (with the record's `THIS_MODULE` pin) until a GPU behind that same DSN-verified
/// bridge confirms the target restored.
#[derive(Clone, Copy)]
struct Gen2BridgeObligation {
    occupied: bool,
    module_pinned: bool,
    generation: u64,
    bridge_key: u64,
    bridge_locator: u64,
    bridge_dsn: u64,
    upstream_tls: u32,
    orig_speed: u32,
}

const EMPTY_GEN2_BRIDGE_OBLIGATION: Gen2BridgeObligation = Gen2BridgeObligation {
    occupied: false,
    module_pinned: false,
    generation: 0,
    bridge_key: 0,
    bridge_locator: 0,
    bridge_dsn: 0,
    upstream_tls: 0,
    orig_speed: 0,
};

struct Gen2BridgeObligationTable(UnsafeCell<[Gen2BridgeObligation; 4]>);
unsafe impl Sync for Gen2BridgeObligationTable {}

static GEN2_BRIDGE_OBLIGATIONS: Gen2BridgeObligationTable =
    Gen2BridgeObligationTable(UnsafeCell::new([EMPTY_GEN2_BRIDGE_OBLIGATION; 4]));

/// Outcome of handing a bridge-side obligation off from a retired card record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gen2BridgeObligationHandoff {
    /// Recorded in a free slot: the obligation now owns the record's module pin.
    RecordedOwnPin,
    /// The identical obligation was already recorded (and owns its pin): the card
    /// record's own pin may then be released together with the record.
    AlreadyRecorded,
    /// No free slot, or the bridge key/target is not a valid DSN-verified obligation:
    /// the card record and its pin must be kept.
    NotRecorded,
}

/// Handoff of a port obligation: records `bridge_key`/`upstream_tls`/`orig_speed`
/// in a free slot. A bridge key without `GEN2_BRIDGE_KEY_DSN_VERIFIED` is refused (a
/// replacement bridge at the same BDF would produce the same key). A second,
/// different target for a bridge that already has an obligation is refused too: two
/// obligations on one port cannot be replayed in a meaningful order, so the caller
/// keeps its card record and pin instead.
fn record_gen2_bridge_obligation(
    _guard: &Gen2RetentionGuard,
    bridge_key: u64,
    bridge_locator: u64,
    bridge_dsn: u64,
    upstream_tls: u32,
    orig_speed: u32,
    generation: u64,
) -> Gen2BridgeObligationHandoff {
    if bridge_key == 0
        || (bridge_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) == 0
        || upstream_tls == 0
        || upstream_tls > 5
        || !(1..=5).contains(&orig_speed)
    {
        return Gen2BridgeObligationHandoff::NotRecorded;
    }
    let generation = if generation != 0 {
        generation
    } else {
        next_gen2_obligation_generation()
    };
    // SAFETY: the retention spinlock is held for the whole access.
    let slots = unsafe { &mut *GEN2_BRIDGE_OBLIGATIONS.0.get() };
    let mut free = None;
    for (index, slot) in slots.iter().enumerate() {
        if slot.occupied && slot.bridge_key == bridge_key {
            return if slot.upstream_tls == upstream_tls && slot.orig_speed == orig_speed {
                Gen2BridgeObligationHandoff::AlreadyRecorded
            } else {
                // A different saved target for the same port: never queue a second,
                // conflicting obligation.
                Gen2BridgeObligationHandoff::NotRecorded
            };
        }
        if !slot.occupied && free.is_none() {
            free = Some(index);
        }
    }
    match free {
        Some(index) => {
            slots[index] = Gen2BridgeObligation {
                occupied: true,
                module_pinned: true,
                generation,
                bridge_key,
                bridge_locator,
                bridge_dsn,
                upstream_tls,
                orig_speed,
            };
            Gen2BridgeObligationHandoff::RecordedOwnPin
        }
        None => Gen2BridgeObligationHandoff::NotRecorded,
    }
}

/// Outcome of matching a stored bridge-side Gen2 obligation against the current
/// bridge identity. A verified stored key that differs at the same location while the
/// current bridge DSN is unreadable (or still matches the stored DSN) is `Unverified`,
/// never silently taken as "nothing pending".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gen2BridgeLookup {
    None,
    Pending {
        upstream_tls: u32,
        orig_speed: u32,
        generation: u64,
    },
    Unverified,
}

// A waiting record can move to the bridge table during handoff. Snapshot both
// under the same lock, releasing it before any PCI access or retraining.
fn pending_gen2_bridge_obligations(
    bridge_key: u64,
    bridge_locator: u64,
    bridge_dsn: u64,
) -> (Gen2BridgeLookup, WaitingBridgeLookup) {
    let guard = Gen2RetentionGuard::lock();
    (
        pending_gen2_bridge_obligation(&guard, bridge_key, bridge_locator, bridge_dsn),
        pending_waiting_gen2_bridge_obligation(&guard, bridge_key, bridge_locator, bridge_dsn),
    )
}

/// The saved port target and settle speed of the outstanding bridge obligation for
/// the current bridge. Exact key match authorizes replay for a verified bridge; when a
/// different key appears at the same location, the stored raw bridge DSN is compared
/// with the checked current read: an unreadable DSN or the same DSN (which cannot
/// explain the key change) fails closed, while a readable different DSN is a genuinely
/// different replacement bridge at that location.
fn pending_gen2_bridge_obligation(
    _guard: &Gen2RetentionGuard,
    bridge_key: u64,
    bridge_locator: u64,
    bridge_dsn: u64,
) -> Gen2BridgeLookup {
    if bridge_key == 0 {
        return Gen2BridgeLookup::None;
    }
    // SAFETY: the retention spinlock is held for the whole access.
    let slots = unsafe { &*GEN2_BRIDGE_OBLIGATIONS.0.get() };
    let mut unverified = false;
    for slot in slots.iter() {
        if !slot.occupied {
            continue;
        }
        if slot.bridge_key == bridge_key {
            return Gen2BridgeLookup::Pending {
                upstream_tls: slot.upstream_tls,
                orig_speed: slot.orig_speed,
                generation: slot.generation,
            };
        }
        if slot.bridge_locator != 0
            && slot.bridge_locator == bridge_locator
            && (slot.bridge_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0
            && (bridge_dsn == 0 || slot.bridge_dsn == 0 || bridge_dsn == slot.bridge_dsn)
        {
            unverified = true;
        }
    }
    if unverified {
        Gen2BridgeLookup::Unverified
    } else {
        Gen2BridgeLookup::None
    }
}

/// Outcome of matching an outstanding port-side obligation owned by a waiting card
/// record against the current bridge identity.
#[derive(Clone, Copy)]
enum WaitingBridgeLookup {
    None,
    Pending(WaitingGen2AtOtherAddress),
    Unverified,
    /// Two waiting records on this bridge disagree on the saved target or speed.
    Ambiguous,
}

/// A waiting card record with a not-yet-confirmed port-side obligation on the current
/// bridge. Exact key match selects the port work; when a different key appears at the
/// same location, the stored raw bridge DSN is compared with the checked current read:
/// an unreadable DSN or the same DSN fails closed, while a readable different DSN is a
/// genuinely different replacement bridge.
fn pending_waiting_gen2_bridge_obligation(
    _guard: &Gen2RetentionGuard,
    bridge_key: u64,
    bridge_locator: u64,
    bridge_dsn: u64,
) -> WaitingBridgeLookup {
    if bridge_key == 0 {
        return WaitingBridgeLookup::None;
    }
    // SAFETY: the retention spinlock is held for the whole access.
    let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
    let mut candidate: Option<WaitingGen2AtOtherAddress> = None;
    let mut unverified = false;
    let mut ambiguous = false;
    for slot in slots.iter() {
        if !(slot.occupied && !slot.reserved && slot.module_pinned)
            || slot.upstream_tls == 0
            || slot.upstream_restored
        {
            continue;
        }
        // DSN-identified records with an unverified stored bridge identity are never
        // replayed across removal. A location-scoped no-DSN record restores its port
        // side only on the exact same location-only bridge key.
        if slot.dsn != 0
            && slot.upstream_key != 0
            && (slot.upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) == 0
        {
            continue;
        }
        if slot.upstream_key != bridge_key {
            if slot.upstream_locator != 0
                && slot.upstream_locator == bridge_locator
                && (slot.upstream_key & GEN2_BRIDGE_KEY_DSN_VERIFIED) != 0
                && (bridge_dsn == 0 || slot.upstream_dsn == 0 || bridge_dsn == slot.upstream_dsn)
            {
                unverified = true;
            }
            continue;
        }
        let next = waiting_gen2_candidate(slot);
        match candidate {
            None => candidate = Some(next),
            Some(previous)
                if previous.upstream_tls == next.upstream_tls
                    && previous.orig_speed == next.orig_speed => {}
            Some(_) => ambiguous = true,
        }
    }
    if ambiguous {
        WaitingBridgeLookup::Ambiguous
    } else if let Some(candidate) = candidate {
        WaitingBridgeLookup::Pending(candidate)
    } else if unverified {
        WaitingBridgeLookup::Unverified
    } else {
        WaitingBridgeLookup::None
    }
}

/// Records that the port side of `candidate`'s waiting card record was restored and
/// confirmed, keeping the captured bridge target and the record's module pin (the
/// card side may still be pending). If the waiting record was transferred to the
/// bridge-obligation table after the caller's snapshot (atomic handoff during
/// restoration), the matching bridge obligation is completed and its pin released
/// under the same retention lock. Returns false only when a matching waiting record
/// is still present with a changed identity/payload (fail closed); an already-retired
/// record or completed obligation counts as done.
fn mark_waiting_gen2_bridge_restored(
    candidate: &WaitingGen2AtOtherAddress,
    module_put: fn(),
) -> bool {
    let mut put = false;
    let result = {
        let _guard = Gen2RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
        if let Some(slot) = slots.iter_mut().find(|s| candidate.matches_waiting_gen2(s)) {
            slot.upstream_restored = true;
            true
        } else if slots.iter().any(|slot| {
            slot.occupied
                && !slot.reserved
                && slot.module_pinned
                && slot.owner_gen == candidate.owner_gen
                && slot.dsn == candidate.dsn
                && slot.upstream_tls != 0
                && !slot.upstream_restored
        }) {
            false
        } else {
            // The waiting record may have moved into the bridge table after the
            // combined snapshot. Complete that matching obligation under the same
            // lock so confirmed restoration never leaves it pending behind the port.
            let obligations = unsafe { &mut *GEN2_BRIDGE_OBLIGATIONS.0.get() };
            for slot in obligations.iter_mut() {
                if slot.occupied
                    && slot.generation != 0
                    && slot.generation == candidate.generation
                    && slot.bridge_key == candidate.upstream_key
                    && slot.bridge_locator == candidate.upstream_locator
                    && slot.bridge_dsn == candidate.upstream_dsn
                    && slot.upstream_tls == candidate.upstream_tls
                    && slot.orig_speed == candidate.orig_speed
                {
                    put = slot.module_pinned;
                    *slot = EMPTY_GEN2_BRIDGE_OBLIGATION;
                    break;
                }
            }
            true
        }
    };
    if put {
        module_put();
    }
    result
}

/// True when `bridge_key` still has an owed Gen2 port state in either recovery
/// table. Caller holds the retention lock through `_guard`.
fn bridge_has_pending_gen2_recovery_locked(
    _guard: &Gen2RetentionGuard,
    bridge_key: u64,
) -> bool {
    if bridge_key == 0 {
        return false;
    }
    // SAFETY: the retention spinlock is held for the whole access.
    let waiting = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
    let obligations = unsafe { &*GEN2_BRIDGE_OBLIGATIONS.0.get() };
    waiting.iter().any(|slot| {
        slot.occupied
            && !slot.reserved
            && !slot.upstream_restored
            && slot.upstream_tls != 0
            && slot.upstream_key == bridge_key
    }) || obligations
        .iter()
        .any(|slot| slot.occupied && slot.bridge_key == bridge_key)
}

/// True when `bridge_key` still has an owed Gen2 port state: a waiting card record
/// with a captured bridge target, or a bridge-obligation entry, on that bridge. A new
/// reservation behind such a port is refused so a successor card cannot snapshot a
/// port state a predecessor recovery has not finished restoring.
fn bridge_has_pending_gen2_recovery(bridge_key: u64) -> bool {
    if bridge_key == 0 {
        return false;
    }
    let guard = Gen2RetentionGuard::lock();
    bridge_has_pending_gen2_recovery_locked(&guard, bridge_key)
}

/// True when `status` reports completed link training (training bit clear) at an
/// effective speed in `min_speed..=max_speed`. The caller validates the bounds.
fn gen2_link_status_settled_between(status: u32, min_speed: u32, max_speed: u32) -> bool {
    use nv_rs_core::gpu::pcie_bif::LINK_STATUS_TRAINING_BIT;
    let speed = (status >> 16) & 0xf;
    (status & LINK_STATUS_TRAINING_BIT) == 0 && speed >= min_speed && speed <= max_speed
}

/// Bounded wait for the link to settle at a speed in `min_speed..=max_speed` (training
/// bit clear, effective speed in range) after a retrain issued by a Gen2 recovery path.
fn wait_gen2_link_settled_io_between<R: nv_rs_core::gpu::registers::RegisterIo>(
    io: &mut R,
    min_speed: u32,
    max_speed: u32,
) -> bool {
    use nv_rs_core::gpu::pcie_bif::NV_XVE_LINK_CONTROL_STATUS;
    if !(1..=5).contains(&min_speed) || min_speed > max_speed || max_speed > 5 {
        return false;
    }
    for _ in 0..100 {
        if let Ok(status) = io.read32(NV_XVE_LINK_CONTROL_STATUS) {
            if gen2_link_status_settled_between(status, min_speed, max_speed) {
                return true;
            }
        }
        // SAFETY: `nv_rs_os_busy_us` takes only a scalar microsecond count.
        unsafe { nv_rs_os_busy_us(1000) };
    }
    false
}

/// Bounded wait for the link to settle at exactly `want_speed`.
fn wait_gen2_link_settled_io<R: nv_rs_core::gpu::registers::RegisterIo>(
    io: &mut R,
    want_speed: u32,
) -> bool {
    wait_gen2_link_settled_io_between(io, want_speed, want_speed)
}

/// Bounded wait for the link to settle at any legitimate speed no higher than
/// `max_speed` (after restoring a captured bridge target, the link trains to the lower
/// of the current endpoint target and the restored bridge target, not to a
/// predecessor's recorded speed).
fn wait_gen2_link_settled_io_at_most<R: nv_rs_core::gpu::registers::RegisterIo>(
    io: &mut R,
    max_speed: u32,
) -> bool {
    wait_gen2_link_settled_io_between(io, 1, max_speed)
}

/// Clears the bridge obligation for `bridge_key` after its target was confirmed
/// restored, releasing the module pin it owns. The generation must match the exact
/// obligation that was verified, so a later identical obligation is never cleared.
/// Returns whether a slot was cleared.
fn complete_gen2_bridge_obligation(bridge_key: u64, generation: u64, module_put: fn()) -> bool {
    let mut put = false;
    let mut found = false;
    if generation != 0 {
        let _guard = Gen2RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let slots = unsafe { &mut *GEN2_BRIDGE_OBLIGATIONS.0.get() };
        for slot in slots.iter_mut() {
            if slot.occupied && slot.bridge_key == bridge_key && slot.generation == generation {
                put = slot.module_pinned;
                *slot = EMPTY_GEN2_BRIDGE_OBLIGATION;
                found = true;
                break;
            }
        }
    }
    if put {
        module_put();
    }
    found
}


fn wait_gen2_link_settled_direct<R: nv_rs_core::gpu::registers::RegisterIo>(
    io: &mut R,
    want_speed: u32,
) -> bool {
    use nv_rs_core::gpu::pcie_bif::{LINK_STATUS_TRAINING_BIT, NV_XVE_LINK_CONTROL_STATUS};
    if !(1..=5).contains(&want_speed) {
        return false;
    }
    for _ in 0..100 {
        if let Ok(st) = io.read32(NV_XVE_LINK_CONTROL_STATUS) {
            if (st & LINK_STATUS_TRAINING_BIT) == 0 && ((st >> 16) & 0xf) == want_speed {
                return true;
            }
        }
        // SAFETY: `nv_rs_os_busy_us` is the C busy-wait shim and takes only a scalar microsecond count.
        unsafe { nv_rs_os_busy_us(1000) };
    }
    false
}

/// Builds the waiting record kept after a failed restore that was not confirmed:
/// the captured bridge target and locator are always retained (never zeroed, so a
/// later retry can replay/verify the whole pair), while the port side is recorded as
/// completed only when its targets were written back and the link settled.
fn waiting_gen2_record_after_partial_restore(
    retained: nv_rs_core::gpu::pcie_bif::PcieGen2Retained,
    tls_ok: bool,
    settled_ok: bool,
) -> nv_rs_core::gpu::pcie_bif::PcieGen2Retained {
    let mut waiting = retained;
    waiting.upstream_restored = tls_ok && settled_ok;
    waiting
}

unsafe fn restore_gen2_snapshot_direct(
    pci: *mut c_void,
    retained: nv_rs_core::gpu::pcie_bif::PcieGen2Retained,
) -> (bool, bool, bool) {
    unsafe {
        // Never replay the saved bridge target into a different bridge (or restore under
        // an identity the record was not reserved with): keep the record pending.
        // SAFETY: `pci` is the live removal-time PCI token; the helper only reads the BDF.
        if nv_rs_pci_upstream_bridge_key(pci) != retained.upstream_key {
            return (false, false, false);
        }
        let mut io = DirectPciRegIo(pci);
        // Restore the saved link targets even when the BAR0 readback fails: the
        // upstream port must not keep the opt-in target for a later occupant. The
        // three results are reported separately so a completed port restore is not
        // handed off again as an outstanding bridge obligation.
        let bar0_ok =
            nv_rs_core::gpu::pcie_bif::restore_gen2_unlock(&mut io, &retained.backup).is_ok();
        let tls_ok = nv_rs_pci_link_restore_target_and_retrain(
            pci,
            retained.gpu_tls,
            retained.upstream_tls,
        ) == 0;
        let settled_ok = wait_gen2_link_settled_direct(&mut io, retained.orig_speed);
        if bar0_ok && tls_ok && settled_ok {
            // SAFETY: `pci` is the live removal-time PCI token; the note helper only logs a dword.
            nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 5);
        }
        (bar0_ok, tls_ok, settled_ok)
    }
}

/// Retries restoring the instance's retained PCIe Gen2 declaration-latch snapshot during
/// device teardown while BAR0 is still mapped and the operation lock is held.
/// Returns `0` when nothing is pending or the restore was confirmed (slot and module pin
/// released), or `-5` (`-EIO`) when restore failed; the reserved slot then becomes a
/// waiting record (module pin kept) adoptable only by the same card (DSN-identified) or
/// by the same location/model/bridge for a no-DSN card, never by an unrelated card. The
/// snapshot is never discarded on a failed restore.
/// # Safety
/// `storage` is a live `KernelGpu` whose owner holds the serialized operation lock
/// before `nv_rs_pci_mark_removed` tears down register access.
///
/// Returns 0 when nothing is pending or the restore succeeded, and -5 when the restore
/// failed and the snapshot stayed pending (handed off to the waiting table when the
/// owner held a reservation, otherwise kept on the live instance).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_pcie_gen2_restore(storage: *mut KernelGpu) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let Some(retained) = (*storage).pcie_gen2_retained.get() else {
            return 0;
        };
        let pci = (*storage).pci.as_ptr();
        let owner = (*storage).gen2_owner_gen;
        let (bar0_ok, tls_ok, settled_ok) = restore_gen2_snapshot_direct(pci, retained);
        if bar0_ok && tls_ok && settled_ok {
            (*storage).pcie_gen2_retained.set(None);
            let _ = release_pcie_gen2_recovery_for_owner(owner, gen2_module_put);
            0
        } else if reserved_pcie_gen2_recovery_for_owner(owner) {
            // Keep the captured bridge target and locator in the record; the port side
            // is only marked restored (per-side completion) when its targets were
            // written back and the link settled at the captured speed. The target is
            // never zeroed, so a retry after a BAR0-only failure can still replay the
            // pair instead of being rejected by the restore helper. This covers both
            // DSN-identified cards and location-scoped no-DSN records.
            let waiting = waiting_gen2_record_after_partial_restore(retained, tls_ok, settled_ok);
            let _ = store_pcie_gen2_recovery_for_owner(owner, &waiting);
            if handoff_pcie_gen2_recovery_for_owner(owner, gen2_module_put) {
                (*storage).pcie_gen2_retained.set(None);
            }
            -5
        } else {
            // No reserved table slot (defensive legacy path): keep the only snapshot on
            // the live instance and report failure instead of discarding the restore
            // baseline; the next open fails closed until restoration is confirmed.
            -5
        }
    }
}

/// Begin S3 (`action = 1`, Standby) or S4 (`action = 0`, Hibernate) suspend.
/// Returns `1` when caller must perform hardware/modeset suspend, `0` when
/// already suspended (nested refcount incremented), or negative errno.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.

const _: () = assert!(mem::size_of::<ProbeInfo>() == 20);

#[cfg(test)]
mod pm_tests {
    use super::*;

    #[test]
    fn s3_standby_resume_and_nested_count() {
        let pm = PmState::new();
        assert!(!pm.is_suspended());
        assert_eq!(pm.begin_resume(), ResumeDecision::AlreadyRunning);
        assert_eq!(pm.begin_suspend(PmAction::Resume, false), Err(-22));

        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert!(pm.is_suspended());
        assert_eq!(pm.suspend_count(), 0);

        // Nested suspend increments suspend_count without repeating hardware teardown.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Nested)
        );
        assert_eq!(pm.suspend_count(), 1);

        // First resume decrements nested depth and stays suspended.
        assert_eq!(pm.begin_resume(), ResumeDecision::NestedRemaining);
        assert!(pm.is_suspended());
        assert_eq!(pm.suspend_count(), 0);

        // Final resume performs hardware restore with saved runtime flag.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn s4_hibernate_restore_and_rollback() {
        let pm = PmState::new();
        assert_eq!(
            pm.begin_suspend(PmAction::Hibernate, false),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: true,
                restart_runtime: false,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert_eq!(pm.transitions(), 1);

        // Rollback clears suspended state cleanly.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        pm.rollback_suspend();
        assert!(!pm.is_suspended());
        assert_eq!(pm.begin_resume(), ResumeDecision::AlreadyRunning);
    }

    #[test]
    fn rtd3_runtime_suspend_busy_eagain_and_resume() {
        let pm = PmState::new();
        // Active lease (refs > 1) returns -EAGAIN (-11), matching rm_transition_dynamic_power bTryAgain.
        assert_eq!(pm.runtime_suspend(2, true), Err(-11));
        assert!(!pm.is_runtime_suspended());

        // Idle (refs == 1) enters runtime suspend.
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Noop)
        );

        // Runtime resume returns saved runtime_engines state.
        assert_eq!(
            pm.runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true
            }
        );
        assert!(!pm.is_runtime_suspended());
        assert_eq!(pm.runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn system_suspend_overrides_rtd3_runtime_suspend() {
        let pm = PmState::new();
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        // Entering S3 while runtime-suspended preserves saved runtime_engines flag.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Perform)
        );
        // While system-suspended, runtime PM is a no-op (matches rm_transition_dynamic_power flag check).
        assert_eq!(
            pm.runtime_suspend(1, false),
            Ok(RuntimeSuspendDecision::Noop)
        );
        assert_eq!(pm.runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert!(!pm.is_runtime_suspended());
    }

    #[test]
    fn idle_gpu_suspend_resume_does_not_spuriously_boot_runtime() {
        let pm = PmState::new();
        // Laptop dGPU never opened before S3/s2idle (`runtime_was_active = false`).
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: false,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());

        // Same for RTD3 when dGPU runtime was never started.
        assert_eq!(
            pm.runtime_suspend(1, false),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert_eq!(
            pm.runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: false,
            }
        );
        assert!(!pm.is_runtime_suspended());
    }

    #[test]
    fn repeated_active_s3_cycles_preserve_restart_runtime() {
        let pm = PmState::new();
        for cycle in 1u32..=4 {
            assert_eq!(
                pm.begin_suspend(PmAction::Standby, true),
                Ok(SuspendDecision::Perform)
            );
            assert!(pm.is_suspended());
            assert_eq!(
                pm.begin_resume(),
                ResumeDecision::Perform {
                    from_hibernate: false,
                    restart_runtime: true,
                }
            );
            pm.finish_resume();
            assert!(!pm.is_suspended());
            assert_eq!(pm.transitions(), cycle);
        }
    }
}

#[cfg(test)]
mod gen2_retention_tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;

    // The Gen2 retention table is module-lifetime; serialize tests that mutate it.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    static GETS: AtomicUsize = AtomicUsize::new(0);
    static PUTS: AtomicUsize = AtomicUsize::new(0);
    fn hook_get() -> bool {
        GETS.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn hook_get_refuse() -> bool {
        false
    }
    fn hook_put() {
        PUTS.fetch_add(1, Ordering::SeqCst);
    }

    const DEVICE: u16 = 0x1c09;
    const BRIDGE_DSN: u64 = 0x0123_4567_89ab_cdef;

    fn sample(upstream_key: u64) -> nv_rs_core::gpu::pcie_bif::PcieGen2Retained {
        nv_rs_core::gpu::pcie_bif::PcieGen2Retained {
            backup: nv_rs_core::gpu::pcie_bif::PcieGen2Backup {
                priv_misc1: 0xc0b4_0500,
                vsec_hier: 0,
                ltssm: 0,
                link_config0: 0x2008_5800,
                xp3g_ovr0: 0,
                xp3g_ovr3: 0,
                xp3g_val0: 0,
                xp3g_val3: 0,
            },
            gpu_tls: 1,
            upstream_tls: 4,
            orig_speed: 1,
            upstream_key,
            upstream_locator: 0,
            upstream_restored: false,
        }
    }

    #[test]
    fn dsn_capability_classification_and_bridge_identity_rule() {
        // Capability absence is distinct from a DSN-capable device whose read failed.
        assert_eq!(PciDsnState::classify(false, 0), PciDsnState::Absent);
        assert_eq!(PciDsnState::classify(true, 0), PciDsnState::Unreadable);
        assert_eq!(
            PciDsnState::classify(true, 0x42),
            PciDsnState::Readable(0x42)
        );
        assert_eq!(
            PciDsnState::classify(false, 0x42),
            PciDsnState::Readable(0x42)
        );
        assert_eq!(BridgeDsnState::classify(false, 0), BridgeDsnState::Absent);
        assert_eq!(
            BridgeDsnState::classify(true, 0),
            BridgeDsnState::Unreadable
        );
        assert_eq!(
            BridgeDsnState::classify(true, BRIDGE_DSN),
            BridgeDsnState::Readable(BRIDGE_DSN)
        );

        let loc = (1u64 << 63) | 0x001b_0400;
        let verified = loc | GEN2_BRIDGE_KEY_DSN_VERIFIED;
        // No bridge, or a genuinely DSN-absent bridge (0000:00:1b.4), takes the
        // location-only path; unreadable or mismatched bridge DSNs are refused.
        assert!(bridge_dsn_identity_usable(0, BridgeDsnState::Absent));
        assert!(bridge_dsn_identity_usable(loc, BridgeDsnState::Absent));
        assert!(!bridge_dsn_identity_usable(verified, BridgeDsnState::Absent));
        assert!(!bridge_dsn_identity_usable(loc, BridgeDsnState::Unreadable));
        assert!(!bridge_dsn_identity_usable(
            verified,
            BridgeDsnState::Unreadable
        ));
        assert!(bridge_dsn_identity_usable(
            verified,
            BridgeDsnState::Readable(BRIDGE_DSN)
        ));
        assert!(!bridge_dsn_identity_usable(
            loc,
            BridgeDsnState::Readable(BRIDGE_DSN)
        ));
        assert!(!bridge_dsn_identity_usable(
            0,
            BridgeDsnState::Readable(BRIDGE_DSN)
        ));
    }

    #[test]
    fn no_dsn_card_behind_no_dsn_bridge_reserves_adopts_and_releases() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x7122_3333_4444_5555u64;
        let id_key = (1u64 << 63) | 0xa900;
        let boot0 = 0x0240_0400u32;
        // P106-090 endpoint and root port 0000:00:1b.4 both have no DSN capability.
        let bridge = (1u64 << 63) | 0x001b_0400;
        let locator = (1u64 << 63) | 0x2301;

        // A DSN-capable card with an unreadable DSN is refused before any pin/slot;
        // a DSN-capable card behind an unverified (no-DSN) bridge is refused too.
        assert!(!reserve_pcie_gen2_recovery_for_owner_dsn(
            owner,
            id_key,
            PciDsnState::Unreadable,
            boot0,
            DEVICE,
            bridge,
            0,
            hook_get,
            hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner_dsn(
            owner,
            id_key,
            PciDsnState::Readable(BRIDGE_DSN),
            boot0,
            DEVICE,
            bridge,
            0,
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 0);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        // The no-DSN card still reserves a slot and module pin before the latch write.
        assert!(reserve_pcie_gen2_recovery_for_owner_dsn(
            owner,
            id_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            bridge,
            0,
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));

        // A failed teardown restore hands the record to the waiting state, pin held.
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(!reserved_pcie_gen2_recovery_for_owner(owner));

        // A different location/model/bridge or a DSN-capable card cannot adopt it.
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(9, id_key ^ 1, PciDsnState::Absent, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(9, id_key, PciDsnState::Absent, boot0 ^ 1, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(9, id_key, PciDsnState::Absent, boot0, DEVICE, bridge ^ 0x40),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(9, id_key, PciDsnState::Readable(BRIDGE_DSN), boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));

        // The same location/model/bridge adopts once for restoration; the pin moves.
        let adopter = 0x7222_3333_4444_5555u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(adopter, id_key, PciDsnState::Absent, boot0, DEVICE, bridge),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(reserved_pcie_gen2_recovery_for_owner(adopter));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(10, id_key, PciDsnState::Absent, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));

        // Confirmed restore releases the slot and its single module pin.
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(adopter, id_key, PciDsnState::Absent, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));

        // An unpinnable module refuses without state change.
        assert!(!reserve_pcie_gen2_recovery_for_owner_dsn(
            owner + 1,
            id_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            bridge,
            0,
            hook_get_refuse,
            hook_put
        ));
    }

    #[test]
    fn waiting_record_restore_rule_and_bridge_gate_fail_closed() {
        let _serial = serial();
        let backup = sample(0).backup;
        let candidate = WaitingGen2AtOtherAddress {
            owner_gen: 1,
            generation: 1,
            bdf_key: (1u64 << 63) | 0x9900,
            dsn: 0x1122_3344_5566_7788,
            boot0: 0x0240_0400,
            device: DEVICE,
            upstream_key: (1u64 << 63) | 0x001b_0400,
            upstream_locator: (1u64 << 63) | 0x2301,
            upstream_dsn: 0,
            upstream_restored: false,
            upstream_tls: 4,
            gpu_tls: 1,
            orig_speed: 1,
            backup,
        };
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 4, true, false),
            Gen2RetireVerdict::CardUnrestored
        );
        assert_eq!(
            verify_gen2_retirement(&candidate, 2, 4, true, true),
            Gen2RetireVerdict::CardUnrestored
        );
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 4, true, true),
            Gen2RetireVerdict::Retire
        );
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 4, false, true),
            Gen2RetireVerdict::BridgeUnverifiable
        );
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 1, true, true),
            Gen2RetireVerdict::BridgeUnverifiable
        );
        let mut restored = candidate;
        restored.upstream_restored = true;
        assert_eq!(
            verify_gen2_retirement(&restored, 1, 0, false, true),
            Gen2RetireVerdict::Retire
        );
        restored.upstream_tls = 0;
        restored.upstream_restored = false;
        assert_eq!(
            verify_gen2_retirement(&restored, 1, 0, false, true),
            Gen2RetireVerdict::Retire
        );

        // Residual bridge obligation gate: any remaining obligation fails closed.
        assert_eq!(
            bridge_obligation_gate_state(false, false),
            Gen2BridgeObligationState::NothingPending
        );
        assert_eq!(
            bridge_obligation_gate_state(true, false),
            Gen2BridgeObligationState::Restored
        );
        assert_eq!(
            bridge_obligation_gate_state(true, true),
            Gen2BridgeObligationState::Failed
        );
        assert_eq!(
            bridge_obligation_gate_state(false, true),
            Gen2BridgeObligationState::Failed
        );
    }

    #[test]
    fn partial_restore_keeps_bridge_pair_and_marks_port_only_when_confirmed() {
        let mut retained = sample((1u64 << 63) | 0x001b_0400);
        retained.upstream_locator = (1u64 << 63) | 0x2301;
        let failed = waiting_gen2_record_after_partial_restore(retained, true, false);
        assert!(!failed.upstream_restored);
        assert_eq!(failed.upstream_tls, 4);
        assert_eq!(failed.upstream_locator, retained.upstream_locator);
        let bar0_only = waiting_gen2_record_after_partial_restore(retained, false, true);
        assert!(!bar0_only.upstream_restored);
        assert_eq!(bar0_only.upstream_tls, 4);
        let done = waiting_gen2_record_after_partial_restore(retained, true, true);
        assert!(done.upstream_restored);
    }
}
