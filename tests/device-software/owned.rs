#![allow(dead_code)]
#[path = "../../src/nvidia/kernel/device_software.rs"]
mod device_software;
#[path = "../../src/nvidia/kernel/dma.rs"]
mod dma;
#[path = "../../src/nvidia/kernel/gpu.rs"]
mod gpu;
#[path = "../../src/nvidia/kernel/hypervisor.rs"]
mod hypervisor;
#[path = "../../src/nvidia/kernel/pf_software.rs"]
mod pf_software;
#[path = "../../src/nvidia/kernel/registry.rs"]
mod registry;
#[path = "../../src/nvidia/kernel/software_manager.rs"]
mod software_manager;
#[path = "../../src/nvidia/kernel/system_os.rs"]
mod system_os;
#[path = "../../src/nvidia/kernel/system_platform.rs"]
mod system_platform;
#[path = "../../src/nvidia/kernel/thread.rs"]
mod thread;
#[path = "../../src/nvidia/kernel/thread_state.rs"]
mod thread_state;
#[path = "../../src/nvidia/kernel/timeout_runtime.rs"]
mod timeout_runtime;
use core::{
    ffi::c_void,
    mem::MaybeUninit,
    ptr,
    sync::atomic::{AtomicPtr, AtomicU32, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::thread_timeout::{Database, Node, Services};
use nv_rs_core::hypervisor::HypervisorType;
use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
};
static LOCK: Mutex<()> = Mutex::new(());
unsafe extern "C" {
    fn fixture_pci_create() -> *mut c_void;
    fn fixture_pci_close(p: *mut c_void) -> i32;
    fn fixture_set_dma_pending(pending: bool);
    fn fixture_live_dma() -> u32;
    fn fixture_pci_remove(p: *mut c_void);
    fn fixture_module_pins() -> u32;
    fn fixture_fault_cpu_live() -> u32;
    fn fixture_cpu_alloc_at(n: u32);
    fn fixture_cpu_free_at(n: u32);
    fn fixture_cpu_alloc_calls() -> u32;
    fn fixture_operation_create() -> *mut c_void;
    fn fixture_operation_lock(p: *mut c_void) -> i32;
    fn fixture_operation_unlock(p: *mut c_void);
    fn fixture_operation_destroy(p: *mut c_void);
    fn fixture_context(pid: u64, cpu: u32, context: u32, flags: u32);
    fn fixture_fail_context_closes(n: u32);
    fn fixture_boot_config(boot4: u32, fail_at: u32);
    fn fixture_boot_reads() -> u32;
    fn fixture_boot_offset(index: u32) -> u64;
    fn fixture_vpr_config(enabled: bool, pmc_enable: u32, pmc_sticky: bool);
    fn fixture_vpr_pmc_reads() -> u32;
    fn fixture_vpr_pmc_value() -> u32;
    fn fixture_vpr_identity(seed: u32);
    fn fixture_vpr_dsn(dsn: u64);
    fn fixture_mmio_enable();
    fn fixture_mmio_disable();
}
struct Counts {
    destroyed: AtomicU32,
    retries: AtomicU32,
    pending_retry: AtomicPtr<gpu::KernelGpu>,
}
impl Counts {
    fn take_retry(&self) -> *mut gpu::KernelGpu {
        let gpu = self.pending_retry.swap(ptr::null_mut(), Ordering::AcqRel);
        assert!(!gpu.is_null());
        gpu
    }
}
struct Owner {
    gpu: *mut MaybeUninit<gpu::KernelGpu>,
    pci: *mut c_void,
    operation: *mut c_void,
    counts: Arc<Counts>,
}
unsafe extern "C" fn destroy(p: *mut c_void) {
    unsafe {
        let o = Box::from_raw(p.cast::<Owner>());
        assert_eq!(fixture_pci_close(o.pci), 0);
        fixture_operation_destroy(o.operation);
        o.counts.destroyed.fetch_add(1, Ordering::AcqRel);
        drop(Box::from_raw(o.gpu));
    }
}
unsafe extern "C" fn retry(p: *mut c_void) {
    unsafe {
        let o = &*p.cast::<Owner>();
        o.counts
            .pending_retry
            .store(o.gpu.cast(), Ordering::Release);
        o.counts.retries.fetch_add(1, Ordering::AcqRel);
    }
}
unsafe extern "C" fn lock(p: *mut c_void) -> i32 {
    unsafe { fixture_operation_lock((*p.cast::<Owner>()).operation) }
}
unsafe extern "C" fn unlock(p: *mut c_void) {
    unsafe { fixture_operation_unlock((*p.cast::<Owner>()).operation) }
}
unsafe fn make() -> (*mut gpu::KernelGpu, *mut c_void, Arc<Counts>) {
    // SAFETY: The caller owns the fixture and these values describe the test GV100.
    unsafe { make_custom(0x1a, 0x1db5, 0x140000a1, 0x14000000) }
}
unsafe fn make_custom(
    bus: u32,
    device: u16,
    boot0: u32,
    boot42: u32,
) -> (*mut gpu::KernelGpu, *mut c_void, Arc<Counts>) {
    // SAFETY: The caller serializes fixture access. Fresh PCI, GPU and owner storage stays live through teardown.
    unsafe {
        let pci = fixture_pci_create();
        let raw = Box::into_raw(Box::new(MaybeUninit::<gpu::KernelGpu>::uninit()));
        let counts = Arc::new(Counts {
            destroyed: AtomicU32::new(0),
            retries: AtomicU32::new(0),
            pending_retry: AtomicPtr::new(ptr::null_mut()),
        });
        let owner = Box::into_raw(Box::new(Owner {
            gpu: raw,
            pci,
            operation: fixture_operation_create(),
            counts: counts.clone(),
        }));
        let info = gpu::ProbeInfo {
            vendor: 0x10de,
            device,
            subvendor: 0x10de,
            subdevice: 0,
            boot0,
            boot1: 0,
            boot42,
        };
        assert_eq!(
            gpu::nv_rs_gpu_prepare_owned(
                pci,
                &info,
                raw.cast(),
                owner.cast(),
                Some(destroy),
                Some(retry),
                Some(lock),
                Some(unlock)
            ),
            0
        );
        // Identical PCI tuples deliberately do not collapse distinct storage owners.
        assert_eq!(
            gpu::nv_rs_gpu_set_probe_identity(raw.cast(), 0, bus, 0, 0, 0),
            0
        );
        (raw.cast(), pci, counts)
    }
}
unsafe fn make_vpr_at(
    bus: u32,
    seed: u32,
) -> (*mut gpu::KernelGpu, *mut c_void, Arc<Counts>) {
    // SAFETY: The caller owns the fixture and sets the identity before probing the new GP104.
    unsafe {
        fixture_vpr_identity(seed);
        make_custom(bus, 0x1bb0, 0x1340_00a1, 0x1340_0000)
    }
}
unsafe fn vpr_fixture_reset() {
    // SAFETY: The caller holds LOCK and no live owner needs the retained records.
    unsafe {
        fixture_vpr_config(false, 0, false);
        fixture_vpr_identity(0);
        fixture_vpr_dsn(0);
        gpu::fixture_reset_vpr_retention();
    }
}
unsafe fn remove(raw: *mut gpu::KernelGpu, pci: *mut c_void) {
    unsafe {
        gpu::nv_rs_gpu_mark_removed(raw);
        fixture_pci_remove(pci);
        gpu::nv_rs_gpu_release_driver(raw);
    }
}
struct Clock(u64);
impl Services for Clock {
    fn monotonic_ns(&mut self) -> Result<u64, NvStatus> {
        self.0 += 1;
        Ok(self.0)
    }
    fn delay_us(&mut self, _: u32) -> Result<(), NvStatus> {
        panic!("unexpected delay")
    }
    fn print_node(&mut self, _: &Node) -> Result<(), NvStatus> {
        panic!("unexpected diagnostic")
    }
    fn log_configured_timeout(&mut self, _: u64) -> Result<(), NvStatus> {
        panic!("unexpected expiry")
    }
    fn assert_timeout(&mut self) -> Result<(), NvStatus> {
        panic!("unexpected assert")
    }
    fn schedule_cpu(&mut self) -> Result<NvStatus, NvStatus> {
        panic!("unexpected yield")
    }
    fn log_yield(&mut self) -> Result<(), NvStatus> {
        panic!("unexpected log")
    }
}
fn setup() {
    unsafe {
        fixture_cpu_alloc_at(0);
        fixture_cpu_free_at(0);
        fixture_context(0x9888, 0, 0, 0)
    }
    software_manager::initialize(HypervisorType::Unknown).unwrap();
}
fn teardown() {
    software_manager::shutdown().unwrap();
    assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);
    assert_eq!(unsafe { fixture_module_pins() }, 0);
}
#[test]
fn distinct_installed_graphs_and_real_scoped_timeout_identity() {
    let _lock = LOCK.lock().unwrap();
    setup();
    unsafe {
        let (a, pa, ca) = make();
        let (b, pb, cb) = make();
        let la = gpu::GpuLease::acquire_pinned(a).unwrap();
        let lb = gpu::GpuLease::acquire_pinned(b).unwrap();
        let mut ga = la.lock_register_io().unwrap();
        let mut gb = lb.lock_register_io().unwrap();
        assert!(device_software::prepare(&la, &mut gb).is_err());
        device_software::prepare(&la, &mut ga).unwrap();
        let calls = fixture_cpu_alloc_calls();
        device_software::prepare(&la, &mut ga).unwrap();
        assert_eq!(fixture_cpu_alloc_calls(), calls);
        device_software::prepare(&lb, &mut gb).unwrap();
        let first = device_software::with(&la, &mut ga, |v| {
            (
                v.timeout_key(),
                v.parent.logical_base().unwrap(),
                v.parent.timeout_fields().unwrap().instance,
            )
        })
        .unwrap();
        let second = device_software::with(&lb, &mut gb, |v| {
            (
                v.timeout_key(),
                v.parent.logical_base().unwrap(),
                v.parent.timeout_fields().unwrap().instance,
            )
        })
        .unwrap();
        assert_ne!(first.0, second.0);
        assert_ne!(first.1, second.1);
        assert_ne!(first.2, second.2);
        assert_eq!(software_manager::shutdown(), Err(-16));
        let registry = thread_state::Registry::new(
            Database {
                setup_flags: 0x87,
                timeout_flags: 8,
                compute_ms: 0,
                non_compute_ms: 0,
                compute_gpu_mask: 0,
            },
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap();
        let mut entry = registry.enter(0, 0, &mut Clock(10)).unwrap().unwrap();
        let mut product = hypervisor::BuildProduct::current().unwrap();
        device_software::with(&la, &mut ga, |mut v| {
            let links = v
                .parent
                .with_image(|i| {
                    (
                        u64::from_le_bytes(i[0x9d8..0x9e0].try_into().unwrap()),
                        u64::from_le_bytes(i[0x1e60..0x1e68].try_into().unwrap()),
                    )
                })
                .unwrap();
            assert_eq!(links.0, v.context_logical.get());
            assert_ne!(links.0, links.1);
            v.initialize_timeout(&mut entry, &mut product, &mut Clock(100))
                .unwrap();
            assert_eq!(
                v.with_timeout_data(|d| (d.default_us, d.default_flags, d.gpu))
                    .unwrap(),
                (4_000_000, 8, Some(first.0))
            );
            assert!(!la.hardware_ready());
        })
        .unwrap();
        drop(entry);
        drop(registry);
        drop(gb);
        drop(ga);
        remove(a, pa);
        remove(b, pb);
        drop(la);
        drop(lb);
        assert_eq!(ca.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(cb.destroyed.load(Ordering::Acquire), 1);
    }
    teardown();
}
#[test]
fn every_cpu_allocation_failure_retains_until_original_owner_cleanup() {
    let _lock = LOCK.lock().unwrap();
    for failure in 1..=7 {
        setup();
        unsafe {
            let (raw, pci, counts) = make();
            let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
            let mut guard = lease.lock_register_io().unwrap();
            fixture_cpu_alloc_at(failure);
            let result = device_software::prepare(&lease, &mut guard);
            let calls = fixture_cpu_alloc_calls();
            fixture_cpu_alloc_at(0);
            if failure <= 6 {
                assert!(result.is_err(), "missing failure {failure}");
                assert_eq!(calls, failure);
            } else {
                assert!(result.is_ok());
                assert_eq!(calls, 6);
            }
            let pending = software_manager::with(|m| Ok(m.instances.pending_count())).unwrap();
            assert_eq!(pending, if (3..=6).contains(&failure) { 1 } else { 0 });
            if result.is_err() {
                assert!(device_software::with(&lease, &mut guard, |_| ()).is_err());
            }
            drop(guard);
            remove(raw, pci);
            drop(lease);
            assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
            assert_eq!(counts.retries.load(Ordering::Acquire), 0);
        }
        teardown();
    }
}
#[test]
fn cleanup_retries_after_children_and_dma_have_already_closed() {
    let _lock = LOCK.lock().unwrap();
    for fail_at in 1..=5 {
        setup();
        unsafe {
            let (raw, pci, counts) = make();
            let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
            let mut guard = lease.lock_register_io().unwrap();
            device_software::prepare(&lease, &mut guard).unwrap();
            drop(guard);
            fixture_cpu_free_at(fail_at);
            remove(raw, pci);
            drop(lease);
            fixture_cpu_free_at(0);
            if counts.destroyed.load(Ordering::Acquire) == 0 {
                let occupied = software_manager::with(|m| Ok(m.instances.live_count())).unwrap();
                if occupied != 0 {
                    assert_eq!(software_manager::shutdown(), Err(-16));
                }
                gpu::nv_rs_gpu_retry_cleanup(counts.take_retry());
            }
            assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
        }
        teardown();
    }
}

#[test]
fn partial_constructor_keeps_instance_through_repeated_close_failure_and_other_device() {
    let _lock = LOCK.lock().unwrap();
    setup();
    unsafe {
        let (a, pa, ca) = make();
        let la = gpu::GpuLease::acquire_pinned(a).unwrap();
        let mut ga = la.lock_register_io().unwrap();
        fixture_cpu_alloc_at(4);
        assert!(device_software::prepare(&la, &mut ga).is_err());
        fixture_cpu_alloc_at(0);
        assert_eq!(
            software_manager::with(|m| Ok(m.instances.pending_count())).unwrap(),
            1
        );
        assert!(device_software::prepare(&la, &mut ga).is_err());
        assert_eq!(fixture_cpu_alloc_calls(), 0);
        drop(ga);
        fixture_cpu_free_at(1);
        remove(a, pa);
        drop(la);
        assert_eq!(ca.retries.load(Ordering::Acquire), 1);
        fixture_cpu_free_at(1);
        gpu::nv_rs_gpu_retry_cleanup(ca.take_retry());
        assert_eq!(ca.retries.load(Ordering::Acquire), 2);
        assert_eq!(
            software_manager::with(|m| Ok(m.instances.pending_count())).unwrap(),
            1
        );
        fixture_cpu_free_at(0);
        let (b, pb, cb) = make();
        let lb = gpu::GpuLease::acquire_pinned(b).unwrap();
        let mut gb = lb.lock_register_io().unwrap();
        device_software::prepare(&lb, &mut gb).unwrap();
        assert_eq!(
            device_software::with(&lb, &mut gb, |v| v
                .parent
                .timeout_fields()
                .unwrap()
                .instance)
            .unwrap(),
            1
        );
        drop(gb);
        remove(b, pb);
        drop(lb);
        assert_eq!(cb.destroyed.load(Ordering::Acquire), 1);
        gpu::nv_rs_gpu_retry_cleanup(ca.take_retry());
        assert_eq!(ca.destroyed.load(Ordering::Acquire), 1);
    }
    teardown();
}
#[test]
fn dma_close_failure_keeps_instance_after_all_cpu_children_closed() {
    let _lock = LOCK.lock().unwrap();
    setup();
    unsafe {
        let (raw, pci, counts) = make();
        let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
        let mut guard = lease.lock_register_io().unwrap();
        device_software::prepare(&lease, &mut guard).unwrap();
        drop(guard);
        fixture_fail_context_closes(1);
        remove(raw, pci);
        drop(lease);
        assert_eq!(counts.retries.load(Ordering::Acquire), 1);
        assert_eq!(
            software_manager::with(|m| Ok(m.instances.live_count())).unwrap(),
            1
        );
        gpu::nv_rs_gpu_retry_cleanup(counts.take_retry());
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
    }
    teardown();
}

#[test]
fn devinit_dma_survives_removal_until_transfers_are_drained() {
    use nv_rs_core::dma::Backend;

    let _lock = LOCK.lock().unwrap();
    setup();
    unsafe {
        let (raw, pci, counts) = make();
        let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
        let mut guard = lease.lock_register_io().unwrap();
        let mut dma = dma::LinuxDma::from_owned_pci(pci, 32).unwrap();
        let backing = dma.allocate(4096, 4096).unwrap();
        dma.map(&backing).unwrap();
        guard.retain_devinit_dma(dma);
        drop(guard);
        fixture_set_dma_pending(true);
        remove(raw, pci);
        drop(lease);
        assert_eq!(counts.retries.load(Ordering::Acquire), 1);
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 0);
        assert_eq!(fixture_live_dma(), 1);
        gpu::nv_rs_gpu_retry_cleanup(counts.take_retry());
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 0);
        assert_eq!(fixture_live_dma(), 1);
        fixture_set_dma_pending(false);
        gpu::nv_rs_gpu_retry_cleanup(counts.take_retry());
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(fixture_live_dma(), 0);
    }
    teardown();
}

