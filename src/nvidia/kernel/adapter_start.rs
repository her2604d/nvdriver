//! CPU timeout configuration at the adapter factory boundary.
use crate::{
    acr_bringup, bar1_bringup, device_software, fifo_bringup,
    firmware_pack::{self, LoadedPack},
    gpu::{GpuLease, LockedGpuRegisters},
    gpu_registry, gr_bringup,
    hypervisor::BuildProduct,
    irq::ColdRegistration,
    nvdec_bringup, pmu_bringup, runtime_threads,
    scheduling::{Diagnostics, ThreadServices},
    thread_state, timeout_runtime,
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    bringup::ExecutedStatus,
    bus_stage, mc_load, mc_reset,
    stage::{self, Nv033863Record, Sanity},
    thread_timeout::Node,
    timer::init as timer_init,
};
// used only by the codegen audit's PMU wrappers (see `PmuWaitError`)
#[cfg(feature = "codegen_audit")]
use crate::pci::{PmuStartup, PmuStartupOwner};
#[cfg(feature = "codegen_audit")]
use nv_rs_core::gpu::{pmu_sequence, pmu_wait, timeout};
use nv_rs_core::mmu::{bar2_setup, placement, pramin};

unsafe extern "C" {
    fn nv_rs_rm_api_lock();
    fn nv_rs_rm_api_unlock();
    fn nv_rs_hardware_inventory() -> bool;
    fn nv_rs_bringup_level() -> u32;
    fn nv_rs_bringup_bar1() -> bool;
    fn nv_rs_runtime_engines() -> bool;
    fn nv_rs_pascal_cold_post_unverified() -> bool;
    fn nv_rs_nvlink_enabled() -> bool;
    fn nv_rs_bringup_note(pci: *mut core::ffi::c_void, code: u32, value: u32);
    fn nv_rs_legacy_fw_log(pci: *mut core::ffi::c_void, what: *const u8, err: i32);
    fn nv_rs_open_trace_enabled() -> i32;
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_vram_limit_mb() -> u32;
    fn nv_rs_vram_limit_mb_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_force_pcie_gen() -> u32;
    fn nv_rs_force_pcie_gen_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_pcie_gen2_unlock() -> u32;
    fn nv_rs_p100_hbm_ndiv() -> u32;
    fn nv_rs_p100_hbm_ndiv_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_hbm_clock_arch_log(
        arch_id: u32,
        from_khz: u32,
        to_khz: u32,
        from_ndiv: u32,
        to_ndiv: u32,
        lock_us: u32,
    );
    fn nv_rs_gddr5x_timing_profile() -> u32;
    fn nv_rs_gddr5x_timing_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_gddr5x_timing_log(profile: u32, from_t0: u32, to_t0: u32, from_t1: u32, to_t1: u32);
    fn nv_rs_pci_bdf(
        pci: *mut core::ffi::c_void,
        domain: *mut u16,
        bus: *mut u8,
        dev: *mut u8,
        func: *mut u8,
    ) -> bool;
    fn nv_rs_pci_upstream_max_gen(pci: *mut core::ffi::c_void) -> u32;
    fn nv_rs_pci_upstream_get_target_gen(pci: *mut core::ffi::c_void) -> u32;
    fn nv_rs_pci_upstream_set_target_gen(pci: *mut core::ffi::c_void, target_gen: u32) -> i32;
    fn nv_rs_gp102_cold_post() -> bool;
    fn nv_rs_gp10x_mclk_p0() -> u32;
    fn nv_rs_gp10x_mclk_p0_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_gp10x_fan_pmu() -> u32;
    fn nv_rs_gp10x_fan_pmu_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_gp10x_boost3() -> u32;
    fn nv_rs_gp10x_boost3_map_copy(out: *mut u8, cap: usize) -> usize;
    fn nv_rs_gp10x_boost3_inject_fault() -> u32;
    fn nv_rs_gp10x_boost3_inject_fault_map_copy(
        out: *mut u8,
        cap: usize,
        gen_out: *mut u32,
    ) -> usize;
    fn nv_rs_pci_link_get_target_gen(
        pci: *mut core::ffi::c_void,
        gpu_tls: *mut u32,
        upstream_tls: *mut u32,
    ) -> i32;
    fn nv_rs_pci_link_set_target_and_retrain(
        pci: *mut core::ffi::c_void,
        gpu_tls: u32,
        upstream_tls: u32,
    ) -> i32;
    fn nv_rs_pci_link_restore_target_and_retrain(
        pci: *mut core::ffi::c_void,
        gpu_tls: u32,
        upstream_tls: u32,
    ) -> i32;
    fn nv_rs_pci_upstream_bridge_key(pci: *mut core::ffi::c_void) -> u64;
    fn nv_rs_pci_bar2_map(pci: *mut core::ffi::c_void, bytes: u64) -> i32;
    fn nv_rs_pci_bar2_unmap(pci: *mut core::ffi::c_void);
    fn nv_rs_hardware_inventory_log(pci: *mut core::ffi::c_void, offset: u32, value: u32);
    fn nv_rs_hardware_inventory_firmware(
        pci: *mut core::ffi::c_void,
        error: i32,
        records: u32,
        bytes: u32,
    );
    #[cfg(test)]
    fn fixture_pci_create() -> *mut core::ffi::c_void;
    #[cfg(test)]
    fn fixture_pci_close(pci: *mut core::ffi::c_void) -> i32;
    #[cfg(test)]
    fn fixture_pci_remove(pci: *mut core::ffi::c_void);
    #[cfg(test)]
    fn fixture_mmio_enable();
    #[cfg(test)]
    fn fixture_mmio_disable();
    #[cfg(test)]
    fn fixture_mmio_set(offset: u64, value: u32);
    #[cfg(test)]
    fn fixture_mmio_fail_read_nth(offset: u64, nth: u32);
    #[cfg(test)]
    fn fixture_mmio_after_reads(offset: u64, reads: u32, value: u32);
    #[cfg(test)]
    fn fixture_mmio_after_reads_seen_count() -> u32;
    #[cfg(test)]
    fn fixture_module_pins() -> u32;
    #[cfg(test)]
    fn fixture_mmio_writes() -> u32;
    #[cfg(test)]
    fn fixture_live_dma() -> u32;
    #[cfg(test)]
    fn fixture_gpu_owner_destroy(owner: *mut core::ffi::c_void);
    #[cfg(test)]
    fn fixture_gpu_owner_retry(owner: *mut core::ffi::c_void);
    #[cfg(test)]
    fn fixture_gpu_owner_lock(owner: *mut core::ffi::c_void) -> i32;
    #[cfg(test)]
    fn fixture_gpu_owner_unlock(owner: *mut core::ffi::c_void);
    #[cfg(nv_rs_edu_guest)]
    fn vm_verify_open_irq(pci: *mut core::ffi::c_void, mode: u32) -> i32;
}

struct ApiGuard;

impl ApiGuard {
    unsafe fn acquire() -> Self {
        unsafe {
            nv_rs_rm_api_lock();
            Self
        }
    }
}

impl Drop for ApiGuard {
    fn drop(&mut self) {
        unsafe { nv_rs_rm_api_unlock() };
    }
}

