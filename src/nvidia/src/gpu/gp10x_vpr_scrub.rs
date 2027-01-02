//! Release of the video protected region a Pascal VBIOS can leave locked at POST.
//!
//! A GTX 1080 Ti (GP102) comes out of POST with VPR over most of its framebuffer, and
//! index 4 and 5 of the WPR register report the same bounds. The signed scrubber
//! (`nvidia/<chip>/nvdec/scrubber.bin`) runs on the NVDEC falcon and releases it.
//!
//! Source: Linux v6.8 Nouveau (MIT), paths under drivers/gpu/drm/nouveau/nvkm:
//! subdev/fb/base.c:136-175 (when to scrub), subdev/fb/gp102.c:29-41 and :57-66,
//! falcon/fw.c:30-117, :167-186 and :205-296, falcon/gm200.c:69-112, :140-215, :217-246, :248-349,
//! falcon/base.c:174-209, :242-252 and :273-275, engine/nvdec/gm107.c:24-33,
//! subdev/top/gk104.c:45-68 and :90, subdev/mc/nv04.c:33-46.
use super::registers::RegisterIo;
use crate::le;
use nv_rs_abi::NvStatus;

pub const VPR_INFO: u32 = 0x10_0cd0;
/// NVDEC in the engine-type field of the TOP table (top/gk104.c:90).
pub const TOP_NVDEC: u32 = 0x10;
const TOP: u32 = 0x2_2700;
const PMC_ENABLE: u32 = 0x200;
const BLOCK: usize = 0x100;
// The IMEM port has a 16-bit byte address (see falcon_imem::load's 0xfffc mask).
const IMEM_BYTES: u32 = 0x1_0000;

pub trait Io: RegisterIo {
    fn delay_us(&mut self, microseconds: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Register(NvStatus),
    /// The file is not a heavy-secure image this loader can write through PIO.
    Image,
    /// The TOP table has no NVDEC with an address and a reset bit.
    NoEngine,
    Timeout,
    /// The scrubber halted with this value in mailbox 0 instead of 0.
    Mailbox(u32),
    StillLocked,
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Register(status)
    }
}

fn read_status<I: RegisterIo>(io: &mut I, offset: u32) -> Result<u32, NvStatus> {
    let value = io.read32(offset)?;
    if value == u32::MAX || value >> 20 == 0xbad {
        return Err(NvStatus(0x40));
    }
    Ok(value)
}