#[test]
fn factory_samples_current_boot_registers_before_allocating() {
    let _lock = LOCK.lock().unwrap();
    setup();
    unsafe {
        let (raw, pci, counts) = make();
        let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
        let mut guard = lease.lock_register_io().unwrap();
        // Probe observed a physical device. The factory must honor the new
        // virtual-device selector and avoid allocating a partial graph.
        fixture_boot_config(2 << 16, 0);
        fixture_cpu_alloc_at(0);
        assert!(device_software::prepare(&lease, &mut guard).is_err());
        assert_eq!(fixture_boot_reads(), 3);
        assert_eq!(fixture_cpu_alloc_calls(), 0);

        fixture_boot_config(1 << 16, 4);
        let error = device_software::prepare(&lease, &mut guard).unwrap_err();
        assert_eq!(error.kernel, -5);
        assert_eq!(fixture_boot_reads(), 4);
        assert_eq!(fixture_cpu_alloc_calls(), 0);
        for (index, offset) in [0, 0xa00, 4, 0x8f020].into_iter().enumerate() {
            assert_eq!(fixture_boot_offset(index as u32), offset);
        }

        fixture_boot_config(1 << 16, 0);
        device_software::prepare(&lease, &mut guard).unwrap();
        assert_eq!(fixture_boot_reads(), 4);
        device_software::prepare(&lease, &mut guard).unwrap();
        assert_eq!(fixture_boot_reads(), 4);
        fixture_boot_config(0, 0);
        drop(guard);
        remove(raw, pci);
        drop(lease);
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
    }
    teardown();
}

