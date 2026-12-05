//! Kernel glue for GP102 (`10de:1b06`) cold POST (`nv_rs_core::gpu::gp102_cold_post`).
//!
//! Supplies register access under the existing BAR0 lock, the GP102 `0x10a3c0` PMU reset,
//! a 1 ms busy wait, bring-up notes, a 256 KiB heap PROM buffer and a per-device one-shot
//! latch keyed by PCI domain/bus/device for the module lifetime.
//!
//! Adapted from dcr000's `gp100-cold` branch (`kernel/gp100_devinit.rs`).

use crate::devinit_bringup::HeapBuf;
use crate::gpu::LockedGpuRegisters;
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use nv_rs_core::gpu::gp102_cold_post::{self as cold, Latch, Outcome, PROM_BYTES};
use nv_rs_core::gpu::pascal_cold_devinit_pio::Io;

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
}

const REFUSED: i32 = -19;

const SLOTS: usize = crate::gpu_registry::MAX_GPUS;
static KEYS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static STATES: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
const RUNNING: u32 = 1;
const SUCCEEDED: u32 = 2;
const FAILED: u32 = 3;

struct DeviceLatch {
    key: u64,
}

impl DeviceLatch {
    fn slot(&self) -> Option<usize> {
        KEYS.iter().position(|k| k.load(Ordering::Acquire) == self.key)
    }
}

impl Latch for DeviceLatch {
    fn attempted(&self) -> Option<bool> {
        let slot = self.slot()?;
        match STATES[slot].load(Ordering::Acquire) {
            SUCCEEDED => Some(true),
            _ => Some(false),
        }
    }

    fn claim(&mut self) -> bool {
        if self.slot().is_some() {
            return false;
        }
        for (slot, key) in KEYS.iter().enumerate() {
            if key
                .compare_exchange(0, self.key, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                STATES[slot].store(RUNNING, Ordering::Release);
                return true;
            }
        }
        false
    }

    fn finish(&mut self, ok: bool) {
        if let Some(slot) = self.slot() {
            STATES[slot].store(if ok { SUCCEEDED } else { FAILED }, Ordering::Release);
        }
    }
}

struct KernelIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    pci: *mut c_void,
}

impl Io for KernelIo<'_> {
    fn read32(&mut self, register: u32) -> Result<u32, i32> {
        self.guard.read(register)
    }

    fn write32(&mut self, register: u32, value: u32) -> Result<(), i32> {
        self.guard.write(register, value)
    }

    fn wait_one_ms(&mut self) {
        unsafe { nv_rs_os_busy_us(1000) };
    }

    fn reset_pmu(&mut self) -> Result<(), i32> {
        crate::gp107_firmware::reset_pmu_for_cold_post(self.guard)
    }

    fn note(&mut self, code: u32, value: u32) {
        unsafe { nv_rs_bringup_note(self.pci, code, value) };
    }
}

/// Run the GP102 cold POST if the card is cold, do nothing if warm, refuse otherwise.
/// Called from the GP102 runtime branch before VRAM read, under the BAR0 lock.
#[inline(never)]
pub(crate) fn post_if_cold(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    let pci = guard.pci_token();
    let key = match guard.probe_inputs() {
        Ok((identity, _)) => identity.domain_bus_device() + 1,
        Err(error) => {
            unsafe {
                nv_rs_bringup_note(pci, cold::note::CLASS, cold::Class::Refused as u32);
                nv_rs_bringup_note(pci, cold::note::REASON, error as u32);
            }
            return Err(REFUSED);
        }
    };
    let mut latch = DeviceLatch { key };
    let mut buffer = HeapBuf::alloc(PROM_BYTES);
    let rom = buffer.as_mut().map(|b| b.as_mut_slice());
    let mut io = KernelIo { guard, pci };
    match cold::post_if_cold(&mut io, rom, &mut latch) {
        Ok(Outcome::Warm) | Ok(Outcome::Posted { .. }) => Ok(()),
        Err(_) => Err(REFUSED),
    }
}
