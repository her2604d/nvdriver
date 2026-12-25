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
    fn nv_rs_gpu_module_init_committed() -> bool;
    fn nv_rs_is_runtime_kthread() -> bool;
    fn nv_rs_pci_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_write32_unless_suspend_revoked(pci: *mut c_void, offset: u64, value: u32) -> i32;
    fn nv_rs_pci_dsn(pci: *mut c_void) -> u64;
    fn nv_rs_pci_dsn_capable(pci: *mut c_void) -> i32;
    fn nv_rs_pci_upstream_bridge_key(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_bridge_locator(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_bridge_dsn(pci: *mut c_void) -> u64;
    fn nv_rs_pci_upstream_bridge_dsn_capable(pci: *mut c_void) -> i32;
    fn nv_rs_pci_link_get_target_gen(pci: *mut c_void, gpu_tls: *mut u32, upstream_tls: *mut u32) -> i32;
    fn nv_rs_pci_link_set_target_and_retrain(pci: *mut c_void, gpu_tls: u32, upstream_tls: u32) -> i32;
    fn nv_rs_pci_link_restore_target_and_retrain(pci: *mut c_void, gpu_tls: u32, upstream_tls: u32) -> i32;
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColdPostDmaExit {
    Completed(Result<(), i32>),
    Retained,
    Precondition(i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevinitProgress {
    Fresh,
    Idle,
    LaunchIncomplete,
    PostUnconfirmed,
    BusPending,
    DmaRetained,
}

/// Pending GV100 PMU VOLT rollback state when an operator-requested `v100_p0_volt_uv`
/// override raised the LOGIC rail and teardown could not safely finish stepping it back
/// down to `target_uv` (e.g. because P0 clock restore stayed incomplete or a PMU RPC failed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingPmuVoltRestore {
    pub cur_uv: u32,
    pub target_uv: u32,
}

/// Pending GP104 LS PMU I2C runtime ownership or Falcon recovery state when
/// startup or park exit could not confirm SEC2 retirement, PMU stop/reset,
/// PRAMIN restoration, or WPR1 unlock.
///
/// Stored in compact scalar fields (`32` bytes) so `Cell` reads/writes never
/// trigger LLVM `memcpy` emission in the kernel object.
#[derive(Clone, Copy, Default)]
pub(crate) struct Gp104PmuI2cRecovery {
    pub sec2_root: u64,
    pramin_restore: u64,
    sec2_saved_irq: u32,
    sec2_completion: u32,
    flags: u16,
}

impl Gp104PmuI2cRecovery {
    const WPR_UNRESOLVED: u16 = 1 << 0;
    const PMU_UNRESOLVED: u16 = 1 << 1;
    const PRAMIN_VALID: u16 = 1 << 2;
    const SEC2_PRESENT: u16 = 1 << 3;
    const SEC2_SUBMITTED: u16 = 1 << 4;
    const SEC2_RUNNING: u16 = 1 << 5;
    const SEC2_MAPPED: u16 = 1 << 6;
    const SEC2_PINNED: u16 = 1 << 7;
    const SEC2_SPACE: u16 = 1 << 8;
    const SEC2_INSTANCE: u16 = 1 << 9;
    const SEC2_IRQ_RESTORED: u16 = 1 << 10;
    const SEC2_HAS_SAVED_IRQ: u16 = 1 << 11;
    const SEC2_HAS_COMPLETION: u16 = 1 << 12;
    /// This driver acquired WPR1 and has not yet confirmed its release. A locked
    /// WPR1 without this flag belongs to someone else (e.g. a pre-existing or
    /// foreign owner) and must never be torn down by this driver.
    const WPR_OWNED: u16 = 1 << 13;
    /// The recovery work was recorded before this binding observed POST complete
    /// (or with an unknown baseline). A later clear `REG_DEVINIT_COMPLETED` bit
    /// alone is then not evidence that a reset occurred after the recorded
    /// work, so verified-reset retirement must leave the record for cleanup.
    const RESET_EVIDENCE_REQUIRED: u16 = 1 << 14;
    /// A cold-POST or ACR-unload DMA context is still retained on this binding
    /// and has not yet been drained by `close_dma()`.
    const DMA_RETAINED: u16 = 1 << 15;

    #[inline(always)]
    const fn flag(self, bit: u16) -> bool {
        self.flags & bit != 0
    }

    #[inline(always)]
    fn set_flag(&mut self, bit: u16, value: bool) {
        if value {
            self.flags |= bit;
        } else {
            self.flags &= !bit;
        }
    }

    pub(crate) const fn is_clean(self) -> bool {
        self.flags
            & (Self::WPR_UNRESOLVED
                | Self::WPR_OWNED
                | Self::PMU_UNRESOLVED
                | Self::PRAMIN_VALID
                | Self::SEC2_PRESENT
                | Self::DMA_RETAINED)
            == 0
    }

    pub(crate) const fn wpr_unresolved(self) -> bool {
        self.flag(Self::WPR_UNRESOLVED)
    }

    pub(crate) fn set_wpr_unresolved(&mut self, value: bool) {
        self.set_flag(Self::WPR_UNRESOLVED, value);
    }

    /// True only when this driver acquired WPR1 and still owes its release.
    /// A locked WPR1 with a clean (or unowned) record is a foreign/pre-existing
    /// region that this driver must leave untouched.
    pub(crate) const fn wpr_owned(self) -> bool {
        self.flag(Self::WPR_OWNED)
    }

    pub(crate) fn set_wpr_owned(&mut self, value: bool) {
        self.set_flag(Self::WPR_OWNED, value);
    }

    /// True when the record was created without observing a completed POST, so
    /// a clear Devinit word at the successor does not prove a new reset.
    pub(crate) const fn requires_reset_evidence(self) -> bool {
        self.flag(Self::RESET_EVIDENCE_REQUIRED)
    }

    pub(crate) fn set_reset_evidence_required(&mut self, value: bool) {
        self.set_flag(Self::RESET_EVIDENCE_REQUIRED, value);
    }

    pub(crate) const fn dma_retained(self) -> bool {
        self.flag(Self::DMA_RETAINED)
    }

    pub(crate) fn set_dma_retained(&mut self, value: bool) {
        self.set_flag(Self::DMA_RETAINED, value);
    }

    /// Records or clears the complete WPR1 ownership obligation together so
    /// ownership and unresolved state can never drift apart.
    pub(crate) fn set_wpr_obligation(&mut self, owned: bool) {
        self.set_wpr_owned(owned);
        self.set_wpr_unresolved(owned);
    }

    pub(crate) const fn pmu_unresolved(self) -> bool {
        self.flag(Self::PMU_UNRESOLVED)
    }

    pub(crate) fn set_pmu_unresolved(&mut self, value: bool) {
        self.set_flag(Self::PMU_UNRESOLVED, value);
    }

    pub(crate) const fn pramin_restore(self) -> Option<u64> {
        if self.flag(Self::PRAMIN_VALID) {
            Some(self.pramin_restore)
        } else {
            None
        }
    }

    pub(crate) fn set_pramin_restore(&mut self, value: Option<u64>) {
        match value {
            Some(base) => {
                self.pramin_restore = base;
                self.set_flag(Self::PRAMIN_VALID, true);
            }
            None => {
                self.pramin_restore = 0;
                self.set_flag(Self::PRAMIN_VALID, false);
            }
        }
    }

    pub(crate) const fn has_sec2_state(self) -> bool {
        self.flag(Self::SEC2_PRESENT)
    }

    pub(crate) fn sec2_state(self) -> Option<nv_rs_core::gpu::gp106_sec2_run::State> {
        if !self.flag(Self::SEC2_PRESENT) {
            return None;
        }
        let mut st = nv_rs_core::gpu::gp106_sec2_run::State::new();
        st.submitted = self.flag(Self::SEC2_SUBMITTED);
        st.resources.running = self.flag(Self::SEC2_RUNNING);
        st.resources.mapped = self.flag(Self::SEC2_MAPPED);
        st.resources.pinned = self.flag(Self::SEC2_PINNED);
        st.resources.space = self.flag(Self::SEC2_SPACE);
        st.resources.instance = self.flag(Self::SEC2_INSTANCE);
        st.irq_restored = self.flag(Self::SEC2_IRQ_RESTORED);
        st.saved_irq = self
            .flag(Self::SEC2_HAS_SAVED_IRQ)
            .then_some(self.sec2_saved_irq);
        st.completion = self
            .flag(Self::SEC2_HAS_COMPLETION)
            .then_some(nv_rs_abi::NvStatus(self.sec2_completion));
        Some(st)
    }

    pub(crate) fn set_sec2_state(&mut self, state: Option<&nv_rs_core::gpu::gp106_sec2_run::State>) {
        self.flags &= !(Self::SEC2_PRESENT
            | Self::SEC2_SUBMITTED
            | Self::SEC2_RUNNING
            | Self::SEC2_MAPPED
            | Self::SEC2_PINNED
            | Self::SEC2_SPACE
            | Self::SEC2_INSTANCE
            | Self::SEC2_IRQ_RESTORED
            | Self::SEC2_HAS_SAVED_IRQ
            | Self::SEC2_HAS_COMPLETION);
        self.sec2_saved_irq = 0;
        self.sec2_completion = 0;
        if let Some(st) = state {
            self.set_flag(Self::SEC2_PRESENT, true);
            self.set_flag(Self::SEC2_SUBMITTED, st.submitted);
            self.set_flag(Self::SEC2_RUNNING, st.resources.running);
            self.set_flag(Self::SEC2_MAPPED, st.resources.mapped);
            self.set_flag(Self::SEC2_PINNED, st.resources.pinned);
            self.set_flag(Self::SEC2_SPACE, st.resources.space);
            self.set_flag(Self::SEC2_INSTANCE, st.resources.instance);
            self.set_flag(Self::SEC2_IRQ_RESTORED, st.irq_restored);
            if let Some(irq) = st.saved_irq {
                self.sec2_saved_irq = irq;
                self.set_flag(Self::SEC2_HAS_SAVED_IRQ, true);
            }
            if let Some(status) = st.completion {
                self.sec2_completion = status.0;
                self.set_flag(Self::SEC2_HAS_COMPLETION, true);
            }
        } else {
            self.sec2_root = 0;
        }
    }

    pub(crate) fn merge_from(&mut self, extra: Self) {
        if !self.has_sec2_state() && extra.has_sec2_state() {
            const SEC2_MASK: u16 = Gp104PmuI2cRecovery::SEC2_PRESENT
                | Gp104PmuI2cRecovery::SEC2_SUBMITTED
                | Gp104PmuI2cRecovery::SEC2_RUNNING
                | Gp104PmuI2cRecovery::SEC2_MAPPED
                | Gp104PmuI2cRecovery::SEC2_PINNED
                | Gp104PmuI2cRecovery::SEC2_SPACE
                | Gp104PmuI2cRecovery::SEC2_INSTANCE
                | Gp104PmuI2cRecovery::SEC2_IRQ_RESTORED
                | Gp104PmuI2cRecovery::SEC2_HAS_SAVED_IRQ
                | Gp104PmuI2cRecovery::SEC2_HAS_COMPLETION;
            self.flags = (self.flags & !SEC2_MASK) | (extra.flags & SEC2_MASK);
            self.sec2_saved_irq = extra.sec2_saved_irq;
            self.sec2_completion = extra.sec2_completion;
            self.sec2_root = extra.sec2_root;
        }
        self.flags |= extra.flags
            & (Self::WPR_UNRESOLVED
                | Self::WPR_OWNED
                | Self::PMU_UNRESOLVED
                | Self::RESET_EVIDENCE_REQUIRED
                | Self::DMA_RETAINED);
        if !self.flag(Self::PRAMIN_VALID) && extra.flag(Self::PRAMIN_VALID) {
            self.pramin_restore = extra.pramin_restore;
            self.set_flag(Self::PRAMIN_VALID, true);
        }
    }

    #[inline(never)]
    fn write_into_slot(&self, dst: &mut Self) {
        dst.sec2_root = self.sec2_root;
        dst.pramin_restore = self.pramin_restore;
        dst.sec2_saved_irq = self.sec2_saved_irq;
        dst.sec2_completion = self.sec2_completion;
        dst.flags = self.flags;
    }

    #[inline(never)]
    fn clear(&mut self) {
        self.sec2_root = 0;
        self.pramin_restore = 0;
        self.sec2_saved_irq = 0;
        self.sec2_completion = 0;
        self.flags = 0;
    }
}

pub struct KernelGpu {
    // One base reference belongs to the PCI driver until removal's last action.
    lifetime: AtomicU32,
    pm: PmState,
    cleanup: Option<Cleanup>,
    pci: NonNull<c_void>,
    dma: Option<LinuxDma>,
    retained_devinit_dma: Cell<Option<LinuxDma>>,
    retained_unload_dma: Cell<Option<LinuxDma>>,
    devinit_progress: Cell<DevinitProgress>,
    gp104_owner_gen: u64,
    gp104_silicon_uuid: Cell<Option<[u8; 16]>>,
    gp104_slot_owned: Cell<bool>,
    gp104_reset_checked: Cell<bool>,
    // Last valid Devinit POST bit observed by this binding, captured before any
    // recovery state is created so retirement can require reset evidence.
    gp104_devinit_posted: Cell<Option<bool>>,
    gp104_pmu_i2c_recovery: Cell<Gp104PmuI2cRecovery>,
    boot: BootRegisters,
    device: u16,
    architecture: u32,
    implementation: u32,
    pci_identity: Option<PciIdentity>,
    pci_dsn: u64,
    // Only the actual operation mutex grants mutable access while leases live.
    // The opaque CPU graph contains no GpuLease back to its own containing GPU.
    software: UnsafeCell<Option<SoftwareOwner>>,
    // Retained stock GP100 HBMPLL coefficient (0 = no pending restore) so a failed
    // shutdown restore or unverified tune cannot drop the factory baseline across opens.
    gp100_hbm_baseline: AtomicU32,
    // Monotonic owner generation & verified 128-bit silicon fuse UUID for GV100
    // cross-rebind P0/VOLT recovery authority.
    gv100_owner_gen: u64,
    gv100_silicon_uuid: Cell<Option<[u8; 16]>>,
    gv100_slot_owned: Cell<bool>,
    // This binding observed a valid Devinit word proving a cold reset; keep the
    // fact until removal so a later UUID read cannot import superseded state.
    gv100_verified_cold_reset_seen: Cell<bool>,
    // Retained GV100 P0 baseline and/or pending PMU VOLT rollback when a session teardown
    // could not confirm full restoration, so a subsequent session or device removal can retry.
    retained_gv100_p0: Cell<Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>>,
    retained_gv100_pmu_volt: Cell<Option<PendingPmuVoltRestore>>,
    retained_gv100_idle_pcie_gen: Cell<Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>>,
    // Per-instance Gen2 declaration-latch recovery record (BAR0 backup, original target
    // speeds, pre-latch effective speed). Dropped with this GPU instance, so a rebind at
    // the same PCI address after removal cannot reuse a stale snapshot.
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
/// System resume failed before restoring hardware to D0 (device remained in D3hot);
/// preserves suspended state and `restart_runtime` intent so either a subsequent
/// system resume or a runtime PM wakeup retries power-on cleanly.
pub const PM_FLAG_RESUME_FAILED: u32 = 1 << 4;

/// Resume output flag bits returned to the Linux PCI PM adapter.
pub const PM_RESUME_FLAG_FROM_HIBERNATE: u32 = 1 << 0;
pub const PM_RESUME_FLAG_RESTART_RUNTIME: u32 = 1 << 1;
pub const PM_RESUME_FLAG_FROM_SYSTEM: u32 = 1 << 2;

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

    pub fn has_resume_failed(&self) -> bool {
        self.flags() & PM_FLAG_RESUME_FAILED != 0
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
            if cur & PM_FLAG_RESUME_FAILED != 0 && self.suspend_count.load(Ordering::Acquire) == 0 {
                let mut next = cur & !PM_FLAG_RESUME_FAILED;
                if matches!(action, PmAction::Hibernate) {
                    next |= PM_FLAG_HIBERNATED;
                }
                if runtime_was_active {
                    next |= PM_FLAG_RUNTIME_ENGINES_SAVED;
                }
                self.flags.store(next, Ordering::Release);
                return Ok(SuspendDecision::Nested);
            }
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

    /// Records that a system resume failed before restoring hardware to D0 (leaving
    /// the GPU in D3hot). Keeps `PM_FLAG_SUSPENDED`, `PM_FLAG_HIBERNATED`, and
    /// `PM_FLAG_RUNTIME_ENGINES_SAVED` intact while setting `PM_FLAG_RESUME_FAILED`
    /// so either a subsequent system resume or a runtime PM wakeup retries power-on.
    pub fn fail_resume(&self) {
        let _ = self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur & PM_FLAG_SUSPENDED != 0 {
                    Some(cur | PM_FLAG_RESUME_FAILED)
                } else {
                    None
                }
            });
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

    /// Begins RTD3 dynamic runtime resume (`rm_transition_dynamic_power(enter=false)`).
    /// Preserves `PM_FLAG_RUNTIME_SUSPENDED` (or failed system-resume
    /// `PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED`) and `PM_FLAG_RUNTIME_ENGINES_SAVED`
    /// until [`Self::finish_runtime_resume`] commits the transition after PCI power-on
    /// and retained-DMA recovery succeed.
    pub fn begin_runtime_resume(&self) -> RuntimeResumeDecision {
        let cur = self.flags.load(Ordering::Acquire);
        let failed_sys_resume = cur & (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED)
            == (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED)
            && self.suspend_count.load(Ordering::Acquire) == 0;
        if !failed_sys_resume
            && (cur & PM_FLAG_SUSPENDED != 0 || cur & PM_FLAG_RUNTIME_SUSPENDED == 0)
        {
            return RuntimeResumeDecision::Noop;
        }
        let restart_runtime = cur & PM_FLAG_RUNTIME_ENGINES_SAVED != 0;
        RuntimeResumeDecision::Perform { restart_runtime }
    }

    /// Commits a runtime resume begun by [`Self::begin_runtime_resume`] after hardware
    /// power-on and retained-DMA recovery have succeeded.
    pub fn finish_runtime_resume(&self) {
        let suspend_count_zero = self.suspend_count.load(Ordering::Acquire) == 0;
        if self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let normal_rtd3 =
                    cur & PM_FLAG_SUSPENDED == 0 && cur & PM_FLAG_RUNTIME_SUSPENDED != 0;
                let failed_sys_resume = suspend_count_zero
                    && cur & (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED)
                        == (PM_FLAG_SUSPENDED | PM_FLAG_RESUME_FAILED);
                if normal_rtd3 || failed_sys_resume {
                    Some(0)
                } else {
                    None
                }
            })
            .is_ok()
        {
            self.transitions.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Mirrors 580.178.04 `rm_transition_dynamic_power(enter=false)` (`0x6ee4ee0`).
    /// Commits the transition immediately; callers that can fail and leave the device
    /// in D3hot (such as retained-DMA recovery in `nv_rs_pmops_runtime_resume`) must
    /// use [`Self::begin_runtime_resume`] + [`Self::finish_runtime_resume`].
    pub fn runtime_resume(&self) -> RuntimeResumeDecision {
        let decision = self.begin_runtime_resume();
        if matches!(decision, RuntimeResumeDecision::Perform { .. }) {
            self.finish_runtime_resume();
        }
        decision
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
const MANAGED: u32 = 1 << 29;
const REMOVED: u32 = 1 << 30;
const CLOSED: u32 = 1 << 31;
const REFERENCES: u32 = MANAGED - 1;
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
                    || state & MANAGED == 0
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
                    } else if state & REFERENCES == REFERENCES {
                        -75
                    } else {
                        -95
                    },
                );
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
    /// Whether this GPU instance still holds a Gen2 declaration-latch recovery record.
    pub(crate) fn pcie_gen2_backup_pending(&self) -> bool {
        unsafe { (*self.raw.as_ptr()).pcie_gen2_retained.get().is_some() }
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
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe {
            (&*ptr::addr_of!((*self.raw.as_ptr()).lifetime)).load(Ordering::Acquire)
                & (REMOVED | CLOSED)
                != 0
        }
    }
    pub(crate) fn gp104_pmu_i2c_recovery(&self) -> Gp104PmuI2cRecovery {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*self.raw.as_ptr()).gp104_pmu_i2c_recovery.get() }
    }
    pub(crate) fn has_gp104_recovery_or_waiting(&self) -> bool {
        // SAFETY: `self.raw` points to a valid live `KernelGpu` whose `boot` fields are immutable after prepare.
        let boot0 = unsafe { (*self.raw.as_ptr()).boot.boot0 };
        if !is_gp10x_pmu_i2c_boot0(boot0) {
            return false;
        }
        let (local_pending, owner_gen) = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
            unsafe {
                let gpu = &*self.raw.as_ptr();
                (
                    !gpu.gp104_pmu_i2c_recovery.get().is_clean(),
                    gpu.gp104_owner_gen,
                )
            }
        };
        local_pending || has_any_other_or_waiting_gp104_recovery(owner_gen)
    }
    pub(crate) fn retain_gp104_pmu_i2c_recovery(&self, extra: Gp104PmuI2cRecovery) {
        if extra.is_clean() {
            return;
        }
        let gpu = self.raw.as_ptr();
        let need_reserve = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            let (slot_owned, owner_gen, mut rec) = unsafe {
                (
                    (*gpu).gp104_slot_owned.get(),
                    (*gpu).gp104_owner_gen,
                    (*gpu).gp104_pmu_i2c_recovery.get(),
                )
            };
            rec.merge_from(extra);
            if unsafe { (*gpu).gp104_devinit_posted.get() } != Some(true) {
                rec.set_reset_evidence_required(true);
            }
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            unsafe { (*gpu).gp104_pmu_i2c_recovery.set(rec) };
            if slot_owned {
                update_gp104_recovery_for_owner_locked(owner_gen, rec);
                false
            } else {
                true
            }
        };
        if need_reserve {
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
            let uuid = unsafe { read_or_cached_gp104_silicon_uuid(gpu) };
            if let Some(u) = uuid {
                // SAFETY: `gpu.boot.boot0` and `gpu.gp104_owner_gen` are immutable for the live lease.
                let (boot0, owner_gen) = unsafe { ((*gpu).boot.boot0, (*gpu).gp104_owner_gen) };
                let (ok, waiting) = reserve_gp104_recovery_slot_for_owner(u, boot0, owner_gen);
                if ok {
                    let _guard = Gp104RetentionGuard::lock();
                    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
                    let mut rec = unsafe {
                        (*gpu).gp104_slot_owned.set(true);
                        (*gpu).gp104_pmu_i2c_recovery.get()
                    };
                    if let Some(prev) = waiting {
                        rec.merge_from(prev);
                        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
                        unsafe { (*gpu).gp104_pmu_i2c_recovery.set(rec) };
                    }
                    update_gp104_recovery_for_owner_locked(owner_gen, rec);
                }
            }
        }
    }
    pub(crate) fn release_gp104_recovery_if_clean(&self) {
        let gpu = self.raw.as_ptr();
        let need_put = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            let (is_clean, was_owned, owner_gen) = unsafe {
                (
                    (*gpu).gp104_pmu_i2c_recovery.get().is_clean(),
                    (*gpu).gp104_slot_owned.get(),
                    (*gpu).gp104_owner_gen,
                )
            };
            if !is_clean || !was_owned {
                return;
            }
            // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&self`.
            unsafe { (*gpu).gp104_slot_owned.set(false) };
            release_clean_gp104_slot_locked(owner_gen)
        };
        if need_put {
            // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
            unsafe { nv_rs_gpu_module_put() };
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
    /// Whether a system or a runtime suspend has begun. Stock skips the PreOS start only for GC6 entry
    /// (GPU+69e4 = 1, 5e6ece) and does start it for standby and hibernate: stock divergence SD-141.
    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn suspending(&self) -> bool {
        // SAFETY: the lease behind this guard keeps the GPU alive, and `pm` is only read.
        let pm = unsafe { &*ptr::addr_of!((*self.registers.gpu.raw.as_ptr()).pm) };
        pm.is_suspended() || pm.is_runtime_suspended()
    }
    pub(crate) fn has_retained_dma_capacity(&self) -> bool {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this locked register guard.
        unsafe {
            let devinit = (*gpu).retained_devinit_dma.take();
            let has_devinit = devinit.is_none();
            (*gpu).retained_devinit_dma.set(devinit);
            if has_devinit {
                return true;
            }
            let unload = (*gpu).retained_unload_dma.take();
            let has_unload = unload.is_none();
            (*gpu).retained_unload_dma.set(unload);
            has_unload
        }
    }
    pub(crate) fn retain_devinit_dma(&mut self, dma: LinuxDma) {
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this locked register guard.
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            let prev = (*gpu).retained_devinit_dma.take();
            if prev.is_some() {
                (*gpu).retained_devinit_dma.set(prev);
                let prev_unload = (*gpu).retained_unload_dma.take();
                if prev_unload.is_some() {
                    (*gpu).retained_unload_dma.set(prev_unload);
                    // Preserve any unexpected third DMA context rather than calling Drop,
                    // which would leave its allocations unrecoverable.
                    core::mem::forget(dma);
                } else {
                    (*gpu).retained_unload_dma.set(Some(dma));
                }
            } else {
                (*gpu).retained_devinit_dma.set(Some(dma));
            }
            (*gpu).devinit_progress.set(DevinitProgress::DmaRetained);
            nv_rs_pci_retain_devinit_dma((*gpu).pci.as_ptr());
            let _guard = Gp104RetentionGuard::lock();
            let mut rec = (*gpu).gp104_pmu_i2c_recovery.get();
            rec.set_dma_retained(true);
            if (*gpu).gp104_devinit_posted.get() != Some(true) {
                rec.set_reset_evidence_required(true);
            }
            (*gpu).gp104_pmu_i2c_recovery.set(rec);
            if (*gpu).gp104_slot_owned.get() {
                update_gp104_recovery_for_owner_locked((*gpu).gp104_owner_gen, rec);
            }
        }
    }
    pub(crate) fn release_gp104_recovery_if_clean(&self) {
        self.registers.gpu.release_gp104_recovery_if_clean();
    }
    /// Runs `run` with a bus-master-capable cold-POST `LinuxDma` handle while enforcing
    /// retained-DMA capacity, optional GP104/GP106 recovery-slot reservation before DMA
    /// publication, clean-exit slot release, and durable DMA retention on incomplete teardown.
    pub(crate) fn with_gp104_cold_post_dma<F>(
        &mut self,
        track_recovery: bool,
        run: F,
    ) -> ColdPostDmaExit
    where
        F: FnOnce(&mut Self, &mut LinuxDma) -> Result<(), i32>,
    {
        if !self.has_retained_dma_capacity() {
            return ColdPostDmaExit::Precondition(-16);
        }
        if track_recovery {
            if let Err(err) = self.reserve_gp104_recovery_slot() {
                return ColdPostDmaExit::Precondition(err);
            }
        }
        let pci = self.registers.gpu.pci_token();
        // SAFETY: `pci` is derived from `self.registers.gpu`, a live bus-master-capable PCI token owned by `self`.
        let mut dma = match unsafe { LinuxDma::from_owned_pci(pci, 32) } {
            Ok(dma) => dma,
            Err(error) => {
                if track_recovery {
                    self.release_gp104_recovery_if_clean();
                }
                return ColdPostDmaExit::Precondition(error.0);
            }
        };
        let prev_progress = self.devinit_progress().get();
        if prev_progress == DevinitProgress::DmaRetained {
            self.devinit_progress().set(DevinitProgress::Idle);
        }
        let result = run(self, &mut dma);
        let attempt_retained = self.devinit_progress().get() == DevinitProgress::DmaRetained;
        if prev_progress == DevinitProgress::DmaRetained {
            self.devinit_progress().set(DevinitProgress::DmaRetained);
        }
        if !attempt_retained && dma.close_in_place().is_ok() {
            if result.is_ok() {
                self.record_gp104_devinit_posted(true);
            }
            if track_recovery {
                self.release_gp104_recovery_if_clean();
            }
            return ColdPostDmaExit::Completed(result);
        }
        self.retain_devinit_dma(dma);
        ColdPostDmaExit::Retained
    }
    #[cfg(test)]
    pub(crate) fn gp104_slot_owned(&self) -> bool {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*self.registers.gpu.raw.as_ptr()).gp104_slot_owned.get() }
    }
    #[cfg(test)]
    pub(crate) fn gp104_reset_checked(&self) -> bool {
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this locked register guard.
        unsafe { (*self.registers.gpu.raw.as_ptr()).gp104_reset_checked.get() }
    }
    pub(crate) fn gp104_pmu_i2c_recovery(&self) -> Gp104PmuI2cRecovery {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*self.registers.gpu.raw.as_ptr()).gp104_pmu_i2c_recovery.get() }
    }
    /// Record a successful cold POST as the current POST observation. Existing
    /// recovery records keep their own evidence flag; only obligations created
    /// after this observation use the refreshed posted baseline.
    pub(crate) fn record_gp104_devinit_posted(&self, posted: bool) {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe { (*gpu).gp104_devinit_posted.set(Some(posted)) }
    }
    pub(crate) fn set_gp104_pmu_i2c_recovery(&self, rec: Gp104PmuI2cRecovery) {
        let gpu = self.registers.gpu.raw.as_ptr();
        // If this binding has not observed Devinit yet, capture its current
        // POST state before latching any recovery obligation.
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe {
            if (*gpu).gp104_devinit_posted.get().is_none()
                && let Some(devinit_word) = read_verified_devinit_word((*gpu).pci.as_ptr())
            {
                (*gpu).gp104_devinit_posted.set(Some(
                    devinit_word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
                ));
            }
        }
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        unsafe {
            let mut rec = rec;
            if rec.is_clean() {
                rec.set_reset_evidence_required(false);
            } else if (*gpu).gp104_devinit_posted.get() != Some(true) {
                // Recording work without having observed POST complete cannot be
                // retired later by the same clear Devinit level.
                rec.set_reset_evidence_required(true);
            }
            (*gpu).gp104_pmu_i2c_recovery.set(rec);
            if (*gpu).gp104_slot_owned.get() {
                update_gp104_recovery_for_owner_locked((*gpu).gp104_owner_gen, rec);
            }
        }
    }
    pub(crate) fn reserve_gp104_recovery_slot(&mut self) -> Result<bool, i32> {
        let gpu = self.registers.gpu.raw.as_ptr();
        {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
            if unsafe { (*gpu).gp104_slot_owned.get() } {
                return Ok(false);
            }
        }
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
        let boot0 = unsafe { (*gpu).boot.boot0 };
        let owner_gen = unsafe { (*gpu).gp104_owner_gen };
        let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
            return Err(-5);
        };
        let (ok, waiting) = reserve_gp104_recovery_slot_for_owner(uuid, boot0, owner_gen);
        if !ok {
            return Err(-16);
        }
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        let imported = unsafe {
            (*gpu).gp104_slot_owned.set(true);
            let mut rec = (*gpu).gp104_pmu_i2c_recovery.get();
            let imported = waiting.as_ref().is_some_and(|prev| !prev.is_clean());
            if let Some(prev) = waiting {
                rec.merge_from(prev);
                (*gpu).gp104_pmu_i2c_recovery.set(rec);
            }
            update_gp104_recovery_for_owner_locked(owner_gen, rec);
            imported
        };
        Ok(imported)
    }
    pub(crate) fn gp104_slot_busy_for_same_die(&self) -> bool {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
        let boot0 = unsafe { (*gpu).boot.boot0 };
        let owner_gen = unsafe { (*gpu).gp104_owner_gen };
        let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
            return false;
        };
        has_other_reserved_gp104_recovery(uuid, boot0, owner_gen)
    }
    fn read_and_record_gp104_devinit_if_unchecked(&self) -> Result<Option<u32>, i32> {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this active `LockedGpuRegisters`.
        if unsafe { (*gpu).gp104_reset_checked.get() } {
            return Ok(None);
        }
        // SAFETY: `(*gpu).pci` is a valid live PCI token owned by this active `LockedGpuRegisters`.
        let Some(devinit_word) = (unsafe { read_verified_devinit_word((*gpu).pci.as_ptr()) }) else {
            return Err(-5);
        };
        self.record_gp104_devinit_posted(
            devinit_word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
        );
        Ok(Some(devinit_word))
    }

    /// Verifies cold-reset status (before any legacy programming runs) and claims any
    /// waiting GP104 recovery record belonging to this die, or blocks with `-EBUSY` (`-16`)
    /// while a removed-but-still-referenced owner still holds an active reservation on the
    /// same die. Distinguishes an unreadable silicon UUID or Devinit status (`Err(-5)`) from
    /// a confirmed non-match (`Ok(())`).
    pub(crate) fn check_or_claim_gp104_recovery(&mut self) -> Result<(), i32> {
        let gpu = self.registers.gpu.raw.as_ptr();
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        let boot0 = unsafe { (*gpu).boot.boot0 };
        if !is_gp10x_pmu_i2c_boot0(boot0) {
            return Ok(());
        }
        // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
        let owner_gen = unsafe { (*gpu).gp104_owner_gen };
        let (owned, local_pending, any_other_or_waiting) = {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
            unsafe {
                let gpu_ref = &*gpu;
                let slots = &*RETAINED_GP104_RECOVERY.0.get();
                (
                    gpu_ref.gp104_slot_owned.get(),
                    !gpu_ref.gp104_pmu_i2c_recovery.get().is_clean(),
                    slots.iter().any(|slot| {
                        slot.occupied
                            && (!slot.reserved
                                || (slot.owner_gen != owner_gen && !slot.recovery.is_clean()))
                    }),
                )
            }
        };
        if !any_other_or_waiting && !local_pending {
            // Latch the initial verified Devinit observation before any session can
            // create recovery state. Otherwise a later open with pending obligations
            // reads the same uncompleted POST word and mistakes it for a fresh cold
            // reset that superseded them.
            if self.read_and_record_gp104_devinit_if_unchecked()?.is_some() {
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
                unsafe { (*gpu).gp104_reset_checked.set(true) };
            }
            return Ok(());
        }
        let mut observed_uuid: Option<[u8; 16]> = None;
        if !owned && any_other_or_waiting {
            // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
            let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
                return Err(-5);
            };
            if has_other_reserved_gp104_recovery(uuid, boot0, owner_gen) {
                return Err(-16);
            }
            observed_uuid = Some(uuid);
        }
        if let Some(devinit_word) = self.read_and_record_gp104_devinit_if_unchecked()? {
            if is_verified_cold_reset_word(devinit_word) {
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
                let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
                    return Err(-5);
                };
                let view = gp104_verified_reset_view(Some(uuid), boot0, owner_gen);
                if view.other_reserved {
                    return Err(-16);
                }
                let local_unproven = {
                    // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                    unsafe { (*gpu).gp104_pmu_i2c_recovery.get().requires_reset_evidence() }
                };
                let unproven = (!view.retired && view.requires_reset_evidence) || local_unproven;
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                unsafe { (*gpu).gp104_reset_checked.set(true) };
                if !unproven {
                    let need_put = {
                        let _guard = Gp104RetentionGuard::lock();
                        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `_guard` and `gpu` is live for `&mut self`.
                        unsafe {
                            let prev = (*gpu).gp104_pmu_i2c_recovery.get();
                            let dma_retained =
                                (*gpu).devinit_progress.get() == DevinitProgress::DmaRetained
                                    || prev.dma_retained();
                            if dma_retained {
                                let mut rec = Gp104PmuI2cRecovery::default();
                                rec.set_dma_retained(true);
                                rec.set_reset_evidence_required(prev.requires_reset_evidence());
                                (*gpu).gp104_pmu_i2c_recovery.set(rec);
                                if (*gpu).gp104_slot_owned.get() {
                                    update_gp104_recovery_for_owner_locked(owner_gen, rec);
                                }
                                false
                            } else {
                                (*gpu)
                                    .gp104_pmu_i2c_recovery
                                    .set(Gp104PmuI2cRecovery::default());
                                if (*gpu).gp104_slot_owned.replace(false) {
                                    release_clean_gp104_slot_locked(owner_gen)
                                } else {
                                    false
                                }
                            }
                        }
                    };
                    if need_put {
                        // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
                        unsafe { nv_rs_gpu_module_put() };
                    }
                    return Ok(());
                }
                // Without reset evidence, keep the waiting record for cleanup by
                // the claim below instead of retiring and dropping its module pin.
            } else {
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                unsafe { (*gpu).gp104_reset_checked.set(true) };
            }
        }
        if !owned && any_other_or_waiting {
            let uuid = match observed_uuid {
                Some(uuid) => uuid,
                None => {
                    // SAFETY: `gpu` is a valid live `KernelGpu` pointer owned by this lease/register guard.
                    let Some(uuid) = (unsafe { read_or_cached_gp104_silicon_uuid(gpu) }) else {
                        return Err(-5);
                    };
                    uuid
                }
            };
            // Re-decide defer-or-claim from one locked same-die view instead of
            // reusing a waiting flag sampled before a concurrent handoff.
            if let Some(rec) = claim_or_defer_same_die_gp104_recovery(uuid, boot0, owner_gen)? {
                let _guard = Gp104RetentionGuard::lock();
                // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
                unsafe {
                    (*gpu).gp104_slot_owned.set(true);
                    let mut cur = (*gpu).gp104_pmu_i2c_recovery.get();
                    cur.merge_from(rec);
                    (*gpu).gp104_pmu_i2c_recovery.set(cur);
                }
            }
        }
        Ok(())
    }
    /// Retries claiming any waiting durable GV100 recovery record for this die if the
    /// probe-time fuse read failed transiently, without allocating a brand-new slot.
    pub(crate) fn try_claim_retained_gv100_recovery(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).gv100_slot_owned.get()
                || (*gpu).boot.boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100
                || !has_any_waiting_gv100_recovery()
            {
                return;
            }
            let uuid = read_or_cached_gv100_silicon_uuid(gpu);
            retire_waiting_after_late_uuid_if_verified_reset(
                (*gpu).gv100_verified_cold_reset_seen.get(),
                (*gpu).gv100_slot_owned.get(),
                uuid,
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
                real_gv100_module_put,
            );
            let (p0, volt, pcie, claimed) = claim_retained_gv100_recovery_payload_on_probe(
                uuid,
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
            );
            if claimed {
                (*gpu).gv100_slot_owned.set(true);
                if p0.is_some() && (*gpu).retained_gv100_p0.get().is_none() {
                    (*gpu).retained_gv100_p0.set(p0);
                }
                if volt.is_some() && (*gpu).retained_gv100_pmu_volt.get().is_none() {
                    (*gpu).retained_gv100_pmu_volt.set(volt);
                }
                if pcie.is_some() && (*gpu).retained_gv100_idle_pcie_gen.get().is_none() {
                    (*gpu).retained_gv100_idle_pcie_gen.set(pcie);
                }
            }
        }
    }
    /// Secures a verified 128-bit hardware silicon identity and reserves recovery capacity
    /// in `RETAINED_GV100_RECOVERY` BEFORE any GV100 P0 clock or PMU VOLT write.
    ///
    /// Returns `false` if this card's silicon UUID cannot be verified or all 32 recovery
    /// slots are occupied by other GPUs; callers must leave the GPU untuned on `false`.
    pub(crate) fn reserve_gv100_recovery_slot(&mut self) -> bool {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).boot.boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
                return false;
            }
            if (*gpu).gv100_slot_owned.get() {
                return is_gv100_slot_owned_by((*gpu).gv100_owner_gen);
            }
            let Some(uuid) = read_or_cached_gv100_silicon_uuid(gpu) else {
                return false;
            };
            retire_waiting_after_late_uuid_if_verified_reset(
                (*gpu).gv100_verified_cold_reset_seen.get(),
                (*gpu).gv100_slot_owned.get(),
                Some(uuid),
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
                real_gv100_module_put,
            );
            let (ok, p0, volt, pcie) = reserve_gv100_recovery_payload_for_owner(
                uuid,
                (*gpu).boot.boot0,
                (*gpu).gv100_owner_gen,
            );
            if ok {
                (*gpu).gv100_slot_owned.set(true);
                if p0.is_some() && (*gpu).retained_gv100_p0.get().is_none() {
                    (*gpu).retained_gv100_p0.set(p0);
                }
                if volt.is_some() && (*gpu).retained_gv100_pmu_volt.get().is_none() {
                    (*gpu).retained_gv100_pmu_volt.set(volt);
                }
                if pcie.is_some() && (*gpu).retained_gv100_idle_pcie_gen.get().is_none() {
                    (*gpu).retained_gv100_idle_pcie_gen.set(pcie);
                }
            }
            ok
        }
    }
    /// Releases a clean GV100 recovery reservation (and its `THIS_MODULE` pin) once
    /// teardown has confirmed that both P0 clocks and PMU VOLT are back at baseline.
    /// Leaves the slot and module pin intact if any P0 or PMU VOLT recovery remains pending.
    #[inline(never)]
    pub(crate) fn release_clean_gv100_recovery_slot(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if !(*gpu).gv100_slot_owned.get()
                || (*gpu).retained_gv100_p0.get().is_some()
                || (*gpu).retained_gv100_pmu_volt.get().is_some()
                || (*gpu).retained_gv100_idle_pcie_gen.get().is_some()
            {
                return;
            }
            handoff_gv100_recovery_at_removal((*gpu).gv100_owner_gen, None, None, None);
            (*gpu).gv100_slot_owned.set(false);
        }
    }
    /// Retires any superseded GV100 recovery record (and releases its `THIS_MODULE` pin)
    /// for this verified physical die after a hardware cold reset (`REG_DEVINIT_COMPLETED`
    /// bit 1 observed clear before Devinit).
    #[cfg(not(nv_rs_edu_guest))]
    #[inline(never)]
    pub(crate) fn retire_gv100_recovery_after_verified_reset(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).boot.boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
                return;
            }
            if !(*gpu).gv100_slot_owned.get() {
                if !has_any_waiting_gv100_recovery() {
                    return;
                }
                let uuid = read_or_cached_gv100_silicon_uuid(gpu);
                retire_waiting_gv100_recovery_after_verified_reset(
                    uuid,
                    (*gpu).boot.boot0,
                    (*gpu).gv100_owner_gen,
                );
                return;
            }
            (*gpu).retained_gv100_p0.set(None);
            (*gpu).retained_gv100_pmu_volt.set(None);
            (*gpu).retained_gv100_idle_pcie_gen.set(None);
            self.release_clean_gv100_recovery_slot();
        }
    }
    pub(crate) fn mark_gv100_verified_cold_reset_seen(&mut self) {
        // SAFETY: the register guard retains a live GPU lease and serializes this state update.
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            if (*gpu).boot.boot0 == nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
                (*gpu).gv100_verified_cold_reset_seen.set(true);
            }
        }
    }
    pub(crate) fn retained_gv100_p0(&self) -> Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State> {
        unsafe { (*self.registers.gpu.raw.as_ptr()).retained_gv100_p0.get() }
    }
    pub(crate) fn retain_gv100_p0(&mut self, saved: nv_rs_core::gpu::gv100_p0_boost::SavedP0State) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_p0.set(Some(saved));
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn clear_retained_gv100_p0(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_p0.set(None);
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn retained_gv100_pmu_volt(&self) -> Option<PendingPmuVoltRestore> {
        unsafe {
            (*self.registers.gpu.raw.as_ptr())
                .retained_gv100_pmu_volt
                .get()
        }
    }
    pub(crate) fn retain_gv100_pmu_volt(&mut self, pending: PendingPmuVoltRestore) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_pmu_volt.set(Some(pending));
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn clear_retained_gv100_pmu_volt(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_pmu_volt.set(None);
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn retained_gv100_idle_pcie_gen(
        &self,
    ) -> Option<nv_rs_core::gpu::pcie_bif::PcieSpeed> {
        unsafe {
            (*self.registers.gpu.raw.as_ptr())
                .retained_gv100_idle_pcie_gen
                .get()
        }
    }
    pub(crate) fn retain_gv100_idle_pcie_gen(
        &mut self,
        speed: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    ) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_idle_pcie_gen.set(Some(speed));
            sync_durable_gv100_recovery(gpu);
        }
    }
    pub(crate) fn clear_retained_gv100_idle_pcie_gen(&mut self) {
        unsafe {
            let gpu = self.registers.gpu.raw.as_ptr();
            (*gpu).retained_gv100_idle_pcie_gen.set(None);
            sync_durable_gv100_recovery(gpu);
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
                gpu.gv100_owner_gen,
                gp100_bdf_key(id),
                dsn,
                gpu.boot.boot0,
                gpu.device,
                upstream_key,
                bridge_dsn,
                real_gv100_module_get,
                real_gv100_module_put,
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
                (*raw).gv100_owner_gen,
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
            if reserved_pcie_gen2_recovery_for_owner(gpu.gv100_owner_gen)
                && !store_pcie_gen2_recovery_for_owner(gpu.gv100_owner_gen, &retained)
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
                gpu.gv100_owner_gen,
                real_gv100_module_put,
            );
        }
    }
    pub(crate) fn clear_pcie_gen2_retained(&mut self) {
        unsafe {
            let gpu = &*self.registers.gpu.raw.as_ptr();
            gpu.pcie_gen2_retained.set(None);
            let _ = release_pcie_gen2_recovery_for_owner(
                gpu.gv100_owner_gen,
                real_gv100_module_put,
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
                    if retire_waiting_gen2_slot(&candidate, real_gv100_module_put) {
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
                                nv_rs_bringup_note(pci, 0x4c47_0025, 5);
                                return if retire_waiting_gen2_slot(
                                    &candidate,
                                    real_gv100_module_put,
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
                        handoff_waiting_gen2_bridge(&candidate, real_gv100_module_put);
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
                    real_gv100_module_put,
                );
            }
            if let WaitingBridgeLookup::Pending(candidate) = waiting {
                if !mark_waiting_gen2_bridge_restored(&candidate, real_gv100_module_put) {
                    return Gen2BridgeObligationState::Failed;
                }
                restored = true;
            }
            // A newer obligation recorded on this bridge after the snapshot (for
            // example, another GPU completed G1 and a later removal recorded G2)
            // must fail the gate closed rather than report NothingPending.
            let remaining = {
                let guard = Gv100RetentionGuard::lock();
                bridge_has_pending_gen2_recovery_locked(&guard, bridge_key)
            };
            let state = bridge_obligation_gate_state(restored, remaining);
            if state == Gen2BridgeObligationState::Restored {
                // Confirmation is only emitted after recovery actually completed
                // (targets read back restored and the link settled at the saved speed)
                // and no obligation remains for this bridge.
                // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
                nv_rs_bringup_note(pci, 0x4c47_0025, 5);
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
    pub fn write_unless_suspend_revoked(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.registers.write_unless_suspend_revoked(offset, value)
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
        // SAFETY: `pci` is valid for this active `LockedGpuRegisters` and `devinit_word` is a stack local.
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
        self.write_through(nv_rs_pci_write32, offset, value)
    }
    pub fn write_unless_suspend_revoked(&mut self, offset: u32, value: u32) -> Result<(), i32> {
        self.write_through(nv_rs_pci_write32_unless_suspend_revoked, offset, value)
    }
    /// One BAR0 write through the C adapter's `write`: -ENODEV once the GPU is removed, else its status.
    fn write_through(
        &mut self,
        write: unsafe extern "C" fn(*mut c_void, u64, u32) -> i32,
        offset: u32,
        value: u32,
    ) -> Result<(), i32> {
        if self.gpu.removed() {
            return Err(-19);
        }
        let pci = unsafe { (*self.gpu.raw.as_ptr()).pci.as_ptr() };
        match unsafe { write(pci, u64::from(offset), value) } {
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
        // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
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
        let Ok(prev_state) = (&*ptr::addr_of!((*storage).lifetime)).try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |state| {
                if state & CLOSED == 0 && state & REMOVED != 0 && state & REFERENCES == 0 {
                    Some(state | CLOSED)
                } else {
                    None
                }
            },
        ) else {
            return;
        };
        let managed = prev_state & MANAGED;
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
            (&*ptr::addr_of!((*storage).lifetime))
                .store(managed | REMOVED | 1, Ordering::Release);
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
            if info.boot0 == u32::MAX
                || (info.boot0 >> 20) == 0xbad
                || info.boot42 == u32::MAX
                || (info.boot42 >> 20) == 0xbad
            {
                return Err(-19);
            }
            let architecture = (info.boot42 >> 24) & 63;
            let implementation = (info.boot42 >> 20) & 15;
            // Tuple admission does not establish a live HAL factory or hardware
            // state. Never fabricate factory slots/readiness from this match.
            if !hardware::runtime_chip_admitted(info.boot0, info.boot42) {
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
                retained_unload_dma: Cell::new(None),
                devinit_progress: Cell::new(DevinitProgress::Fresh),
                gp104_owner_gen: NEXT_GP104_OWNER_GEN.fetch_add(1, Ordering::Relaxed),
                gp104_silicon_uuid: Cell::new(None),
                gp104_slot_owned: Cell::new(false),
                gp104_reset_checked: Cell::new(false),
                gp104_devinit_posted: Cell::new(None),
                gp104_pmu_i2c_recovery: Cell::new(Gp104PmuI2cRecovery::default()),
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
                software: UnsafeCell::new(None),
                gp100_hbm_baseline: AtomicU32::new(0),
                gv100_owner_gen: NEXT_GV100_OWNER_GEN.fetch_add(1, Ordering::Relaxed),
                gv100_silicon_uuid: Cell::new(None),
                gv100_slot_owned: Cell::new(false),
                gv100_verified_cold_reset_seen: Cell::new(false),
                retained_gv100_p0: Cell::new(None),
                retained_gv100_pmu_volt: Cell::new(None),
                retained_gv100_idle_pcie_gen: Cell::new(None),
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
            let dsn = if self.pci_dsn != 0 {
                self.pci_dsn
            } else {
                unsafe { nv_rs_pci_dsn(self.pci.as_ptr()) }
            };
            let retained = match self.pci_identity {
                Some(id) => {
                    retain_gp100_baseline_for_identity(id, dsn, self.boot.boot0, pending_hbm)
                }
                None => false,
            };
            if !retained {
                // Never free the only copy of an unrestored stock coefficient if retention failed.
                return Err(-5);
            }
        }
        if let Some(retained) = self.pcie_gen2_retained.get() {
            let owner = self.gv100_owner_gen;
            if reserved_pcie_gen2_recovery_for_owner(owner) {
                // Record: hand the reserved slot off to the waiting state (module pin
                // stays held) so a later probe can adopt it; never drop the only copy
                // silently.
                let handed = store_pcie_gen2_recovery_for_owner(owner, &retained)
                    && handoff_pcie_gen2_recovery_for_owner(owner, real_gv100_module_put);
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
        // Hand off any still-owned GV100 recovery slot once if removal did not already
        // consume it (e.g. direct close without `nv_rs_gpu_retry_gv100_p0_restore`).
        // Because capacity is pre-reserved before any P0/VOLT write and ownership is
        // guarded by `gv100_owner_gen`, this releases clean reservations, preserves pending
        // state without blocking DMA teardown, and can never republish after a newer owner
        // has claimed the slot.
        if self.gv100_slot_owned.replace(false) {
            let pending_p0 = self.retained_gv100_p0.take();
            let pending_volt = self.retained_gv100_pmu_volt.take();
            let pending_pcie = self.retained_gv100_idle_pcie_gen.take();
            handoff_gv100_recovery_at_removal(
                self.gv100_owner_gen,
                pending_p0,
                pending_volt,
                pending_pcie,
            );
        }
        if let Some(owner) = self.software.get_mut().as_ref() {
            // SAFETY: `self` is exclusively owned during removal teardown, `owner.operations.close_children`
            // is the registered teardown callback, and `owner.allocation` remains valid until `finish`.
            unsafe { (owner.operations.close_children)(owner.allocation)? };
        }
        self.close_dma()?;
        {
            let _guard = Gp104RetentionGuard::lock();
            let mut pending_gp104 = self.gp104_pmu_i2c_recovery.get();
            pending_gp104.set_dma_retained(false);
            if pending_gp104.is_clean() {
                pending_gp104.set_reset_evidence_required(false);
            }
            if self.gp104_slot_owned.replace(false) {
                // SAFETY: `self` is an exclusively owned `KernelGpu` during removal teardown.
                unsafe { (*self.gp104_pmu_i2c_recovery.as_ptr()).clear() };
                drop(_guard);
                handoff_gp104_recovery_at_removal(self.gp104_owner_gen, pending_gp104);
            } else {
                self.gp104_pmu_i2c_recovery.set(pending_gp104);
            }
        }
        if let Some(owner) = self.software.get_mut().as_ref() {
            unsafe { (owner.operations.finish)(owner.allocation)? };
            *self.software.get_mut() = None;
        }
        Ok(())
    }
    fn close_dma(&mut self) -> Result<(), i32> {
        for slot in [
            self.retained_devinit_dma.get_mut(),
            self.retained_unload_dma.get_mut(),
        ] {
            if let Some(dma) = slot.as_mut() {
                // SAFETY: `self` owns the removed `KernelGpu` DMA context exclusively after quiesce/teardown.
                let status = unsafe { nv_rs_pci_drain_removed_dma(self.pci.as_ptr()) };
                if status != 0 {
                    return Err(status);
                }
                // SAFETY: `self` owns the removed `KernelGpu` DMA context exclusively after quiesce/teardown.
                unsafe { dma.force_close() }.map_err(|error| error.0)?;
                *slot = None;
            }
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
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_unload_dma),
                self.retained_unload_dma,
            );
            ptr::write(ptr::addr_of_mut!((*storage).devinit_progress), self.devinit_progress);
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_owner_gen),
                self.gp104_owner_gen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_silicon_uuid),
                self.gp104_silicon_uuid,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_slot_owned),
                self.gp104_slot_owned,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_reset_checked),
                self.gp104_reset_checked,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_devinit_posted),
                self.gp104_devinit_posted,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gp104_pmu_i2c_recovery),
                self.gp104_pmu_i2c_recovery,
            );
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
            ptr::write(ptr::addr_of_mut!((*storage).software), self.software);
            ptr::write(
                ptr::addr_of_mut!((*storage).gp100_hbm_baseline),
                self.gp100_hbm_baseline,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_owner_gen),
                self.gv100_owner_gen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_silicon_uuid),
                self.gv100_silicon_uuid,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_slot_owned),
                self.gv100_slot_owned,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).gv100_verified_cold_reset_seen),
                self.gv100_verified_cold_reset_seen,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_gv100_p0),
                self.retained_gv100_p0,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_gv100_pmu_volt),
                self.retained_gv100_pmu_volt,
            );
            ptr::write(
                ptr::addr_of_mut!((*storage).retained_gv100_idle_pcie_gen),
                self.retained_gv100_idle_pcie_gen,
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
    // SAFETY: C probe caller passes an initialized `KernelGpu` storage pointer validated via `valid(storage)` before exclusive single-reference setup.
    unsafe {
        if !valid(storage) || bus > 255 || slot > 31 || function > 7 || flags & !1 != 0 {
            return -22;
        }
        if (*storage).lifetime.load(Ordering::Acquire) & !MANAGED != 1 {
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
        let dsn = PciDsnState::classify(
            nv_rs_pci_dsn_capable((*storage).pci.as_ptr()) != 0,
            raw_dsn,
        );
        (*storage).pci_dsn = dsn.value();
        let boot0 = (*storage).boot.boot0;
        let device = (*storage).device;
        // SAFETY: `storage` holds the live PCI token; the helper only reads the bridge BDF.
        let upstream_key = nv_rs_pci_upstream_bridge_key((*storage).pci.as_ptr());
        match adopt_retained_pcie_gen2_with_dsn(
            (*storage).gv100_owner_gen,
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
        if boot0 == nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100
            && has_any_waiting_gv100_recovery()
        {
            let silicon_uuid = read_or_cached_gv100_silicon_uuid(storage);
            let mut devinit_word = 0u32;
            let verified_cold_reset = nv_rs_pci_read32(
                (*storage).pci.as_ptr(),
                u64::from(nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED),
                &mut devinit_word,
            ) == 0
                && is_verified_cold_reset_word(devinit_word);
            if verified_cold_reset {
                (*storage).gv100_verified_cold_reset_seen.set(true);
                retire_waiting_gv100_recovery_after_verified_reset(
                    silicon_uuid,
                    boot0,
                    (*storage).gv100_owner_gen,
                );
            } else {
                let (retained_p0, retained_volt, retained_pcie, claimed) =
                    claim_retained_gv100_recovery_payload_on_probe(
                        silicon_uuid,
                        boot0,
                        (*storage).gv100_owner_gen,
                    );
                if claimed {
                    (*storage).gv100_slot_owned.set(true);
                    if retained_p0.is_some() {
                        (*storage).retained_gv100_p0.set(retained_p0);
                    }
                    if retained_volt.is_some() {
                        (*storage).retained_gv100_pmu_volt.set(retained_volt);
                    }
                    if retained_pcie.is_some() {
                        (*storage).retained_gv100_idle_pcie_gen.set(retained_pcie);
                    }
                }
            }
        }
        if is_gp10x_pmu_i2c_boot0(boot0) && has_any_waiting_gp104_recovery() {
            let silicon_uuid = read_or_cached_gp104_silicon_uuid(storage);
            if let Some(devinit_word) = read_verified_devinit_word((*storage).pci.as_ptr()) {
                (*storage).gp104_devinit_posted.set(Some(
                    devinit_word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
                ));
                if is_verified_cold_reset_word(devinit_word) {
                    if let Some(uuid) = silicon_uuid {
                        let view = gp104_verified_reset_view(
                            Some(uuid),
                            boot0,
                            (*storage).gp104_owner_gen,
                        );
                        let unproven = !view.retired && view.requires_reset_evidence;
                        if !unproven && !view.other_reserved {
                            (*storage).gp104_reset_checked.set(true);
                        }
                    }
                } else {
                    if !silicon_uuid.is_some_and(|u| {
                        has_other_reserved_gp104_recovery(u, boot0, (*storage).gp104_owner_gen)
                    }) {
                        (*storage).gp104_reset_checked.set(true);
                    }
                    if let Some(retained_gp104) = claim_retained_gp104_recovery_on_probe(
                        silicon_uuid,
                        boot0,
                        (*storage).gp104_owner_gen,
                    ) {
                        let _guard = Gp104RetentionGuard::lock();
                        (*storage).gp104_slot_owned.set(true);
                        let mut cur = (*storage).gp104_pmu_i2c_recovery.get();
                        cur.merge_from(retained_gp104);
                        (*storage).gp104_pmu_i2c_recovery.set(cur);
                    }
                }
            }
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
                gpu.lifetime = AtomicU32::new(MANAGED | 1);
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
        (&*ptr::addr_of!((*storage).lifetime)).store(MANAGED | 1, Ordering::Release);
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

/// The caller retains the PCI token and serializes register access for the operation.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn with_pci_registers<T>(
    pci: *mut c_void,
    op: impl FnOnce(&mut DirectPciRegIo) -> T,
) -> T {
    op(&mut DirectPciRegIo(pci))
}

pub(crate) struct DirectPciRegIo(*mut c_void);

impl nv_rs_core::gpu::registers::RegisterIo for DirectPciRegIo {
    fn read32(&mut self, offset: u32) -> Result<u32, nv_rs_abi::NvStatus> {
        let mut value = 0u32;
        // SAFETY: `pci` is valid for this active `LockedGpuRegisters` and `devinit_word` is a stack local.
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
    _guard: &Gv100RetentionGuard,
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
        let guard = Gv100RetentionGuard::lock();
        if waiting_no_dsn_gen2_record_at_other_bridge(&guard, id_key, upstream_key) {
            return false;
        }
    }
    if !module_get() {
        return false;
    }
    let outcome: u8 = {
        let _guard = Gv100RetentionGuard::lock();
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
    let _guard = Gv100RetentionGuard::lock();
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
    let _guard = Gv100RetentionGuard::lock();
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
    let _guard = Gv100RetentionGuard::lock();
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
        let _guard = Gv100RetentionGuard::lock();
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
        let _guard = Gv100RetentionGuard::lock();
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
    let _guard = Gv100RetentionGuard::lock();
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
    let _guard = Gv100RetentionGuard::lock();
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
        let _guard = Gv100RetentionGuard::lock();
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
    let guard = Gv100RetentionGuard::lock();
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
    _guard: &Gv100RetentionGuard,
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
    let guard = Gv100RetentionGuard::lock();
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
    _guard: &Gv100RetentionGuard,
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
    _guard: &Gv100RetentionGuard,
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
        let _guard = Gv100RetentionGuard::lock();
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
    _guard: &Gv100RetentionGuard,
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
    let guard = Gv100RetentionGuard::lock();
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
        let _guard = Gv100RetentionGuard::lock();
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

#[derive(Clone, Copy)]
struct RetainedGv100Slot {
    occupied: bool,
    owner_gen: u64,
    silicon_uuid: [u8; 16],
    boot0: u32,
    reserved: bool,
    module_pinned: bool,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
}

const EMPTY_RETAINED_GV100: RetainedGv100Slot = RetainedGv100Slot {
    occupied: false,
    owner_gen: 0,
    silicon_uuid: [0u8; 16],
    boot0: 0,
    reserved: false,
    module_pinned: false,
    p0_baseline: None,
    pmu_volt: None,
    idle_pcie_gen: None,
};

struct RetainedGv100Table(UnsafeCell<[RetainedGv100Slot; 32]>);
unsafe impl Sync for RetainedGv100Table {}

/// Module-lifetime table (32 slots, matching `RETAINED_GP100_BASELINES`) preserving
/// unrestored GV100 P0 baselines and pending PMU VOLT rollbacks across `KernelGpu`
/// destruction, PCI removal/re-probe, and PCI bus renumbering/slot swaps.
///
/// GV100 cards do not expose a PCIe Device Serial Number capability (`pci_get_dsn() == 0`),
/// so waiting slots are keyed purely by the 128-bit BAR0 silicon fuse UUID
/// (`try_compute_gpu_uuid_from_fuses`, non-zero) plus `PMC_BOOT_0` (`BOOT0_GV100`), never
/// by PCI BDF. Capacity and a `THIS_MODULE` reference (`nv_rs_gpu_module_get`) are reserved
/// BEFORE any P0/VOLT write: every occupied slot holds exactly one module pin, preventing
/// `rmmod` from entering `module_exit` and discarding the only recovery baseline until the
/// matching die reconciles and teardown confirms both P0 clocks and PMU VOLT are cleanly
/// restored, or a verified hardware cold reset (`REG_DEVINIT_COMPLETED` bit 1 clear) retires
/// the superseded pre-reset record for that verified die. Probing another GPU (or an
/// unreadable PRI bus) never deletes a displaced die's waiting record; a permanently removed
/// die with unrestored clocks/voltage intentionally keeps the module pinned until host
/// reboot, matching `nv_rs_pci_retain_devinit_dma` (`gpu_owner.c`). Active slot mutations
/// and handoffs are authorized solely by monotonic `owner_gen` so a superseded owner can
/// never republish or clear a record after a newer probe has claimed it.
static NEXT_GV100_OWNER_GEN: AtomicU64 = AtomicU64::new(1);
static RETAINED_GV100_LOCK: AtomicBool = AtomicBool::new(false);
static RETAINED_GV100_RECOVERY: RetainedGv100Table =
    RetainedGv100Table(UnsafeCell::new([EMPTY_RETAINED_GV100; 32]));

fn real_gv100_module_get() -> bool {
    // Refuse GV100 tuning/recovery pins until nvidia_rs_init has committed past its
    // final fallible step so an init-error unwind cannot discard an unrestored baseline.
    // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
    unsafe { nv_rs_gpu_module_init_committed() && nv_rs_gpu_module_get() }
}

fn real_gv100_module_put() {
    // SAFETY: balances the module refcount taken when the GP104 recovery slot was pinned.
    unsafe { nv_rs_gpu_module_put() }
}

struct Gv100RetentionGuard;
impl Gv100RetentionGuard {
    fn lock() -> Self {
        while RETAINED_GV100_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
impl Drop for Gv100RetentionGuard {
    fn drop(&mut self) {
        RETAINED_GV100_LOCK.store(false, Ordering::Release);
        #[cfg(test)]
        if let Some(after_unlock) = AFTER_RETENTION_UNLOCK.take() {
            after_unlock();
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static AFTER_RETENTION_UNLOCK: core::cell::Cell<Option<std::boxed::Box<dyn FnOnce()>>> =
        const { core::cell::Cell::new(None) };
}

unsafe fn read_or_cached_gv100_silicon_uuid(gpu: *mut KernelGpu) -> Option<[u8; 16]> {
    // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
    unsafe {
        if let Some(u) = (*gpu).gv100_silicon_uuid.get() {
            return Some(u);
        }
        let pci = (*gpu).pci.as_ptr();
        let computed = nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| {
            let mut v = 0u32;
            (nv_rs_pci_read32(pci, off, &mut v) == 0).then_some(v)
        })
        .filter(|u| *u != [0u8; 16]);
        if computed.is_some() {
            (*gpu).gv100_silicon_uuid.set(computed);
        }
        computed
    }
}

fn has_any_waiting_gv100_recovery() -> bool {
    let _guard = Gv100RetentionGuard::lock();
    let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
    slots.iter().any(|slot| slot.occupied && !slot.reserved)
}

#[cfg(test)]
pub(crate) unsafe fn fixture_seed_waiting_gv100_recovery(
    storage: *mut KernelGpu,
    uuid: [u8; 16],
) -> u64 {
    // SAFETY: caller provides a live fixture GPU while holding its operation guard.
    unsafe { (*storage).gv100_silicon_uuid.set(Some(uuid)) };
    // SAFETY: the same live fixture GPU owns this generation for the call.
    let (boot0, generation) = unsafe { ((*storage).boot.boot0, (*storage).gv100_owner_gen) };
    let (ok, _, _, _) = reserve_gv100_recovery_payload_with_hooks(
        uuid,
        boot0,
        generation,
        real_gv100_module_get,
        real_gv100_module_put,
    );
    assert!(ok);
    handoff_gv100_recovery_payload_at_removal_with_hooks(
        generation,
        None,
        Some(PendingPmuVoltRestore { cur_uv: 900_000, target_uv: 850_000 }),
        None,
        real_gv100_module_put,
    );
    generation
}

#[cfg(test)]
pub(crate) fn fixture_waiting_gv100_recovery(uuid: [u8; 16]) -> bool {
    let _guard = Gv100RetentionGuard::lock();
    // SAFETY: the retention guard excludes concurrent mutation of this table.
    let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
    slots.iter().any(|slot| slot.occupied && !slot.reserved && slot.silicon_uuid == uuid)
}

#[cfg(test)]
pub(crate) fn fixture_retire_gv100_recovery(uuid: [u8; 16], generation: u64) -> bool {
    retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
        Some(uuid),
        nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100,
        generation,
        real_gv100_module_put,
    )
}

/// Reads `REG_DEVINIT_COMPLETED` (`0x2240c`) and returns `Some(word)` only when the PCI
/// read succeeds and produces a non-PRI-fault, non-`0xffff_ffff` register value.
unsafe fn read_verified_devinit_word(pci: *mut c_void) -> Option<u32> {
    let mut word = 0u32;
    // SAFETY: `pci` is a live PCI token owned by the caller and `word` is a stack local.
    let ok = unsafe {
        nv_rs_pci_read32(
            pci,
            u64::from(nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED),
            &mut word,
        ) == 0
    };
    if ok && word != u32::MAX && (word >> 20) != 0xbad {
        Some(word)
    } else {
        None
    }
}

/// Returns `true` when `REG_DEVINIT_COMPLETED` (`0x2240c`) reads a valid non-PRI-error
/// register value with `DEVINIT_COMPLETED_BIT` (bit 1) clear, proving a hardware cold reset
/// wiped prior P0 clock and PMU VOLT overrides.
pub(crate) const fn is_verified_cold_reset_word(word: u32) -> bool {
    word != u32::MAX
        && (word >> 20) != 0xbad
        && (word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT) == 0
}

fn retire_waiting_after_late_uuid_if_verified_reset(
    verified_cold_reset_seen: bool,
    slot_owned: bool,
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> bool {
    if verified_cold_reset_seen && !slot_owned {
        retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
            silicon_uuid,
            boot0,
            owner_gen,
            module_put,
        )
    } else {
        false
    }
}

/// Retires a waiting GV100 recovery record (and releases its `THIS_MODULE` pin) for this
/// verified physical die after a hardware cold reset superseded the pre-reset clock/voltage
/// session. Never touches unverifiable reads, active (`reserved`) slots, newer owners, or
/// any other die's waiting record.
#[inline(never)]
fn retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> bool {
    if owner_gen == 0 || boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
        return false;
    }
    let Some(uuid) = silicon_uuid.filter(|u| *u != [0u8; 16]) else {
        return false;
    };
    let (retired, need_put) = {
        let _guard = Gv100RetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
        let mut outcome = (false, false);
        for slot in slots.iter_mut() {
            if slot.occupied && !slot.reserved && slot.silicon_uuid == uuid && slot.boot0 == boot0 {
                if slot.owner_gen <= owner_gen {
                    let was_pinned = slot.module_pinned;
                    *slot = EMPTY_RETAINED_GV100;
                    outcome = (true, was_pinned);
                }
                break;
            }
        }
        outcome
    };
    if need_put {
        module_put();
    }
    retired
}

fn retire_waiting_gv100_recovery_after_verified_reset(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> bool {
    retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_put,
    )
}

fn is_gv100_slot_owned_by(owner_gen: u64) -> bool {
    if owner_gen == 0 {
        return false;
    }
    let _guard = Gv100RetentionGuard::lock();
    let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied && slot.owner_gen == owner_gen && slot.reserved && slot.module_pinned
    })
}

/// Reserves a recovery slot and pins `THIS_MODULE` for `owner_gen` before any GV100 P0 or
/// PMU VOLT write.
///
/// Keyed purely by `(silicon_uuid, boot0)`:
/// - Rejects zero/unverifiable `silicon_uuid`, `owner_gen == 0`, or non-GV100 `boot0`.
/// - Refuses if module init has not committed or the module is already unloading
///   (`module_get()` returns `false`).
/// - Reuses an existing waiting slot for the same `(silicon_uuid, boot0)` (inheriting its
///   pending recovery state and existing module pin) or accepts an idempotent call by the
///   same `owner_gen`.
/// - Refuses if a newer owner superseded `owner_gen` or a different live owner holds the
///   same `(silicon_uuid, boot0)` slot.
/// - Never evicts or deletes any other die's waiting record; returns `(false, None, None)`
///   if all 32 slots are occupied so callers leave the GPU untuned instead of risking an
///   unrecoverable close or module unload.
#[inline(never)]
fn reserve_gv100_recovery_payload_with_hooks(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> (
    bool,
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    if silicon_uuid == [0u8; 16]
        || owner_gen == 0
        || boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100
    {
        return (false, None, None, None);
    }
    if !module_get() {
        return (false, None, None, None);
    }
    let (result, need_put) = {
        let _guard = Gv100RetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
        let mut outcome = None;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.silicon_uuid == silicon_uuid && slot.boot0 == boot0 {
                if slot.owner_gen > owner_gen || (slot.reserved && slot.owner_gen != owner_gen) {
                    outcome = Some(((false, None, None, None), true));
                } else {
                    let already_pinned = slot.module_pinned;
                    slot.owner_gen = owner_gen;
                    slot.reserved = true;
                    slot.module_pinned = true;
                    outcome = Some((
                        (true, slot.p0_baseline, slot.pmu_volt, slot.idle_pcie_gen),
                        already_pinned,
                    ));
                }
                break;
            }
        }
        if let Some(res) = outcome {
            res
        } else {
            let mut allocated = false;
            for slot in slots.iter_mut() {
                if !slot.occupied {
                    *slot = RetainedGv100Slot {
                        occupied: true,
                        owner_gen,
                        silicon_uuid,
                        boot0,
                        reserved: true,
                        module_pinned: true,
                        p0_baseline: None,
                        pmu_volt: None,
                        idle_pcie_gen: None,
                    };
                    allocated = true;
                    break;
                }
            }
            if allocated {
                ((true, None, None, None), false)
            } else {
                ((false, None, None, None), true)
            }
        }
    };
    if need_put {
        module_put();
    }
    result
}

#[cfg(test)]
fn reserve_gv100_recovery_slot_with_hooks(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> (
    bool,
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
) {
    let (ok, p0, volt, _) = reserve_gv100_recovery_payload_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        module_get,
        module_put,
    );
    (ok, p0, volt)
}

fn reserve_gv100_recovery_payload_for_owner(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> (
    bool,
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    reserve_gv100_recovery_payload_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_get,
        real_gv100_module_put,
    )
}

/// Claims a waiting GV100 recovery record on probe ONLY when `boot0 == BOOT0_GV100`,
/// `owner_gen != 0`, and `silicon_uuid` is verified non-zero and matches a waiting slot's
/// `(silicon_uuid, boot0)`.
///
/// Matches across any PCI BDF so bus renumbering or hotplug slot swaps still reconcile the
/// right physical die. Never deletes or unpins any other die's waiting record; if no waiting
/// slot matches (or `silicon_uuid` is `None` / `[0; 16]`), returns `(None, None, None, false)`
/// and leaves every slot and module pin intact.
#[inline(never)]
fn claim_retained_gv100_recovery_payload_on_probe(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> (
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    bool,
) {
    if owner_gen == 0 || boot0 != nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100 {
        return (None, None, None, false);
    }
    let Some(uuid) = silicon_uuid.filter(|u| *u != [0u8; 16]) else {
        return (None, None, None, false);
    };
    let _guard = Gv100RetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && !slot.reserved && slot.silicon_uuid == uuid && slot.boot0 == boot0 {
            if slot.owner_gen > owner_gen {
                break;
            }
            slot.owner_gen = owner_gen;
            slot.reserved = true;
            return (slot.p0_baseline, slot.pmu_volt, slot.idle_pcie_gen, true);
        }
    }
    (None, None, None, false)
}

#[cfg(test)]
fn claim_retained_gv100_recovery_on_probe(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> (
    Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    Option<PendingPmuVoltRestore>,
    bool,
) {
    let (p0, volt, _, ok) =
        claim_retained_gv100_recovery_payload_on_probe(silicon_uuid, boot0, owner_gen);
    (p0, volt, ok)
}

/// Updates the pending payload in `owner_gen`'s reserved slot without releasing the
/// reservation or its module pin (keeping capacity guaranteed for subsequent runtime
/// sessions on this device). A superseded, handed-off, or non-owning caller cannot mutate
/// the slot.
fn update_gv100_recovery_payload_for_owner(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) -> bool {
    if owner_gen == 0 {
        return false;
    }
    let _guard = Gv100RetentionGuard::lock();
    let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.owner_gen == owner_gen {
            if !slot.reserved {
                return false;
            }
            slot.p0_baseline = p0_baseline;
            slot.pmu_volt = pmu_volt;
            slot.idle_pcie_gen = idle_pcie_gen;
            return true;
        }
    }
    false
}

#[cfg(test)]
fn update_gv100_recovery_for_owner(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
) -> bool {
    update_gv100_recovery_payload_for_owner(owner_gen, p0_baseline, pmu_volt, None)
}

/// Final one-time handoff when `owner_gen` leaves hardware (clean teardown, PCI removal,
/// or close):
/// - If no state is pending, frees the reserved slot cleanly and releases its `THIS_MODULE` pin.
/// - If P0, PMU VOLT, or idle PCIe link state remains pending, marks `reserved = false`, keeps
///   `module_pinned` held so `rmmod` returns `-EBUSY` instead of discarding the only recovery
///   baseline, and leaves the verified record durable for a matching re-probe at any PCI BDF.
/// - If the slot was already handed off (`!slot.reserved`) or a newer owner already claimed
///   it (`slot.owner_gen != owner_gen`), does nothing so a retired owner can never republish,
///   clear, or unpin a waiting or re-claimed record.
#[inline(never)]
fn handoff_gv100_recovery_payload_at_removal_with_hooks(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
    module_put: fn(),
) {
    if owner_gen == 0 {
        return;
    }
    let need_put = {
        let _guard = Gv100RetentionGuard::lock();
        let slots = unsafe { &mut *RETAINED_GV100_RECOVERY.0.get() };
        let mut put = false;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.owner_gen == owner_gen {
                if !slot.reserved {
                    break;
                }
                if p0_baseline.is_none() && pmu_volt.is_none() && idle_pcie_gen.is_none() {
                    put = slot.module_pinned;
                    *slot = EMPTY_RETAINED_GV100;
                } else {
                    slot.p0_baseline = p0_baseline;
                    slot.pmu_volt = pmu_volt;
                    slot.idle_pcie_gen = idle_pcie_gen;
                    slot.reserved = false;
                }
                break;
            }
        }
        put
    };
    if need_put {
        module_put();
    }
}

#[cfg(test)]
fn handoff_gv100_recovery_at_removal_with_hooks(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    module_put: fn(),
) {
    handoff_gv100_recovery_payload_at_removal_with_hooks(
        owner_gen,
        p0_baseline,
        pmu_volt,
        None,
        module_put,
    );
}

fn handoff_gv100_recovery_at_removal(
    owner_gen: u64,
    p0_baseline: Option<nv_rs_core::gpu::gv100_p0_boost::SavedP0State>,
    pmu_volt: Option<PendingPmuVoltRestore>,
    idle_pcie_gen: Option<nv_rs_core::gpu::pcie_bif::PcieSpeed>,
) {
    handoff_gv100_recovery_payload_at_removal_with_hooks(
        owner_gen,
        p0_baseline,
        pmu_volt,
        idle_pcie_gen,
        real_gv100_module_put,
    );
}

unsafe fn sync_durable_gv100_recovery(gpu: *mut KernelGpu) -> bool {
    unsafe {
        if !(*gpu).gv100_slot_owned.get() {
            return false;
        }
        let p0 = (*gpu).retained_gv100_p0.get();
        let volt = (*gpu).retained_gv100_pmu_volt.get();
        let pcie = (*gpu).retained_gv100_idle_pcie_gen.get();
        update_gv100_recovery_payload_for_owner((*gpu).gv100_owner_gen, p0, volt, pcie)
    }
}

#[derive(Clone, Copy)]
struct RetainedGp104Slot {
    occupied: bool,
    owner_gen: u64,
    silicon_uuid: [u8; 16],
    boot0: u32,
    reserved: bool,
    module_pinned: bool,
    recovery: Gp104PmuI2cRecovery,
}

const EMPTY_RETAINED_GP104: RetainedGp104Slot = RetainedGp104Slot {
    occupied: false,
    owner_gen: 0,
    silicon_uuid: [0u8; 16],
    boot0: 0,
    reserved: false,
    module_pinned: false,
    recovery: Gp104PmuI2cRecovery {
        sec2_root: 0,
        pramin_restore: 0,
        sec2_saved_irq: 0,
        sec2_completion: 0,
        flags: 0,
    },
};

impl RetainedGp104Slot {
    #[inline(never)]
    fn clear(&mut self) {
        self.occupied = false;
        self.owner_gen = 0;
        self.silicon_uuid = [0u8; 16];
        self.boot0 = 0;
        self.reserved = false;
        self.module_pinned = false;
        self.recovery.clear();
    }

    #[inline(never)]
    fn init_reserved(&mut self, uuid: [u8; 16], boot0: u32, owner_gen: u64) {
        self.occupied = true;
        self.owner_gen = owner_gen;
        self.silicon_uuid = uuid;
        self.boot0 = boot0;
        self.reserved = true;
        self.module_pinned = true;
        self.recovery.clear();
    }
}

struct RetainedGp104Table(UnsafeCell<[RetainedGp104Slot; 32]>);
// SAFETY: all reads and writes to `RETAINED_GP104_RECOVERY` are serialized by `RETAINED_GP104_LOCK` (`Gp104RetentionGuard`).
unsafe impl Sync for RetainedGp104Table {}

static NEXT_GP104_OWNER_GEN: AtomicU64 = AtomicU64::new(1);
static RETAINED_GP104_LOCK: AtomicBool = AtomicBool::new(false);
static RETAINED_GP104_RECOVERY: RetainedGp104Table =
    RetainedGp104Table(UnsafeCell::new([EMPTY_RETAINED_GP104; 32]));

struct Gp104RetentionGuard;
impl Gp104RetentionGuard {
    fn lock() -> Self {
        while RETAINED_GP104_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self
    }
}
impl Drop for Gp104RetentionGuard {
    fn drop(&mut self) {
        RETAINED_GP104_LOCK.store(false, Ordering::Release);
    }
}

/// PMC_BOOT_0 chip field (bits 20..28) of the two GP10x parts that run the
/// shared LS PMU board-power session: GP104 (0x134) and GP106 (0x136).
const fn is_gp10x_pmu_i2c_boot0(boot0: u32) -> bool {
    boot0 != u32::MAX && matches!((boot0 >> 20) & 0x1ff, 0x134 | 0x136)
}

/// # Safety
/// `gpu` must point to a valid `KernelGpu` for the active lease/probe call.
unsafe fn read_or_cached_gp104_silicon_uuid(gpu: *mut KernelGpu) -> Option<[u8; 16]> {
    // SAFETY: `gpu` is a valid live `KernelGpu` pointer; access follows the lease/retention lock discipline.
    unsafe {
        if let Some(u) = (*gpu).gp104_silicon_uuid.get() {
            return Some(u);
        }
        let pci = (*gpu).pci.as_ptr();
        let computed = nv_rs_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses(|off| {
            let mut v = 0u32;
            (nv_rs_pci_read32(pci, off, &mut v) == 0).then_some(v)
        })
        .filter(|u| *u != [0u8; 16]);
        if computed.is_some() {
            (*gpu).gp104_silicon_uuid.set(computed);
        }
        computed
    }
}

fn has_any_waiting_gp104_recovery() -> bool {
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &*RETAINED_GP104_RECOVERY.0.get() };
    slots.iter().any(|slot| slot.occupied && !slot.reserved)
}

fn has_any_other_or_waiting_gp104_recovery(owner_gen: u64) -> bool {
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &*RETAINED_GP104_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && (!slot.reserved
                || (slot.owner_gen != owner_gen && !slot.recovery.is_clean()))
    })
}

fn has_other_reserved_gp104_recovery(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> bool {
    if silicon_uuid == [0u8; 16] || owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return false;
    }
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &*RETAINED_GP104_RECOVERY.0.get() };
    slots.iter().any(|slot| {
        slot.occupied
            && slot.reserved
            && slot.silicon_uuid == silicon_uuid
            && slot.boot0 == boot0
            && slot.owner_gen != owner_gen
    })
}