#[test]
fn vpr_recovery_completes_while_pci_is_live_and_releases_reservation() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes fixture access. Each lease pins its owner through removal,
    // and register guards are dropped before retry or teardown.
    unsafe {
        vpr_fixture_reset();
        let engine = Engine {
            base: 0x84000,
            reset: 1 << 15,
        };
        let (raw, pci, counts) = make_vpr_at(0x1a, 0x0010_0000);
        let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
        let mut guard = lease.lock_register_io().unwrap();
        guard.reserve_vpr_recovery().unwrap();
        assert_eq!(fixture_module_pins(), 3);
        guard.store_vpr_recovery(Recovery::from_pending(Some(engine)));
        assert_eq!(fixture_module_pins(), 3);
        drop(guard);

        fixture_vpr_config(true, engine.reset | 1, false);
        assert_eq!(gpu::nv_rs_gpu_retry_vpr_recovery(raw), 0);
        assert_eq!(fixture_vpr_pmc_value() & engine.reset, 0);
        assert!(fixture_vpr_pmc_reads() >= 2);
        assert_eq!(fixture_module_pins(), 1);

        remove(raw, pci);
        drop(lease);
        assert_eq!(fixture_module_pins(), 0);
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(counts.retries.load(Ordering::Acquire), 0);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        vpr_fixture_reset();
    }
    teardown();
}