/// gp102_fb_vpr_scrub_required (fb/gp102.c:35-41).
pub fn scrub_required<I: RegisterIo>(io: &mut I) -> Result<bool, NvStatus> {
    io.write32(VPR_INFO, 2)?;
    Ok(read_status(io, VPR_INFO)? & 0x10 != 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub base: u32,
    /// Its bit in NV_PMC_ENABLE.
    pub reset: u32,
}

/// Retained by the adapter until a failed scrub's NVDEC reset is confirmed.
#[derive(Clone, Copy, Default)]
pub struct Recovery {
    engine: Option<Engine>,
}

impl Recovery {
    pub const fn from_pending(engine: Option<Engine>) -> Self {
        Self { engine }
    }

    pub const fn pending_engine(&self) -> Option<Engine> {
        self.engine
    }

    pub fn recover<I: Io>(&mut self, io: &mut I) -> Result<(), Error> {
        if let Some(engine) = self.engine {
            disable(io, engine, true)?;
            self.engine = None;
        }
        Ok(())
    }
}

/// Address and reset bit of an engine type, as top/gk104.c:45-68 decodes the table.
pub fn top_engine<I: RegisterIo>(io: &mut I, kind: u32) -> Result<Option<Engine>, NvStatus> {
    let (mut base, mut reset, mut found) = (0, None, None);
    for index in 0..64 {
        let data = io.read32(TOP + index * 4)?;
        match data & 3 {
            0 => continue,
            1 => base = data & 0x00ff_f000,
            2 if data & 4 != 0 => reset = Some((data >> 9) & 31),
            2 => {}
            _ => found = Some((data & 0x7fff_fffc) >> 2),
        }
        if data & 0x8000_0000 == 0 {
            if found == Some(kind) {
                return Ok(reset.filter(|_| base != 0).map(|bit| Engine {
                    base,
                    reset: 1 << bit,
                }));
            }
            (base, reset, found) = (0, None, None);
        }
    }
    Ok(None)
}

/// A heavy-secure image without a boot loader, as nvkm_falcon_fw_ctor_hs reads it
/// (falcon/fw.c:205-296, the 0x10de container).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scrubber<'a> {
    image: &'a [u8],
    /// Production, then debug (nvkm_falcon_fw_sign, falcon/fw.c:167-186).
    signatures: [&'a [u8]; 2],
    patch: usize,
    /// Falcon address of the non-secure code; it is the first bytes of the image.
    pub plain_base: u32,
    plain_bytes: usize,
    /// Falcon address of the secure code and its place in the image.
    pub secure_base: u32,
    secure: (usize, usize),
    data: (usize, usize),
}

impl<'a> Scrubber<'a> {
    pub fn parse(blob: &'a [u8]) -> Option<Self> {
        let at = |offset: usize| le::get::u32(blob, offset);
        let range = |bytes: &'a [u8], offset: u32, size: u32| {
            bytes.get(offset as usize..(offset as usize).checked_add(size as usize)?)
        };
        if at(0)? != 0x10de {
            return None;
        }
        let header = at(12)? as usize;
        let image = range(blob, at(16)?, at(20)?)?;
        let field = |index: usize| at(header.checked_add(index * 4)?);
        let (debug, debug_size, production, size) = (field(0)?, field(1)?, field(2)?, field(3)?);
        let patch = at(field(4)? as usize)?;
        let select = at(field(5)? as usize)?;
        if size == 0 || size & 3 != 0 || debug_size != size || patch & 3 != 0 {
            return None;
        }
        range(image, patch, size)?;
        let load = field(6)? as usize;
        let entry = |index: usize| at(load.checked_add(index * 4)?);
        let (plain_base, plain_size, data_base, data_size, apps) = (
            entry(0)?,
            entry(1)?,
            entry(2)?,
            entry(3)?,
            entry(4)? as usize,
        );
        if apps == 0 || apps > 8 {
            return None;
        }
        let (secure_offset, secure_size) = (entry(5)?, entry(5 + apps)?);
        // nvkm_falcon_pio_wr (falcon/base.c:186) refuses code that is not whole 256-byte
        // blocks, and gm200_flcn_pio_dmem_wr data that is not whole words.
        let blocks = |size: u32| size != 0 && (size as usize).is_multiple_of(BLOCK);
        // The secure code is read a word at a time (`Scrubber::word`), so its start must be
        // word-aligned or the last word of a block runs off the end of the signature.
        if !blocks(plain_size)
            || !blocks(secure_size)
            || !(plain_base as usize).is_multiple_of(BLOCK)
            || secure_offset & 3 != 0
        {
            return None;
        }
        let secure_base = secure_offset.checked_next_multiple_of(BLOCK as u32)?;
        let plain_end = plain_base.checked_add(plain_size)?;
        let secure_end = secure_base.checked_add(secure_size)?;
        if plain_end > IMEM_BYTES
            || secure_end > IMEM_BYTES
            || (plain_base < secure_end && secure_base < plain_end)
        {
            return None;
        }
        if data_size == 0 || data_size & 3 != 0 || data_base & 3 != 0 {
            return None;
        }
        range(image, 0, plain_size)?;
        range(image, secure_offset, secure_size)?;
        range(image, data_base, data_size)?;
        Some(Self {
            image,
            signatures: [
                range(blob, production.checked_add(select)?, size)?,
                range(blob, debug.checked_add(select)?, size)?,
            ],
            patch: patch as usize,
            plain_base,
            plain_bytes: plain_size as usize,
            secure_base,
            secure: (secure_offset as usize, secure_size as usize),
            data: (data_base as usize, data_size as usize),
        })
    }

    /// A word of the image with the chosen signature in place (nvkm_falcon_fw_patch,
    /// falcon/fw.c:30-64).
    fn word(&self, offset: usize, debug: bool) -> u32 {
        let signature = self.signatures[usize::from(debug)];
        match offset.checked_sub(self.patch) {
            Some(index) if index < signature.len() => le::idx::u32(signature, index),
            _ => le::idx::u32(self.image, offset),
        }
    }
}

fn mask<I: RegisterIo>(io: &mut I, register: u32, bits: u32, value: u32) -> Result<(), NvStatus> {
    let previous = read_status(io, register)?;
    io.write32(register, (previous & !bits) | (value & bits))
}

/// gm200_flcn_enable for a falcon reset through PMC (falcon/gm200.c:154-181,
/// nv04_mc_device_enable mc/nv04.c:39-46, gm200_flcn_reset_wait_mem_scrubbing :140-152).
fn enable<I: Io>(io: &mut I, engine: Engine) -> Result<(), Error> {
    mask(io, PMC_ENABLE, engine.reset, engine.reset)?;
    io.read32(PMC_ENABLE)?;
    mask(io, engine.base + 0x040, 0, 0)?;
    for _ in 0..1000 {
        if io.read32(engine.base + 0x10c)? & 6 == 0 {
            let boot = io.read32(0)?;
            return Ok(io.write32(engine.base + 0x084, boot)?);
        }
        io.delay_us(10);
    }
    Err(Error::Timeout)
}

/// gm200_flcn_disable (falcon/gm200.c:183-215, nv04_mc_device_disable mc/nv04.c:33-37).
/// On recovery, Falcon-local cleanup is best-effort so a register error there cannot skip
/// holding the engine in reset through `NV_PMC_ENABLE`.
fn disable<I: Io>(io: &mut I, engine: Engine, best_effort_falcon: bool) -> Result<(), Error> {
    if best_effort_falcon {
        let _ = mask(io, engine.base + 0x048, 3, 0);
        let _ = io.write32(engine.base + 0x014, u32::MAX);
    } else {
        mask(io, engine.base + 0x048, 3, 0)?;
        io.write32(engine.base + 0x014, u32::MAX)?;
    }
    mask(io, PMC_ENABLE, engine.reset, 0)?;
    if read_status(io, PMC_ENABLE)? & engine.reset != 0 {
        return Err(Error::Timeout);
    }
    Ok(())
}