// The ordinary startup path has no diagnostic callbacks. If configuration
// requests one, return the service error rather than claiming it executed.
struct UnavailableDiagnostics;
impl Diagnostics for UnavailableDiagnostics {
    fn print_node(&mut self, _: &Node) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn configured_timeout(&mut self, _: u64) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn assert_timeout(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn log_yield(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

fn status_errno(status: NvStatus) -> i32 {
    match status {
        NvStatus(0x51) => -12,
        NvStatus::NOT_SUPPORTED => -95,
        _ => -5,
    }
}

/// Configure the first software graph under its operation lock. The caller
/// supplies the real entry point address for the registry trace.
/// # Safety
/// The caller holds the selected adapter's access policy in process context.
/// Lock order is GPU operation, then software manager. Registration, clock
/// reads, current-entry reset, and release do not reenter the manager.
pub unsafe fn configure_timeout(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    caller: u64,
) -> Result<(), i32> {
    unsafe {
        configure_timeout_with(lease, guard, |registry, view| {
            let mut services = ThreadServices::new(UnavailableDiagnostics);
            let mut current = registry
                .enter(0, caller, &mut services)
                .map_err(status_errno)?
                .ok_or(-95)?;
            initialize_timeout(view, &mut current, &mut services)
        })
    }
}

unsafe fn configure_timeout_with(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    configure: impl FnOnce(&thread_state::Registry, device_software::View<'_>) -> Result<(), i32>,
) -> Result<(), i32> {
    unsafe {
        runtime_threads::with_configuration(|registry| {
            device_software::with(lease, guard, |view| {
                match view.record.phase() {
                    timeout_runtime::Phase::Configured => return Ok(()),
                    timeout_runtime::Phase::Fresh => {}
                    _ => return Err(-5),
                }
                configure(registry, view)
            })
            .map_err(|error| error.kernel)?
        })?
    }
}

fn initialize_timeout(
    mut view: device_software::View<'_>,
    current: &mut thread_state::Entry<'_>,
    services: &mut ThreadServices<UnavailableDiagnostics>,
) -> Result<(), i32> {
    let mut product = BuildProduct::current().map_err(|_| -95)?;
    view.initialize_timeout(current, &mut product, services)
        .map_err(|error| match error {
            timeout_runtime::Error::Parent(errno) => errno,
            timeout_runtime::Error::Service(status) => status_errno(status),
            _ => -5,
        })
}

/// Read-only GV100 registers logged for bring-up when the module parameter
/// asks for it: identity, interrupt and engine enables, PTIMER, the FIFO
/// configuration with its PBDMA runlist masks, the 64 device-info words, the
/// local memory range and the control and security words of the PMU, SEC2,
/// FECS and GPCCS Falcons. Each entry is a first offset and a word count.
static INVENTORY: [(u32, u32); 23] = [
    (0x0000_0000, 2),
    (0x0000_0a00, 1),
    (0x0000_0100, 2),
    (0x0000_0140, 2),
    (0x0000_0200, 1),
    (0x0000_1100, 1),
    (0x0000_1140, 1),
    (0x0000_9080, 1),
    (0x0000_9400, 1),
    (0x0000_9410, 1),
    (0x0008_8000, 4),
    (0x0000_2004, 1),
    (0x0000_2390, 16),
    (0x0002_2700, 64),
    (0x0010_0ce0, 1),
    (0x0010_a100, 1),
    (0x0010_a240, 1),
    (0x0008_7100, 1),
    (0x0008_7240, 1),
    (0x0040_9100, 1),
    (0x0040_9240, 1),
    (0x0041_a100, 1),
    (0x0041_a240, 1),
];

/// Diagnostic only. It performs no writes and is not part of initialization.
fn log_register_inventory(lease: &GpuLease) -> Result<(), i32> {
    let mut guard = unsafe { lease.lock_register_io() }?;
    for &(first, count) in INVENTORY.iter() {
        for index in 0..count {
            let offset = first + index * 4;
            let value = guard.read(offset)?;
            unsafe { nv_rs_hardware_inventory_log(guard.pci_token(), offset, value) };
        }
    }
    Ok(())
}

/// Read-only Kepler (`GK10x`) registers logged when `hardware_inventory=1`.
///
/// The 580.178.04 inventory table above describes a different register layout;
/// these reads settle the 470.256.02 REA questions against real silicon before
/// any Kepler write path exists: identity (`PMC_BOOT_0`/`PMC_BOOT_42` at
/// `0xa00`), PTOP topology (`0x22438` FBP count, `0x2243c` FBPA count,
/// `0x22554` FBPA override bitmap), candidate local-memory words (`0x100ce0`,
/// `0x1183a4`, broadcast `0x10f20c`, FBPA0/1 `0x11020c`/`0x11120c`), timer,
/// and the PMU/FECS/GPCCS/SEC2 Falcon control registers. Every access is a
/// single read.
static KEPLER_INVENTORY: [(u32, u32); 23] = [
    (0x0000_0000, 2),   // PMC_BOOT_0/1
    (0x0000_0a00, 1),   // PMC_BOOT_42 (Kepler identity word)
    (0x0000_00a8, 4),   // Maxwell-era 0xa8 block; unimplemented on GK107
    (0x0000_0140, 2),   // PMC_INTR_EN_0/1 (Kepler)
    (0x0000_0200, 1),   // PMC_ENABLE
    (0x0002_2430, 12),  // PTOP scalar topology block (0x22438 FBP, 0x2243c FBPA)
    (0x0002_2540, 8),   // PTOP 0x22548/0x22554 FBPA override bitmap
    (0x0002_1c00, 8),   // fuse block near 0x21c14 (Maxwell-only)
    (0x0010_0c00, 8),   // NV_PFB_CSTATUS/geometry candidates
    (0x0010_0ce0, 1),   // 470 `_nv030509rm` word (unimplemented on GK107)
    (0x0010_f20c, 1),   // Maxwell broadcast FBPA CSTATUS
    (0x0011_020c, 4),   // FBPA0 CSTATUS + following words
    (0x0011_83a4, 1),   // 470 `_nv030508rm` word (unimplemented on GK107)
    (0x0010_0800, 1),   // probe #2 FBPA enable candidate
    (0x0011_1200, 12),  // FBPA1 unit window: CSTATUS at 0x11120c
    (0x0000_9400, 4),   // PTIMER
    (0x0010_a100, 1),   // PMU FALCON_CPUCTL
    (0x0008_7100, 1),   // SEC2 FALCON_CPUCTL (unimplemented on GK107)
    (0x0040_9100, 1),   // FECS FALCON_CPUCTL
    (0x0041_a100, 1),   // GPCCS FALCON_CPUCTL
    (0x0002_2700, 64),  // NV_PTOP_DEVICE_INFO(0..0x3f)
    (0x0010_0c80, 1),   // PFB/MMU control word
    (0x0010_0cac, 2),   // PFB/MMU inherited words
];

/// Probe #2 strided sweep: `(first, stride, count)` words across the PFB
/// aperture and Falcon window candidates, read-only.
static KEPLER_INVENTORY_STRIDED: [(u32, u32, u32); 2] = [
    (0x0010_020c, 0x1000, 32),
    (0x0008_4100, 0x1000, 7),
];

/// Diagnostic only: read the Kepler register inventory. No write is made.
fn log_kepler_inventory(lease: &GpuLease) -> Result<(), i32> {
    let mut guard = unsafe { lease.lock_register_io() }?;
    for &(first, count) in KEPLER_INVENTORY.iter() {
        for index in 0..count {
            let offset = first + index * 4;
            let value = guard.read(offset)?;
            unsafe { nv_rs_hardware_inventory_log(guard.pci_token(), offset, value) };
        }
    }
    for &(first, stride, count) in KEPLER_INVENTORY_STRIDED.iter() {
        for index in 0..count {
            let offset = first + index * stride;
            let value = guard.read(offset)?;
            unsafe { nv_rs_hardware_inventory_log(guard.pci_token(), offset, value) };
        }
    }
    Ok(())
}

/// Diagnostic only. It performs no writes and is not part of initialization.
fn log_inventory(lease: &GpuLease) -> Result<(), i32> {
    log_register_inventory(lease)?;
    // Report whether the packed firmware container is installed and well
    // formed. Nothing is decoded or sent to the GPU here.
    let guard = unsafe { lease.lock_register_io() }?;
    let pci = guard.pci_token();
    drop(guard);
    let (error, records, bytes) = match unsafe { LoadedPack::request_gv100(pci) } {
        Ok(loaded) => match loaded.pack() {
            Ok(pack) => (0, pack.len(), loaded.size() as u32),
            Err(_) => (-22, 0, 0),
        },
        Err(firmware_pack::Error::Request(error)) => (error, 0, 0),
        Err(firmware_pack::Error::Format(_)) => (-22, 0, 0),
    };
    unsafe { nv_rs_hardware_inventory_firmware(pci, error, records, bytes) };
    Ok(())
}

struct McRegisters<'a>(&'a mut LockedGpuRegisters);
impl nv_rs_core::gpu::registers::RegisterIo for McRegisters<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}
impl mc_load::Io for McRegisters<'_> {
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
}

/// Note codes logged by the first-open hardware bring-up stages.
const NOTE_MC_RESET: u32 = 0x4d43_0003;
const NOTE_MC_RESET_ENABLE: u32 = 0x4d43_0004;
const NOTE_CE_PREBOND: u32 = 0x5343_0002;
const NOTE_RESET_DIAGNOSTIC: u32 = 0x4d43_00d0;
const NOTE_MC_LOAD: u32 = 0x4d43_0001;
/// The PMC enable word or the bus interrupt mask could not be written back
/// at the end of first-open teardown (or the registers could not be locked
/// for it): the value that PMC enable should have.
const NOTE_RESTORE_FAILED: u32 = 0x4d43_00fe;

/// Services of the first-open engine reset _nv043609rm for the unified
/// first-open stage path. The full reset reaches only the register, delay
/// and bus methods; the partial-reset callees have no provider here.
pub(crate) struct McReset<'a>(pub(crate) &'a mut LockedGpuRegisters);
impl McReset<'_> {
    fn note(&mut self, value: u32) {
        unsafe { nv_rs_bringup_note(self.0.pci_token(), NOTE_RESET_DIAGNOSTIC, value) };
    }
}
impl nv_rs_core::gpu::registers::RegisterIo for McReset<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}
impl bus_stage::Diagnostics for McReset<'_> {
    fn log(&mut self, _module: u32, location: u32) -> Result<(), NvStatus> {
        self.note(location);
        Ok(())
    }
    fn log_status(
        &mut self,
        _module: u32,
        location: u32,
        _status: NvStatus,
    ) -> Result<(), NvStatus> {
        self.note(location);
        Ok(())
    }
    fn log_bus_timeout(
        &mut self,
        _module: u32,
        location: u32,
        address: u32,
        detail: u32,
        _bit0: u32,
    ) -> Result<(), NvStatus> {
        self.note(location);
        self.note(address);
        self.note(detail);
        Ok(())
    }
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
    fn nv046747(&mut self, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
    fn nv046752(&mut self, _level: u32, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
}
/// The function at OBJBUS+220 uses none of these; StateLoad proper does, and
/// its providers (BAR2 instance block, system-memory flush, GPU+22c8 object)
/// do not exist yet.
impl bus_stage::LoadServices for McReset<'_> {
    fn nv030976(&mut self, _region: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_slot_5c8(&mut self, _region: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_1f80_slot_4e8(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bar2_instance_address(&mut self) -> Result<u64, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bar2_instance_aperture(&mut self) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv039553(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv036619(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_22c8_11d8_present(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv019282(&mut self, _id: u32, _byte: u8) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv019141(&mut self, _id: u32, _byte: u8) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}
impl mc_reset::Services for McReset<'_> {
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    /// Needs the FIFO engine table; only the partial reset asks for it.
    fn fifo_engine_reset_bit(
        &mut self,
        _descriptor: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    /// Needs the constructed timer object; only the partial reset calls it.
    fn timer_slot_180(&mut self, _argument: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    /// _nv018640rm on a bus object as its GV100 constructor leaves it: the
    /// function reads only the interrupt mask word at OBJBUS+668.
    fn bus_slot_220(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let state = bus_stage::State {
            bus_460: 0,
            bus_461: 0,
            bus_467: 0,
            bus_469: 0,
            bus_5e4: 0,
            bus_5e8: 0,
            bus_5f0: 0,
            bus_664: 0,
            bus_668: bus_stage::INTERRUPT_MASK_AT_CONSTRUCT,
            gpu_4dd8: 0,
            gpu_1ec0_4384: 0,
        };
        let (_, status) = bus_stage::load_slot_220(self, state)?;
        Ok(ExecutedStatus::completed(status))
    }
    fn log_status(
        &mut self,
        _module: u32,
        location: u32,
        _status: NvStatus,
    ) -> Result<(), NvStatus> {
        self.note(location);
        Ok(())
    }
    fn nv046747(&mut self, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(line);
        Ok(())
    }
}
const NOTE_TIMER_INIT: u32 = 0x544d_0001;
const NOTE_TIMER_DIAGNOSTIC: u32 = 0x544d_00d0;

struct TimerInit<'a> {
    registers: &'a mut LockedGpuRegisters,
    clock: crate::clock::LinuxClock,
}
impl nv_rs_core::gpu::registers::RegisterIo for TimerInit<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl timer_init::Io for TimerInit<'_> {
    fn system_time(&mut self) -> Result<timer_init::SystemTime, NvStatus> {
        Ok(self.clock.system_time())
    }
    fn diagnostic(&mut self, event: timer_init::Diagnostic) -> Result<(), NvStatus> {
        let value = match event {
            timer_init::Diagnostic::ControlMessage4e => 0x4e,
            timer_init::Diagnostic::ControlMessage50 => 0x50,
            timer_init::Diagnostic::Assertion50 => 0x1050,
        };
        unsafe { nv_rs_bringup_note(self.registers.pci_token(), NOTE_TIMER_DIAGNOSTIC, value) };
        Ok(())
    }
}

/// GV100 timer StateInitLocked _nv059663rm. The timer object is not
/// constructed here: its byte 24e is the value the GV100 property initializer
/// _nv005844rm selects (clear) and its busy word starts at zero as the
/// original constructor leaves it.
fn timer_init_locked(lease: &GpuLease, guard: &mut LockedGpuRegisters) -> Result<NvStatus, i32> {
    let selection = unsafe {
        device_software::with(lease, guard, |view| {
            view.parent.with_image(|image| timer_init::Selection {
                gpu_90b: image[0x90b] != 0,
                timer_24e: false,
                gpu_998: image[0x998] != 0,
                gpu_69e4: u32::from_le_bytes([
                    image[0x69e4],
                    image[0x69e5],
                    image[0x69e6],
                    image[0x69e7],
                ]),
                gpu_e01: image[0xe01] != 0,
            })
        })
    }
    .map_err(|error| error.kernel)??;
    let mut state = timer_init::InitState::from_owner(0);
    let mut io = TimerInit {
        registers: guard,
        clock: crate::clock::LinuxClock,
    };
    timer_init::initialize_locked(&mut io, &mut state, &selection)
        .map(|executed| executed.status())
        .map_err(status_errno)
}

/// Note codes of the BAR2 bring-up level.
const NOTE_BAR2_STAGE: u32 = 0x4232_0001;
const NOTE_BAR2_BLOCK: u32 = 0x4232_0002;
const NOTE_BAR2_SELF_MAP: u32 = 0x4232_0003;
const NOTE_BAR2_PRAMIN: u32 = 0x4232_0004;
const NOTE_BAR2_VERIFY: u32 = 0x4232_0005;
const NOTE_BAR2_TEARDOWN: u32 = 0x4232_0006;

/// Placement notes. 0x10 to 0x17 carry the register words the placement is
/// computed from, in the order of `placement_register`; the fault-buffer
/// words are the value of the last read.
const NOTE_PLACEMENT_INPUT: u32 = 0x4232_0010;
const NOTE_PLACEMENT_CLASS: u32 = 0x4232_0018;
const NOTE_PLACEMENT_HIDDEN_LIMIT: u32 = 0x4232_0020;
/// Addresses are noted in 4 KiB pages.
const NOTE_PLACEMENT_RESERVED_BASE: u32 = 0x4232_0021;
const NOTE_PLACEMENT_RESERVED_SIZE: u32 = 0x4232_0022;
const NOTE_PLACEMENT_COMPTAG_STORE: u32 = 0x4232_0023;
const NOTE_PLACEMENT_MMU_READ_PAGE: u32 = 0x4232_0024;
const NOTE_PLACEMENT_MMU_WRITE_PAGE: u32 = 0x4232_0025;
const NOTE_PLACEMENT_FLUSH_PAGE: u32 = 0x4232_0026;
const NOTE_PLACEMENT_TEST_PAGE: u32 = 0x4232_0027;
const NOTE_PLACEMENT_WPR_SIZED: u32 = 0x4232_0028;
/// Base of the internal heap region with the cross-object sizes taken as
/// zero, which is the highest base the original can have.
const NOTE_PLACEMENT_INTERNAL_BASE: u32 = 0x4232_0029;
const NOTE_PLACEMENT_REFUSAL: u32 = 0x4232_002f;
/// Refusal reasons of the placement (value of `NOTE_PLACEMENT_REFUSAL`).
const REFUSAL_NOT_3D_CONTROLLER: u32 = 1;
const REFUSAL_REGISTER_WORD: u32 = 2;
/// Detail: `placement_error_code`.
const REFUSAL_PLACEMENT: u32 = 3;
/// The placement registers in note order. A match and not a table: the
/// module must not reference statics through the GOT.
const fn placement_register(index: usize) -> u32 {
    match index {
        0 => placement::FRAMEBUFFER_RANGE,
        1 => placement::ACCESS_COUNTER_ENTRIES,
        2 => FAULT_BUFFER_0_SIZE,
        3 => FAULT_BUFFER_1_SIZE,
        4 => placement::FIFO_CHANNELS,
        5 => placement::COPY_ENGINE_0_CAPABILITIES,
        6 => placement::LTC_GEOMETRY,
        _ => placement::LTC_COUNT,
    }
}
const FAULT_BUFFER_0_SIZE: u32 = 0x10_0e34;
const FAULT_BUFFER_1_SIZE: u32 = 0x10_0e48;
/// PCI configuration word 8 (revision and class code) in the BAR0 mirror.
const PCI_CLASS_REGISTER: u32 = 0x8_8008;
const PRAMIN_WINDOW_REGISTER: u32 = 0x1700;

struct Bar2Io<'a> {
    registers: &'a mut LockedGpuRegisters,
    default_us: u32,
    deadline_ns: u64,
}
impl bar2_setup::Io for Bar2Io<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::read32(self.registers, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::write32(self.registers, offset, value)
    }
    fn bar2_read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        crate::bar2_io::read32(self.registers.pci_token(), offset)
    }
    fn bar2_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        crate::bar2_io::write32(self.registers.pci_token(), offset, value)
    }
    /// The mapping is uncached, so stores are not buffered.
    fn write_combine_flush(&mut self) {}
    fn timeout_start(&mut self, _wait: bar2_setup::Wait) {
        self.deadline_ns = crate::clock::LinuxClock
            .monotonic_ns()
            .saturating_add(u64::from(self.default_us) * 1000);
    }
    fn timeout_check(&mut self, _wait: bar2_setup::Wait) -> NvStatus {
        if crate::clock::LinuxClock.monotonic_ns() < self.deadline_ns {
            NvStatus::OK
        } else {
            bar2_setup::TIMEOUT
        }
    }
    /// The memory system's level-2 cache service (_nv041683rm) is not
    /// implemented, so the pattern test stops at its first use.
    fn l2_invalidate_evict(&mut self, _flags: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

/// Register access of the placement chain. It remembers the first and the
/// last value read from each placement register.
struct PlacementIo<'a> {
    registers: &'a mut LockedGpuRegisters,
    first: [Option<u32>; 8],
    last: [u32; 8],
}
impl nv_rs_core::gpu::registers::RegisterIo for PlacementIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = nv_rs_core::gpu::registers::RegisterIo::read32(self.registers, offset)?;
        let mut index = 0;
        while index < 8 {
            if placement_register(index) == offset {
                self.first[index].get_or_insert(value);
                self.last[index] = value;
            }
            index += 1;
        }
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        nv_rs_core::gpu::registers::RegisterIo::write32(self.registers, offset, value)
    }
}
impl nv_rs_core::gpu::gmmu_fault_buffer_size::Services for PlacementIo<'_> {
    /// Only the rewrite form of _nv040937rm logs; its predicates are clear here.
    fn log(&mut self, _module: u32, _location: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv046745(&mut self, _line: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

fn placement_error_code(error: placement::Error) -> u32 {
    match error {
        placement::Error::Asserted(line) => 0x1000_0000 | line,
        placement::Error::Status(status) => 0x2000_0000 | status,
        placement::Error::Levels(error) => 0x3000_0000 | (bar2_error_code(error) & 0xff),
        placement::Error::Regions => 0x4000_0000,
        placement::Error::NoSpace => 0x5000_0000,
        placement::Error::Capacity => 0x6000_0000,
        placement::Error::Foreign => 0x7000_0000,
        placement::Error::Register(status) => 0x8000_0000 | status.0,
    }
}

/// The first-open placement from the registers of this board, read in the
/// original order: LTC count and framebuffer range (region table,
/// _nv043988rm), LTC geometry (_nv045238rm), then the hidden-range chain of
/// _nv039316rm, which also rewrites the two fault-buffer size registers with
/// bit 30 set as _nv040937rm does. Those two registers are written back
/// afterwards if that changed them.
///
/// Refused, with the reason noted: a board whose PCI base/sub-class is neither
/// 3D controller (`0x030200`, headless Tesla V100) nor VGA controller
/// (`0x030000`, display-equipped Quadro GV100 / TITAN V), a register word with
/// the PRI error signature, and every input for which the original asserts or
/// fails. On `0x030000` boards with display not fused off (`0x21c04` bit 0 == 0),
/// `first_open_with_display` adds the 64 KiB `DisplayInstanceMemory` prefix
/// (`_nv037477rm`), any active `VGA_WORKSPACE_BASE` (`0x625f04`) reservation
/// (`_nv060370rm` / `_nv044084rm`), and the 4-head ISO internal-heap
/// reservation (`_nv043815rm`).
/// Assumed and not checked here: no registry override of the original
/// (RMBug1848110War, RMBar2ApertureSizeMB, RMSetMmuDummyPageSize,
/// OverrideFbSize, instance-location overrides), the GV100 defaults of the
/// objects this path does not construct (`HiddenConfig::GV100_FIRST_OPEN`),
/// and no retired page inside the top of the internal heap region.
#[inline(never)]
fn compute_placement(
    guard: &mut LockedGpuRegisters,
    verified_display: Option<placement::VerifiedDisplayClass>,
) -> Result<placement::Placement, i32> {
    let pci = guard.pci_token();
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let refuse = |reason, detail| {
        note(NOTE_PLACEMENT_REFUSAL, reason);
        note(NOTE_PLACEMENT_REFUSAL, detail);
        note(NOTE_BAR2_STAGE, 0xffff_0001);
        Err(-95)
    };
    let verified = match verified_display {
        Some(v) => v,
        None => match placement::verify_vga_display_class(guard.read(PCI_CLASS_REGISTER), || {
            guard.read(placement::DISPLAY_FUSE)
        }) {
            Ok(v) => v,
            Err(placement::DisplayVerifyError::BadRegisterWord(reg)) => {
                return refuse(REFUSAL_REGISTER_WORD, reg);
            }
            Err(placement::DisplayVerifyError::Io { errno, .. }) => return Err(errno),
        },
    };
    let class = verified.pci_class;
    note(NOTE_PLACEMENT_CLASS, class);
    let base_class = class >> 8;
    if base_class != 0x03_0200 && base_class != 0x03_0000 {
        return refuse(REFUSAL_NOT_3D_CONTROLLER, class);
    }
    // Reuse the VGA display classification verified during pre_init before mc_reset /
    // mc_load ran so display-aware placement is always consistent with PDISP state.
    let (display, vga_workspace) = match verified.vga_display_present {
        Some(true) => {
            let vga = guard.read(placement::VGA_WORKSPACE_BASE)?;
            if vga == u32::MAX || vga >> 20 == 0xbad {
                return refuse(REFUSAL_REGISTER_WORD, placement::VGA_WORKSPACE_BASE);
            }
            (Some(placement::DisplayReservation::GV100), Some(vga))
        }
        Some(false) | None => (None, None),
    };
    let mut io = PlacementIo {
        registers: guard,
        first: [None; 8],
        last: [0; 8],
    };
    let read = |io: &mut PlacementIo, offset| {
        nv_rs_core::gpu::registers::RegisterIo::read32(io, offset).map_err(|_| -5)
    };
    let ltc_count = read(&mut io, placement::LTC_COUNT)?;
    let framebuffer_range = read(&mut io, placement::FRAMEBUFFER_RANGE)?;
    let ltc_geometry = read(&mut io, placement::LTC_GEOMETRY)?;
    let hidden =
        placement::hidden_aperture_bytes(&mut io, placement::HiddenConfig::GV100_FIRST_OPEN);
    let (first, last) = (io.first, io.last);
    // _nv040937rm leaves bit 30 set; this path leaves the registers as found.
    let mut index = 2;
    while index < 4 {
        if let Some(found) = first[index] {
            if found != last[index] {
                guard.write(placement_register(index), found)?;
            }
        }
        index += 1;
    }
    // A read the PRI hub rejected returns 0xbadXXXXX.
    let mut rejected = None;
    let mut index = 0;
    while index < 8 {
        note(NOTE_PLACEMENT_INPUT + index as u32, last[index]);
        if first[index].is_some() && last[index] >> 20 == 0xbad && rejected.is_none() {
            rejected = Some(placement_register(index));
        }
        index += 1;
    }
    if let Some(register) = rejected {
        return refuse(REFUSAL_REGISTER_WORD, register);
    }
    let computed = hidden.and_then(|hidden_bytes| {
        placement::first_open_with_display(
            placement::Inputs {
                framebuffer_range,
                hidden_bytes,
                ltc_geometry,
                ltc_count,
                workaround: false,
                attribute_bytes: 0,
                other_heap_bytes: 0,
            },
            display,
            vga_workspace,
        )
    });
    let computed = match computed {
        Ok(computed) => computed,
        Err(error) => return refuse(REFUSAL_PLACEMENT, placement_error_code(error)),
    };
    let pages = |address: u64| (address >> 12) as u32;
    note(
        NOTE_PLACEMENT_HIDDEN_LIMIT,
        computed.ranges.hidden_limit as u32,
    );
    note(NOTE_PLACEMENT_RESERVED_BASE, pages(computed.reserved_base));
    note(NOTE_PLACEMENT_RESERVED_SIZE, computed.reserved_size as u32);
    note(
        NOTE_PLACEMENT_COMPTAG_STORE,
        computed.comptag_store.map_or(0, pages),
    );
    note(NOTE_PLACEMENT_MMU_READ_PAGE, pages(computed.mmu_read_page));
    note(
        NOTE_PLACEMENT_MMU_WRITE_PAGE,
        pages(computed.mmu_write_page),
    );
    note(NOTE_PLACEMENT_FLUSH_PAGE, pages(computed.flush_page));
    note(NOTE_PLACEMENT_TEST_PAGE, pages(computed.test_page));
    note(
        NOTE_PLACEMENT_WPR_SIZED,
        computed.later_wpr_sized_request.map_or(0xffff_ffff, pages),
    );
    note(NOTE_PLACEMENT_INTERNAL_BASE, pages(computed.internal_base));
    Ok(computed)
}

fn bar2_error_code(error: bar2_setup::Error) -> u32 {
    match error {
        bar2_setup::Error::Unsupported => 1,
        bar2_setup::Error::Layout => 2,
        bar2_setup::Error::Address => 3,
        bar2_setup::Error::Window(_) => 4,
        bar2_setup::Error::Verify(_) => 5,
        bar2_setup::Error::Register(status) => 0x1000_0000 | status.0,
        bar2_setup::Error::Timeout(wait) => 0x2000_0000 | wait.line(),
        bar2_setup::Error::Wait(wait, _) => 0x3000_0000 | wait.line(),
        bar2_setup::Error::Cache(status) => 0x5000_0000 | status.0,
    }
}

/// Levels 5 to 9 when they run with BAR2 bound, and their results.
struct Upper<'a> {
    firmware: Option<&'a Result<LoadedPack, crate::firmware_pack::Error>>,
    /// The level asked for: 7, 8 or 9.
    level: u32,
    /// Whether `upper_levels` was reached.
    ran: bool,
    nvdec: Option<Result<(), i32>>,
    fifo: Option<Result<(), i32>>,
    graphics: Option<Result<(), i32>>,
    acr: Option<Result<(), i32>>,
    pmu: Option<Result<(), i32>>,
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
}

/// Levels 5 and 6 inside the BAR2 step, with level 7, level 8 or level 9.
///
/// Level 7 runs Graphics InitLocked, StateLoad and StateUnload
/// (`gr_bringup`) between the host load and the host unload of level 6, on
/// the heap as level 6 has it alone. No ACR routine is called at level 7.
///
/// Level 8 is the ACR level and does not run the Graphics level: the
/// requests the original makes before the runlist buffers come first on the
/// heap model (`acr_bringup::place_first`); when they cannot be made, level 6
/// runs on the heap as it does alone and level 8 refuses.
///
/// Level 9 places the same requests and then runs the ACR level between the
/// host load and the host unload of level 6, with `pmu_bringup` inside it
/// between the ACR load and the ACR unload: the host stays loaded and the
/// regions stay set while Graphics is loaded and the firmware processors are
/// started, as in the original.
#[inline(never)]
fn upper_levels(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    plan: &bar2_setup::Plan,
    computed: &placement::Placement,
    upper: &mut Upper<'_>,
) -> Option<bar1_bringup::RuntimeRetirement> {
    let pci = guard.pci_token();
    upper.ran = true;
    let acr = upper.level >= 8;
    let top_not_run = |pci| {
        if acr {
            acr_bringup::not_run(pci);
            if upper.level >= 9 {
                pmu_bringup::not_run(pci);
            }
        } else {
            gr_bringup::not_run(pci);
        }
    };
    let Some(firmware) = upper.firmware else {
        top_not_run(pci);
        return None;
    };
    let nvdec = nvdec_bringup::run(lease, guard, firmware);
    upper.nvdec = Some(nvdec.map(|_| ()));
    let Ok(nvdec_present) = nvdec else {
        unsafe { nv_rs_bringup_note(pci, fifo_bringup::NOTE_STAGE, fifo_bringup::STAGE_NOT_RUN) };
        top_not_run(pci);
        return None;
    };
    let mut heap = computed.heap_after_test().ok();
    if !acr {
        let mut graphics = gr_bringup::Level::new(lease, firmware, computed);
        let fifo = fifo_bringup::run(lease, guard, heap, Some(&mut graphics));
        upper.fifo = Some(fifo.map(|_| ()));
        // The host load did not complete, so the level was not called.
        upper.graphics = Some(graphics.result.unwrap_or_else(|| {
            gr_bringup::not_run(pci);
            Err(-95)
        }));
        return None;
    }
    let mut placed = None;
    if let Some((after, first)) = heap
        .as_ref()
        .and_then(|model| acr_bringup::place_first(pci, model, nvdec_present))
    {
        heap = Some(after);
        placed = Some(first);
    }
    if upper.level >= 9 {
        let mut level = pmu_bringup::Level {
            lease,
            firmware,
            plan,
            computed,
            placed,
            acr: None,
            result: None,
            runtime_retirement: None,
            skip_reset: None,
            falcons_started: false,
        };
        let fifo = fifo_bringup::run(lease, guard, heap, Some(&mut level));
        upper.fifo = Some(fifo.map(|_| ()));
        level.post_unload(guard);
        // Without a completed host load neither level was called.
        upper.acr = Some(level.acr.unwrap_or_else(|| {
            acr_bringup::not_run(pci);
            Err(-95)
        }));
        upper.pmu = Some(level.result.unwrap_or_else(|| {
            pmu_bringup::not_run(pci);
            Err(-95)
        }));
        return level.runtime_retirement;
    }
    let fifo = fifo_bringup::run(lease, guard, heap, None);
    upper.fifo = Some(fifo.map(|_| ()));
    match fifo {
        Ok(after) => {
            upper.acr = Some(acr_bringup::run(
                lease,
                guard,
                firmware,
                plan,
                computed.comptag_store,
                after,
                placed,
                None,
            ));
        }
        Err(_) => acr_bringup::not_run(pci),
    }
    None
}

/// Bring-up level 4: the BAR2 part of the GV100 KernelBus InitLocked body
/// (_nv039592rm) on the placement computed from this board's registers
/// (`compute_placement`), a read of the first page-directory words through
/// the new BAR2 mapping and through PRAMIN, then the unbind tail and the
/// saved window. Framebuffer words it wrote stay written. On success it
/// returns the heap model after the test page was released, from which a
/// later level places its own requests.
///
/// With `upper`, levels 5 to 8 run while the space is bound, between the
/// read-back diagnostics and the unbind tail, as the original has BAR2 bound
/// from KernelBus InitLocked on. The register accesses of each level are the
/// same either way.
///
/// With `bar1` (module parameter `bringup_bar1`), the BAR1 option
/// (`bar1_bringup::run`) follows while the space is still bound, and its
/// result is stored there. Without it no BAR1 access is made and the
/// function is as it was for levels 4 to 9.
#[inline(never)]
fn bar2_diag_verify(
    pci: *mut core::ffi::c_void,
    io: &mut Bar2Io<'_>,
    window: &mut pramin::Window,
    plan: &bar2_setup::Plan,
) {
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let offset = plan.page_levels_va() as u32;
    for word in [offset, offset + 4] {
        match bar2_setup::Io::bar2_read32(io, word) {
            Ok(value) => note(NOTE_BAR2_SELF_MAP, value),
            Err(status) => note(NOTE_BAR2_SELF_MAP, 0x8000_0000 | status.0),
        }
    }
    let directory = plan.page_directory();
    let through_pramin =
        bar2_setup::Io::write32(io, PRAMIN_WINDOW_REGISTER, (directory >> 16) as u32).and_then(
            |()| {
                let low = bar2_setup::Io::read32(io, 0x70_0000 + (directory & 0xffff) as u32)?;
                let high = bar2_setup::Io::read32(io, 0x70_0004 + (directory & 0xffff) as u32)?;
                Ok((low, high))
            },
        );
    match through_pramin {
        Ok((low, high)) => {
            note(NOTE_BAR2_PRAMIN, low);
            note(NOTE_BAR2_PRAMIN, high);
        }
        Err(status) => note(NOTE_BAR2_PRAMIN, 0x8000_0000 | status.0),
    }
    *window = pramin::Window::new();
    let verified = bar2_setup::set_default_window(io, window, plan)
        .and_then(|()| bar2_setup::verify(io, window, plan));
    note(
        NOTE_BAR2_VERIFY,
        match verified {
            Ok(()) => 0,
            Err(error) => bar2_error_code(error),
        },
    );
}

#[inline(never)]
fn bar2_setup_run(
    pci: *mut core::ffi::c_void,
    io: &mut Bar2Io<'_>,
    window: &mut pramin::Window,
    plan: &bar2_setup::Plan,
) -> Result<(), bar2_setup::Error> {
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let mut outcome = bar2_setup::set_default_window(io, window, plan);
    note(NOTE_BAR2_STAGE, 0x0001_0000 | u32::from(outcome.is_err()));
    if outcome.is_ok() {
        outcome = bar2_setup::setup_gpu_va_space(io, window, plan);
        note(NOTE_BAR2_STAGE, 0x0002_0000 | u32::from(outcome.is_err()));
    }
    if outcome.is_ok() {
        outcome = bar2_setup::commit(io, window, plan);
        note(NOTE_BAR2_STAGE, 0x0003_0000 | u32::from(outcome.is_err()));
    }
    outcome
}

pub(super) fn bar1_diagnostic_status(
    bar2_setup: Result<(), bar2_setup::Error>,
    runtime_retirement: Result<(), i32>,
) -> Result<(), i32> {
    bar2_setup.map_err(|_| -95).and(runtime_retirement)
}

fn finish_stage_teardown(
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
    teardown: impl FnOnce() -> Result<(), i32>,
) -> Result<(), i32> {
    let teardown_result = teardown();
    if let Some(retirement) = runtime_retirement {
        return retirement.startup.and(Err(retirement.error));
    }
    teardown_result
}

#[inline(never)]
fn bar2_bringup(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    verified_display: Option<placement::VerifiedDisplayClass>,
    upper: Option<&mut Upper<'_>>,
    bar1: Option<&mut Option<Result<(), i32>>>,
) -> Result<Option<placement::InternalHeap<4>>, i32> {
    let pci = guard.pci_token();
    let note = |code, value| unsafe { nv_rs_bringup_note(pci, code, value) };
    let default_us = unsafe {
        device_software::with(lease, guard, |mut view| {
            view.with_timeout_data(|data| data.default_us)
        })
    }
    .map_err(|error| error.kernel)?
    .map_err(|_| -95)?;
    let computed = compute_placement(guard, verified_display)?;
    let saved_window = guard.read(PRAMIN_WINDOW_REGISTER)?;
    let inputs = bar2_setup::Inputs {
        visible_limit: computed.ranges.visible_limit,
        hidden_base: computed.ranges.hidden_base,
        hidden_limit: computed.ranges.hidden_limit,
        rm_aperture_limit: placement::DEFAULT_RM_APERTURE_LIMIT,
        // `bar2_setup::Plan` places [BAR1_inst, BAR2_inst, PD, PT] starting at
        // `reserved_base`. On display-enabled GV100 SKUs, DisplayInstanceMemory
        // precedes BAR1_inst inside `[computed.reserved_base .. bar1_instance_block())`;
        // on headless Tesla V100 `layout.bar1_instance == 0` so this is identical.
        reserved_base: computed.bar1_instance_block(),
        // _nv039600rm: MemoryManager+830 megabytes less 1 MiB.
        default_window: (computed.megabytes << 20) - 0x10_0000,
        flush_page: computed.flush_page,
        verify_page: computed.test_page,
    };
    let plan = match bar2_setup::Plan::new(inputs) {
        Ok(plan) => plan,
        Err(error) => {
            note(NOTE_BAR2_STAGE, 0xffff_0002);
            note(NOTE_BAR2_STAGE, bar2_error_code(error));
            return Err(-95);
        }
    };
    let mapped = unsafe { nv_rs_pci_bar2_map(pci, plan.bar2_mapping_bytes()) };
    if mapped != 0 {
        note(NOTE_BAR2_STAGE, 0xffff_0003);
        return Err(mapped);
    }
    let mut window = pramin::Window::new();
    let mut io = Bar2Io {
        registers: guard,
        default_us,
        deadline_ns: 0,
    };
    let outcome = bar2_setup_run(pci, &mut io, &mut window, &plan);
    if let Err(error) = outcome {
        note(NOTE_BAR2_STAGE, bar2_error_code(error));
    }
    if let Ok(block) = bar2_setup::Io::read32(&mut io, 0x1714) {
        note(NOTE_BAR2_BLOCK, block);
    }
    if outcome.is_ok() {
        bar2_diag_verify(pci, &mut io, &mut window, &plan);
    }
    let runtime_retirement = match (upper, &outcome) {
        (Some(upper), Ok(())) => {
            upper.runtime_retirement = upper_levels(lease, guard, &plan, &computed, upper);
            upper.runtime_retirement
        }
        _ => None,
    };
    if let Some(bar1) = bar1 {
        let retired = runtime_retirement.map_or(Ok(()), |retirement| Err(retirement.error));
        *bar1 = Some(match bar1_diagnostic_status(outcome, retired) {
            Ok(()) => bar1_bringup::run(guard, &plan, &computed, default_us),
            Err(error) => {
                bar1_bringup::not_run(pci);
                Err(error)
            }
        });
    }
    teardown_bar2(guard, default_us, saved_window, &mut window, &plan, runtime_retirement)?;
    outcome.map_err(|_| -5)?;
    Ok(computed.heap_after_test().ok())
}

#[inline(never)]
fn teardown_bar2(
    guard: &mut LockedGpuRegisters,
    default_us: u32,
    saved_window: u32,
    window: &mut pramin::Window,
    plan: &bar2_setup::Plan,
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    let mut io = Bar2Io {
        registers: guard,
        default_us,
        deadline_ns: 0,
    };
    let torn_down = if runtime_retirement.is_some() {
        bar2_setup::unbind_checked(&mut io)
    } else {
        bar2_setup::teardown(&mut io, window, plan)
    };
    let status = torn_down.map_or_else(bar2_error_code, |()| 0);
    unsafe {
        nv_rs_bringup_note(pci, NOTE_BAR2_TEARDOWN, status);
        nv_rs_pci_bar2_unmap(pci);
    }
    let restored = guard.write(PRAMIN_WINDOW_REGISTER, saved_window);
    #[cfg(not(nv_rs_edu_guest))]
    if let (Ok(()), Some(retirement)) = (torn_down, runtime_retirement) {
        unsafe { crate::rmapi_node::confirm_runtime_bar2_disabled(retirement.slot) };
    }
    restored.and(torn_down.map_err(|_| -5))
}

/// Unified owner of the GPU lock interval and hardware bring-up stages for
/// the unicast first-open stage wrappers (`stage::pre_init` / `_nv031503rm`,
/// `stage::init` / `_nv031501rm`, `stage::load` / `_nv031502rm`) and teardown.
///
/// The original takes every GPU lock for the INIT module. This owner takes
/// the selected GPU's operation mutex while the caller holds the RM API lock.
///
/// `level == 0` keeps the default no-write gate: `stage::pre_init` runs the
/// retained GPU image sanity check and stops at `state_pre_init` with
/// `NvStatus::NOT_SUPPORTED` (`-EOPNOTSUPP`), performing zero register writes.
///
/// `level >= 1` (selected by `bringup=1..=9` or `runtime_engines=1` which sets
/// `level = 9`) executes the real GV100 hardware bring-up stages through the
/// faithful unicast stage pipeline:
/// - `stage::pre_init` (`_nv031503rm`): sanity gate, cold-POST VBIOS PMU
///   Devinit (`_nv031121rm` / `_nv000283rm`) on the normal path when scratch
///   0 bit 0 and `0x2240c` bit 1 are both clear,
///   PMC/BUS register save, and pre-stage engine reset (`_nv043609rm`,
///   level >= 3).
/// - `stage::init` (`_nv031501rm`): `OBJMC` engine enable (`mc_load::load`)
///   and `OBJTMR` `StateInitLocked` (`timer_init_locked`, level >= 2).
/// - `stage::load` (`_nv031502rm`): `KernelBus` BAR2 setup (`bar2_bringup`,
///   level >= 4), Levels 5–9 (`nvdec_bringup`, `fifo_bringup`, `gr_bringup` +
///   golden GR context, `acr_bringup`, `pmu_bringup` + SEC2/FECS/GPCCS),
///   `bar1_bringup` (when `bringup_bar1=1` or persistent `run_runtime_hold`
///   when `runtime_engines=1`), reverse-order engine unload, and the faithful
///   `stage::load` tail (`gpu_e01`, `nv038618`, `gpu_4de7_and_52f9`,
///   `link_encryption`, `attach_mask`, `set_system_encryption`,
///   `record_init_status`).
/// - `teardown()`: optional post-bring-up inventory pass, unconditional
///   `PMC_ENABLE` / `BUS_INTR_EN_0` restore, and ACR WPR region check.
struct StageOwner<'a> {
    lease: &'a GpuLease,
    guard: Option<LockedGpuRegisters>,
    firmware: Option<Result<LoadedPack, firmware_pack::Error>>,
    level: u32,
    runtime: bool,
    inventory: bool,
    bar1_option: bool,
    pci_token: *mut core::ffi::c_void,
    probed_gpu: stage::ProbedGpu,
    verified_display: Option<placement::VerifiedDisplayClass>,
    gpu_1f70_190a: Option<bool>,
    gpu_52fc: bool,
    gpu_6d29: bool,
    gpu_e01: bool,
    gpu_4de7_and_52f9: bool,
    system_encryption: bool,
    saved_regs: Option<(u32, u32)>,
    mc_reset_status: Option<Result<NvStatus, NvStatus>>,
    mc_load_status: Option<Result<NvStatus, NvStatus>>,
    timer_status: Option<Result<NvStatus, i32>>,
    bar2_result: Option<Result<Option<placement::InternalHeap<4>>, i32>>,
    nvdec_result: Option<Result<(), i32>>,
    fifo_result: Option<Result<(), i32>>,
    graphics_result: Option<Result<(), i32>>,
    acr_result: Option<Result<(), i32>>,
    pmu_result: Option<Result<(), i32>>,
    runtime_retirement: Option<bar1_bringup::RuntimeRetirement>,
    bar1_result: Option<Result<(), i32>>,
    upper_ran: bool,
    stage_errno: Option<i32>,
    #[cfg(test)]
    cold_post_override: Option<fn() -> Result<(), i32>>,
}

#[cfg(test)]
static PRE_INIT_CONTINUED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static PRE_INIT_DEVINIT_ENTERED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(test)]
static FIRST_OPEN_INIT_LOAD: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

fn run_pre_init_devinit(
    progress: crate::gpu::DevinitProgress,
    stage_errno: &mut Option<i32>,
    cold_post: impl FnOnce() -> Result<(), i32>,
) -> Result<(), NvStatus> {
    if progress == crate::gpu::DevinitProgress::DmaRetained {
        *stage_errno = Some(-5);
        return Err(NvStatus(0x40));
    }
    if let Err(error) = cold_post() {
        *stage_errno = Some(error);
        Err(NvStatus(0x40))
    } else {
        Ok(())
    }
}

fn run_init_load_after_pre_init(
    level: u32,
    pre_init: Result<NvStatus, NvStatus>,
    run: impl FnOnce(),
) {
    if level >= 1 && pre_init == Ok(NvStatus::OK) {
        run();
    }
}