#[test]
fn unconfirmed_vpr_stop_survives_removal_by_identity_not_bdf() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes fixture access. Each lease pins its owner through removal,
    // and register guards are dropped before retry or teardown.
    unsafe {
        vpr_fixture_reset();
        let engine = Engine {
            base: 0x84000,
            reset: 1 << 15,
        };
        let (raw, pci, counts) = make_vpr_at(0x1a, 0x0010_0000);
        let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
        let mut guard = lease.lock_register_io().unwrap();
        guard.reserve_vpr_recovery().unwrap();
        guard.store_vpr_recovery(Recovery::from_pending(Some(engine)));
        drop(guard);

        // The PMC readback never clears while the stop is retried before removal.
        fixture_vpr_config(true, engine.reset | 1, true);
        gpu::nv_rs_gpu_mark_removed(raw);
        for attempt in 1..=3 {
            assert_eq!(gpu::nv_rs_gpu_retry_vpr_recovery(raw), -110);
            assert!(fixture_vpr_pmc_reads() >= attempt * 2);
        }
        // PCI is now removed; teardown must finish but retain the obligation.
        fixture_pci_remove(pci);
        gpu::nv_rs_gpu_release_driver(raw);
        drop(lease);
        assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(counts.retries.load(Ordering::Acquire), 0);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 1);

        // A different physical GPU at the SAME BDF has a different fuse UUID and
        // must not inherit the stale reset.
        fixture_vpr_config(false, 0, false);
        let (raw_b, pci_b, counts_b) = make_vpr_at(0x1a, 0x0020_0000);
        let lease_b = gpu::GpuLease::acquire_pinned(raw_b).unwrap();
        let guard_b = lease_b.lock_register_io().unwrap();
        assert_eq!(guard_b.vpr_recovery().pending_engine(), None);
        drop(guard_b);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 2);
        remove(raw_b, pci_b);
        drop(lease_b);
        assert_eq!(fixture_module_pins(), 1);
        assert_eq!(counts_b.destroyed.load(Ordering::Acquire), 1);

        // The original device returns at the same BDF and claims its own record.
        let (raw_c, pci_c, counts_c) = make_vpr_at(0x1a, 0x0010_0000);
        let lease_c = gpu::GpuLease::acquire_pinned(raw_c).unwrap();
        let guard_c = lease_c.lock_register_io().unwrap();
        assert_eq!(guard_c.vpr_recovery().pending_engine(), Some(engine));
        drop(guard_c);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        fixture_vpr_config(true, engine.reset | 1, false);
        assert_eq!(gpu::nv_rs_gpu_retry_vpr_recovery(raw_c), 0);
        assert_eq!(fixture_vpr_pmc_value() & engine.reset, 0);
        assert_eq!(fixture_module_pins(), 1);
        remove(raw_c, pci_c);
        drop(lease_c);
        assert_eq!(fixture_module_pins(), 0);
        assert_eq!(counts_c.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        vpr_fixture_reset();
    }
    teardown();
}

