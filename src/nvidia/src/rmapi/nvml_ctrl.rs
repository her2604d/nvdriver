//! NVML / `nvidia-smi -q` RM control handlers derived from REA of 580.178.04
//! (`nv-kernel.o_binary`) and verified against canonical stock Tesla V100-SXM2-32GB
//! captures.
//!
//! All handlers are `#[inline(never)]` to keep the main `gpu.rs` dispatch frame well
//! below the 1,024-byte kernel stack limit.
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

#[inline(always)]
fn get(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

#[inline(always)]
fn put(buf: &mut [u8], offset: usize, value: u32) {
    let bytes = value.to_le_bytes();
    buf[offset] = bytes[0];
    buf[offset + 1] = bytes[1];
    buf[offset + 2] = bytes[2];
    buf[offset + 3] = bytes[3];
}

#[inline(always)]
fn put16(buf: &mut [u8], offset: usize, value: u16) {
    let bytes = value.to_le_bytes();
    buf[offset] = bytes[0];
    buf[offset + 1] = bytes[1];
}

#[inline(never)]
fn zero_slice(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = core::hint::black_box(0);
    }
}

#[inline(never)]
fn apply_words(buf: &mut [u8], words: &[(usize, u32)]) {
    for &(off, val) in words {
        if off + 4 <= buf.len() {
            put(buf, off, val);
        }
    }
}

/// BAR0 window of the GPU's PROM (`NV_PROM_DATA`, 1 MiB).
const PROM_BASE: u64 = 0x30_0000;
const PROM_BYTES: u32 = 0x10_0000;

/// Reads PROM byte `off` through 32-bit BAR0 reads.
#[inline(always)]
fn prom_u8(rd32: &mut impl FnMut(u64) -> u32, off: u32) -> u8 {
    let w = rd32(PROM_BASE + u64::from(off & !3));
    ((w >> ((off & 3) * 8)) & 0xff) as u8
}

/// Finds the BIT header (`ff b8 "BIT" 00`) in the first 4 KiB of the PROM and returns
/// `(bit_offset, header_bytes, token_bytes, token_count)` when the header is usable.
fn prom_bit_header(rd32: &mut impl FnMut(u64) -> u32) -> Option<(u32, u32, u32, u32)> {
    let mut off = 0u32;
    while off + 12 <= 0x1000 {
        if prom_u8(rd32, off) == 0xff
            && prom_u8(rd32, off + 1) == 0xb8
            && prom_u8(rd32, off + 2) == b'B'
            && prom_u8(rd32, off + 3) == b'I'
            && prom_u8(rd32, off + 4) == b'T'
            && prom_u8(rd32, off + 5) == 0x00
        {
            let hdr_sz = u32::from(prom_u8(rd32, off + 8));
            let tok_sz = u32::from(prom_u8(rd32, off + 9));
            let tok_cnt = u32::from(prom_u8(rd32, off + 10));
            if hdr_sz < 12 || tok_sz < 6 || tok_cnt == 0 || tok_cnt > 64 {
                return None;
            }
            return Some((off, hdr_sz, tok_sz, tok_cnt));
        }
        off += 1;
    }
    None
}

/// Data pointer of the BIT token entry at `p` (16-bit, or 32-bit for 8-byte entries).
fn prom_bit_token_pointer(rd32: &mut impl FnMut(u64) -> u32, p: u32, tok_sz: u32) -> u32 {
    if tok_sz >= 8 {
        u32::from_le_bytes([
            prom_u8(rd32, p + 4),
            prom_u8(rd32, p + 5),
            prom_u8(rd32, p + 6),
            prom_u8(rd32, p + 7),
        ])
    } else {
        u32::from(u16::from_le_bytes([
            prom_u8(rd32, p + 4),
            prom_u8(rd32, p + 5),
        ]))
    }
}

/// Reads `(bios_version, oem_version)` from the GPU's PROM BIT `'B'` (`BIOSDATA`) token
/// at BAR0 `0x30_0000` without allocating a ROM buffer on the stack.
#[inline(never)]
pub fn read_prom_bios_version(mut rd32: impl FnMut(u64) -> u32) -> Option<(u32, u8)> {
    let (bit_off, hdr_sz, tok_sz, tok_cnt) = prom_bit_header(&mut rd32)?;
    let mut i = 0u32;
    while i < tok_cnt {
        let p = bit_off + hdr_sz + i * tok_sz;
        if prom_u8(&mut rd32, p) == 0x42 {
            let dptr = prom_bit_token_pointer(&mut rd32, p, tok_sz);
            if dptr < 0x10000 {
                let bver = u32::from_le_bytes([
                    prom_u8(&mut rd32, dptr),
                    prom_u8(&mut rd32, dptr + 1),
                    prom_u8(&mut rd32, dptr + 2),
                    prom_u8(&mut rd32, dptr + 3),
                ]);
                let oem = prom_u8(&mut rd32, dptr + 4);
                if bver != 0 && bver != 0xffff_ffff {
                    return Some((bver, oem));
                }
            }
        }
        i += 1;
    }
    None
}

/// The VBIOS ECC gate of 580.178.04, read from the PROM BIT `'i'` (`0x69`) tokens: bit 0 of
/// data byte `0x43`, as `Some(bit)`, or `None` where stock leaves the gate unset.
///
/// `_nv037435rm` visits every BIT token (loop counter against the header's token count,
/// continue at `0x261250`) and handles each `'i'` token the same way [D]:
/// - data version above 2: logged and skipped (`0x261a8c` -> `0x262c28`);
/// - data version 2 with a size above `0x43`: `cmp ecx,0x43; jbe` at `0x26321f` falls
///   through, OBJVBIOS+0x2c2 = 1 and OBJVBIOS+0x53c = unpacked slot 43 (`[r11+0xac]`), which
///   is data byte `0x43` under every format with 20 or more trailing bytes;
/// - data version 2 with a size of `0x43` or less, and versions 0/1: OBJVBIOS+0x53c = 0
///   (`0x262e94`), OBJVBIOS+0x2c2 untouched.
///
/// +0x2c2 is written nowhere else in `_nv037435rm`, so it stays set once any `'i'` token set it,
/// while +0x53c follows the last `'i'` token handled. With +0x2c2 set and bit 0 of +0x53c
/// clear, on silicon (GPU+0x90e and GPU+0x4de2 clear), stock:
/// - returns `NV_ERR_NOT_SUPPORTED` from `0x2080012f` (`_nv031075rm+0x8b6`) [D];
/// - does not enable FB/L2 ECC in MemorySystem ECC init (`_nv044618rm`) [D];
/// - does not load the InfoROM `EEN` object, id 0xf (`_nv037353rm`) [D].
///
/// A token whose data does not fit the PROM window is skipped, standing in for a failed
/// unpack (`_nv060179rm` non-zero -> `0x261ba1` -> next token).
///
/// This repeats the BIT walk of `gpu::rom_bit` on purpose: that module parses a ROM image
/// copied into a buffer, while this one reads the PROM through 32-bit BAR0 reads with no
/// stack buffer (kernel frames are capped at 1 KiB), like `read_prom_bios_version`.
#[inline(never)]
pub fn read_prom_vbios_ecc_capable(mut rd32: impl FnMut(u64) -> u32) -> Option<bool> {
    const TOKEN_INFO: u8 = 0x69;
    const ECC_FLAGS_BYTE: u32 = 0x43;
    let (bit_off, hdr_sz, tok_sz, tok_cnt) = prom_bit_header(&mut rd32)?;
    let mut gate_set = false;
    let mut gate_bit = false;
    let mut i = 0u32;
    while i < tok_cnt {
        let p = bit_off + hdr_sz + i * tok_sz;
        i += 1;
        if prom_u8(&mut rd32, p) != TOKEN_INFO {
            continue;
        }
        let version = prom_u8(&mut rd32, p + 1);
        if version > 2 {
            continue;
        }
        let size = u32::from(u16::from_le_bytes([
            prom_u8(&mut rd32, p + 2),
            prom_u8(&mut rd32, p + 3),
        ]));
        let dptr = prom_bit_token_pointer(&mut rd32, p, tok_sz);
        if dptr >= PROM_BYTES || size > PROM_BYTES - dptr {
            continue;
        }
        if version == 2 && size > ECC_FLAGS_BYTE {
            gate_set = true;
            gate_bit = prom_u8(&mut rd32, dptr + ECC_FLAGS_BYTE) & 1 != 0;
        } else {
            gate_bit = false;
        }
    }
    if gate_set {
        Some(gate_bit)
    } else {
        None
    }
}

/// BIT header dimensions whose directory extent and 8-bit checksum are valid.
#[derive(Clone, Copy)]
struct VerifiedBitHeader {
    offset: u32,
    header_size: u32,
    token_size: u32,
    token_count: u32,
}

/// Scans the first 4 KiB for a BIT header with valid sizes, full directory extent
/// inside the PROM window and a wrapping header checksum of zero.
fn prom_bit_header_verified(rd32: &mut impl FnMut(u64) -> u32) -> Option<VerifiedBitHeader> {
    let mut off = 0u32;
    while off + 12 <= 0x1000 {
        if prom_u8(rd32, off) == 0xff
            && prom_u8(rd32, off + 1) == 0xb8
            && prom_u8(rd32, off + 2) == b'B'
            && prom_u8(rd32, off + 3) == b'I'
            && prom_u8(rd32, off + 4) == b'T'
            && prom_u8(rd32, off + 5) == 0x00
        {
            let hdr_sz = u32::from(prom_u8(rd32, off + 8));
            let tok_sz = u32::from(prom_u8(rd32, off + 9));
            let tok_cnt = u32::from(prom_u8(rd32, off + 10));
            if hdr_sz < 12 || tok_sz < 6 || tok_cnt == 0 || tok_cnt > 64 {
                off += 1;
                continue;
            }
            let Some(extent) = off
                .checked_add(hdr_sz)
                .and_then(|v| v.checked_add(tok_sz.checked_mul(tok_cnt)?))
            else {
                off += 1;
                continue;
            };
            if extent > PROM_BYTES {
                off += 1;
                continue;
            }
            let mut sum = 0u8;
            let mut i = 0u32;
            while i < hdr_sz {
                sum = sum.wrapping_add(prom_u8(rd32, off + i));
                i += 1;
            }
            if sum == 0 {
                return Some(VerifiedBitHeader {
                    offset: off,
                    header_size: hdr_sz,
                    token_size: tok_sz,
                    token_count: tok_cnt,
                });
            }
        }
        off += 1;
    }
    None
}

/// Finds the last BIT token matching `(id, version)` whose declared payload fits and
/// carries at least `min_size` bytes, matching the stock reverse directory walk.
fn prom_find_token(
    rd32: &mut impl FnMut(u64) -> u32,
    header: VerifiedBitHeader,
    id: u8,
    version: u8,
    min_size: u32,
) -> Option<(u32, u32)> {
    let dir = header.offset + header.header_size;
    let mut index = header.token_count;
    while index > 0 {
        index -= 1;
        let entry = dir + index * header.token_size;
        if prom_u8(rd32, entry) != id || prom_u8(rd32, entry + 1) != version {
            continue;
        }
        let size = u32::from(prom_u16(rd32, entry + 2));
        if size < min_size {
            continue;
        }
        let ptr = prom_bit_token_pointer(rd32, entry, header.token_size);
        if ptr != 0 && ptr < PROM_BYTES && size <= PROM_BYTES - ptr {
            return Some((ptr, size));
        }
    }
    None
}

/// Per-board P0 / Boost / CUDA_MAX clock ratings (kHz) parsed from the GPU's PROM VBIOS
/// (`BIT 'C'` Clock Domains 3.0/3.5 + `BIT 'P'` P-state 5.0 / Virtual P-state 2.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VbiosP0Clocks {
    pub base_gpc_khz: u32,
    /// Clock for virtual P-state 0x400: the TURBO_BOOST entry (header byte 7).
    pub boost_gpc_khz: u32,
    pub cuda_max_gpc_khz: u32,
    /// P-state Table 5.0 P0 GPCCLK ceiling in kHz (`0` when unavailable).
    pub p0_gpc_max_khz: u32,
    pub p0_mclk_khz: u32,
}

#[inline(always)]
fn prom_u16(rd32: &mut impl FnMut(u64) -> u32, off: u32) -> u16 {
    u16::from_le_bytes([prom_u8(rd32, off), prom_u8(rd32, off + 1)])
}

#[inline(always)]
fn prom_u32(rd32: &mut impl FnMut(u64) -> u32, off: u32) -> u32 {
    u32::from_le_bytes([
        prom_u8(rd32, off),
        prom_u8(rd32, off + 1),
        prom_u8(rd32, off + 2),
        prom_u8(rd32, off + 3),
    ])
}

/// Computes `(image0_end, expansion_delta)` from the PCI ROM `PCIR` chain: BIT pointers
/// past `image0_end` are shifted by the total UEFI/expansion image length.
fn prom_expansion_rom_delta(rd32: &mut impl FnMut(u64) -> u32) -> (u32, u32) {
    let mut off = 0u32;
    let mut image0_end = 0u32;
    let mut expansion_delta = 0u32;
    let mut idx = 0u32;
    while idx < 4 && off + 0x1c <= PROM_BYTES {
        if prom_u8(rd32, off) != 0x55 || prom_u8(rd32, off + 1) != 0xaa {
            break;
        }
        let pcir_off = u32::from(prom_u16(rd32, off + 0x18));
        let Some(pcir) = off.checked_add(pcir_off) else {
            break;
        };
        if pcir + 0x18 > PROM_BYTES {
            break;
        }
        if prom_u8(rd32, pcir) != b'P'
            || prom_u8(rd32, pcir + 1) != b'C'
            || prom_u8(rd32, pcir + 2) != b'I'
            || prom_u8(rd32, pcir + 3) != b'R'
        {
            break;
        }
        let img_len = u32::from(prom_u16(rd32, pcir + 0x10)).saturating_mul(512);
        if img_len == 0 {
            break;
        }
        let code_type = prom_u8(rd32, pcir + 0x14);
        let indicator = prom_u8(rd32, pcir + 0x15);
        if off == 0 {
            image0_end = img_len;
        } else if code_type == 0x03 {
            expansion_delta = expansion_delta.saturating_add(img_len);
        }
        if (indicator & 0x80) != 0 {
            break;
        }
        let Some(next) = off.checked_add(img_len) else {
            break;
        };
        off = next;
        idx += 1;
    }
    (image0_end, expansion_delta)
}

#[inline(always)]
fn adjust_prom_ptr(raw_ptr: u32, image0_end: u32, expansion_delta: u32) -> Option<u32> {
    if raw_ptr == 0 {
        return None;
    }
    let ptr = if image0_end != 0 && raw_ptr >= image0_end {
        raw_ptr.checked_add(expansion_delta)?
    } else {
        raw_ptr
    };
    (ptr < PROM_BYTES).then_some(ptr)
}