impl<'a> StageOwner<'a> {
    fn new(
        lease: &'a GpuLease,
        firmware: Option<Result<LoadedPack, firmware_pack::Error>>,
        level: u32,
        runtime: bool,
        inventory: bool,
        bar1_option: bool,
    ) -> Self {
        Self {
            lease,
            guard: None,
            firmware,
            level,
            runtime,
            inventory,
            bar1_option,
            pci_token: core::ptr::null_mut(),
            probed_gpu: stage::ProbedGpu {
                gpu_id: 0,
                init_attempted: false,
                init_status: NvStatus::OK,
            },
            verified_display: None,
            gpu_1f70_190a: None,
            gpu_52fc: false,
            gpu_6d29: false,
            gpu_e01: false,
            gpu_4de7_and_52f9: false,
            system_encryption: false,
            saved_regs: None,
            mc_reset_status: None,
            mc_load_status: None,
            timer_status: None,
            bar2_result: None,
            nvdec_result: None,
            fifo_result: None,
            graphics_result: None,
            acr_result: None,
            pmu_result: None,
            runtime_retirement: None,
            bar1_result: None,
            upper_ran: false,
            stage_errno: None,
            #[cfg(test)]
            cold_post_override: None,
        }
    }

    fn note_status(pci: *mut core::ffi::c_void, code: u32, status: Result<NvStatus, NvStatus>) {
        let value = match status {
            Ok(status) => status.0,
            Err(status) => 0x8000_0000 | status.0,
        };
        unsafe { nv_rs_bringup_note(pci, code, value) };
    }

    #[inline(never)]
    fn run_pre_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        self.pci_token = guard.pci_token();
        // Original _nv000790rm pre-stage order:
        // 1. PTIMER InitLocked (line 649) so PTIMER ticks for Devinit delays.
        // 2. Cold-POST via VBIOS PMU Devinit when the normal-path scratch-0
        //    and 0x2240c posted bits are both clear.
        // 3. Engine reset (_nv043609rm, step 15 A.4).
        run_pre_init_devinit(guard.devinit_progress().get(), &mut self.stage_errno, || {
            #[cfg(test)]
            PRE_INIT_DEVINIT_ENTERED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
            #[cfg(not(nv_rs_edu_guest))]
            {
            // Stock _nv060180rm normally reads scratch 0 (BAR0 0x1580) before
            // _nv000790rm tests 0x2240c. This mirrors only the live scratch
            // bit. On a later call after _nv059933rm sets OBJVBIOS+0x1728,
            // stock instead uses cached GPU+0x929: cached 1 with live bit 0
            // clear can make stock skip while this path launches; that cache
            // is set only after the first _nv000790rm gate, so this mismatch is
            // not reachable on ordinary first open. The display refinement
            // can only clear a live 1, so omitting it can only refuse where
            // stock launches. No hardware report has observed 0x1580 on a
            // cold card.
            let scratch0 = guard.read(nv_rs_core::gpu::acr_inputs::SCRATCH_BASE);
            let pre_devinit = guard.read(nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED);
            let verified_cold_reset =
                matches!(pre_devinit, Ok(w) if crate::gpu::is_verified_cold_reset_word(w));
            let needs_cold_post = crate::devinit_bringup::cold_post_required(
                scratch0,
                pre_devinit,
                guard.devinit_progress().get(),
            );
            if verified_cold_reset {
                guard.mark_gv100_verified_cold_reset_seen();
                guard.retire_gv100_recovery_after_verified_reset();
            }
            if needs_cold_post {
                let _ = timer_init_locked(self.lease, guard);
                #[cfg(test)]
                let cold_post = self.cold_post_override.map_or_else(
                    || crate::devinit_bringup::cold_post_if_needed(guard, self.firmware.as_ref()),
                    |post| post(),
                );
                #[cfg(not(test))]
                let cold_post =
                    crate::devinit_bringup::cold_post_if_needed(guard, self.firmware.as_ref());
                cold_post?;
            }
            Ok(())
            }
            #[cfg(nv_rs_edu_guest)]
            {
                Ok(())
            }
        })?;
        #[cfg(test)]
        PRE_INIT_CONTINUED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        let image_fields = unsafe {
            device_software::with(self.lease, guard, |view| {
                view.parent.with_image(|image| {
                    let word = |at: usize| {
                        u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
                    };
                    (
                        image[0x52fc] != 0,
                        image[0x6d29] != 0,
                        image[0xe01] != 0,
                        image[0x4de7] != 0 && image[0x52f9] != 0,
                        word(0xca4),
                        word(0x69e4),
                        word(0xdec),
                    )
                })
            })
        };
        let (gpu_52fc, gpu_6d29, gpu_e01, gpu_4de7_and_52f9, gpu_id, gpu_69e4, gpu_dec) =
            match image_fields {
                Ok(Ok(fields)) => fields,
                Ok(Err(errno)) => {
                    self.stage_errno = Some(errno);
                    return Err(NvStatus(0x40));
                }
                Err(error) => {
                    self.stage_errno = Some(error.kernel);
                    return Err(NvStatus(0x40));
                }
            };
        self.gpu_52fc = gpu_52fc;
        self.gpu_6d29 = gpu_6d29;
        self.gpu_e01 = gpu_e01;
        self.gpu_4de7_and_52f9 = gpu_4de7_and_52f9;
        self.probed_gpu.gpu_id = gpu_id;
        // On VGA-class GV100 boards with display not fused off (`0x21c04` bit 0 == 0),
        // stock 580.178.04 instantiates OBJDISP (`gpu+0x1f70`) with `+0x190a == 0`,
        // keeping `PMC_ENABLE` bit 30 (`PDISP`) enabled across `mc_reset` and `mc_load`.
        // Verify PCI class and (for VGA) display fuse once before mutating any engine
        // state, failing closed on unreadable/PRI-error registers so PDISP is never
        // cleared on a display-equipped board, and reuse the verified result in
        // `compute_placement`.
        #[cfg(not(nv_rs_edu_guest))]
        {
            let verified_display = match placement::verify_vga_display_class(
                guard.read(PCI_CLASS_REGISTER),
                || guard.read(placement::DISPLAY_FUSE),
            ) {
                Ok(v) => v,
                Err(err) => {
                    self.stage_errno = Some(err.errno());
                    return Err(NvStatus(0x40));
                }
            };
            self.verified_display = Some(verified_display);
            self.gpu_1f70_190a = verified_display.mc_gpu_1f70_190a();
        }
        let saved = match guard.read(mc_load::PMC_ENABLE) {
            Ok(v) => v,
            Err(errno) => {
                self.stage_errno = Some(errno);
                return Err(NvStatus(0x40));
            }
        };
        let saved_bus_mask = match guard.read(bus_stage::BUS_INTR_EN_0) {
            Ok(v) => v,
            Err(errno) => {
                self.stage_errno = Some(errno);
                return Err(NvStatus(0x40));
            }
        };
        self.saved_regs = Some((saved, saved_bus_mask));
        if self.level >= 3 && unsafe { nv_rs_runtime_engines() } {
            // CEs were left disabled with another PCE2LCE map (warm handoff, #134): bond the
            // bring-up record (#500) before they run. If it does not read back, stop here,
            // before the engine reset releases the CEs; teardown restores the saved
            // NV_PMC_ENABLE, which has every CE bit clear, so they stay held.
            // With nvlink=0 it still repairs a half-written map left by an earlier failed step.
            match nv_rs_core::gpu::nvlink_gv100::prebond_gv100_ce_pce2lce(guard, unsafe {
                nv_rs_nvlink_enabled()
            }) {
                Ok(false) => {}
                Ok(true) => unsafe { nv_rs_bringup_note(self.pci_token, NOTE_CE_PREBOND, 1) },
                Err(status) => {
                    unsafe { nv_rs_bringup_note(self.pci_token, NOTE_CE_PREBOND, 2) };
                    return Err(status);
                }
            }
        }
        if self.level >= 3 {
            let mut state = mc_reset::State {
                gpu_96c: 0,
                gpu_de8: 0,
                mc_1c0: 0,
                kernel_bif_2358: 0,
                intr_16d0: 0,
            };
            let reset = mc_reset::reset_engines(
                &mut McReset(guard),
                mc_reset::Inputs {
                    gpu_1f70_190a: self.gpu_1f70_190a,
                    gpu_52fc,
                    gpu_6d29,
                    gpu_2328_7f9: None,
                    gpu_69e4,
                    gpu_dec,
                },
                &mut state,
                mc_reset::EngineList::all(),
                0,
            );
            Self::note_status(self.pci_token, NOTE_MC_RESET, reset);
            unsafe { nv_rs_bringup_note(self.pci_token, NOTE_MC_RESET_ENABLE, state.gpu_de8) };
            self.mc_reset_status = Some(reset);
        }
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    #[inline(never)]
    fn run_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        let outcome = match self.mc_reset_status {
            None | Some(Ok(NvStatus::OK)) => mc_load::load(
                &mut McRegisters(guard),
                mc_load::Inputs {
                    gpu_1f70_190a: self.gpu_1f70_190a,
                    gpu_52fc: self.gpu_52fc,
                    gpu_6d29: self.gpu_6d29,
                },
            ),
            Some(Ok(status)) | Some(Err(status)) => Err(status),
        };
        Self::note_status(self.pci_token, NOTE_MC_LOAD, outcome);
        self.mc_load_status = Some(outcome);
        if self.level >= 2 && outcome == Ok(NvStatus::OK) {
            let timer = timer_init_locked(self.lease, guard);
            Self::note_status(
                self.pci_token,
                NOTE_TIMER_INIT,
                timer.map_err(|_| NvStatus::NOT_SUPPORTED),
            );
            self.timer_status = Some(timer);
        }
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    #[inline(never)]
    fn run_load(&mut self) -> Result<ExecutedStatus, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        let pci = self.pci_token;
        let outcome = self.mc_load_status.unwrap_or(Err(NvStatus::NOT_SUPPORTED));
        // Levels 7 to 9 keep BAR2 bound until their own end, so levels 5 and
        // up run inside the BAR2 step (`upper_levels`); otherwise they follow it.
        let mut upper = Upper {
            firmware: self.firmware.as_ref(),
            level: self.level,
            ran: false,
            nvdec: None,
            fifo: None,
            graphics: None,
            acr: None,
            pmu: None,
            runtime_retirement: None,
        };
        let mut bar1: Option<Result<(), i32>> = None;
        let bar2 = if self.level >= 4 && outcome == Ok(NvStatus::OK) {
            Some(bar2_bringup(
                self.lease,
                guard,
                self.verified_display,
                if self.level >= 7 {
                    Some(&mut upper)
                } else {
                    None
                },
                if self.bar1_option {
                    Some(&mut bar1)
                } else {
                    None
                },
            ))
        } else {
            if self.bar1_option {
                // The option needs the bound BAR2 space of level 4.
                bar1_bringup::not_run(pci);
                bar1 = Some(Err(-95));
            }
            None
        };
        let ran = upper.ran;
        let (upper_nvdec, upper_fifo, graphics, acr, pmu) = (
            upper.nvdec,
            upper.fifo,
            upper.graphics,
            upper.acr,
            upper.pmu,
        );
        let nvdec = match &self.firmware {
            _ if ran => upper_nvdec,
            Some(firmware) if self.level >= 5 && outcome == Ok(NvStatus::OK) => {
                Some(nvdec_bringup::run(self.lease, guard, firmware).map(|_| ()))
            }
            _ => None,
        };
        // After level 5 completed, on the heap model level 4 computed.
        let fifo = match (&bar2, &nvdec) {
            _ if ran => upper_fifo,
            (Some(Ok(heap)), Some(Ok(()))) if self.level >= 6 => {
                Some(fifo_bringup::run(self.lease, guard, *heap, None).map(|_| ()))
            }
            _ => {
                if self.level >= 6 {
                    unsafe {
                        nv_rs_bringup_note(
                            pci,
                            fifo_bringup::NOTE_STAGE,
                            fifo_bringup::STAGE_NOT_RUN,
                        )
                    };
                }
                None
            }
        };
        if self.level >= 8 && !ran {
            acr_bringup::not_run(pci);
            if self.level >= 9 {
                pmu_bringup::not_run(pci);
            }
        } else if self.level == 7 && !ran {
            gr_bringup::not_run(pci);
        }
        self.upper_ran = ran;
        self.bar2_result = bar2;
        self.nvdec_result = nvdec;
        self.fifo_result = fifo;
        self.graphics_result = graphics;
        self.acr_result = acr;
        self.pmu_result = pmu;
        self.runtime_retirement = upper.runtime_retirement;
        self.bar1_result = bar1;
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }

    #[inline(never)]
    fn teardown(&mut self) -> Result<(), i32> {
        let Some((saved, saved_bus_mask)) = self.saved_regs.take() else {
            return Ok(());
        };
        // (Review finding F6.) The inventory is logged with the level's state,
        // as before, but its failure no longer skips the restores: both writes
        // are attempted whatever the inventory, the lock or the other write
        // returned, and the first error is reported afterwards.
        let inventory_result = if self.inventory {
            log_inventory(self.lease)
        } else {
            Ok(())
        };
        let mut regions_clear = true;
        let restored = match unsafe { self.lease.lock_register_io() }
            .or_else(|_| unsafe { self.lease.lock_register_io() })
        {
            Ok(mut guard) => {
                // A failed CE map step leaves CE0..CE8 held on a map that may be half written
                // (#500). Do not release them here unless the map reads back as the default or
                // a stock record. Another chip, and a GV100 with no CE held, write `saved` as
                // before.
                let saved = if self.level >= 3 {
                    nv_rs_core::gpu::nvlink_gv100::gv100_ce_teardown_pmc_enable(&mut guard, saved)
                } else {
                    saved
                };
                let pmc = guard.write(mc_load::PMC_ENABLE, saved);
                unsafe { nv_rs_os_busy_us(2) };
                let bus = if self.mc_reset_status.is_some() {
                    guard.write(bus_stage::BUS_INTR_EN_0, saved_bus_mask)
                } else {
                    Ok(())
                };
                let restored = nv_rs_core::gpu::level_guard::first_error([pmc, bus]);
                // Levels 8 and 9: the protected regions once more, as the last
                // register access of the run.
                if self.level >= 8 && self.upper_ran {
                    regions_clear = acr_bringup::regions_clear_at_end(&mut guard);
                }
                restored
            }
            Err(error) => Err(error),
        };
        if restored.is_err() && !self.pci_token.is_null() {
            unsafe { nv_rs_bringup_note(self.pci_token, NOTE_RESTORE_FAILED, saved) };
        }
        inventory_result?;
        restored?;
        if !regions_clear {
            return Err(-5);
        }
        Ok(())
    }

    #[inline(never)]
    fn finish_result(
        &mut self,
        pre_init_outcome: Result<NvStatus, NvStatus>,
        init_outcome: Option<Result<NvStatus, NvStatus>>,
        load_outcome: Option<Result<NvStatus, NvStatus>>,
    ) -> Result<(), i32> {
        finish_stage_teardown(self.runtime_retirement, || self.teardown())?;
        if let Some(errno) = self.stage_errno {
            return Err(errno);
        }
        if let Some(outcome) = self.mc_load_status {
            match outcome {
                Ok(NvStatus::OK) => {}
                Ok(status) | Err(status) => return Err(status_errno(status)),
            }
        }
        match self.timer_status {
            None | Some(Ok(NvStatus::OK)) => {}
            Some(Ok(status)) => return Err(status_errno(status)),
            Some(Err(error)) => return Err(error),
        }
        self.bar2_result
            .map_or(Ok(()), |result| result.map(|_| ()))?;
        self.nvdec_result.unwrap_or(Ok(()))?;
        self.fifo_result.unwrap_or(Ok(()))?;
        self.graphics_result.unwrap_or(Ok(()))?;
        self.acr_result.unwrap_or(Ok(()))?;
        self.pmu_result.unwrap_or(Ok(()))?;
        self.bar1_result.unwrap_or(Ok(()))?;
        let pre_status = pre_init_outcome.map_err(status_errno)?;
        if pre_status != NvStatus::OK {
            return Err(status_errno(pre_status));
        }
        if let Some(outcome) = init_outcome {
            let status = outcome.map_err(status_errno)?;
            if status != NvStatus::OK {
                return Err(status_errno(status));
            }
        }
        if let Some(outcome) = load_outcome {
            let status = outcome.map_err(status_errno)?;
            if status != NvStatus::OK {
                return Err(status_errno(status));
            }
        }
        if self.runtime {
            Ok(())
        } else {
            Err(-95)
        }
    }
}

impl stage::Services for StageOwner<'_> {
    fn acquire_gpu_locks(&mut self) -> Result<ExecutedStatus, NvStatus> {
        if self.guard.is_some() {
            return Err(NvStatus::INVALID_LOCK_STATE);
        }
        // First open runs on one sleepable task, which also drops the guard.
        let guard = unsafe { self.lease.lock_register_io() };
        self.guard = Some(guard.map_err(|_| NvStatus(0x40))?);
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }
    fn release_gpu_locks(&mut self) {
        self.guard = None;
    }
    fn sanity(&mut self) -> Result<Sanity, NvStatus> {
        let guard = self.guard.as_mut().ok_or(NvStatus::INVALID_LOCK_STATE)?;
        unsafe {
            device_software::with(self.lease, guard, |view| {
                view.parent.with_image(|image| Sanity {
                    gpu_908: u32::from_le_bytes([
                        image[0x908],
                        image[0x909],
                        image[0x90a],
                        image[0x90b],
                    ]),
                    connected_915: image[0x915] != 0,
                    gpu_917: image[0x917] != 0,
                    gpu_918: u16::from_le_bytes([image[0x918], image[0x919]]),
                    gpu_91d: image[0x91d] != 0,
                })
            })
        }
        .map_err(|_| NvStatus(0x40))?
        .map_err(|_| NvStatus(0x40))
    }
    fn state_pre_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.run_pre_init()
    }
    fn state_init(&mut self) -> Result<ExecutedStatus, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.run_init()
    }
    fn state_load(&mut self, _flags: u32) -> Result<ExecutedStatus, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.run_load()
    }
    fn record_init_status(&mut self, status: NvStatus) -> Result<(), NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let mut table = [self.probed_gpu];
        let _ = stage::set_init_status(&mut table, self.probed_gpu.gpu_id, status);
        self.probed_gpu = table[0];
        Ok(())
    }
    fn gpu_e01(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(self.gpu_e01)
    }
    fn nv038618(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(false)
    }
    fn nv033863(&mut self) -> Result<Option<Nv033863Record>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv026825(&mut self, _: Nv033863Record) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_4de7_and_52f9(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(self.gpu_4de7_and_52f9)
    }
    fn instance_3b124(&mut self) -> Result<Option<bool>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv060518(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn link_encryption(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(false)
    }
    fn attach_mask(&mut self) -> Result<u32, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(1)
    }
    fn system_encryption(&mut self) -> Result<bool, NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        Ok(self.system_encryption)
    }
    fn set_system_encryption(&mut self, enabled: bool) -> Result<(), NvStatus> {
        if self.level == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.system_encryption = enabled;
        Ok(())
    }
    fn diagnostic(&mut self, _: stage::Diagnostic) {}
}

#[inline(never)]
pub(crate) fn effective_force_pcie_gen(pci: *mut core::ffi::c_void) -> u32 {
    let global = unsafe { nv_rs_force_pcie_gen() };
    let (mut domain, mut bus, mut dev, mut func) = (0u16, 0u8, 0u8, 0u8);
    if unsafe { nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut dev, &mut func) } {
        let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); 256];
        let n =
            unsafe { nv_rs_force_pcie_gen_map_copy(buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
        if n > 0 {
            let slice = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
            return nv_rs_core::gpu::pcie_bif::effective_pcie_gen_for_bdf(
                global, slice, domain, bus, dev, func,
            );
        }
    }
    global
}

#[inline(never)]
fn effective_gp10x_bdf_u32(
    pci: *mut core::ffi::c_void,
    global: u32,
    copy_map: unsafe extern "C" fn(*mut u8, usize) -> usize,
) -> u32 {
    if pci.is_null() {
        return global;
    }
    let (mut domain, mut bus, mut dev, mut func) = (0u16, 0u8, 0u8, 0u8);
    if unsafe { nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut dev, &mut func) } {
        let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); 256];
        let n = unsafe { copy_map(buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
        if n > 0 {
            let slice = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
            return nv_rs_core::gpu::gp10x_boost3::effective_gp10x_param_for_bdf(
                global, slice, domain, bus, dev, func,
            );
        }
    }
    global
}

#[inline(never)]
pub(crate) fn effective_gp10x_mclk_p0(pci: *mut core::ffi::c_void) -> u32 {
    effective_gp10x_bdf_u32(
        pci,
        unsafe { nv_rs_gp10x_mclk_p0() },
        nv_rs_gp10x_mclk_p0_map_copy,
    )
}

#[inline(never)]
pub(crate) fn effective_gp10x_fan_pmu(pci: *mut core::ffi::c_void) -> u32 {
    effective_gp10x_bdf_u32(
        pci,
        unsafe { nv_rs_gp10x_fan_pmu() },
        nv_rs_gp10x_fan_pmu_map_copy,
    )
}

#[inline(never)]
pub(crate) fn effective_gp10x_boost3(pci: *mut core::ffi::c_void) -> u32 {
    effective_gp10x_bdf_u32(
        pci,
        unsafe { nv_rs_gp10x_boost3() },
        nv_rs_gp10x_boost3_map_copy,
    )
}

#[inline(never)]
pub(crate) fn effective_gp10x_boost3_inject(
    pci: *mut core::ffi::c_void,
) -> nv_rs_core::gpu::gp10x_boost3::Boost3InjectTarget {
    let global = unsafe { nv_rs_gp10x_boost3_inject_fault() };
    let (mut domain, mut bus, mut dev, mut func) = (0u16, 0u8, 0u8, 0u8);
    if !pci.is_null() && unsafe { nv_rs_pci_bdf(pci, &mut domain, &mut bus, &mut dev, &mut func) } {
        let mut buf = [core::mem::MaybeUninit::<u8>::uninit(); 256];
        let mut map_gen = 0u32;
        let n = unsafe {
            nv_rs_gp10x_boost3_inject_fault_map_copy(
                buf.as_mut_ptr().cast::<u8>(),
                256,
                &mut map_gen,
            )
        }
        .min(256);
        let slice = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        return nv_rs_core::gpu::gp10x_boost3::resolve_boost3_inject_for_bdf(
            global, slice, map_gen, domain, bus, dev, func,
        );
    }
    nv_rs_core::gpu::gp10x_boost3::resolve_boost3_inject_for_bdf(global, &[], 0, 0, 0, 0, 0)
}

/// Applies the opt-in `force_pcie_gen` / `force_pcie_gen_map` override (#168), clamping to both
/// the GPU's `device_max` and the upstream root port / bridge `PCI_EXP_LNKCAP` max speed.
/// Returns `Some((before, target, after))` if a link speed transition was attempted and succeeded.
#[inline(never)]
pub(crate) fn apply_opt_in_pcie_gen_override<R: nv_rs_core::gpu::registers::RegisterIo>(
    pci: *mut core::ffi::c_void,
    io: &mut R,
    device_max: nv_rs_core::gpu::pcie_bif::PcieSpeed,
    delay_us: impl FnMut(u32),
) -> Option<(
    nv_rs_core::gpu::pcie_bif::PcieSpeed,
    nv_rs_core::gpu::pcie_bif::PcieSpeed,
    nv_rs_core::gpu::pcie_bif::PcieSpeed,
)> {
    let req_gen = effective_force_pcie_gen(pci);
    let upstream_raw = unsafe { nv_rs_pci_upstream_max_gen(pci) };
    nv_rs_core::gpu::pcie_bif::apply_pcie_gen_override_with_upstream(
        req_gen,
        device_max,
        upstream_raw,
        || unsafe { nv_rs_pci_upstream_get_target_gen(pci) },
        |target_gen| unsafe { nv_rs_pci_upstream_set_target_gen(pci, target_gen) },
        io,
        delay_us,
    )
}

/// Waits (bounded) until link training has cleared and the effective speed code equals
/// `want_speed`; a status word that already reports the speed while `LINK_STATUS_TRAINING_BIT`
/// is still set is not accepted (same completion rule as the pcie_bif retrain helper).
fn wait_gen2_link_settled<R: nv_rs_core::gpu::registers::RegisterIo>(
    guard: &mut R,
    want_speed: u32,
) -> Option<u32> {
    use nv_rs_core::gpu::pcie_bif::{LINK_STATUS_TRAINING_BIT, NV_XVE_LINK_CONTROL_STATUS};

    if !(1..=5).contains(&want_speed) {
        return None;
    }
    for _ in 0..100 {
        if let Ok(st) = guard.read32(NV_XVE_LINK_CONTROL_STATUS) {
            if (st & LINK_STATUS_TRAINING_BIT) == 0 && ((st >> 16) & 0xf) == want_speed {
                return Some(st);
            }
        }
        // SAFETY: `nv_rs_os_busy_us` is the C busy-wait shim and takes only a scalar microsecond count.
        unsafe { nv_rs_os_busy_us(1000) };
    }
    None
}