#[test]
fn zero_fuses_require_matching_dsn_for_vpr_recovery() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes the mock registers and each lease pins its owner.
    unsafe {
        vpr_fixture_reset();
        fixture_mmio_enable();
        // Unset fuses read as zero and the fixture supplies identical boot words.
        let engine = Engine {
            base: 0x84000,
            reset: 1 << 15,
        };
        for (probe, dsn) in [42, 43, 42].into_iter().enumerate() {
            fixture_vpr_dsn(dsn);
            let (raw, pci, _) = make_vpr_at(0x1a, 0);
            let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
            let mut guard = lease.lock_register_io().unwrap();
            let pending = guard.vpr_recovery().pending_engine();
            if dsn == 43 {
                assert_eq!(pending, None);
                assert_eq!(guard.adopt_waiting_vpr_recovery_for_open(), Ok(false));
            } else if probe == 0 {
                guard.reserve_vpr_recovery().unwrap();
                guard.store_vpr_recovery(Recovery::from_pending(Some(engine)));
            } else {
                assert_eq!(pending, Some(engine));
            }
            drop(guard);
            remove(raw, pci);
            drop(lease);
            assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        }
        fixture_mmio_disable();
        vpr_fixture_reset();
    }
    teardown();
}

#[test]
fn first_open_reservation_adopts_waiting_vpr_stop_when_uuid_reads_recover() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes fixture access. Each lease pins its owner through removal,
    // and register guards are dropped before retry or teardown.
    unsafe {
        vpr_fixture_reset();
        let seed = 0x0010_0000;
        let engine = Engine {
            base: 0x84000,
            reset: 1 << 15,
        };
        let (raw_a, pci_a, counts_a) = make_vpr_at(0x1a, seed);
        let lease_a = gpu::GpuLease::acquire_pinned(raw_a).unwrap();
        let mut guard_a = lease_a.lock_register_io().unwrap();
        guard_a.reserve_vpr_recovery().unwrap();
        guard_a.store_vpr_recovery(Recovery::from_pending(Some(engine)));
        drop(guard_a);
        fixture_vpr_config(true, engine.reset | 1, true);
        gpu::nv_rs_gpu_mark_removed(raw_a);
        fixture_pci_remove(pci_a);
        gpu::nv_rs_gpu_release_driver(raw_a);
        drop(lease_a);
        assert_eq!(counts_a.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 1);

        // The same GPU returns with an unreadable UUID at probe, so it misses its
        // UUID-keyed waiting record; UUID reads recover before the first open.
        fixture_vpr_config(false, 0, false);
        fixture_vpr_identity(0);
        let (raw_b, pci_b, counts_b) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 1);
        fixture_vpr_identity(seed);
        let lease_b = gpu::GpuLease::acquire_pinned(raw_b).unwrap();
        let mut guard_b = lease_b.lock_register_io().unwrap();
        assert_eq!(guard_b.vpr_recovery().pending_engine(), None);
        guard_b.reserve_vpr_recovery().unwrap();
        assert_eq!(guard_b.vpr_recovery().pending_engine(), Some(engine));
        assert_eq!(fixture_module_pins(), 3);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        drop(guard_b);

        fixture_vpr_config(true, 1, false);
        assert_eq!(gpu::nv_rs_gpu_retry_vpr_recovery(raw_b), 0);
        assert_eq!(fixture_module_pins(), 1);
        remove(raw_b, pci_b);
        drop(lease_b);
        assert_eq!(counts_b.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(fixture_module_pins(), 0);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        vpr_fixture_reset();
    }
    teardown();
}