/// P0 memory clock (kHz) from the VBIOS P-state Table 4.0 (`0x40`, Maxwell).
#[inline(never)]
fn prom_pstate40_p0_mclk_khz(
    rd32: &mut impl FnMut(u64) -> u32,
    perf_table_raw: u32,
    image0_end: u32,
    expansion_delta: u32,
) -> Option<u32> {
    const MCLK_DOMAIN: u32 = 3;
    const P0: u8 = 0x0f;

    let pptr = adjust_prom_ptr(perf_table_raw, image0_end, expansion_delta)?;
    if pptr.checked_add(6)? > PROM_BYTES || prom_u8(rd32, pptr) != 0x40 {
        return None;
    }
    let header_bytes = u32::from(prom_u8(rd32, pptr + 1));
    let base_bytes = u32::from(prom_u8(rd32, pptr + 2));
    let clock_bytes = u32::from(prom_u8(rd32, pptr + 3));
    let clock_count = u32::from(prom_u8(rd32, pptr + 4));
    let entry_count = u32::from(prom_u8(rd32, pptr + 5));
    if header_bytes < 6 || base_bytes == 0 || clock_bytes < 2 || clock_count <= MCLK_DOMAIN {
        return None;
    }
    let stride = base_bytes.checked_add(clock_bytes.checked_mul(clock_count)?)?;
    let mut entry = pptr.checked_add(header_bytes)?;
    for _ in 0..entry_count {
        if entry.checked_add(stride)? > PROM_BYTES {
            return None;
        }
        if prom_u8(rd32, entry) == P0 {
            let clock = entry + base_bytes + MCLK_DOMAIN * clock_bytes;
            let khz = (u32::from(prom_u16(rd32, clock)) & 0x3fff).saturating_mul(1000);
            return (100_000..=10_000_000).contains(&khz).then_some(khz);
        }
        entry += stride;
    }
    None
}

const VBIOS_GPC_KHZ_RANGE: core::ops::RangeInclusive<u32> = 100_000..=3_500_000;
const VBIOS_MCLK_KHZ_RANGE: core::ops::RangeInclusive<u32> = 100_000..=10_000_000;

struct PromPerfTables {
    clocks_table_raw: u32,
    perf_table_raw: u32,
    vpstate_raw: u32,
    image0_end: u32,
    expansion_delta: u32,
}

#[inline(never)]
fn prom_perf_tables(rd32: &mut impl FnMut(u64) -> u32, perf_min: u32) -> Option<PromPerfTables> {
    let header = prom_bit_header_verified(rd32)?;
    let (image0_end, expansion_delta) = prom_expansion_rom_delta(rd32);
    let clocks_table_raw =
        prom_find_token(rd32, header, 0x43, 2, 12).map_or(0, |(ptr, _)| prom_u32(rd32, ptr + 0x08));
    let perf_table_raw =
        prom_find_token(rd32, header, 0x50, 2, perf_min).map_or(0, |(ptr, _)| prom_u32(rd32, ptr));
    let vpstate_raw = prom_find_token(rd32, header, 0x50, 2, 0x3c)
        .map_or(0, |(ptr, _)| prom_u32(rd32, ptr + 0x38));
    Some(PromPerfTables {
        clocks_table_raw,
        perf_table_raw,
        vpstate_raw,
        image0_end,
        expansion_delta,
    })
}

/// Decodes the Clock Domains 3.0/3.5 header (`BIT 'C'[2]`, `clocksHAL` at `+4`),
/// returning `(cptr, gpc_idx, gpc_div2, mclk_idx)`.
fn prom_clocks_domain_map(
    rd32: &mut impl FnMut(u64) -> u32,
    clocks_table_raw: u32,
    image0_end: u32,
    expansion_delta: u32,
) -> Option<(u32, u32, bool, u32)> {
    let cptr = adjust_prom_ptr(clocks_table_raw, image0_end, expansion_delta)?;
    if cptr + 5 > PROM_BYTES {
        return None;
    }
    let cver = prom_u8(rd32, cptr);
    let chsz = prom_u8(rd32, cptr + 1);
    if !matches!(cver, 0x10 | 0x35) || chsz < 5 {
        return None;
    }
    let clocks_hal = prom_u8(rd32, cptr + 4);
    let (gpc_idx, gpc_div2, mclk_idx) = match clocks_hal {
        0 | 1 => (0u32, true, 3u32),  // GP100/GP102/GP104/GP106
        2 => (0u32, true, 2u32),      // GP102/GP104/GP107/GP108
        3..=9 => (0u32, false, 2u32), // GV100+
        _ => return None,
    };
    Some((cptr, gpc_idx, gpc_div2, mclk_idx))
}

/// Reads per-board `(base_gpc_khz, boost_gpc_khz, cuda_max_gpc_khz, p0_mclk_khz)`
/// from PROM VBIOS tables (`BIT 'C'` Clock Domains 3.0/3.5, `BIT 'P'` P-state 5.0 and
/// Virtual P-state 2.0) through 32-bit BAR0 reads with no stack ROM buffer.
#[inline(never)]
pub fn read_prom_vbios_p0_clocks(mut rd32: impl FnMut(u64) -> u32) -> Option<VbiosP0Clocks> {
    let PromPerfTables {
        clocks_table_raw,
        perf_table_raw,
        vpstate_raw,
        image0_end,
        expansion_delta,
    } = prom_perf_tables(&mut rd32, 4)?;

    if let Some(p0_mclk_khz) =
        prom_pstate40_p0_mclk_khz(&mut rd32, perf_table_raw, image0_end, expansion_delta)
    {
        return Some(VbiosP0Clocks {
            base_gpc_khz: 0,
            boost_gpc_khz: 0,
            cuda_max_gpc_khz: 0,
            p0_gpc_max_khz: 0,
            p0_mclk_khz,
        });
    }

    let (_cptr, gpc_idx, gpc_div2, mclk_idx) =
        prom_clocks_domain_map(&mut rd32, clocks_table_raw, image0_end, expansion_delta)?;
    let gpc_scale = if gpc_div2 { 500u32 } else { 1000u32 };

    let mut p0_gpc_nom = 0u32;
    let mut p0_gpc_max = 0u32;
    let mut p0_mclk_mhz = 0u32;
    if let Some(pptr) = adjust_prom_ptr(perf_table_raw, image0_end, expansion_delta) {
        if pptr < PROM_BYTES && prom_u8(&mut rd32, pptr) == 0x40 {
            return None;
        }
        if pptr + 10 <= PROM_BYTES && prom_u8(&mut rd32, pptr) == 0x50 {
            let phsz = u32::from(prom_u8(&mut rd32, pptr + 1));
            let bsz = u32::from(prom_u8(&mut rd32, pptr + 2));
            let bcnt = u32::from(prom_u8(&mut rd32, pptr + 3));
            let csz = u32::from(prom_u8(&mut rd32, pptr + 4));
            let ccnt = u32::from(prom_u8(&mut rd32, pptr + 5));
            let entry_stride = bsz.saturating_add(csz.saturating_mul(ccnt));
            if phsz >= 10
                && bsz >= 2
                && bcnt <= 16
                && csz >= 6
                && ccnt <= 32
                && gpc_idx < ccnt
                && mclk_idx < ccnt
            {
                let mut pi = 0u32;
                while pi < bcnt {
                    let eo = pptr
                        .saturating_add(phsz)
                        .saturating_add(pi.saturating_mul(entry_stride));
                    if eo.saturating_add(entry_stride) > PROM_BYTES {
                        break;
                    }
                    if prom_u8(&mut rd32, eo) == 0x0f {
                        let gpc_off = eo + bsz + gpc_idx * csz;
                        let gpc_w0 = u32::from(prom_u16(&mut rd32, gpc_off)) & 0x3fff;
                        let gpc_d1 = prom_u32(&mut rd32, gpc_off + 2);
                        p0_gpc_nom = gpc_w0;
                        p0_gpc_max = (gpc_d1 >> 14) & 0x3fff;

                        let mclk_off = eo + bsz + mclk_idx * csz;
                        let mclk_w0 = u32::from(prom_u16(&mut rd32, mclk_off)) & 0x3fff;
                        let mclk_d1 = prom_u32(&mut rd32, mclk_off + 2);
                        p0_mclk_mhz = mclk_w0.max((mclk_d1 >> 14) & 0x3fff);
                        break;
                    }
                    pi += 1;
                }
            }
        }
    }

    let mut vp_base_gpc = 0u32;
    let mut vp_boost_gpc = 0u32;
    let mut vp_cuda_gpc = 0u32;
    let mut vp_mclk_mhz = 0u32;
    if let Some(vptr) = adjust_prom_ptr(vpstate_raw, image0_end, expansion_delta) {
        if vptr + 11 <= PROM_BYTES {
            let vver = prom_u8(&mut rd32, vptr);
            let vhsz = u32::from(prom_u8(&mut rd32, vptr + 1));
            let vbsz = u32::from(prom_u8(&mut rd32, vptr + 2));
            let vbcnt = u32::from(prom_u8(&mut rd32, vptr + 3));
            let vcsz = u32::from(prom_u8(&mut rd32, vptr + 4));
            let vccnt = u32::from(prom_u8(&mut rd32, vptr + 5));
            let vstride = vbsz.saturating_add(vcsz.saturating_mul(vccnt));
            if matches!(vver, 0x20 | 0x21)
                && vhsz >= 11
                && vptr.saturating_add(vhsz) <= PROM_BYTES
                && vbsz >= 1
                && vcsz >= 4
                && vbcnt <= 32
                && vccnt <= 32
            {
                let rated_idx = prom_u8(&mut rd32, vptr + 6);
                let turbo_idx = prom_u8(&mut rd32, vptr + 7);
                let boost_idx = prom_u8(&mut rd32, vptr + 8);
                let cuda_idx = if vhsz >= 12 {
                    prom_u8(&mut rd32, vptr + 11)
                } else {
                    0xff
                };
                let pascal_vpstate = vver == 0x20 && gpc_div2;
                let mut read_vp_clk = |idx: u8, clk_idx: u32| -> u32 {
                    let idx_u32 = u32::from(idx);
                    if idx_u32 >= vbcnt || clk_idx >= vccnt {
                        return 0;
                    }
                    let entry = vptr
                        .saturating_add(vhsz)
                        .saturating_add(idx_u32.saturating_mul(vstride));
                    let co = entry
                        .saturating_add(vbsz)
                        .saturating_add(clk_idx.saturating_mul(vcsz));
                    if co.saturating_add(4) > PROM_BYTES
                        || (pascal_vpstate && !(1..=0x0f).contains(&prom_u8(&mut rd32, entry)))
                    {
                        return 0;
                    }
                    prom_u32(&mut rd32, co) & 0x3fff
                };
                let raw_rated = read_vp_clk(rated_idx, gpc_idx);
                let mut raw_turbo = read_vp_clk(turbo_idx, gpc_idx);
                let raw_boost = read_vp_clk(boost_idx, gpc_idx);
                let raw_cuda = read_vp_clk(cuda_idx, gpc_idx);
                if pascal_vpstate
                    && !VBIOS_GPC_KHZ_RANGE.contains(&raw_turbo.saturating_mul(gpc_scale))
                {
                    raw_turbo = 0;
                }

                vp_base_gpc = if raw_rated != 0 { raw_rated } else { raw_boost };
                vp_boost_gpc = if raw_turbo != 0 {
                    raw_turbo
                } else if raw_boost != 0 {
                    raw_boost
                } else {
                    raw_cuda
                };
                vp_cuda_gpc = if raw_cuda != 0 {
                    raw_cuda
                } else if raw_turbo != 0 {
                    raw_turbo
                } else {
                    raw_boost
                };
                vp_mclk_mhz = read_vp_clk(rated_idx, mclk_idx);
                if vp_mclk_mhz == 0 {
                    vp_mclk_mhz = read_vp_clk(cuda_idx, mclk_idx);
                }
                if vp_mclk_mhz == 0 {
                    vp_mclk_mhz = read_vp_clk(turbo_idx, mclk_idx);
                }
            }
        }
    }

    let base_gpc_mhz = if vp_base_gpc != 0 {
        vp_base_gpc
    } else if p0_gpc_nom != 0 {
        p0_gpc_nom
    } else {
        p0_gpc_max
    };
    let boost_gpc_mhz = if vp_boost_gpc != 0 {
        vp_boost_gpc
    } else {
        p0_gpc_max
    };
    let cuda_max_gpc_mhz = if vp_cuda_gpc != 0 {
        vp_cuda_gpc
    } else {
        p0_gpc_max
    };
    let mclk_mhz = if p0_mclk_mhz != 0 {
        p0_mclk_mhz
    } else {
        vp_mclk_mhz
    };

    let base_gpc_khz = base_gpc_mhz.saturating_mul(gpc_scale);
    let boost_gpc_khz = boost_gpc_mhz.saturating_mul(gpc_scale).max(base_gpc_khz);
    let cuda_max_gpc_khz = cuda_max_gpc_mhz.saturating_mul(gpc_scale).max(base_gpc_khz);
    let p0_gpc_max_raw = p0_gpc_max.saturating_mul(gpc_scale);
    let p0_gpc_max_khz = if VBIOS_GPC_KHZ_RANGE.contains(&p0_gpc_max_raw) {
        p0_gpc_max_raw
    } else {
        0
    };
    let p0_mclk_khz = mclk_mhz.saturating_mul(1000);

    if !VBIOS_GPC_KHZ_RANGE.contains(&base_gpc_khz)
        || !VBIOS_GPC_KHZ_RANGE.contains(&boost_gpc_khz)
        || !VBIOS_GPC_KHZ_RANGE.contains(&cuda_max_gpc_khz)
        || !VBIOS_MCLK_KHZ_RANGE.contains(&p0_mclk_khz)
    {
        return None;
    }

    Some(VbiosP0Clocks {
        base_gpc_khz,
        boost_gpc_khz,
        cuda_max_gpc_khz,
        p0_gpc_max_khz,
        p0_mclk_khz,
    })
}

/// 0x20800802 `NV2080_CTRL_CMD_BIOS_GET_INFO` (v1 converter, 16-byte top params +
/// `count * 8` nested list of `(index, data)` pairs) using live PROM BIT VBIOS version.
#[inline(never)]
pub fn bios_info_v1_with_version(
    bios_version: u32,
    oem_version: u8,
    params: &[u8],
    nested: &mut [u8],
) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = get(params, 0) as usize;
    let list_ptr = u64::from(get(params, 8)) | (u64::from(get(params, 12)) << 32);
    if list_ptr == 0 || count == 0 || count > 32 || nested.len() < 8 * count {
        return status::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let idx = get(nested, 8 * i);
        let val = match idx {
            0 => bios_version,
            1 => u32::from(oem_version),
            _ => return status::INVALID_ARGUMENT,
        };
        put(nested, 8 * i + 4, val);
    }
    status::OK
}