/// Decide a warm first-open's same-die recovery action from one locked view
/// of the retained table: defer with `-EBUSY` while another owner still
/// reserves this die, otherwise claim a matching waiting record atomically.
/// A handoff that lands between an earlier reservation probe and this call is
/// therefore observed either as reserved (defer) or as waiting (claim), never
/// skipped using a stale pre-handoff flag.
fn claim_or_defer_same_die_gp104_recovery(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> Result<Option<Gp104PmuI2cRecovery>, i32> {
    if silicon_uuid == [0u8; 16] || owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return Ok(None);
    }
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    if slots.iter().any(|slot| {
        slot.occupied
            && slot.reserved
            && slot.silicon_uuid == silicon_uuid
            && slot.boot0 == boot0
            && slot.owner_gen != owner_gen
    }) {
        return Err(-16);
    }
    for slot in slots.iter_mut() {
        if slot.occupied
            && !slot.reserved
            && slot.silicon_uuid == silicon_uuid
            && slot.boot0 == boot0
        {
            if slot.owner_gen > owner_gen {
                break;
            }
            slot.owner_gen = owner_gen;
            slot.reserved = true;
            return Ok(Some(slot.recovery));
        }
    }
    Ok(None)
}

fn update_gp104_recovery_for_owner_locked(owner_gen: u64, rec: Gp104PmuI2cRecovery) -> bool {
    if owner_gen == 0 {
        return false;
    }
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.owner_gen == owner_gen {
            if !slot.reserved {
                return false;
            }
            rec.write_into_slot(&mut slot.recovery);
            return true;
        }
    }
    false
}

