//! Original GV100 BIF+0x690=_nv017626 L1SS setup, including selected no-op
//! +0x808=_nv017107. Upstream access is read-only and uses a typed snapshot.
use super::{access::PciAddress, byte, word, LoadInputs, LoadIo, LoadState};
use nv_rs_abi::NvStatus;
pub struct Upstream {
    pub address: PciAddress,
    pub valid: bool,
    pub extended_config_supported: bool,
    pub l1ss_capability: u32,
    pub pcie_capability: u32,
}
impl Upstream {
    pub fn decode_original_layout(gpu: &[u8], platform: &[u8]) -> Result<Self, NvStatus> {
        Ok(Self {
            address: PciAddress {
                domain: word(gpu, 0x2480)?,
                bus: byte(gpu, 0x2484)?,
                slot: byte(gpu, 0x2485)?,
                function: byte(gpu, 0x2486)?,
            },
            valid: byte(gpu, 0x2487)? != 0,
            extended_config_supported: byte(platform, 0x48)? != 0,
            l1ss_capability: word(gpu, 0x24a4)?,
            pcie_capability: word(gpu, 0x2498)?,
        })
    }
}
pub struct L1ssState {
    pub bif_95f: bool,
    pub bif_966: bool,
    pub bif_9c4: u32,
    pub bif_9c8: u32,
    pub bif_9cc: u32,
    pub bif_9d0: u32,
    pub bif_9d8: u16,
    pub bif_9da: u8,
    pub bif_9e6: bool,
    /// Packed original bytes9eb/9ea/9e9/9e8, low through high bit.
    pub capabilities: u8,
}
impl L1ssState {
    pub fn decode_original_layout(bif: &[u8]) -> Result<Self, NvStatus> {
        Ok(Self {
            bif_95f: byte(bif, 0x95f)? != 0,
            bif_966: byte(bif, 0x966)? != 0,
            bif_9c4: word(bif, 0x9c4)?,
            bif_9c8: word(bif, 0x9c8)?,
            bif_9cc: word(bif, 0x9cc)?,
            bif_9d0: word(bif, 0x9d0)?,
            bif_9d8: word(bif, 0x9d8)? as u16,
            bif_9da: byte(bif, 0x9da)?,
            bif_9e6: byte(bif, 0x9e6)? != 0,
            capabilities: u8::from(byte(bif, 0x9eb)? != 0)
                | (u8::from(byte(bif, 0x9ea)? != 0) << 1)
                | (u8::from(byte(bif, 0x9e9)? != 0) << 2)
                | (u8::from(byte(bif, 0x9e8)? != 0) << 3),
        })
    }
}
fn upstream_control<B: LoadIo>(
    io: &mut B,
    p: &Upstream,
    runtime: crate::gpu::RuntimeVariant,
) -> Result<Option<u32>, NvStatus> {
    // Corrected GV100 binder: VF +200 returns1, both PF routes return3.
    // Keep the actual runtime route explicit, never assume a PF predicate.
    if runtime == crate::gpu::RuntimeVariant::Vf
        || !p.valid
        || !p.extended_config_supported
        || p.l1ss_capability == 0
    {
        return Ok(None);
    }
    if p.address.domain > i32::MAX as u32
        || p.address.slot > 31
        || p.address.function > 7
        || p.l1ss_capability & 3 != 0
        || p.l1ss_capability > 0xff0
    {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut control = 0;
    // Original _nv019471 reads all four dwords, not only the control word.
    for index in 0..4 {
        let value = io
            .read_pci_config32(p.address, p.l1ss_capability + index * 4)?
            .ok_or(NvStatus(0x10))?;
        if index == 2 {
            control = value;
        }
    }
    Ok(Some(control))
}
/// Executed unsupported/disabled status is returned inside Ok as in the original
/// parent. Unavailable/error/vanished upstream is an outer failure and must stop.
/// Cached variants remain on checked write failure; enabled9e6 is not published.
pub fn configure<B: LoadIo>(
    io: &mut B,
    p: &LoadInputs,
    s: &mut LoadState,
) -> Result<NvStatus, NvStatus> {
    if p.gpu_4de4 || s.bif_969 {
        return Ok(NvStatus::OK);
    }
    let enabled = !s.l1ss.bif_95f;
    let mut learned = false;
    if p.gpu_2457 {
        if let Some(control) = upstream_control(io, &p.upstream, p.runtime_variant)? {
            s.l1ss.capabilities = (control & 15) as u8;
            learned = s.l1ss.capabilities != 0;
        }
    }
    if !learned {
        if !p.gpu_4de6 || !p.power.gpu_94c || !s.bif_981 {
            return Ok(NvStatus(0xffff));
        }
        s.l1ss.capabilities = (io.read32(0x88260)? & 15) as u8;
        if s.l1ss.capabilities == 0 {
            return Ok(NvStatus(0xffff));
        }
    }
    let state = &mut s.l1ss;
    if state.capabilities & 1 != 0 {
        state.bif_9d0 = 1;
    }
    if state.capabilities & 2 != 0 {
        state.bif_9d0 |= 2;
    }
    if state.bif_966 {
        state.bif_9d0 = (state.bif_9d0 & 0x1c00ffff)
            | ((u32::from(state.bif_9d8) & 0x3ff) << 16)
            | (u32::from(state.bif_9da) << 29);
    } else {
        // +0x808 is an actual return-only callback. Both zeroed local outputs
        // remain zero, selecting the original default timing branch.
        state.bif_9d0 = (state.bif_9d0 & 0x1c00ffff) | 0x40320000;
    }
    let base = state.bif_9d0;
    state.bif_9c4 = base;
    state.bif_9c8 = base;
    state.bif_9cc = base;
    if enabled && state.capabilities & 8 != 0 {
        state.bif_9c4 |= 8;
        state.bif_9cc |= 8;
    }
    if enabled && state.capabilities & 4 != 0 {
        state.bif_9c8 |= 4;
        state.bif_9cc |= 4;
    }
    // Fresh original ECX argument is BASE, not the enabled cached variants.
    io.write32(0x88260, base)?;
    state.bif_9e6 = enabled;
    Ok(if enabled {
        NvStatus::OK
    } else {
        NvStatus(0xffff)
    })
}