/// 0x20800802 `NV2080_CTRL_CMD_BIOS_GET_INFO` with default GV100 VBIOS fallback.
#[inline(never)]
pub fn bios_info_v1(params: &[u8], nested: &mut [u8]) -> NvStatus {
    bios_info_v1_with_version(0x8800_4300, 0x03, params, nested)
}

/// 0x2080013f `_nv057831rm` (`NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO`, 136 bytes),
/// populated from live SPI/PROM InfoROM `OBD` when available; returns `NOT_SUPPORTED`
/// when no live OBD object is present instead of fabricating a board serial number.
#[inline(never)]
pub fn gpu_oem_board_info_from_inforom(
    inforom: Option<&crate::gpu::inforom_spi::LiveInfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 136 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    let Some(obd) = inforom.and_then(|ir| ir.obd) else {
        return status::NOT_SUPPORTED;
    };
    put(params, 0x00, obd.build_date);
    if obd.marketing_name[0] != 0 {
        let mut i = 0usize;
        while i < 24 {
            params[0x04 + i] = core::hint::black_box(obd.marketing_name[i]);
            i += 1;
        }
    }
    if obd.serial_number[0] != 0 {
        let mut i = 0usize;
        while i < 16 {
            params[0x1c + i] = core::hint::black_box(obd.serial_number[i]);
            i += 1;
        }
    }
    if obd.part_number[0] != 0 {
        let mut i = 0usize;
        while i < 20 {
            params[0x44 + i] = core::hint::black_box(obd.part_number[i]);
            i += 1;
        }
    }
    status::OK
}

/// 0x2080013f `_nv057831rm` (`NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO`, 136 bytes).
/// Returns `NOT_SUPPORTED` when no live InfoROM OBD object is available instead of
/// fabricating a single-board V100-SXM2 serial number (`0322718017841`).
#[inline(never)]
pub fn gpu_oem_board_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 136 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    status::NOT_SUPPORTED
}

/// 0x208001a4 `_nv057788rm` -> `_nv030456rm` (`NV2080_CTRL_CMD_GPU_GET_ID_INFO` /
/// GPU part number, 16 bytes): `"1DB5-896-A1"`.
#[inline(never)]
pub fn gpu_part_number(device_id: u16, params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0x00, u32::from(device_id));
    put(params, 0x04, 0x0036_3938); // "896\0"
    put(params, 0x08, 0x0000_000a); // major rev A
    put(params, 0x0c, 0x0000_0001); // minor rev 1
    status::OK
}

/// 0x20800156 `_nv057818rm` (`NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION`, 16 bytes),
/// populated from live SPI/PROM InfoROM `IMG` when available.
#[inline(never)]
pub fn gpu_inforom_image_version_from_inforom(
    inforom: Option<&crate::gpu::inforom_spi::LiveInfoRom>,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    if let Some(ir) = inforom {
        let mut ver = [0u8; 16];
        if ir.format_image_version(&mut ver) {
            let mut i = 0usize;
            while i < 16 {
                params[i] = ver[i];
                i += 1;
            }
            return status::OK;
        }
    }
    zero_slice(params);
    status::NOT_SUPPORTED
}

/// 0x20800156 `_nv057818rm` -> `_nv037086rm` (`NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION`,
/// 16 bytes): returns `NOT_SUPPORTED` when no live InfoROM `IMG` object was read.
#[inline(never)]
pub fn gpu_inforom_image_version(params: &mut [u8]) -> NvStatus {
    if params.len() < 16 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    status::NOT_SUPPORTED
}

/// 0x2080014b `_nv057819rm` -> `_nv037095rm` (`NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION`,
/// 5 bytes: `[type0, type1, type2, major, minor]`).
#[inline(never)]
pub fn gpu_inforom_object_version(params: &mut [u8]) -> NvStatus {
    if params.len() < 5 {
        return status::INVALID_PARAM_STRUCT;
    }
    let tag = [params[0], params[1], params[2]];
    let (major, minor) = match &tag {
        b"OBD" => (1, 1),
        b"ECC" => (5, 0),
        b"EEN" => (1, 0),
        b"PBL" => (3, 0),
        _ => return status::OBJECT_NOT_FOUND, // 0x57 (matches stock for PWR/CFG)
    };
    params[3] = major;
    params[4] = minor;
    status::OK
}

/// 0x20800133 (`NV2080_CTRL_CMD_GPU_QUERY_ECC_CONFIGURATION`, 8 bytes).
#[inline(never)]
pub fn gpu_query_ecc_configuration(ecc_enabled: bool, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    let val = u32::from(ecc_enabled);
    put(params, 0, val);
    put(params, 4, val);
    status::OK
}

/// 0x2080b400 (`NV2080_CTRL_CMD_ECC_GET_AGGREGATE_ERROR_COUNTS`, 1440 bytes = 36 × 40-byte
/// `NV2080_CTRL_ECC_COUNTS` entries).
///
/// Unit index mapping verified directly from `libnvidia-ml.so.580.178.04` (`0xd8420` jump table
/// at `0x1be6c0` and `0xd87a0` parser):
/// - unit 0 (`0x000`): `LRF` (`NVML_MEMORY_LOCATION_REGISTER_FILE`)
/// - unit 1 (`0x028`): `CBU` (`NVML_MEMORY_LOCATION_CBU`)
/// - unit 3 (`0x078`): `L1TAG` (`NVML_MEMORY_LOCATION_L1_CACHE`)
/// - unit 4 (`0x0a0`): `SHM` (`NVML_MEMORY_LOCATION_L1_CACHE`)
/// - unit 8 (`0x140`): `LTC` (`NVML_MEMORY_LOCATION_L2_CACHE`)
/// - unit 9 (`0x168`): `DRAM` (`NVML_MEMORY_LOCATION_DEVICE_MEMORY`)
///
/// Each 40-byte `NV2080_CTRL_ECC_COUNTS` record layout (`0xd87ef`, `0xd8843`):
/// - `+0x00`: `flags` (`u32`, bit 0 = `VALID`, bit 1 = `UNIQUE_VALID`)
/// - `+0x08`: `correctedTotalCounts` (`u64`)
/// - `+0x10`: `correctedUniqueCounts` (`u64`)
/// - `+0x18`: `uncorrectedTotalCounts` (`u64`)
/// - `+0x20`: `uncorrectedUniqueCounts` (`u64`)
#[inline(never)]
pub fn ecc_aggregate_error_counts(ecc_enabled: bool, params: &mut [u8]) -> NvStatus {
    ecc_aggregate_error_counts_with_dram(ecc_enabled, 0, 0, params)
}

/// 0x2080b400 with live BAR0 FBPA DRAM SBE/DBE counts at `NV2080_ECC_UNITS_DRAM` (unit 9, `0x168`).
#[inline(never)]
pub fn ecc_aggregate_error_counts_with_dram(
    ecc_enabled: bool,
    dram_sbe: u64,
    dram_dbe: u64,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 1440 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    if ecc_enabled {
        const WORDS: [(usize, u32); 6] = [
            (0x000, 0x3), // unit 0: LRF (Register File): VALID | UNIQUE_VALID
            (0x028, 0x3), // unit 1: CBU: VALID | UNIQUE_VALID
            (0x078, 0x3), // unit 3: L1TAG: VALID | UNIQUE_VALID
            (0x0a0, 0x3), // unit 4: SHM: VALID | UNIQUE_VALID
            (0x140, 0x1), // unit 8: LTC (L2): VALID
            (0x168, 0x1), // unit 9: DRAM (Device Memory): VALID
        ];
        apply_words(params, &WORDS);
        // Unit 9 (DRAM) starts at 9 * 0x28 = 0x168:
        //   +0x08 (0x170) = correctedTotalCounts (SBE)
        //   +0x18 (0x180) = uncorrectedTotalCounts (DBE)
        put(params, 0x170, dram_sbe as u32);
        put(params, 0x174, (dram_sbe >> 32) as u32);
        put(params, 0x180, dram_dbe as u32);
        put(params, 0x184, (dram_dbe >> 32) as u32);
    }
    status::OK
}

/// 0x2080b402 (`NV2080_CTRL_CMD_ECC_GET_DETAILED_ERROR_COUNTS`, 56 bytes).
#[inline(never)]
pub fn ecc_detailed_error_counts(ecc_enabled: bool, params: &mut [u8]) -> NvStatus {
    ecc_detailed_error_counts_with_dram(ecc_enabled, &[0; 16], &[0; 16], params)
}

/// 0x2080b402 with live per-partition BAR0 FBPA DRAM SBE/DBE counts.
///
/// Verified against `libnvidia-ml.so.580.178.04` (`0xd8e1e..0xd8ea7`):
/// - `+0x00`: `unit` (`9` = `NV2080_ECC_UNITS_DRAM`)
/// - `+0x04`: `location` (FBPA partition index `0..16`)
/// - `+0x08`: `sublocation` (subpartition index `0..2`; `per_fbpa_*` already sums both
///   subpartitions, so report it on `sublocation == 0` to prevent 2x double-counting)
/// - `+0x10`: `eccCounts.flags` (`0x1` for DRAM/LTC, `0x3` for SRAM units)
/// - `+0x18`: `eccCounts.correctedTotalCounts` (`u64`, SBE)
/// - `+0x20`: `eccCounts.correctedUniqueCounts` (`u64`)
/// - `+0x28`: `eccCounts.uncorrectedTotalCounts` (`u64`, DBE)
/// - `+0x30`: `eccCounts.uncorrectedUniqueCounts` (`u64`)
#[inline(never)]
pub fn ecc_detailed_error_counts_with_dram(
    ecc_enabled: bool,
    per_fbpa_sbe: &[u16; 16],
    per_fbpa_dbe: &[u16; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 56 {
        return status::INVALID_PARAM_STRUCT;
    }
    let unit = get(params, 0);
    let loc = get(params, 4);
    let subloc = get(params, 8);
    zero_slice(params);
    put(params, 0, unit);
    put(params, 4, loc);
    put(params, 8, subloc);
    if ecc_enabled {
        let flags = if unit == 8 || unit == 9 { 0x1 } else { 0x3 };
        put(params, 0x10, flags);
        if unit == 9 && subloc == 0 && (loc as usize) < per_fbpa_sbe.len() {
            let sbe = u32::from(per_fbpa_sbe[loc as usize]);
            let dbe = u32::from(per_fbpa_dbe[loc as usize]);
            put(params, 0x18, sbe);
            put(params, 0x28, dbe);
        }
    }
    status::OK
}

/// 0xc3e10101 `_nv029277rm` (`NVC3E1_CTRL_CMD_FB_GET_ECC_COUNTS`, 1552 = 0x610 bytes).
/// Exact 580.178.04 layout verified from `libnvidia-ml.so.580.178.04` (`0xd833f..0xd83cf`):
/// zeroes all 1552 bytes, sets header `sliceCount=4`, `subPartitionCount=2`,
/// `partitionCount=16`, and populates DRAM entries at
/// `(5 + partition * 6 + subpartition) * 16` (`{ u64 uncorrected_dbe, u64 corrected_sbe }`).
#[inline(never)]
pub fn fb_ecc_get_errors_with_dram(
    ecc_enabled: bool,
    per_fbpa_sbe: &[u16; 16],
    per_fbpa_dbe: &[u16; 16],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 0x610 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0x00, 4); // sliceCount
    put(params, 0x04, 2); // subPartitionCount
    put(params, 0x08, 16); // partitionCount
    put(params, 0x0c, 0); // flags
    if ecc_enabled {
        let mut part = 0usize;
        while part < 16 {
            let off = (5 + part * 6) * 16;
            if off + 16 <= params.len() {
                // +0x00 = uncorrected (DBE), +0x08 = corrected (SBE).
                put(params, off, u32::from(per_fbpa_dbe[part]));
                put(params, off + 8, u32::from(per_fbpa_sbe[part]));
            }
            part += 1;
        }
    }
    status::OK
}

/// 0x20800513 `_nv058657rm` (`NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2`, 1432 bytes).
#[inline(never)]
pub fn thermal_system_execute_v2(temp_celsius: i32, params: &mut [u8]) -> NvStatus {
    if params.len() < 1432 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = get(params, 20) as usize;
    if count > 32 {
        return status::INVALID_ARGUMENT;
    }
    if get(params, 0) != 1 || get(params, 4) != 0 || get(params, 8) != 0x2c {
        return status::NOT_SUPPORTED;
    }
    let mut ok_count = get(params, 16);
    let temp_c = temp_celsius as u32;
    for i in 0..count {
        let base = 24 + 44 * i;
        put(params, base + 4, 0); // executed = 0
        let opcode = get(params, base + 8);
        let arg = get(params, base + 12);
        match opcode {
            0x100 | 0x500 => {
                put(params, base, 0);
                put(params, base + 4, 1);
                put(params, base + 12, 1); // 1 sensor (GPU)
                ok_count = ok_count.saturating_add(1);
            }
            0x101 | 0x510 if arg == 0 => {
                put(params, base, 0);
                put(params, base + 4, 1);
                put(params, base + 16, 1); // TARGET_GPU
                ok_count = ok_count.saturating_add(1);
            }
            0x540 if arg == 0 => {
                put(params, base, 0);
                put(params, base + 4, 1);
                put(params, base + 16, 0);
                put(params, base + 20, 127);
                ok_count = ok_count.saturating_add(1);
            }
            0x101 | 0x301 if arg == 1 => {
                if temp_celsius > 0 {
                    put(params, base, 0);
                    put(params, base + 4, 1);
                    put(params, base + 16, temp_c);
                    ok_count = ok_count.saturating_add(1);
                } else {
                    put(params, base, status::NOT_SUPPORTED.0);
                }
            }
            0x1500 if arg == 0 => {
                if temp_celsius > 0 {
                    put(params, base, 0);
                    put(params, base + 4, 1);
                    put(params, base + 16, temp_c);
                    ok_count = ok_count.saturating_add(1);
                } else {
                    put(params, base, status::NOT_SUPPORTED.0);
                }
            }
            _ => {}
        }
    }
    put(params, 16, ok_count);
    status::OK
}

/// 0x20808546 `_nv058647rm` -> `_nv016237rm` (`NV2080_CTRL_CMD_THERMAL_GENERIC_CTRL` /
/// thermal event temperature thresholds, 24 bytes).
#[inline(never)]
pub fn thermal_event_temp(params: &mut [u8]) -> NvStatus {
    if params.len() < 24 {
        return status::INVALID_PARAM_STRUCT;
    }
    let event_id = params[0];
    let (temp_fxp, factor_a, factor_b, flags) = match event_id {
        0x0a => (0x5a00, 0x20, 0x100, 0x7), // 90 C
        0x0c => (0x5900, 0x20, 0x100, 0x7), // 89 C
        0x0d => (0x5700, 0x80, 0x100, 0x7), // 87 C (GPU Slowdown Temp)
        0x12 | 0x13 => (0xfff8, 0x100, 0x100, 0x0),
        0x16 => (0x5a00, 0x1, 0x1, 0x7), // 90 C (GPU Shutdown Temp)
        _ => return status::NOT_SUPPORTED,
    };
    put(params, 0x04, temp_fxp);
    put(params, 0x0c, factor_a);
    put(params, 0x10, factor_b);
    params[0x14] = flags;
    status::OK
}