fn reserve_gp104_recovery_slot_with_hooks(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
    module_get: fn() -> bool,
    module_put: fn(),
) -> (bool, Option<Gp104PmuI2cRecovery>) {
    if silicon_uuid == [0u8; 16] || owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return (false, None);
    }
    if !module_get() {
        return (false, None);
    }
    let (result, need_put) = {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
        let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
        let mut outcome = None;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.silicon_uuid == silicon_uuid && slot.boot0 == boot0 {
                if slot.owner_gen > owner_gen || (slot.reserved && slot.owner_gen != owner_gen) {
                    outcome = Some(((false, None), true));
                } else {
                    let already_pinned = slot.module_pinned;
                    slot.owner_gen = owner_gen;
                    slot.reserved = true;
                    slot.module_pinned = true;
                    outcome = Some(((true, Some(slot.recovery)), already_pinned));
                }
                break;
            }
        }
        if let Some(res) = outcome {
            res
        } else {
            let mut allocated = false;
            for slot in slots.iter_mut() {
                if !slot.occupied {
                    slot.init_reserved(silicon_uuid, boot0, owner_gen);
                    allocated = true;
                    break;
                }
            }
            if allocated {
                ((true, None), false)
            } else {
                ((false, None), true)
            }
        }
    };
    if need_put {
        module_put();
    }
    result
}

