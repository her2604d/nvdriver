//! GV100 Cold-POST / VBIOS Devinit on PMU (`_nv031121rm`, `_nv037435rm`,
//! `_nv000287rm`, `_nv000288rm`, `_nv000286rm` → `_nv052043rm`).
//!
//! The caller's normal-path admission requires scratch 0 bit 0 clear and
//! `read32(0x2240c)` bit 1 clear; this module then rechecks `0x2240c`. If that
//! posted bit is set (e.g., warm bare-metal boot), this is a strict no-op.
//! Otherwise it reads 256 KiB of PROM (`0x300000`), extracts signed Devinit HS
//! IMEM + DMEM/tables/scripts, packs them into two 32 KiB coherent DMA buffers,
//! and executes them on the PMU Falcon via `acr_unload::launch` (`_nv052043rm`).
use core::{ffi::c_void, mem, ptr::NonNull, slice};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{Backend, BackendError, Backing, DeviceMapping},
    gpu::{
        acr_load::{self, DescriptorRequest},
        acr_unload, acr_wpr_region, bus_stage, clock_gating, clock_gating_providers as providers,
        firmware_unpack::Workspace,
        nvdec_hs_inputs as constructed,
        nvdec_hs_run::{self as flcn, GpuFlags},
        registers::RegisterIo,
        rom,
        vbios_devinit::{self, PascalDevinitChip, GV100_DEVINIT_PROM_BYTES},
    },
};

use crate::gpu::DevinitProgress;
use crate::{dma::LinuxDma, firmware_pack::LoadedPack, gpu::LockedGpuRegisters};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
    fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
}

const NOTE_STAGE: u32 = 0x4449_0001;
const NOTE_POST_REG: u32 = 0x4449_0002;
const NOTE_FB_RANGE: u32 = 0x4449_0003;
const NOTE_STATUS: u32 = 0x4449_0004;

const DMA_BUF_BYTES: usize = 0x8000;

fn pmu_cpuctl_is_halted(read: Result<u32, i32>) -> bool {
    read.is_ok_and(|word| {
        word != u32::MAX && word >> 20 != 0xbad && word & flcn::CPUCTL_HALTED != 0
    })
}

fn finish_gv100_devinit_dma(
    guard: &mut LockedGpuRegisters,
    dma: LinuxDma,
    code_backing: Backing,
    code_map: DeviceMapping,
    data_backing: Backing,
    data_map: DeviceMapping,
    dma_addresses_published: bool,
) -> Result<(), i32> {
    if !dma_addresses_published {
        return release_gv100_devinit_dma(dma, code_backing, code_map, data_backing, data_map);
    }
    let halted = pmu_cpuctl_is_halted(guard.read(acr_load::PMU_BASE + flcn::CPUCTL));
    if !halted {
        let pci = guard.pci_token();
        guard.retain_devinit_dma(dma);
        // SAFETY: `pci` came from the locked live GPU lease held by `guard`.
        unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 0x8000_0003) };
        return Err(-5);
    }

    release_gv100_devinit_dma(dma, code_backing, code_map, data_backing, data_map)
}

fn release_gv100_devinit_dma(
    mut dma: LinuxDma,
    code_backing: Backing,
    code_map: DeviceMapping,
    data_backing: Backing,
    data_map: DeviceMapping,
) -> Result<(), i32> {
    let _ = dma.unmap(&data_backing, &data_map);
    let _ = dma.release(&data_backing);
    let _ = dma.unmap(&code_backing, &code_map);
    let _ = dma.release(&code_backing);
    let _ = dma.close();
    Ok(())
}
const SCRATCH_BYTES: usize = 0x2000;
const MAX_IMEM_WORDS: u32 = 0x4000;
const PCI_COMMAND: u32 = 0x8_8004;
/// Apply the PR's normal-path scratch-0 and posted-bit admission checks.
///
/// The caller reads scratch 0 before 0x2240c. A BAR read error fails closed;
/// stock exposes no matching error channel, and all-ones has bit 0 set. Stock
/// can instead use cached GPU+0x929 when OBJVBIOS+0x1728 is set: cached 1 with
/// live scratch bit 0 clear can make stock skip while this gate admits, but
/// the only known writer sets that flag after the first `_nv000790rm` gate.
/// The unmodelled display refinement can only clear a live 1, so omitting it
/// can only refuse where stock launches. No hardware report observed 0x1580
/// on a cold card.
#[inline]
pub(crate) fn cold_post_needed(
    scratch0: Result<u32, i32>,
    post_reg: Result<u32, i32>,
) -> bool {
    matches!(scratch0, Ok(word) if word & 1 == 0)
        && matches!(
            post_reg
                .ok()
                .and_then(vbios_devinit::decode_devinit_posted_word),
            Some(false)
        )
}