/// 0x2080852a `_nv058653rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_INFO`, 1784 bytes):
/// GPU Max Operating Temp (83 C = 0x5300) and Memory Max Operating Temp (85 C = 0x5500).
#[inline(never)]
pub fn thermal_policy_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 1784 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 28] = [
        (0x00, 0xff),
        (0x04, 0x3),
        (0x08, 0x3),
        (0x10, 0x1ffff),
        (0x14, 0x1000_0001),
        (0x38, 0x4),
        (0x40, 0x5300), // GPU max operating 83 C
        (0x44, 0x5300),
        (0x48, 0x5300),
        (0x50, 0xff),
        (0x54, 0x1),
        (0x60, 0xff),
        (0x64, 0x1),
        (0x70, 0xff),
        (0x74, 0x1),
        (0x88, 0x1388),
        (0xa4, 0x1c04),
        (0xac, 0x5500), // Memory max operating 85 C
        (0xb0, 0x5500),
        (0xb4, 0x5500),
        (0xbc, 0xff),
        (0xc0, 0x1),
        (0xcc, 0xff),
        (0xd0, 0x1),
        (0xdc, 0xff),
        (0xe0, 0x1),
        (0xf4, 0x1388),
        (0x0c, 0x0),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080852c `_nv058652rm` (`NV2080_CTRL_CMD_THERMAL_POLICY_GET_CONTROL`, 1440 bytes).
#[inline(never)]
pub fn thermal_policy_control(params: &mut [u8]) -> NvStatus {
    if params.len() < 1440 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 26] = [
        (0x00, 0xff),
        (0x04, 0x3),
        (0x08, 0x3),
        (0x0c, 0xff00),
        (0x10, 0xff00),
        (0x14, 0xff00),
        (0x18, 0xff00),
        (0x1c, 0xff00),
        (0x20, 0x4),
        (0x24, 0x5300),
        (0x2c, 0xc8),
        (0x5c, 0xffff_0103),
        (0x60, 0x452f8),
        (0x64, 0x5400),
        (0x68, 0x5300),
        (0x6c, 0x5200),
        (0x70, 0x5000),
        (0x78, 0x4),
        (0x7c, 0x5500),
        (0x84, 0x64),
        (0xb4, 0xffff_0103),
        (0xb8, 0x454f8),
        (0xbc, 0x5600),
        (0xc0, 0x5500),
        (0xc4, 0x5400),
        (0xc8, 0x5008),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x20808536 `_nv058643rm` (`NV2080_CTRL_CMD_THERMAL_DEVICE_GET_INFO`, 1812 bytes).
#[inline(never)]
pub fn thermal_device_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 1812 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 25] = [
        (0x000, 0x1),
        (0x004, 0xfa7f),
        (0x014, 0x1),
        (0x018, 0x100),
        (0x04c, 0x2),
        (0x084, 0x2),
        (0x088, 0x100),
        (0x0bc, 0x2),
        (0x0c0, 0x200),
        (0x0f4, 0x2),
        (0x0f8, 0x300),
        (0x12c, 0x2),
        (0x130, 0x400),
        (0x164, 0x2),
        (0x168, 0x500),
        (0x20c, 0x3),
        (0x27c, 0x10),
        (0x2b4, 0x10),
        (0x2b8, 0x100),
        (0x2ec, 0x10),
        (0x2f0, 0x200),
        (0x324, 0x10),
        (0x328, 0x300),
        (0x35c, 0x11),
        (0x008, 0x0),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080853a `_nv058638rm` (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_INFO`, 1456 bytes).
#[inline(never)]
pub fn thermal_channel_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 1456 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    // Expose channels 0 (GPU_AVG), 1 (GPU_MAX), and 28 (0x1c = Memory HBM2).
    const WORDS: [(usize, u32); 26] = [
        (0x000, 0x1),
        (0x004, 0x1000_0003), // channels 0, 1, 28
        (0x024, 0x1cff_0100), // priChIdx: GPU_AVG=0, GPU_MAX=1, BOARD=0xff, MEMORY=28
        (0x028, 0xff),
        // Channel 0 (GPU_AVG)
        (0x030, 0x1),
        (0x034, 0x1),
        (0x038, 0xffff_d800),
        (0x03c, 0x9600),
        (0x040, 0x1),
        (0x044, 0x100),
        (0x050, 0x00c1_0000),
        (0x054, 0x500),
        // Channel 1 (GPU_MAX)
        (0x05c, 0x101),
        (0x060, 0x1),
        (0x064, 0xffff_d800),
        (0x068, 0x9600),
        (0x06c, 0x1),
        (0x070, 0x100),
        (0x07c, 0x1_0000),
        (0x080, 0x600),
        // Channel 28 (0x1c = MEMORY HBM2)
        (0x500, 0x0001_0301),
        (0x504, 0x1),
        (0x50c, 0x7f00),
        (0x514, 0x100),
        (0x520, 0x00c0_0000),
        (0x524, 0xf),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x20808542 `_nv058650rm` (`NV2080_CTRL_CMD_THERMAL_GENERIC_CTRL` / event stats, 504 bytes).
#[inline(never)]
pub fn thermal_event_stats(params: &mut [u8]) -> NvStatus {
    if params.len() < 504 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 0, 0x00cc_3404);
    status::OK
}

/// 0x2080a014 `_nv058406rm` (`NV2080_CTRL_CMD_PERF_GET_PERF_DECREASE_INFO`, 12 bytes).
#[inline(never)]
pub fn perf_get_perf_decrease_info_a014(params: &mut [u8]) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    put(params, 4, 0x4);
    status::OK
}

/// 0x2080853b `_nv058639rm` (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_STATUS`, 1832 bytes).
#[inline(never)]
pub fn thermal_channel_status(temp_celsius: i32, params: &mut [u8]) -> NvStatus {
    if params.len() < 1832 {
        return status::INVALID_PARAM_STRUCT;
    }
    if temp_celsius <= 0 {
        return status::NOT_SUPPORTED;
    }
    let req_mask = get(params, 4);
    zero_slice(params);
    put(params, 0, 0x1);
    put(params, 4, req_mask);
    let temp_fxp = (temp_celsius as u32) << 8;
    for ch in 0..32usize {
        if (req_mask & (1u32 << ch)) != 0 {
            let base = 0x28 + ch * 0x38;
            if base + 8 <= params.len() {
                put(params, base, 0x1); // valid
                put(params, base + 4, temp_fxp);
            }
        }
    }
    status::OK
}

/// 0x2080a080 `_nv058498rm` (`NV2080_CTRL_CMD_PERF_GET_CURRENT_CLOCKS_THROTTLE_REASONS`,
/// 52 bytes): GV100 supported mask with zero active throttle reasons.
#[inline(never)]
pub fn perf_current_clocks_throttle_reasons(params: &mut [u8]) -> NvStatus {
    if params.len() < 52 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 5] = [
        (0x00, 0xff),
        (0x04, 0x3f),
        (0x08, 0x20),
        (0x0c, 0x3f),
        (0x10, 0x3f),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080a081 `_nv058499rm` (`NV2080_CTRL_CMD_PERF_GET_CLOCKS_THROTTLE_REASONS_COUNTERS`,
/// 1872 bytes): GV100 throttle reason counters (all 0 us).
#[inline(never)]
pub fn perf_clocks_throttle_reasons_counters(params: &mut [u8]) -> NvStatus {
    if params.len() < 1872 {
        return status::INVALID_PARAM_STRUCT;
    }
    let req_mask = get(params, 0xc);
    let mask = if req_mask != 0 { req_mask } else { 0x3f };
    zero_slice(params);
    put(params, 0x00, 0xff);
    put(params, 0x04, 0x3f);
    put(params, 0x08, 0x20);
    put(params, 0x0c, mask);
    put(params, 0x10, 0x1000_0000); // non-zero timestamp_lo
    put(params, 0x14, 0x0000_0001); // timestamp_hi
    status::OK
}

/// 0x2080a618 `_nv058593rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`, 8620 bytes):
/// GV100-SXM2-32GB power policy info (Min=150W, Default=300W, Max=300W).
#[inline(never)]
pub fn pmgr_pwr_policy_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 8620 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 59] = [
        (0x0000, 0x130),
        (0x0004, 0x8013),
        (0x0008, 0x8001),
        (0x0010, 0x12),
        (0x0028, 0x00ff_ff04),
        (0x002c, 0x14),
        (0x0030, 0x0014_0014),
        (0x0034, 0x32),
        (0x0038, 0x1),
        (0x0044, 0xffff_04ff),
        (0x0048, 0xffff_ff0f),
        (0x004c, 0xffff_ffff),
        (0x0050, 0xffff_ffff),
        (0x0054, 0x00ff_ffff),
        (0x0058, 0x30),
        (0x005c, 0x10b),
        (0x0060, 0x11170),
        (0x0064, 0x4c_4f28),
        (0x0068, 0x4c_4f28),
        (0x006c, 0xffff_ffff),
        (0x0070, 0xffff_ffff),
        (0x0074, 0xffff_ffff),
        (0x0088, 0x00ff_0000),
        (0x008c, 0x0001_0001),
        (0x0090, 0xffff),
        (0x0130, 0x1),
        (0x013c, 0x30),
        (0x0140, 0x703),
        (0x0144, 0x1),
        (0x0148, 0xf_4628),
        (0x014c, 0xf_4628),
        (0x0150, 0xffff_ffff),
        (0x0154, 0xffff_ffff),
        (0x0158, 0xffff_ffff),
        (0x0164, 0x1_0000),
        (0x0214, 0x1),
        (0x03e8, 0x30),
        (0x03ec, 0x3),
        (0x03f0, 0x249f0), // 150,000 mW (Min Power Limit)
        (0x03f4, 0x493e0), // 300,000 mW (Default Power Limit)
        (0x03f8, 0x493e0), // 300,000 mW (Max Power Limit)
        (0x03fc, 0xffff_ffff),
        (0x0400, 0xffff_ffff),
        (0x0404, 0xffff_ffff),
        (0x04c0, 0x1),
        (0x0db4, 0x30),
        (0x0db8, 0x10b),
        (0x0dbc, 0x1),
        (0x0dc0, 0x4c_4f28),
        (0x0dc4, 0x4c_4f28),
        (0x0dc8, 0xffff_ffff),
        (0x0dcc, 0xffff_ffff),
        (0x0dd0, 0xffff_ffff),
        (0x0de4, 0x00ff_0001),
        (0x0de8, 0x0001_0001),
        (0x0dec, 0xffff),
        (0x0e8c, 0x1),
        (0x1cd8, 0x3),
        (0x217c, 0x7fff_ffff),
    ];
    apply_words(params, &WORDS);
    put(params, 0x1ce0, 0x1000_0000);
    put(params, 0x1d00, 0x100);
    put(params, 0x1d04, 0x1000_0000);
    put(params, 0x215c, 0xff);
    put(params, 0x2164, 0xff);
    put(params, 0x216c, 0xff);
    put(params, 0x2174, 0xff);
    status::OK
}

/// 0x2080a612 `_nv058589rm` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_INFO`, 11680 bytes).
#[inline(never)]
pub fn pmgr_pwr_monitor_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 11680 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 22] = [
        (0x0000, 0x1),
        (0x0008, 0x83),
        (0x000c, 0x1),
        (0x0010, 0xffff_ff00),
        (0x0014, 0x00ff_ffff),
        (0x0018, 0x64),
        (0x001c, 0xf503),
        (0x0028, 0x1000),
        (0x0034, 0x1000),
        (0x0038, 0xfa),
        (0x0158, 0x103),
        (0x0164, 0x1000),
        (0x0170, 0x1000),
        (0x0178, 0x600),
        (0x08c0, 0xf101),
        (0x08cc, 0x1000),
        (0x08d8, 0x1000),
        (0x08e0, 0x6_0500),
        (0x279c, 0x60),
        (0x2890, 0x100),
        (0x2898, 0xffff_f000),
        (0x28c8, 0x1000),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080a613 `_nv058590rm` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS`, 16916 bytes):
/// Reports live V100-SXM2-32GB board power draw in milliwatts.
#[inline(never)]
pub fn pmgr_pwr_monitor_status_with_mw(power_mw: u32, params: &mut [u8]) -> NvStatus {
    if params.len() < 16916 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 26] = [
        (0x000, 0xff),
        (0x004, 0x83),
        (0x008, 0x9a4c), // 39,500 mW totalGpuPowermW
        (0x00c, 0x303),
        (0x010, 0x9a4c),
        (0x014, 0xc8a),
        (0x018, 0xbb_8000),
        (0x01c, 0x3a65),
        (0x024, 0x9a4c),
        (0x028, 0xc8a),
        (0x02c, 0xbb_8000),
        (0x030, 0x3a65),
        (0x038, 0xeade_57e0),
        (0x03c, 0x18eb_7fc7),
        (0x210, 0x303),
        (0x214, 0x8fd6),
        (0x218, 0xbfc8),
        (0x21c, 0xb_71b0),
        (0x220, 0x3604),
        (0x228, 0x8fd6),
        (0x22c, 0xbfc8),
        (0x230, 0xb_71b0),
        (0x234, 0x3604),
        (0xe28, 0x101),
        (0xe2c, 0xa3e),
        (0xe38, 0x455),
    ];
    apply_words(params, &WORDS);
    if power_mw == 0 {
        return status::NOT_SUPPORTED;
    }
    let mw = power_mw.clamp(25_000, 300_000);
    put(params, 0x008, mw);
    put(params, 0x010, mw);
    put(params, 0x024, mw);
    status::OK
}

/// 0x2080a613 with default 39.50 W idle fallback.
#[inline(never)]
pub fn pmgr_pwr_monitor_status(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_monitor_status_with_mw(39_500, params)
}

pub const PMGR_PWR_LIMIT_MIN_MW: u32 = 150_000;
pub const PMGR_PWR_LIMIT_DEFAULT_MW: u32 = 300_000;
pub const PMGR_PWR_LIMIT_MAX_MW: u32 = 300_000;

/// Power policy envelope in milliwatts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PwrLimits {
    pub min_mw: u32,
    pub default_mw: u32,
    pub max_mw: u32,
}

pub const GV100_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: PMGR_PWR_LIMIT_MIN_MW,
    default_mw: PMGR_PWR_LIMIT_DEFAULT_MW,
    max_mw: PMGR_PWR_LIMIT_MAX_MW,
};

/// Xavier nvpmodel default (`MODE_15W`) power budget in mW.
const GV11B_PWR_DEFAULT_MW: u32 = 15_000;

/// Tegra194 Jetson AGX Xavier (`GV11B`) SoC power envelope: bounds come from the
/// `gv11b_dvfs` module envelope, the default is the 15 W nvpmodel mode.
pub const GV11B_PWR_LIMITS: PwrLimits = PwrLimits {
    min_mw: crate::gpu::gv11b_dvfs::GV11B_POWER_MIN_MW,
    default_mw: GV11B_PWR_DEFAULT_MW,
    max_mw: crate::gpu::gv11b_dvfs::GV11B_POWER_MAX_MW,
};

/// `PMC_BOOT_0` architecture / implementation of Tegra194 `GV11B`.
const GV11B_ARCH: u32 = 0x150;
const GV11B_IMPL: u32 = 0xb;

/// True when `[arch, imp, rev]` identifies Tegra194 `GV11B`.
const fn is_gv11b_arch(arch: [u32; 3]) -> bool {
    arch[0] == GV11B_ARCH && arch[1] == GV11B_IMPL
}

/// Returns the power policy envelope for `[arch, imp, rev]`.
pub const fn pwr_limits_for_arch(arch: [u32; 3]) -> PwrLimits {
    if is_gv11b_arch(arch) {
        GV11B_PWR_LIMITS
    } else {
        GV100_PWR_LIMITS
    }
}

/// Architecture-aware `0x2080a618` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_INFO`, 8620 bytes).
#[inline(never)]
pub fn pmgr_pwr_policy_info_for_limits(limits: PwrLimits, params: &mut [u8]) -> NvStatus {
    let st = pmgr_pwr_policy_info(params);
    if st == status::OK {
        put(params, 0x03f0, limits.min_mw);
        put(params, 0x03f4, limits.default_mw);
        put(params, 0x03f8, limits.max_mw);
    }
    st
}

/// Architecture-aware `0x2080e61e` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET`).
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_set_for_limits(
    limits: PwrLimits,
    limit_mw_slot: &mut u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    let policy_idx = params[0];
    let client_idx = params[1];
    if policy_idx > 0x12 {
        return status::NOT_SUPPORTED;
    }
    let req_mw = get(params, 4);
    if req_mw == 0xffff_ffff && client_idx != 0xfe {
        *limit_mw_slot = limits.default_mw;
        return status::OK;
    }
    if !(limits.min_mw..=limits.max_mw).contains(&req_mw) {
        return status::INVALID_ARGUMENT;
    }
    *limit_mw_slot = req_mw;
    status::OK
}

/// 0x2080e61e `_nv058597rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET`,
/// 12 bytes): validates policy index (`<= 0x12`), client index, and `[min, max]` mW bounds
/// (or `0xffff_ffff` reset when `client_idx != 0xfe`) and updates `limit_mw_slot`.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_set(limit_mw_slot: &mut u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_arb_input_set_for_limits(GV100_PWR_LIMITS, limit_mw_slot, params)
}