/// Opt-in PCIe Gen2 declaration latch for pre-GSP Pascal cards whose VBIOS
/// declares 2.5 GT/s only (`LnkCap2` SLSV = 0x02, e.g. P106-090/P104-100; #397).
/// [D] community P104/P106 register flow (see `pcie_bif.rs`); [O] P106-090:
/// `LnkCap2` 0x02 -> 0x06, `LnkSta` 2.5 GT/s x4 -> 5.0 GT/s x4 (H2D/D2H x2).
/// The recovery snapshot (BAR0 backup, original targets/speed) is captured before the
/// first BAR0 write and cleared only when rollback/restore is confirmed. Cards with a
/// non-zero PCIe DSN also mirror it into the module-lifetime table under a module pin;
/// cards without a DSN (P106-090) keep it on the live instance only, restore within the
/// current bind, and never retain a cross-removal record (a same-model replacement in
/// the slot is indistinguishable). A failed rollback leaves the record pending so
/// bring-up refuses and teardown/the next open retries it.
/// Bring-up note `NOTE_LEGACY_PCIE_GEN2_UNLOCK` values: 1 latch/pre-read failure,
/// 2 already declared (nothing to do), 3 target request/retrain failed, 4 settle timeout,
/// 5 restore confirmed, 6 unresolved identity (fail closed), 7 waiting Gen2 record
/// of this card at another address not verified restored (fail closed), 8 upstream
/// bridge cannot declare Gen2 (max link speed below 5.0 GT/s or unreadable), 9
/// waiting record retired on verified card-side readback but its recorded bridge
/// target could not be verified on the current bridge, high word set for a cleanup
/// error status (`0x0010_0000 | errno`); success packs tag bit 16 + speed + width.
#[inline(never)]
fn apply_opt_in_pcie_gen2_unlock(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) -> bool {
    use nv_rs_core::gpu::pcie_bif::{
        NV_XVE_LINK_CONTROL_STATUS, PcieGen2Retained, latch_gen2_declaration,
        read_gen2_backup, restore_gen2_unlock,
    };
    use nv_rs_core::gpu::registers::RegisterIo;

    // Identity of the upstream bridge whose LnkCtl2 target this snapshot will capture;
    // stored with the record so adoption/restore never replay it into another bridge.
    // SAFETY: `pci` is the lease's live PCI token; the helper only reads the bridge BDF.
    let upstream_key = unsafe { nv_rs_pci_upstream_bridge_key(pci) };
    // Independent capability check: a bridge that advertises only Gen1 must not get a
    // Gen2 request (the merge-base override clamps to the bridge's LnkCap; relaxing the
    // endpoint declaration does not relax the bridge). 0 from the helper means no bridge
    // (upstream_key == 0) or an unreadable capability.
    if upstream_key != 0 {
        // SAFETY: `pci` is the lease's live PCI token; the helper only reads the bridge capabilities.
        let max_gen = unsafe { nv_rs_pci_upstream_max_gen(pci) };
        if max_gen < 2 {
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 8) };
            return false;
        }
    }
    // Reserve recovery storage and a module reference BEFORE any hardware read/write:
    // if the card has no recoverable identity, the table is full or the module cannot
    // be pinned, leave the link untouched.
    if !guard.reserve_pcie_gen2_recovery(upstream_key) {
        return false;
    }
    // Snapshot the original endpoint/bridge target speeds before touching hardware:
    // the latch must not be programmed unless both pre-change targets are known.
    let (mut gpu_tls, mut upstream_tls) = (0u32, 0u32);
    // SAFETY: `pci` is the lease's live PCI token and both out-pointers reference live stack locals.
    if unsafe { nv_rs_pci_link_get_target_gen(pci, &mut gpu_tls, &mut upstream_tls) } != 0 {
        guard.cancel_pcie_gen2_recovery();
        return false;
    }
    if !(1..=5).contains(&gpu_tls) || upstream_tls > 5 {
        guard.cancel_pcie_gen2_recovery();
        return false;
    }
    let orig_speed = match guard.read32(NV_XVE_LINK_CONTROL_STATUS) {
        Ok(st) => (st >> 16) & 0xf,
        Err(_) => {
            guard.cancel_pcie_gen2_recovery();
            return false;
        }
    };
    if !(1..=5).contains(&orig_speed) {
        guard.cancel_pcie_gen2_recovery();
        return false;
    }
    let backup = match read_gen2_backup(&mut *guard) {
        Ok(Some(backup)) => backup,
        Ok(None) => {
            guard.cancel_pcie_gen2_recovery();
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 2) };
            return false;
        }
        Err(_) => {
            guard.cancel_pcie_gen2_recovery();
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 1) };
            return false;
        }
    };
    if !guard.store_pcie_gen2_recovery(PcieGen2Retained {
        backup,
        gpu_tls,
        upstream_tls,
        orig_speed,
        upstream_key,
    }) {
        guard.cancel_pcie_gen2_recovery();
        return false;
    }
    if latch_gen2_declaration(&mut *guard, &backup).is_err() {
        // `latch_gen2_declaration` already attempted its own rollback; keep the
        // record pending so the caller refuses bring-up and a retry restores.
        // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
        unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 1) };
        return false;
    }
    // SAFETY: `pci` is the lease's live PCI token; the helper only writes the PCIe capability/TLS words it validates.
    let target_err = unsafe { nv_rs_pci_link_set_target_and_retrain(pci, 2, 2) } != 0;
    if !target_err {
        if let Some(settled) = wait_gen2_link_settled(guard, 2) {
            // Log the exact status word that satisfied the settle check, packed into
            // non-overlapping fields: tag bit 16, settled speed bits 8..11, width bits
            // 0..5 (width up to x32 fits; speed and width never collide with the tag).
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe {
                nv_rs_bringup_note(
                    pci,
                    NOTE_LEGACY_PCIE_GEN2_UNLOCK,
                    (1 << 16) | (((settled >> 16) & 0xf) << 8) | ((settled >> 20) & 0x3f),
                )
            };
            return true;
        }
    }
    let bar0_ok = restore_gen2_unlock(&mut *guard, &backup).is_ok();
    // SAFETY: `pci` is the lease's live PCI token; the helper only writes the PCIe capability/TLS words it validates.
    let tls_ok =
        unsafe { nv_rs_pci_link_restore_target_and_retrain(pci, gpu_tls, upstream_tls) } == 0;
    // Effective speed alone does not prove BAR0 or both targets were restored:
    // clear the record only when both rollback operations succeeded and settled.
    if bar0_ok && tls_ok && wait_gen2_link_settled(guard, orig_speed).is_some() {
        guard.clear_pcie_gen2_retained();
    }
    // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
    unsafe {
        nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, if target_err { 3 } else { 4 })
    };
    false
}
/// Restores the BAR0 registers and target link speeds captured by
/// [`apply_opt_in_pcie_gen2_unlock`]; returns false (keeping the recovery record)
/// unless the link settles back at the pre-latch speed.
#[inline(never)]
fn restore_pcie_gen2_unlock(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) -> bool {
    let Some(retained) = guard.pcie_gen2_retained() else {
        return true;
    };
    if !restore_gen2_record_with_io(pci, &mut *guard, retained) {
        return false;
    }
    guard.clear_pcie_gen2_retained();
    true
}

/// Which upstream bridge target a Gen2 restore must program. A snapshot whose port side
/// was already restored (`upstream_tls == 0` with a nonzero bridge key) carries only the
/// card-side obligation: it preserves the current bridge target instead of replaying an
/// obsolete one or passing the no-bridge sentinel into the C helper (which rejects zero
/// whenever a bridge exists).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gen2UpstreamRestorePlan {
    NoBridge,
    Saved(u32),
    Current,
}

fn gen2_upstream_restore_plan(
    retained_upstream_tls: u32,
    retained_upstream_key: u64,
    bridge_key: u64,
) -> Option<Gen2UpstreamRestorePlan> {
    if retained_upstream_tls != 0 {
        if bridge_key != retained_upstream_key {
            return None;
        }
        Some(Gen2UpstreamRestorePlan::Saved(retained_upstream_tls))
    } else if bridge_key != 0 {
        Some(Gen2UpstreamRestorePlan::Current)
    } else {
        Some(Gen2UpstreamRestorePlan::NoBridge)
    }
}

/// Restores one retained Gen2 snapshot over an arbitrary register backend (runtime
/// `LockedGpuRegisters`, or removal-time `DirectPciRegIo` while BAR0 is still mapped).
/// Returns true only when BAR0 restore, both target writes and the bounded
/// training-clear + pre-latch speed check all succeeded; the caller clears the record.
pub(crate) fn restore_gen2_record_with_io<R: nv_rs_core::gpu::registers::RegisterIo>(
    pci: *mut core::ffi::c_void,
    io: &mut R,
    retained: nv_rs_core::gpu::pcie_bif::PcieGen2Retained,
) -> bool {
    // Replay the saved bridge target only into the bridge the snapshot was captured on.
    // A record whose port side was already restored has `upstream_tls == 0` while still
    // carrying the original nonzero bridge key; only the card-side obligation remains,
    // so a changed bridge must not block restoring the card and no obsolete port target
    // may be replayed.
    // SAFETY: `pci` is the lease's live PCI token; the helper only reads the bridge BDF.
    let bridge_key = unsafe { nv_rs_pci_upstream_bridge_key(pci) };
    let upstream_tls = match gen2_upstream_restore_plan(
        retained.upstream_tls,
        retained.upstream_key,
        bridge_key,
    ) {
        Some(Gen2UpstreamRestorePlan::Saved(tls)) => tls,
        Some(Gen2UpstreamRestorePlan::NoBridge) => 0,
        Some(Gen2UpstreamRestorePlan::Current) => {
            // Preserve the current bridge target when the port side was already discharged
            // instead of passing the no-bridge sentinel (0) to the C helper, which rejects
            // it whenever an upstream PCIe bridge exists.
            let (mut gpu_now, mut upstream_now) = (0u32, 0u32);
            // SAFETY: `pci` is the lease's live PCI token; both out-pointers reference live
            // stack locals and the helper only reads the validated LnkCtl2 words.
            if unsafe { nv_rs_pci_link_get_target_gen(pci, &mut gpu_now, &mut upstream_now) } != 0
                || !(1..=5).contains(&upstream_now)
            {
                return false;
            }
            upstream_now
        }
        None => return false,
    };
    // The saved link targets are restored even when the BAR0 readback failed: an
    // upstream port must not keep the opt-in target for a later occupant. Both steps
    // must be confirmed before the caller may clear the record.
    let bar0_ok = nv_rs_core::gpu::pcie_bif::restore_gen2_unlock(io, &retained.backup).is_ok();
    // SAFETY: `pci` is the lease's live PCI token; the helper only writes the PCIe capability/TLS words it validates.
    // The captured pair is restored as it was captured (no new-request bridge cap clamp).
    let tls_ok = unsafe {
        nv_rs_pci_link_restore_target_and_retrain(pci, retained.gpu_tls, upstream_tls)
    } == 0;
    if !bar0_ok || !tls_ok {
        return false;
    }
    if wait_gen2_link_settled(io, retained.orig_speed).is_none() {
        return false;
    }
    // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
    unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 5) };
    true
}

#[inline(never)]
fn run_first_open_stages(
    lease: &GpuLease,
    inventory: bool,
    runtime: bool,
    level: u32,
) -> Result<(), i32> {
    #[cfg(not(nv_rs_edu_guest))]
    if level >= 1 {
        unsafe { crate::rmapi_node::check_pci_runtime_recovery(lease.pci_token()) }?;
    }
    if inventory {
        log_inventory(lease)?;
    }
    // Opt-in PCIe link-speed override for Volta / CMP 100-210 & legacy hosts (#168).
    #[cfg(not(nv_rs_edu_guest))]
    if level >= 1 {
        let pci = lease.pci_token();
        if effective_force_pcie_gen(pci) >= 2 {
            let mut guard = unsafe { lease.lock_register_io() }?;
            let _ = apply_opt_in_pcie_gen_override(
                pci,
                &mut guard,
                nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
                |us| unsafe { nv_rs_os_busy_us(us) },
            );
        }
    }
    // Firmware requests may sleep, so release the register lock before requesting the pack.
    // Level 4+ needs the firmware container (level 4 can run cold-POST Devinit
    // on an un-posted GV100 before BAR2 placement; level 5+ loads ACR/PMU).
    // Request it while the register lock is not held (`request_firmware` may sleep).
    let firmware = if level >= 4 {
        let pci = unsafe { lease.lock_register_io() }?.pci_token();
        Some(unsafe { LoadedPack::request_gv100(pci) })
    } else {
        None
    };
    let bar1_option = unsafe { nv_rs_bringup_bar1() };
    let mut stages = StageOwner::new(lease, firmware, level, runtime, inventory, bar1_option);
    let pre_init_outcome = stage::pre_init(&mut stages);
    #[cfg(not(test))]
    let mut init_outcome = None;
    #[cfg(test)]
    let init_outcome = None;
    #[cfg(not(test))]
    let mut load_outcome = None;
    #[cfg(test)]
    let load_outcome = None;
    run_init_load_after_pre_init(level, pre_init_outcome, || {
        #[cfg(test)]
        FIRST_OPEN_INIT_LOAD.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        {
        let init = stage::init(&mut stages);
        init_outcome = Some(init);
        if init == Ok(NvStatus::OK) {
            load_outcome = Some(stage::load(&mut stages, 0));
        }
        }
    });
    stages.finish_result(pre_init_outcome, init_outcome, load_outcome)
}

/// Note codes for Maxwell (`GM107`–`GM206`) & Pascal (`GP100`–`GP108`) pre-GSP bring-up.
const NOTE_LEGACY_CHIP: u32 = 0x4c47_0001;
const NOTE_LEGACY_UNPOSTED: u32 = 0x4c47_0009;
const NOTE_LEGACY_STAGE: u32 = 0x4c47_0002;
const NOTE_LEGACY_ACR: u32 = 0x4c47_0003;
const NOTE_LEGACY_FECS_SZ: u32 = 0x4c47_0004;
const NOTE_LEGACY_FW: u32 = 0x4c47_0005;
const NOTE_LEGACY_ACR_MB0: u32 = 0x4c47_0006;
const NOTE_LEGACY_HBM_RESTORE_FAIL: u32 = 0x4c47_0007;
const NOTE_LEGACY_HBM_LOCK_FAIL: u32 = 0x4c47_0008;
#[cfg(not(nv_rs_edu_guest))]
const NOTE_LEGACY_IRQ_FAIL: u32 = 0x4c47_0009;
const NOTE_LEGACY_INA3221: u32 = 0x4c47_0024;
/// Kepler (GK10x) diagnostic VRAM size, measured by `read_kepler_fb_bytes`
/// and logged on the first-open refusal (low/high 32-bit halves; 0/0 = refused).
const NOTE_KEPLER_VRAM_LO: u32 = 0x4c47_0009;
const NOTE_KEPLER_VRAM_HI: u32 = 0x4c47_000a;
const NOTE_LEGACY_PCIE_GEN2_UNLOCK: u32 = 0x4c47_0025;

#[cfg(not(nv_rs_edu_guest))]
struct ColdIrqPublish(*mut core::ffi::c_void);

#[cfg(not(nv_rs_edu_guest))]
impl Drop for ColdIrqPublish {
    fn drop(&mut self) {
        crate::rmapi_engine::set_cold_irq_handle(self.0, core::ptr::null_mut());
    }
}

/// Owns a cold PCI IRQ registration and its published `COLD_IRQ_HANDLE` slot.
/// Struct field drop order guarantees `_publish` clears the global slot before
/// `_irq` closes and frees the underlying C IRQ owner.
#[cfg(not(nv_rs_edu_guest))]
struct PublishedColdIrq {
    _publish: ColdIrqPublish,
    _irq: ColdRegistration,
}

#[cfg(not(nv_rs_edu_guest))]
impl PublishedColdIrq {
    fn new(pci: *mut core::ffi::c_void, irq: ColdRegistration) -> Self {
        crate::rmapi_engine::set_cold_irq_handle(pci, irq.raw_ptr());
        Self {
            _publish: ColdIrqPublish(pci),
            _irq: irq,
        }
    }
}

const LEGACY_ACR_MAX_IMAGE: usize = 24_576;

struct LegacyAcrScratch {
    ws: nv_rs_core::gpu::firmware_unpack::Workspace,
    image: [u8; LEGACY_ACR_MAX_IMAGE],
    meta: [u8; 64],
}

/// Loads and runs the REA-verified Maxwell/Pascal ACR HS Falcon binary from the packed
/// `gm20x.fw` / `gp100.fw` / `gp10x.fw` container onto `falcon_base` (`0x10a000` PMU or
/// `0x087000` SEC2), returning `MAILBOX0` after Falcon halt.
#[inline(never)]
fn run_legacy_acr_hs_falcon(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    falcon_base: u32,
) -> Result<u32, i32> {
    use nv_rs_core::gpu::firmware_unpack::{self, Limits};

    unsafe extern "C" {
        fn nv_rs_clock_store_alloc(bytes: usize) -> *mut core::ffi::c_void;
    }

    let Some((acr_bundle, sig_bundle)) = chip_id.acr_firmware_bundles() else {
        return Ok(0);
    };

    let img_rec = pack.tagged(acr_bundle, 0x23).ok_or(-2)?;
    let hdr_rec = pack.tagged(acr_bundle, 0x18).ok_or(-2)?;
    let ptr = unsafe { nv_rs_clock_store_alloc(core::mem::size_of::<LegacyAcrScratch>()) };
    if ptr.is_null() {
        return Err(-12);
    }
    struct ScratchGuard(*mut core::ffi::c_void);
    impl Drop for ScratchGuard {
        fn drop(&mut self) {
            unsafe extern "C" {
                fn nv_rs_clock_store_free(pointer: *mut core::ffi::c_void) -> i32;
            }
            let _ = unsafe { nv_rs_clock_store_free(self.0) };
        }
    }
    let _free = ScratchGuard(ptr);
    let scratch = unsafe { &mut *ptr.cast::<LegacyAcrScratch>() };

    let limits = Limits {
        max_output: LEGACY_ACR_MAX_IMAGE,
        max_blocks: 1024,
        max_symbols: 1_000_000,
    };
    let img_len = firmware_unpack::unpack(
        img_rec.header,
        img_rec.stored,
        &mut scratch.image,
        &mut scratch.ws,
        limits,
    )
    .map_err(|_| -22)?
    .bytes();
    let hdr_len = firmware_unpack::unpack(
        hdr_rec.header,
        hdr_rec.stored,
        &mut scratch.meta,
        &mut scratch.ws,
        Limits {
            max_output: 64,
            max_blocks: 64,
            max_symbols: 4096,
        },
    )
    .map_err(|_| -22)?
    .bytes();
    if hdr_len < 36 {
        return Err(-22);
    }

    let rd32 = |buf: &[u8], off: usize| -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    };
    let os_code_off = rd32(&scratch.meta, 0) as usize;
    let os_code_sz = rd32(&scratch.meta, 4) as usize;
    let os_data_off = rd32(&scratch.meta, 8) as usize;
    let os_data_sz = rd32(&scratch.meta, 12) as usize;
    let app_code_off = rd32(&scratch.meta, 20) as usize;
    let app_code_sz = rd32(&scratch.meta, 24) as usize;

    // Patch 16-byte HS signature (prod tag 0x3d when SCP debug-mode bit is clear, else dbg 0x39).
    if let Some(loc_rec) = pack.tagged(sig_bundle, 0x3b) {
        if loc_rec.stored.len() >= 4 {
            let patch_loc = rd32(loc_rec.stored, 0) as usize;
            let scp_ctl = guard.read(falcon_base + 0x1008).unwrap_or(0);
            let is_debug = (scp_ctl & (1 << 20)) != 0;
            let sig_rec = if is_debug {
                pack.tagged(sig_bundle, 0x39)
                    .or_else(|| pack.tagged(sig_bundle, 0x3d))
            } else {
                pack.tagged(sig_bundle, 0x3d)
                    .or_else(|| pack.tagged(sig_bundle, 0x39))
            };
            if let Some(sig) = sig_rec {
                if sig.stored.len() >= 16 && patch_loc + 16 <= img_len {
                    for i in 0..16 {
                        scratch.image[patch_loc + i] = sig.stored[i];
                    }
                }
            }
        }
    }

    // Wait for Falcon IMEM/DMEM scrubbing idle (`DMACTL` bits 2:1).
    for _ in 0..10_000 {
        let dma = guard.read(falcon_base + 0x10c)?;
        if (dma & 0x6) == 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }

    // Helper: upload a 4-byte aligned IMEM slice (with optional SEC bit for HS app code).
    let mut load_imem =
        |dst_off: usize, src_off: usize, len: usize, sec: bool| -> Result<(), i32> {
            if src_off + len > img_len {
                return Err(-22);
            }
            let sec_bit = if sec { 1u32 << 28 } else { 0 };
            guard.write(
                falcon_base + 0x180,
                (dst_off as u32 & 0xffff) | (1 << 24) | sec_bit,
            )?;
            let mut off = 0usize;
            while off < len {
                if (dst_off + off) % 256 == 0 {
                    guard.write(falcon_base + 0x188, ((dst_off + off) >> 8) as u32)?;
                }
                let w = rd32(&scratch.image, src_off + off);
                guard.write(falcon_base + 0x184, w)?;
                off += 4;
            }
            Ok(())
        };

    load_imem(os_code_off, os_code_off, os_code_sz, false)?;
    load_imem(app_code_off, app_code_off, app_code_sz, true)?;

    // Upload OS/app data into DMEM (`DMEMC` +0x1c0 auto-inc, `DMEMD` +0x1c4).
    if os_data_off + os_data_sz > img_len {
        return Err(-22);
    }
    guard.write(falcon_base + 0x1c0, 1 << 24)?;
    let mut off = 0usize;
    while off < os_data_sz {
        let w = rd32(&scratch.image, os_data_off + off);
        guard.write(falcon_base + 0x1c4, w)?;
        off += 4;
    }

    // Kick Falcon HS execution at BOOTVEC=0 and wait for CPUCTL.HALTED (bit 4).
    guard.write(falcon_base + 0x040, 0)?;
    guard.write(falcon_base + 0x104, 0)?;
    guard.write(falcon_base + 0x100, 0x2)?;
    for _ in 0..200_000 {
        let cpuctl = guard.read(falcon_base + 0x100)?;
        if (cpuctl & 0x10) != 0 {
            break;
        }
        unsafe { nv_rs_os_busy_us(1) };
    }
    guard.read(falcon_base + 0x040)
}

/// Executes a slice of `legacy_hal::MmioOp` against a locked BAR0 register guard,
/// returning the last read value (if any). A poll that reads a lost BAR0 or never
/// matches reports `-5` (`-EIO`) / `-110` (`-ETIMEDOUT`) instead of continuing
/// silently with a stale readback.
#[inline(never)]
fn exec_legacy_mmio_ops(
    guard: &mut LockedGpuRegisters,
    ops: &[nv_rs_core::gpu::legacy_hal::MmioOp],
) -> Result<u32, i32> {
    use nv_rs_core::gpu::legacy_hal::MmioOp;
    nv_rs_core::gpu::legacy_hal::pre_gsp_boot::exec_mmio_ops(
        |op| match op {
            MmioOp::Write32 { reg, val } => guard.write(reg, val).map(|()| 0),
            MmioOp::Read32 { reg } => guard.read(reg),
            MmioOp::Poll32 { .. } => Err(-22),
        },
        ops,
        || unsafe { nv_rs_os_busy_us(1) },
    )
    .map_err(|error| match error {
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::ExecError::Register(errno) => errno,
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::ExecError::BusLost => -5,
        nv_rs_core::gpu::legacy_hal::pre_gsp_boot::ExecError::Timeout => -110,
    })
}

/// Restores any HBM/GDDR5X tuning an earlier open retained, when registers are reachable
/// again; used by every error exit that must not strand earlier opt-ins.
fn gddr5x_baseline_key(lease: &GpuLease) -> u64 {
    crate::gpu_registry::key_for(lease).map(|key| key.generation()).unwrap_or(0)
}

fn restore_prior_memory_tuning(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
) {
    if let Some(base) = lease.gp100_hbm_baseline() {
        if restore_gp100_hbm_baseline(pci, guard, base) {
            lease.clear_gp100_hbm_baseline();
        }
    }
    if let Some(snap) = load_retained_gddr5x_baseline(gddr5x_baseline_key(lease)) {
        if nv_rs_core::gpu::gddr5x_timings::restore_baseline(guard, &snap).is_ok() {
            clear_retained_gddr5x_baseline(gddr5x_baseline_key(lease));
        }
    }
}

/// Live pre-GSP bring-up for Maxwell (`GM107`–`GM206`) and Pascal (`GP100`–`GP108`),
/// wired directly to `nv_rs_core::gpu::legacy_hal::{chip, mmu_v1, mmu_v2_pascal, pre_gsp_boot, fifo}`.
///
/// GV100 (Volta) never enters this function and remains 100% on the existing faithful
/// `run_first_open_stages` path.
#[inline(never)]
fn boot_maxwell_pascal_pre_gsp(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    level: u32,
    runtime: bool,
) -> Result<(), i32> {
    use nv_rs_core::gpu::legacy_hal::chip::ChipId;
    if !runtime || level == 0 || profile.id != ChipId::Gp100 {
        return boot_maxwell_pascal_pre_gsp_inner(lease, profile, level, runtime);
    }
    let mut guard = unsafe { lease.lock_register_io()? };
    let pci = lease.pci_token();
    // The Gen2 identity gate and any pending restore run before the GP100 flush-page
    // write below, independent of `pcie_gen2_unlock`: no hardware setup may happen while
    // a waiting record's card identity is unverified, and the flush-page must not be
    // programmed before a pending snapshot is restored. The inner path repeats the same
    // checks after acquiring its own guard (non-GP100 cards never come through here).
    if guard.pcie_gen2_unresolved() && !guard.retry_pcie_gen2_identity() {
        restore_prior_memory_tuning(pci, lease, &mut guard);
        // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
        unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 6) };
        return Err(-5);
    }
    if guard.pcie_gen2_retained().is_some() && !restore_pcie_gen2_unlock(pci, &mut guard) {
        restore_prior_memory_tuning(pci, lease, &mut guard);
        return Err(-5);
    }
    // Outstanding bridge-side Gen2 obligations are discharged in the common
    // pre-dispatch startup path (`nv_rs_gpu_first_open`), before architecture
    // dispatch, so they are not repeated here.
    // A waiting, module-pinned Gen2 recovery record of this card's verified DSN that
    // was captured at another PCI address can never be adopted by exact link. Retire
    // it (releasing its pin) only when the card's own BAR0 declaration readback,
    // recorded targets and settled link prove the obligation is already gone; an
    // address mismatch alone is never treated as restoration. If a record of this
    // card is still unrestored the open fails closed (same stance as an unresolved
    // identity); a restored card whose recorded bridge cannot be verified keeps the
    // port obligation (record or bridge table) and reports it with note 9.
    // Independent of `pcie_gen2_unlock`.
    match guard.retire_pcie_gen2_recovery_if_gone() {
        crate::gpu::Gen2RetireVerdict::CardUnrestored => {
            restore_prior_memory_tuning(pci, lease, &mut guard);
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 7) };
            return Err(-5);
        }
        crate::gpu::Gen2RetireVerdict::BridgeUnverifiable => {
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 9) };
        }
        _ => {}
    }
    let owner_slot = crate::gpu_registry::key_for(lease)?.index() as usize;
    PascalFlushOwnerStore::prepare(owner_slot, &mut guard)?;
    let page = match PascalFlushPage::allocate(owner_slot, &mut guard) {
        Ok(page) => page,
        Err(error) => {
            PascalFlushOwnerStore::cancel(owner_slot, guard.pci_token());
            return Err(error);
        }
    };
    let configured = page.program(&mut guard);
    if let Err(error) = configured {
        return retire_pascal_flush_page(page, &mut guard).and(Err(error));
    }
    drop(guard);

    let result = boot_maxwell_pascal_pre_gsp_inner(lease, profile, level, runtime);
    let mut guard = match unsafe { lease.lock_register_io() } {
        Ok(guard) => guard,
        Err(error) => {
            if let Err(page) = PascalFlushOwnerStore::retain_reserved(page) {
                return Err(PascalFlushRetireFailure {
                    error: -16,
                    owner: Some(page),
                }
                .preserve());
            }
            return Err(error);
        }
    };
    let retired = retire_pascal_flush_page(page, &mut guard);
    result.and(retired)
}