pub(crate) fn cold_post_required(
    scratch0: Result<u32, i32>,
    post_reg: Result<u32, i32>,
    progress: DevinitProgress,
) -> bool {
    cold_post_needed(scratch0, post_reg) || progress == DevinitProgress::PostUnconfirmed
}

pub(crate) struct HeapBuf {
    ptr: NonNull<u8>,
    len: usize,
}

impl HeapBuf {
    pub(crate) fn alloc(len: usize) -> Option<Self> {
        let p = unsafe { nv_rs_clock_store_alloc(len) } as *mut u8;
        let ptr = NonNull::new(p)?;
        let mut buf = Self { ptr, len };
        for b in buf.as_mut_slice().iter_mut() {
            *b = core::hint::black_box(0);
        }
        Some(buf)
    }
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
    pub(crate) fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for HeapBuf {
    fn drop(&mut self) {
        let _ = unsafe { nv_rs_clock_store_free(self.ptr.as_ptr() as *mut c_void) };
    }
}

pub(crate) struct DevinitIo<'a, R = LockedGpuRegisters> {
    pub(crate) guard: &'a mut R,
}

impl<R: RegisterIo> RegisterIo for DevinitIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read32(offset).map_err(|_| NvStatus(0xffff))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard
            .write32(offset, value)
            .map_err(|_| NvStatus(0xffff))
    }
}