#[test]
fn per_owner_vpr_reservations_are_identity_keyed_and_shared_table_has_capacity() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes fixture access. Each lease pins its owner through removal,
    // and register guards are dropped before retry or teardown.
    unsafe {
        vpr_fixture_reset();
        let mut owners = Vec::new();
        for bus in 0..20u32 {
            let seed = 0x0100_0000 + bus * 0x1000;
            let (raw, pci, counts) = make_vpr_at(bus, seed);
            let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
            let mut guard = lease.lock_register_io().unwrap();
            let engine = Engine {
                base: 0x84000 + bus * 0x1000,
                reset: 1 << 15,
            };
            guard.reserve_vpr_recovery().unwrap();
            guard.store_vpr_recovery(Recovery::from_pending(Some(engine)));
            assert_eq!(guard.vpr_recovery().pending_engine(), Some(engine));
            drop(guard);
            owners.push((raw, pci, counts, lease, engine));
        }
        assert_eq!(fixture_module_pins(), owners.len() as u32 * 2);
        for (raw, pci, counts, lease, _engine) in owners {
            fixture_vpr_config(true, 1 << 15, false);
            assert_eq!(gpu::nv_rs_gpu_retry_vpr_recovery(raw), 0);
            remove(raw, pci);
            drop(lease);
            assert_eq!(counts.destroyed.load(Ordering::Acquire), 1);
        }
        assert_eq!(fixture_module_pins(), 0);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        vpr_fixture_reset();
    }
    teardown();
}