fn retire_pascal_flush_page(
    page: PascalFlushPage,
    guard: &mut LockedGpuRegisters,
) -> Result<(), i32> {
    match page.retire(guard) {
        Ok(()) => Ok(()),
        Err(failure) => Err(failure.preserve()),
    }
}

#[allow(dead_code)] // backing/mapping tokens document and retain the force-close ownership set
struct PascalFlushPage {
    owner_slot: usize,
    pci: *mut core::ffi::c_void,
    dma: crate::dma::LinuxDma,
    backing: nv_rs_core::dma::Backing,
    mapping: nv_rs_core::dma::DeviceMapping,
}

enum PascalFlushOwnerState {
    Reserved(*mut core::ffi::c_void),
    Retiring(*mut core::ffi::c_void),
    Retained(PascalFlushPage),
    RetainedConflict(PascalFlushPage, PascalFlushPage),
    MarkerConflict(*mut core::ffi::c_void, PascalFlushPage),
}

struct PascalFlushOwnerStore(
    core::cell::UnsafeCell<[Option<PascalFlushOwnerState>; crate::gpu_registry::MAX_GPUS]>,
);

// Every access is serialized by the same IRQ-saving registry lock that owns
// the stable GPU slot index. DMA cleanup and MMIO happen only after releasing it.
unsafe impl Sync for PascalFlushOwnerStore {}

static PASCAL_FLUSH_OWNERS: PascalFlushOwnerStore = PascalFlushOwnerStore(
    core::cell::UnsafeCell::new([const { None }; crate::gpu_registry::MAX_GPUS]),
);

impl PascalFlushOwnerStore {
    fn lock() -> usize {
        unsafe extern "C" {
            fn nv_rs_gpu_registry_lock() -> usize;
        }
        unsafe { nv_rs_gpu_registry_lock() }
    }

    fn unlock(flags: usize) {
        unsafe extern "C" {
            fn nv_rs_gpu_registry_unlock(flags: usize);
        }
        unsafe { nv_rs_gpu_registry_unlock(flags) }
    }