impl<R: RegisterIo> clock_gating::Services for DevinitIo<'_, R> {
    fn feature_state(&mut self, _feature: u32, _descriptor: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn record_feature(
        &mut self,
        _feature: u32,
        _descriptor: u32,
        _flag: bool,
    ) -> Result<(), NvStatus> {
        Ok(())
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_118(&mut self, _: bool) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_178(&mut self, _: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

impl<R: RegisterIo> flcn::Io for DevinitIo<'_, R> {
    type Timeout = u64;
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, _flags: u32) -> Result<u64, NvStatus> {
        let mut clock = crate::clock::LinuxClock;
        // Default pre-compute Linux timeout from _nv049687.
        let duration = if microseconds == 0 {
            4_000_000_000
        } else {
            u64::from(microseconds) * 1000 + clock.tick_resolution_ns()
        };
        Ok(clock.monotonic_ns().saturating_add(duration))
    }
    fn timeout_check(&mut self, token: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        if crate::clock::LinuxClock.monotonic_ns() >= *token {
            Ok(flcn::TIMEOUT)
        } else {
            Ok(NvStatus::OK)
        }
    }
    fn fifo_lookup(&mut self, _: u32, _: u32, _: u32) -> Result<Result<u32, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        Ok(constructed::GV100_VBIOS_SLOT_270)
    }
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

impl<R: RegisterIo> acr_wpr_region::Services for DevinitIo<'_, R> {
    fn nv031156(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn log_region(&mut self, _: u32, _: u32, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl<R: RegisterIo> acr_load::Services for DevinitIo<'_, R> {
    type Descriptor = usize;
    fn descriptor_create(
        &mut self,
        _: DescriptorRequest,
    ) -> Result<Result<usize, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn descriptor_allocate(&mut self, _: usize, _: u32) -> Result<Result<u64, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn descriptor_free(&mut self, _: usize) -> Result<(), NvStatus> {
        Ok(())
    }
    fn descriptor_destroy(&mut self, _: usize) -> Result<(), NvStatus> {
        Ok(())
    }
    fn map(&mut self, _: usize, _: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn unmap(&mut self, _: usize, _: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn transfer_begin(&mut self, _: usize, _: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn transfer_end(&mut self, _: usize, _: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn copy_to(&mut self, _: usize, _: u64, _: &[u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn store_words(&mut self, _: usize, _: u64, _: &[u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn copy_from(&mut self, _: usize, _: u64, _: &mut [u8]) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn fill(&mut self, _: usize, _: u8) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn os_flush(&mut self, _: usize, _: u64) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn copy_buffer(&mut self, _: u64) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_create(&mut self, _: u64, _: u64, _: u64) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn address_space_pin(&mut self) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn instance_block_init(&mut self, _: usize) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn page_size(&mut self, _: usize) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn address_space_map(&mut self, _: usize, _: u64) -> Result<Result<u64, NvStatus>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn address_space_unmap(&mut self, _: u64, _: usize) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_unpin(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn address_space_destroy(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_1e70_slot_100(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn lpwr_slot_178(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn vbios_slot_238(&mut self, index: u32) -> Result<u32, NvStatus> {
        nv_rs_core::gpu::acr_inputs::vbios_slot_238(self, index)
    }
    fn vbios_slot_240(&mut self, index: u32, value: u32) -> Result<(), NvStatus> {
        nv_rs_core::gpu::acr_inputs::vbios_slot_240(self, index, value)
    }
    fn pmu_slot_508(&mut self) -> Result<(), NvStatus> {
        // `_nv009524rm` -> `_nv028796rm` is the Falcon debug capture. The
        // existing PMU bring-up adapter records CPUCTL only; this cold path
        // has no capture sink, so preserve the documented no-op behavior.
        Ok(())
    }
    fn pmu_slot_2f8_status(&mut self, _: NvStatus) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_check(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
}

impl<R: RegisterIo> acr_unload::Services for DevinitIo<'_, R> {
    fn power_slot_160(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn interrupt_service(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn memory_slot_f10(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn vbios_slot_1b8(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

pub(crate) fn gp104_devinit_inputs() -> acr_unload::Inputs {
    acr_unload::Inputs {
        acr: acr_unload::AcrBytes::GV100,
        gpu: GpuFlags {
            byte_915: true,
            byte_917: false,
            byte_918: false,
            byte_919: false,
            byte_926: false,
        },
        gpu_91d: false,
        gpu_69e4: 0,
        gpu_22c0_1eb: false,
        gpu_914: false,
        gpu_252c: 0,
        // _nv028520rm skips ICD halt when byte_3b6 is set and Devinit is not
        // yet complete (0x2240c bit 1 == 0), which is always true here.
        gpu_97c: false,
        gpu_4de4: false,
        gpu_e00: 0,
        gpu_997: false,
        mc_present: true,
        pmu_9a2: false,
        pmu_state: 0,
        gpu_1e70_108: false,
        lpwr_234: true,
        memory_8ccf: false,
        vbios_2d8: false,
        clock: clock_gating::Inputs {
            gpu_22c8: Some(clock_gating::Object22c8 {
                ptr_11c0: false,
                byte_269: false,
                byte_280: false,
                child_11d8: None,
            }),
            gpu_6d41: false,
        },
        stale: [0; 5],
        max_imem_words: MAX_IMEM_WORDS,
    }
}

#[inline(never)]
pub(crate) fn cold_post_if_needed(
    guard: &mut LockedGpuRegisters,
    firmware: Option<&Result<LoadedPack, crate::firmware_pack::Error>>,
) -> Result<(), i32> {
    if guard.devinit_progress().get() == DevinitProgress::DmaRetained {
        return Err(-5);
    }
    let pci = guard.pci_token();
    let Ok(post_reg) = guard.read(vbios_devinit::REG_DEVINIT_COMPLETED) else {
        return Err(-5);
    };
    // Keep the existing stricter-than-stock refusal for failed reads and
    // all-ones/0xbad PRI-error words at 0x2240c: stock's helper exposes no read
    // error channel and tests bit 1 without filtering those words. No hardware
    // report has observed a 0xbad word at 0x2240c.
    match vbios_devinit::decode_devinit_posted_word(post_reg) {
        None => return Err(-5),
        Some(true) => {
            if guard.devinit_progress().get() == DevinitProgress::PostUnconfirmed {
                guard.devinit_progress().set(DevinitProgress::Idle);
            }
            return Ok(());
        }
        Some(false) => {}
    }
    let retrying_unconfirmed = guard.devinit_progress().get() == DevinitProgress::PostUnconfirmed;
    if retrying_unconfirmed {
        let scratch0 = guard.read(nv_rs_core::gpu::acr_inputs::SCRATCH_BASE);
        if !cold_post_needed(scratch0, Ok(post_reg)) {
            return Err(-5);
        }
    }
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 1) };
    let Some(Ok(loaded)) = firmware else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0001) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(pack) = loaded.pack() else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0001) };
        return setup_exit(retrying_unconfirmed);
    };

    let Some(mut rom_buf) = HeapBuf::alloc(GV100_DEVINIT_PROM_BYTES) else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0002) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(mut code_stage) = HeapBuf::alloc(DMA_BUF_BYTES) else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0003) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(mut data_stage) = HeapBuf::alloc(DMA_BUF_BYTES) else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0004) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(mut scratch) = HeapBuf::alloc(SCRATCH_BYTES) else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0005) };
        return setup_exit(retrying_unconfirmed);
    };
    let Some(ws_buf) = HeapBuf::alloc(mem::size_of::<Workspace>()) else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0006) };
        return setup_exit(retrying_unconfirmed);
    };

    // Read 256 KiB of PROM (0x300000..0x340000)
    let rom_slice = rom_buf.as_mut_slice();
    for (idx, chunk) in rom_slice.chunks_exact_mut(4).enumerate() {
        let Ok(w) = guard.read(rom::PROM_BASE + (idx as u32) * 4) else {
            unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0007) };
            return setup_exit(retrying_unconfirmed);
        };
        chunk.copy_from_slice(&w.to_le_bytes());
    }

    let img = match vbios_devinit::parse_devinit_from_rom(rom_buf.as_slice()) {
        Ok(v) => v,
        Err(_) => {
            unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0008) };
            return setup_exit(retrying_unconfirmed);
        }
    };
    let packed = match vbios_devinit::pack_devinit_buffers(
        rom_buf.as_slice(),
        &img,
        code_stage.as_mut_slice(),
        data_stage.as_mut_slice(),
    ) {
        Ok(v) => v,
        Err(_) => {
            unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0009) };
            return setup_exit(retrying_unconfirmed);
        }
    };
    let code_size = packed.code_buf_size as usize;
    let data_size = packed.data_buf_size as usize;
    if code_size == 0 || code_size > DMA_BUF_BYTES || data_size == 0 || data_size > DMA_BUF_BYTES {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0009) };
        return setup_exit(retrying_unconfirmed);
    }
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 2) };

    let Ok(mut dma) = (unsafe { LinuxDma::from_owned_pci(pci, 32) }) else {
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000a) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(code_backing) = dma.allocate(packed.code_buf_size as u64, 0x1000) else {
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000b) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(code_map) = dma.map(&code_backing) else {
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000c) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(data_backing) = dma.allocate(packed.data_buf_size as u64, 0x1000) else {
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000d) };
        return setup_exit(retrying_unconfirmed);
    };
    let Ok(data_map) = dma.map(&data_backing) else {
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000e) };
        return setup_exit(retrying_unconfirmed);
    };

    let dma_ready = unsafe {
        dma.write_backing(&code_backing, 0, &code_stage.as_slice()[..code_size])
            .is_ok()
    } && dma
        .sync_for_device(&code_backing, &code_map, 0, packed.code_buf_size as u64)
        .is_ok()
        && unsafe {
            dma.write_backing(&data_backing, 0, &data_stage.as_slice()[..data_size])
                .is_ok()
        }
        && dma
            .sync_for_device(&data_backing, &data_map, 0, packed.data_buf_size as u64)
            .is_ok();
    if !dma_ready {
        let _ = dma.unmap(&data_backing, &data_map);
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_000f) };
        return setup_exit(retrying_unconfirmed);
    }

    let desc = vbios_devinit::build_pmu_bl_desc(&packed, code_map.address, data_map.address);

    // Stock nv_pci_probe enables PCI bus mastering before any Falcon DMA.
    // On a cold-reset VFIO device, PCI_COMMAND_MASTER is still 0 here.
    let pci_cmd = guard.read(PCI_COMMAND).unwrap_or(u32::MAX);
    if pci_cmd == u32::MAX {
        let _ = dma.unmap(&data_backing, &data_map);
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0010) };
        return setup_exit(retrying_unconfirmed);
    }
    let master_was_on = pci_cmd & 4 != 0;
    if !master_was_on && unsafe { nv_rs_pci_bus_master(pci, true) } != 0 {
        let _ = dma.unmap(&data_backing, &data_map);
        let _ = dma.release(&data_backing);
        let _ = dma.unmap(&code_backing, &code_map);
        let _ = dma.release(&code_backing);
        let _ = dma.close();
        unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, 0x8000_0011) };
        return setup_exit(retrying_unconfirmed);
    }
    // _nv031068rm (GPU+0x780, called in _nv000283rm right before _nv000286rm).
    let _ = guard.write(0x1100, 0xe);
    let _ = guard.write(0x9084, 0);

    let inputs = acr_unload::Inputs {
        acr: acr_unload::AcrBytes::GV100,
        gpu: GpuFlags {
            byte_915: true,
            byte_917: false,
            byte_918: false,
            byte_919: false,
            byte_926: false,
        },
        gpu_91d: false,
        gpu_69e4: 0,
        gpu_22c0_1eb: false,
        gpu_914: false,
        gpu_252c: 0,
        // _nv028520rm skips ICD halt when byte_3b6 is set and Devinit is not
        // yet complete (0x2240c bit 1 == 0), which is always true here.
        gpu_97c: true,
        gpu_4de4: false,
        gpu_e00: 0,
        gpu_997: false,
        mc_present: true,
        pmu_9a2: false,
        pmu_state: 0,
        gpu_1e70_108: false,
        lpwr_234: false,
        memory_8ccf: false,
        vbios_2d8: false,
        clock: clock_gating::Inputs {
            gpu_22c8: Some(providers::GV100_OBJECT_22C8),
            gpu_6d41: false,
        },
        stale: [0; 5],
        max_imem_words: MAX_IMEM_WORDS,
    };
    let mut flcn_state = acr_unload::PmuFalcon {
        byte_3a7: false,
        byte_3aa: false,
        byte_3af: false,
        byte_3b6: false,
        byte_3bb: false,
        byte_3be: false,
        byte_28c4: false,
    };
    let mut pmu_state = acr_unload::PmuState {
        saved_mailbox: None,
        byte_42f: false,
        word_f60: acr_unload::NO_IMAGE,
        dma_addresses_published: false,
        descriptor_written: false,
    };
    let ws = unsafe { &mut *(ws_buf.ptr.as_ptr() as *mut Workspace) };
    let mut io = DevinitIo {
        guard,
    };
    let res = acr_unload::gv100_devinit_on_pmu(
        &mut io,
        &pack,
        ws,
        scratch.as_mut_slice(),
        &mut flcn_state,
        &mut pmu_state,
        &inputs,
        &desc,
    );
    let st = match res {
        Ok(s) => s.0,
        Err(_) => 0x8000_00ff,
    };
    let dma_addresses_published = pmu_state.dma_addresses_published;
    let post_after = io.guard.read(vbios_devinit::REG_DEVINIT_COMPLETED);
    let fb_after = io.guard.read(0x10_0ce0).unwrap_or(0);
    unsafe {
        nv_rs_bringup_note(pci, NOTE_STATUS, st);
        nv_rs_bringup_note(pci, NOTE_POST_REG, post_after.unwrap_or(0));
        nv_rs_bringup_note(pci, NOTE_FB_RANGE, fb_after);
    }

    finish_gv100_devinit_dma(
        io.guard,
        dma,
        code_backing,
        code_map,
        data_backing,
        data_map,
        dma_addresses_published,
    )?;
    if st != 0
        || post_after
            .ok()
            .and_then(vbios_devinit::decode_devinit_posted_word)
            != Some(true)
    {
        if dma_addresses_published {
            guard.devinit_progress().set(DevinitProgress::PostUnconfirmed);
        }
        return Err(-5);
    }
    if retrying_unconfirmed {
        guard.devinit_progress().set(DevinitProgress::Idle);
    }
    Ok(())
}

