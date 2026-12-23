//! BAR2 word and byte access through the PCI adapter, shared by the ACR load, the PMU start and the
//! BAR2 setup of the native bring-up. A failed adapter access is `NvStatus(0xffff)`, as each of them
//! reported it before.

use core::ffi::c_void;
use nv_rs_abi::NvStatus;

unsafe extern "C" {
    fn nv_rs_pci_bar2_read32(pci: *mut c_void, offset: u64, value: *mut u32) -> i32;
    fn nv_rs_pci_bar2_write32(pci: *mut c_void, offset: u64, value: u32) -> i32;
}

/// One 32-bit read at `offset` in BAR2.
pub(crate) fn read32(pci: *mut c_void, offset: u32) -> Result<u32, NvStatus> {
    let mut value = 0;
    match unsafe { nv_rs_pci_bar2_read32(pci, u64::from(offset), &mut value) } {
        0 => Ok(value),
        _ => Err(NvStatus(0xffff)),
    }
}

/// One 32-bit write at `offset` in BAR2.
pub(crate) fn write32(pci: *mut c_void, offset: u32, value: u32) -> Result<(), NvStatus> {
    match unsafe { nv_rs_pci_bar2_write32(pci, u64::from(offset), value) } {
        0 => Ok(()),
        _ => Err(NvStatus(0xffff)),
    }
}

/// Stores `count` bytes from `offset`, byte `i` being `byte(i)`. The original stores bytes (`rep movsb`);
/// framebuffer memory holds the same bytes after whole-word stores, with the bytes outside the range read
/// first.
pub(crate) fn store_bytes(
    pci: *mut c_void,
    offset: u32,
    count: usize,
    mut byte: impl FnMut(usize) -> u8,
) -> Result<(), NvStatus> {
    let mut done = 0;
    while done < count {
        let at = offset + done as u32;
        let lead = (at & 3) as usize;
        let take = (4 - lead).min(count - done);
        let mut word = if take == 4 {
            [0; 4]
        } else {
            read32(pci, at & !3)?.to_le_bytes()
        };
        for index in 0..take {
            word[lead + index] = byte(done + index);
        }
        write32(pci, at & !3, u32::from_le_bytes(word))?;
        done += take;
    }
    Ok(())
}

/// Reads `bytes.len()` bytes from `offset` with whole-word reads.
pub(crate) fn load_bytes(pci: *mut c_void, offset: u32, bytes: &mut [u8]) -> Result<(), NvStatus> {
    let mut done = 0;
    while done < bytes.len() {
        let at = offset + done as u32;
        let lead = (at & 3) as usize;
        let take = (4 - lead).min(bytes.len() - done);
        let word = read32(pci, at & !3)?.to_le_bytes();
        for index in 0..take {
            bytes[done + index] = word[lead + index];
        }
        done += take;
    }
    Ok(())
}