    fn prepare(slot: usize, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        let pci = guard.pci_token();
        let flags = Self::lock();
        let slots = unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() };
        let target = &mut slots[slot];
        let retained = match target.take() {
            None => {
                *target = Some(PascalFlushOwnerState::Reserved(pci));
                None
            }
            Some(PascalFlushOwnerState::Retained(page)) if page.pci == pci => {
                *target = Some(PascalFlushOwnerState::Retiring(pci));
                Some(page)
            }
            Some(state) => {
                *target = Some(state);
                Self::unlock(flags);
                return Err(-16);
            }
        };
        Self::unlock(flags);
        if let Some(page) = retained {
            match page.retire_unreserved(guard) {
                Ok(()) => Self::transition_marker(slot, pci, true, None)?,
                Err(failure) => {
                    let error = failure.error;
                    Self::transition_marker(slot, pci, false, failure.owner)?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn cancel(slot: usize, pci: *mut core::ffi::c_void) {
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        if matches!(target, Some(PascalFlushOwnerState::Reserved(owner)) if *owner == pci) {
            *target = None;
        }
        Self::unlock(flags);
    }

    fn begin_retire(page: &PascalFlushPage) -> Result<(), i32> {
        let slot = page.owner_slot;
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        let result = match target {
            Some(PascalFlushOwnerState::Reserved(pci)) if *pci == page.pci => {
                *target = Some(PascalFlushOwnerState::Retiring(page.pci));
                Ok(())
            }
            _ => Err(-16),
        };
        Self::unlock(flags);
        result
    }

    fn retain_reserved(page: PascalFlushPage) -> Result<(), PascalFlushPage> {
        let slot = page.owner_slot;
        let pci = page.pci;
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        if matches!(target, Some(PascalFlushOwnerState::Reserved(owner)) if *owner == pci) {
            *target = Some(PascalFlushOwnerState::Retained(page));
            Self::unlock(flags);
            return Ok(());
        }
        Self::unlock(flags);
        Err(page)
    }

    fn transition_marker(
        slot: usize,
        pci: *mut core::ffi::c_void,
        reserve: bool,
        retained: Option<PascalFlushPage>,
    ) -> Result<(), i32> {
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        let result = if matches!(target, Some(PascalFlushOwnerState::Retiring(owner)) if *owner == pci)
        {
            *target = retained
                .map(PascalFlushOwnerState::Retained)
                .or_else(|| reserve.then_some(PascalFlushOwnerState::Reserved(pci)));
            Ok(())
        } else {
            Err(-16)
        };
        Self::unlock(flags);
        result
    }

    fn retain_retiring(page: PascalFlushPage) {
        let slot = page.owner_slot;
        let pci = page.pci;
        let flags = Self::lock();
        let target = &mut unsafe { &mut *PASCAL_FLUSH_OWNERS.0.get() }[slot];
        *target = match target.take() {
            Some(PascalFlushOwnerState::Retiring(owner)) if owner == pci => {
                Some(PascalFlushOwnerState::Retained(page))
            }
            Some(PascalFlushOwnerState::Retained(prior)) => {
                Some(PascalFlushOwnerState::RetainedConflict(prior, page))
            }
            Some(PascalFlushOwnerState::Reserved(owner))
            | Some(PascalFlushOwnerState::Retiring(owner)) => {
                Some(PascalFlushOwnerState::MarkerConflict(owner, page))
            }
            Some(PascalFlushOwnerState::RetainedConflict(first, second)) => {
                // A conflict state rejects every new prepare, so a third owner
                // cannot be produced through the serialized runtime path.
                *target = Some(PascalFlushOwnerState::RetainedConflict(first, second));
                Self::unlock(flags);
                return;
            }
            Some(PascalFlushOwnerState::MarkerConflict(owner, prior)) => {
                *target = Some(PascalFlushOwnerState::MarkerConflict(owner, prior));
                Self::unlock(flags);
                return;
            }
            None => Some(PascalFlushOwnerState::Retained(page)),
        };
        Self::unlock(flags);
    }
}

struct PascalFlushRetireFailure {
    error: i32,
    owner: Option<PascalFlushPage>,
}

impl PascalFlushRetireFailure {
    fn preserve(self) -> i32 {
        let error = self.error;
        if let Some(owner) = self.owner {
            PascalFlushOwnerStore::retain_retiring(owner);
        }
        error
    }
}

impl PascalFlushPage {
    fn allocate(owner_slot: usize, guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        use nv_rs_core::dma::Backend;
        use nv_rs_core::gpu::acr_inputs::FLUSH_BYTES;
        let mut dma = unsafe { crate::dma::LinuxDma::from_owned_pci(guard.pci_token(), 32) }
            .map_err(|error| error.0)?;
        let backing = match dma.allocate(FLUSH_BYTES, FLUSH_BYTES) {
            Ok(backing) => backing,
            Err(error) => return dma.close_in_place().map_err(|e| e.0).and(Err(error.0)),
        };
        let mapping = match dma.map(&backing) {
            Ok(mapping) => mapping,
            Err(error) => {
                dma.release(&backing).map_err(|e| e.0)?;
                dma.close_in_place().map_err(|e| e.0)?;
                return Err(error.0);
            }
        };
        if mapping.address == 0
            || mapping.address % FLUSH_BYTES != 0
            || mapping
                .address
                .checked_add(FLUSH_BYTES)
                .is_none_or(|end| end > 1u64 << 32)
        {
            dma.unmap(&backing, &mapping).map_err(|e| e.0)?;
            dma.release(&backing).map_err(|e| e.0)?;
            dma.close_in_place().map_err(|e| e.0)?;
            return Err(-22);
        }
        Ok(Self {
            owner_slot,
            pci: guard.pci_token(),
            dma,
            backing,
            mapping,
        })
    }

    fn program(&self, guard: &mut LockedGpuRegisters) -> Result<(), i32> {
        use nv_rs_core::gpu::acr_inputs::{FLUSH_ADDRESS_REGISTER, FLUSH_ADDRESS_SHIFT};
        let previous = guard.read(FLUSH_ADDRESS_REGISTER)?;
        let address = (self.mapping.address >> FLUSH_ADDRESS_SHIFT) as u32;
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_00e0, previous) };
        guard.write(FLUSH_ADDRESS_REGISTER, address)?;
        if guard.read(FLUSH_ADDRESS_REGISTER)? != address {
            return Err(-5);
        }
        unsafe { nv_rs_bringup_note(guard.pci_token(), 0x4c47_00e1, address) };
        Ok(())
    }

    fn retire(self, guard: &mut LockedGpuRegisters) -> Result<(), PascalFlushRetireFailure> {
        if let Err(error) = PascalFlushOwnerStore::begin_retire(&self) {
            return Err(PascalFlushRetireFailure {
                error,
                owner: Some(self),
            });
        }
        let slot = self.owner_slot;
        let pci = self.pci;
        match self.retire_unreserved(guard) {
            Ok(()) => PascalFlushOwnerStore::transition_marker(slot, pci, false, None)
                .map_err(|error| PascalFlushRetireFailure { error, owner: None }),
            Err(failure) => Err(failure),
        }
    }

    fn retire_unreserved(
        mut self,
        guard: &mut LockedGpuRegisters,
    ) -> Result<(), PascalFlushRetireFailure> {
        use nv_rs_core::gpu::acr_inputs::FLUSH_ADDRESS_REGISTER;
        unsafe extern "C" {
            fn nv_rs_pci_quiesce_dma(pci: *mut core::ffi::c_void) -> i32;
        }
        let status = unsafe { nv_rs_pci_quiesce_dma(guard.pci_token()) };
        if status != 0 {
            return Err(PascalFlushRetireFailure {
                error: status,
                owner: Some(self),
            });
        }
        // Do not republish the previous driver's retired IOVA. Keep the
        // new mapping alive if clearing the register cannot be verified.
        let idle = match guard.read(0x88004) {
            Ok(idle) => idle,
            Err(error) => {
                return Err(PascalFlushRetireFailure {
                    error,
                    owner: Some(self),
                })
            }
        };
        if idle == u32::MAX || (idle & 0xfff0_0000) == 0xbad0_0000 || idle & 4 != 0 {
            return Err(PascalFlushRetireFailure {
                error: -5,
                owner: Some(self),
            });
        }
        if let Err(error) = guard.write(FLUSH_ADDRESS_REGISTER, 0) {
            return Err(PascalFlushRetireFailure {
                error,
                owner: Some(self),
            });
        }
        match guard.read(FLUSH_ADDRESS_REGISTER) {
            Ok(0) => {}
            Ok(_) => {
                return Err(PascalFlushRetireFailure {
                    error: -5,
                    owner: Some(self),
                })
            }
            Err(error) => {
                return Err(PascalFlushRetireFailure {
                    error,
                    owner: Some(self),
                })
            }
        }
        // All device reachability checks above have succeeded. Let the one
        // owned DMA context retire its mapping, backing and PCI reference as a
        // single cleanup operation; a partial unmap must never be retried.
        if let Err(error) = unsafe { self.dma.force_close() } {
            return Err(PascalFlushRetireFailure {
                error: error.0,
                owner: Some(self),
            });
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_rs_gp107_runtime_quarantined(_pci: *mut core::ffi::c_void) -> bool {
    #[cfg(not(nv_rs_edu_guest))]
    {
        crate::gp107_firmware::is_quarantined(_pci)
    }
    #[cfg(nv_rs_edu_guest)]
    {
        false
    }
}

#[cfg(not(nv_rs_edu_guest))]
enum LegacyIna3221Poll {
    /// Monitor responded with valid TI INA3221 Mfg/Die IDs; sample is `Some(mw)` when in range.
    Identified(Option<u32>),
    /// Bus error, NACK, or unexpected Mfg/Die IDs, with a compact diagnostic reason and
    /// `NV_PMGR_I2C_OVERRIDE` readback byte after attempting bit-bang enable (`0x07`).
    Unavailable {
        code: u8,
        override_rb: u8,
        retryable: bool,
    },
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn park_legacy_runtime(
    pci: *mut core::ffi::c_void,
    mut clock: Option<&mut crate::gp107_firmware::RuntimeClockControl<'_, '_>>,
) -> bool {
    unsafe extern "C" {
        fn nv_rs_runtime_park_wait(pci: *mut core::ffi::c_void) -> i32;
        fn nv_rs_runtime_gr_reset_complete(pci: *mut core::ffi::c_void, rc: i32);
        fn nv_rs_runtime_hshub_complete(pci: *mut core::ffi::c_void, rc: i32);
        fn nv_rs_runtime_set_clock_available(pci: *mut core::ffi::c_void, available: bool);
        fn nv_rs_runtime_set_clock_blocked(pci: *mut core::ffi::c_void, blocked: bool);
        fn nv_rs_runtime_clock_tick_due(pci: *mut core::ffi::c_void) -> bool;
        fn nv_rs_runtime_get_clock_request(pci: *mut core::ffi::c_void, args: *mut u32) -> bool;
        fn nv_rs_runtime_complete_clock_request(pci: *mut core::ffi::c_void, status: u32);
    }
    unsafe {
        if clock.is_some() {
            nv_rs_runtime_set_clock_blocked(pci, false);
            nv_rs_runtime_set_clock_available(pci, true);
        }
        loop {
            match nv_rs_runtime_park_wait(pci) {
                1 => nv_rs_runtime_gr_reset_complete(pci, -95),
                2 => {
                    // update_live_telemetry takes the node lock itself (try_acquire for
                    // blocking_node_lock=false). The old outer trylock made the inner
                    // try_acquire fail on the same non-recursive mutex, so the signed
                    // runtime never published temp1/mem_clock/pstate to hwmon.
                    crate::rmapi_node::update_live_telemetry(pci, 0, None, None, None, false);
                }
                3 => nv_rs_runtime_hshub_complete(pci, -95),
                4 => {
                    let mut args = [0; 5];
                    let status = match clock.as_deref_mut() {
                        Some(clock) if nv_rs_runtime_get_clock_request(pci, args.as_mut_ptr()) => {
                            let status = clock.service(Some(args));
                            if status != 0 && args[4] == 0 {
                                // Async PERF_BOOST caller already returned NV_OK; always
                                // record background transition failures in bring-up notes.
                                nv_rs_bringup_note(pci, 0x4c47_01cc, status);
                            }
                            if nv_rs_runtime_clock_tick_due(pci) {
                                let _ = clock.service(None);
                            }
                            nv_rs_runtime_set_clock_blocked(pci, clock.is_blocked());
                            status
                        }
                        _ => 0x56,
                    };
                    nv_rs_runtime_complete_clock_request(pci, status);
                }
                5 => return false,
                _ => return true,
            }
            if let Some(clock) = clock.as_deref_mut() {
                // PRAMIN window access is serialized by per-PCI `pramin_lock` inside
                // `Aperture::open_shared`, so periodic ticks do not contend with
                // `nv_rs_rmapi_node_lock`.
                if nv_rs_runtime_clock_tick_due(pci) {
                    let _ = clock.service(None);
                    nv_rs_runtime_set_clock_blocked(pci, clock.is_blocked());
                }
            }
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn serve_gp107_runtime(
    pci: *mut core::ffi::c_void,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    fb_bytes: u64,
    resources: &crate::gp107_firmware::Gp107RuntimeResources,
    golden: Option<crate::gp107_firmware::ImageBuffer>,
    clock: Option<&mut crate::gp107_firmware::RuntimeClockControl<'_, '_>>,
) -> Result<(), crate::gp107_firmware::Gp107RuntimeError> {
    use crate::gp107_firmware::Gp107RuntimeError;

    unsafe {
        let _api = ApiGuard::acquire();
        if let Err(error) = crate::rmapi_node::activate_legacy_runtime(
            pci,
            profile,
            resources.template_bytes,
            fb_bytes,
            true,
            Some(resources),
            golden.as_ref().map(|buf| buf.bytes()),
        ) {
            return if crate::rmapi_node::legacy_bar1_retained(pci) {
                Err(Gp107RuntimeError::Uncertain(error))
            } else {
                Err(Gp107RuntimeError::Clean(error))
            };
        }
        drop(golden);
        nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 3);
        let gp102 = nv_rs_core::gpu::gp102_nonstall::serves_chip(profile.id, gp104_runtime_boost());
        if gp102 {
            crate::gp102_events::start(pci);
        }
        let stopped = park_legacy_runtime(pci, clock);
        if gp102 {
            crate::gp102_events::stop(pci);
        }
        crate::rmapi_node::deactivate_runtime_checked(pci, !stopped)
            .map_err(Gp107RuntimeError::Uncertain)
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn note_gp107_firmware(
    pci: *mut core::ffi::c_void,
    firmware: &crate::gp107_firmware::PreparedFirmware,
) -> Result<(), i32> {
    let (wpr_bytes, load_bytes, unload_bytes) = firmware.sizes()?;
    unsafe {
        nv_rs_bringup_note(pci, 0x4c47_0010, wpr_bytes);
        nv_rs_bringup_note(pci, 0x4c47_0011, load_bytes);
        nv_rs_bringup_note(pci, 0x4c47_0012, unload_bytes);
    }
    Ok(())
}

#[cfg(not(nv_rs_edu_guest))]
fn note_gp107_retirement(pci: *mut core::ffi::c_void) {
    let retained = crate::gp107_firmware::is_quarantined(pci);
    unsafe { nv_rs_bringup_note(pci, 0x4c47_0035, u32::from(!retained)) };
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn try_gp107_runtime_clock(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    graphics: &crate::gp107_gr::NonContextInit,
    shadow: u64,
    fb_bytes: u64,
) -> Result<bool, i32> {
    use crate::gp107_firmware::{self, Gp107ClockRunError};
    unsafe extern "C" {
        fn nv_rs_gp107_pmu_runtime_clock_control() -> bool;
    }
    // Applies to every Pascal chip this runtime serves (GP102/GP104/GP106/GP107), not only GP107:
    // with it off the runtime starts on the no-clock path and the card stays at its boot clocks.
    if !unsafe { nv_rs_gp107_pmu_runtime_clock_control() } {
        return Ok(false);
    }
    let pci = lease.pci_token();
    let (firmware, board) = match gp107_firmware::prepare_runtime_clock(lease, shadow, profile.id) {
        Ok(prepared) => prepared,
        Err(error) => {
            unsafe { nv_rs_bringup_note(pci, 0x4c47_01b5, error as u32) };
            return Ok(false);
        }
    };
    note_gp107_firmware(pci, &firmware)?;
    let result = firmware.run_runtime_with_clock(
        lease,
        shadow,
        fb_bytes,
        graphics,
        &board,
        |resources, golden, clock| {
            serve_gp107_runtime(pci, profile, fb_bytes, resources, golden, Some(clock))
        },
    );
    note_gp107_retirement(pci);
    match result {
        Ok(()) => Ok(true),
        Err(Gp107ClockRunError::Fallback(error)) => {
            unsafe { nv_rs_bringup_note(pci, 0x4c47_01b5, error as u32) };
            Ok(false)
        }
        Err(Gp107ClockRunError::Fatal(error)) => Err(error),
    }
}

/// Chips that take the signed-PMU clock path: GP102 and GP107, and the GP104 GTX 1070 Ti
/// only with `gp104_runtime_boost=1` (the board scope is checked in `prepare_runtime_clock`).
#[cfg(not(nv_rs_edu_guest))]
fn runtime_clock_chip(id: nv_rs_core::gpu::legacy_hal::chip::ChipId) -> bool {
    nv_rs_core::gpu::gp107_boost::runtime_clock_chip(id, gp104_runtime_boost())
}

/// The `gp104_runtime_boost` module parameter (GTX 1070 Ti clock path and MSI service opt-in).
#[cfg(not(nv_rs_edu_guest))]
fn gp104_runtime_boost() -> bool {
    unsafe extern "C" {
        fn nv_rs_gp104_runtime_boost() -> bool;
    }
    unsafe { nv_rs_gp104_runtime_boost() }
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn try_gp107_signed_runtime_with_pcie(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
) -> Result<bool, i32> {
    unsafe extern "C" { fn nv_rs_runtime_is_current(pci: *mut core::ffi::c_void) -> bool; }
    let pci = lease.pci_token();
    if !unsafe { nv_rs_runtime_is_current(pci) } { return Ok(false); }
    if crate::gp107_firmware::is_quarantined(pci) { return Err(-16); }
    {
        let mut guard = unsafe { lease.lock_register_io()? };
        if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp102
            && unsafe { nv_rs_gp102_cold_post() }
        {
            crate::gp102_devinit::post_if_cold(&mut guard)?;
        }
        if profile.id != nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp107 {
            let post = guard.read(nv_rs_core::gpu::legacy_hal::pre_gsp_boot::NV_PTOP_SCRATCH0)?;
            if !nv_rs_core::gpu::legacy_hal::pre_gsp_boot::is_pascal_devinit_completed(post) {
                unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_UNPOSTED, post) };
                return Err(-6);
            }
        }
        // The signed runtime returns before the legacy #1930 latch path; apply the
        // same opt-in PCIe Gen2 declaration/retrain here so the CUDA runtime is not
        // left at Gen1 2.5 GT/s. The pending record lives on the lease and is restored
        // after the runtime retires below.
        if profile.id.is_pascal() && unsafe { nv_rs_pcie_gen2_unlock() } != 0 {
            if !apply_opt_in_pcie_gen2_unlock(pci, &mut guard)
                && guard.pcie_gen2_retained().is_some()
            {
                return Err(-5);
            }
        }
    }
    let result = try_gp107_signed_runtime(lease, profile);
    let mut restore_err: Option<i32> = None;
    if lease.pcie_gen2_backup_pending() {
        match unsafe { lease.lock_register_io() } {
            Ok(mut guard) => {
                if !restore_pcie_gen2_unlock(pci, &mut guard) {
                    restore_err = Some(-5);
                }
            }
            Err(err) => restore_err = Some(err),
        }
    }
    if crate::gp107_firmware::is_quarantined(pci) { return result.and(Err(-16)); }
    if let Some(err) = restore_err { return result.and(Err(err)); }
    result
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn try_gp107_signed_runtime(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
) -> Result<bool, i32> {
    use crate::gp107_firmware;
    unsafe extern "C" {
        fn nv_rs_runtime_is_current(pci: *mut core::ffi::c_void) -> bool;
    }
    let pci = lease.pci_token();
    if !unsafe { nv_rs_runtime_is_current(pci) } {
        return Ok(false);
    }
    let (fb_bytes, debug) = {
        let mut guard = unsafe { lease.lock_register_io()? };
        (
            nv_rs_core::mmu::vram::read_usable_bytes(|reg| guard.read(reg))?,
            guard.read(0x8_7408)? & 0x0010_0000 != 0,
        )
    };
    let fb_bytes = nv_rs_core::mmu::vram::clamp_vram_bytes(fb_bytes, effective_vram_limit_mb(pci));
    if fb_bytes <= 512 << 20 {
        const NOTE_GP107_INSUFFICIENT_VRAM_MIB: u32 = 0x4c47_0026;
        unsafe {
            nv_rs_bringup_note(pci, NOTE_GP107_INSUFFICIENT_VRAM_MIB, (fb_bytes >> 20) as u32)
        };
        return Err(-19);
    }
    unsafe { gp107_firmware::scrub_protected_video(lease, profile.id)? };
    let shadow = fb_bytes.checked_sub(0x0800_0000).ok_or(-19)?;
    let (_, runtime_floor, _) = nv_rs_core::mmu::vram::legacy_vram_window(fb_bytes);
    if shadow <= runtime_floor {
        return Ok(false);
    }
    let protected = shadow.checked_add(0x40000).ok_or(-19)?;
    let graphics = match unsafe { crate::gp107_gr::NonContextInit::request(pci, profile.id, true) } {
        Ok(graphics) => graphics,
        Err(-2) => return Ok(false),
        Err(error) => return Err(error),
    };
    if runtime_clock_chip(profile.id)
        && try_gp107_runtime_clock(lease, profile, &graphics, shadow, fb_bytes)?
    {
        return Ok(true);
    }
    let firmware = match unsafe { gp107_firmware::prepare(profile.id, pci, shadow, protected, debug) } {
        Ok(firmware) => firmware,
        Err(-2) => return Ok(false),
        Err(error) => return Err(error),
    };
    note_gp107_firmware(pci, &firmware)?;
    let result = firmware.run_runtime(lease, shadow, fb_bytes, &graphics, |resources, golden| {
        serve_gp107_runtime(pci, profile, fb_bytes, resources, golden, None)
    });
    note_gp107_retirement(pci);
    result.map(|()| true)
}

#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
fn poll_legacy_ina3221(
    lease: &GpuLease,
    cfg: nv_rs_core::rmapi::nvml_ctrl::VbiosIna3221,
    probe_override: bool,
) -> LegacyIna3221Poll {
    use nv_rs_core::gpu::pmgr_i2c::{
        ina3221_read_board_power_fxp8_8, port_reg, I2cError, INA3221_DIE_ID_3221,
        INA3221_MFG_ID_TI, OFF_OVERRIDE, OVERRIDE_SCL_OUT, OVERRIDE_SDA_OUT,
        OVERRIDE_SIGNALS_ENABLE,
    };
    use nv_rs_core::gpu::registers::RegisterIo;

    let Ok(mut regs) = (unsafe { lease.lock_register_io() }) else {
        return LegacyIna3221Poll::Unavailable {
            code: 1,
            override_rb: 0,
            retryable: true,
        };
    };
    match ina3221_read_board_power_fxp8_8(
        &mut regs,
        u32::from(cfg.port),
        cfg.addr_7bit,
        [
            u32::from(cfg.shunts_fxp8_8[0]),
            u32::from(cfg.shunts_fxp8_8[1]),
            u32::from(cfg.shunts_fxp8_8[2]),
        ],
        |us| unsafe { nv_rs_os_busy_us(us) },
    ) {
        Ok(reading) => {
            if reading.mfg_id != INA3221_MFG_ID_TI || reading.die_id != INA3221_DIE_ID_3221 {
                return LegacyIna3221Poll::Unavailable {
                    code: 7,
                    override_rb: 0,
                    retryable: false,
                };
            }
            let mw = (100..=450_000)
                .contains(&reading.total_mw)
                .then_some(reading.total_mw);
            LegacyIna3221Poll::Identified(mw)
        }
        Err(err) => {
            let (code, retryable) = match err {
                I2cError::InvalidPort => (2, false),
                I2cError::BusError => (3, false),
                I2cError::NoAck => (4, true),
                I2cError::Timeout => (5, true),
                I2cError::BusBusy => (6, true),
            };
            let override_rb = if probe_override {
                if let Some(ov_reg) = port_reg(u32::from(cfg.port), OFF_OVERRIDE) {
                    if let Ok(prev) = regs.read32(ov_reg) {
                        let _ = regs.write32(
                            ov_reg,
                            OVERRIDE_SIGNALS_ENABLE | OVERRIDE_SCL_OUT | OVERRIDE_SDA_OUT,
                        );
                        let rb = regs.read32(ov_reg).unwrap_or(0) as u8;
                        let _ = regs.write32(ov_reg, prev & !OVERRIDE_SIGNALS_ENABLE);
                        rb
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };
            LegacyIna3221Poll::Unavailable {
                code,
                override_rb,
                retryable,
            }
        }
    }
}

/// Pre-GSP Pascal chips that run the LS PMU board-power session (`gp104_pmu_i2c`).
///
/// GP104 and GP106 share the GP10x ACR/SEC2/PMU HAL: the GP106 getter slots
/// (`tools/gp106/pmu_i2c_bundles.py`, chip HAL 0x20) return the same bundles
/// the `gp104-runtime.fw` container carries - ACR HS `0x1143150`, ACR unload
/// image `0x11413c0` with signatures `0x11410e8`, PMU LS `0x1143768`, PMU boot
/// loader `0x11432e0` and SEC2 boot loader `0x11401d8`. The PMU super-surface
/// size for chip word 0x20 is `0x20_7a00`, as for GP104.
#[cfg(not(nv_rs_edu_guest))]
const fn pascal_pmu_i2c_chip(id: nv_rs_core::gpu::legacy_hal::chip::ChipId) -> bool {
    match id {
        nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104
        | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp106 => true,
        _ => false,
    }
}

#[inline(never)]
fn boot_maxwell_pascal_pre_gsp_inner(
    lease: &GpuLease,
    profile: &'static nv_rs_core::gpu::legacy_hal::chip::ChipProfile,
    level: u32,
    runtime: bool,
) -> Result<(), i32> {
    use nv_rs_core::gpu::legacy_hal::{chip::ChipId, mmu_v2_pascal, pre_gsp_boot, MmioOp};

    // Kepler GK10x is recognized (admission, identity, classes, VRAM sizing),
    // but the 470.256.02 pre-GSP HAL (devinit, MMU/TLB, FIFO, GR/FECS/PMU/ACR
    // and firmware route) is not ported. Refuse before touching BAR0 or
    // requesting firmware, so a Kepler open is a pure -EOPNOTSUPP refusal.
    if profile.id.is_kepler() {
        let pci = lease.pci_token();
        if unsafe { nv_rs_hardware_inventory() } {
            // Read-only diagnostic: run the measured FBPA sizing arm end-to-end
            // and log lo/hi halves. A read failure must not change the refusal.
            let bytes = match unsafe { lease.lock_register_io() } {
                Ok(mut guard) => nv_rs_core::mmu::vram::read_vram_bytes_for_family(
                    nv_rs_core::gpu::chip_arch::ArchFamily::Kepler,
                    |reg| guard.read(reg).ok(),
                )
                .unwrap_or(0),
                Err(_) => 0,
            };
            unsafe {
                nv_rs_bringup_note(pci, NOTE_KEPLER_VRAM_LO, bytes as u32);
                nv_rs_bringup_note(pci, NOTE_KEPLER_VRAM_HI, (bytes >> 32) as u32);
            }
        }
        return Err(-95);
    }

    let pci = lease.pci_token();
    unsafe {
        unsafe extern "C" {
            fn nv_rs_pci_bus_master(pci: *mut core::ffi::c_void, enable: bool) -> i32;
        }
        let _ = nv_rs_pci_bus_master(pci, true);
        open_trace_note(pci, 0x06);
        nv_rs_bringup_note(pci, NOTE_LEGACY_CHIP, profile.hal_index);
        nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 1);
    }
    if level == 0 {
        return Err(-95);
    }
    #[cfg(not(nv_rs_edu_guest))]
    if runtime {
        let _api = unsafe { ApiGuard::acquire() };
        unsafe { crate::rmapi_node::check_pci_runtime_recovery(pci) }?;
    }
    if runtime && matches!(profile.id, nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp102 | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104 | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp106 | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp107)
        && try_gp107_signed_runtime_with_pcie(lease, profile)?
    {
        return Ok(());
    }

    // Load the Maxwell/Pascal pre-GSP firmware pack (gm20x.fw / gp100.fw / gp10x.fw) in
    // sleepable context before locking BAR0 register I/O.
    let legacy_fw = unsafe { LoadedPack::request_legacy(pci, profile.id) };
    #[cfg(not(nv_rs_edu_guest))]
    let gp104_runtime_fw = if runtime && pascal_pmu_i2c_chip(profile.id) {
        // SAFETY: called in sleepable first-open context with no register lock held and a valid `pci` token.
        Some(unsafe { LoadedPack::request_gp104_runtime(pci) })
    } else {
        None
    };
    match &legacy_fw {
        Ok(loaded) => {
            let count = loaded.pack().map(|p| p.len()).unwrap_or(0);
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_FW, count) };
        }
        Err(error) => {
            // The pack is the ACR/HS image. RM queries still run without it, so
            // the open continues; GSP firmware aborts because that image is the RM.
            let errno = match error {
                firmware_pack::Error::Request(code) => *code,
                firmware_pack::Error::Format(_) => -22,
            };
            let what = profile.id.missing_firmware_log();
            unsafe {
                nv_rs_bringup_note(pci, NOTE_LEGACY_FW, 0);
                nv_rs_legacy_fw_log(pci, what.as_ptr(), errno);
            }
        }
    }

    #[cfg(not(nv_rs_edu_guest))]
    if pascal_pmu_i2c_chip(profile.id) {
        crate::gp104_pmu_i2c::reconcile_recovery(lease, gp104_runtime_fw.as_ref())?;
    }

    let mut guard = unsafe { lease.lock_register_io() }?;
    let recovery_key = crate::gpu_registry::key_for(lease)?.generation();

    #[cfg(not(nv_rs_edu_guest))]
    if runtime
        && profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp102
        && unsafe { nv_rs_gp102_cold_post() }
    {
        crate::gp102_devinit::post_if_cold(&mut guard)?;
    }


    if profile.id.is_pascal() && profile.id != nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp107 {
        let post = guard.read(pre_gsp_boot::NV_PTOP_SCRATCH0)?;
        if !pre_gsp_boot::is_pascal_devinit_completed(post) {
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_UNPOSTED, post) };
            return Err(-6);
        }
    }


    // A waiting Gen2 recovery record whose card identity could not be verified at probe
    // (stored DSN present, incoming DSN unreadable) is re-verified before any hardware
    // setup; while it stays unresolved the open fails closed with the record and its
    // module pin held, and the snapshot is never applied to an unverified card.
    if guard.pcie_gen2_unresolved() && !guard.retry_pcie_gen2_identity() {
        restore_prior_memory_tuning(pci, lease, &mut guard);
        // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
        unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 6) };
        return Err(-5);
    }
    // A pending PCIe Gen2 declaration-latch recovery record from an earlier failed
    // restore is retried before any other hardware setup (devinit, PCIe override,
    // memory tuning), regardless of the module parameter; the parameter below gates
    // only a new unlock. A failed retry still restores pending memory tuning first.
    if guard.pcie_gen2_retained().is_some() && !restore_pcie_gen2_unlock(pci, &mut guard) {
        restore_prior_memory_tuning(pci, lease, &mut guard);
        return Err(-5);
    }
    // Outstanding bridge-side Gen2 obligations are discharged in the common
    // pre-dispatch startup path (`nv_rs_gpu_first_open`), before architecture
    // dispatch (see the inner path above).
    // A waiting, module-pinned Gen2 recovery record of this card's verified DSN that
    // was captured at another PCI address can never be adopted by exact link; retire
    // it only once the card's own state proves the obligation is already gone (see
    // the inner path above; an address mismatch alone is never restoration). An
    // unrestored record of this card fails the open closed.
    match guard.retire_pcie_gen2_recovery_if_gone() {
        crate::gpu::Gen2RetireVerdict::CardUnrestored => {
            restore_prior_memory_tuning(pci, lease, &mut guard);
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 7) };
            return Err(-5);
        }
        crate::gpu::Gen2RetireVerdict::BridgeUnverifiable => {
            // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_PCIE_GEN2_UNLOCK, 9) };
        }
        _ => {}
    }

    // 0. 3-tier VRAM sizing (Maxwell: per-FBPA CSTATUS sum of `_nv043986rm`/`_nv043987rm`,
    //    Pascal `0x100ce0` bitfield; stock uses `_nv041679rm` from GP102, GP100 takes `_nv043987rm`),
    //    NV_PMC_ENABLE (0x200) & NV_PTOP_DEVICE_INFO (0x22700, _nv028142rm) runlist discovery.
    let family = if profile.id.is_pascal() {
        nv_rs_core::gpu::chip_arch::ArchFamily::Pascal
    } else if profile.id.is_maxwell_gen1() {
        // GM107/GM108 (HAL 0x18/0x19) take `_nv043986rm`; `hal_index <= 1` never matched (#245).
        nv_rs_core::gpu::chip_arch::ArchFamily::Maxwell1
    } else {
        nv_rs_core::gpu::chip_arch::ArchFamily::Maxwell2
    };
    #[cfg(nv_rs_edu_guest)]
    let posted_vram = None;
    #[cfg(not(nv_rs_edu_guest))]
    let posted_vram = if runtime
        && matches!(
            profile.id,
            nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp104
                | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp106
                | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp107
                | nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp108
        )
    {
        // SAFETY: nv_rs_pascal_cold_post_unverified (gpu_owner.c) takes no arguments and only
        // returns a read-only (0400) module parameter that is fixed once the module is loaded.
        let allow_unverified = unsafe { nv_rs_pascal_cold_post_unverified() };
        crate::devinit_bringup::gp104_runtime_vram(
            &mut guard,
            lease.device()?,
            allow_unverified,
            &legacy_fw,
        )?
    } else {
        None
    };
    let probed_vram_bytes = posted_vram.or_else(|| {
        nv_rs_core::mmu::vram::read_vram_bytes_for_family(family, |reg| guard.read(reg).ok())
    });
    // Capacity admission precedes every dependent hardware setup (PCIe and HBM
    // restore/tune below): a cold GP100 with no physical probe fails here with
    // -5 before any NEW obligation is created. Pre-existing retained state is
    // not orphaned: a pending HBM/GDDR5X baseline stays owned by the lease and
    // is retried on the next open, and the wrapper-owned flush page is retired
    // or retained by its own path - this early return does not claim complete
    // initial hardware quiescence. The configured vram_limit_mb clamp is
    // applied after admission, so a probed board with a small administrative
    // limit stays admitted and is clamped, never rejected.
    let probed = probed_vram_bytes.is_some();
    // Tesla M60 / P40 are gated like GP100 (no synthetic 16 GiB admission without a physical probe).
    let pci_device = lease.device()?;
    let vram_bytes = match nv_rs_core::mmu::vram::legacy_runtime_capacity(
        profile.id,
        pci_device,
        probed,
        probed_vram_bytes.unwrap_or(0),
        effective_vram_limit_mb(pci),
    ) {
        Some(bytes) => bytes,
        None => {
            // No NEW obligation exists yet, but a retained HBM baseline from
            // an earlier session still belongs to this board: attempt its
            // restore so repeated failed opens cannot leave it dangling.
            // Tuning and initialization stay refused.
            if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100 {
                if let Some(pending) = lease.gp100_hbm_baseline() {
                    if restore_gp100_hbm_baseline(pci, &mut guard, pending) {
                        lease.clear_gp100_hbm_baseline();
                    }
                }
            }
            return Err(-5);
        }
    };
    // USERD-BAR1 eligibility keeps the base semantics for every legacy chip
    // (physically probed and clamped to at least 256 MiB); it is deliberately
    // independent of the GP100 admission gate above.
    // USERD eligibility uses the base pre-promotion computation: the
    // probed value (or the absent-probe fallback) clamped by the limit.
    // A small measured probe must NOT be promoted by the RM fallback when
    // deciding whether USERD BAR1 setup may run.
    let eligible_bytes = nv_rs_core::mmu::vram::clamp_vram_bytes(
        probed_vram_bytes.unwrap_or(16 * 1024 * 1024 * 1024),
        effective_vram_limit_mb(pci),
    );
    let userd_eligible =
        nv_rs_core::mmu::vram::legacy_userd_eligible(probed_vram_bytes.is_some(), eligible_bytes);
    // Opt-in PCIe link-speed override (Gen1->Gen2/Gen3 for P104-100/P106-100/CMP 100-100, #168).
    let _ = apply_opt_in_pcie_gen_override(
        pci,
        &mut guard,
        nv_rs_core::gpu::pcie_bif::PcieSpeed::Gen3,
        |us| unsafe { nv_rs_os_busy_us(us) },
    );
    // Opt-in GP100 (Tesla P100 / CMP 100-100) HBM2 clock override (default 0=stock, #1 #170).
    // Any pending baseline from an earlier failed restore or unverified tune lives in `KernelGpu`
    // (outliving this call) and MUST be restored before any new tuning or ACR/FECS bring-up.
    if profile.id == nv_rs_core::gpu::legacy_hal::chip::ChipId::Gp100 {
        if let Some(pending) = lease.gp100_hbm_baseline() {
            if restore_gp100_hbm_baseline(pci, &mut guard, pending) {
                lease.clear_gp100_hbm_baseline();
            } else {
                return Err(-5);
            }
        }
        if !lease.reserve_gp100_hbm_slot() {
            // Retained baseline table full: leave GP100 at stock rather than tuning without recovery storage.
        } else {
            match apply_opt_in_gp100_hbm(pci, &mut guard) {
                Gp100HbmTuneOutcome::Unchanged => {
                    lease.release_unused_gp100_hbm_slot();
                }
                Gp100HbmTuneOutcome::Tuned { baseline } => {
                    lease.record_gp100_hbm_baseline(baseline);
                }
                Gp100HbmTuneOutcome::FailedUnverified { baseline } => {
                    lease.record_gp100_hbm_baseline(baseline);
                    if restore_gp100_hbm_baseline(pci, &mut guard, baseline) {
                        lease.clear_gp100_hbm_baseline();
                    }
                    return Err(-5);
                }
            }
        }
    }
    // Opt-in Pascal GP102/GP104 GDDR5X runtime memory-timing tightening (#171).
    // Any pending baseline from an earlier failed restore or failed rollback lives in
    // `RETAINED_GDDR5X_BASELINES` (outliving this call) and MUST be restored before any
    // new tuning or ACR/FECS bring-up.
    if profile.id.is_pascal() {
        if let Some(pending) = load_retained_gddr5x_baseline(recovery_key) {
            if nv_rs_core::gpu::gddr5x_timings::restore_baseline(&mut guard, &pending).is_ok() {
                clear_retained_gddr5x_baseline(recovery_key);
            } else {
                return Err(-5);
            }
        }
        match apply_opt_in_gddr5x_timings(pci, &mut guard) {
            Gddr5xApplyOutcome::Unchanged => {}
            Gddr5xApplyOutcome::Applied(snap) => {
                retain_gddr5x_baseline(recovery_key, snap);
            }
            Gddr5xApplyOutcome::RollbackFailed(snap) => {
                retain_gddr5x_baseline(recovery_key, snap);
                if nv_rs_core::gpu::gddr5x_timings::restore_baseline(&mut guard, &snap).is_ok() {
                    clear_retained_gddr5x_baseline(recovery_key);
                }
                return Err(-5);
            }
        }
    }

    // Opt-in PCIe Gen2 declaration latch (P106-090/P104-100 Pascal mining cards, #397).
    // Placed after the HBM/GDDR5X opt-ins so those error exits cannot strand the latch;
    // a pending Gen2 record was already retried right after acquiring the register guard.
    // A failed apply unwinds earlier HBM/GDDR5X tuning and leaves the record pending.
    // SAFETY: `nv_rs_pcie_gen2_unlock` only reads the module parameter and has no preconditions.
    if runtime && profile.id.is_pascal() && unsafe { nv_rs_pcie_gen2_unlock() } != 0 {
        if !apply_opt_in_pcie_gen2_unlock(pci, &mut guard)
            && guard.pcie_gen2_retained().is_some()
        {
            // Latch rollback was not confirmed; unwind earlier memory tuning, keep the
            // record pending and fail closed.
            restore_prior_memory_tuning(pci, lease, &mut guard);
            return Err(-5);
        }
    }

    let init_res: Result<u64, i32> = (|| {
        let _pmc_enable = guard.read(0x0000_0200).unwrap_or(0);
        let _ptop = pre_gsp_boot::parse_ptop_device_info(|reg| guard.read(reg).ok());
        // CE0 serves runlist 4 and CE2 shares runlist 0 with GR0 on the GTX 750 Ti, the Quadro
        // K1200, the Tesla M10, the GTX 850M and the Quadro M2000M.
        if runtime
            && profile.id == ChipId::Gm107
            && matches!(pci_device, 0x1380 | 0x1391 | 0x13b0 | 0x13bc | 0x13bd)
        {
            mc_load::enable_gm107_copy_engines(&mut McRegisters(&mut guard))
                .map_err(status_errno)?;
        }
        // GM10x (GM107/GM108) lacks GM20x's per-VAS big-page bit (0x100c80 bit 11) and
        // selects 128 KiB big pages globally at init (`_nv045759rm`, #1337): clear `0x100c80`
        // bit 0 and set broadcast LTC `0x17e264` bit 1 before any page directory is bound.
        if runtime && profile.id.is_maxwell_gen1() {
            nv_rs_core::gpu::legacy_hal::mmu_v1::init_gm10x_big_page_128k(
                profile.id,
                &mut McRegisters(&mut guard),
            )
            .map_err(status_errno)?;
        }
        // 1. ACR bootstrap plan (`_nv016915rm` GM10X unsupported, `_nv016827rm` GM20X PMU,
        //    `_nv016828rm` GP100 PMU, `_nv016888rm` GP102..GP108 SEC2) + WPR1 bounds query
        //    + live HS Falcon ACR execution when the extracted firmware pack is installed.
        match pre_gsp_boot::acr_bootstrap_plan(profile.id) {
            Ok(plan) => {
                unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_ACR, plan.falcon_base) };
                let wpr_ops = pre_gsp_boot::encode_wpr_query_mmio();
                let _ = exec_legacy_mmio_ops(&mut guard, &wpr_ops)?;
                if let Ok(loaded) = &legacy_fw {
                    if let Ok(pack) = loaded.pack() {
                        if let Ok(mb0) = run_legacy_acr_hs_falcon(
                            &mut guard,
                            &pack,
                            profile.id,
                            plan.falcon_base,
                        ) {
                            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_ACR_MB0, mb0) };
                        }
                    }
                }
            }
            Err(_) => {
                // GM107/GM108: ACR not supported (`0x56`), proceed cleanly without ACR.
                unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_ACR, 0) };
            }
        }

        // 2. PMU PRI engine reset (`_nv052252rm` on GP102..GP108: `0x10a3c0` + 10 readbacks).
        if profile.pmu_pri_reset {
            let mut pmu_ops = [MmioOp::Read32 { reg: 0 }; 11];
            if let Ok(n) = pre_gsp_boot::pmu_pri_reset_mmio(profile.id, false, &mut pmu_ops) {
                let _ = exec_legacy_mmio_ops(&mut guard, &pmu_ops[..n])?;
            }
        }

        // 3. Pascal `0xb069` single-queue replayable fault interrupt (`_nv040696rm`: `0x160 = 0x200`).
        if profile.id.is_pascal() {
            if let Ok(op) =
                mmu_v2_pascal::fault_intr_mmio(mmu_v2_pascal::PASCAL_FAULT_QUEUE_REPLAYABLE, true)
            {
                let _ = exec_legacy_mmio_ops(&mut guard, &[op])?;
            }
        }

        // 4. FECS golden context size discovery (`FECS_METHOD_DISCOVER_IMAGE_SIZE = 0x10`).
        let fecs_ops =
            pre_gsp_boot::fecs_method_push_mmio(pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE, 0);
        let fecs_size = exec_legacy_mmio_ops(&mut guard, &fecs_ops)?;
        let main_ctx_size = if fecs_size >= 0x1000
            && fecs_size != u32::MAX
            && (fecs_size & 0xffff_0000) != 0xbadf_0000
        {
            // Existing pre-GSP bring-up pushes FECS method 0x04 (`halt_pipeline`, not
            // `FECS_METHOD_WFI_GOLDEN_SAVE` 0x09) with data 0 when FECS returned a valid size.
            // Keep the wire sequence unchanged until stock 580 evidence settles whether 0x04
            // should be dropped (#1918); full golden-save bring-up is tracked separately.
            let halt_ops =
                pre_gsp_boot::fecs_method_push_mmio(pre_gsp_boot::FECS_METHOD_HALT_PIPELINE, 0);
            let _ = exec_legacy_mmio_ops(&mut guard, &halt_ops);
            u64::from(fecs_size)
        } else {
            0x18_0000
        };
        unsafe {
            nv_rs_bringup_note(pci, NOTE_LEGACY_FECS_SZ, main_ctx_size as u32);
            nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 2);
        }
        Ok(main_ctx_size)
    })();
    let main_ctx_size = match init_res {
        Ok(sz) => sz,
        Err(err) => {
            restore_prior_memory_tuning(pci, lease, &mut guard);
            if guard.pcie_gen2_retained().is_some() {
                let _ = restore_pcie_gen2_unlock(pci, &mut guard);
            }
            return Err(err);
        }
    };

    drop(guard);

    #[cfg(not(nv_rs_edu_guest))]
    if runtime {
        unsafe extern "C" {
            fn nv_rs_runtime_park_wait(pci: *mut core::ffi::c_void) -> i32;
            fn nv_rs_runtime_gr_reset_complete(pci: *mut core::ffi::c_void, rc: i32);
            fn nv_rs_runtime_hshub_complete(pci: *mut core::ffi::c_void, rc: i32);
        }
        // SAFETY: `lease` keeps `pci` live. ApiGuard holds the RM API lock for activation,
        // initial telemetry and retirement. Parked ticks use the non-blocking node lock.
        unsafe {
            // Register and publish a storm-guarded cold PCI IRQ owner for Pascal
            // (`GP100`..`GP108` share `NV_PMC_INTR_EN_{SET,CLEAR}_0` `0x160`/`0x180`
            // and `XVE_EOI` `0x88704` with GV100) before `activate_legacy_runtime()`
            // calls `arm_pgraph_irq()`. `ColdRegistration::register` intentionally
            // masks all PMC stall bits (`0x180 = u32::MAX`, including the pre-runtime
            // `0x200` HUB bit) so no unowned HUB interrupt can storm the Linux MSI
            // vector until Pascal HUB replayable-fault IRQ service is wired. Maxwell
            // uses direct R/W `0x140` and stays on polling until a Maxwell-specific
            // mask/EOI servicer exists.
            // Declared before `_api` so teardown runs `deactivate_runtime` -> drop
            // `_api` -> clear `COLD_IRQ_HANDLE` -> `nv_rs_irq_close`.
            let _pascal_irq = if profile.id.is_pascal() {
                match lease
                    .lock_register_io()
                    .and_then(|mut g| ColdRegistration::register(&mut g))
                {
                    Ok(irq) => Some(PublishedColdIrq::new(pci, irq)),
                    Err(err) => {
                        nv_rs_bringup_note(pci, NOTE_LEGACY_IRQ_FAIL, err as u32);
                        None
                    }
                }
            } else {
                None
            };
            // `nv_rs_runtime_park_wait` drops the RM API lock while parked and takes it
            // again at stop, so the caller must own it across activate, park and
            // deactivate, as the GV100 path (`ApiGuard`) and `ga10x::open` do. Without
            // it this thread exits holding the lock and the next remove deadlocks.
            let _api = ApiGuard::acquire();
            if let Err(act_err) = crate::rmapi_node::activate_legacy_runtime(
                pci,
                profile,
                main_ctx_size,
                vram_bytes,
                userd_eligible,
                None,
                None,
            ) {
                let cleanup_err = restore_legacy_memory_baselines(pci, lease, profile.id.is_pascal());
                if lease.pcie_gen2_backup_pending() {
                    let code = cleanup_err.unwrap_or(-5);
                    // SAFETY: `pci` is the lease's live PCI token; the note helper only logs a dword.
                    unsafe {
                        nv_rs_bringup_note(
                            pci,
                            NOTE_LEGACY_PCIE_GEN2_UNLOCK,
                            0x0010_0000 | (code as u32 & 0xffff),
                        )
                    };
                }
                return Err(act_err);
            }
            let mut legacy_ina3221 = crate::rmapi_node::legacy_ina3221_config(pci);
            let mut pmu_i2c_err: Option<i32> = None;
            let mut pmu_i2c = match (legacy_ina3221, gp104_runtime_fw.as_ref()) {
                (Some(_), Some(fw)) => match crate::gp104_pmu_i2c::Session::start(
                    lease,
                    fw,
                    probed_vram_bytes,
                    vram_bytes,
                ) {
                    Ok(session) => Some(session),
                    Err(crate::gp104_pmu_i2c::StartError::Clean(_)) => None,
                    Err(crate::gp104_pmu_i2c::StartError::Unresolved(err)) => {
                        pmu_i2c_err = Some(err);
                        None
                    }
                },
                _ => None,
            };
            let mut park_err: Option<i32> = pmu_i2c_err;
            if park_err.is_none() {
                let init_power_mw = match legacy_ina3221 {
                    None => {
                        nv_rs_bringup_note(pci, NOTE_LEGACY_INA3221, 0xff00_0000);
                        None
                    }
                    Some(cfg) => {
                        let hdr = (u32::from(cfg.port) << 24) | (u32::from(cfg.addr_7bit) << 16);
                        if let Some(session) = pmu_i2c.as_mut() {
                            let mw = session.poll_power_mw(lease, cfg);
                            nv_rs_bringup_note(
                                pci,
                                NOTE_LEGACY_INA3221,
                                hdr | if mw.is_some() { 0 } else { 0x0500 },
                            );
                            mw
                        } else {
                            match poll_legacy_ina3221(lease, cfg, true) {
                                LegacyIna3221Poll::Identified(mw) => {
                                    nv_rs_bringup_note(pci, NOTE_LEGACY_INA3221, hdr);
                                    mw
                                }
                                LegacyIna3221Poll::Unavailable {
                                    code,
                                    override_rb,
                                    retryable,
                                } => {
                                    nv_rs_bringup_note(
                                        pci,
                                        NOTE_LEGACY_INA3221,
                                        hdr | (u32::from(code) << 8) | u32::from(override_rb),
                                    );
                                    if !retryable {
                                        legacy_ina3221 = None;
                                    }
                                    None
                                }
                            }
                        }
                    }
                };
                crate::rmapi_node::update_live_telemetry(pci, 0, None, init_power_mw, None, true);
                nv_rs_bringup_note(pci, NOTE_LEGACY_STAGE, 3);
                if let Some(what) = profile.id.no_compute_log() {
                    nv_rs_legacy_fw_log(pci, what.as_ptr(), -95);
                }
                loop {
                    match nv_rs_runtime_park_wait(pci) {
                        0 => break,
                        1 => {
                            nv_rs_runtime_gr_reset_complete(pci, -95);
                            crate::rmapi_engine::notify_gr_reset_complete(pci);
                        }
                        2 => {
                            let hw_power_mw = legacy_ina3221.and_then(|cfg| {
                                if let Some(session) = pmu_i2c.as_mut() {
                                    session.poll_power_mw(lease, cfg)
                                } else {
                                    match poll_legacy_ina3221(lease, cfg, false) {
                                        LegacyIna3221Poll::Identified(mw) => mw,
                                        LegacyIna3221Poll::Unavailable { .. } => None,
                                    }
                                }
                            });
                            crate::rmapi_node::update_live_telemetry(
                                pci, 0, None, hw_power_mw, None, false,
                            );
                        }
                        3 => nv_rs_runtime_hshub_complete(pci, -95),
                        rc => {
                            if rc < 0 {
                                park_err = Some(rc);
                            }
                            break;
                        }
                    }
                }
            }
            let stop_err = if let Some(session) = pmu_i2c.take() {
                let pack_ref = gp104_runtime_fw
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|l| l.pack().ok());
                session.stop(lease, pack_ref.as_ref()).err()
            } else {
                None
            };
            // Invalidate live power telemetry on legacy runtime retirement so a stopped
            // producer never leaves a stale reading in RMAPI GPU facts.
            crate::rmapi_node::update_live_telemetry(pci, 0, None, None, None, true);
            let restore_err =
                restore_legacy_memory_baselines(pci, lease, profile.id.is_pascal());
            let retired = crate::rmapi_node::deactivate_runtime(pci);
            return stop_err.or(restore_err).or(park_err).map_or(retired, Err);
        }
    }

    let restore_err = restore_legacy_memory_baselines(pci, lease, false);

    if let Some(err) = restore_err {
        Err(err)
    } else if runtime {
        Ok(())
    } else {
        Err(-95)
    }
}

