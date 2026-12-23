// SPDX-License-Identifier: MIT
//! Static index for the global fallback control lookup. Class-specific lookup
//! still takes precedence. Derive the index from the actual METHODS array.
use super::control_table::{ControlMethod, METHODS};

const N: usize = METHODS.len();
// Keep at most 2/3 load. Zero is empty; each occupied slot is a method index + 1.
const SLOTS: usize = (N + N / 2 + 1).next_power_of_two();
const MASK: usize = SLOTS - 1;

const fn bucket(cmd: u32) -> usize {
    // Mix the command's class and method bits before reducing to a bucket.
    let x = (cmd ^ (cmd >> 16)).wrapping_mul(0x7feb_352d);
    let x = (x ^ (x >> 15)).wrapping_mul(0x846c_a68b);
    ((x ^ (x >> 16)) as usize) & MASK
}

const fn index_by_id() -> [u16; SLOTS] {
    assert!(N <= u16::MAX as usize);
    let mut slots = [0u16; SLOTS];
    let mut i = 0;
    while i < N {
        let id = METHODS[i].id;
        let mut pos = bucket(id);
        loop {
            let entry = slots[pos];
            if entry == 0 {
                slots[pos] = (i + 1) as u16;
                break;
            }
            // Keep the first entry in METHODS order for duplicate IDs.
            if METHODS[entry as usize - 1].id == id {
                break;
            }
            pos = (pos + 1) & MASK;
        }
        i += 1;
    }
    slots
}

static BY_ID: [u16; SLOTS] = index_by_id();

/// Global first-match fallback, with no runtime allocation.
#[inline]
pub(super) fn first_by_id(cmd: u32) -> Option<&'static ControlMethod> {
    // Preserve the cheapest early-hit path of the old linear search.
    // Keep the first eight entries on a predictable, compact loop.
    let mut i = 0;
    while i < N.min(8) {
        let method = &METHODS[i];
        if method.id == cmd {
            return Some(method);
        }
        i += 1;
    }
    let mut pos = bucket(cmd);
    // The immutable table is never full, so an absent key always finds an empty slot.
    loop {
        let entry = BY_ID[pos];
        if entry == 0 {
            return None;
        }
        let method = &METHODS[usize::from(entry) - 1];
        if method.id == cmd {
            return Some(method);
        }
        pos = (pos + 1) & MASK;
    }
}