#[inline(never)]
fn resolved_limit_mw(limit_mw: u32, default_mw: u32) -> u32 {
    if limit_mw == 0 {
        default_mw
    } else {
        limit_mw
    }
}

/// Architecture-aware `0x2080a61d` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET`).
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_get_for_limits(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 12 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 4, resolved_limit_mw(limit_mw, limits.default_mw));
    status::OK
}

/// 0x2080a61d `_nv058596rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET`,
/// 12 bytes): returns the active arbitrated input limit in mW.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_get_mw(limit_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_arb_input_get_for_limits(GV100_PWR_LIMITS, limit_mw, params)
}

/// 0x2080a61d with default 300,000 mW limit.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_arb_input_get(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_arb_input_get_mw(PMGR_PWR_LIMIT_DEFAULT_MW, params)
}

/// Architecture-aware `0x2080a61f` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`).
#[inline(never)]
pub fn pmgr_pwr_policy_limit_get_for_limits(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    put(params, 4, resolved_limit_mw(limit_mw, limits.default_mw));
    status::OK
}

/// 0x2080a61f `_nv058598rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`,
/// 8 bytes): returns the active power policy limit in mW.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_get_mw(limit_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_get_for_limits(GV100_PWR_LIMITS, limit_mw, params)
}

/// 0x2080a61f with default 300,000 mW limit.
#[inline(never)]
pub fn pmgr_pwr_policy_limit_get(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_limit_get_mw(PMGR_PWR_LIMIT_DEFAULT_MW, params)
}

/// Architecture-aware `0x2080a61a` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_CONTROL`).
#[inline(never)]
pub fn pmgr_pwr_policy_control_for_limits(
    limits: PwrLimits,
    limit_mw: u32,
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 4432 {
        return status::INVALID_PARAM_STRUCT;
    }
    let mask = get(params, 0x10);
    zero_slice(params);
    put(params, 0x0c, 0xff);
    put(params, 0x10, if mask != 0 { mask } else { 0x10 });
    put(params, 0x204, 0x3);
    put(
        params,
        0x208,
        resolved_limit_mw(limit_mw, limits.default_mw),
    );
    status::OK
}

/// 0x2080a61a `_nv058592rm` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_GET_CONTROL`, 4432 bytes).
#[inline(never)]
pub fn pmgr_pwr_policy_control_mw(limit_mw: u32, params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_control_for_limits(GV100_PWR_LIMITS, limit_mw, params)
}

/// 0x2080a61a with default 300,000 mW limit.
#[inline(never)]
pub fn pmgr_pwr_policy_control(params: &mut [u8]) -> NvStatus {
    pmgr_pwr_policy_control_mw(PMGR_PWR_LIMIT_DEFAULT_MW, params)
}

/// 0x2080a0a7 `_nv058503rm` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_INFO`, 14988 bytes):
/// GV100-SXM2-32GB P0 clock ranges (Graphics max 1530 MHz, Memory 877 MHz, Video 1372 MHz).
#[inline(never)]
pub fn perf_pstates_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 14988 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 72] = [
        (0x000, 0x4),
        (0x004, 0x8),
        (0x008, 0x30),
        (0x588, 0x3),
        (0x58c, 0x1),
        (0x590, 0x480),
        (0x594, 0x3_ff00),
        (0x598, 0xffff_0000),
        (0x59c, 0x5),
        (0x5a0, 0x2_0f58), // GPCCLK min 135 MHz
        (0x5a4, 0x2_0f58),
        (0x5a8, 0x17_5890), // GPCCLK max 1530 MHz
        (0x5ac, 0x17_5890),
        (0x5b0, 0x8_77f8),
        (0x5b4, 0x8_77f8),
        (0x5b8, 0x6),
        (0x5bc, 0x8_77f8),
        (0x5c0, 0x8_77f8),
        (0x5c4, 0x16_1458),
        (0x5c8, 0x16_1458),
        (0x5cc, 0x8_77f8),
        (0x5d0, 0x8_77f8),
        (0x5d4, 0x5),
        (0x5d8, 0xd_61c8), // MCLK 877 MHz
        (0x5dc, 0xd_61c8),
        (0x5e0, 0xd_61c8),
        (0x5e4, 0xd_61c8),
        (0x5e8, 0xd_61c8),
        (0x5ec, 0xd_61c8),
        (0x5f0, 0x6),
        (0x5f4, 0x8_77f8),
        (0x5f8, 0x8_77f8),
        (0x5fc, 0x15_9f28),
        (0x600, 0x15_9f28),
        (0x604, 0x8_77f8),
        (0x608, 0x8_77f8),
        (0x60c, 0x6),
        (0x610, 0x8_3d60),
        (0x614, 0x8_3d60),
        (0x618, 0x8_3d60),
        (0x61c, 0x8_3d60),
        (0x620, 0x8_3d60),
        (0x624, 0x8_3d60),
        (0x628, 0x6),
        (0x62c, 0x8_77f8),
        (0x630, 0x8_77f8),
        (0x634, 0x14_ef60), // NVDCLK / Video max 1372 MHz
        (0x638, 0x14_ef60),
        (0x63c, 0x8_77f8),
        (0x640, 0x8_77f8),
        (0x644, 0x3),
        (0x648, 0x8_3d60),
        (0x64c, 0x8_3d60),
        (0x650, 0x8_3d60),
        (0x654, 0x8_3d60),
        (0x658, 0x8_3d60),
        (0x65c, 0x8_3d60),
        (0x660, 0x5),
        (0x664, 0xc_5c10),
        (0x668, 0xc_5c10),
        (0x66c, 0xc_5c10),
        (0x670, 0xc_5c10),
        (0x674, 0xc_5c10),
        (0x678, 0xc_5c10),
        (0x67c, 0x3),
        (0x680, 0x3),
        (0x684, 0x3),
        (0x688, 0x3),
        (0x68c, 0x3),
        (0x690, 0x3),
        (0x694, 0x3),
        (0x698, 0x3),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080a0a8 `_nv058504rm` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_STATUS`, 19724 bytes).
#[inline(never)]
pub fn perf_pstates_status(params: &mut [u8]) -> NvStatus {
    if params.len() < 19724 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 67] = [
        (0x000, 0x4),
        (0x004, 0x8),
        (0x008, 0x30),
        (0x744, 0x303),
        (0x74c, 0x5),
        (0x750, 0x2_0f58),
        (0x754, 0x2_0f58),
        (0x758, 0x17_5890), // 1530 MHz
        (0x75c, 0x17_5890),
        (0x760, 0x8_77f8),
        (0x764, 0x8_77f8),
        (0x768, 0x6),
        (0x76c, 0x8_77f8),
        (0x770, 0x8_77f8),
        (0x774, 0x16_1458),
        (0x778, 0x16_1458),
        (0x77c, 0x8_77f8),
        (0x780, 0x8_77f8),
        (0x784, 0x5),
        (0x788, 0xd_61c8), // 877 MHz
        (0x78c, 0xd_61c8),
        (0x790, 0xd_61c8),
        (0x794, 0xd_61c8),
        (0x798, 0xd_61c8),
        (0x79c, 0xd_61c8),
        (0x7a0, 0x6),
        (0x7a4, 0x8_77f8),
        (0x7a8, 0x8_77f8),
        (0x7ac, 0x15_9f28),
        (0x7b0, 0x15_9f28),
        (0x7b4, 0x8_77f8),
        (0x7b8, 0x8_77f8),
        (0x7bc, 0x6),
        (0x7c0, 0x8_3d60),
        (0x7c4, 0x8_3d60),
        (0x7c8, 0x8_3d60),
        (0x7cc, 0x8_3d60),
        (0x7d0, 0x8_3d60),
        (0x7d4, 0x8_3d60),
        (0x7d8, 0x6),
        (0x7dc, 0x8_77f8),
        (0x7e0, 0x8_77f8),
        (0x7e4, 0x14_ef60), // 1372 MHz
        (0x7e8, 0x14_ef60),
        (0x7ec, 0x8_77f8),
        (0x7f0, 0x8_77f8),
        (0x7f4, 0x3),
        (0x7f8, 0x8_3d60),
        (0x800, 0x8_3d60),
        (0x808, 0x8_3d60),
        (0x810, 0x5),
        (0x814, 0xc_5c10),
        (0x818, 0xc_5c10),
        (0x81c, 0xc_5c10),
        (0x820, 0xc_5c10),
        (0x824, 0xc_5c10),
        (0x828, 0xc_5c10),
        (0x82c, 0x3),
        (0x830, 0x3),
        (0x838, 0x3),
        (0x840, 0x3),
        (0x848, 0x3),
        (0x00c, 0x0),
        (0x010, 0x0),
        (0x014, 0x0),
        (0x018, 0x0),
        (0x01c, 0x0),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x20809019 `_nv057530rm` (`NV2080_CTRL_CMD_CLK_CLK_DOMAINS_GET_INFO`, 10800 bytes).
#[inline(never)]
pub fn clk_domains_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 10800 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 67] = [
        (0x000, 0xff),
        (0x004, 0x3ff),
        (0x008, 0x331),
        (0x00c, 0x38_007f),
        (0x010, 0x3c_0037),
        (0x014, 0x38_0037),
        (0x018, 0x85),
        (0x01c, 0x5),
        (0x024, 0x3e8),
        (0x028, 0xffff_0000),
        (0x030, 0x1_0505),
        (0x034, 0x1),
        (0x038, 0x3f),
        (0x03c, 0x1),
        (0x048, 0x1),
        (0x04c, 0x404),
        (0x060, 0x101),
        (0x068, 0x2a),
        (0x180, 0x1_0606),
        (0x184, 0x2),
        (0x18c, 0xffff_ffff),
        (0x190, 0xff00),
        (0x198, 0x1),
        (0x19c, 0x808),
        (0x1b0, 0x202),
        (0x2d0, 0x505),
        (0x2d4, 0x10),
        (0x2dc, 0x4),
        (0x2e0, 0x100),
        (0x2e8, 0x1),
        (0x2ec, 0x303),
        (0x300, 0xff03),
        (0x420, 0x1_0606),
        (0x424, 0x4),
        (0x42c, 0xffff_ffff),
        (0x430, 0xff00),
        (0x438, 0x1),
        (0x43c, 0x909),
        (0x450, 0x404),
        (0x570, 0x606),
        (0x574, 0x8),
        (0x57c, 0xffff_ffff),
        (0x580, 0xff00),
        (0x588, 0x1),
        (0x58c, 0x705),
        (0x5a0, 0xff05),
        (0x5a4, 0x700),
        (0x6c0, 0x1_0606),
        (0x6c4, 0x10_0000),
        (0x6cc, 0xffff_ffff),
        (0x6d0, 0xff00),
        (0x6d8, 0x1),
        (0x6dc, 0xa0a),
        (0x6f0, 0x606),
        (0x810, 0x303),
        (0x814, 0x8_0000),
        (0x81c, 0xffff_ffff),
        (0x820, 0x021c_ff00),
        (0x960, 0x505),
        (0x964, 0x40),
        (0x96c, 0xffff_ffff),
        (0x970, 0xff00),
        (0x978, 0x1),
        (0x97c, 0x200),
        (0x990, 0xff07),
        (0x998, 0x10),
        (0xab0, 0x303),
    ];
    apply_words(params, &WORDS);
    put(params, 0xab4, 0x20_0000);
    put(params, 0xabc, 0xffff_ffff);
    put(params, 0xac0, 0x3_ff00);
    put(params, 0xc00, 0x1_0303);
    put(params, 0xc04, 0x20);
    put(params, 0xc0c, 0xffff_ffff);
    put(params, 0xc10, 0xff00);
    status::OK
}

/// 0x2080a0a4 `_nv058555rm` (`NV2080_CTRL_CMD_PERF_VPSTATES_GET_INFO`, 67396 bytes):
/// GV100-SXM2-32GB VPStates (Applications Clocks 1290/877 MHz, Boost 1530 MHz).
#[inline(never)]
pub fn perf_vpstates_info(params: &mut [u8]) -> NvStatus {
    if params.len() < 67396 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 34] = [
        (0x000, 0x3),
        (0x004, 0x3ff),
        (0x024, 0x30),
        (0x028, 0xa),
        (0x02c, 0xffff_ffff),
        (0x030, 0xffff_ffff),
        (0x034, 0xffff_ffff),
        (0x038, 0x0904_ffff),
        (0x03c, 0x0103_0002),
        (0x040, 0xffff_ffff),
        (0x044, 0xffff_ffff),
        // VPState 0: Rated TDP / Default Applications Clocks (1290 MHz / 877 MHz)
        (0x04c, 0x303),
        (0x050, 0x050a_0000),
        (0x054, 0x050a_050a),
        (0x058, 0x050a),
        (0x060, 0x036d_0000),
        (0x064, 0x036d_036d),
        (0x068, 0x036d),
        // VPState 1: Boost (1530 MHz)
        (0x154, 0x303),
        (0x158, 0x05fa_0000),
        (0x15c, 0x05fa_05fa),
        (0x160, 0x05fa),
        // VPState 2: Rated TDP copy (1290 MHz)
        (0x25c, 0x303),
        (0x260, 0x050a_0000),
        (0x264, 0x050a_050a),
        (0x268, 0x050a),
        // VPState 3: Max Customer Boost (1530 MHz)
        (0x364, 0x303),
        (0x368, 0x05fa_0000),
        (0x36c, 0x05fa_05fa),
        (0x370, 0x05fa),
        // VPState 4..9 markers
        (0x46c, 0x303),
        (0x574, 0x303),
        (0x67c, 0x303),
        (0x784, 0x303),
    ];
    apply_words(params, &WORDS);
    put(params, 0x88c, 0x303);
    put(params, 0x994, 0x303);
    status::OK
}

/// 0x2080a0a6 `_nv058554rm` (`NV2080_CTRL_CMD_PERF_VPSTATES_GET_CONTROL`, 34720 bytes).
#[inline(never)]
pub fn perf_vpstates_control(params: &mut [u8]) -> NvStatus {
    if params.len() < 34720 {
        return status::INVALID_PARAM_STRUCT;
    }
    let default_flag = get(params, 0x24);
    zero_slice(params);
    put(params, 0x00, if default_flag != 0 { 0xff } else { 0x3 });
    put(params, 0x04, 0x3ff);
    put(params, 0x24, default_flag);
    const WORDS: [(usize, u32); 20] = [
        // VPState 0: 1290 MHz / 877 MHz
        (0x028, 0x303),
        (0x02c, 0x050a_0000),
        (0x030, 0x050a),
        (0x034, 0x036d_0000),
        (0x038, 0x036d),
        // VPState 1: 1530 MHz
        (0x0b0, 0x303),
        (0x0b4, 0x05fa_0000),
        (0x0b8, 0x05fa),
        // VPState 2: 1290 MHz
        (0x138, 0x303),
        (0x13c, 0x050a_0000),
        (0x140, 0x050a),
        // VPState 3: 1530 MHz
        (0x1c0, 0x303),
        (0x1c4, 0x05fa_0000),
        (0x1c8, 0x05fa),
        (0x248, 0x303),
        (0x2d0, 0x303),
        (0x358, 0x303),
        (0x3e0, 0x303),
        (0x468, 0x303),
        (0x4f0, 0x303),
    ];
    apply_words(params, &WORDS);
    status::OK
}

/// 0x2080a060 `_nv058420rm` (`NV2080_CTRL_CMD_PERF_GET_PSTATES20_DATA` /
/// boost clock info, 28 bytes).
#[inline(never)]
pub fn perf_pstates20_boost(params: &mut [u8]) -> NvStatus {
    if params.len() < 28 {
        return status::INVALID_PARAM_STRUCT;
    }
    zero_slice(params);
    const WORDS: [(usize, u32); 6] = [
        (0x00, 0x27),
        (0x04, 0x1),
        (0x08, 0x1_0e00),
        (0x0c, 0xa),
        (0x10, 0x38_0037),
        (0x18, 0x11),
    ];
    apply_words(params, &WORDS);
    status::OK
}

fn resolve_p0_clock_khz(clocks: Option<VbiosP0Clocks>) -> (u32, u32, u32, u32) {
    const DEFAULT_MIN_KHZ: u32 = 0x2_0f58; // 135 MHz
    const DEFAULT_MAX_KHZ: u32 = 0x17_5890; // 1530 MHz
    const DEFAULT_NOM_KHZ: u32 = 0x8_77f8; // 555 MHz
    const DEFAULT_MCLK_KHZ: u32 = 0xd_61c8; // 877 MHz

    let Some(c) = clocks else {
        return (
            DEFAULT_MIN_KHZ,
            DEFAULT_MAX_KHZ,
            DEFAULT_NOM_KHZ,
            DEFAULT_MCLK_KHZ,
        );
    };
    let gpc_max_khz = if c.p0_gpc_max_khz != 0 {
        c.p0_gpc_max_khz
            .max(c.boost_gpc_khz)
            .max(c.cuda_max_gpc_khz)
    } else if c.boost_gpc_khz != 0 || c.cuda_max_gpc_khz != 0 {
        c.boost_gpc_khz.max(c.cuda_max_gpc_khz)
    } else {
        DEFAULT_MAX_KHZ
    };
    let gpc_min_khz = DEFAULT_MIN_KHZ.min(gpc_max_khz);
    let gpc_nom_khz = DEFAULT_NOM_KHZ.clamp(gpc_min_khz, gpc_max_khz);
    let mclk_khz = if c.p0_mclk_khz != 0 {
        c.p0_mclk_khz
    } else {
        DEFAULT_MCLK_KHZ
    };
    (gpc_min_khz, gpc_max_khz, gpc_nom_khz, mclk_khz)
}

fn khz_to_mhz_u16(khz: u32, fallback: u16) -> u16 {
    if khz == 0 {
        return fallback;
    }
    u16::try_from(khz / 1000)
        .ok()
        .filter(|&mhz| mhz != 0)
        .unwrap_or(fallback)
}

fn resolve_vpstate_mhz(clocks: Option<VbiosP0Clocks>) -> (u16, u16, u16, u16) {
    let Some(c) = clocks else {
        return (1290, 1530, 1530, 877);
    };
    let (_, gpc_max_khz, _, mclk_khz) = resolve_p0_clock_khz(Some(c));
    let base_khz = if c.base_gpc_khz != 0 {
        c.base_gpc_khz
    } else {
        c.boost_gpc_khz
    };
    let boost_khz = if c.boost_gpc_khz != 0 {
        c.boost_gpc_khz
    } else {
        base_khz
    };
    let base_mhz = khz_to_mhz_u16(base_khz, 1290);
    let boost_mhz = khz_to_mhz_u16(boost_khz, 1530);
    let max_mhz = khz_to_mhz_u16(gpc_max_khz, boost_mhz)
        .max(boost_mhz)
        .max(base_mhz);
    let mclk_mhz = khz_to_mhz_u16(mclk_khz, 877);
    (base_mhz, boost_mhz, max_mhz, mclk_mhz)
}

fn write_pstate_p0_clocks(params: &mut [u8], gpc_base: usize, clocks: VbiosP0Clocks) {
    let (gpc_min_khz, gpc_max_khz, gpc_nom_khz, mclk_khz) = resolve_p0_clock_khz(Some(clocks));
    put(params, gpc_base, gpc_min_khz);
    put(params, gpc_base + 4, gpc_min_khz);
    put(params, gpc_base + 8, gpc_max_khz);
    put(params, gpc_base + 12, gpc_max_khz);
    put(params, gpc_base + 16, gpc_nom_khz);
    put(params, gpc_base + 20, gpc_nom_khz);
    let mclk_base = gpc_base + 0x38;
    for i in 0..6 {
        put(params, mclk_base + i * 4, mclk_khz);
    }
}

fn write_vpstate_clocks(
    params: &mut [u8],
    first_entry: usize,
    entry_stride: usize,
    slot_stride: usize,
    value_count: usize,
    clocks: VbiosP0Clocks,
) {
    let (base_mhz, boost_mhz, max_mhz, mclk_mhz) = resolve_vpstate_mhz(Some(clocks));
    let targets = [
        (0usize, 0usize, base_mhz),
        (0usize, 2usize, mclk_mhz),
        (1usize, 0usize, boost_mhz),
        (2usize, 0usize, base_mhz),
        (3usize, 0usize, max_mhz),
    ];
    for &(entry, slot, mhz) in &targets {
        let base = first_entry + entry * entry_stride + 6 + slot * slot_stride;
        for k in 0..value_count {
            put16(params, base + k * 2, mhz);
        }
    }
}

/// `0x2080a0a7` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_INFO`, 14988 bytes) scaled to parsed
/// PROM VBIOS P0/VPSTATE clocks when available, falling back to `perf_pstates_info`.
#[inline(never)]
pub fn perf_pstates_info_with_clocks(clocks: Option<VbiosP0Clocks>, params: &mut [u8]) -> NvStatus {
    let st = perf_pstates_info(params);
    if st == status::OK {
        if let Some(c) = clocks {
            write_pstate_p0_clocks(params, 0x5a0, c);
        }
    }
    st
}