#[inline(never)]
fn restore_legacy_memory_baselines(
    pci: *mut core::ffi::c_void,
    lease: &GpuLease,
    disable_pascal_fault_intr: bool,
) -> Option<i32> {
    use nv_rs_core::gpu::legacy_hal::mmu_v2_pascal;
    let has_gp100_hbm = lease.gp100_hbm_baseline().is_some();
    let has_gddr5x = load_retained_gddr5x_baseline(gddr5x_baseline_key(lease)).is_some();
    let has_pcie_gen2 = lease.pcie_gen2_backup_pending();
    if !has_gp100_hbm && !has_gddr5x && !has_pcie_gen2 && !disable_pascal_fault_intr {
        return None;
    }
    let mut restore_err: Option<i32> = None;
    match unsafe { lease.lock_register_io() } {
        Ok(mut g) => {
            if let Some(base) = lease.gp100_hbm_baseline() {
                if restore_gp100_hbm_baseline(pci, &mut g, base) {
                    lease.clear_gp100_hbm_baseline();
                } else {
                    restore_err = Some(-5);
                }
            }
            if let Some(snap) = load_retained_gddr5x_baseline(gddr5x_baseline_key(lease)) {
                if nv_rs_core::gpu::gddr5x_timings::restore_baseline(&mut g, &snap).is_ok() {
                    clear_retained_gddr5x_baseline(gddr5x_baseline_key(lease));
                } else if restore_err.is_none() {
                    restore_err = Some(-5);
                }
            }
            if has_pcie_gen2 && !restore_pcie_gen2_unlock(pci, &mut g) && restore_err.is_none() {
                restore_err = Some(-5);
            }
            if disable_pascal_fault_intr
                && let Ok(op) = mmu_v2_pascal::fault_intr_mmio(
                    mmu_v2_pascal::PASCAL_FAULT_QUEUE_REPLAYABLE,
                    false,
                )
            {
                let _ = exec_legacy_mmio_ops(&mut g, &[op]);
            }
        }
        Err(err) => {
            if has_gp100_hbm {
                unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_LOCK_FAIL, err as u32) };
                restore_err = Some(err);
            }
            if has_gddr5x && restore_err.is_none() {
                restore_err = Some(err);
            }
            if has_pcie_gen2 && restore_err.is_none() {
                restore_err = Some(err);
            }
        }
    }
    restore_err
}

/// Resolves the effective opt-in downward VRAM ceiling (MiB) for `pci`, honoring
/// per-BDF `vram_limit_mb_map` overrides over the global `vram_limit_mb` (#174).
/// Kept `#[inline(never)]` so the 256-byte map buffer stays out of caller frames.
#[inline(never)]
pub(crate) fn effective_vram_limit_mb(pci: *mut core::ffi::c_void) -> u32 {
    let global = unsafe { nv_rs_vram_limit_mb() };
    let mut map_buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let map_len =
        unsafe { nv_rs_vram_limit_mb_map_copy(map_buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
    if map_len == 0 {
        return global;
    }
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    if unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
        let slice = unsafe { core::slice::from_raw_parts(map_buf.as_ptr().cast::<u8>(), map_len) };
        nv_rs_core::mmu::vram::effective_vram_limit_mb_for_bdf(global, slice, dom, bus, dev, func)
    } else {
        global
    }
}

enum Gp100HbmTuneOutcome {
    Unchanged,
    Tuned {
        baseline: nv_rs_core::gpu::hbm_clock::HbmCoeff,
    },
    FailedUnverified {
        baseline: nv_rs_core::gpu::hbm_clock::HbmCoeff,
    },
}

#[inline(never)]
fn restore_gp100_hbm_baseline(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
    base: nv_rs_core::gpu::hbm_clock::HbmCoeff,
) -> bool {
    let ok = nv_rs_core::gpu::hbm_clock::restore_hbm_for_profile(
        guard,
        &nv_rs_core::gpu::hbm_clock::PROFILE_GP100,
        base,
        |us| unsafe { nv_rs_os_busy_us(us) },
    );
    if !ok {
        unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_RESTORE_FAIL, base.0) };
    }
    ok
}

/// Applies opt-in GP100 (Tesla P100 / CMP 100-100) HBM2 clock override (#1, #170).
/// Kept `#[inline(never)]` so the 256-byte BDF map buffer stays out of the caller's frame.
#[inline(never)]
fn apply_opt_in_gp100_hbm(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) -> Gp100HbmTuneOutcome {
    use nv_rs_core::gpu::hbm_clock::{
        effective_hbm_ndiv_for_bdf, set_hbm_ndiv_for_profile, HbmArch, HbmUnlockStatus,
        PROFILE_GP100,
    };
    let global_ndiv = unsafe { nv_rs_p100_hbm_ndiv() };
    let mut map_buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let map_len =
        unsafe { nv_rs_p100_hbm_ndiv_map_copy(map_buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    let target = if map_len > 0
        && unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) }
    {
        let slice = unsafe { core::slice::from_raw_parts(map_buf.as_ptr().cast::<u8>(), map_len) };
        effective_hbm_ndiv_for_bdf(global_ndiv, slice, dom, bus, dev, func)
    } else if global_ndiv > u32::from(u8::MAX) {
        u8::MAX
    } else {
        global_ndiv as u8
    };
    if target == 0 {
        return Gp100HbmTuneOutcome::Unchanged;
    }
    match set_hbm_ndiv_for_profile(guard, &PROFILE_GP100, target, |us| unsafe {
        nv_rs_os_busy_us(us);
    }) {
        HbmUnlockStatus::Unlocked { from, to, lock_us } => {
            unsafe {
                nv_rs_hbm_clock_arch_log(
                    HbmArch::Gp100.log_id(),
                    PROFILE_GP100.coeff_khz(from),
                    PROFILE_GP100.coeff_khz(to),
                    u32::from(from.ndiv()),
                    u32::from(to.ndiv()),
                    lock_us,
                );
            }
            Gp100HbmTuneOutcome::Tuned { baseline: from }
        }
        HbmUnlockStatus::FailedUnverified { from } => {
            unsafe { nv_rs_bringup_note(pci, NOTE_LEGACY_HBM_RESTORE_FAIL, from.0) };
            Gp100HbmTuneOutcome::FailedUnverified { baseline: from }
        }
        _ => Gp100HbmTuneOutcome::Unchanged,
    }
}

struct RetainedGddr5xBaseline {
    generation: core::sync::atomic::AtomicU64,
    boot0: core::sync::atomic::AtomicU32,
    config3: core::sync::atomic::AtomicU32,
    config4: core::sync::atomic::AtomicU32,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_RETAINED_GDDR5X: RetainedGddr5xBaseline = RetainedGddr5xBaseline {
    generation: core::sync::atomic::AtomicU64::new(0),
    boot0: core::sync::atomic::AtomicU32::new(0),
    config3: core::sync::atomic::AtomicU32::new(0),
    config4: core::sync::atomic::AtomicU32::new(0),
};

static RETAINED_GDDR5X_BASELINES: [RetainedGddr5xBaseline; 16] = [EMPTY_RETAINED_GDDR5X; 16];

fn retain_gddr5x_baseline(key: u64, snap: nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot) {
    use core::sync::atomic::Ordering;
    for slot in RETAINED_GDDR5X_BASELINES.iter() {
        if slot.generation.load(Ordering::Acquire) == key {
            // Preserve the original factory snapshot if already retained.
            return;
        }
    }
    for slot in RETAINED_GDDR5X_BASELINES.iter() {
        if slot
            .generation
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            slot.boot0.store(snap.boot0, Ordering::Release);
            slot.config3.store(snap.config3, Ordering::Release);
            slot.config4.store(snap.config4, Ordering::Release);
            return;
        }
    }
}

fn load_retained_gddr5x_baseline(
    key: u64,
) -> Option<nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot> {
    use core::sync::atomic::Ordering;
    for slot in RETAINED_GDDR5X_BASELINES.iter() {
        if slot.generation.load(Ordering::Acquire) == key {
            let boot0 = slot.boot0.load(Ordering::Acquire);
            if boot0 == 0 {
                return None;
            }
            return Some(nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot {
                boot0,
                fbio_broadcast: 0,
                timing1_refresh: 0,
                config0: 0,
                config1: 0,
                config2: 0,
                config3: slot.config3.load(Ordering::Acquire),
                config4: slot.config4.load(Ordering::Acquire),
            });
        }
    }
    None
}

fn clear_retained_gddr5x_baseline(key: u64) {
    use core::sync::atomic::Ordering;
    for slot in RETAINED_GDDR5X_BASELINES.iter() {
        if slot.generation.load(Ordering::Acquire) == key {
            slot.boot0.store(0, Ordering::Release);
            slot.config3.store(0, Ordering::Release);
            slot.config4.store(0, Ordering::Release);
            slot.generation.store(0, Ordering::Release);
            return;
        }
    }
}

enum Gddr5xApplyOutcome {
    Unchanged,
    Applied(nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot),
    RollbackFailed(nv_rs_core::gpu::gddr5x_timings::Gddr5xTimingSnapshot),
}

/// Applies opt-in Pascal GP102/GP104 GDDR5X runtime memory timings (#171).
/// Kept `#[inline(never)]` so the 256-byte BDF map buffer stays out of the caller's frame.
#[inline(never)]
fn apply_opt_in_gddr5x_timings(
    pci: *mut core::ffi::c_void,
    guard: &mut LockedGpuRegisters,
) -> Gddr5xApplyOutcome {
    use nv_rs_core::gpu::gddr5x_timings::{
        apply_profile, effective_profile_for_bdf, Gddr5xTimingError, Gddr5xTimingProfile,
    };
    let global_raw = unsafe { nv_rs_gddr5x_timing_profile() };
    let mut map_buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
    let map_len =
        unsafe { nv_rs_gddr5x_timing_map_copy(map_buf.as_mut_ptr().cast::<u8>(), 256) }.min(256);
    let mut dom = 0u16;
    let mut bus = 0u8;
    let mut dev = 0u8;
    let mut func = 0u8;
    let target =
        if map_len > 0 && unsafe { nv_rs_pci_bdf(pci, &mut dom, &mut bus, &mut dev, &mut func) } {
            let map_slice =
                unsafe { core::slice::from_raw_parts(map_buf.as_ptr().cast::<u8>(), map_len) };
            effective_profile_for_bdf(global_raw, map_slice, dom, bus, dev, func)
        } else {
            Gddr5xTimingProfile::from_raw(global_raw).unwrap_or(Gddr5xTimingProfile::Stock)
        };
    if target == Gddr5xTimingProfile::Stock {
        return Gddr5xApplyOutcome::Unchanged;
    }
    match apply_profile(guard, target) {
        Ok(outcome) => {
            unsafe {
                nv_rs_gddr5x_timing_log(
                    outcome.profile.as_u32(),
                    u32::from(outcome.from_t0),
                    u32::from(outcome.to_t0),
                    u32::from(outcome.from_t1),
                    u32::from(outcome.to_t1),
                );
            }
            Gddr5xApplyOutcome::Applied(outcome.snapshot)
        }
        Err(Gddr5xTimingError::RollbackFailed { baseline }) => {
            Gddr5xApplyOutcome::RollbackFailed(baseline)
        }
        Err(_) => Gddr5xApplyOutcome::Unchanged,
    }
}

/// Resolves `(runtime_engines, bringup_level)` uniformly across GSP-RM, Maxwell/Pascal,
/// and GV100 bring-up: an explicit `bringup=N` (`N > 0`) diagnostic staging request always
/// takes precedence over the default `runtime_engines=1` runtime mode.
#[inline]
unsafe fn resolve_bringup_mode() -> (bool, u32) {
    let bringup_req = unsafe { nv_rs_bringup_level() };
    let runtime = if bringup_req > 0 {
        false
    } else {
        unsafe { nv_rs_runtime_engines() }
    };
    let level = if runtime { 9 } else { bringup_req };
    (runtime, level)
}

/// Emit an open-path trace step (note `0x4c4700f0`) when the `open_trace`
/// module parameter is enabled. Used to time the sequence between the
/// device-node open and the first legacy bring-up note.
fn open_trace_note(pci: *mut core::ffi::c_void, step: u32) {
    if unsafe { nv_rs_open_trace_enabled() } != 0 {
        unsafe { nv_rs_bringup_note(pci, 0x4c47_00f0, step) };
    }
}

/// # Safety
/// A published owner serializes device-node access against destruction of
/// the key storage. This entry runs in sleepable VFS context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_first_open(key: *const gpu_registry::Key) -> i32 {
    unsafe {
        if key.is_null()
            || !(key as usize).is_multiple_of(core::mem::align_of::<gpu_registry::Key>())
        {
            return -22;
        }
        let result: Result<(), i32> = (|| {
            let lease = gpu_registry::acquire(key.read())?;
            open_trace_note(lease.pci_token(), 0x02);
            lease.with_open_power(|| {
                open_trace_note(lease.pci_token(), 0x03);
                // Detect architecture from (PMC_BOOT_0, PMC_BOOT_42):
                // - Turing / Ampere / Ada / Hopper / Blackwell -> GSP-RM firmware loader & live RPC session.
                // - Maxwell (GM107-GM206) / Pascal (GP100-GP108) -> pre-GSP legacy_hal bring-up & runtime.
                // - Volta (GV100) -> existing pre-GSP faithful first-open path (100% unchanged).
                let boot = lease.boot()?;
                // Common pre-dispatch PCIe Gen2 recovery: discharge any outstanding
                // bridge-side obligation handed off by a verified-restored card that
                // moved away from this GPU's upstream bridge. Runs while the device is
                // powered and startup is serialized, independent of architecture and
                // of `pcie_gen2_unlock`; a failed restore keeps the obligation and
                // its pin and fails the open closed before any arch bring-up writes.
                {
                    let mut guard = lease.lock_register_io()?;
                    match guard.restore_pcie_gen2_bridge_obligation() {
                        crate::gpu::Gen2BridgeObligationState::Failed => return Err(-5),
                        // Note 5 is emitted by the restore helper itself on success.
                        crate::gpu::Gen2BridgeObligationState::Restored => {}
                        crate::gpu::Gen2BridgeObligationState::NothingPending => {}
                    }
                }
                open_trace_note(lease.pci_token(), 0x04);
                let boot_id =
                    nv_rs_core::gpu::chip_arch::BootId::from_pmc_boot(boot.boot0, boot.boot42);
                if crate::gsp_bringup::is_gsp_rm_arch(&boot_id) {
                    // A GSP-RM card has no pre-GSP stage path, and that path's entry
                    // is the only cold-open caller of the inventory, so record the
                    // read-only registers here. The inventory describes the card,
                    // not the level: `boot_gsp_rm` returns at its level-0 gate
                    // before any other read. No write is made and no GSP register
                    // state is touched. The GV100 firmware container probe stays on
                    // the pre-GSP path, where that container is the one consumed.
                    if nv_rs_hardware_inventory() {
                        log_register_inventory(&lease)?;
                    }
                    let (_runtime, level) = resolve_bringup_mode();
                    return crate::gsp_bringup::boot_gsp_rm(&lease, boot_id, level);
                }
                if let Some(legacy_profile) =
                    nv_rs_core::gpu::legacy_hal::chip::profile_for_pmc_boot(boot.boot0, boot.boot42)
                {
                    open_trace_note(lease.pci_token(), 0x05);
                    // The legacy pre-GSP path never reaches `run_first_open_stages`,
                    // so this is its only cold-open caller of the inventory. Without it
                    // `hardware_inventory=1` logs nothing on Maxwell or Pascal and
                    // `tools/run_hardware_first_open.py` can never satisfy its
                    // `inventory > 0` pass criterion. No write is made and no chip
                    // state is touched; the GV100 firmware container probe stays in
                    // `log_inventory`, where that container is the one consumed.
                    if nv_rs_hardware_inventory() {
                        if legacy_profile.id.is_kepler() {
                            log_kepler_inventory(&lease)?;
                        } else {
                            log_register_inventory(&lease)?;
                        }
                    }
                    let (runtime, level) = resolve_bringup_mode();
                    #[cfg(not(nv_rs_edu_guest))]
                    if legacy_profile.id.is_pascal() {
                        crate::irq::retry_deferred_cold_irq_closes_for_pci(lease.pci_token())?;
                    }
                    return boot_maxwell_pascal_pre_gsp(&lease, legacy_profile, level, runtime);
                }
                #[cfg(not(nv_rs_edu_guest))]
                crate::irq::retry_deferred_cold_irq_closes_for_pci(lease.pci_token())?;
                let (_pci_token, _irq) = {
                    let mut guard = lease.lock_register_io()?;
                    let pci_token = guard.pci_token();
                    device_software::admit_cold_irq(&lease, &mut guard)?;
                    let irq = ColdRegistration::register(&mut guard)?;
                    #[cfg(nv_rs_edu_guest)]
                    if vm_verify_open_irq(guard.pci_token(), irq.mode()) != 0 {
                        return Err(-5);
                    }
                    (pci_token, irq)
                };
                #[cfg(not(nv_rs_edu_guest))]
                let _irq_pub = PublishedColdIrq::new(_pci_token, _irq);
                runtime_threads::with(|registry| {
                    let mut services = ThreadServices::new(UnavailableDiagnostics);
                    let mut current = registry
                        .enter(
                            nv_rs_core::gpu::thread_timeout::NODE_DEVICE_INIT,
                            nv_rs_gpu_first_open as *const () as u64,
                            &mut services,
                        )
                        .map_err(status_errno)?
                        .ok_or(-95)?;
                    let _api = ApiGuard::acquire();
                    let mut guard = lease.lock_register_io()?;
                    #[cfg(nv_rs_edu_guest)]
                    let prepared = device_software::prepare_edu(&lease, &mut guard);
                    #[cfg(not(nv_rs_edu_guest))]
                    let prepared = device_software::prepare(&lease, &mut guard);
                    prepared.map_err(|error| error.kernel)?;
                    configure_timeout_with(&lease, &mut guard, |owner, view| {
                        if !core::ptr::eq(owner, current.registry()) {
                            return Err(-19);
                        }
                        initialize_timeout(view, &mut current, &mut services)
                    })?;
                    drop(guard);
                    let inventory = nv_rs_hardware_inventory();
                    let (runtime, level) = resolve_bringup_mode();
                    run_first_open_stages(&lease, inventory, runtime, level)
                })?
            })?
        })();
        result.map_or_else(|error| error, |()| 0)
    }
}

/// The PMU readiness wrappers below are the native-codegen audit's targets (`codegen_audit.rs`,
/// `tools/check_native_codegen.py`): the module itself does not call them.
#[cfg(feature = "codegen_audit")]
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "the payloads are the cause, kept for `Debug`; the audit only compiles the wrappers"
)]
pub(crate) enum PmuWaitError {
    Device(device_software::Error),
    TimeoutAssociation(timeout_runtime::Error),
    Service(NvStatus),
}

/// Drive PMU readiness with the actual timeout record for this locked GPU.
/// # Safety
/// The caller owns the startup phase, same-GPU PMU lifecycle, IRQ dispatcher
/// and any firmware storage. Providers must not reacquire the operation lock.
#[cfg(feature = "codegen_audit")]
pub(crate) unsafe fn wait_pmu_ready(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    services: &mut dyn pmu_wait::Services,
    io: &mut dyn timeout::Io,
    mode: pmu_wait::Mode,
) -> Result<ExecutedStatus, PmuWaitError> {
    unsafe {
        let data = pmu_timeout_data(lease, guard)?;
        pmu_wait::wait(services, io, &data, mode).map_err(PmuWaitError::Service)
    }
}

#[cfg(feature = "codegen_audit")]
unsafe fn pmu_timeout_data(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
) -> Result<timeout::Data, PmuWaitError> {
    unsafe {
        device_software::with(lease, guard, |mut view| {
            view.with_timeout_data(|data| timeout::Data {
                default_us: data.default_us,
                default_flags: data.default_flags,
                gpu: data.gpu,
            })
        })
        .map_err(PmuWaitError::Device)?
        .map_err(PmuWaitError::TimeoutAssociation)
    }
}

/// # Safety
/// The supplied startup owns the serialized services for this GPU for the
/// duration of the wait. Its callbacks must not reacquire the GPU operation lock.
#[cfg(feature = "codegen_audit")]
pub(crate) unsafe fn wait_pmu_startup<O: PmuStartupOwner + ?Sized>(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    startup: &mut PmuStartup<'_, '_, '_, O>,
    io: &mut dyn timeout::Io,
    mode: pmu_wait::Mode,
) -> Result<ExecutedStatus, PmuWaitError> {
    unsafe {
        if !lease.matches_pci(startup.pci_token()) {
            return Err(PmuWaitError::Service(NvStatus(0x40)));
        }
        wait_pmu_ready(lease, guard, startup, io, mode)
    }
}

/// # Safety
/// Same GPU and serialization contract as the startup wait. The completion
/// receiver must remain valid if the command remains in flight after an error.
#[cfg(feature = "codegen_audit")]
pub(crate) unsafe fn submit_pmu_sync<O: PmuStartupOwner + ?Sized>(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    startup: &mut PmuStartup<'_, '_, '_, O>,
    io: &mut dyn timeout::Io,
    request: pmu_sequence::Request<'_>,
    timeout_us: u32,
    flags: u32,
) -> Result<Result<pmu_sequence::Submitted, pmu_sequence::Error>, PmuWaitError> {
    unsafe {
        if !lease.matches_pci(startup.pci_token()) {
            return Err(PmuWaitError::Service(NvStatus(0x40)));
        }
        let data = pmu_timeout_data(lease, guard)?;
        let mut deadline =
            timeout::Token::start(io, &data, timeout_us, flags).map_err(PmuWaitError::Service)?;
        Ok(startup.submit_sync(io, &data, &mut deadline, request))
    }
}

/// Note codes for PM suspend/resume hardware health checks.
const NOTE_PM_ALIVE: u32 = 0x504d_0001;
const NOTE_PM_LOST: u32 = 0x504d_00ee;

/// Validate `PMC_BOOT_0` readback against the probed GPU identity.
/// Mirrors 580.178.04 `nv_check_gpu_state` (`nv.c:4336-4341`): `0xffff_ffff`
/// or a mismatched `PMC_BOOT_0` reports `-ENODEV` (`NV_ERR_GPU_IS_LOST`).
pub const fn verify_boot0_alive(expected_boot0: u32, observed_boot0: u32) -> Result<(), i32> {
    if observed_boot0 == u32::MAX || observed_boot0 == 0 || observed_boot0 != expected_boot0 {
        Err(-19)
    } else {
        Ok(())
    }
}

/// Verify BAR0 `PMC_BOOT_0` is reachable and matches the probed chip across
/// S3/S4 suspend/resume and RTD3 runtime resume.
/// # Safety
/// `storage` is a live `KernelGpu` owned by the PCI driver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_pm_verify_alive(storage: *mut crate::gpu::KernelGpu) -> i32 {
    unsafe {
        let lease = match GpuLease::acquire_pinned(storage) {
            Ok(lease) => lease,
            Err(err) => return err,
        };
        let expected = match lease.boot() {
            Ok(boot) => boot.boot0,
            Err(err) => return err,
        };
        let mut guard = match lease.lock_register_io() {
            Ok(guard) => guard,
            Err(err) => return err,
        };
        let observed = match guard.read(0x0000_0000) {
            Ok(val) => val,
            Err(err) => return err,
        };
        match verify_boot0_alive(expected, observed) {
            Ok(()) => {
                // Check NV_PBUS_VBIOS_SCRATCH(4) (0x1410) bit 6 (devinit completed) on resume
                // so cold-POSTed GPUs after D3cold/S3 are flagged for full re-init.
                let vbios_scratch = guard.read(0x0000_1410).unwrap_or(0);
                let devinit_done = (vbios_scratch & (1 << 6)) != 0;
                nv_rs_bringup_note(
                    guard.pci_token(),
                    NOTE_PM_ALIVE,
                    if devinit_done { observed } else { observed | 1 },
                );
                0
            }
            Err(err) => {
                nv_rs_bringup_note(guard.pci_token(), NOTE_PM_LOST, observed);
                err
            }
        }
    }
}