#[test]
fn probe_claim_copies_readable_identity_into_dsn_only_slot() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes fixture access. Each lease pins its owner through removal,
    // and register guards are dropped before retry or teardown.
    unsafe {
        vpr_fixture_reset();
        let seed = 0x0040_0000;
        let dsn = 0x1122_3344_5566_7788;
        let engine = Engine {
            base: 0x84000,
            reset: 1 << 15,
        };

        // Probe A reserves a DSN-only slot while the fuse UUID is unreadable.
        fixture_vpr_identity(0);
        fixture_vpr_dsn(dsn);
        let (raw_a, pci_a, counts_a) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        let lease_a = gpu::GpuLease::acquire_pinned(raw_a).unwrap();
        let mut guard_a = lease_a.lock_register_io().unwrap();
        guard_a.reserve_vpr_recovery().unwrap();
        guard_a.store_vpr_recovery(Recovery::from_pending(Some(engine)));
        drop(guard_a);
        fixture_vpr_config(true, engine.reset | 1, true);
        gpu::nv_rs_gpu_mark_removed(raw_a);
        fixture_pci_remove(pci_a);
        gpu::nv_rs_gpu_release_driver(raw_a);
        drop(lease_a);
        assert_eq!(counts_a.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 1);

        // Probe B sees the UUID and claims the waiting slot through its DSN.
        fixture_vpr_config(false, 0, false);
        fixture_vpr_identity(seed);
        fixture_vpr_dsn(dsn);
        let (raw_b, pci_b, counts_b) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        let lease_b = gpu::GpuLease::acquire_pinned(raw_b).unwrap();
        let guard_b = lease_b.lock_register_io().unwrap();
        assert_eq!(guard_b.vpr_recovery().pending_engine(), Some(engine));
        drop(guard_b);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        remove(raw_b, pci_b);
        drop(lease_b);
        assert_eq!(counts_b.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 1);

        // Probe C reads the UUID but no DSN; it must still claim through the UUID
        // copied into the slot when B claimed it.
        fixture_vpr_config(false, 0, false);
        fixture_vpr_identity(seed);
        fixture_vpr_dsn(0);
        let (raw_c, pci_c, counts_c) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        let lease_c = gpu::GpuLease::acquire_pinned(raw_c).unwrap();
        let guard_c = lease_c.lock_register_io().unwrap();
        assert_eq!(guard_c.vpr_recovery().pending_engine(), Some(engine));
        drop(guard_c);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        remove(raw_c, pci_c);
        drop(lease_c);
        assert_eq!(counts_c.destroyed.load(Ordering::Acquire), 1);
        vpr_fixture_reset();
    }
    teardown();
}