/// gm200_flcn_pio_imem_wr_init and _wr (falcon/gm200.c:97-112) under nvkm_falcon_pio_wr.
fn write_code<I: Io>(
    io: &mut I,
    engine: Engine,
    scrubber: &Scrubber<'_>,
    address: u32,
    secure: bool,
    (start, bytes): (usize, usize),
    debug: bool,
) -> Result<(), Error> {
    io.write32(
        engine.base + 0x180,
        (u32::from(secure) << 28) | (1 << 24) | address,
    )?;
    for (block, start) in (start..start + bytes).step_by(BLOCK).enumerate() {
        io.write32(engine.base + 0x188, (address >> 8) + block as u32)?;
        for offset in (start..start + BLOCK).step_by(4) {
            io.write32(engine.base + 0x184, scrubber.word(offset, debug))?;
        }
    }
    Ok(())
}

/// nvkm_falcon_fw_boot (falcon/fw.c:73-117) with gm200_flcn_fw: the falcon's fuse picks
/// the signature, then reset, PIO load without an instance block, and boot.
fn boot<I: Io>(io: &mut I, scrubber: &Scrubber<'_>, engine: Engine) -> Result<(), Error> {
    // gm200_flcn_fw_signature (falcon/gm200.c:330-349), debug register of gm107_nvdec_flcn.
    enable(io, engine)?;
    let debug = io.read32(engine.base + 0xd00)? & 0x0010_0000 != 0;
    // nvkm_falcon_reset (falcon/base.c:242-252).
    disable(io, engine, false)?;
    enable(io, engine)?;
    let hwcfg = io.read32(engine.base + 0x108)?;
    let imem_bytes = (hwcfg & 0x1ff) << 8;
    let dmem_bytes = (hwcfg & 0x3fe00) >> 1;
    let plain_end = scrubber.plain_base + scrubber.plain_bytes as u32;
    let secure_end = scrubber.secure_base + scrubber.secure.1 as u32;
    if plain_end > imem_bytes || secure_end > imem_bytes || scrubber.data.1 > dmem_bytes as usize {
        return Err(Error::Image);
    }
    // gm200_flcn_fw_load (falcon/gm200.c:248-322).
    mask(io, engine.base + 0x624, 0x80, 0x80)?;
    io.write32(engine.base + 0x10c, 0)?;
    let plain = (0, scrubber.plain_bytes);
    write_code(
        io,
        engine,
        scrubber,
        scrubber.plain_base,
        false,
        plain,
        debug,
    )?;
    write_code(
        io,
        engine,
        scrubber,
        scrubber.secure_base,
        true,
        scrubber.secure,
        debug,
    )?;
    io.write32(engine.base + 0x1c0, 1 << 24)?;
    let (start, bytes) = scrubber.data;
    for offset in (start..start + bytes).step_by(4) {
        io.write32(engine.base + 0x1c4, scrubber.word(offset, debug))?;
    }
    // gm200_flcn_fw_boot (falcon/gm200.c:217-246) with mbox0_ok = 0 and no irqsclr.
    io.write32(engine.base + 0x040, 0xcafe_beef)?;
    io.write32(engine.base + 0x104, scrubber.plain_base)?;
    io.write32(engine.base + 0x100, 2)?;
    let mailbox = wait_halted(io, engine)?.ok_or(Error::Timeout)?;
    if mailbox != 0 {
        return Err(Error::Mailbox(mailbox));
    }
    Ok(())
}

/// Polls for the falcon halt (gm200_flcn_fw_boot, falcon/gm200.c:217-246) and returns
/// mailbox 0, or `None` if it did not halt in time.
fn wait_halted<I: Io>(io: &mut I, engine: Engine) -> Result<Option<u32>, Error> {
    let mut halted = false;
    for _ in 0..200_000 {
        if io.read32(engine.base + 0x100)? & 0x10 != 0 {
            halted = true;
            break;
        }
        io.delay_us(10);
    }
    if !halted {
        return Ok(None);
    }
    let mailbox = io.read32(engine.base + 0x040)?;
    io.read32(engine.base + 0x044)?;
    Ok(Some(mailbox))
}