#[cfg(test)]
mod gen2_restore_tests {
    use super::{Gen2UpstreamRestorePlan, gen2_upstream_restore_plan, restore_gen2_record_with_io};
    use nv_rs_abi::NvStatus;
    use nv_rs_core::gpu::pcie_bif::{
        NV_VSEC_HIER, NV_XP3G_OVR0, NV_XP3G_OVR3, NV_XP3G_VAL0, NV_XP3G_VAL3,
        NV_XP_LINK_CONFIG_0, NV_XP_LTSSM_CONTROL, NV_XVE_LINK_CONTROL_STATUS,
        NV_XVE_PRIV_MISC_1, PcieGen2Backup, PcieGen2Retained,
    };
    use nv_rs_core::gpu::registers::RegisterIo;

    unsafe extern "C" {
        fn fixture_gen2_link_reset();
        fn fixture_gen2_link_fail_tls_readback(fail: i32);
        fn fixture_gen2_link_calls() -> i32;
        fn fixture_gen2_link_restore_calls_get() -> i32;
    }

    const LINK_GEN1: u32 = (1 << 16) | (4 << 20);

    /// Register model of the BAR0 latch block with one injectable fault: `stuck` makes an
    /// acknowledged write leave that word unchanged (write returns success, value stays).
    struct RestoreMock {
        priv_misc1: u32,
        vsec_hier: u32,
        ltssm: u32,
        link_config0: u32,
        xp3g_ovr0: u32,
        xp3g_ovr3: u32,
        xp3g_val0: u32,
        xp3g_val3: u32,
        link_status: u32,
        stuck: Option<u32>,
    }

    impl RestoreMock {
        fn latched() -> Self {
            Self {
                priv_misc1: 0xc0b4_ad00,
                vsec_hier: 0x1,
                ltssm: 6,
                link_config0: 0x2004_5800,
                xp3g_ovr0: 1,
                xp3g_ovr3: 4,
                xp3g_val0: 0,
                xp3g_val3: 0x0020_0000,
                link_status: LINK_GEN1,
                stuck: None,
            }
        }
    }

    impl RegisterIo for RestoreMock {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                NV_XVE_LINK_CONTROL_STATUS => self.link_status,
                NV_XVE_PRIV_MISC_1 => self.priv_misc1,
                NV_VSEC_HIER => self.vsec_hier,
                NV_XP_LTSSM_CONTROL => self.ltssm,
                NV_XP_LINK_CONFIG_0 => self.link_config0,
                NV_XP3G_OVR0 => self.xp3g_ovr0,
                NV_XP3G_OVR3 => self.xp3g_ovr3,
                NV_XP3G_VAL0 => self.xp3g_val0,
                NV_XP3G_VAL3 => self.xp3g_val3,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.stuck == Some(offset) {
                return Ok(());
            }
            match offset {
                NV_XVE_PRIV_MISC_1 => self.priv_misc1 = value,
                NV_VSEC_HIER => self.vsec_hier = value,
                NV_XP_LTSSM_CONTROL => self.ltssm = value,
                NV_XP_LINK_CONFIG_0 => self.link_config0 = value & !1,
                NV_XP3G_OVR0 => self.xp3g_ovr0 = value,
                NV_XP3G_OVR3 => self.xp3g_ovr3 = value,
                NV_XP3G_VAL0 => self.xp3g_val0 = value,
                NV_XP3G_VAL3 => self.xp3g_val3 = value,
                _ => {}
            }
            Ok(())
        }
    }

    fn retained_gen1() -> PcieGen2Retained {
        PcieGen2Retained {
            backup: PcieGen2Backup {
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
            upstream_tls: 0,
            orig_speed: 1,
            upstream_key: 0,
        }
    }

    fn link_reset() {
        // SAFETY: fixture stubs touch only test-local state and take no pointers.
        unsafe { fixture_gen2_link_reset() };
    }
    fn link_fail_tls_readback() {
        // SAFETY: fixture stub sets a test-local flag and takes only an integer.
        unsafe { fixture_gen2_link_fail_tls_readback(1) };
    }
    fn link_calls() -> i32 {
        // SAFETY: fixture stub reads a test-local counter and takes no pointers.
        unsafe { fixture_gen2_link_calls() }
    }
    fn restore_calls() -> i32 {
        // SAFETY: fixture stub reads a test-local counter and takes no pointers.
        unsafe { fixture_gen2_link_restore_calls_get() }
    }

    #[test]
    fn restore_confirms_only_after_bar0_and_tls_readback_even_at_saved_speed() {
        let retained = retained_gen1();

        // Clean restore: BAR0 words match their readback, TLS target write confirmed by
        // readback, link already at the saved Gen1 speed -> confirmed.
        link_reset();
        let mut io = RestoreMock::latched();
        assert!(restore_gen2_record_with_io(
            core::ptr::null_mut(),
            &mut io,
            retained
        ));
        assert_eq!(link_calls(), 1);
        // The captured pair is written through the restore helper, not the clamped
        // new-request helper (a saved endpoint target above the bridge LnkCap must
        // still be restored).
        assert_eq!(restore_calls(), 1);

        // Fault injection A (BAR0): the write to PRIV_MISC_1 is acknowledged but leaves
        // the latch bit set. The link already reports the saved Gen1 speed; the restore
        // must still fail so the caller keeps the recovery record pending.
        link_reset();
        let mut io = RestoreMock::latched();
        io.stuck = Some(NV_XVE_PRIV_MISC_1);
        assert!(!restore_gen2_record_with_io(
            core::ptr::null_mut(),
            &mut io,
            retained
        ));
        assert_eq!(io.priv_misc1 & (1 << 15), 1 << 15);
        // The saved link targets are still restored even though the BAR0 readback
        // failed: an upstream port must not keep the opt-in target for a later
        // occupant. The record stays pending because BAR0 did not confirm.
        assert_eq!(link_calls(), 1);
        assert_eq!(restore_calls(), 1);

        // Fault injection B (TLS): BAR0 restore succeeds and the link already reports the
        // saved Gen1 speed, but the TLS readback mismatch is reported -> not confirmed.
        link_reset();
        link_fail_tls_readback();
        let mut io = RestoreMock::latched();
        assert!(!restore_gen2_record_with_io(
            core::ptr::null_mut(),
            &mut io,
            retained
        ));
        assert_eq!(link_calls(), 1);
        // BAR0 words were restored; the failure came from the TLS readback check.
        assert_eq!(io.priv_misc1, 0xc0b4_0500);

        link_reset();
    }

    #[test]
    fn card_only_restore_preserves_the_current_bridge_target() {
        // No bridge at either capture or restore: the no-bridge sentinel is valid.
        assert_eq!(
            gen2_upstream_restore_plan(0, 0, 0),
            Some(Gen2UpstreamRestorePlan::NoBridge)
        );
        // A saved bridge target may only be replayed into the captured bridge.
        assert_eq!(
            gen2_upstream_restore_plan(4, 0xc000_0000_0001_0000, 0xc000_0000_0001_0000),
            Some(Gen2UpstreamRestorePlan::Saved(4))
        );
        assert_eq!(
            gen2_upstream_restore_plan(4, 0xc000_0000_0001_0000, 0xc000_0000_0002_0000),
            None
        );
        // Port side already restored (upstream_tls == 0 with a nonzero bridge key):
        // keep the current bridge target, even behind a different bridge.
        assert_eq!(
            gen2_upstream_restore_plan(0, 0xc000_0000_0001_0000, 0xc000_0000_0001_0000),
            Some(Gen2UpstreamRestorePlan::Current)
        );
        assert_eq!(
            gen2_upstream_restore_plan(0, 0xc000_0000_0001_0000, 0xc000_0000_0002_0000),
            Some(Gen2UpstreamRestorePlan::Current)
        );
        // No captured bridge but a bridge is present now: also preserve the current one.
        assert_eq!(
            gen2_upstream_restore_plan(0, 0, 0xc000_0000_0002_0000),
            Some(Gen2UpstreamRestorePlan::Current)
        );
    }
}

#[cfg(test)]
mod pm_verify_tests {
    use super::{
        fixture_live_dma, fixture_mmio_disable, fixture_mmio_enable, fixture_mmio_set,
        fixture_mmio_fail_read_nth, fixture_mmio_writes, fixture_mmio_after_reads_seen_count,
        fixture_module_pins,
        fixture_pci_close, fixture_pci_create, fixture_pci_remove,
        fixture_gpu_owner_destroy, fixture_gpu_owner_lock, fixture_gpu_owner_retry,
        fixture_gpu_owner_unlock,
        run_first_open_stages, verify_boot0_alive, StageOwner, FIRST_OPEN_INIT_LOAD,
        PRE_INIT_CONTINUED, PRE_INIT_DEVINIT_ENTERED,
    };
    use crate::gpu::{self, DevinitProgress, ProbeInfo};
    use core::{ffi::c_void, mem::MaybeUninit};
    use nv_rs_abi::NvStatus;
    use std::sync::atomic::Ordering;

    struct MmioFixture;
    impl Drop for MmioFixture {
        fn drop(&mut self) {
            // SAFETY: the fixture exclusively owns this test register map.
            unsafe { fixture_mmio_disable() };
        }
    }
    struct GpuFixture {
        mmio: MmioFixture,
        pci: *mut c_void,
        raw: *mut gpu::KernelGpu,
    }
    impl GpuFixture {
        fn new(progress: DevinitProgress, posted: u32) -> Self {
            Self::new_with_boot(progress, posted, 0x1370_0000)
        }
        fn new_with_boot(progress: DevinitProgress, posted: u32, boot_family: u32) -> Self {
            // SAFETY: this fixture owns fresh PCI and pinned GPU test storage.
            unsafe {
                fixture_mmio_enable();
                let boot0 = boot_family | 0xa1;
                fixture_mmio_set(0, boot0);
                fixture_mmio_set(0x2240c, posted);
                fixture_mmio_set(0x100ce0, 0x209);
                fixture_mmio_set(0x1140, 0x8c00_01fe);
                fixture_mmio_set(0x122310, 0x800);
                fixture_mmio_set(0x12232c, 0x800);
                fixture_mmio_set(0x1100, 0);
                fixture_mmio_set(0x9084, 0);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<gpu::KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device: 0x1c81,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0,
                    boot1: 0,
                    boot42: boot_family,
                };
                assert_eq!(
                    gpu::nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        storage.cast(),
                        storage.cast(),
                        Some(fixture_gpu_owner_destroy),
                        Some(fixture_gpu_owner_retry),
                        Some(fixture_gpu_owner_lock),
                        Some(fixture_gpu_owner_unlock),
                    ),
                    0
                );
                let raw = storage.cast::<gpu::KernelGpu>();
                let lease = gpu::GpuLease::acquire_pinned(raw).unwrap();
                let guard = lease.lock_register_io().unwrap();
                guard.devinit_progress().set(progress);
                drop(guard);
                drop(lease);
                Self { mmio: MmioFixture, pci, raw }
            }
        }

        fn lease(&self) -> gpu::GpuLease {
            // SAFETY: the fixture retains the GPU's base reference for its lifetime.
            unsafe { gpu::GpuLease::acquire_pinned(self.raw).unwrap() }
        }

        fn writes(&self) -> u32 {
            // SAFETY: the fixture reads its isolated MMIO write counter.
            unsafe { fixture_mmio_writes() }
        }

        fn live_dma(&self) -> u32 {
            // SAFETY: the fixture reads its isolated DMA mock counter.
            unsafe { fixture_live_dma() }
        }
    }
    impl Drop for GpuFixture {
        fn drop(&mut self) {
            // SAFETY: no leases remain; this retires and releases the test GPU once.
            unsafe {
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                assert_eq!(fixture_pci_close(self.pci), 0);
                drop(Box::from_raw(self.raw.cast::<MaybeUninit<gpu::KernelGpu>>()));
                let _ = &self.mmio;
            }
        }
    }

    fn fail_cold_post() -> Result<(), i32> {
        Err(-5)
    }

    #[test]
    fn bar1_diagnostic_requires_bar2_setup_and_confirmed_runtime_retirement() {
        use super::{bar1_diagnostic_status, bar2_setup};
        use nv_rs_abi::NvStatus;

        assert_eq!(bar1_diagnostic_status(Ok(()), Err(-16)), Err(-16));
        assert_eq!(bar1_diagnostic_status(Ok(()), Ok(())), Ok(()));
        assert_eq!(
            bar1_diagnostic_status(Err(bar2_setup::Error::Register(NvStatus(1))), Ok(())),
            Err(-95)
        );
    }

    #[test]
    fn stage_finishes_teardown_before_returning_runtime_startup_or_retirement_error() {
        for (startup, teardown, expected) in [
            (Ok(()), Ok(()), Err(-16)),
            (Ok(()), Err(-5), Err(-16)),
            (Err(-19), Ok(()), Err(-19)),
            (Err(-19), Err(-5), Err(-19)),
        ] {
            let mut torn_down = false;
            let retirement = super::bar1_bringup::RuntimeRetirement { startup, error: -16, slot: 0 };
            let result = super::finish_stage_teardown(Some(retirement), || {
                torn_down = true;
                teardown
            });
            assert!(torn_down);
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn boot0_alive_accepts_exact_match_and_rejects_lost_gpu() {
        const GV100_BOOT0: u32 = 0x1400_00a1;
        assert_eq!(verify_boot0_alive(GV100_BOOT0, GV100_BOOT0), Ok(()));
        assert_eq!(verify_boot0_alive(GV100_BOOT0, u32::MAX), Err(-19));
        assert_eq!(verify_boot0_alive(GV100_BOOT0, 0), Err(-19));
        assert_eq!(verify_boot0_alive(GV100_BOOT0, 0x1680_00a1), Err(-19));
    }

    #[test]
    fn pre_init_retention_error_stops_the_stage_before_init_or_load() {
        let fixture = GpuFixture::new(DevinitProgress::Fresh, 0);
        let lease = fixture.lease();
        let mut stages = StageOwner::new(&lease, None, 1, false, false, false);
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
        stages.cold_post_override = Some(fail_cold_post);
        PRE_INIT_CONTINUED.store(0, Ordering::SeqCst);
        let result = stages.run_pre_init();
        assert_eq!(result, Err(NvStatus(0x40)));
        assert_eq!(stages.stage_errno, Some(-5));
        assert_eq!(PRE_INIT_CONTINUED.load(Ordering::SeqCst), 0);
        let mut init_or_load_called = false;
        super::run_init_load_after_pre_init(1, result.map(|_| NvStatus::OK), || {
            init_or_load_called = true
        });
        assert!(!init_or_load_called);
    }

    #[test]
    fn pre_init_retained_progress_refuses_even_with_posted_marker() {
        let fixture = GpuFixture::new(DevinitProgress::DmaRetained, 2);
        let lease = fixture.lease();
        let mut stages = StageOwner::new(&lease, None, 1, false, false, false);
        // SAFETY: the fixture holds a live GPU lease and serializes test access.
        stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
        let writes_before = fixture.writes();
        let dma_before = fixture.live_dma();
        PRE_INIT_CONTINUED.store(0, Ordering::SeqCst);
        PRE_INIT_DEVINIT_ENTERED.store(0, Ordering::SeqCst);
        assert_eq!(stages.run_pre_init(), Err(NvStatus(0x40)));
        assert_eq!(stages.stage_errno, Some(-5));
        assert_eq!(fixture.writes(), writes_before);
        assert_eq!(fixture.live_dma(), dma_before);
        assert_eq!(PRE_INIT_CONTINUED.load(Ordering::SeqCst), 0);
        assert_eq!(PRE_INIT_DEVINIT_ENTERED.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pre_init_marker_changes_follow_admission_and_callee_recheck() {
        use super::{fixture_mmio_after_reads, fixture_mmio_fail_read_nth};
        let post = nv_rs_core::gpu::vbios_devinit::REG_DEVINIT_COMPLETED as u64;
        let scratch = nv_rs_core::gpu::acr_inputs::SCRATCH_BASE as u64;
        for (name, state, caller_scratch, caller_post, callee_post, expected, callee_entered) in [
            ("clear to set", DevinitProgress::Fresh, 0, 0, 2, -2, true),
            ("clear to invalid", DevinitProgress::Fresh, 0, 0, u32::MAX, -5, true),
            ("set scratch to clear", DevinitProgress::Fresh, 1, 0, 0, -2, false),
            ("unreadable scratch to clear", DevinitProgress::Fresh, 0, 0, 0, -2, false),
            ("unconfirmed scratch set", DevinitProgress::PostUnconfirmed, 1, 0, 0, -5, true),
        ] {
            let fixture = GpuFixture::new(state, caller_post);
            // SAFETY: configure only this fixture's isolated MMIO map; the value changes after
            // the caller's first marker read, before the callee's re-read.
            unsafe {
                fixture_mmio_set(scratch, caller_scratch);
                fixture_mmio_after_reads(post, 2, callee_post);
                if name == "unreadable scratch to clear" {
                    fixture_mmio_fail_read_nth(scratch, 1);
                }
            }
            let lease = fixture.lease();
            let mut stages = StageOwner::new(&lease, None, 1, false, false, false);
            // SAFETY: the fixture holds a live GPU lease and serializes register access.
            stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
            let _ = stages.run_pre_init();
            assert_eq!(stages.stage_errno, Some(expected), "case={name}");
            // SAFETY: this reads the isolated MMIO fixture's scheduled-read counter.
            let marker_reads = unsafe { fixture_mmio_after_reads_seen_count() };
            assert_eq!(marker_reads == 2, callee_entered, "callee entry: {name}");
            assert_eq!(fixture.live_dma(), 0, "missing firmware must not allocate DMA: {name}");
        }
    }

    #[test]
    fn verified_cold_reset_retires_recovery_before_cold_post_result() {
        {
            let uuid = [0x71; 16];
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let lease = fixture.lease();
            // SAFETY: the fixture retains the GPU owner and this test runs serially.
            let generation = unsafe { gpu::fixture_seed_waiting_gv100_recovery(fixture.raw, uuid) };
            assert!(gpu::fixture_waiting_gv100_recovery(uuid));
            let mut stages = StageOwner::new(&lease, None, 1, false, false, false);
            stages.cold_post_override = Some(fail_cold_post);
            // SAFETY: the fixture holds a live GPU lease and serializes test access.
            stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
            assert_eq!(stages.run_pre_init(), Err(NvStatus(0x40)));
            assert!(!gpu::fixture_waiting_gv100_recovery(uuid));
            assert!(generation != 0);
        }
        {
            let uuid = [0x72; 16];
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let lease = fixture.lease();
            // SAFETY: the fixture retains the GPU owner and this test runs serially.
            let generation = unsafe { gpu::fixture_seed_waiting_gv100_recovery(fixture.raw, uuid) };
            let mut stages = StageOwner::new(&lease, None, 1, false, false, false);
            stages.cold_post_override = Some(|| Ok(()));
            // SAFETY: the fixture holds a live GPU lease and serializes test access.
            stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
            let _ = stages.run_pre_init();
            assert!(!gpu::fixture_waiting_gv100_recovery(uuid));
            assert!(generation != 0);
        }
    }

    #[test]
    fn unverified_reset_does_not_retire_waiting_gv100_recovery() {
        let uuid = [0x74; 16];
        let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1400_0000);
        let lease = fixture.lease();
        // SAFETY: the fixture retains the owner and this test is serial.
        let generation = unsafe { gpu::fixture_seed_waiting_gv100_recovery(fixture.raw, uuid) };
        let mut stages = StageOwner::new(&lease, None, 1, false, false, false);
        stages.cold_post_override = Some(fail_cold_post);
        // SAFETY: the live fixture lease owns and serializes the GPU's register access.
        stages.guard = Some(unsafe { lease.lock_register_io().unwrap() });
        let _ = stages.run_pre_init();
        assert!(gpu::fixture_waiting_gv100_recovery(uuid));
        assert!(generation != 0);
        assert!(gpu::fixture_retire_gv100_recovery(uuid, generation));
    }

    #[test]
    fn production_late_uuid_paths_retire_before_pmu_retry_and_reservation_import() {
        fn set_test_uuid_fuses() -> [u8; 16] {
            let fields = [0x12345, 0x23456, 0x34567, 0x45678, 0x56789, 0x6789a, 0x789ab];
            for (offset, value) in [
                0x2125c, 0x21260, 0x21264, 0x21268, 0x2126c, 0x21270, 0x21274,
            ]
            .into_iter()
            .zip(fields)
            {
                // SAFETY: the fixture exclusively owns this test's mock PCI register map.
                unsafe { fixture_mmio_set(offset, value) };
            }
            // SAFETY: the fixture exclusively owns this test's mock PCI register map.
            unsafe { fixture_mmio_set(0xa00, 0x1400_0000) };
            nv_rs_core::rmapi::gpu::compute_gpu_uuid_from_fuses(
                fields[0],
                fields[1],
                fields[2],
                fields[3],
                fields[4],
                fields[5],
                fields[6],
                nv_rs_core::gpu::gv100_p0_boost::BOOT0_GV100,
                0x1400_0000,
            )
        }
        fn module_pins() -> u32 {
            // SAFETY: the host fixture exposes an atomic pin counter for assertions only.
            unsafe { fixture_module_pins() }
        }

        assert_eq!(module_pins(), 0);
        {
            let seed = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1400_0000);
            // SAFETY: the fixture owns its live GPU and the recovery table is test-serialized.
            let generation = unsafe {
                gpu::fixture_seed_waiting_gv100_recovery(seed.raw, set_test_uuid_fuses())
            };
            assert_ne!(generation, 0);
            assert_eq!(module_pins(), 1);
        }

        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let expected_uuid = set_test_uuid_fuses();
            // Fail the first fuse read during probe; this one-shot fixture fault clears itself.
            // SAFETY: the fixture owns the MMIO map and confines the injected fault to one read.
            unsafe { fixture_mmio_fail_read_nth(0x2125c, 1) };
            assert!(gpu::fixture_waiting_gv100_recovery(expected_uuid));
            // SAFETY: this test exclusively owns the unpublished, initialized GPU storage.
            assert_eq!(unsafe { gpu::nv_rs_gpu_set_probe_identity(fixture.raw, 0, 0, 1, 0, 0) }, 0);
            assert!(gpu::fixture_waiting_gv100_recovery(expected_uuid));
            assert_eq!(module_pins(), 1);

            let lease = fixture.lease();
            // SAFETY: the live lease serializes the production PMU retry path.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            let pins_before_retry = module_pins();
            guard.try_claim_retained_gv100_recovery();
            assert!(!gpu::fixture_waiting_gv100_recovery(expected_uuid), "production PMU retry must retire the late-resolved superseded record");
            assert_eq!(module_pins() + 1, pins_before_retry, "production PMU retry must release exactly the retired record pin");
            assert_eq!(guard.retained_gv100_p0(), None, "production PMU retry must not import stale P0 state");
            assert_eq!(guard.retained_gv100_pmu_volt(), None, "production PMU retry must not import stale voltage state");
            assert_eq!(guard.retained_gv100_idle_pcie_gen(), None, "production PMU retry must not import stale PCIe state");
        }
        assert_eq!(module_pins(), 0);

        {
            let seed = GpuFixture::new_with_boot(DevinitProgress::Fresh, 2, 0x1400_0000);
            let reserve_uuid = set_test_uuid_fuses();
            // SAFETY: the fixture owns its live GPU and the recovery table is test-serialized.
            let _ = unsafe { gpu::fixture_seed_waiting_gv100_recovery(seed.raw, reserve_uuid) };
            assert_eq!(module_pins(), 1);
        }

        {
            let fixture = GpuFixture::new_with_boot(DevinitProgress::Fresh, 0, 0x1400_0000);
            let expected_uuid = set_test_uuid_fuses();
            // SAFETY: the fixture owns the MMIO map and confines the injected fault to one read.
            unsafe { fixture_mmio_fail_read_nth(0x2125c, 1) };
            let lease = fixture.lease();
            // SAFETY: the live lease serializes the production reservation path.
            let mut guard = unsafe { lease.lock_register_io().unwrap() };
            guard.mark_gv100_verified_cold_reset_seen();
            let pins_before_unreadable_reserve = module_pins();
            assert!(!guard.reserve_gv100_recovery_slot(), "reservation with unreadable UUID must leave the waiting record untouched");
            assert!(gpu::fixture_waiting_gv100_recovery(expected_uuid));
            assert_eq!(module_pins(), pins_before_unreadable_reserve);
            let pins_before_late_reserve = module_pins();
            assert!(guard.reserve_gv100_recovery_slot(), "later production reservation must retire first, then reserve a fresh slot");
            assert!(!gpu::fixture_waiting_gv100_recovery(expected_uuid), "production reservation must retire the late-resolved superseded record");
            assert_eq!(module_pins(), pins_before_late_reserve, "fresh reservation must balance the retired slot pin");
            assert_eq!(guard.retained_gv100_p0(), None, "production reservation must not import stale P0 state");
            assert_eq!(guard.retained_gv100_pmu_volt(), None, "production reservation must not import stale voltage state");
            assert_eq!(guard.retained_gv100_idle_pcie_gen(), None, "production reservation must not import stale PCIe state");
            guard.release_clean_gv100_recovery_slot();
            assert_eq!(module_pins() + 1, pins_before_late_reserve);
        }
    }

    #[test]
    fn first_open_passes_pre_init_failure_to_the_init_load_gate() {
        let fixture = GpuFixture::new(DevinitProgress::DmaRetained, 2);
        let _lease = fixture.lease();
        FIRST_OPEN_INIT_LOAD.store(0, Ordering::SeqCst);
        assert_eq!(
            run_first_open_stages(&_lease, false, false, 1),
            Err(-5)
        );
        assert_eq!(FIRST_OPEN_INIT_LOAD.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pmu_i2c_session_admits_only_the_two_gp10x_chips_with_shared_bundles() {
        use super::pascal_pmu_i2c_chip;
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;

        assert!(pascal_pmu_i2c_chip(ChipId::Gp104));
        assert!(pascal_pmu_i2c_chip(ChipId::Gp106));
        for chip in [
            ChipId::Gm107,
            ChipId::Gm108,
            ChipId::Gm200,
            ChipId::Gm204,
            ChipId::Gm206,
            ChipId::Gp100,
            ChipId::Gp102,
            ChipId::Gp107,
            ChipId::Gp108,
        ] {
            assert!(!pascal_pmu_i2c_chip(chip), "{chip:?}");
        }
    }
}

/// Retire any retained PCIe link-recovery record for a GPU generation (legacy XP
/// path not enabled on this branch; kept as the C bridge's ABI entry).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_retire_link_recovery(_generation: u64) {}