fn setup_exit(retrying_unconfirmed: bool) -> Result<(), i32> {
    if retrying_unconfirmed {
        Err(-5)
    } else {
        Ok(())
    }
}

fn stage_devinit_dma(
    dma: &mut LinuxDma,
    bytes: &[u8],
) -> Result<(Backing, DeviceMapping), BackendError> {
    let length = bytes.len() as u64;
    let backing = dma.allocate(length, 0x1000)?;
    let mapping = match dma.map(&backing) {
        Ok(mapping) => mapping,
        Err(error) => {
            dma.release(&backing)?;
            return Err(error);
        }
    };
    let result = unsafe { dma.write_backing(&backing, 0, bytes) }
        .and_then(|()| dma.sync_for_device(&backing, &mapping, 0, length));
    if let Err(error) = result {
        dma.unmap(&backing, &mapping)?;
        dma.release(&backing)?;
        return Err(error);
    }
    Ok((backing, mapping))
}

#[inline(never)]
fn run_gp104_devinit(
    guard: &mut LockedGpuRegisters,
    pack: &nv_rs_core::gpu::firmware_pack::Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    descriptor: &[u8; 0x54],
    chip: PascalDevinitChip,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    let mut io = DevinitIo {
        guard,
    };
    io.guard.devinit_progress().set(DevinitProgress::LaunchIncomplete);
    // The chip was validated against PMC_BOOT_0 by gp104_runtime_vram before any
    // chip-specific register is programmed; GP107/GP108 take their stock sequence.
    let prepared = if chip.uses_gp107_sequence() {
        vbios_devinit::gp107_prepare_devinit(&mut io)
    } else {
        vbios_devinit::gp104_prepare_devinit(&mut io, false)
    };
    if prepared.is_err() {
        return Err(-5);
    }
    let mut falcon = acr_unload::PmuFalcon {
        byte_3b6: true,
        byte_3bb: true,
        ..acr_unload::PmuFalcon::default()
    };
    let mut pmu = acr_unload::PmuState {
        word_f60: acr_unload::NO_IMAGE,
        ..acr_unload::PmuState::default()
    };
    let inputs = gp104_devinit_inputs();
    let result = acr_unload::gp104_devinit_on_pmu(
        &mut io,
        pack,
        workspace,
        scratch,
        &mut falcon,
        &mut pmu,
        &inputs,
        descriptor,
    );
    let halted = pmu_cpuctl_is_halted(io.guard.read(acr_load::PMU_BASE + flcn::CPUCTL));
    let status = result.as_ref().map_or(0x8000_00ff, |status| status.0);
    unsafe { nv_rs_bringup_note(pci, NOTE_STATUS, status) };
    if !halted {
        io.guard.devinit_progress().set(DevinitProgress::DmaRetained);
        return Err(-5);
    }

    if status == 0 {
        io.guard.devinit_progress().set(DevinitProgress::BusPending);
    }
    let bus = finish_gp104_bus(io.guard);
    if status == 0 && bus.is_ok() {
        io.guard.devinit_progress().set(DevinitProgress::Idle);
        Ok(())
    } else {
        Err(-5)
    }
}