#[test]
fn live_adoption_copies_readable_uuid_into_dsn_only_slot() {
    use nv_rs_core::gpu::gp10x_vpr_scrub::{Engine, Recovery};

    let _lock = LOCK.lock().unwrap();
    setup();
    // SAFETY: LOCK serializes the fixture and both overlapping probes stay pinned
    // by their leases until their respective removals complete.
    unsafe {
        vpr_fixture_reset();
        let seed = 0x0050_0000;
        let dsn = 0x2233_4455_6677_8899;
        let engine = Engine {
            base: 0x84000,
            reset: 1 << 15,
        };

        // Probe A reserves a DSN-only slot while the fuse UUID is unreadable.
        fixture_vpr_identity(0);
        fixture_vpr_dsn(dsn);
        let (raw_a, pci_a, counts_a) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        let lease_a = gpu::GpuLease::acquire_pinned(raw_a).unwrap();
        let mut guard_a = lease_a.lock_register_io().unwrap();
        guard_a.reserve_vpr_recovery().unwrap();
        guard_a.store_vpr_recovery(Recovery::from_pending(Some(engine)));
        drop(guard_a);

        // Probe B starts while A's slot is still reserved, so probe cannot claim it.
        let (raw_b, pci_b, counts_b) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        let lease_b = gpu::GpuLease::acquire_pinned(raw_b).unwrap();
        remove(raw_a, pci_a);
        drop(lease_a);
        assert_eq!(counts_a.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 2);

        // B's UUID becomes readable after probe; live adoption matches through
        // its DSN and copies the UUID into the waiting slot.
        fixture_vpr_identity(seed);
        {
            let mut guard_b = lease_b.lock_register_io().unwrap();
            assert!(guard_b.adopt_waiting_vpr_recovery_for_open().unwrap());
            assert_eq!(guard_b.vpr_recovery().pending_engine(), Some(engine));
            assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        }
        remove(raw_b, pci_b);
        drop(lease_b);
        assert_eq!(counts_b.destroyed.load(Ordering::Acquire), 1);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 1);
        assert_eq!(fixture_module_pins(), 1);

        // Probe C reads the UUID but no DSN and claims through the copied UUID.
        fixture_vpr_identity(seed);
        fixture_vpr_dsn(0);
        let (raw_c, pci_c, counts_c) =
            make_custom(0x1a, 0x1bb0, 0x1340_00a1, 0x1340_0000);
        let lease_c = gpu::GpuLease::acquire_pinned(raw_c).unwrap();
        let guard_c = lease_c.lock_register_io().unwrap();
        assert_eq!(guard_c.vpr_recovery().pending_engine(), Some(engine));
        drop(guard_c);
        assert_eq!(gpu::fixture_waiting_vpr_recovery_entries(), 0);
        remove(raw_c, pci_c);
        drop(lease_c);
        assert_eq!(counts_c.destroyed.load(Ordering::Acquire), 1);
        vpr_fixture_reset();
    }
    teardown();
}