/// Runs the scrubber and checks that it released the region (fb/base.c:162-171). The
/// caller has seen `scrub_required`. NVDEC is left enabled and halted, as Nouveau leaves it.
pub fn scrub<I: Io>(io: &mut I, blob: &[u8], recovery: &mut Recovery) -> Result<(), Error> {
    recovery.recover(io)?;
    let scrubber = Scrubber::parse(blob).ok_or(Error::Image)?;
    let engine = top_engine(io, TOP_NVDEC)?.ok_or(Error::NoEngine)?;
    if !scrub_required(io)? {
        return Ok(());
    }
    // A failed MMIO write may still have changed hardware; retain ownership before enabling.
    recovery.engine = Some(engine);
    if let Err(error) = boot(io, &scrubber, engine) {
        let _ = recovery.recover(io);
        return Err(error);
    }
    // Keep the reset obligation through the VPR verification: a halted engine whose
    // lock is still set (or whose status read fails) has not proved it released the
    // region, so the caller must store the pending engine for a later open or the
    // removal retry to reset.
    if scrub_required(io)? {
        return Err(Error::StillLocked);
    }
    recovery.engine = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const NVDEC: u32 = 0x8_4000;

    fn scrub<I: Io>(io: &mut I, blob: &[u8]) -> Result<(), Error> {
        super::scrub(io, blob, &mut Recovery::default())
    }

    /// A GP102-like device: NVDEC in TOP at 0x84000 with reset bit 15, a falcon that halts
    /// when started, and VPR that the scrubber releases.
    struct Device {
        writes: Vec<(u32, u32)>,
        fault_at: Option<usize>,
        pmc: u32,
        vpr_index: u32,
        locked: bool,
        debug: bool,
        started: bool,
        halts: bool,
        releases: bool,
        mailbox: u32,
        top: [u32; 6],
        accesses: usize,
        fail_at: Option<usize>,
        fail_cleanup: bool,
        fail_pmc_cleanup: bool,
        ignore_reset: bool,
        scrub_timeout_enable: Option<usize>,
        enables: usize,
        mailbox_read_fails: bool,
        hwcfg: u32,
    }

    impl Device {
        fn new() -> Self {
            Self {
                writes: Vec::new(),
                fault_at: None,
                pmc: 0x4000_2121,
                vpr_index: 0,
                locked: true,
                debug: false,
                started: false,
                halts: true,
                releases: true,
                mailbox: 0,
                accesses: 0,
                fail_at: None,
                fail_cleanup: false,
                fail_pmc_cleanup: false,
                ignore_reset: false,
                scrub_timeout_enable: None,
                enables: 0,
                mailbox_read_fails: false,
                hwcfg: 0x40 | (0x40 << 9),
                top: [
                    // GR: type 0, a chain of three entries.
                    0x8000_0003,
                    0x8040_9001,
                    0x0000_1836,
                    // NVDEC: type 0x10, address 0x84000, reset bit 15.
                    0x8000_0043,
                    0x8008_4001,
                    0x0020_1e16,
                ],
            }
        }
    }

    impl Device {
        fn access(&mut self) -> Result<(), NvStatus> {
            self.accesses += 1;
            if self.fail_at == Some(self.accesses) {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            Ok(())
        }
    }

    impl RegisterIo for Device {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.access()?;
            if self.fault_at == Some(self.accesses) {
                return Ok(0xbad0_0000);
            }
            if (self.fail_cleanup && self.started && offset == NVDEC + 0x048)
                || (self.fail_pmc_cleanup && self.started && offset == PMC_ENABLE)
                || (self.mailbox_read_fails
                    && self.started
                    && matches!(offset, o if o == NVDEC + 0x040 || o == NVDEC + 0x044))
            {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            Ok(match offset {
                0 => 0x1320_00a1,
                PMC_ENABLE => self.pmc,
                VPR_INFO if self.vpr_index == 2 => 0x2a | (u32::from(self.locked) << 4),
                VPR_INFO => self.vpr_index,
                0x2_2700..0x2_2800 => *self.top.get(((offset - TOP) / 4) as usize).unwrap_or(&0),
                o if o == NVDEC + 0x10c && self.scrub_timeout_enable == Some(self.enables) => 6,
                o if o == NVDEC + 0x108 => self.hwcfg,
                o if o == NVDEC + 0xd00 => u32::from(self.debug) << 20,
                o if o == NVDEC + 0x100 => u32::from(self.started && self.halts) << 4,
                o if o == NVDEC + 0x040 && self.started => self.mailbox,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.access()?;
            self.writes.push((offset, value));
            match offset {
                PMC_ENABLE => {
                    if value & (1 << 15) != 0 {
                        self.enables += 1;
                    } else if self.ignore_reset {
                        return Ok(());
                    } else {
                        self.started = false;
                    }
                    self.pmc = value;
                }
                VPR_INFO => self.vpr_index = value & 3,
                o if o == NVDEC + 0x100 && value == 2 => {
                    self.started = true;
                    if self.halts && self.releases {
                        self.locked = false;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    impl Io for Device {
        fn delay_us(&mut self, _: u32) {}
    }

    /// The layout of the linux-firmware file: container header, heavy-secure header at
    /// 0x100, image at 0x200 (256 bytes of plain code, `secure` bytes of secure code, then
    /// 256 bytes of data that start with the signature slot).
    fn blob(secure: u32) -> Vec<u8> {
        let image_bytes = 0x100 + secure + 0x100;
        let mut blob = std::vec![0u8; 0x200 + image_bytes as usize];
        let mut put = |offset: usize, value: u32| {
            blob[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        for (index, value) in [0x10de, 1, 0x200 + image_bytes, 0x100, 0x200, image_bytes]
            .into_iter()
            .enumerate()
        {
            put(index * 4, value);
        }
        // debug signature, production signature, patch location, patch selector, load header.
        for (index, value) in [0x120, 0x10, 0x130, 0x10, 0x140, 0x144, 0x148, 0x24]
            .into_iter()
            .enumerate()
        {
            put(0x100 + index * 4, value);
        }
        put(0x140, 0x100 + secure);
        put(0x144, 0);
        for (index, value) in [0, 0x100, 0x100 + secure, 0x100, 1, 0x100, secure]
            .into_iter()
            .enumerate()
        {
            put(0x148 + index * 4, value);
        }
        for index in 0..4 {
            put(0x120 + index * 4, 0xdddd_0000 + index as u32);
            put(0x130 + index * 4, 0xaaaa_0000 + index as u32);
        }
        for offset in (0..image_bytes as usize).step_by(4) {
            put(0x200 + offset, 0x1000_0000 + offset as u32);
        }
        blob
    }

    #[test]
    fn scrub_is_required_only_while_index_two_has_bit_four() {
        let mut device = Device::new();
        assert_eq!(scrub_required(&mut device), Ok(true));
        assert_eq!(device.writes, [(VPR_INFO, 2)]);
        device.locked = false;
        assert_eq!(scrub_required(&mut device), Ok(false));
    }

    #[test]
    fn pri_fault_cannot_confirm_vpr_clear_or_nvdec_reset() {
        let mut device = Device::new();
        device.fault_at = Some(2);
        assert_eq!(scrub_required(&mut device), Err(NvStatus(0x40)));

        let engine = Some(Engine {
            base: NVDEC,
            reset: 1 << 15,
        });
        let mut recovery = Recovery::from_pending(engine);
        device.fault_at = Some(device.accesses + 6);
        assert_eq!(
            recovery.recover(&mut device),
            Err(Error::Register(NvStatus(0x40)))
        );
        assert_eq!(recovery.pending_engine(), engine);
    }

    #[test]
    fn top_table_gives_the_engine_address_and_reset_bit() {
        let mut device = Device::new();
        assert_eq!(
            top_engine(&mut device, TOP_NVDEC),
            Ok(Some(Engine {
                base: NVDEC,
                reset: 1 << 15
            }))
        );
        assert_eq!(top_engine(&mut device, 0x0d), Ok(None));
        // An engine without a reset bit is not one this loader can reset.
        device.top[5] = 0x0020_0012;
        assert_eq!(top_engine(&mut device, TOP_NVDEC), Ok(None));
        assert_eq!(scrub(&mut device, &blob(0x200)), Err(Error::NoEngine));
        assert!(device.writes.is_empty());
    }

    #[test]
    fn image_is_read_as_the_heavy_secure_container() {
        let blob = blob(0x200);
        let scrubber = Scrubber::parse(&blob).unwrap();
        assert_eq!((scrubber.plain_base, scrubber.plain_bytes), (0, 0x100));
        assert_eq!(
            (scrubber.secure_base, scrubber.secure),
            (0x100, (0x100, 0x200))
        );
        assert_eq!((scrubber.data, scrubber.patch), ((0x300, 0x100), 0x300));
        // Outside the signature slot the image is unchanged; inside it the fuse chooses.
        assert_eq!(scrubber.word(0x2fc, false), 0x1000_02fc);
        assert_eq!(scrubber.word(0x300, false), 0xaaaa_0000);
        assert_eq!(scrubber.word(0x30c, true), 0xdddd_0003);
        assert_eq!(scrubber.word(0x310, true), 0x1000_0310);

        let mut wrong = blob.clone();
        wrong[0] = 0xdf;
        assert_eq!(Scrubber::parse(&wrong), None);
        assert_eq!(Scrubber::parse(&blob[..blob.len() - 4]), None);
        // Code that is not whole 256-byte blocks is refused, as nvkm_falcon_pio_wr does.
        let mut partial = blob.clone();
        partial[0x148 + 6 * 4..][..4].copy_from_slice(&0x1f0u32.to_le_bytes());
        assert_eq!(Scrubber::parse(&partial), None);
    }

    #[test]
    fn nonzero_signature_selector_is_a_byte_offset() {
        let mut blob = blob(0x200);
        for (offset, value) in [
            (0x3e0usize, 0x5555_0000u32),
            (0x400, 0x6666_0000),
            (0x4d0, 0x9999_0000),
            (0x4f0, 0x8888_0000),
        ] {
            for index in 0..4 {
                blob[offset + index * 4..offset + index * 4 + 4]
                    .copy_from_slice(&(value + index as u32).to_le_bytes());
            }
        }
        // debug base 0x3d0, production base 0x3f0, selector 0x10 as a byte offset,
        // signature size 0x10. Scaling the selector by size would read 0x4d0/0x4f0.
        blob[0x100..0x104].copy_from_slice(&0x3d0u32.to_le_bytes());
        blob[0x108..0x10c].copy_from_slice(&0x3f0u32.to_le_bytes());
        blob[0x144..0x148].copy_from_slice(&0x10u32.to_le_bytes());
        let scrubber = Scrubber::parse(&blob).unwrap();
        assert_eq!(scrubber.word(0x300, false), 0x6666_0000);
        assert_eq!(scrubber.word(0x304, false), 0x6666_0001);
        assert_eq!(scrubber.word(0x300, true), 0x5555_0000);
        assert_eq!(scrubber.word(0x304, true), 0x5555_0001);
    }

    #[test]
    fn scrub_follows_the_nouveau_boot_sequence() {
        let mut device = Device::new();
        assert_eq!(scrub(&mut device, &blob(0x200)), Ok(()));
        let writes = core::mem::take(&mut device.writes);
        let enable = [
            (PMC_ENABLE, 0x4000_a121),
            (NVDEC + 0x040, 0),
            (NVDEC + 0x084, 0x1320_00a1),
        ];
        let mut expected = Vec::new();
        expected.push((VPR_INFO, 2));
        expected.extend(enable);
        expected.extend([
            (NVDEC + 0x048, 0),
            (NVDEC + 0x014, u32::MAX),
            (PMC_ENABLE, 0x4000_2121),
        ]);
        expected.extend(enable);
        expected.extend([(NVDEC + 0x624, 0x80), (NVDEC + 0x10c, 0)]);
        expected.extend([(NVDEC + 0x180, 0x0100_0000), (NVDEC + 0x188, 0)]);
        expected.extend(
            (0..0x100)
                .step_by(4)
                .map(|o| (NVDEC + 0x184, 0x1000_0000 + o)),
        );
        expected.push((NVDEC + 0x180, 0x1100_0100));
        for block in 0..2 {
            expected.push((NVDEC + 0x188, 1 + block));
            let start = 0x100 + block * 0x100;
            expected.extend(
                (start..start + 0x100)
                    .step_by(4)
                    .map(|o| (NVDEC + 0x184, 0x1000_0000 + o)),
            );
        }
        expected.push((NVDEC + 0x1c0, 0x0100_0000));
        expected.extend((0..4).map(|index| (NVDEC + 0x1c4, 0xaaaa_0000 + index)));
        expected.extend(
            (0x310..0x400)
                .step_by(4)
                .map(|o| (NVDEC + 0x1c4, 0x1000_0000 + o)),
        );
        expected.extend([
            (NVDEC + 0x040, 0xcafe_beef),
            (NVDEC + 0x104, 0),
            (NVDEC + 0x100, 2),
            (VPR_INFO, 2),
        ]);
        assert_eq!(writes, expected);
        // NVDEC stays enabled, as after nvkm_falcon_fw_boot.
        assert_eq!(device.pmc, 0x4000_a121);
    }

    #[test]
    fn debug_fuse_selects_the_debug_signature() {
        let mut device = Device::new();
        device.debug = true;
        assert_eq!(scrub(&mut device, &blob(0x100)), Ok(()));
        let data: Vec<u32> = device
            .writes
            .iter()
            .filter(|(register, _)| *register == NVDEC + 0x1c4)
            .map(|(_, value)| *value)
            .take(5)
            .collect();
        assert_eq!(
            data,
            [
                0xdddd_0000,
                0xdddd_0001,
                0xdddd_0002,
                0xdddd_0003,
                0x1000_0210
            ]
        );
    }

    #[test]
    fn failures_are_reported_and_nothing_is_written_for_a_bad_image() {
        let mut device = Device::new();
        assert_eq!(scrub(&mut device, &[0u8; 64]), Err(Error::Image));
        assert!(device.writes.is_empty());

        device.mailbox = 0x1d;
        assert_eq!(scrub(&mut device, &blob(0x100)), Err(Error::Mailbox(0x1d)));

        let mut device = Device::new();
        device.releases = false;
        assert_eq!(scrub(&mut device, &blob(0x100)), Err(Error::StillLocked));

        let mut device = Device::new();
        device.halts = false;
        assert_eq!(scrub(&mut device, &blob(0x100)), Err(Error::Timeout));
        // A falcon that never halts is stopped: NVDEC's PMC reset bit (15) is cleared again.
        assert_eq!(device.pmc & (1 << 15), 0);
    }

    #[test]
    fn a_secure_offset_that_is_not_word_aligned_is_rejected() {
        let mut image = blob(0x200);
        image[0x15c..0x160].copy_from_slice(&0x111u32.to_le_bytes());
        let mut device = Device::new();
        assert_eq!(scrub(&mut device, &image), Err(Error::Image));
        assert!(device.writes.is_empty());
    }

    #[test]
    fn imem_destinations_and_extents_fit_the_port_address() {
        for base in [0x1_0000u32, 0x0100_0000, 0x1000_0000, 0xffff_ff00] {
            let mut image = blob(0x200);
            image[0x148..0x14c].copy_from_slice(&base.to_le_bytes());
            let mut device = Device::new();
            assert_eq!(scrub(&mut device, &image), Err(Error::Image));
            assert!(device.writes.is_empty());
        }
        let mut image = blob(0x200);
        image[0x148..0x14c].copy_from_slice(&0xff00u32.to_le_bytes());
        assert!(Scrubber::parse(&image).is_some());
        image[0x14c..0x150].copy_from_slice(&0x200u32.to_le_bytes());
        assert_eq!(Scrubber::parse(&image), None);

        let mut image = blob(0x1_0000);
        image[0x160..0x164].copy_from_slice(&0x100u32.to_le_bytes());
        image[0x15c..0x160].copy_from_slice(&0xff00u32.to_le_bytes());
        assert!(Scrubber::parse(&image).is_some());
        for offset in [0xff04u32, 0x1_0000] {
            image[0x15c..0x160].copy_from_slice(&offset.to_le_bytes());
            assert_eq!(Scrubber::parse(&image), None);
        }
        image[0x15c..0x160].copy_from_slice(&0xff00u32.to_le_bytes());
        image[0x160..0x164].copy_from_slice(&0x200u32.to_le_bytes());
        assert_eq!(Scrubber::parse(&image), None);
    }

    #[test]
    fn overlapping_plain_and_secure_imem_blocks_are_rejected() {
        for (plain_base, secure_offset) in [(0x100u32, 0x100u32), (0x200, 0x104)] {
            let mut image = blob(0x200);
            image[0x148..0x14c].copy_from_slice(&plain_base.to_le_bytes());
            image[0x15c..0x160].copy_from_slice(&secure_offset.to_le_bytes());
            let mut device = Device::new();
            assert_eq!(scrub(&mut device, &image), Err(Error::Image));
            assert!(device.writes.is_empty());
        }
        // Adjacent ranges are valid in either order, including a rounded secure start.
        for (plain_base, secure_offset) in [(0u32, 0x100u32), (0x300, 0x100), (0x100, 0x104)] {
            let mut image = blob(0x200);
            image[0x148..0x14c].copy_from_slice(&plain_base.to_le_bytes());
            image[0x15c..0x160].copy_from_slice(&secure_offset.to_le_bytes());
            assert!(Scrubber::parse(&image).is_some());
        }
    }

    #[test]
    fn code_upload_must_fit_the_hwcfg_imem_capacity() {
        for (plain_base, secure_size, exact_imem) in
            [(0u32, 0x200u32, 0x300u32), (0x300, 0x200, 0x400)]
        {
            let mut image = blob(secure_size);
            image[0x148..0x14c].copy_from_slice(&plain_base.to_le_bytes());
            assert!(Scrubber::parse(&image).is_some());
            for (imem_bytes, should_fit) in [(exact_imem - 0x100, false), (exact_imem, true)] {
                let mut device = Device::new();
                // Set all non-IMEM/DMEM HWCFG bits to catch unmasked field extraction.
                device.hwcfg = (imem_bytes >> 8) | (0x40 << 9) | !0x3ffff;
                let mut recovery = Recovery::default();
                let result = super::scrub(&mut device, &image, &mut recovery);
                if should_fit {
                    assert_eq!(result, Ok(()));
                } else {
                    assert_eq!(result, Err(Error::Image));
                    assert!(!device.writes.iter().any(|(r, _)| {
                        [
                            NVDEC + 0x180,
                            NVDEC + 0x184,
                            NVDEC + 0x1c0,
                            NVDEC + 0x1c4,
                            NVDEC + 0x100,
                        ]
                        .contains(r)
                    }));
                    assert_eq!(device.pmc & (1 << 15), 0);
                    assert_eq!(recovery.pending_engine(), None);
                }
            }
        }
    }

    #[test]
    fn data_upload_must_fit_the_hwcfg_dmem_capacity() {
        for capacity in [0u32, 0x100, 0x1ff00] {
            for bytes in [capacity.max(16), (capacity + 4).max(16)] {
                let mut image = blob(0x100);
                image.resize(0x200 + 0x200 + bytes as usize, 0);
                let image_bytes = image.len() as u32 - 0x200;
                image[20..24].copy_from_slice(&image_bytes.to_le_bytes());
                image[0x154..0x158].copy_from_slice(&bytes.to_le_bytes());
                assert!(Scrubber::parse(&image).is_some());
                let mut device = Device::new();
                // All non-DMEM HWCFG bits are set to catch an unmasked field extraction.
                device.hwcfg = (capacity << 1) | !0x3fe00;
                let mut recovery = Recovery::default();
                let result = super::scrub(&mut device, &image, &mut recovery);
                if bytes <= capacity {
                    assert_eq!(result, Ok(()));
                    assert_eq!(
                        device
                            .writes
                            .iter()
                            .filter(|(r, _)| *r == NVDEC + 0x1c4)
                            .count(),
                        bytes as usize / 4
                    );
                } else {
                    assert_eq!(result, Err(Error::Image));
                    assert!(!device.writes.iter().any(|(r, _)| {
                        [
                            NVDEC + 0x180,
                            NVDEC + 0x184,
                            NVDEC + 0x1c0,
                            NVDEC + 0x1c4,
                            NVDEC + 0x100,
                        ]
                        .contains(r)
                    }));
                    assert_eq!(device.pmc & (1 << 15), 0);
                    assert_eq!(recovery.pending_engine(), None);
                }
            }
        }
    }

    #[test]
    fn every_boot_register_failure_attempts_reset_and_preserves_the_error() {
        let image = blob(0x100);
        let mut successful = Device::new();
        assert_eq!(scrub(&mut successful, &image), Ok(()));
        // Six TOP reads precede the pre-boot VPR recheck and boot; the final two accesses check VPR after halt.
        for fail_at in 7..=successful.accesses - 2 {
            let mut device = Device::new();
            device.fail_at = Some(fail_at);
            let mut recovery = Recovery::default();
            assert_eq!(
                super::scrub(&mut device, &image, &mut recovery),
                Err(Error::Register(NvStatus::INVALID_ARGUMENT)),
                "access {fail_at}"
            );
            assert_eq!(device.pmc & (1 << 15), 0, "access {fail_at}");
            assert_eq!(recovery.pending_engine(), None, "access {fail_at}");
        }
    }

    #[test]
    fn both_enable_timeouts_reset_nvdec() {
        for enable in [1, 2] {
            let mut device = Device::new();
            device.scrub_timeout_enable = Some(enable);
            assert_eq!(scrub(&mut device, &blob(0x100)), Err(Error::Timeout));
            assert_eq!(device.pmc & (1 << 15), 0);
            assert!(!device.started);
        }
    }

    #[test]
    fn halt_timeout_does_not_read_mailboxes_but_halted_boot_does() {
        for halts in [false, true] {
            let mut device = Device::new();
            device.halts = halts;
            device.mailbox_read_fails = true;
            assert_eq!(
                scrub(&mut device, &blob(0x100)),
                Err(if halts {
                    Error::Register(NvStatus::NOT_SUPPORTED)
                } else {
                    Error::Timeout
                })
            );
            assert_eq!(device.pmc & (1 << 15), 0);
        }
    }

    #[test]
    fn falcon_local_cleanup_error_still_stops_nvdec_via_pmc() {
        let mut device = Device::new();
        device.halts = false;
        device.fail_cleanup = true;
        let mut recovery = Recovery::default();
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Err(Error::Timeout)
        );
        assert_eq!(recovery.pending_engine(), None);
        assert!(!device.started);
        assert_eq!(device.pmc & (1 << 15), 0);
    }

    #[test]
    fn failed_cleanup_is_retained_even_when_vpr_becomes_clear() {
        let mut device = Device::new();
        device.halts = false;
        device.fail_pmc_cleanup = true;
        let mut recovery = Recovery::default();
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Err(Error::Timeout)
        );
        let pending = Some(Engine {
            base: NVDEC,
            reset: 1 << 15,
        });
        assert_eq!(recovery.pending_engine(), pending);
        device.locked = false;
        assert_eq!(scrub_required(&mut device), Ok(false));
        assert_eq!(
            recovery.recover(&mut device),
            Err(Error::Register(NvStatus::NOT_SUPPORTED))
        );
        assert_eq!(recovery.pending_engine(), pending);
        device.fail_pmc_cleanup = false;
        assert_eq!(recovery.recover(&mut device), Ok(()));
        assert_eq!(recovery.pending_engine(), None);
        assert!(!device.started);
        assert_eq!(device.pmc & (1 << 15), 0);
    }

    #[test]
    fn scrub_skips_boot_when_vpr_is_already_clear() {
        let mut device = Device::new();
        device.locked = false;
        let mut recovery = Recovery::default();
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Ok(())
        );
        assert_eq!(device.writes, [(VPR_INFO, 2)]);
        assert_eq!(device.enables, 0);
        assert_eq!(recovery.pending_engine(), None);

        // Error order before the recheck is preserved.
        assert_eq!(
            super::scrub(&mut device, &[0u8; 64], &mut recovery),
            Err(Error::Image)
        );
        device.top[5] = 0x0020_0012;
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Err(Error::NoEngine)
        );

        // A pending recovery is still completed before skipping the boot.
        let mut device = Device::new();
        device.locked = false;
        device.pmc |= 1 << 15;
        let mut recovery = Recovery::from_pending(Some(Engine {
            base: NVDEC,
            reset: 1 << 15,
        }));
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Ok(())
        );
        assert_eq!(recovery.pending_engine(), None);
        assert_eq!(device.pmc & (1 << 15), 0);
        assert_eq!(device.enables, 0);
    }

    #[test]
    fn still_locked_after_halt_keeps_the_reset_obligation() {
        let mut device = Device::new();
        device.releases = false;
        let mut recovery = Recovery::default();
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Err(Error::StillLocked)
        );
        // The Falcon halted but VPR stayed locked: the engine stays owned so the
        // caller stores a pending stop that a later open or the removal retry resets.
        let pending = Some(Engine {
            base: NVDEC,
            reset: 1 << 15,
        });
        assert_eq!(recovery.pending_engine(), pending);
        assert!(
            device.locked,
            "VPR is still locked after the scrubber halted"
        );
    }

    #[test]
    fn cleanup_requires_the_reset_bit_to_read_back_clear() {
        let mut device = Device::new();
        device.ignore_reset = true;
        let mut recovery = Recovery::default();
        assert_eq!(
            super::scrub(&mut device, &blob(0x100), &mut recovery),
            Err(Error::Timeout)
        );
        assert!(recovery.pending_engine().is_some());
        device.ignore_reset = false;
        assert_eq!(recovery.recover(&mut device), Ok(()));
        assert_eq!(recovery.pending_engine(), None);
    }
}
