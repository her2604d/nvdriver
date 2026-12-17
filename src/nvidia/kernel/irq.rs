//! Owning Linux interrupt registration. The adapter never acknowledges GPU
//! sources: verified HAL callbacks must do that and obey IRQ-context rules.
use super::pci::LinuxPci;
use crate::{gpu::LockedGpuRegisters, scheduling::LinuxScheduling, software_manager};
use core::{
    ffi::{c_char, c_void, CStr},
    ptr::{self, NonNull},
    sync::atomic::{AtomicPtr, AtomicU8, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{gv100::load::access::PciAddress, msix};
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IrqCallbacks {
    pub mask: unsafe extern "C" fn(*mut c_void) -> i32,
    pub unmask: unsafe extern "C" fn(*mut c_void) -> i32,
    pub top: unsafe extern "C" fn(*mut c_void, u32) -> u32,
    pub thread: unsafe extern "C" fn(*mut c_void, u32),
}
pub const MSIX: u32 = 1;
pub const MSI: u32 = 2;
pub const INTX: u32 = 4;
pub const NONE: u32 = 0;
pub const HANDLED: u32 = 1;
pub const WAKE_THREAD: u32 = 2;
unsafe extern "C" {
    fn nv_rs_registry_msi_options(
        global: *mut *const c_char,
        per_device: *mut *const c_char,
    ) -> u32;
    fn nv_rs_irq_prepare(
        pci: *mut c_void,
        allowed: u32,
        max: u32,
        ops: *const IrqCallbacks,
        context: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_prepare_cold_pci(
        pci: *mut c_void,
        msi_config: u32,
        admitted_msix_vectors: u32,
        msi_capable: bool,
        legacy_irq_present: bool,
        ops: *const IrqCallbacks,
        context: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_cold_capabilities(
        pci: *mut c_void,
        query_msix: bool,
        msix_vectors: *mut u32,
        msi_capable: *mut bool,
        legacy_irq_present: *mut bool,
    ) -> i32;
    fn nv_rs_irq_register_cold_pci(
        pci: *mut c_void,
        msi_config: u32,
        admitted_msix_vectors: u32,
        msi_capable: bool,
        legacy_irq_present: bool,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_bind(irq: *mut c_void, ops: *const IrqCallbacks, context: *mut c_void) -> i32;
    fn nv_rs_irq_msix_boot_timeout(pci: *mut c_void, progress: u8);
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    fn nv_rs_irq_quiesce(irq: *mut c_void) -> i32;
    #[cfg(nv_rs_edu_guest)]
    fn nv_rs_irq_close(irq: *mut c_void) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_irq_close_notify(irq: *mut c_void, retire: extern "C" fn(*mut c_void)) -> i32;
    fn nv_rs_irq_vectors(irq: *const c_void) -> u32;
    fn nv_rs_irq_mode(irq: *const c_void) -> u32;
}
/// Inputs from registry policy, physical PCI capabilities and RM admission.
pub struct ColdPciPolicy {
    msi_config: u32,
    admitted_msix_vectors: u32,
    msi_capable: bool,
    legacy_irq_present: bool,
}
struct MsixIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    pci: *mut c_void,
}

/// Pre-RM Linux registration with no attached interrupt producer.
pub(crate) struct ColdRegistration(LinuxIrq);

impl ColdRegistration {
    /// # Safety
    /// The caller admitted the GV100 physical profile and retains D0 and the
    /// device-open gate. No producer can enable sources until HAL binding.
    pub(crate) unsafe fn register(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        unsafe {
            #[cfg(not(nv_rs_edu_guest))]
            {
                use nv_rs_core::gpu::gv100::stall::{mask_before_registration, ColdMaskError};
                mask_before_registration(guard).map_err(|error| match error {
                    ColdMaskError::Access(NvStatus(0xf)) => -19,
                    ColdMaskError::Access(_) => -5,
                    ColdMaskError::StillEnabled { .. } => -16,
                })?;
            }
            let policy = ColdPciPolicy::resolve(guard)?;
            let mut raw = ptr::null_mut();
            let pci = guard.pci_token();
            let status = nv_rs_irq_register_cold_pci(
                pci,
                policy.msi_config,
                policy.admitted_msix_vectors,
                policy.msi_capable,
                policy.legacy_irq_present,
                &mut raw,
            );
            if status != 0 {
                return Err(status);
            }
            Ok(Self(LinuxIrq {
                raw: Some(NonNull::new(raw).ok_or(-5)?),
                #[cfg(not(nv_rs_edu_guest))]
                pci,
            }))
        }
    }

    pub(crate) fn raw_ptr(&self) -> *mut c_void {
        self.0.raw.map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    /// # Safety
    /// The real chip callbacks own mask, unmask, dispatch and lifetime.
    /// Keep their context until the returned registration is closed.
    pub(crate) unsafe fn bind(
        self,
        ops: &IrqCallbacks,
        context: NonNull<c_void>,
    ) -> Result<LinuxIrq, (i32, Self)> {
        unsafe {
            let raw = match self.0.pointer() {
                Ok(raw) => raw,
                Err(error) => return Err((error, self)),
            };
            let status = nv_rs_irq_bind(raw.as_ptr(), ops, context.as_ptr());
            if status != 0 {
                return Err((status, self));
            }
            Ok(self.0)
        }
    }

    pub(crate) fn mode(&self) -> u32 {
        self.0.mode()
    }
}

impl msix::Io for MsixIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }

    fn delay_1ms(&mut self) -> Result<(), NvStatus> {
        let _executed = LinuxScheduling.delay_us(1000)?;
        Ok(())
    }

    fn boot_timeout(&mut self, progress: u8) -> Result<(), NvStatus> {
        unsafe { nv_rs_irq_msix_boot_timeout(self.pci, progress) };
        Ok(())
    }
}

/// Borrows the read-only module load parameters `NVreg_EnableMSI`, `NVreg_RegistryDwords`,
/// and `NVreg_RegistryDwordsPerDevice` for the lifetime of the loaded module.
pub(crate) fn module_registry_options() -> (u32, &'static [u8], &'static [u8]) {
    let mut global = ptr::null();
    let mut per_device = ptr::null();
    // SAFETY: `nv_rs_registry_msi_options` reads read-only module parameters and writes
    // pointers to static NUL-terminated strings (or NULL) valid while the module is loaded.
    let parameter = unsafe { nv_rs_registry_msi_options(&mut global, &mut per_device) };
    let global = if global.is_null() {
        &[]
    } else {
        // SAFETY: non-null pointer from `nv_rs_registry_msi_options` is a valid NUL-terminated
        // module parameter string for the lifetime of the loaded module.
        unsafe { CStr::from_ptr(global).to_bytes() }
    };
    let per_device = if per_device.is_null() {
        &[]
    } else {
        // SAFETY: non-null pointer from `nv_rs_registry_msi_options` is a valid NUL-terminated
        // module parameter string for the lifetime of the loaded module.
        unsafe { CStr::from_ptr(per_device).to_bytes() }
    };
    (parameter, global, per_device)
}

impl ColdPciPolicy {
    /// Read Linux PCI capabilities, then apply the original cold MSI-X gate.
    /// Probe facts and the load-time EnableMSI policy come from this adapter.
    /// # Safety
    /// Keep this device powered in D0 and admit the selected BAR registers for
    /// process-context reads before calling.
    pub unsafe fn resolve(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        let pci = guard.pci_token();
        let (identity, boot) = guard.probe_inputs()?;
        let (parameter, global, per_device) = module_registry_options();
        let msi_config = msix::startup_msi(
            parameter,
            global,
            per_device,
            PciAddress {
                domain: identity.domain,
                bus: identity.bus,
                slot: identity.slot,
                function: identity.function,
            },
        );
        let mut policy = Self {
            msi_config,
            admitted_msix_vectors: 0,
            msi_capable: false,
            legacy_irq_present: false,
        };
        let mut msix_vectors = 0;
        let status = unsafe {
            nv_rs_irq_cold_capabilities(
                pci,
                msi_config == 1,
                &mut msix_vectors,
                &mut policy.msi_capable,
                &mut policy.legacy_irq_present,
            )
        };
        if status != 0 {
            return Err(status);
        }
        if msi_config == 1 && msix_vectors != 0 {
            let hypervisor_type = software_manager::with(|manager| Ok(manager.hypervisor_type))?;
            if msix::admit(&mut MsixIo { guard, pci }, boot, hypervisor_type).map_err(|_| -5)? {
                policy.admitted_msix_vectors = msix_vectors;
            }
        }
        Ok(policy)
    }

    #[cfg(nv_rs_edu_guest)]
    pub(crate) fn msi_config(&self) -> u32 {
        self.msi_config
    }
}

#[must_use = "IRQ registrations must be quiesced and successfully closed"]
pub struct LinuxIrq {
    raw: Option<NonNull<c_void>>,
    #[cfg(not(nv_rs_edu_guest))]
    pci: *mut c_void,
}
impl LinuxIrq {
    #[cfg(all(test, not(nv_rs_edu_guest)))]
    pub(crate) unsafe fn from_test_raw(pci: *mut c_void, raw: *mut c_void) -> Self {
        Self {
            raw: NonNull::new(raw),
            pci,
        }
    }

    /// # Safety
    /// The callback context and callback code must belong to this module and
    /// remain valid for its entire lifetime, including leaked registrations if
    /// shutdown masking fails. Mask must flush/verify hardware masking; unmask
    /// must not enable a source before the handler can service it. Top must not
    /// sleep. Thread and top callbacks must serialize their own mutable state.
    /// A real chip HAL must prove the requested vector capabilities. PCI remove
    /// must close this registration before marking the PCI lease removed. Do not
    /// return a failed module initialization while a live registration remains;
    /// module pins cannot rescue code unloaded after a failed init routine.
    pub unsafe fn prepare(
        pci: &LinuxPci,
        allowed: u32,
        max: u32,
        ops: &IrqCallbacks,
        context: NonNull<c_void>,
    ) -> Result<Self, i32> {
        unsafe {
            let mut raw = core::ptr::null_mut();
            let status = nv_rs_irq_prepare(
                pci.lease_pointer(),
                allowed,
                max,
                ops,
                context.as_ptr(),
                &mut raw,
            );
            if status != 0 {
                return Err(status);
            }
            Ok(Self {
                raw: Some(NonNull::new(raw).ok_or(-5)?),
                #[cfg(not(nv_rs_edu_guest))]
                pci: pci.lease_pointer(),
            })
        }
    }
    /// Prepare interrupts for a new, nonpersistent PCI adapter startup.
    /// # Safety
    /// Same callback, owner, removal and HAL admission requirements as prepare.
    /// Policy must come from this device and the actual startup registry view.
    pub unsafe fn prepare_cold_pci(
        pci: &LinuxPci,
        policy: ColdPciPolicy,
        ops: &IrqCallbacks,
        context: NonNull<c_void>,
    ) -> Result<Self, i32> {
        unsafe {
            let mut raw = core::ptr::null_mut();
            let status = nv_rs_irq_prepare_cold_pci(
                pci.lease_pointer(),
                policy.msi_config,
                policy.admitted_msix_vectors,
                policy.msi_capable,
                policy.legacy_irq_present,
                ops,
                context.as_ptr(),
                &mut raw,
            );
            if status != 0 {
                return Err(status);
            }
            Ok(Self {
                raw: Some(NonNull::new(raw).ok_or(-5)?),
                #[cfg(not(nv_rs_edu_guest))]
                pci: pci.lease_pointer(),
            })
        }
    }

    fn pointer(&self) -> Result<NonNull<c_void>, i32> {
        self.raw.ok_or(-19)
    }
    pub fn arm(&mut self) -> Result<(), i32> {
        let status = unsafe { nv_rs_irq_arm(self.pointer()?.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
    pub fn quiesce(&mut self) -> Result<(), i32> {
        let status = unsafe { nv_rs_irq_quiesce(self.pointer()?.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
    /// Failed close preserves the registration and all leases, allowing retry.
    pub fn close(&mut self) -> Result<(), i32> {
        unsafe { Self::close_raw(self.pointer()?)? };
        self.raw = None;
        Ok(())
    }

    unsafe fn close_raw(raw: NonNull<c_void>) -> Result<(), i32> {
        #[cfg(not(nv_rs_edu_guest))]
        extern "C" fn retire(owner: *mut c_void) {
            crate::ga10x_events::gv100_owner_closed(owner);
            crate::rmapi_node::on_irq_owner_closed(owner);
        }
        #[cfg(not(nv_rs_edu_guest))]
        let status = unsafe { nv_rs_irq_close_notify(raw.as_ptr(), retire) };
        #[cfg(nv_rs_edu_guest)]
        let status = unsafe { nv_rs_irq_close(raw.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
    pub fn vectors(&self) -> u32 {
        self.raw
            .map_or(0, |p| unsafe { nv_rs_irq_vectors(p.as_ptr()) })
    }
    pub fn mode(&self) -> u32 {
        self.raw
            .map_or(0, |p| unsafe { nv_rs_irq_mode(p.as_ptr()) })
    }
}
impl Drop for LinuxIrq {
    fn drop(&mut self) {
        if self.raw.is_some() && self.close().is_err() {
            // On failed masking C retains the handlers, module and PCI references;
            // retain a durable close owner in Rust so background reclaim, subsequent
            // first-open recovery, and shutdown can retry closing the registration.
            #[cfg(not(nv_rs_edu_guest))]
            if let Some(raw) = self.raw.take() {
                defer_failed_irq_close(self.pci, raw);
            }
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
const MAX_DEFERRED_COLD_IRQ_CLOSES: usize = 32;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_EMPTY: u8 = 0;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_STORING: u8 = 1;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_OWNED: u8 = 2;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_CLOSING: u8 = 3;

#[cfg(not(nv_rs_edu_guest))]
struct DeferredColdIrqSlot {
    state: AtomicU8,
    pci: AtomicPtr<c_void>,
    raw: AtomicPtr<c_void>,
}

#[cfg(not(nv_rs_edu_guest))]
impl DeferredColdIrqSlot {
    const fn new() -> Self {
        Self {
            state: AtomicU8::new(DEFERRED_SLOT_EMPTY),
            pci: AtomicPtr::new(ptr::null_mut()),
            raw: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
static DEFERRED_COLD_IRQ_CLOSES: [DeferredColdIrqSlot; MAX_DEFERRED_COLD_IRQ_CLOSES] =
    [const { DeferredColdIrqSlot::new() }; MAX_DEFERRED_COLD_IRQ_CLOSES];

#[cfg(not(nv_rs_edu_guest))]
fn try_store_deferred_irq_close(pci: *mut c_void, raw: NonNull<c_void>) -> bool {
    for slot in &DEFERRED_COLD_IRQ_CLOSES {
        if slot
            .state
            .compare_exchange(
                DEFERRED_SLOT_EMPTY,
                DEFERRED_SLOT_STORING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            slot.pci.store(pci, Ordering::Release);
            slot.raw.store(raw.as_ptr(), Ordering::Release);
            slot.state.store(DEFERRED_SLOT_OWNED, Ordering::Release);
            return true;
        }
    }
    false
}

#[cfg(not(nv_rs_edu_guest))]
fn defer_failed_irq_close(pci: *mut c_void, raw: NonNull<c_void>) {
    if !try_store_deferred_irq_close(pci, raw) {
        let _ = retry_all_deferred_cold_irq_closes();
        let _ = try_store_deferred_irq_close(pci, raw);
    }
    crate::uvm_interface_ffi::queue_backing_reclaim();
}

#[cfg(not(nv_rs_edu_guest))]
fn retry_deferred_irq_closes_inner(filter_pci: Option<*mut c_void>) -> bool {
    let mut pending = false;
    for slot in &DEFERRED_COLD_IRQ_CLOSES {
        match slot.state.load(Ordering::Acquire) {
            DEFERRED_SLOT_EMPTY => continue,
            DEFERRED_SLOT_STORING => {
                pending = true;
                continue;
            }
            DEFERRED_SLOT_CLOSING => {
                let slot_pci = slot.pci.load(Ordering::Acquire);
                if filter_pci.is_none_or(|target| target == slot_pci) {
                    pending = true;
                }
                continue;
            }
            DEFERRED_SLOT_OWNED => {}
            _ => continue,
        }
        if let Some(target) = filter_pci
            && slot.pci.load(Ordering::Acquire) != target
        {
            continue;
        }
        if slot
            .state
            .compare_exchange(
                DEFERRED_SLOT_OWNED,
                DEFERRED_SLOT_CLOSING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            let cur = slot.state.load(Ordering::Acquire);
            if cur == DEFERRED_SLOT_STORING
                || (cur != DEFERRED_SLOT_EMPTY
                    && filter_pci.is_none_or(|target| target == slot.pci.load(Ordering::Acquire)))
            {
                pending = true;
            }
            continue;
        }
        let slot_pci = slot.pci.load(Ordering::Acquire);
        if filter_pci.is_some_and(|target| target != slot_pci) {
            slot.state.store(DEFERRED_SLOT_OWNED, Ordering::Release);
            continue;
        }
        let raw_ptr = slot.raw.load(Ordering::Acquire);
        let closed = match NonNull::new(raw_ptr) {
            Some(raw) => unsafe { LinuxIrq::close_raw(raw).is_ok() },
            None => true,
        };
        if closed {
            slot.raw.store(ptr::null_mut(), Ordering::Release);
            slot.pci.store(ptr::null_mut(), Ordering::Release);
            slot.state.store(DEFERRED_SLOT_EMPTY, Ordering::Release);
        } else {
            slot.state.store(DEFERRED_SLOT_OWNED, Ordering::Release);
            pending = true;
        }
    }
    pending
}

/// Retries closing all retained `LinuxIrq` registrations whose earlier drop failed masking.
/// Must be called without holding `LockedGpuRegisters` or `RmapiNodeLockGuard`.
/// Returns `true` if any deferred IRQ close remains unclosed.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn retry_all_deferred_cold_irq_closes() -> bool {
    retry_deferred_irq_closes_inner(None)
}

/// Retries closing any retained `LinuxIrq` registration for `pci`, returning `Err(-16)`
/// (`-EBUSY`) while an unclosed registration still owns vectors/handlers on `pci`.
/// Must be called without holding `LockedGpuRegisters` or `RmapiNodeLockGuard`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn retry_deferred_cold_irq_closes_for_pci(pci: *mut c_void) -> Result<(), i32> {
    if pci.is_null() {
        return Ok(());
    }
    if retry_deferred_irq_closes_inner(Some(pci)) {
        Err(-16)
    } else {
        Ok(())
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn has_deferred_cold_irq_closes_for_pci(pci: *mut c_void) -> bool {
    !pci.is_null()
        && DEFERRED_COLD_IRQ_CLOSES.iter().any(|slot| {
            let st = slot.state.load(Ordering::Acquire);
            st == DEFERRED_SLOT_STORING
                || (st != DEFERRED_SLOT_EMPTY && slot.pci.load(Ordering::Acquire) == pci)
        })
}