fn reserve_gp104_recovery_slot_for_owner(
    silicon_uuid: [u8; 16],
    boot0: u32,
    owner_gen: u64,
) -> (bool, Option<Gp104PmuI2cRecovery>) {
    reserve_gp104_recovery_slot_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_get,
        real_gv100_module_put,
    )
}

fn claim_retained_gp104_recovery_on_probe(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> Option<Gp104PmuI2cRecovery> {
    if owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return None;
    }
    let uuid = silicon_uuid.filter(|u| *u != [0u8; 16])?;
    let _guard = Gp104RetentionGuard::lock();
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && !slot.reserved && slot.silicon_uuid == uuid && slot.boot0 == boot0 {
            if slot.owner_gen > owner_gen {
                break;
            }
            slot.owner_gen = owner_gen;
            slot.reserved = true;
            return Some(slot.recovery);
        }
    }
    None
}

fn release_clean_gp104_slot_locked(owner_gen: u64) -> bool {
    if owner_gen == 0 {
        return false;
    }
    // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
    let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
    for slot in slots.iter_mut() {
        if slot.occupied && slot.owner_gen == owner_gen {
            if !slot.reserved {
                return false;
            }
            let was_pinned = slot.module_pinned;
            slot.clear();
            return was_pinned;
        }
    }
    false
}

fn handoff_gp104_recovery_at_removal_with_hooks(
    owner_gen: u64,
    rec: Gp104PmuI2cRecovery,
    module_put: fn(),
) {
    if owner_gen == 0 {
        return;
    }
    let need_put = {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
        let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
        let mut put = false;
        for slot in slots.iter_mut() {
            if slot.occupied && slot.owner_gen == owner_gen {
                if !slot.reserved {
                    break;
                }
                if rec.is_clean() {
                    put = slot.module_pinned;
                    slot.clear();
                } else {
                    rec.write_into_slot(&mut slot.recovery);
                    slot.reserved = false;
                }
                break;
            }
        }
        put
    };
    if need_put {
        module_put();
    }
}