/// `0x2080a0a8` (`NV2080_CTRL_CMD_PERF_PSTATES_GET_STATUS`, 19724 bytes) scaled to parsed
/// PROM VBIOS P0/VPSTATE clocks when available, falling back to `perf_pstates_status`.
#[inline(never)]
pub fn perf_pstates_status_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    params: &mut [u8],
) -> NvStatus {
    let st = perf_pstates_status(params);
    if st == status::OK {
        if let Some(c) = clocks {
            write_pstate_p0_clocks(params, 0x750, c);
        }
    }
    st
}

/// `0x2080a0a4` (`NV2080_CTRL_CMD_PERF_VPSTATES_GET_INFO`, 67396 bytes) scaled to parsed
/// PROM VBIOS P0/VPSTATE clocks when available, falling back to `perf_vpstates_info`.
#[inline(never)]
pub fn perf_vpstates_info_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    params: &mut [u8],
) -> NvStatus {
    let st = perf_vpstates_info(params);
    if st == status::OK {
        if let Some(c) = clocks {
            write_vpstate_clocks(params, 0x4c, 0x108, 8, 4, c);
        }
    }
    st
}

/// `0x2080a0a6` (`NV2080_CTRL_CMD_PERF_VPSTATES_GET_CONTROL`, 34720 bytes) scaled to parsed
/// PROM VBIOS P0/VPSTATE clocks when available, falling back to `perf_vpstates_control`.
#[inline(never)]
pub fn perf_vpstates_control_with_clocks(
    clocks: Option<VbiosP0Clocks>,
    params: &mut [u8],
) -> NvStatus {
    let st = perf_vpstates_control(params);
    if st == status::OK {
        if let Some(c) = clocks {
            write_vpstate_clocks(params, 0x28, 0x88, 4, 2, c);
        }
    }
    st
}

/// Extracts live GPU temperature in degrees C from a successful
/// `0x2080_0513` (`NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2`) reply.
pub fn parse_thermal_system_execute_v2_temp_c(params: &[u8]) -> Option<u32> {
    if params.len() < 1432 || get(params, 0) != 1 || get(params, 8) != 0x2c {
        return None;
    }
    let count = (get(params, 20) as usize).min(32);
    for i in 0..count {
        let base = 24 + 44 * i;
        if get(params, base) != 0 || get(params, base + 4) == 0 {
            continue;
        }
        let opcode = get(params, base + 8);
        let arg = get(params, base + 12);
        // 0x1500 = NV2080_CTRL_THERMAL_SYSTEM_GET_CURRENT_TEMP_OPCODE (arg 0 = GPU sensor).
        // Do not match 0x101 (GET_INFO_TARGET_TYPE) or 0x301 (GET_INFO_PROVIDER_TYPE).
        if opcode == 0x1500 && arg == 0 {
            let temp = get(params, base + 16);
            if (1..=150).contains(&temp) {
                return Some(temp);
            }
        }
    }
    None
}

/// Extracts `(event_id, temp_c)` from a successful
/// `0x2080_8546` (`NV2080_CTRL_CMD_THERMAL_GENERIC_CTRL` event threshold) reply.
pub fn parse_thermal_event_temp_c(params: &[u8]) -> Option<(u8, u32)> {
    if params.len() < 24 {
        return None;
    }
    let event_id = params[0];
    let temp_c = (get(params, 4) as i32) >> 8;
    if (1..=150).contains(&temp_c) {
        Some((event_id, temp_c as u32))
    } else {
        None
    }
}

/// Extracts `totalGpuPowermW` from a successful
/// `0x2080_a613` (`NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS`) reply.
pub fn parse_pmgr_pwr_monitor_mw(params: &[u8]) -> Option<u32> {
    if params.len() < 16 {
        return None;
    }
    let mw = get(params, 0x008);
    if (100..=1_500_000).contains(&mw) {
        Some(mw)
    } else {
        None
    }
}

/// Extracts the active power policy limit in mW from a successful
/// `0x2080_a61f` (`NV2080_CTRL_CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_OUTPUT_GET`) reply.
pub fn parse_pmgr_pwr_limit_mw(params: &[u8]) -> Option<u32> {
    if params.len() < 8 {
        return None;
    }
    let mw = get(params, 0x004);
    if (1_000..=1_500_000).contains(&mw) {
        Some(mw)
    } else {
        None
    }
}

/// Extracts `(gpc_khz, mclk_khz)` from a successful
/// `0x2080_9004` (`NV2080_CTRL_CMD_CLK_GET_INFO_V2`) reply.
pub fn parse_clk_info_v2_khz(params: &[u8]) -> (Option<u32>, Option<u32>) {
    if params.len() < 8 {
        return (None, None);
    }
    let count = (get(params, 4) as usize).min(31);
    if 8 + count * 48 > params.len() {
        return (None, None);
    }
    let mut gpc = None;
    let mut mclk = None;
    for i in 0..count {
        let base = 8 + i * 48;
        let dom = get(params, base + 4);
        let freq = get(params, base + 8);
        if freq == 0 {
            continue;
        }
        match dom {
            0x0000_0001 => gpc = Some(freq),
            0x0000_0010 => mclk = Some(freq),
            _ => {}
        }
    }
    (gpc, mclk)
}