fn finish_gp104_bus(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    let pci = guard.pci_token();
    let mut mask = bus_stage::INTERRUPT_MASK_AT_CONSTRUCT;
    bus_stage::gp104_finish_devinit(
        &mut crate::adapter_start::McReset(guard),
        &mut mask,
        |location, address, detail| unsafe {
            for value in [location, address, detail] {
                nv_rs_bringup_note(pci, 0x4449_00d0, value);
            }
        },
    )
    .map_err(|_| -5)
}

fn reconcile_gp104_bus(guard: &mut LockedGpuRegisters) -> Result<(), i32> {
    match guard.devinit_progress().get() {
        DevinitProgress::Fresh => {
            if !bus_stage::gp104_devinit_bus_ready(guard).map_err(|_| -5)? {
                finish_gp104_bus(guard)?;
            }
        }
        DevinitProgress::BusPending => finish_gp104_bus(guard)?,
        DevinitProgress::Idle => return Ok(()),
        _ => return Err(-5),
    }
    guard.devinit_progress().set(DevinitProgress::Idle);
    Ok(())
}

#[inline(never)]
fn capture_gp104_prom(guard: &mut LockedGpuRegisters) -> Result<HeapBuf, i32> {
    let mut prom = HeapBuf::alloc(GV100_DEVINIT_PROM_BYTES).ok_or(-12)?;
    for (index, word) in prom.as_mut_slice().chunks_exact_mut(4).enumerate() {
        let value = guard.read(rom::PROM_BASE + index as u32 * 4)?;
        word.copy_from_slice(&value.to_le_bytes());
    }
    Ok(prom)
}