fn handoff_gp104_recovery_at_removal(owner_gen: u64, rec: Gp104PmuI2cRecovery) {
    handoff_gp104_recovery_at_removal_with_hooks(owner_gen, rec, real_gv100_module_put);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Gp104VerifiedResetView {
    retired: bool,
    requires_reset_evidence: bool,
    other_reserved: bool,
}

/// Decide retirement for a verified cold-reset observation against one locked
/// view of the retained table. A concurrent handoff can therefore only be seen
/// either as an active reservation (defer) or as a waiting record (retire or
/// keep for evidence), never as a stale mix of both.
fn gp104_verified_reset_view_with_hooks(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> Gp104VerifiedResetView {
    let mut view = Gp104VerifiedResetView::default();
    if owner_gen == 0 || !is_gp10x_pmu_i2c_boot0(boot0) {
        return view;
    }
    let Some(uuid) = silicon_uuid.filter(|u| *u != [0u8; 16]) else {
        return view;
    };
    let (result, need_put) = {
        let _guard = Gp104RetentionGuard::lock();
        // SAFETY: caller holds `RETAINED_GP104_LOCK` via `Gp104RetentionGuard`.
        let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
        let mut need_put = false;
        for slot in slots.iter_mut() {
            if !slot.occupied || slot.silicon_uuid != uuid || slot.boot0 != boot0 {
                continue;
            }
            if slot.reserved {
                if slot.owner_gen != owner_gen {
                    view.other_reserved = true;
                }
                continue;
            }
            if slot.owner_gen > owner_gen {
                continue;
            }
            if slot.recovery.requires_reset_evidence() {
                view.requires_reset_evidence = true;
                continue;
            }
            if !view.retired {
                need_put |= slot.module_pinned;
                slot.clear();
                view.retired = true;
            }
        }
        (view, need_put)
    };
    if need_put {
        module_put();
    }
    result
}

fn gp104_verified_reset_view(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
) -> Gp104VerifiedResetView {
    gp104_verified_reset_view_with_hooks(
        silicon_uuid,
        boot0,
        owner_gen,
        real_gv100_module_put,
    )
}

#[cfg(test)]
fn retire_waiting_gp104_recovery_after_verified_reset_with_hooks(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    owner_gen: u64,
    module_put: fn(),
) -> bool {
    gp104_verified_reset_view_with_hooks(silicon_uuid, boot0, owner_gen, module_put).retired
}

/// Retries restoring any retained GV100 P0 baseline during device teardown while the PCI
/// operation mutex is held and BAR0 is still mapped, then hands off any remaining pending
/// P0 baseline or PMU VOLT rollback once into `RETAINED_GV100_RECOVERY` (consuming the
/// removing owner's local copy so a delayed final `close_resources` can never republish
/// stale state after a re-probe) or frees the reservation when completely clean.
///
/// Returns:
/// - `0` when no GV100 P0 or PMU VOLT recovery remains pending;
/// - `-5` (`-EIO`) when GV100 P0 restoration remained `Incomplete` (baseline handed off);
/// - `-11` (`-EAGAIN`) when P0 clocks are restored but a raised PMU VOLT override still
///   awaits a live PMU session to step voltage back down (rollback record handed off).
/// # Safety
/// `storage` is a live `KernelGpu` whose owner holds the serialized operation lock
/// before `nv_rs_pci_mark_removed` tears down register access.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_retry_gv100_p0_restore(storage: *mut KernelGpu) -> i32 {
    unsafe {
        if !valid(storage) {
            return -22;
        }
        if let Some(saved_p0) = (*storage).retained_gv100_p0.get() {
            let mut io = DirectPciRegIo((*storage).pci.as_ptr());
            if nv_rs_core::gpu::gv100_p0_boost::restore_gv100_p0(
                &mut io,
                saved_p0,
                |us| nv_rs_os_busy_us(us),
            ) == nv_rs_core::gpu::gv100_p0_boost::P0RestoreOutcome::Restored
            {
                (*storage).retained_gv100_p0.set(None);
            }
        }
        if let Some(orig_speed) = (*storage).retained_gv100_idle_pcie_gen.get() {
            let mut io = DirectPciRegIo((*storage).pci.as_ptr());
            let bif = nv_rs_core::gpu::pcie_bif::PcieBifState::new(
                nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
            );
            if matches!(
                bif.transition_link_speed_with_retrain_tracked(
                    &mut io,
                    orig_speed,
                    orig_speed,
                    |us| nv_rs_os_busy_us(us),
                ),
                Ok((_, after)) if after >= orig_speed
            ) {
                (*storage).retained_gv100_idle_pcie_gen.set(None);
            }
        }
        let rem_p0 = (*storage).retained_gv100_p0.take();
        let rem_volt = (*storage).retained_gv100_pmu_volt.take();
        let rem_pcie = (*storage).retained_gv100_idle_pcie_gen.take();
        if (*storage).gv100_slot_owned.replace(false) {
            handoff_gv100_recovery_at_removal(
                (*storage).gv100_owner_gen,
                rem_p0,
                rem_volt,
                rem_pcie,
            );
        }
        if rem_p0.is_some() || rem_pcie.is_some() {
            -5
        } else if rem_volt.is_some() {
            -11
        } else {
            0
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
            nv_rs_bringup_note(pci, 0x4c47_0025, 5);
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
        let owner = (*storage).gv100_owner_gen;
        let (bar0_ok, tls_ok, settled_ok) = restore_gen2_snapshot_direct(pci, retained);
        if bar0_ok && tls_ok && settled_ok {
            (*storage).pcie_gen2_retained.set(None);
            let _ = release_pcie_gen2_recovery_for_owner(owner, real_gv100_module_put);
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
            if handoff_pcie_gen2_recovery_for_owner(owner, real_gv100_module_put) {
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
        let gpu_id = (*storage).pci_identity.map_or(0, PciIdentity::gpu_id);
        if !out_gpu_id.is_null() {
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

/// Record a failed S3/S4 resume that left the device powered down in D3hot,
/// preserving suspended / `restart_runtime` state so a subsequent system or
/// runtime resume retries power-on cleanly.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_resume_fail(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).fail_resume();
    }
}

/// The references that count against a runtime suspend: all but the first-open `GpuLease` of
/// the parked `nvidia_rs_rtN` worker, which the suspend retires. A live GPU has at least its
/// owner's reference, so none is an error.
///
/// The GV100 worker also parks with its `LockedGpuRegisters`. The lease in that guard must
/// count: the guard holds the operation lock, and `nv_rs_gpu_pm_verify_alive` would wait for
/// it before the suspend stops the worker. A GV100 that was opened therefore stays in D0.
#[inline]
const fn effective_runtime_suspend_refs(refs: u32, worker_parked: bool) -> Result<u32, i32> {
    match refs {
        0 => Err(-22),
        2.. if worker_parked => Ok(refs - 1),
        _ => Ok(refs),
    }
}

/// RTD3 dynamic runtime suspend (`nv_pmops_runtime_suspend` -> `rm_transition_dynamic_power`).
/// Returns `1` to perform D3 transition, `0` for no-op, `-11` (`-EAGAIN`) if
/// active leases hold the GPU, or negative errno.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver, and `worker_parked` is
/// `nv_rs_gpu_owner_runtime_pm_parked()` of its owner.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_suspend(
    storage: *mut KernelGpu,
    runtime_was_active: bool,
    worker_parked: *const AtomicBool,
) -> i32 {
    // SAFETY: the caller keeps `storage` and the owner that `worker_parked` points into live, and
    // the worker only accesses that flag atomically.
    unsafe {
        if !valid(storage) {
            return -22;
        }
        let state = (&*ptr::addr_of!((*storage).lifetime)).load(Ordering::Acquire);
        if state & (REMOVED | CLOSED) != 0 {
            return -19;
        }
        // After the references: a retiring worker clears the flag before it drops its lease, so
        // a set flag means that `state` counts that lease.
        let parked = (*worker_parked).load(Ordering::Acquire);
        let effective_refs = match effective_runtime_suspend_refs(state & REFERENCES, parked) {
            Ok(refs) => refs,
            Err(errno) => return errno,
        };
        let pm = &*ptr::addr_of!((*storage).pm);
        let _ = pm.evaluate_rtd3_policy(0, effective_refs);
        match pm.runtime_suspend(effective_refs, runtime_was_active) {
            Ok(RuntimeSuspendDecision::Noop) => 0,
            Ok(RuntimeSuspendDecision::Perform) => 1,
            Err(errno) => errno,
        }
    }
}

/// Begin RTD3 dynamic runtime resume (`nv_pmops_runtime_resume`).
/// Returns `1` when caller must restore D0, recover retained DMA, restart runtime
/// engines if `out_flags & PM_RESUME_FLAG_RESTART_RUNTIME`, and then call
/// `nv_rs_gpu_pm_runtime_resume_finish`; `0` for no-op; or `< 0`.
/// Preserves `PM_FLAG_RUNTIME_SUSPENDED` and `PM_FLAG_RUNTIME_ENGINES_SAVED` until
/// `nv_rs_gpu_pm_runtime_resume_finish` is called so a failed power-on / retained-DMA
/// recovery can be retried on a subsequent runtime resume.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_resume_begin(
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
        let pm = &*ptr::addr_of!((*storage).pm);
        let from_system = pm.flags() & PM_FLAG_RESUME_FAILED != 0;
        match pm.begin_runtime_resume() {
            RuntimeResumeDecision::Noop => {
                if !out_flags.is_null() {
                    ptr::write(out_flags, 0);
                }
                0
            }
            RuntimeResumeDecision::Perform { restart_runtime } => {
                if !out_flags.is_null() {
                    let mut flags = if restart_runtime {
                        PM_RESUME_FLAG_RESTART_RUNTIME
                    } else {
                        0
                    };
                    if from_system {
                        flags |= PM_RESUME_FLAG_FROM_SYSTEM;
                    }
                    ptr::write(out_flags, flags);
                }
                1
            }
        }
    }
}

/// Complete RTD3 dynamic runtime resume after PCI power-on and retained-DMA recovery succeed.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_runtime_resume_finish(storage: *mut KernelGpu) {
    unsafe {
        if !valid(storage) {
            return;
        }
        (&*ptr::addr_of!((*storage).pm)).finish_runtime_resume();
    }
}

/// RTD3 dynamic runtime resume (`nv_pmops_runtime_resume`), committing immediately.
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

/// Query whether the GPU is currently in RTD3 runtime suspend.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_is_runtime_suspended(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        (&*ptr::addr_of!((*storage).pm)).is_runtime_suspended()
    }
}

/// Query whether a prior system S3/S4 resume failed before restoring hardware to D0
/// (`PM_FLAG_RESUME_FAILED`). Used by `nv_rs_pmops_prepare` with `DPM_FLAG_SMART_PREPARE`
/// to disable `direct_complete` so the next system suspend/resume cycle retries resume.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_has_resume_failed(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        (&*ptr::addr_of!((*storage).pm)).has_resume_failed()
    }
}

/// Returns true for GPUs bound solely for read-only diagnostics (Kepler GK10x,
/// whose first open refuses with `-EOPNOTSUPP` before enabling PCI Bus Master).
/// PM resume and AER recovery must not enable Bus Master for these devices.
/// # Safety
/// `storage` is a live `KernelGpu` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_is_diagnostic_only(storage: *const KernelGpu) -> bool {
    unsafe {
        if !valid(storage) {
            return false;
        }
        let (Ok(arch), Ok(impl_id)) = (
            u8::try_from((*storage).architecture),
            u8::try_from((*storage).implementation),
        ) else {
            return false;
        };
        nv_rs_core::gpu::legacy_hal::chip::profile_for_arch_impl(arch, impl_id)
            .is_some_and(|p| p.id.is_kepler())
    }
}

const _: () = assert!(mem::size_of::<ProbeInfo>() == 20);