/// Extracts `(gpu_util_pct, mem_util_pct)` from a successful
/// `0x2080_a097` (`NV2080_CTRL_CMD_PERF_GET_UTILIZATION_V2`) reply.
pub fn parse_perf_util_v2_pct(params: &[u8]) -> (Option<u32>, Option<u32>) {
    if params.len() < 1168 || get(params, 0x48c) == 0 {
        return (None, None);
    }
    let num_domains = (get(params, 0) as usize).min(32);
    let mut gpu = None;
    let mut mem = None;
    for i in 0..num_domains {
        let dom = get(params, 4 + 16 * i);
        let pct = get(params, 8 + 16 * i).min(100);
        match dom {
            0x1 => gpu = Some(pct),
            0x10 => mem = Some(pct),
            _ => {}
        }
    }
    (gpu, mem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_prom_bios_version_parses_bit_biosdata() {
        let mut prom = [0u8; 0x300];
        // BIT header at 0x1b0 (matching live GV100 VBIOS 88.00.80.00.01).
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12; // header_size
        prom[0x1b9] = 6; // token_size
        prom[0x1ba] = 1; // token_entries
                         // Token 0 at 0x1bc: 'B' (0x42), ver=2, size=0x2c, ptr=0x023e
        prom[0x1bc..0x1c2].copy_from_slice(&[0x42, 0x02, 0x2c, 0x00, 0x3e, 0x02]);
        // BIOSDATA at 0x23e: bios_version = 0x8800_8000, oem_version = 0x01
        prom[0x23e..0x242].copy_from_slice(&0x8800_8000u32.to_le_bytes());
        prom[0x242] = 0x01;

        let got = read_prom_bios_version(|addr| {
            let off = (addr - 0x30_0000) as usize;
            if off + 4 <= prom.len() {
                u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
            } else {
                0
            }
        });
        assert_eq!(got, Some((0x8800_8000, 0x01)));

        let mut params = [0u8; 16];
        params[0..4].copy_from_slice(&2u32.to_le_bytes());
        params[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
        let mut nested = [0u8; 16];
        nested[0..4].copy_from_slice(&0u32.to_le_bytes());
        nested[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            bios_info_v1_with_version(0x8800_8000, 0x01, &params, &mut nested),
            status::OK
        );
        assert_eq!(
            u32::from_le_bytes([nested[4], nested[5], nested[6], nested[7]]),
            0x8800_8000
        );
        assert_eq!(
            u32::from_le_bytes([nested[12], nested[13], nested[14], nested[15]]),
            0x01
        );
    }

    /// PROM with a BIT header at 0x1b0 holding one token `(id, version, size, ptr)` whose
    /// data starts at 0x400 with byte 0x43 = `flags`.
    fn prom_with_token(id: u8, version: u8, size: u16, flags: u8) -> [u8; 0x600] {
        let mut prom = [0u8; 0x600];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = 6;
        prom[0x1ba] = 1;
        let s = size.to_le_bytes();
        prom[0x1bc..0x1c2].copy_from_slice(&[id, version, s[0], s[1], 0x00, 0x04]);
        prom[0x400 + 0x43] = flags;
        prom
    }

    fn prom_reader(prom: &[u8]) -> impl FnMut(u64) -> u32 + '_ {
        move |addr| {
            let off = (addr - 0x30_0000) as usize;
            if off + 4 <= prom.len() {
                u32::from_le_bytes([prom[off], prom[off + 1], prom[off + 2], prom[off + 3]])
            } else {
                0
            }
        }
    }

    /// `_nv037435rm`: `'i'` v2 with more than 0x43 data bytes sets the gate from byte 0x43;
    /// anything else leaves it unset.
    #[test]
    fn read_prom_vbios_ecc_capable_follows_bit_info_v2_byte_0x43() {
        let p = prom_with_token(b'i', 2, 0x44, 0xfe);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_token(b'i', 2, 0x8b, 0x01);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_token(b'i', 2, 0x43, 0x00);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        let p = prom_with_token(b'i', 1, 0x8b, 0x00);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        let p = prom_with_token(b'B', 2, 0x8b, 0x00);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        assert_eq!(read_prom_vbios_ecc_capable(|_| 0), None);
    }

    /// PROM with a BIT header at 0x1b0 and `tok_sz`-byte token entries
    /// `(id, version, size, data pointer)`; byte 0x43 of the data at 0x400 is `0x01` and of
    /// the data at 0x500 is `0xfe`.
    fn prom_with_tokens(tok_sz: u8, tokens: &[(u8, u8, u16, u32)]) -> [u8; 0x600] {
        let mut prom = [0u8; 0x600];
        prom[0x1b0..0x1b6].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        prom[0x1b8] = 12;
        prom[0x1b9] = tok_sz;
        prom[0x1ba] = tokens.len() as u8;
        let mut p = 0x1bc;
        for &(id, version, size, ptr) in tokens {
            let s = size.to_le_bytes();
            prom[p..p + 4].copy_from_slice(&[id, version, s[0], s[1]]);
            let ptr = ptr.to_le_bytes();
            let n = if tok_sz >= 8 { 4 } else { 2 };
            prom[p + 4..p + 4 + n].copy_from_slice(&ptr[..n]);
            p += usize::from(tok_sz);
        }
        prom[0x400 + 0x43] = 0x01;
        prom[0x500 + 0x43] = 0xfe;
        prom
    }

    /// 8-byte entries carry 32-bit pointers; an `'i'` token after other tokens is found;
    /// data that does not fit the 1 MiB PROM window is skipped.
    #[test]
    fn read_prom_vbios_ecc_capable_entry_layouts_and_bounds() {
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x500)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_tokens(
            6,
            &[
                (b'B', 2, 0x2c, 0x23e),
                (b'2', 1, 4, 0x300),
                (b'i', 2, 0x8b, 0x500),
            ],
        );
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x10_0000 - 0x43)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x10_0000 - 0x44)]);
        assert_eq!(
            read_prom_vbios_ecc_capable(|a| {
                if a == 0x30_0000 + 0x10_0000 - 4 {
                    0x0100_0000
                } else {
                    prom_reader(&p)(a)
                }
            }),
            Some(true)
        );
        let p = prom_with_tokens(8, &[(b'i', 2, 0x44, 0x10_0000)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
    }

    /// `_nv037435rm` visits every token: +0x2c2 stays set once a v2 `'i'` token above 0x43
    /// bytes set it, +0x53c follows the last `'i'` token handled, version > 2 is skipped.
    #[test]
    fn read_prom_vbios_ecc_capable_follows_every_info_token() {
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x400), (b'i', 2, 0x40, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x400), (b'i', 1, 0x44, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(false));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x500), (b'i', 2, 0x44, 0x400)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x44, 0x400), (b'i', 3, 0x44, 0x500)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), Some(true));
        let p = prom_with_tokens(6, &[(b'i', 2, 0x40, 0x400), (b'i', 3, 0x44, 0x500)]);
        assert_eq!(read_prom_vbios_ecc_capable(prom_reader(&p)), None);
    }

    #[test]
    fn gpu_oem_board_info_from_inforom_populates_live_obd_and_rejects_absent() {
        let mut params = [0xa5u8; 136];
        // Short buffer returns INVALID_PARAM_STRUCT.
        assert_eq!(
            gpu_oem_board_info_from_inforom(None, &mut params[..135]),
            status::INVALID_PARAM_STRUCT
        );
        // No InfoROM / no OBD returns NOT_SUPPORTED and zeroes params.
        assert_eq!(
            gpu_oem_board_info_from_inforom(None, &mut params),
            status::NOT_SUPPORTED
        );
        assert!(params.iter().all(|&b| b == 0));

        let mut ir = crate::gpu::inforom_spi::LiveInfoRom::empty();
        ir.valid = true;
        assert_eq!(
            gpu_oem_board_info_from_inforom(Some(&ir), &mut params),
            status::NOT_SUPPORTED
        );

        let mut obd = crate::gpu::vbios_devinit::InfoRomObd {
            header: crate::gpu::vbios_devinit::InfoRomObjectHeader {
                object_type: *b"OBD",
                version: 1,
                subversion: 1,
                size: 128,
                checksum: 0,
            },
            build_date: 0x2018_0615,
            marketing_name: [0; 24],
            serial_number: [0; 16],
            part_number: [0; 20],
        };
        obd.marketing_name[..10].copy_from_slice(b"Tesla V100");
        obd.serial_number[..13].copy_from_slice(b"0322718017841");
        obd.part_number[..15].copy_from_slice(b"699-2G503-0201-");
        ir.obd = Some(obd);

        assert_eq!(
            gpu_oem_board_info_from_inforom(Some(&ir), &mut params),
            status::OK
        );
        assert_eq!(
            u32::from_le_bytes([params[0], params[1], params[2], params[3]]),
            0x2018_0615
        );
        assert_eq!(&params[0x04..0x0e], b"Tesla V100");
        assert_eq!(&params[0x1c..0x29], b"0322718017841");
        assert_eq!(&params[0x44..0x53], b"699-2G503-0201-");
    }

    #[test]
    fn telemetry_parsers_extract_live_gsp_rm_fields() {
        // 0x2080_0513 thermal execute v2
        let mut therm = [0u8; 1432];
        put(&mut therm, 0, 1);
        put(&mut therm, 8, 0x2c);
        put(&mut therm, 20, 1);
        put(&mut therm, 24 + 8, 0x1500);
        put(&mut therm, 24 + 12, 0);
        assert_eq!(thermal_system_execute_v2(50, &mut therm), status::OK);
        assert_eq!(parse_thermal_system_execute_v2_temp_c(&therm), Some(50));

        // 0x101 (GET_INFO_TARGET_TYPE) and 0x301 (GET_INFO_PROVIDER_TYPE) must not be treated as temps.
        for (op, arg, val) in [(0x101u32, 1u32, 2u32), (0x301u32, 1u32, 4u32)] {
            let mut q = [0u8; 1432];
            put(&mut q, 0, 1);
            put(&mut q, 8, 0x2c);
            put(&mut q, 20, 1);
            put(&mut q, 24, 0);
            put(&mut q, 24 + 4, 1);
            put(&mut q, 24 + 8, op);
            put(&mut q, 24 + 12, arg);
            put(&mut q, 24 + 16, val);
            assert_eq!(parse_thermal_system_execute_v2_temp_c(&q), None);
        }

        // 0x2080_8546 thermal slowdown (0x0d = 97 C) and shutdown (0x16 = 100 C)
        let mut ev = [0u8; 24];
        ev[0] = 0x0d;
        put(&mut ev, 4, 97u32 << 8);
        assert_eq!(parse_thermal_event_temp_c(&ev), Some((0x0d, 97)));
        ev[0] = 0x16;
        put(&mut ev, 4, 100u32 << 8);
        assert_eq!(parse_thermal_event_temp_c(&ev), Some((0x16, 100)));

        // 0x2080_a613 power monitor (10.05 W = 10050 mW)
        let mut pwr = [0u8; 64];
        put(&mut pwr, 0x008, 10_050);
        assert_eq!(parse_pmgr_pwr_monitor_mw(&pwr), Some(10_050));

        // 0x2080_a61f power policy limit (35.00 W = 35000 mW)
        let mut lim = [0u8; 8];
        put(&mut lim, 4, 35_000);
        assert_eq!(parse_pmgr_pwr_limit_mw(&lim), Some(35_000));

        // 0x2080_9004 clock info v2 (GPC 1057 MHz, MCLK 5500 MHz)
        let mut clk = [0u8; 8 + 2 * 48];
        put(&mut clk, 4, 2);
        put(&mut clk, 8 + 4, 0x0000_0001);
        put(&mut clk, 8 + 8, 1_057_000);
        put(&mut clk, 8 + 48 + 4, 0x0000_0010);
        put(&mut clk, 8 + 48 + 8, 5_500_000);
        assert_eq!(
            parse_clk_info_v2_khz(&clk),
            (Some(1_057_000), Some(5_500_000))
        );

        // 0x2080_a097 utilization v2 (GPU 42%, MEM 17%)
        let mut util = [0u8; 1168];
        put(&mut util, 0, 2);
        put(&mut util, 4, 0x1);
        put(&mut util, 8, 42);
        put(&mut util, 20, 0x10);
        put(&mut util, 24, 17);
        put(&mut util, 0x48c, 1);
        assert_eq!(parse_perf_util_v2_pct(&util), (Some(42), Some(17)));

        // Invalid / short buffers return None.
        assert_eq!(parse_thermal_system_execute_v2_temp_c(&[0u8; 16]), None);
        assert_eq!(parse_thermal_event_temp_c(&[0u8; 8]), None);
        assert_eq!(parse_pmgr_pwr_monitor_mw(&[0u8; 8]), None);
        assert_eq!(parse_pmgr_pwr_limit_mw(&[0u8; 4]), None);
        assert_eq!(parse_clk_info_v2_khz(&[0u8; 4]), (None, None));
        assert_eq!(parse_perf_util_v2_pct(&[0u8; 32]), (None, None));
    }

    #[test]
    fn gv11b_power_limits_enforce_xavier_envelope() {
        let gv11b = pwr_limits_for_arch([0x150, 0xb, 0xa2]);
        assert_eq!(gv11b, GV11B_PWR_LIMITS);
        assert_eq!(pwr_limits_for_arch([0x140, 0, 0xa1]), GV100_PWR_LIMITS);

        let mut info = [0u8; 8620];
        assert_eq!(
            pmgr_pwr_policy_info_for_limits(gv11b, &mut info),
            status::OK
        );
        assert_eq!(get(&info, 0x03f0), 10_000);
        assert_eq!(get(&info, 0x03f4), 15_000);
        assert_eq!(get(&info, 0x03f8), 30_000);

        let mut slot = gv11b.default_mw;
        let mut req = [0u8; 12];
        put(&mut req, 4, 25_000);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::OK
        );
        assert_eq!(slot, 25_000);

        put(&mut req, 4, 5_000);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::INVALID_ARGUMENT
        );
        put(&mut req, 4, 40_000);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::INVALID_ARGUMENT
        );
        assert_eq!(slot, 25_000);

        put(&mut req, 4, 0xffff_ffff);
        assert_eq!(
            pmgr_pwr_policy_limit_arb_input_set_for_limits(gv11b, &mut slot, &mut req),
            status::OK
        );
        assert_eq!(slot, 15_000);
    }

    #[test]
    fn gv11b_power_limits_follow_dvfs_envelope() {
        use crate::gpu::gv11b_dvfs::{
            build_gv11b_hwmon_sample, max_gpcclk_for_power_mw, GV11B_GPCCLK_OPP_KHZ,
        };
        let l = GV11B_PWR_LIMITS;
        assert!(l.min_mw <= l.default_mw && l.default_mw <= l.max_mw);
        // The hwmon power cap and the RM policy envelope must agree at both ends.
        for mw in [l.min_mw, l.default_mw, l.max_mw] {
            let cap_uw = build_gv11b_hwmon_sample(None, None, None, mw).power_cap_uw;
            assert_eq!(cap_uw, u64::from(mw) * 1000);
            assert!(GV11B_GPCCLK_OPP_KHZ.contains(&max_gpcclk_for_power_mw(mw)));
        }
        // Only arch 0x150 / impl 0xb is GV11B; GV100 (0x140) and other impls are not.
        assert!(is_gv11b_arch([0x150, 0xb, 0]));
        assert!(!is_gv11b_arch([0x150, 0x0, 0]));
        assert!(!is_gv11b_arch([0x140, 0xb, 0]));
    }

    fn p106_090_rom() -> [u8; 0x1000] {
        let mut rom = [0u8; 0x1000];
        // BIT header at 0x100: C and P tokens, then undersized decoys later in the directory.
        rom[0x100..0x106].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0x00]);
        rom[0x108] = 12;
        rom[0x109] = 6;
        rom[0x10a] = 4;
        let cksum = rom[0x100..0x10b]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        rom[0x10b] = 0u8.wrapping_sub(cksum);
        // Token 0: 'C' v2 size 12 ptr 0x200.
        rom[0x10c..0x112].copy_from_slice(&[0x43, 2, 12, 0, 0x00, 0x02]);
        // Token 1: 'P' v2 size 0x40 ptr 0x220.
        rom[0x112..0x118].copy_from_slice(&[0x50, 2, 0x40, 0, 0x20, 0x02]);
        // Token 2: undersized 'C' decoy (below the 12-byte Clock Domains minimum).
        rom[0x118..0x11e].copy_from_slice(&[0x43, 2, 11, 0, 0x40, 0x02]);
        // Token 3: undersized 'P' decoy (below the 4-byte P-state minimum).
        rom[0x11e..0x124].copy_from_slice(&[0x50, 2, 3, 0, 0x50, 0x02]);

        // BIT 'C' record at 0x200: clock tables pointer at +0x08 = 0x400.
        rom[0x208..0x20c].copy_from_slice(&0x400u32.to_le_bytes());
        // BIT 'P' record at 0x220: P-state 5.0 at +0x00 = 0x600, VPSTATE 2.0 at +0x38 = 0x800.
        rom[0x220..0x224].copy_from_slice(&0x600u32.to_le_bytes());
        rom[0x258..0x25c].copy_from_slice(&0x800u32.to_le_bytes());

        // Clock Domains 3.0, clocksHAL=1: GPC2CLK at clk[0] (/2), MCLK at clk[3].
        rom[0x400] = 0x10;
        rom[0x401] = 7;
        rom[0x402] = 9;
        rom[0x403] = 10;
        rom[0x404] = 1;

        // P-state Table 5.0: one P0 entry with GPC2CLK 3062 MHz and MCLK 4004 MHz.
        let p5 = 0x600usize;
        rom[p5] = 0x50;
        rom[p5 + 1] = 10;
        rom[p5 + 2] = 3;
        rom[p5 + 3] = 1;
        rom[p5 + 4] = 6;
        rom[p5 + 5] = 10;
        let p0 = p5 + 10;
        rom[p0] = 0x0f;
        let gpc = p0 + 3;
        rom[gpc..gpc + 2].copy_from_slice(&3062u16.to_le_bytes());
        let gpc_d1 = (3062u32 << 14) | 3062;
        rom[gpc + 2..gpc + 6].copy_from_slice(&gpc_d1.to_le_bytes());
        let mclk = p0 + 3 + 3 * 6;
        rom[mclk..mclk + 2].copy_from_slice(&4004u16.to_le_bytes());
        let mclk_d1 = (4004u32 << 14) | 4004;
        rom[mclk + 2..mclk + 6].copy_from_slice(&mclk_d1.to_le_bytes());

        // Virtual P-state 2.0: rated/base, turbo/boost and CUDA_MAX all 3062 MHz GPC2CLK,
        // rated entry carries MCLK 4004 MHz.
        let vp = 0x800usize;
        rom[vp] = 0x20;
        rom[vp + 1] = 18;
        rom[vp + 2] = 1;
        rom[vp + 3] = 2;
        rom[vp + 4] = 4;
        rom[vp + 5] = 10;
        rom[vp + 6] = 0; // RATED_TDP
        rom[vp + 7] = 1; // TURBO_BOOST
        rom[vp + 8] = 0; // BOOST
        rom[vp + 11] = 1; // CUDA_MAX
        let stride = 1 + 4 * 10;
        for (entry, gpc, mclk) in [
            (vp + 18, 3062u32, 4004u32),
            (vp + 18 + stride, 3062u32, 0u32),
        ] {
            rom[entry] = 0x0f;
            rom[entry + 1..entry + 5].copy_from_slice(&gpc.to_le_bytes());
            if mclk != 0 {
                rom[entry + 1 + 4 * 3..entry + 1 + 4 * 3 + 4].copy_from_slice(&mclk.to_le_bytes());
            }
        }
        rom
    }

    #[test]
    fn read_prom_vbios_p0_clocks_parses_p106_090_ratings() {
        let rom = p106_090_rom();
        let read_rom = |rom: &[u8]| {
            read_prom_vbios_p0_clocks(|addr| {
                let off = (addr - PROM_BASE) as usize;
                if off + 4 <= rom.len() {
                    u32::from_le_bytes([rom[off], rom[off + 1], rom[off + 2], rom[off + 3]])
                } else {
                    0xffff_ffff
                }
            })
        };
        assert_eq!(
            read_rom(&rom),
            Some(VbiosP0Clocks {
                base_gpc_khz: 1_531_000,
                boost_gpc_khz: 1_531_000,
                cuda_max_gpc_khz: 1_531_000,
                p0_gpc_max_khz: 1_531_000,
                p0_mclk_khz: 4_004_000,
            })
        );

        // A corrupt BIT header checksum invalidates the whole table.
        let mut bad_cksum = rom;
        bad_cksum[0x10b] ^= 1;
        assert_eq!(read_rom(&bad_cksum), None);

        // An unknown Clock Domains HAL selector is rejected rather than guessed.
        let mut bad_hal = rom;
        bad_hal[0x404] = 0xff;
        assert_eq!(read_rom(&bad_hal), None);

        // An empty / un-POSTed PROM returns None.
        assert_eq!(read_prom_vbios_p0_clocks(|_| 0xffff_ffff), None);
        assert_eq!(read_prom_vbios_p0_clocks(|_| 0), None);
        assert_eq!(read_prom_vbios_p0_clocks(|_| 0xbadf_0000), None);
    }

    #[test]
    fn read_prom_vbios_p0_clocks_rejects_malformed_and_truncated_tables() {
        let rom = p106_090_rom();
        let read_rom = |rom: &[u8]| {
            read_prom_vbios_p0_clocks(|addr| {
                let off = (addr - PROM_BASE) as usize;
                if off + 4 <= rom.len() {
                    u32::from_le_bytes([rom[off], rom[off + 1], rom[off + 2], rom[off + 3]])
                } else {
                    0xffff_ffff
                }
            })
        };

        // No BIT header: a PROM of zeros or 0xff never yields a record.
        assert_eq!(read_rom(&[0u8; 0x1000]), None);
        assert_eq!(read_rom(&[0xffu8; 0x1000]), None);

        // Missing Clock Domains token (`'C'`) leaves the domain map unavailable.
        let mut no_c = rom;
        no_c[0x10c] = b'X';
        assert_eq!(read_rom(&no_c), None);

        // Missing P-state/VP-state token (`'P'`) leaves the P0/mclk tables unavailable.
        let mut no_p = rom;
        no_p[0x112] = b'X';
        assert_eq!(read_rom(&no_p), None);

        // Out-of-window table pointer is rejected, not wrapped or read past the PROM.
        let mut bad_ptr = rom;
        bad_ptr[0x208..0x20c].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        assert_eq!(read_rom(&bad_ptr), None);
        bad_ptr[0x208..0x20c].copy_from_slice(&0x10_0000u32.to_le_bytes());
        assert_eq!(read_rom(&bad_ptr), None);

        // A truncated/unknown virtual P-state version is ignored; the valid P-state 5.0
        // values are still returned.
        let mut bad_vp_ver = rom;
        bad_vp_ver[0x800] = 0xff;
        let got = read_rom(&bad_vp_ver).unwrap();
        assert_eq!(got.base_gpc_khz, 1_531_000);
        assert_eq!(got.boost_gpc_khz, 1_531_000);
        assert_eq!(got.cuda_max_gpc_khz, 1_531_000);
        assert_eq!(got.p0_mclk_khz, 4_004_000);

        // Out-of-window P-state and VP-state pointers are ignored without panicking.
        let mut bad_p_ptr = rom;
        bad_p_ptr[0x220..0x224].copy_from_slice(&0x10_0000u32.to_le_bytes());
        bad_p_ptr[0x258..0x25c].copy_from_slice(&0x10_0000u32.to_le_bytes());
        assert_eq!(read_rom(&bad_p_ptr), None);

        // A P-state 5.0 header that claims a header/entry size running past the PROM
        // is skipped (the virtual table alone still yields the three GPC ratings).
        let mut bad_p5 = rom;
        bad_p5[0x600 + 1] = 0xff;
        let got = read_rom(&bad_p5).unwrap();
        assert_eq!(got.base_gpc_khz, 1_531_000);
        assert_eq!(got.boost_gpc_khz, 1_531_000);
        assert_eq!(got.cuda_max_gpc_khz, 1_531_000);
        assert_eq!(got.p0_gpc_max_khz, 0);
        assert_eq!(got.p0_mclk_khz, 4_004_000);
    }

    #[test]
    fn perf_pstate_and_vpstate_with_clocks_scale_to_vbios_and_keep_gv100_baseline() {
        extern crate std;
        let word =
            |buf: &[u8], off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        let half = |buf: &[u8], off: usize| u16::from_le_bytes([buf[off], buf[off + 1]]);

        // 1. None preserves the four GV100 baseline tables byte-for-byte.
        let mut p_info_base = std::vec![0u8; 14988];
        let mut p_info_none = std::vec![0u8; 14988];
        assert_eq!(perf_pstates_info(&mut p_info_base), status::OK);
        assert_eq!(
            perf_pstates_info_with_clocks(None, &mut p_info_none),
            status::OK
        );
        assert_eq!(p_info_base, p_info_none);

        let mut p_stat_base = std::vec![0u8; 19724];
        let mut p_stat_none = std::vec![0u8; 19724];
        assert_eq!(perf_pstates_status(&mut p_stat_base), status::OK);
        assert_eq!(
            perf_pstates_status_with_clocks(None, &mut p_stat_none),
            status::OK
        );
        assert_eq!(p_stat_base, p_stat_none);

        let mut vp_info_base = std::vec![0u8; 67396];
        let mut vp_info_none = std::vec![0u8; 67396];
        assert_eq!(perf_vpstates_info(&mut vp_info_base), status::OK);
        assert_eq!(
            perf_vpstates_info_with_clocks(None, &mut vp_info_none),
            status::OK
        );
        assert_eq!(vp_info_base, vp_info_none);

        let mut vp_ctrl_base = std::vec![0u8; 34720];
        let mut vp_ctrl_none = std::vec![0u8; 34720];
        assert_eq!(perf_vpstates_control(&mut vp_ctrl_base), status::OK);
        assert_eq!(
            perf_vpstates_control_with_clocks(None, &mut vp_ctrl_none),
            status::OK
        );
        assert_eq!(vp_ctrl_base, vp_ctrl_none);

        // 2. P106-090 VBIOS ratings (1531 MHz GPC, 4004 MHz MCLK) drive every table.
        let p106 = Some(VbiosP0Clocks {
            base_gpc_khz: 1_531_000,
            boost_gpc_khz: 1_531_000,
            cuda_max_gpc_khz: 1_531_000,
            p0_gpc_max_khz: 1_531_000,
            p0_mclk_khz: 4_004_000,
        });
        let mut p_info = std::vec![0u8; 14988];
        let mut p_stat = std::vec![0u8; 19724];
        let mut vp_info = std::vec![0u8; 67396];
        let mut vp_ctrl = std::vec![0u8; 34720];
        assert_eq!(perf_pstates_info_with_clocks(p106, &mut p_info), status::OK);
        assert_eq!(
            perf_pstates_status_with_clocks(p106, &mut p_stat),
            status::OK
        );
        assert_eq!(
            perf_vpstates_info_with_clocks(p106, &mut vp_info),
            status::OK
        );
        assert_eq!(
            perf_vpstates_control_with_clocks(p106, &mut vp_ctrl),
            status::OK
        );
        for (buf, gpc_base) in [(&p_info, 0x5a0usize), (&p_stat, 0x750usize)] {
            assert_eq!(word(buf, gpc_base), 135_000);
            assert_eq!(word(buf, gpc_base + 4), 135_000);
            assert_eq!(word(buf, gpc_base + 8), 1_531_000);
            assert_eq!(word(buf, gpc_base + 12), 1_531_000);
            assert_eq!(word(buf, gpc_base + 16), 555_000);
            assert_eq!(word(buf, gpc_base + 20), 555_000);
            for i in 0..6 {
                assert_eq!(word(buf, gpc_base + 0x38 + i * 4), 4_004_000);
            }
        }
        for k in 0..4 {
            assert_eq!(half(&vp_info, 0x4c + 6 + k * 2), 1531);
            assert_eq!(half(&vp_info, 0x4c + 6 + 16 + k * 2), 4004);
            assert_eq!(half(&vp_info, 0x154 + 6 + k * 2), 1531);
            assert_eq!(half(&vp_info, 0x25c + 6 + k * 2), 1531);
            assert_eq!(half(&vp_info, 0x364 + 6 + k * 2), 1531);
        }
        for k in 0..2 {
            assert_eq!(half(&vp_ctrl, 0x28 + 6 + k * 2), 1531);
            assert_eq!(half(&vp_ctrl, 0x28 + 6 + 8 + k * 2), 4004);
            assert_eq!(half(&vp_ctrl, 0xb0 + 6 + k * 2), 1531);
            assert_eq!(half(&vp_ctrl, 0x138 + 6 + k * 2), 1531);
            assert_eq!(half(&vp_ctrl, 0x1c0 + 6 + k * 2), 1531);
        }

        // 3. Maxwell partial ratings: missing fields fall back to the GV100 baseline.
        let maxwell = Some(VbiosP0Clocks {
            base_gpc_khz: 0,
            boost_gpc_khz: 1_178_000,
            cuda_max_gpc_khz: 0,
            p0_gpc_max_khz: 0,
            p0_mclk_khz: 3_505_000,
        });
        assert_eq!(
            perf_pstates_info_with_clocks(maxwell, &mut p_info),
            status::OK
        );
        assert_eq!(word(&p_info, 0x5a0), 135_000);
        assert_eq!(word(&p_info, 0x5a8), 1_178_000);
        assert_eq!(word(&p_info, 0x5b0), 555_000);
        assert_eq!(word(&p_info, 0x5d8), 3_505_000);
        assert_eq!(
            perf_vpstates_info_with_clocks(maxwell, &mut vp_info),
            status::OK
        );
        assert_eq!(half(&vp_info, 0x4c + 6), 1178);
        assert_eq!(half(&vp_info, 0x4c + 6 + 16), 3505);
        assert_eq!(half(&vp_info, 0x154 + 6), 1178);
        assert_eq!(half(&vp_info, 0x364 + 6), 1178);
    }
}