/// The discrete GP104 first-open Devinit path verified on Tesla P4.
#[inline(never)]
fn gp104_cold_post(
    guard: &mut LockedGpuRegisters,
    firmware: &LoadedPack,
    prom: &[u8],
    chip: PascalDevinitChip,
) -> Result<(), i32> {
    let pci = guard.pci_token();
    // The Pascal startup path has already enabled bus mastering.
    let command = guard.read(PCI_COMMAND)?;
    if command == u32::MAX || command >> 20 == 0xbad || command & 4 == 0 {
        return Err(-5);
    }
    let pack = firmware.pack().map_err(|_| -22)?;
    let image = vbios_devinit::parse_devinit_from_rom(prom).map_err(|_| -22)?;
    let mut code = HeapBuf::alloc(vbios_devinit::MAX_DEVINIT_DMA_BYTES).ok_or(-12)?;
    let mut data = HeapBuf::alloc(vbios_devinit::MAX_DEVINIT_DMA_BYTES).ok_or(-12)?;
    let packed =
        vbios_devinit::pack_devinit_buffers(prom, &image, code.as_mut_slice(), data.as_mut_slice())
            .map_err(|_| -22)?;
    let scratch_bytes = acr_unload::loader_scratch_bytes(&pack).map_err(|_| -22)?;
    let mut scratch = HeapBuf::alloc(scratch_bytes).ok_or(-12)?;
    let workspace = HeapBuf::alloc(mem::size_of::<Workspace>()).ok_or(-12)?;
    let workspace = unsafe { &mut *workspace.ptr.as_ptr().cast::<Workspace>() };
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 2) };

    let code_bytes = code
        .as_slice()
        .get(..packed.code_buf_size as usize)
        .ok_or(-22)?;
    let data_bytes = data
        .as_slice()
        .get(..packed.data_buf_size as usize)
        .ok_or(-22)?;
    let mut dma = unsafe { LinuxDma::from_owned_pci(pci, 32) }.map_err(|error| error.0)?;
    let mut code_dma = None;
    let mut data_dma = None;
    let result = (|| {
        code_dma = Some(stage_devinit_dma(&mut dma, code_bytes).map_err(|error| error.0)?);
        data_dma = Some(stage_devinit_dma(&mut dma, data_bytes).map_err(|error| error.0)?);
        let descriptor = vbios_devinit::build_pmu_bl_desc(
            &packed,
            code_dma.as_ref().ok_or(-5)?.1.address,
            data_dma.as_ref().ok_or(-5)?.1.address,
        );
        run_gp104_devinit(guard, &pack, workspace, scratch.as_mut_slice(), &descriptor, chip)
    })();
    if guard.devinit_progress().get() != DevinitProgress::DmaRetained {
        for (backing, mapping) in [data_dma, code_dma].into_iter().flatten() {
            if dma.unmap(&backing, &mapping).is_ok() {
                let _ = dma.release(&backing);
            }
        }
        if dma.close_in_place().is_ok() {
            return result;
        }
    }
    guard.retain_devinit_dma(dma);
    unsafe { nv_rs_bringup_note(pci, NOTE_STAGE, 0x8000_0003) };
    Err(-5)
}