/// Serialize users of `RETAINED_GP104_RECOVERY` across the PM tests and the DMA fixture.
#[cfg(test)]
pub(crate) fn gp104_recovery_table() -> std::sync::MutexGuard<'static, ()> {
    static TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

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

    #[test]
    fn rtd3_runtime_resume_preserves_state_and_restart_intent_across_failed_recovery() {
        let pm = PmState::new();
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 0);

        // First runtime resume attempt begins, then fails retained-DMA recovery before commit.
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 0);

        // Retry runtime resume must still observe runtime-suspended state AND restart_runtime.
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 0);

        // Once recovery succeeds, finish_runtime_resume commits the transition once.
        pm.finish_runtime_resume();
        assert!(!pm.is_runtime_suspended());
        assert_eq!(pm.transitions(), 1);
        assert_eq!(pm.begin_runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(pm.runtime_resume(), RuntimeResumeDecision::Noop);

        // Extra finish call is a no-op and does not double-count transitions.
        pm.finish_runtime_resume();
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn rtd3_failed_runtime_resume_preserves_restart_intent_for_system_suspend_and_idle_retry() {
        // Case 1: System suspend after a failed runtime resume keeps saved restart_runtime intent.
        let pm = PmState::new();
        assert_eq!(
            pm.runtime_suspend(1, true),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        // Recovery failed (no finish_runtime_resume). Entering S3 with runtime_was_active=false
        // still preserves PM_FLAG_RUNTIME_ENGINES_SAVED.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Perform)
        );
        // While system-suspended, finish_runtime_resume must NOT clear PM_FLAG_SUSPENDED.
        pm.finish_runtime_resume();
        assert!(pm.is_suspended());
        assert_eq!(pm.transitions(), 0);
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
        assert_eq!(pm.transitions(), 1);

        // Case 2: Idle GPU (runtime_was_active=false) failed runtime resume preserves restart=false.
        let idle_pm = PmState::new();
        assert_eq!(
            idle_pm.runtime_suspend(1, false),
            Ok(RuntimeSuspendDecision::Perform)
        );
        assert_eq!(
            idle_pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: false,
            }
        );
        assert!(idle_pm.is_runtime_suspended());
        assert_eq!(
            idle_pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: false,
            }
        );
        idle_pm.finish_runtime_resume();
        assert!(!idle_pm.is_runtime_suspended());
        assert_eq!(idle_pm.transitions(), 1);
    }

    #[test]
    fn failed_system_resume_retries_on_system_resume_next_s3_cycle_or_runtime_resume() {
        // 1. Direct system-resume retry after PCI enable failure (quarantine == NONE).
        let pm = PmState::new();
        assert_eq!(
            pm.begin_suspend(PmAction::Hibernate, true),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: true,
                restart_runtime: true,
            }
        );
        // PCI power-on failed -> fail_resume() instead of finish_resume().
        pm.fail_resume();
        assert!(pm.is_suspended());
        assert_eq!(pm.transitions(), 0);
        // Immediate system-resume retry still performs power-on with saved flags.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: true,
                restart_runtime: true,
            }
        );
        pm.finish_resume();
        assert!(!pm.is_suspended());
        assert_eq!(pm.transitions(), 1);

        // 2. Failed system resume followed by another S3 suspend + resume cycle does NOT
        //    leak suspend_count into NestedRemaining; the next resume retries power-on.
        let pm2 = PmState::new();
        assert_eq!(
            pm2.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm2.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm2.fail_resume();
        assert_eq!(pm2.suspend_count(), 0);
        // Next system suspend treats already-D3hot GPU as Nested without incrementing depth.
        assert_eq!(
            pm2.begin_suspend(PmAction::Standby, false),
            Ok(SuspendDecision::Nested)
        );
        assert_eq!(pm2.suspend_count(), 0);
        assert!(pm2.is_suspended());
        // Next system resume performs power-on and preserves restart_runtime.
        assert_eq!(
            pm2.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm2.finish_resume();
        assert!(!pm2.is_suspended());
        assert_eq!(pm2.transitions(), 1);

        // 3. Failed system resume followed by runtime PM wakeup retries power-on cleanly
        //    via begin_runtime_resume() + finish_runtime_resume().
        let pm3 = PmState::new();
        assert_eq!(
            pm3.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        // While cleanly system-suspended (before resume failure), runtime resume is a Noop.
        assert_eq!(pm3.begin_runtime_resume(), RuntimeResumeDecision::Noop);
        assert_eq!(
            pm3.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm3.fail_resume();
        // Runtime suspend stays Noop (device is already powered down in D3hot).
        assert_eq!(pm3.runtime_suspend(1, false), Ok(RuntimeSuspendDecision::Noop));
        // Runtime resume now retries power-on and preserves restart_runtime.
        assert_eq!(
            pm3.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        // If runtime resume also fails before commit, state remains retryable.
        assert!(pm3.is_suspended());
        assert_eq!(pm3.transitions(), 0);
        assert_eq!(
            pm3.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        pm3.finish_runtime_resume();
        assert!(!pm3.is_suspended());
        assert!(!pm3.is_runtime_suspended());
        assert_eq!(pm3.transitions(), 1);
        assert_eq!(pm3.begin_resume(), ResumeDecision::AlreadyRunning);
        assert_eq!(pm3.begin_runtime_resume(), RuntimeResumeDecision::Noop);
    }

    #[test]
    fn has_resume_failed_tracks_failed_resume_until_recovery() {
        let pm = PmState::new();
        assert!(!pm.has_resume_failed());

        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert!(!pm.has_resume_failed());

        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.fail_resume();
        assert!(pm.has_resume_failed());

        // Subsequent system resume recovery clears PM_FLAG_RESUME_FAILED.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        assert!(pm.has_resume_failed());
        pm.finish_resume();
        assert!(!pm.has_resume_failed());

        // Runtime PM wakeup recovery after a failed system resume also clears it.
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.fail_resume();
        assert!(pm.has_resume_failed());
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.has_resume_failed());
        pm.finish_runtime_resume();
        assert!(!pm.has_resume_failed());
    }

    #[test]
    fn pm_failed_resume_preserves_retryable_restart_intent_across_worker_restart_rollback() {
        let pm = PmState::new();
        assert_eq!(
            pm.begin_suspend(PmAction::Standby, true),
            Ok(SuspendDecision::Perform)
        );
        // Simulate resume from a revoked suspend where power-on succeeded, worker restart failed,
        // revocation was re-asserted, PCI rolled back to D3hot, and fail_resume() ran.
        assert_eq!(
            pm.begin_resume(),
            ResumeDecision::Perform {
                from_hibernate: false,
                restart_runtime: true,
            }
        );
        pm.fail_resume();
        assert!(pm.is_suspended());
        assert!(pm.has_resume_failed());
        assert_eq!(pm.transitions(), 0);

        // Subsequent runtime-PM retry still sees restart_runtime=true and commits only on finish.
        assert_eq!(
            pm.begin_runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true,
            }
        );
        assert!(pm.is_suspended());
        pm.finish_runtime_resume();
        assert!(!pm.is_suspended());
        assert!(!pm.has_resume_failed());
        assert_eq!(pm.transitions(), 1);
    }

    #[test]
    fn gv100_durable_recovery_enforces_identity_owner_gen_and_capacity() {
        static TEST_MODULE_PINS: AtomicU32 = AtomicU32::new(0);
        static TEST_MODULE_UNLOADING: AtomicBool = AtomicBool::new(false);
        fn test_module_get() -> bool {
            if TEST_MODULE_UNLOADING.load(Ordering::Acquire) {
                return false;
            }
            TEST_MODULE_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn test_module_put() {
            let prev = TEST_MODULE_PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GV100 recovery module_put");
        }
        fn waiting_for_uuid(uuid: [u8; 16]) -> bool {
            let _guard = Gv100RetentionGuard::lock();
            let slots = unsafe { &*RETAINED_GV100_RECOVERY.0.get() };
            slots
                .iter()
                .any(|slot| slot.occupied && !slot.reserved && slot.silicon_uuid == uuid)
        }
        TEST_MODULE_PINS.store(0, Ordering::Release);
        TEST_MODULE_UNLOADING.store(false, Ordering::Release);

        let uuid_a = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x01,
        ];
        let uuid_b = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x02,
        ];
        let boot0 = nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100;
        let saved_p0_a = nv_rs_core::gpu::gv100_p0_boost::SavedP0State {
            vid_pwm0: nv_rs_core::gpu::gv100_p0_boost::P0_VID_PERIOD,
            vid_pwm1: 0x50,
            ldiv0: 0x8710_0001,
            ldiv1: 0x8710_0001,
            orig_ndiv: [74; 4],
            max_gpc_ndiv: 190,
            cur_gpc_ndiv: 190,
            cur_vid_duty: 0x50,
            tier: nv_rs_core::gpu::gv100_p0_boost::ThermalTier::Full,
        };
        let saved_p0_b = nv_rs_core::gpu::gv100_p0_boost::SavedP0State {
            vid_pwm1: 0x48,
            orig_ndiv: [81; 4],
            cur_vid_duty: 0x48,
            ..saved_p0_a
        };
        let pending_volt_a = PendingPmuVoltRestore {
            cur_uv: 950_000,
            target_uv: 830_000,
        };
        let pending_volt_b = PendingPmuVoltRestore {
            cur_uv: 975_000,
            target_uv: 845_000,
        };

        // 0) Refuse reservation when the module is already unloading or init is uncommitted.
        TEST_MODULE_UNLOADING.store(true, Ordering::Release);
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                9,
                test_module_get,
                test_module_put,
            ),
            (false, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        TEST_MODULE_UNLOADING.store(false, Ordering::Release);

        // 1) Zero/unverifiable UUID, zero owner_gen, and non-GV100/PRI-error boot0 are rejected.
        for (bad_uuid, bad_boot0, bad_gen) in [
            ([0u8; 16], boot0, 10u64),
            (uuid_a, boot0, 0),
            (uuid_a, 0x1320_00a1, 10),
            (uuid_a, 0xbadf_0000, 10),
            (uuid_a, u32::MAX, 10),
        ] {
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    bad_uuid,
                    bad_boot0,
                    bad_gen,
                    test_module_get,
                    test_module_put,
                ),
                (false, None, None)
            );
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 2) Owner 10 reserves slot (pinning module), records P0 + PMU VOLT, and hands off
        //    at removal; module remains pinned while recovery is pending so rmmod fails -EBUSY.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                10,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(update_gv100_recovery_for_owner(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
        ));
        handoff_gv100_recovery_at_removal_with_hooks(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(waiting_for_uuid(uuid_a));
        assert!(has_any_waiting_gv100_recovery());
        // Post-handoff mutations and duplicate handoffs from Owner 10 are no-ops.
        assert!(!update_gv100_recovery_for_owner(10, None, None));
        handoff_gv100_recovery_at_removal_with_hooks(10, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(waiting_for_uuid(uuid_a));

        // 3) Unverifiable re-probe (None / zero UUID) and non-GV100/PRI-error boot0 block
        //    replay AND preserve the waiting record and its module pin.
        for (probe_uuid, probe_boot0) in [
            (None, boot0),
            (Some([0u8; 16]), boot0),
            (Some(uuid_a), 0x1320_00a1),
            (Some(uuid_a), 0xbadf_0000),
            (Some(uuid_a), u32::MAX),
        ] {
            assert_eq!(
                claim_retained_gv100_recovery_on_probe(probe_uuid, probe_boot0, 11),
                (None, None, false)
            );
        }
        handoff_gv100_recovery_at_removal_with_hooks(11, None, None, test_module_put);
        assert!(waiting_for_uuid(uuid_a));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);

        // 4) Matching re-probe (Owner 12) claims ownership without double-pinning and imports
        //    both P0 and PMU VOLT; concurrent duplicate-UUID reserve is refused without hijacking.
        let (got_p0, got_volt, claimed) =
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 12);
        assert!(claimed);
        assert!(!waiting_for_uuid(uuid_a));
        assert!(is_gv100_slot_owned_by(12));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert_eq!(got_p0, Some(saved_p0_a));
        assert_eq!(got_volt, Some(pending_volt_a));
        // Duplicate live owner cannot steal Owner 12's reserved slot; idempotent call keeps pin=1.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                120,
                test_module_get,
                test_module_put,
            ),
            (false, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(is_gv100_slot_owned_by(12));
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                12,
                test_module_get,
                test_module_put,
            ),
            (true, Some(saved_p0_a), Some(pending_volt_a))
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(update_gv100_recovery_for_owner(
            12,
            None,
            Some(pending_volt_a)
        ));

        // 5) Superseded old owner (Owner 10) can NEVER republish stale P0, clear Owner 12's
        //    slot, or drop its module pin.
        assert!(!update_gv100_recovery_for_owner(10, Some(saved_p0_a), None));
        handoff_gv100_recovery_at_removal_with_hooks(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(is_gv100_slot_owned_by(12));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);

        // Owner 12 finishes rollback cleanly and frees the slot + module pin at removal.
        handoff_gv100_recovery_at_removal_with_hooks(12, None, None, test_module_put);
        assert!(!has_any_waiting_gv100_recovery());
        assert!(!is_gv100_slot_owned_by(12));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        // Even AFTER Owner 12 freed the slot, a delayed close from Owner 10 cannot republish.
        handoff_gv100_recovery_at_removal_with_hooks(
            10,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(!has_any_waiting_gv100_recovery());
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 6) Replacement card (uuid_b) probing or reserving while displaced uuid_a waits NEVER
        //    inherits uuid_a's baseline and NEVER deletes uuid_a's waiting record or pin.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                13,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            13,
            Some(saved_p0_a),
            None,
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            claim_retained_gv100_recovery_on_probe(Some(uuid_b), boot0, 14),
            (None, None, false)
        );
        assert!(waiting_for_uuid(uuid_a));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_b,
                boot0,
                14,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        assert!(waiting_for_uuid(uuid_a));
        handoff_gv100_recovery_at_removal_with_hooks(14, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(waiting_for_uuid(uuid_a));
        // Displaced uuid_a reconciles later (at any PCI BDF) and frees its slot cleanly.
        let (reclaimed_p0, reclaimed_volt, reclaimed) =
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 15);
        assert!(reclaimed);
        assert_eq!(reclaimed_p0, Some(saved_p0_a));
        assert_eq!(reclaimed_volt, None);
        handoff_gv100_recovery_at_removal_with_hooks(15, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 6b) Two waiting GV100 dies swapping PCI BDFs reconcile cleanly in BOTH probe orders
        //     without deleting or clobbering each other's waiting record.
        for claim_b_first in [false, true] {
            let base = if claim_b_first { 40 } else { 20 };
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    uuid_a,
                    boot0,
                    base,
                    test_module_get,
                    test_module_put,
                ),
                (true, None, None)
            );
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    uuid_b,
                    boot0,
                    base + 1,
                    test_module_get,
                    test_module_put,
                ),
                (true, None, None)
            );
            handoff_gv100_recovery_at_removal_with_hooks(
                base,
                Some(saved_p0_a),
                Some(pending_volt_a),
                test_module_put,
            );
            handoff_gv100_recovery_at_removal_with_hooks(
                base + 1,
                Some(saved_p0_b),
                Some(pending_volt_b),
                test_module_put,
            );
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
            assert!(waiting_for_uuid(uuid_a));
            assert!(waiting_for_uuid(uuid_b));

            let order = if claim_b_first {
                [
                    (uuid_b, saved_p0_b, pending_volt_b, base + 2),
                    (uuid_a, saved_p0_a, pending_volt_a, base + 3),
                ]
            } else {
                [
                    (uuid_a, saved_p0_a, pending_volt_a, base + 2),
                    (uuid_b, saved_p0_b, pending_volt_b, base + 3),
                ]
            };
            for (u, expected_p0, expected_volt, owner_gen) in order {
                let (p0, volt, ok) =
                    claim_retained_gv100_recovery_on_probe(Some(u), boot0, owner_gen);
                assert!(ok);
                assert_eq!(p0, Some(expected_p0));
                assert_eq!(volt, Some(expected_volt));
            }
            assert!(!has_any_waiting_gv100_recovery());
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
            handoff_gv100_recovery_at_removal_with_hooks(base + 2, None, None, test_module_put);
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
            handoff_gv100_recovery_at_removal_with_hooks(base + 3, None, None, test_module_put);
            assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        }

        // 6c) Verified hardware cold reset (`REG_DEVINIT_COMPLETED` bit 1 clear) retires ONLY
        //     the matching waiting die's superseded pre-reset recovery record and releases its
        //     pin, while rejecting bus/PRI errors, unverifiable UUIDs, active slots, and
        //     leaving any other die's waiting record untouched.
        assert!(is_verified_cold_reset_word(0));
        assert!(!is_verified_cold_reset_word(
            nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT
        ));
        assert!(!is_verified_cold_reset_word(0xbadf_5040));
        assert!(!is_verified_cold_reset_word(0xbad0_0000));
        assert!(!is_verified_cold_reset_word(u32::MAX));

        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                60,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_b,
                boot0,
                61,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        // Active (`reserved`) slot for uuid_a cannot be retired as waiting.
        assert!(!retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
            Some(uuid_a),
            boot0,
            62,
            test_module_put,
        ));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        handoff_gv100_recovery_at_removal_with_hooks(
            60,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            61,
            Some(saved_p0_b),
            Some(pending_volt_b),
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        // Unverifiable UUID, zero gen, non-GV100 boot0, and superseded gen are rejected.
        for (u, b, g) in [
            (None, boot0, 62u64),
            (Some([0u8; 16]), boot0, 62),
            (Some(uuid_a), boot0, 0),
            (Some(uuid_a), 0x1320_00a1, 62),
            (Some(uuid_a), 0xbadf_5040, 62),
            (Some(uuid_a), boot0, 59),
        ] {
            assert!(!retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
                u,
                b,
                g,
                test_module_put,
            ));
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 2);
        assert!(waiting_for_uuid(uuid_a));
        assert!(waiting_for_uuid(uuid_b));
        // Verified cold reset of uuid_a retires ONLY uuid_a and leaves uuid_b intact.
        assert!(retire_waiting_gv100_recovery_after_verified_reset_with_hooks(
            Some(uuid_a),
            boot0,
            62,
            test_module_put,
        ));
        assert!(!waiting_for_uuid(uuid_a));
        assert!(waiting_for_uuid(uuid_b));
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        // Clean up uuid_b via normal claim + handoff.
        let (b_p0, b_volt, b_ok) = claim_retained_gv100_recovery_on_probe(Some(uuid_b), boot0, 63);
        assert!(b_ok);
        assert_eq!(b_p0, Some(saved_p0_b));
        assert_eq!(b_volt, Some(pending_volt_b));
        handoff_gv100_recovery_at_removal_with_hooks(63, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 6d) Same-binding UUID resolution after a verified reset retires the matching
        //     waiting payload before either runtime reservation or PMU retry can import it.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                70,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            70,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1);
        assert!(retire_waiting_after_late_uuid_if_verified_reset(
            true,
            false,
            Some(uuid_a),
            boot0,
            71,
            test_module_put,
        ));
        assert!(!fixture_waiting_gv100_recovery(uuid_a), "verified-reset reservation must retire the superseded waiting record");
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0, "verified-reset retirement must release the old record pin");
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                71,
                test_module_get,
                test_module_put,
            ),
            (true, None, None),
            "verified-reset reservation must not import the superseded payload"
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1, "fresh reservation must balance the retired pin");
        handoff_gv100_recovery_at_removal_with_hooks(71, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // PMU retry uses the same pre-import retirement rule, then observes no claimable slot.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                72,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            72,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(retire_waiting_after_late_uuid_if_verified_reset(
            true,
            false,
            Some(uuid_a),
            boot0,
            73,
            test_module_put,
        ));
        assert_eq!(
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 73),
            (None, None, false),
            "verified-reset PMU retry must not import the superseded payload"
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0, "PMU retry retirement must release exactly one old pin");

        // Without verified-reset evidence, legitimate waiting recovery remains claimable.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_a,
                boot0,
                74,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(
            74,
            Some(saved_p0_a),
            Some(pending_volt_a),
            test_module_put,
        );
        assert!(!retire_waiting_after_late_uuid_if_verified_reset(
            false,
            false,
            Some(uuid_a),
            boot0,
            75,
            test_module_put,
        ));
        let (unverified_p0, unverified_volt, unverified_claimed) =
            claim_retained_gv100_recovery_on_probe(Some(uuid_a), boot0, 75);
        assert!(unverified_claimed, "unverified reset must preserve legitimate recovery import");
        assert_eq!(unverified_p0, Some(saved_p0_a));
        assert_eq!(unverified_volt, Some(pending_volt_a));
        handoff_gv100_recovery_at_removal_with_hooks(75, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // Late resolution for one die cannot retire a different die's waiting record.
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                uuid_b,
                boot0,
                76,
                test_module_get,
                test_module_put,
            ),
            (true, None, None)
        );
        handoff_gv100_recovery_at_removal_with_hooks(76, Some(saved_p0_b), None, test_module_put);
        assert!(!retire_waiting_after_late_uuid_if_verified_reset(
            true,
            false,
            Some(uuid_a),
            boot0,
            77,
            test_module_put,
        ));
        assert!(fixture_waiting_gv100_recovery(uuid_b), "verified reset for another die must leave its record untouched");
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 1, "unrelated waiting record must retain its module pin");
        let (_, _, unrelated_claimed) = claim_retained_gv100_recovery_on_probe(Some(uuid_b), boot0, 77);
        assert!(unrelated_claimed);
        handoff_gv100_recovery_at_removal_with_hooks(77, None, None, test_module_put);
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);

        // 7) Full 32-slot recovery table holds 32 pins, rejects a 33rd unique UUID without
        //    leaking a pin, and releases all 32 pins on clean handoff.
        for i in 0u8..32 {
            let mut slot_uuid = uuid_a;
            slot_uuid[15] = i + 1;
            assert_eq!(
                reserve_gv100_recovery_slot_with_hooks(
                    slot_uuid,
                    boot0,
                    100 + u64::from(i),
                    test_module_get,
                    test_module_put,
                ),
                (true, None, None)
            );
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 32);
        let mut overflow_uuid = uuid_a;
        overflow_uuid[15] = 33;
        assert_eq!(
            reserve_gv100_recovery_slot_with_hooks(
                overflow_uuid,
                boot0,
                200,
                test_module_get,
                test_module_put,
            ),
            (false, None, None)
        );
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 32);
        for i in 0u8..32 {
            handoff_gv100_recovery_at_removal_with_hooks(
                100 + u64::from(i),
                None,
                None,
                test_module_put,
            );
        }
        assert_eq!(TEST_MODULE_PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_waiting_gv100_recovery());
    }
    #[test]
    fn runtime_suspend_accounts_for_parked_worker_internal_lease() {
        let pm = PmState::new();
        let suspend = |refs, runtime_was_active, worker_parked| {
            effective_runtime_suspend_refs(refs, worker_parked)
                .and_then(|refs| pm.runtime_suspend(refs, runtime_was_active))
        };
        // No reference at all is an accounting error, with or without a parked worker.
        assert_eq!(suspend(0, true, true), Err(-22));
        assert_eq!(suspend(0, false, false), Err(-22));
        // The owner's own reference is never discounted.
        assert_eq!(effective_runtime_suspend_refs(1, true), Ok(1));
        // Without a runtime worker, refs == 2 means an external lease -> -EAGAIN (-11).
        assert_eq!(suspend(2, false, false), Err(-11));
        // A worker that starts, or stopped and is not joined yet, holds no lease to discount:
        // the second reference is an external lease.
        assert_eq!(suspend(2, true, false), Err(-11));
        // Owner (1) + parked worker (1) + live external lease, or the register guard that the
        // GV100 worker parks with (1) = refs 3 -> -EAGAIN (-11).
        assert_eq!(suspend(3, true, true), Err(-11));
        // Owner (1) + parked runtime worker internal GpuLease (1) = refs 2 -> Perform.
        assert_eq!(suspend(2, true, true), Ok(RuntimeSuspendDecision::Perform));
        assert_eq!(
            pm.runtime_resume(),
            RuntimeResumeDecision::Perform {
                restart_runtime: true
            }
        );
    }

    #[test]
    fn gp104_recovery_survives_halt_timeout_removal_and_rebind() {
        let _table = gp104_recovery_table();
        static TEST_GP104_PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            TEST_GP104_PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = TEST_GP104_PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GP104 module pin put");
        }

        let uuid_a = [0x42u8; 16];
        let uuid_b = [0x99u8; 16];
        let boot0 = 0x1340_00a1;

        let mut timed_out_sec2 = nv_rs_core::gpu::gp106_sec2_run::State::new();
        timed_out_sec2.submitted = true;
        timed_out_sec2.resources.running = true;
        timed_out_sec2.resources.mapped = true;
        timed_out_sec2.resources.pinned = true;
        timed_out_sec2.resources.space = true;
        timed_out_sec2.resources.instance = true;
        timed_out_sec2.saved_irq = Some(0x200);

        let mut rec = Gp104PmuI2cRecovery::default();
        rec.set_sec2_state(Some(&timed_out_sec2));
        rec.sec2_root = 0x1_ffe0_0000;
        rec.set_wpr_obligation(true);
        rec.set_pramin_restore(Some(0x0010_0000));

        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid_a, boot0, 1, pin_get, pin_put);
        assert!(ok && prev.is_none());
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 1);

        // Simulate PCI removal while SEC2 halt timeout + PRAMIN restore remain unresolved.
        handoff_gp104_recovery_at_removal_with_hooks(1, rec, pin_put);
        assert!(has_any_waiting_gp104_recovery());
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 1);

        // Another card (uuid_b) cannot claim uuid_a's unresolved state.
        assert!(claim_retained_gp104_recovery_on_probe(Some(uuid_b), boot0, 2).is_none());

        // Rebind of uuid_a claims the exact retained SEC2 + PRAMIN + WPR recovery state.
        let claimed = claim_retained_gp104_recovery_on_probe(Some(uuid_a), boot0, 3).unwrap();
        let decoded = claimed.sec2_state().unwrap();
        assert_eq!(decoded.submitted, timed_out_sec2.submitted);
        assert_eq!(decoded.resources, timed_out_sec2.resources);
        assert_eq!(decoded.saved_irq, timed_out_sec2.saved_irq);
        assert_eq!(decoded.irq_restored, timed_out_sec2.irq_restored);
        assert_eq!(claimed.sec2_root, 0x1_ffe0_0000);
        assert!(claimed.wpr_unresolved());
        assert!(claimed.wpr_owned());
        assert_eq!(claimed.pramin_restore(), Some(0x0010_0000));
        assert!(!has_any_waiting_gp104_recovery());

        // Once reconciled cleanly, removal frees the slot and drops the module pin.
        handoff_gp104_recovery_at_removal_with_hooks(3, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 0);

        // Verified hardware cold reset retires waiting GP104 recovery cleanly.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid_a, boot0, 4, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(4, rec, pin_put);
        assert!(retire_waiting_gp104_recovery_after_verified_reset_with_hooks(
            Some(uuid_a),
            boot0,
            5,
            pin_put,
        ));
        assert_eq!(TEST_GP104_PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_waiting_gp104_recovery());
    }

    #[test]
    fn gp104_open_claim_or_defer_decides_from_one_same_die_view() {
        let _table = gp104_recovery_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GP104 same-die view pin put");
        }

        let uuid = [0x6du8; 16];
        let boot0 = 0x1360_00a1;
        let mut rec = Gp104PmuI2cRecovery::default();
        rec.set_pramin_restore(Some(0x0010_0000));

        // A waiting same-die record is claimed atomically for the successor.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 1, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(1, rec, pin_put);
        let claimed = claim_or_defer_same_die_gp104_recovery(uuid, boot0, 2)
            .unwrap()
            .expect("waiting same-die record must be claimed");
        assert_eq!(claimed.pramin_restore(), Some(0x0010_0000));
        assert!(!has_any_waiting_gp104_recovery());
        handoff_gp104_recovery_at_removal_with_hooks(2, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // A still-reserved same-die owner defers instead of claiming.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 3, pin_get, pin_put);
        assert!(ok && prev.is_none());
        assert_eq!(
            claim_or_defer_same_die_gp104_recovery(uuid, boot0, 4).err(),
            Some(-16)
        );
        handoff_gp104_recovery_at_removal_with_hooks(3, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // A waiting record for another die is neither deferred nor claimed.
        let other_uuid = [0x7eu8; 16];
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(other_uuid, boot0, 5, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(5, rec, pin_put);
        assert!(claim_or_defer_same_die_gp104_recovery(uuid, boot0, 6)
            .unwrap()
            .is_none());
        let other_claimed = claim_or_defer_same_die_gp104_recovery(other_uuid, boot0, 7)
            .unwrap()
            .expect("waiting record for another die must be claimable by its own die");
        assert_eq!(other_claimed.pramin_restore(), Some(0x0010_0000));
        handoff_gp104_recovery_at_removal_with_hooks(7, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn gp104_verified_reset_view_decides_retire_defer_and_reserve_atomically() {
        let _table = gp104_recovery_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced GP104 verified-reset pin put");
        }

        let uuid = [0xa7u8; 16];
        let boot0 = 0x1360_00a1;
        let mut rec = Gp104PmuI2cRecovery::default();
        rec.set_pramin_restore(Some(0x0010_0000));

        // A waiting record with a posted baseline is retired atomically.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 1, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(1, rec, pin_put);
        let view = gp104_verified_reset_view_with_hooks(Some(uuid), boot0, 2, pin_put);
        assert!(view.retired);
        assert!(!view.requires_reset_evidence);
        assert!(!view.other_reserved);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
        assert!(!has_any_waiting_gp104_recovery());

        // A waiting record lacking reset evidence is kept for cleanup.
        let mut unproven = rec;
        unproven.set_reset_evidence_required(true);
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 3, pin_get, pin_put);
        assert!(ok && prev.is_none());
        handoff_gp104_recovery_at_removal_with_hooks(3, unproven, pin_put);
        let view = gp104_verified_reset_view_with_hooks(Some(uuid), boot0, 4, pin_put);
        assert!(!view.retired);
        assert!(view.requires_reset_evidence);
        assert!(!view.other_reserved);
        assert!(has_any_waiting_gp104_recovery());
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        // Reclaim and clear the unproven record before the reservation case.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 5, pin_get, pin_put);
        assert!(ok && prev.is_some());
        handoff_gp104_recovery_at_removal_with_hooks(5, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);

        // A still-reserved record from another owner is observed as busy in
        // the same locked view, not retired or treated as waiting.
        let (ok, prev) =
            reserve_gp104_recovery_slot_with_hooks(uuid, boot0, 6, pin_get, pin_put);
        assert!(ok && prev.is_none());
        {
            let _guard = Gp104RetentionGuard::lock();
            // SAFETY: test holds the retention lock while updating the slot.
            let slots = unsafe { &mut *RETAINED_GP104_RECOVERY.0.get() };
            let slot = slots
                .iter_mut()
                .find(|slot| slot.occupied && slot.owner_gen == 6)
                .unwrap();
            rec.write_into_slot(&mut slot.recovery);
        }
        let view = gp104_verified_reset_view_with_hooks(Some(uuid), boot0, 7, pin_put);
        assert!(!view.retired);
        assert!(!view.requires_reset_evidence);
        assert!(view.other_reserved);
        assert_eq!(PINS.load(Ordering::Acquire), 1);
        handoff_gp104_recovery_at_removal_with_hooks(6, Gp104PmuI2cRecovery::default(), pin_put);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn pmu_i2c_recovery_slot_accepts_gp104_and_gp106_boot0_only() {
        let _table = gp104_recovery_table();
        static PINS: AtomicU32 = AtomicU32::new(0);
        fn pin_get() -> bool {
            PINS.fetch_add(1, Ordering::AcqRel);
            true
        }
        fn pin_put() {
            let prev = PINS.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "unbalanced PMU I2C module pin put");
        }

        // GP104 (0x134) and GP106 (0x136) share the LS PMU I2C recovery slots.
        for boot0 in [0x1340_00a1u32, 0x1360_00a1] {
            let (ok, prev) =
                reserve_gp104_recovery_slot_with_hooks([0x5a; 16], boot0, 1, pin_get, pin_put);
            assert!(ok && prev.is_none(), "{boot0:#x}");
            handoff_gp104_recovery_at_removal_with_hooks(1, Gp104PmuI2cRecovery::default(), pin_put);
            assert_eq!(PINS.load(Ordering::Acquire), 0);
        }
        // Every other Pascal/Maxwell chip field keeps the slot closed.
        for boot0 in [0x1300_00a1u32, 0x1320_00a1, 0x1370_00a1, 0x1280_00a1, u32::MAX] {
            let (ok, prev) =
                reserve_gp104_recovery_slot_with_hooks([0x5a; 16], boot0, 2, pin_get, pin_put);
            assert!(!ok && prev.is_none(), "{boot0:#x}");
        }
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }
}

#[cfg(test)]
mod gen2_retention_tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;

    // These tests share the module-lifetime retention table and the GETS/PUTS counters;
    // serialize them so one test's reservation/release cannot race another's asserts.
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
    fn bridge_obligation_settlement_accepts_speed_up_to_lower_restored_target() {
        use nv_rs_core::gpu::pcie_bif::LINK_STATUS_TRAINING_BIT;
        let status = |speed: u32| speed << 16;
        // Endpoint target 4, restored bridge target 2: settling at 1 or 2 is legitimate.
        assert!(gen2_link_status_settled_between(status(1), 1, 2));
        assert!(gen2_link_status_settled_between(status(2), 1, 2));
        assert!(!gen2_link_status_settled_between(status(3), 1, 2));
        assert!(!gen2_link_status_settled_between(status(0), 1, 2));
        // Training must have completed even at an acceptable speed.
        assert!(!gen2_link_status_settled_between(
            status(2) | LINK_STATUS_TRAINING_BIT,
            1,
            2
        ));
        // Exact-speed checks keep requiring equality.
        assert!(gen2_link_status_settled_between(status(2), 2, 2));
        assert!(!gen2_link_status_settled_between(status(1), 2, 2));
    }

    #[test]
    fn retained_gen2_snapshot_reserves_pins_and_adopts_only_for_same_identity() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x1111_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0x9900;
        let dsn = 0x1122_3344_5566_7788u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0001_0000u64;

        // Refusal paths: zero owner, unpinnable module, or no recoverable identity
        // reserve nothing and take no module reference.
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            0, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner,
            id_key,
            dsn,
            boot0,
            DEVICE,
            bridge,
            BRIDGE_DSN, hook_get_refuse,
            hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner, 0, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, 0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, 0, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        // Reservation takes exactly one module reference before any hardware write.
        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let snap = sample(bridge);
        // A payload for a different bridge cannot be stored under this identity.
        assert!(!store_pcie_gen2_recovery_for_owner(
            owner,
            &sample(bridge ^ 1)
        ));
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        // Handoff (failed restore at removal) keeps the pin and waits for re-probe.
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        // Wrong owner, unreadable DSN (unresolved, not a claim), wrong DSN, wrong BDF,
        // wrong PMC_BOOT_0, wrong device or wrong bridge must not touch the record.
        // Known-field mismatches must be ruled out BEFORE an unreadable DSN is
        // classified as unresolved (they are not this record's card).
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(0, id_key, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(9, id_key, PciDsnState::Unreadable, boot0, DEVICE, bridge),
            Gen2Adopt::Unresolved
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                0x1c0a,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Unreadable,
                0x0240_0500,
                DEVICE,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge ^ 1
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key ^ 1,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, 0xdead_beef, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key ^ 1, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, dsn, 0x0240_0500, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, dsn, boot0, 0x1c0a, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, dsn, boot0, DEVICE, bridge ^ 1),
            Gen2Adopt::None
        ));

        // Correct card adopts exactly once, keeping the same pin (no extra get/put).
        let adopter = 0xaaaa_bbbbu64;
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(adopter, id_key, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(10, id_key, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));

        // Confirmed restore releases the slot and its single module reference.
        release_pcie_gen2_recovery_for_owner(adopter, hook_put);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(adopter, id_key, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
    }

    #[test]
    fn no_dsn_card_retains_location_scoped_record_until_restore_confirmed() {
        let _serial = serial();
        // P106-090 has no PCIe DSN capability (pci_get_dsn returns 0). It still
        // reserves a slot and pin before the latch write so a failed teardown restore
        // keeps the snapshot pending instead of discarding the only baseline. The
        // record is location-scoped and adopted only to restore on the same
        // location/model/bridge, blocking bring-up until restoration is confirmed.
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x2222_3333_4444_5555u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0x9a00;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0001_0000u64;
        let locator = 0x8000_0000_0000_1234u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, 0, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));

        // A failed teardown restore hands the record to the waiting table and keeps
        // its single module pin.
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(!reserved_pcie_gen2_recovery_for_owner(owner));

        // A different location/model, a DSN-capable card, or a bridge whose identity
        // cannot be verified does not adopt/restore it.
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key ^ 1, 0, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, 0, boot0 ^ 1, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, 0, boot0, DEVICE, bridge ^ 1),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, 0xdead_beef, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        let unverified_bridge = bridge & !GEN2_BRIDGE_KEY_DSN_VERIFIED;
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, 0, boot0, DEVICE, unverified_bridge),
            Gen2Adopt::Unresolved
        ));

        // Same location/model with no DSN adopts once for restoration; the pin is
        // transferred, not duplicated.
        let adopter = 0x9999_aaaa_bbbb_cccdu64;
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(adopter, id_key, 0, boot0, DEVICE, bridge),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(reserved_pcie_gen2_recovery_for_owner(adopter));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(10, id_key, 0, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));

        // Confirmed restore releases the slot and its single pin.
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(adopter, id_key, 0, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
    }

    fn retain_gen2_bridge_obligation(
        key: u64, locator: u64, dsn: u64, tls: u32, speed: u32,
    ) -> Gen2BridgeObligationHandoff {
        record_gen2_bridge_obligation(&Gv100RetentionGuard::lock(), key, locator, dsn, tls, speed, 0)
    }

    fn bridge_obligation_generation(bridge_key: u64) -> Option<u64> {
        let _guard = Gv100RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let obligations = unsafe { &*GEN2_BRIDGE_OBLIGATIONS.0.get() };
        obligations
            .iter()
            .find(|slot| slot.occupied && slot.bridge_key == bridge_key)
            .map(|slot| slot.generation)
    }

    fn complete_pending_bridge_obligation(bridge_key: u64) -> bool {
        let Some(generation) = bridge_obligation_generation(bridge_key) else {
            return false;
        };
        complete_gen2_bridge_obligation(bridge_key, generation, hook_put)
    }

    #[test]
    fn waiting_gen2_handoff_moves_one_pin_to_the_bridge() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let bridge = 0xc000_0000_0001_0000;
        let key = 0x8000_0000_0000_9b00;
        let boot = 0x0240_0400;
        assert!(reserve_pcie_gen2_recovery_for_owner(
            1, key, 2, boot, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert!(store_pcie_gen2_recovery_for_owner(1, &sample(bridge)));
        assert!(handoff_pcie_gen2_recovery_for_owner(1, hook_put));
        let candidate = waiting_gen2_at_other_address(key, 2, boot, DEVICE).unwrap();
        let snapshot = || pending_gen2_bridge_obligations(bridge, 0, BRIDGE_DSN);
        assert!(matches!(snapshot(), (Gen2BridgeLookup::None, WaitingBridgeLookup::Pending(_))));
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert!(matches!(
            snapshot(),
            (Gen2BridgeLookup::Pending { upstream_tls: 4, orig_speed: 1, .. }, WaitingBridgeLookup::None)
        ));
        assert!(waiting_gen2_at_other_address(key, 2, boot, DEVICE).is_none());
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(complete_pending_bridge_obligation(bridge));
        assert!(matches!(snapshot(), (Gen2BridgeLookup::None, WaitingBridgeLookup::None)));
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert!(!complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn gen2_bridge_obligation_handoff_keeps_the_pin_until_completed() {
        let _serial = serial();
        PUTS.store(0, Ordering::SeqCst);
        let bridge = 0xc000_0000_0001_0000u64;
        let bridge_locator = 0x8000_0000_0000_1234u64;
        // Invalid identities/targets/speeds are refused, never recorded.
        assert_eq!(
            retain_gen2_bridge_obligation(0, bridge_locator, BRIDGE_DSN, 4, 1),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        assert_eq!(
            retain_gen2_bridge_obligation(0x8000_0000_0001_0000, bridge_locator, BRIDGE_DSN, 4, 1),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, bridge_locator, BRIDGE_DSN, 0, 1),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, bridge_locator, BRIDGE_DSN, 6, 1),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, bridge_locator, BRIDGE_DSN, 4, 0),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, bridge_locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::None
        );
        assert!(!bridge_has_pending_gen2_recovery(bridge));

        assert_eq!(
            retain_gen2_bridge_obligation(bridge, bridge_locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, bridge_locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 3,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        // A transient bridge DSN read failure changes the full key but keeps the
        // location; the stored DSN-verified obligation must fail closed, never read
        // as nothing pending. A genuinely different verified bridge is not ours.
        let unverified_same_location = bridge & !GEN2_BRIDGE_KEY_DSN_VERIFIED;
        assert_eq!(
            pending_gen2_bridge_obligations(unverified_same_location, bridge_locator, 0).0,
            Gen2BridgeLookup::Unverified
        );
        assert_eq!(
            pending_gen2_bridge_obligations(unverified_same_location, bridge_locator ^ 0x40, BRIDGE_DSN).0,
            Gen2BridgeLookup::None
        );
        assert_eq!(
            pending_gen2_bridge_obligations(bridge ^ 0x40, bridge_locator, BRIDGE_DSN ^ 1).0,
            Gen2BridgeLookup::None
        );
        assert!(bridge_has_pending_gen2_recovery(bridge));
        // A new reservation behind this port is refused while the obligation is owed.
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            0x5151_0000_0000_0001,
            0x8000_0000_0000_0000u64 | 0x9d00,
            0x1111_2222_3333_4444u64,
            0x0240_0400,
            DEVICE,
            bridge,
            BRIDGE_DSN, hook_get,
            hook_put
        ));
        // An identical handoff dedupes: the existing obligation keeps its own pin,
        // so the caller may release the card record together with its pin. A second
        // obligation with a *different* target for the same port is refused.
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, bridge_locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::AlreadyRecorded
        );
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, bridge_locator, BRIDGE_DSN, 4, 1),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, bridge_locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 3,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        assert_eq!(
            pending_gen2_bridge_obligations(bridge ^ 0x40, bridge_locator, BRIDGE_DSN ^ 1).0,
            Gen2BridgeLookup::None
        );

        // Completion clears the obligation and releases exactly one pin.
        assert!(complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, bridge_locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::None
        );
        assert!(!bridge_has_pending_gen2_recovery(bridge));
        assert!(!complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);

        // Capacity: a full table refuses handoff, so the caller keeps the card
        // record instead of dropping the port obligation.
        for i in 0..4u64 {
            assert_eq!(
                retain_gen2_bridge_obligation(bridge + i, bridge_locator, BRIDGE_DSN, 4, 1),
                Gen2BridgeObligationHandoff::RecordedOwnPin
            );
        }
        assert_eq!(
            retain_gen2_bridge_obligation(bridge + 4, bridge_locator, BRIDGE_DSN, 4, 1),
            Gen2BridgeObligationHandoff::NotRecorded
        );
        for i in 0..4u64 {
            assert!(complete_pending_bridge_obligation(bridge + i));
        }
        assert_eq!(PUTS.load(Ordering::SeqCst), 5);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, bridge_locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::None
        );
    }

    #[test]
    fn bridge_dsn_value_is_compared_and_unreadable_dsn_fails_closed() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let bridge = 0xc000_0000_0001_0000u64;
        let locator = 0x8000_0000_0000_1234u64;
        let unverified = bridge & !GEN2_BRIDGE_KEY_DSN_VERIFIED;
        let other_bridge = bridge ^ 0x40;
        let other_dsn = BRIDGE_DSN ^ 0x55;

        // Bridge-side obligation table: the exact key still replays; an unreadable
        // current DSN fails closed; a different readable raw DSN is a replacement
        // bridge at the same location, not this obligation; the same raw DSN with a
        // changed key is an inconsistent identity and fails closed too.
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 3,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        assert_eq!(
            pending_gen2_bridge_obligations(unverified, locator, 0).0,
            Gen2BridgeLookup::Unverified
        );
        assert_eq!(
            pending_gen2_bridge_obligations(other_bridge, locator, other_dsn).0,
            Gen2BridgeLookup::None
        );
        assert_eq!(
            pending_gen2_bridge_obligations(other_bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Unverified
        );
        assert!(complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);

        // Waiting card record: the same stored raw bridge DSN comparison.
        let owner = 0x7111_2222_3333_4444u64;
        let old_key = 0x8000_0000_0000_0000u64 | 0x9f00;
        let dsn = 0x1243_5678_9abc_def3u64;
        let boot0 = 0x0240_0400u32;
        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, old_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = match pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).1 {
            WaitingBridgeLookup::Pending(candidate) => candidate,
            _ => panic!("waiting port obligation must be found"),
        };
        assert_eq!(candidate.upstream_dsn, BRIDGE_DSN);
        assert!(matches!(
            pending_gen2_bridge_obligations(unverified, locator, 0).1,
            WaitingBridgeLookup::Unverified
        ));
        assert!(matches!(
            pending_gen2_bridge_obligations(other_bridge, locator, other_dsn).1,
            WaitingBridgeLookup::None
        ));
        assert!(matches!(
            pending_gen2_bridge_obligations(other_bridge, locator, BRIDGE_DSN).1,
            WaitingBridgeLookup::Unverified
        ));
        assert!(mark_waiting_gen2_bridge_restored(&candidate, hook_put));
        let kept = waiting_gen2_at_other_address(old_key, dsn, boot0, DEVICE)
            .expect("card-side record stays waiting");
        assert!(retire_waiting_gen2_slot(&kept, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn gen2_retirement_verdict_requires_card_readback_and_bridge_verification() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x4111_2222_3333_4444u64;
        let old_key = 0x8000_0000_0000_0000u64 | 0x9c00;
        let dsn = 0x1234_5678_9abc_def1u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0001_0000u64;
        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, old_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert!(store_pcie_gen2_recovery_for_owner(owner, &sample(bridge)));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));

        // Probe-time: the same card at the same address whose bridge DSN is now
        // unreadable is unresolved (fail closed), not silently "not ours".
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, old_key, dsn, boot0, DEVICE, 0),
            Gen2Adopt::Unresolved
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, old_key, dsn, boot0, DEVICE, 0x8000_0000_0001_0000),
            Gen2Adopt::Unresolved
        ));
        // A different card (different DSN) behind an unreadable bridge is not ours.
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, old_key, dsn ^ 1, boot0, DEVICE, 0),
            Gen2Adopt::None
        ));
        // A different verified bridge key is a genuine mismatch, not unresolved.
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, old_key, dsn, boot0, DEVICE, bridge ^ 1),
            Gen2Adopt::None
        ));

        let candidate = waiting_gen2_at_other_address(old_key ^ 0x40, dsn, boot0, DEVICE)
            .expect("candidate");
        // Unrestored declaration readback or endpoint target: fail closed, never retire.
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 4, true, false),
            Gen2RetireVerdict::CardUnrestored
        );
        assert_eq!(
            verify_gen2_retirement(&candidate, 2, 4, true, true),
            Gen2RetireVerdict::CardUnrestored
        );
        // Restored card + restored bridge target on the captured bridge: retire.
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 4, true, true),
            Gen2RetireVerdict::Retire
        );
        // Restored card, changed bridge or changed bridge target: bridge unverifiable.
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 4, false, true),
            Gen2RetireVerdict::BridgeUnverifiable
        );
        assert_eq!(
            verify_gen2_retirement(&candidate, 1, 1, true, true),
            Gen2RetireVerdict::BridgeUnverifiable
        );
        // A record without a captured bridge target retires on the card-side proof only.
        let mut no_bridge = candidate;
        no_bridge.upstream_tls = 0;
        assert_eq!(
            verify_gen2_retirement(&no_bridge, 1, 0, false, true),
            Gen2RetireVerdict::Retire
        );
        assert_eq!(
            verify_gen2_retirement(&no_bridge, 1, 0, false, false),
            Gen2RetireVerdict::CardUnrestored
        );
        // Leave the table clean for the other tests.
        assert!(retire_waiting_gen2_slot(&candidate, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn waiting_gen2_record_at_another_address_retires_only_when_verified_once() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x3111_2222_3333_4444u64;
        let old_key = 0x8000_0000_0000_0000u64 | 0x9b00;
        let new_key = old_key ^ 0x40;
        let dsn = 0x8877_6655_4433_2211u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0001_0000u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, old_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        assert!(store_pcie_gen2_recovery_for_owner(owner, &sample(bridge)));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));

        // A waiting, module-pinned record of this card is a candidate regardless of
        // the address it was captured at (same-address records whose bridge differs
        // are handled by the same verified gate). Another card's identity is not.
        let same_address =
            waiting_gen2_at_other_address(old_key, dsn, boot0, DEVICE).expect("same-address record");
        assert_eq!(same_address.bdf_key, old_key);
        assert_eq!(
            verify_gen2_retirement(&same_address, 1, 4, true, true),
            Gen2RetireVerdict::Retire
        );
        assert!(waiting_gen2_at_other_address(new_key, 0, boot0, DEVICE).is_none());
        assert!(waiting_gen2_at_other_address(new_key, dsn ^ 1, boot0, DEVICE).is_none());
        assert!(waiting_gen2_at_other_address(new_key, dsn, boot0 ^ 1, DEVICE).is_none());
        assert!(waiting_gen2_at_other_address(new_key, dsn, boot0, 0x1c0a).is_none());
        let candidate =
            waiting_gen2_at_other_address(new_key, dsn, boot0, DEVICE).expect("candidate");
        assert_eq!(candidate.owner_gen, owner);
        assert_eq!(candidate.bdf_key, old_key);
        assert_eq!(candidate.gpu_tls, 1);
        assert_eq!(candidate.orig_speed, 1);

        // A copy that no longer matches the stored record (e.g. changed payload after
        // the readback was taken) retires nothing and keeps the pin.
        let mut stale = candidate;
        stale.backup.xp3g_val3 ^= 0x20;
        assert!(!retire_waiting_gen2_slot(&stale, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(waiting_gen2_at_other_address(new_key, dsn, boot0, DEVICE).is_some());

        // Verified retirement clears the waiting record and releases its one pin.
        assert!(retire_waiting_gen2_slot(&candidate, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(waiting_gen2_at_other_address(new_key, dsn, boot0, DEVICE).is_none());
        // Neither a repeat retirement nor adoption sees the retired record.
        assert!(!retire_waiting_gen2_slot(&candidate, hook_put));
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, old_key, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::None
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn waiting_card_port_obligation_is_discharged_from_the_common_bridge_gate() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x6111_2222_3333_4444u64;
        let old_key = 0x8000_0000_0000_0000u64 | 0x9e00;
        let dsn = 0x1243_5678_9abc_def2u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0001_0000u64;
        let locator = 0x8000_0000_0000_1234u64;
        let unverified = bridge & !GEN2_BRIDGE_KEY_DSN_VERIFIED;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, old_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        // The card is gone; its waiting record still owns the port-side restore.
        assert!(bridge_has_pending_gen2_recovery(bridge));

        // The common pre-dispatch bridge gate finds the waiting record's port work
        // by bridge key, and fails closed when the same location's bridge DSN is
        // transiently unreadable; a different location/bridge is not ours.
        let candidate = match pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).1 {
            WaitingBridgeLookup::Pending(candidate) => candidate,
            _ => panic!("waiting port obligation must be found"),
        };
        assert!(!candidate.upstream_restored);
        assert_eq!(candidate.upstream_tls, 4);
        assert!(matches!(
            pending_gen2_bridge_obligations(unverified, locator, 0).1,
            WaitingBridgeLookup::Unverified
        ));
        assert!(matches!(
            pending_gen2_bridge_obligations(unverified, locator ^ 0x40, BRIDGE_DSN).1,
            WaitingBridgeLookup::None
        ));
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge ^ 0x40, locator, BRIDGE_DSN ^ 1).1,
            WaitingBridgeLookup::None
        ));

        // After hardware readback proves the port target restored, only the port side
        // is marked complete: the captured target and module pin stay, the reservation
        // guard stops refusing, and card-side retirement still needs the card readback.
        assert!(mark_waiting_gen2_bridge_restored(&candidate, hook_put));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).1,
            WaitingBridgeLookup::None
        ));
        assert!(!bridge_has_pending_gen2_recovery(bridge));
        let kept = waiting_gen2_at_other_address(old_key, dsn, boot0, DEVICE)
            .expect("card-side record stays waiting");
        assert_eq!(kept.upstream_tls, 4);
        assert!(kept.upstream_restored);
        assert_eq!(
            verify_gen2_retirement(&kept, 1, 0, false, false),
            Gen2RetireVerdict::CardUnrestored
        );
        assert_eq!(
            verify_gen2_retirement(&kept, 1, 0, false, true),
            Gen2RetireVerdict::Retire
        );
        // A stale copy from before the port-side completion no longer matches the
        // changed record; the refreshed candidate retires it once and releases the pin.
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert!(!complete_pending_bridge_obligation(bridge));
        assert!(!retire_waiting_gen2_slot(&candidate, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(retire_waiting_gen2_slot(&kept, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(waiting_gen2_at_other_address(old_key, dsn, boot0, DEVICE).is_none());
    }

    #[test]
    fn confirmed_restore_completes_bridge_obligation_after_handoff_transfer() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x6222_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa700;
        let dsn = 0x1243_5678_9abc_def4u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0008_0000u64;
        let locator = 0x8000_0000_0000_2007u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");

        // The waiting record transfers into the bridge-obligation table after the
        // successor's combined snapshot was taken, before restoration confirmation.
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_none());
        assert_eq!(occupied_bridge_obligations(bridge), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        // Confirmed restoration completes the transferred obligation and releases its
        // transferred pin instead of reporting Restored while the obligation remains.
        assert!(mark_waiting_gen2_bridge_restored(&candidate, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert_eq!(occupied_bridge_obligations(bridge), 0);
        assert!(!bridge_has_pending_gen2_recovery(bridge));
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN),
            (Gen2BridgeLookup::None, WaitingBridgeLookup::None)
        ));
    }

    #[test]
    fn partial_restore_keeps_the_captured_bridge_target_in_the_waiting_record() {
        let _serial = serial();
        let mut retained = sample(0xc000_0000_0001_0000u64);
        retained.upstream_locator = 0x8000_0000_0000_1234u64;
        // BAR0 readback failed while the port pair was restored and settled: the
        // waiting record records the completed port side but never writes a zero
        // target (a retry must replay the captured pair and be able to finish BAR0).
        let waiting = waiting_gen2_record_after_partial_restore(retained, true, true);
        assert_eq!(waiting.upstream_tls, 4);
        assert_eq!(waiting.upstream_key, retained.upstream_key);
        assert_eq!(waiting.upstream_locator, retained.upstream_locator);
        assert!(waiting.upstream_restored);
        // Port side not settled is not recorded as done, target still preserved.
        let unsettled = waiting_gen2_record_after_partial_restore(retained, true, false);
        assert_eq!(unsettled.upstream_tls, 4);
        assert!(!unsettled.upstream_restored);
    }

    #[test]
    fn unverified_bridge_key_is_not_replayed_across_removal() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x5555_6666_7777_8888u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0x9c00;
        let dsn = 0x1122_3344_5566_7788u64;
        let boot0 = 0x0240_0400u32;
        // A bridge key without bit 62 carries no bridge DSN (BDF and IDs only).
        let unverified = 0x8000_0000_0001_0000u64;
        let verified = 0xc000_0000_0001_0000u64;

        let install = |upstream_key: u64| {
            let _guard = Gv100RetentionGuard::lock();
            // SAFETY: the retention spinlock is held for the whole access.
            let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
            let slot = slots.iter_mut().find(|s| !s.occupied).expect("free slot");
            *slot = RetainedGen2Slot {
                occupied: true,
                reserved: false,
                module_pinned: true,
                owner_gen: owner,
                bdf_key: id_key,
                dsn,
                boot0,
                device: DEVICE,
                upstream_key,
                gpu_tls: 1,
                upstream_tls: 4,
                ..EMPTY_RETAINED_GEN2_SLOT
            };
        };

        // A reservation behind a bridge without a DSN is refused before any hardware
        // write: such a record could never be adopted across removal.
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, unverified, BRIDGE_DSN, hook_get, hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 0);
        // The waiting record carries a bridge target captured on a bridge without a DSN:
        // a replacement bridge at the same address would produce the same key, so the
        // record is not adopted across removal.
        install(unverified);
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, dsn, boot0, DEVICE, unverified),
            Gen2Adopt::None
        ));
        // The same record with a DSN-verified bridge key adopts once.
        {
            let _guard = Gv100RetentionGuard::lock();
            // SAFETY: the retention spinlock is held for the whole access.
            let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
            let slot = slots
                .iter_mut()
                .find(|s| s.occupied && !s.reserved)
                .expect("waiting slot");
            slot.upstream_key = verified;
        }
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(9, id_key, dsn, boot0, DEVICE, verified),
            Gen2Adopt::Adopted(_)
        ));
        release_pcie_gen2_recovery_for_owner(9, hook_put);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unreadable_dsn_on_rebind_stays_unresolved_until_reverified() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x3333_4444_5555_6666u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0x9b00;
        let dsn = 0x1122_3344_5566_7788u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0001_0000u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let snap = sample(bridge);
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));

        // Probe with an unreadable DSN at the same PCI address: the record stays waiting
        // (pin held, not claimed, not cleared) and the caller is told it is unresolved.
        // A known-field mismatch with an unreadable DSN is ruled out first, not unresolved.
        let adopter = 0xcccc_ddddu64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                0x1c0a,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge ^ 1
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Unresolved
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Unresolved
        ));

        // A later identity retry that reads the DSN again adopts the same record once.
        assert!(matches!(
            adopt_retained_pcie_gen2_verified(adopter, id_key, dsn, boot0, DEVICE, bridge),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        release_pcie_gen2_recovery_for_owner(adopter, hook_put);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unreadable_raw_bridge_dsn_is_refused_before_reservation() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x7777_8888_9999_aaaau64;
        let id_key = 0x8000_0000_0000_0000u64 | 0x9d00;
        let dsn = 0x1234_5678_9abc_def5u64;
        let boot0 = 0x0240_0400u32;
        let verified = 0xc000_0000_0001_0000u64;
        let unverified = verified & !GEN2_BRIDGE_KEY_DSN_VERIFIED;

        // The bridge key read succeeded and carries the bridge DSN (bit 62), but the
        // separately read raw bridge DSN is zero (read failure). Reservations that would
        // store `upstream_dsn == 0` must be refused before any module pin or slot.
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, verified, 0, hook_get, hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 0);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        {
            let _guard = Gv100RetentionGuard::lock();
            // SAFETY: the retention spinlock is held for the whole access.
            let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
            assert!(!slots
                .iter()
                .any(|slot| slot.occupied && slot.owner_gen == owner));
        }

        // No bridge (upstream_key == 0, raw DSN 0) keeps the existing behaviour: the
        // reservation is taken with its module pin and can be released again.
        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, 0, 0, hook_get, hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert!(release_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);

        // A bridge key without a bridge DSN is still refused, reading a raw DSN or not.
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner,
            id_key,
            dsn,
            boot0,
            DEVICE,
            unverified,
            BRIDGE_DSN,
            hook_get,
            hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, unverified, 0, hook_get, hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn bridge_dsn_capability_and_readability_are_classified_before_reservation() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x7666_5555_4444_3333u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0x9e01;
        let dsn = 0x1357_9bdf_2468_ace0u64;
        let boot0 = 0x0240_0400u32;
        // Location-only key of a bridge with no PCIe DSN capability (e.g. 0000:00:1b.4).
        let bridge = 0x8000_0000_001b_0400u64;
        let verified = bridge | GEN2_BRIDGE_KEY_DSN_VERIFIED;

        // Bridge DSN capability/readability classification mirrors endpoint PciDsnState.
        assert_eq!(BridgeDsnState::classify(false, 0), BridgeDsnState::Absent);
        assert_eq!(BridgeDsnState::classify(true, 0), BridgeDsnState::Unreadable);
        assert_eq!(
            BridgeDsnState::classify(true, BRIDGE_DSN),
            BridgeDsnState::Readable(BRIDGE_DSN)
        );
        assert_eq!(
            BridgeDsnState::classify(false, BRIDGE_DSN),
            BridgeDsnState::Readable(BRIDGE_DSN)
        );
        assert!(bridge_dsn_identity_usable(bridge, BridgeDsnState::Absent));
        assert!(!bridge_dsn_identity_usable(verified, BridgeDsnState::Absent));
        assert!(!bridge_dsn_identity_usable(
            bridge,
            BridgeDsnState::Unreadable
        ));
        assert!(bridge_dsn_identity_usable(
            verified,
            BridgeDsnState::Readable(BRIDGE_DSN)
        ));
        assert!(!bridge_dsn_identity_usable(
            bridge,
            BridgeDsnState::Readable(BRIDGE_DSN)
        ));

        // Capability absent: a genuinely no-DSN bridge keeps the location-scoped path
        // for a no-DSN card and takes exactly one pin/slot.
        assert!(reserve_pcie_gen2_recovery_for_owner_bridge(
            owner,
            id_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            bridge,
            BridgeDsnState::classify(false, 0),
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(store_pcie_gen2_recovery_for_owner(owner, &sample(bridge)));
        assert!(release_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);

        // Capability present + read failure/zero: an unreadable bridge DSN is refused
        // before any pin, slot or hardware mutation, for both no-DSN and DSN cards.
        let refused_owner = 0x7777_5555_4444_3333u64;
        let refused_key = 0x8000_0000_0000_0000u64 | 0x9e02;
        assert!(!reserve_pcie_gen2_recovery_for_owner_bridge(
            refused_owner,
            refused_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            bridge,
            BridgeDsnState::classify(true, 0),
            hook_get,
            hook_put
        ));
        assert!(!reserve_pcie_gen2_recovery_for_owner_bridge(
            refused_owner,
            refused_key,
            PciDsnState::Readable(dsn),
            boot0,
            DEVICE,
            bridge,
            BridgeDsnState::classify(true, 0),
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        {
            let _guard = Gv100RetentionGuard::lock();
            // SAFETY: the retention spinlock is held for the whole access.
            let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
            assert!(!slots
                .iter()
                .any(|slot| slot.occupied && slot.owner_gen == refused_owner));
        }

        // Readable bridge DSN: the existing DSN-verified path is unchanged and stores
        // the verified raw bridge DSN.
        let readable_owner = 0x7888_5555_4444_3333u64;
        let readable_key = 0x8000_0000_0000_0000u64 | 0x9e03;
        assert!(reserve_pcie_gen2_recovery_for_owner_bridge(
            readable_owner,
            readable_key,
            PciDsnState::Readable(dsn),
            boot0,
            DEVICE,
            verified,
            BridgeDsnState::classify(true, BRIDGE_DSN),
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 2);
        assert!(store_pcie_gen2_recovery_for_owner(
            readable_owner,
            &sample(verified)
        ));
        assert!(handoff_pcie_gen2_recovery_for_owner(readable_owner, hook_put));
        let candidate = waiting_gen2_at_other_address(readable_key, dsn, boot0, DEVICE)
            .expect("waiting verified record");
        assert_eq!(candidate.upstream_key, verified);
        assert_eq!(candidate.upstream_dsn, BRIDGE_DSN);
        let adopter = 0x7999_5555_4444_3333u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                readable_key,
                PciDsnState::Readable(dsn),
                boot0,
                DEVICE,
                verified
            ),
            Gen2Adopt::Adopted(retained) if retained == sample(verified)
        ));
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);
    }

    fn seed_waiting_record(
        owner: u64,
        id_key: u64,
        dsn: u64,
        boot0: u32,
        retained: &nv_rs_core::gpu::pcie_bif::PcieGen2Retained,
        upstream_locator: u64,
        upstream_dsn: u64,
    ) {
        let _guard = Gv100RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let slots = unsafe { &mut *RETAINED_GEN2_SNAPSHOTS.0.get() };
        let slot = slots.iter_mut().find(|s| !s.occupied).expect("free slot");
        *slot = RetainedGen2Slot {
            occupied: true,
            reserved: false,
            module_pinned: true,
            owner_gen: owner,
            generation: next_gen2_obligation_generation(),
            bdf_key: id_key,
            dsn,
            boot0,
            device: DEVICE,
            upstream_key: retained.upstream_key,
            upstream_locator,
            upstream_dsn,
            upstream_restored: retained.upstream_restored,
            gpu_tls: retained.gpu_tls,
            upstream_tls: retained.upstream_tls,
            orig_speed: retained.orig_speed,
            priv_misc1: retained.backup.priv_misc1,
            vsec_hier: retained.backup.vsec_hier,
            ltssm: retained.backup.ltssm,
            link_config0: retained.backup.link_config0,
            xp3g_ovr0: retained.backup.xp3g_ovr0,
            xp3g_ovr3: retained.backup.xp3g_ovr3,
            xp3g_val0: retained.backup.xp3g_val0,
            xp3g_val3: retained.backup.xp3g_val3,
        };
    }

    fn occupied_bridge_obligations(bridge_key: u64) -> usize {
        let _guard = Gv100RetentionGuard::lock();
        // SAFETY: the retention spinlock is held for the whole access.
        let obligations = unsafe { &*GEN2_BRIDGE_OBLIGATIONS.0.get() };
        obligations
            .iter()
            .filter(|slot| slot.occupied && slot.bridge_key == bridge_key)
            .count()
    }

    #[test]
    fn atomic_handoff_rejects_restore_marked_candidate_and_keeps_the_record_pinned() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x8111_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa100;
        let dsn = 0x2233_4455_6677_8899u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0002_0000u64;
        let locator = 0x8000_0000_0000_2001u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");
        assert!(!candidate.upstream_restored);

        // Another GPU's restore marks the stored record's port side restored
        // between the candidate snapshot and the handoff.
        assert!(mark_waiting_gen2_bridge_restored(&candidate, hook_put));
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert_eq!(occupied_bridge_obligations(bridge), 0);
        let kept = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("restore-marked record kept with its pin");
        assert!(kept.upstream_restored);
        // The kept record still owns its one pin and retires normally later.
        assert!(retire_waiting_gen2_slot(&kept, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_none());
    }

    #[test]
    fn atomic_handoff_failures_leave_the_waiting_record_pinned_and_insert_nothing() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x8222_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa200;
        let dsn = 0x3344_5566_7788_99aau64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0003_0000u64;
        let locator = 0x8000_0000_0000_2002u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");

        // A conflicting obligation for the same port (different target) must not
        // let the handoff insert or clear anything.
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 3,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        assert_eq!(occupied_bridge_obligations(bridge), 1);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_some());
        assert!(complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert_eq!(occupied_bridge_obligations(bridge), 0);

        // A full bridge table must also fail closed and keep the waiting record.
        for i in 1..=4u64 {
            assert_eq!(
                retain_gen2_bridge_obligation(bridge + i, locator, BRIDGE_DSN, 4, 1),
                Gen2BridgeObligationHandoff::RecordedOwnPin
            );
        }
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert_eq!(occupied_bridge_obligations(bridge), 0);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_some());
        assert!(bridge_has_pending_gen2_recovery(bridge));
        for i in 1..=4u64 {
            assert!(complete_pending_bridge_obligation(bridge + i));
        }
        assert_eq!(PUTS.load(Ordering::SeqCst), 5);
        assert!(retire_waiting_gen2_slot(&candidate, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 6);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_none());
    }

    #[test]
    fn atomic_handoff_transfers_exactly_one_pin_and_releases_exactly_once() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x8333_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa300;
        let dsn = 0x4455_6677_8899_aabbu64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0004_0000u64;
        let locator = 0x8000_0000_0000_2003u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        // The single module pin moved to the obligation: no put, no second get.
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_none());
        assert_eq!(occupied_bridge_obligations(bridge), 1);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 4,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        // A repeat with the now-stale candidate inserts nothing and puts nothing.
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert_eq!(occupied_bridge_obligations(bridge), 1);

        // An identical obligation already owning its own pin: the second waiting
        // record is cleared and its separate pin released exactly once.
        let owner2 = 0x8444_2222_3333_4444u64;
        let id_key2 = 0x8000_0000_0000_0000u64 | 0xa301;
        let dsn2 = 0x5566_7788_99aa_bbccu64;
        let mut snap2 = sample(bridge);
        snap2.upstream_locator = locator;
        seed_waiting_record(owner2, id_key2, dsn2, boot0, &snap2, locator, BRIDGE_DSN);
        let candidate2 = waiting_gen2_at_other_address(id_key2, dsn2, boot0, DEVICE)
            .expect("second waiting candidate");
        handoff_waiting_gen2_bridge(&candidate2, hook_put);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(waiting_gen2_at_other_address(id_key2, dsn2, boot0, DEVICE).is_none());
        assert_eq!(occupied_bridge_obligations(bridge), 1);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 4,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        // Completing the obligation releases the one pin it still owns.
        assert!(complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);
        assert_eq!(occupied_bridge_obligations(bridge), 0);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::None
        );
    }

    #[test]
    fn atomic_handoff_is_exclusive_under_concurrent_retirement() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x8555_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa400;
        let dsn = 0x6677_8899_aabb_ccddu64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0005_0000u64;
        let locator = 0x8000_0000_0000_2004u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                handoff_waiting_gen2_bridge(&candidate, hook_put);
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_none());
        assert_eq!(occupied_bridge_obligations(bridge), 1);
        assert_eq!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending {
                upstream_tls: 4,
                orig_speed: 1,
                generation: bridge_obligation_generation(bridge).expect("pending obligation"),
            }
        );
        assert!(complete_pending_bridge_obligation(bridge));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert_eq!(occupied_bridge_obligations(bridge), 0);
    }

    #[test]
    fn bridge_obligation_snapshot_never_returns_both_none_across_handoff() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x8777_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa600;
        let dsn = 0x8899_aabb_ccdd_eef0u64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0007_0000u64;
        let locator = 0x8000_0000_0000_2006u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");

        // Force the transfer on the reader's first unlock. With two locks this
        // falls exactly between the lookups, so both would return None.
        AFTER_RETENTION_UNLOCK.set(Some(std::boxed::Box::new(move || {
            handoff_waiting_gen2_bridge(&candidate, hook_put);
        })));
        let before = pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN);
        assert!(AFTER_RETENTION_UNLOCK.take().is_none());
        assert!(matches!(
            before,
            (Gen2BridgeLookup::None, WaitingBridgeLookup::Pending(found)) if found == candidate
        ));
        assert!(waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE).is_none());

        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN),
            (
                Gen2BridgeLookup::Pending {
                    upstream_tls: 4,
                    orig_speed: 1,
                    ..
                },
                WaitingBridgeLookup::None
            )
        ));
        assert!(complete_pending_bridge_obligation(bridge));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn no_dsn_card_behind_no_dsn_bridge_reserves_and_restores_location_scoped() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0x7111_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa900;
        let boot0 = 0x0240_0400u32;
        let bridge = 0x8000_0000_001b_0400u64;
        let locator = 0x8000_0000_0000_2301u64;
        let other_bridge = bridge ^ 0x40;
        let dsn = 0x1234_5678_9abc_def7u64;

        // DSN-capable cards keep the bridge-DSN requirement: an unverified bridge
        // still refuses reservation before any slot or pin, and an unreadable card
        // DSN is deferred.
        assert!(!reserve_pcie_gen2_recovery_for_owner_dsn(
            owner,
            id_key,
            PciDsnState::Readable(dsn),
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
            PciDsnState::Unreadable,
            boot0,
            DEVICE,
            bridge,
            0,
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 0);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        // The P106-090 has no DSN capability and its root port exposes no bridge DSN:
        // the location-scoped reservation still takes a slot and module pin before the
        // latch write.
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

        // A failed teardown restore keeps the record pinned; the exact location-only
        // bridge key finds and adopts it for restoration once.
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, 0).1,
            WaitingBridgeLookup::Pending(_)
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Readable(dsn),
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Absent,
                boot0,
                DEVICE,
                other_bridge
            ),
            Gen2Adopt::None
        ));
        let adopter = 0x7222_2222_3333_4444u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Absent,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, 0).1,
            WaitingBridgeLookup::None
        ));

        // Confirmed restore releases the slot and its single module pin.
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dsn_capability_absence_is_distinct_from_unreadable_dsn() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        assert_eq!(PciDsnState::classify(false, 0), PciDsnState::Absent);
        assert_eq!(PciDsnState::classify(true, 0), PciDsnState::Unreadable);
        assert_eq!(PciDsnState::classify(true, 0x42), PciDsnState::Readable(0x42));
        assert_eq!(PciDsnState::classify(false, 0x42), PciDsnState::Readable(0x42));

        let owner = 0x9111_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa800;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_0009_0000u64;
        let locator = 0x8000_0000_0000_2101u64;

        // A DSN-capable card whose checked DSN read failed must not reserve a
        // location-scoped record: the unlock is deferred with no module pin or slot.
        assert!(!reserve_pcie_gen2_recovery_for_owner_dsn(
            owner,
            id_key,
            PciDsnState::Unreadable,
            boot0,
            DEVICE,
            bridge,
            BRIDGE_DSN,
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 0);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        {
            let _guard = Gv100RetentionGuard::lock();
            // SAFETY: the retention spinlock is held for the whole access.
            let slots = unsafe { &*RETAINED_GEN2_SNAPSHOTS.0.get() };
            assert!(!slots
                .iter()
                .any(|slot| slot.occupied && slot.owner_gen == owner));
        }

        // A card without DSN capability keeps the existing location-scoped path.
        assert!(reserve_pcie_gen2_recovery_for_owner_dsn(
            owner,
            id_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            bridge,
            BRIDGE_DSN,
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        // A DSN-capable card (readable or with a failed read) is a different device
        // and must never adopt the location-scoped no-DSN record; it stays pinned.
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Readable(0x1234_5678),
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                9,
                id_key,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::None
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).1,
            WaitingBridgeLookup::Pending(_)
        ));

        // The same no-DSN card adopts once to restore; the pin stays until release.
        let adopter = 0x9222_2222_3333_4444u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Absent,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);

        // A DSN-identified record stays pinned and unresolved while a DSN-capable
        // card's read fails, then adopts once the DSN is readable.
        let owner2 = 0x9333_2222_3333_4444u64;
        let id_key2 = 0x8000_0000_0000_0000u64 | 0xa801;
        let dsn2 = 0x1234_5678_9abc_def6u64;
        assert!(reserve_pcie_gen2_recovery_for_owner_dsn(
            owner2,
            id_key2,
            PciDsnState::Readable(dsn2),
            boot0,
            DEVICE,
            bridge,
            BRIDGE_DSN,
            hook_get,
            hook_put
        ));
        assert!(store_pcie_gen2_recovery_for_owner(owner2, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner2, hook_put));
        let adopter2 = 0x9444_2222_3333_4444u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter2,
                id_key2,
                PciDsnState::Unreadable,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Unresolved
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter2,
                id_key2,
                PciDsnState::Readable(dsn2),
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Adopted(retained) if retained == snap
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 2);
        assert!(release_pcie_gen2_recovery_for_owner(adopter2, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn bridge_obligation_generation_clears_only_the_verified_obligation() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let bridge = 0xc000_0000_000a_0000u64;
        let locator = 0x8000_0000_0000_2201u64;

        // Table path: a stale generation cannot clear a later identical obligation.
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        let g1 = match pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0 {
            Gen2BridgeLookup::Pending { generation, .. } => generation,
            _ => panic!("pending obligation must carry a generation"),
        };
        assert_ne!(g1, 0);
        assert!(complete_gen2_bridge_obligation(bridge, g1, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        let g2 = match pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0 {
            Gen2BridgeLookup::Pending { generation, .. } => generation,
            _ => panic!("pending obligation must carry a generation"),
        };
        assert_ne!(g2, g1);
        assert!(!complete_gen2_bridge_obligation(bridge, g1, hook_put));
        assert!(!complete_gen2_bridge_obligation(bridge, 0, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending { generation, .. } if generation == g2
        ));
        assert!(complete_gen2_bridge_obligation(bridge, g2, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);

        // Fallback path: after the waiting record handed its generation to the
        // bridge obligation, a stale restore completion must not clear a later
        // identical obligation recorded by another removal.
        let owner = 0x9555_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xa802;
        let dsn = 0x5678_9abc_def0_1234u64;
        let boot0 = 0x0240_0400u32;
        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, id_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        let candidate = waiting_gen2_at_other_address(id_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");
        assert_ne!(candidate.generation, 0);
        handoff_waiting_gen2_bridge(&candidate, hook_put);
        let handed_generation =
            match pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0 {
                Gen2BridgeLookup::Pending { generation, .. } => generation,
                _ => panic!("transferred obligation must carry the waiting generation"),
            };
        assert_eq!(handed_generation, candidate.generation);
        assert!(complete_gen2_bridge_obligation(
            bridge,
            handed_generation,
            hook_put
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 3);
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 4, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        let later_generation =
            match pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0 {
                Gen2BridgeLookup::Pending { generation, .. } => generation,
                _ => panic!("later identical obligation must carry a new generation"),
            };
        assert_ne!(later_generation, candidate.generation);
        assert!(mark_waiting_gen2_bridge_restored(&candidate, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 3);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN).0,
            Gen2BridgeLookup::Pending { generation, .. } if generation == later_generation
        ));
        assert!(complete_gen2_bridge_obligation(
            bridge,
            later_generation,
            hook_put
        ));
        assert_eq!(PUTS.load(Ordering::SeqCst), 4);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, BRIDGE_DSN),
            (Gen2BridgeLookup::None, WaitingBridgeLookup::None)
        ));
    }

    #[test]
    fn bridge_gate_fails_when_newer_obligation_remains_after_completion() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let bridge = 0xc000_0000_000b_0000u64;
        let locator = 0x8000_0000_0000_2301u64;
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        let g1 = bridge_obligation_generation(bridge).expect("G1");
        // Another GPU completes G1, then a later removal records G2 on the same key.
        assert!(complete_gen2_bridge_obligation(bridge, g1, hook_put));
        assert_eq!(
            retain_gen2_bridge_obligation(bridge, locator, BRIDGE_DSN, 3, 1),
            Gen2BridgeObligationHandoff::RecordedOwnPin
        );
        let g2 = bridge_obligation_generation(bridge).expect("G2");
        assert_ne!(g1, g2);
        // The stale completion clears nothing, and any obligation still present for
        // the bridge fails the gate closed instead of reporting NothingPending.
        assert!(!complete_gen2_bridge_obligation(bridge, g1, hook_put));
        let remaining = {
            let guard = Gv100RetentionGuard::lock();
            bridge_has_pending_gen2_recovery_locked(&guard, bridge)
        };
        assert!(remaining);
        assert_eq!(
            bridge_obligation_gate_state(false, remaining),
            Gen2BridgeObligationState::Failed
        );
        assert_eq!(
            bridge_obligation_gate_state(true, true),
            Gen2BridgeObligationState::Failed
        );
        // After the later obligation completes, the gate reports the clean outcome.
        assert!(complete_gen2_bridge_obligation(bridge, g2, hook_put));
        let remaining = {
            let guard = Gv100RetentionGuard::lock();
            bridge_has_pending_gen2_recovery_locked(&guard, bridge)
        };
        assert!(!remaining);
        assert_eq!(
            bridge_obligation_gate_state(true, false),
            Gen2BridgeObligationState::Restored
        );
        assert_eq!(
            bridge_obligation_gate_state(false, false),
            Gen2BridgeObligationState::NothingPending
        );
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn no_dsn_waiting_record_at_same_bdf_refuses_new_reservation_behind_other_bridge() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0xa111_2222_3333_4444u64;
        let id_key = 0x8000_0000_0000_0000u64 | 0xaa10;
        let boot0 = 0x0240_0400u32;
        let bridge = 0x8000_0000_001b_0400u64;
        let locator = 0x8000_0000_0000_2401u64;
        let other_bridge = bridge ^ 0x40;

        // Seed a waiting location-scoped no-DSN record at this BDF and bridge.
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
        let mut snap = sample(bridge);
        snap.upstream_locator = locator;
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);

        {
            let guard = Gv100RetentionGuard::lock();
            assert!(waiting_no_dsn_gen2_record_at_other_bridge(
                &guard,
                id_key,
                other_bridge
            ));
            assert!(!waiting_no_dsn_gen2_record_at_other_bridge(
                &guard, id_key, bridge
            ));
            assert!(!waiting_no_dsn_gen2_record_at_other_bridge(
                &guard,
                id_key ^ 0x40,
                other_bridge
            ));
        }

        // A new reservation at the same BDF behind a different bridge is refused
        // before taking a pin or slot, so the waiting record cannot be orphaned.
        let newcomer = 0xb222_2222_3333_4444u64;
        assert!(!reserve_pcie_gen2_recovery_for_owner_dsn(
            newcomer,
            id_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            other_bridge,
            0,
            hook_get,
            hook_put
        ));
        assert_eq!(GETS.load(Ordering::SeqCst), 1);
        assert_eq!(PUTS.load(Ordering::SeqCst), 0);
        assert!(matches!(
            pending_gen2_bridge_obligations(bridge, locator, 0).1,
            WaitingBridgeLookup::Pending(_)
        ));

        // The original bridge still adopts the record for its confirmed restore.
        let adopter = 0x9999_2222_3333_4444u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                id_key,
                PciDsnState::Absent,
                boot0,
                DEVICE,
                bridge
            ),
            Gen2Adopt::Adopted(_)
        ));
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unreadable_moved_card_dsn_blocks_when_waiting_record_may_match() {
        let _serial = serial();
        GETS.store(0, Ordering::SeqCst);
        PUTS.store(0, Ordering::SeqCst);
        let owner = 0xc111_2222_3333_4444u64;
        let old_key = 0x8000_0000_0000_0000u64 | 0xaa20;
        let new_key = old_key ^ 0x40;
        let dsn = 0x2468_ace0_1357_9bdfu64;
        let boot0 = 0x0240_0400u32;
        let bridge = 0xc000_0000_000c_0000u64;

        assert!(reserve_pcie_gen2_recovery_for_owner(
            owner, old_key, dsn, boot0, DEVICE, bridge, BRIDGE_DSN, hook_get, hook_put
        ));
        let snap = sample(bridge);
        assert!(store_pcie_gen2_recovery_for_owner(owner, &snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(owner, hook_put));

        // A moved DSN-capable card whose DSN read failed cannot compare its DSN;
        // with a waiting record of the same model identity present, bring-up must
        // fail closed (CardUnrestored) instead of skipping retirement silently.
        assert!(unreadable_dsn_may_match_waiting_gen2(boot0, DEVICE));
        assert!(!unreadable_dsn_may_match_waiting_gen2(boot0 ^ 1, DEVICE));
        assert!(!unreadable_dsn_may_match_waiting_gen2(boot0, 0x1c0a));
        assert!(!unreadable_dsn_may_match_waiting_gen2(0, DEVICE));
        // An unreadable DSN (0) never selects the record for replay or retirement.
        assert!(waiting_gen2_at_other_address(new_key, 0, boot0, DEVICE).is_none());

        let candidate = waiting_gen2_at_other_address(new_key, dsn, boot0, DEVICE)
            .expect("waiting candidate");
        assert!(retire_waiting_gen2_slot(&candidate, hook_put));
        assert!(!unreadable_dsn_may_match_waiting_gen2(boot0, DEVICE));
        assert_eq!(PUTS.load(Ordering::SeqCst), 1);

        // A location-scoped no-DSN record belongs to a card without DSN capability,
        // never to this DSN-capable card whose read failed.
        let no_dsn_owner = 0xd333_2222_3333_4444u64;
        let no_dsn_key = 0x8000_0000_0000_0000u64 | 0xaa21;
        let no_dsn_bridge = 0x8000_0000_002b_0400u64;
        assert!(reserve_pcie_gen2_recovery_for_owner_dsn(
            no_dsn_owner,
            no_dsn_key,
            PciDsnState::Absent,
            boot0,
            DEVICE,
            no_dsn_bridge,
            0,
            hook_get,
            hook_put
        ));
        let no_dsn_snap = sample(no_dsn_bridge);
        assert!(store_pcie_gen2_recovery_for_owner(no_dsn_owner, &no_dsn_snap));
        assert!(handoff_pcie_gen2_recovery_for_owner(no_dsn_owner, hook_put));
        assert!(!unreadable_dsn_may_match_waiting_gen2(boot0, DEVICE));
        let adopter = 0xe444_2222_3333_4444u64;
        assert!(matches!(
            adopt_retained_pcie_gen2_with_dsn(
                adopter,
                no_dsn_key,
                PciDsnState::Absent,
                boot0,
                DEVICE,
                no_dsn_bridge
            ),
            Gen2Adopt::Adopted(_)
        ));
        assert!(release_pcie_gen2_recovery_for_owner(adopter, hook_put));
        assert_eq!(GETS.load(Ordering::SeqCst), 2);
        assert_eq!(PUTS.load(Ordering::SeqCst), 2);
    }
}