/// Run GP104 Devinit before Pascal runtime or framebuffer discovery.
#[cfg(not(nv_rs_edu_guest))]
#[inline(never)]
pub(crate) fn gp104_runtime_vram(
    guard: &mut LockedGpuRegisters,
    device: u16,
    allow_unverified: bool,
    firmware: &Result<LoadedPack, crate::firmware_pack::Error>,
) -> Result<Option<u64>, i32> {
    const TESLA_P4: u16 = 0x1bb3;
    const GTX_1070: u16 = 0x1b81;
    // Quadro P400 (GP107GL): never POSTed by the system BIOS when it is not the boot display.
    const QUADRO_P400: u16 = 0x1cb3;
    if vbios_devinit::is_gtx_1080(device) {
        return Ok(None);
    }
    let verified_device = matches!(device, TESLA_P4 | GTX_1070 | QUADRO_P400);
    if !allow_unverified && !verified_device {
        return Ok(None);
    }
    let progress = guard.devinit_progress().get();
    let mut prechecked_posted = None;
    if allow_unverified
        && !verified_device
        && matches!(progress, DevinitProgress::Fresh | DevinitProgress::Idle)
    {
        // Use PR #1788's posted-marker leg; its additional scratch-bit gate is absent here.
        match vbios_devinit::gp104_posted(guard) {
            Some(false) => prechecked_posted = Some(false),
            Some(true) | None => return Ok(None),
        }
    }
    // Bind the chip-specific Devinit preparation to the device that admitted this path:
    // refuse before programming anything when PMC_BOOT_0 cannot be read or disagrees.
    let chip = PascalDevinitChip::from_boot0(guard.read(0x0).ok()).ok_or(-5)?;
    if verified_device && !chip.matches_verified_device(device) {
        return Err(-5);
    }
    if !vbios_devinit::cold_post_admitted(device, chip, allow_unverified) {
        // #545 reports cold GP102 and GTX 1080 legacy-path failures; #545/#1580 own those boards.
        return Ok(None);
    }
    if progress == DevinitProgress::DmaRetained {
        return Err(-5);
    }
    if matches!(progress, DevinitProgress::Fresh | DevinitProgress::Idle) && device == GTX_1070 {
        // A firmware-initialized 1070 can already report usable memory.
        let raw = guard.read(nv_rs_core::mmu::vram::LOCAL_MEMORY_RANGE)?;
        if raw == u32::MAX || raw >> 20 == 0xbad {
            return Err(-5);
        }
        if let Some(bytes) = nv_rs_core::mmu::vram::read_vram_bytes_for_family(
            nv_rs_core::gpu::chip_arch::ArchFamily::Pascal,
            |_| Some(raw),
        ) {
            reconcile_gp104_bus(guard)?;
            return Ok(Some(bytes));
        }
    }
    let posted = match prechecked_posted.or_else(|| vbios_devinit::gp104_posted(guard)) {
        Some(posted) => posted,
        // An unreadable completion marker is not evidence of a cold board: on a P400 that this
        // driver has not touched yet, fall back to the plain geometry probe (the pre-cold-POST
        // behaviour). Only a readable "not posted" marker starts the cold POST.
        None if device == QUADRO_P400
            && matches!(progress, DevinitProgress::Fresh | DevinitProgress::Idle) =>
        {
            return Ok(None);
        }
        None => return Err(-5),
    };
    if !posted || progress == DevinitProgress::LaunchIncomplete {
        let firmware = firmware.as_ref().map_err(|e| match e {
            crate::firmware_pack::Error::Request(status) => *status,
            crate::firmware_pack::Error::Format(_) => -22,
        })?;
        let prom = capture_gp104_prom(guard)?;
        gp104_cold_post(guard, firmware, prom.as_slice(), chip)?;
    } else {
        reconcile_gp104_bus(guard)?;
    }
    vbios_devinit::gp104_posted_vram_bytes(guard).map(Some).ok_or(-5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn pmu_cpuctl_halt_requires_valid_read_and_halted_bit() {
        assert!(pmu_cpuctl_is_halted(Ok(flcn::CPUCTL_HALTED)));
        assert!(!pmu_cpuctl_is_halted(Ok(0)));
        assert!(!pmu_cpuctl_is_halted(Err(-5)));
        assert!(!pmu_cpuctl_is_halted(Ok(u32::MAX)));
        assert!(!pmu_cpuctl_is_halted(Ok(0xbad0_0000 | flcn::CPUCTL_HALTED)));
    }

    struct Registers(BTreeMap<u32, u32>);

    impl RegisterIo for Registers {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(*self.0.get(&offset).unwrap_or(&0))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.0.insert(offset, value);
            Ok(())
        }
    }

    #[test]
    fn cold_post_gate_requires_clear_scratch0_and_unposted_word() {
        assert!(cold_post_needed(Ok(0), Ok(0)));
        assert!(cold_post_needed(Ok(0x1580), Ok(0x10)));
        assert!(!cold_post_needed(Ok(1), Ok(0)));
        assert!(!cold_post_needed(Ok(u32::MAX), Ok(0)));
        assert!(!cold_post_needed(Err(-5), Ok(0)));
        assert!(!cold_post_needed(Ok(0), Err(-5)));
        assert!(!cold_post_needed(Ok(0), Ok(u32::MAX)));
        assert!(!cold_post_needed(Ok(0), Ok(0xbadf_3000)));
        assert!(!cold_post_needed(Ok(1), Ok(2)));
        assert!(!cold_post_needed(Ok(0), Ok(2)));
    }

    #[test]
    fn kernel_devinit_io_uses_vbios_scratch_accessors_for_pmu_request() {
        let mut registers = Registers(BTreeMap::from([(0x1584, 0x123)]));
        let mut io = DevinitIo {
            guard: &mut registers,
        };

        let word = acr_load::Services::vbios_slot_238(&mut io, 1).unwrap();
        acr_load::Services::vbios_slot_240(&mut io, 1, word | 0x200).unwrap();

        assert_eq!(io.guard.0.get(&0x1584), Some(&0x323));
        assert_eq!(io.guard.0.get(&0x1580), None);
    }

    #[test]
    fn kernel_devinit_timeout_uses_requested_duration_and_monotonic_checks() {
        let mut registers = Registers(BTreeMap::new());
        let mut io = DevinitIo {
            guard: &mut registers,
        };
        let mut clock = crate::clock::LinuxClock;
        let started = clock.monotonic_ns();
        let tick = clock.tick_resolution_ns();
        let mut deadline = flcn::Io::timeout_start(&mut io, 10_000, 0).unwrap();
        let finished = clock.monotonic_ns();

        // The deadline is read between `started` and `finished`, so bound it by that
        // interval instead of assuming the host schedules this thread promptly.
        assert!(deadline >= started + 10_000_000 + tick);
        assert!(deadline <= finished + 10_000_000 + tick);
        deadline = clock.monotonic_ns() + 1_000_000_000;
        assert_eq!(
            flcn::Io::timeout_check(&mut io, &mut deadline, 0),
            Ok(NvStatus::OK)
        );
        deadline = 0;
        assert_eq!(
            flcn::Io::timeout_check(&mut io, &mut deadline, 0),
            Ok(flcn::TIMEOUT)
        );
    }
}

#[cfg(test)]
#[path = "devinit_bringup_tests.rs"]
mod runtime_vram_tests;
