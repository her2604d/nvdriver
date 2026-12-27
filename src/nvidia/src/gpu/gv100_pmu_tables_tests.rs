use super::*;
extern crate std;
use std::vec;
use std::vec::Vec;

/// Builds every group into a buffer laid out like the super-surface.
fn build(vb: &Vbios<'_>) -> Vec<(usize, Vec<u8>)> {
    let mut out = Vec::new();
    for (i, g) in GROUPS.iter().enumerate() {
        let mut buf = vec![0u8; g.region as usize];
        emit(vb, i, &mut |at, byte| buf[at as usize] = byte).expect("group builds");
        out.push((g.surface as usize, buf));
    }
    out
}

/// Bytes that differ from stock on the reference card: none since 3 Dec (all nine
/// groups byte-identical; several fields are [O] constants, see the module).
const UNRESOLVED_BYTES: usize = 0;

/// Needs the reference card's VBIOS and stock super-surface (not in the repo; stock bytes
/// are not redistributed): NV_RS_V100_VBIOS=<vbios.rom> NV_RS_V100_SURF=<surface.bin>,
/// the surface being the super-surface read back after stock's ninth group SET.
/// The legacy image is 0xe400 bytes and the extended image starts at 0x1fc00 there.
#[test]
fn matches_reference_stock_surface_when_fixture_present() {
    let (Ok(rom), Ok(surf)) = (
        std::env::var("NV_RS_V100_VBIOS"),
        std::env::var("NV_RS_V100_SURF"),
    ) else {
        return;
    };
    let rom = std::fs::read(rom).unwrap();
    let surf = std::fs::read(surf).unwrap();
    let bit = (0..rom.len() - 4)
        .find(|&i| &rom[i..i + 4] == b"BIT\0")
        .unwrap() as u32
        - 2;
    let vb = Vbios::new(&rom, bit, 0xe400, 0x1fc00 - 0xe400).expect("BIT 'P' found");
    let mut differ = 0;
    for ((surface, buf), g) in build(&vb).iter().zip(GROUPS.iter()) {
        let d = buf
            .iter()
            .zip(&surf[*surface..*surface + buf.len()])
            .filter(|(a, b)| a != b)
            .count();
        std::println!("class {:02x}: {} bytes differ of {}", g.class, d, buf.len());
        differ += d;
    }
    assert_eq!(differ, UNRESOLVED_BYTES);
}

#[test]
fn refuses_an_empty_image_without_panicking() {
    let rom = [0u8; 64];
    assert!(Vbios::new(&rom, 0, 0, 0).is_none());
}

/// A pseudo-random VBIOS whose BIT 'P' slots (and the DCB I2C device table) point at
/// in-ROM tables with small headers, so the serializers run on junk entries. Bytes lean
/// towards small values so entry types hit the cases the serializers handle.
fn random_rom(seed: u64) -> Vec<u8> {
    const LEN: usize = 0x4000;
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut rom = vec![0u8; LEN];
    for b in rom.iter_mut() {
        let r = next();
        *b = if r & 1 == 0 {
            (r >> 8) as u8 % 8
        } else {
            (r >> 8) as u8
        };
    }
    // BIT header at 0 (12 bytes, 6-byte tokens, one token): 'P' v2, 0x70 bytes at 0x40.
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x70, 0, 0x40, 0]);
    // DCB at 0x20; its I2C device table pointer (+0x12) is the eleventh table below.
    rom[0x36..0x38].copy_from_slice(&0x20u16.to_le_bytes());
    let slots = [0x00, 0x20, 0x28, 0x2c, 0x38, 0x3c, 0x40, 0x44, 0x4c, 0x6c];
    let mut k = 0;
    while k <= slots.len() {
        let at = 0x100 + k * 0x600;
        if k < slots.len() {
            let p = 0x40 + slots[k];
            rom[p..p + 4].copy_from_slice(&(at as u32).to_le_bytes());
        } else {
            rom[0x32..0x34].copy_from_slice(&(at as u16).to_le_bytes());
        }
        // Header: size 6..=9, then sizes and counts that pass the guards most of the time.
        let r = next();
        rom[at + 1] = 6 + (r % 4) as u8;
        let mut j = 2;
        while j < 6 {
            rom[at + j] = (next() % 48) as u8;
            j += 1;
        }
        k += 1;
    }
    rom
}

/// Junk VBIOS tables: every group is refused or written inside its region, never a
/// panic (an overflowing offset or shift panics here, as tests build with overflow
/// checks), and every serializer really writes on some inputs, so the check is live.
#[test]
fn writes_stay_inside_each_region() {
    let mut written = [0usize; GROUPS.len()];
    let mut seed = 1u64;
    while seed <= 4000 {
        let rom = random_rom(seed);
        let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).expect("token found");
        for (i, g) in GROUPS.iter().enumerate() {
            let mut n = 0usize;
            let _ = emit(&vb, i, &mut |at, _| {
                assert!(at < g.region, "class {:02x} wrote {at:#x}", g.class);
                n += 1;
            });
            written[i] += n;
        }
        // The copy-out shape and the SET group come from one reading of the table.
        if let Some((mask, _)) = pwr_device_status_shape(&vb) {
            let mut hdr = [0u8; 12];
            let idx = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
            if emit(&vb, idx, &mut |at, b| {
                if (at as usize) < hdr.len() {
                    hdr[at as usize] = b;
                }
            })
            .is_some()
            {
                assert_eq!(hdr[8..12], mask.to_le_bytes());
            }
        }
        seed += 1;
    }
    for (g, n) in GROUPS.iter().zip(written) {
        assert!(n > 0, "class {:02x} never wrote a byte", g.class);
    }
}

/// Stock's twelve recorded requests (the nine SETs and three PWR_DEVICE copy-outs) have
/// these non-zero bytes and lengths, nothing else. [O]
#[test]
fn requests_match_the_recorded_stock_requests() {
    let stock: [(usize, u8, u8, u8); 10] = [
        (0x434, 0x13, 0x1c, 0),
        (0x124, 0x13, 0x1b, 0),
        (0x1f4, 0x13, 0x19, 0),
        (0x124, 0x13, 0x1a, 0),
        (0x24, 0x18, 0x2a, 0),
        (0x44, 0x18, 0x26, 0),
        (0x404, 0x18, 0x27, 0),
        (0x164, 0x18, 0x28, 0),
        (0x1f4, 0x18, 0x29, 0),
        (0x74, 0x18, 0x28, 1),
    ];
    for (cmd, &(len, unit, class, copy_out)) in stock.iter().enumerate() {
        assert_eq!(request_len(cmd), Some(len), "cmd {cmd}");
        assert!(len <= REQUEST_MAX);
        for i in 0..len {
            let want = match i {
                1 => unit,
                4 => 0x1b,
                0x10 => class,
                0x11 => copy_out,
                _ => 0,
            };
            assert_eq!(request_byte(cmd, i), want, "cmd {cmd} byte {i:#x}");
        }
    }
    assert_eq!(request_len(COPY_OUT_CMD + 1), None);
}

/// Stock's copy-out region on the reference card has exactly nine non-zero bytes. [O]
#[test]
fn copy_out_region_matches_the_recorded_stock_span() {
    let mut nonzero = Vec::new();
    for i in 0..COPY_OUT.region as usize {
        let b = copy_out_byte(0x83, 7, i);
        if b != 0 {
            nonzero.push((i, b));
        }
    }
    assert_eq!(
        nonzero,
        vec![
            (0, 0x01),
            (1, 0xff),
            (2, 0x28),
            (4, 0x08),
            (8, 0x83),
            (0xc10, 0x01),
            (0xc11, 0xff),
            (0xc12, 0xff),
            (0xc14, 0x07),
        ]
    );
}

#[test]
fn status_shape_matches_reference_card_when_fixture_present() {
    let Ok(rom) = std::env::var("NV_RS_V100_VBIOS") else {
        return;
    };
    let rom = std::fs::read(rom).unwrap();
    let bit = (0..rom.len() - 4)
        .find(|&i| &rom[i..i + 4] == b"BIT\0")
        .unwrap() as u32
        - 2;
    let vb = Vbios::new(&rom, bit, 0xe400, 0x1fc00 - 0xe400).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), Some((0x83, 7)));
}

/// A BIT header at 0 with one 'P' v2 token whose data (at 0x40) is `p_size` bytes long.
fn rom_with_p(p_size: u16) -> Vec<u8> {
    let mut rom = vec![0u8; 0x400];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    let [lo, hi] = p_size.to_le_bytes();
    rom[12..18].copy_from_slice(&[0x50, 2, lo, hi, 0x40, 0]);
    rom
}

#[test]
fn table_slots_past_the_declared_p_data_are_absent() {
    let mut rom = rom_with_p(4);
    // Slot 0x3c holds a plausible in-ROM pointer, but the token declares 4 data bytes.
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&0x100u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, 0x400, 0).expect("token found");
    assert_eq!(vb.table(0x3c), None);
    assert_eq!(vb.table(0x00), Some(0));
    let mut rom = rom_with_p(0x40);
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&0x100u32.to_le_bytes());
    let vb = Vbios::new(&rom, 0, 0x400, 0).expect("token found");
    assert_eq!(vb.table(0x3c), Some(0x100));
}

#[test]
fn sparse_type_tables_are_refused() {
    let t = |types: &'static [u8]| move |k: usize| types.get(k).copied();
    assert_eq!(contiguous_count(3, t(&[1, 1, 0])), Some(2));
    assert_eq!(contiguous_count(3, t(&[2, 2, 2])), Some(3));
    assert_eq!(contiguous_count(3, t(&[0, 0, 0])), Some(0));
    assert_eq!(contiguous_count(3, t(&[1, 0, 1])), None);
    assert_eq!(contiguous_count(3, t(&[2, 0, 2])), None);
    assert_eq!(contiguous_count(3, t(&[1, 1])), None, "short table");
}

#[test]
fn pstate_sub_entries_that_spill_into_the_next_record_are_refused() {
    // P slot 0x00 -> pstate table at 0x100: header 6 bytes, base 3, 1 entry, sub 6 bytes.
    let pstate = |sn: u8| {
        let mut rom = rom_with_p(0x80);
        rom[0x40..0x44].copy_from_slice(&0x100u32.to_le_bytes());
        rom[0x100..0x106].copy_from_slice(&[0x10, 6, 3, 1, 6, sn]);
        rom
    };
    let pstate_index = GROUPS.iter().position(|g| g.class == 0x1c).unwrap();
    for (sn, fits) in [(86u8, true), (87, false)] {
        let mut rom = pstate(sn);
        rom.resize(0x2000, 0);
        let vb = Vbios::new(&rom, 0, 0x2000, 0).expect("token found");
        let built = emit(&vb, pstate_index, &mut |_, _| {});
        assert_eq!(built.is_some(), fits, "sn = {sn}");
    }
}

/// PWR_DEVICE slot count = highest device index + 1: 8 for the reference board's mask
/// (0x83), 16 for the #136 PCIe board's (0x83ff), where a fixed 8 faulted the PMU.
#[test]
fn pwr_device_slots_follow_the_highest_device() {
    assert_eq!(pwr_device_slots(0x83), 8);
    assert_eq!(pwr_device_slots(0x83ff), 16);
    assert_eq!(pwr_device_slots(0x1), 1);
    assert_eq!(pwr_device_slots(0x8000_0000), 32);
    assert_eq!(copy_out_byte(0x83ff, 7, 4), 16);
}

/// A PWR_DEVICE table (P slot 0x3c -> 0x100: header 6 bytes, 22-byte entries, 20 entries)
/// with these entry types and, for type 2, these input pairs.
fn rom_with_pwr_devices(types: &[u8], inputs: &[(usize, u8, u8)]) -> Vec<u8> {
    let mut rom = rom_with_p(0x80);
    rom[0x40 + 0x3c..0x40 + 0x40].copy_from_slice(&0x100u32.to_le_bytes());
    rom[0x100..0x106].copy_from_slice(&[0x20, 6, 22, 20, 0, 0]);
    for (i, &ty) in types.iter().enumerate() {
        rom[0x106 + i * 22] = ty;
    }
    for &(i, a, b) in inputs {
        rom[0x106 + i * 22 + 14] = a;
        rom[0x106 + i * 22 + 15] = b;
    }
    rom
}

fn pwr_device_header(rom: &[u8]) -> Option<[u8; 12]> {
    let vb = Vbios::new(rom, 0, rom.len() as u32, 0).expect("token found");
    let index = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    let mut hdr = [0u8; 12];
    emit(&vb, index, &mut |at, b| {
        if (at as usize) < hdr.len() {
            hdr[at as usize] = b;
        }
    })?;
    Some(hdr)
}

#[test]
fn pwr_device_header_count_is_derived_from_the_table() {
    // The reference board's shape: devices 0, 1 (type 1) and 7 (type 2, inputs 5 and 6).
    let reference = rom_with_pwr_devices(&[1, 1, 0, 0, 0, 0, 0, 2], &[(7, 5, 6)]);
    let hdr = pwr_device_header(&reference).expect("reference shape builds");
    assert_eq!(hdr[4], 8);
    assert_eq!(hdr[8..12], 0x83u32.to_le_bytes());
    let vb = Vbios::new(&reference, 0, reference.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), Some((0x83, 7)));

    // One type-2 device, a type-1 device at index 15: the count follows it to 16.
    let mut types = [0u8; 16];
    types[0] = 1;
    types[7] = 2;
    types[15] = 1;
    let wide = rom_with_pwr_devices(&types, &[(7, 5, 6)]);
    let hdr = pwr_device_header(&wide).expect("one type-2 device builds");
    assert_eq!(hdr[4], 16);
    assert_eq!(hdr[8..12], 0x8081u32.to_le_bytes());
}

/// The #136 PCIe board: four type-2 devices sharing inputs 1 and 2. The sub-group layout
/// for that has no stock reference, so both the SET group and the copy-out shape refuse it.
#[test]
fn several_type_2_devices_are_refused() {
    let rom = rom_with_pwr_devices(
        &[2, 2, 1, 1, 1, 1, 2, 2, 1, 1, 0, 0, 0, 0, 0, 1],
        &[(0, 0, 2), (1, 1, 3), (6, 1, 2), (7, 5, 6)],
    );
    assert_eq!(pwr_device_header(&rom), None);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    assert_eq!(pwr_device_status_shape(&vb), None);
}

/// P106-090 P[15] v2.0 shape: 20 entries, 10 nonzero, three type-0x02 summation
/// entries (rails f5/f6/f1) and four type-0x01 sensors (rails ff/fc/01/01).
fn rom_with_gp106_p15() -> Vec<u8> {
    let mut rom = rom_with_pwr_devices(&[0u8; 20], &[]);
    rom.resize(0x800, 0);
    // Default scale u16 at +6..+8 = 0x1000.
    for i in 0..20 {
        rom[0x106 + i * 22 + 6] = 0x00;
        rom[0x106 + i * 22 + 7] = 0x10;
    }
    let entries: [(usize, u8, u8, u8, u8); 7] = [
        (0, 0x02, 0xf5, 0, 1),
        (1, 0x02, 0xf6, 1, 1),
        (3, 0x01, 0xff, 0, 0),
        (4, 0x01, 0xfc, 0, 1),
        (7, 0x02, 0xf1, 5, 6),
        (10, 0x01, 0x01, 5, 0),
        (11, 0x01, 0x01, 6, 0),
    ];
    for &(i, ty, rail, a, b) in &entries {
        let e = 0x106 + i * 22;
        rom[e] = ty;
        rom[e + 1] = rail;
        rom[e + 14] = a;
        rom[e + 15] = b;
    }
    rom[0x106 + 22 + 7] = 0x18; // entry 1 scale 0x1800
    rom[0x106 + 10] = 0x34; // entry 0 descriptor +0x1c
                            // P[15] v2.0 header bytes 4/5: relation row stride 27, count 15. Rows at 0x2be;
                            // active rows 0/1/5/6 give flags 3/4/1/0 and weights +1/+1/-1/+1.
    rom[0x100 + 4] = 27;
    rom[0x100 + 5] = 15;
    let rel = 0x106 + 20 * 22;
    let rows = [
        (0usize, 1u8, 3u8, 0x0000_1000u32),
        (1, 1, 4, 0x0000_1000),
        (2, 0, 6, 0xffff_f000),
        (4, 0, 1, 0xffff_0000),
        (5, 1, 1, 0xffff_f000),
        (6, 1, 0, 0x0000_1000),
        (7, 0, 4, 0),
        (9, 0, 4, 0),
    ];
    for &(i, active, flag, weight) in &rows {
        let r = rel + i * 27;
        rom[r] = active;
        rom[r + 1] = flag;
        rom[r + 2..r + 6].copy_from_slice(&weight.to_le_bytes());
    }
    rom
}

#[test]
fn gp106_p15_shape_and_pwr_device_mapping_match_the_p106_tables() {
    let rom = rom_with_gp106_p15();
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let shape = gp106_pmgr_shape(&vb).expect("P[15] v2.0 shape");
    assert_eq!(shape.mask, 0xc9b);
    assert_eq!(shape.slots, 12);
    assert_eq!(shape.smask, 0x63);
    assert_eq!(shape.top, 7);
    assert_eq!(shape.total_gpu_slot, Some(0));

    // The stock GV100 mapping still refuses a multi-type-2 table.
    let idx = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    assert_eq!(emit(&vb, idx, &mut |_, _| {}), None);

    let mut buf = vec![0u8; GROUPS[idx].region as usize];
    emit_pmgr_gp106(&vb, idx, &mut |at, b| buf[at as usize] = b).expect("GP106 pwr_device");
    assert_eq!(&buf[0..4], &[0x01, 0xff, 0x28, 0x00]);
    assert_eq!(u16::from_le_bytes([buf[4], buf[5]]), 12);
    assert_eq!(u32::from_le_bytes(buf[8..12].try_into().unwrap()), 0xc9b);

    let slot = |s: usize| 0x30 + s * 0x150;
    let e0 = slot(0);
    assert_eq!(u32::from_le_bytes(buf[e0..e0 + 4].try_into().unwrap()), 1);
    assert_eq!(
        u32::from_le_bytes(buf[e0 + 4..e0 + 8].try_into().unwrap()),
        0xf5
    );
    assert_eq!(
        u32::from_le_bytes(buf[e0 + 0x0c..e0 + 0x10].try_into().unwrap()),
        0x1000
    );
    assert_eq!(
        u32::from_le_bytes(buf[e0 + 0x18..e0 + 0x1c].try_into().unwrap()),
        0x1000
    );
    assert_eq!(
        u32::from_le_bytes(buf[e0 + 0x1c..e0 + 0x20].try_into().unwrap()),
        0x34
    );
    assert_eq!(
        u32::from_le_bytes(buf[e0 + 0x20..e0 + 0x24].try_into().unwrap()),
        3
    );
    assert_eq!((buf[e0 + 0x30], buf[e0 + 0x31]), (0, 1));

    let e1 = slot(1);
    assert_eq!(u32::from_le_bytes(buf[e1..e1 + 4].try_into().unwrap()), 1);
    assert_eq!(
        u32::from_le_bytes(buf[e1 + 4..e1 + 8].try_into().unwrap()),
        0xf6
    );
    assert_eq!(
        u32::from_le_bytes(buf[e1 + 0x0c..e1 + 0x10].try_into().unwrap()),
        0x1800
    );
    assert_eq!(
        u32::from_le_bytes(buf[e1 + 0x18..e1 + 0x1c].try_into().unwrap()),
        0x1000
    );
    assert_eq!((buf[e1 + 0x30], buf[e1 + 0x31]), (1, 1));

    let e3 = slot(3);
    assert_eq!(u32::from_le_bytes(buf[e3..e3 + 4].try_into().unwrap()), 3);
    assert_eq!(
        u32::from_le_bytes(buf[e3 + 4..e3 + 8].try_into().unwrap()),
        0xff
    );
    let e7 = slot(7);
    assert_eq!(u32::from_le_bytes(buf[e7..e7 + 4].try_into().unwrap()), 1);
    assert_eq!(
        u32::from_le_bytes(buf[e7 + 4..e7 + 8].try_into().unwrap()),
        0xf1
    );
    assert_eq!((buf[e7 + 0x30], buf[e7 + 0x31]), (5, 6));
    let e10 = slot(10);
    assert_eq!(u32::from_le_bytes(buf[e10..e10 + 4].try_into().unwrap()), 3);
    assert_eq!(
        u32::from_le_bytes(buf[e10 + 4..e10 + 8].try_into().unwrap()),
        0x01
    );
    assert_eq!((buf[e10 + 0x30], buf[e10 + 0x31]), (5, 0));

    let sub = 0x30 + 32 * 0x150;
    assert_eq!(&buf[sub..sub + 4], &[0x01, 0xff, 0xff, 0x00]);
    assert_eq!(u16::from_le_bytes([buf[sub + 4], buf[sub + 5]]), 7);
    assert_eq!(
        u32::from_le_bytes(buf[sub + 8..sub + 12].try_into().unwrap()),
        0x63
    );
    let rel = |i: usize| sub + 0x10 + i * 0x40;
    assert_eq!(
        u32::from_le_bytes(buf[rel(0) + 4..rel(0) + 8].try_into().unwrap()),
        3
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(0) + 8..rel(0) + 12].try_into().unwrap()),
        0x0000_1000
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(1) + 4..rel(1) + 8].try_into().unwrap()),
        4
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(1) + 8..rel(1) + 12].try_into().unwrap()),
        0x0000_1000
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(5) + 4..rel(5) + 8].try_into().unwrap()),
        1
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(5) + 8..rel(5) + 12].try_into().unwrap()),
        0xffff_f000
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(6) + 4..rel(6) + 8].try_into().unwrap()),
        0
    );
    assert_eq!(
        u32::from_le_bytes(buf[rel(6) + 8..rel(6) + 12].try_into().unwrap()),
        0x0000_1000
    );
}

#[test]
fn gp106_p15_rejects_bad_version_esz_count_and_input_bounds() {
    let rom = rom_with_gp106_p15();
    let idx = GROUPS.iter().position(|g| g.class == 0x28).unwrap();
    for (at, val) in [
        (0x100usize, 0x21u8), // version
        (0x102, 15),          // esz
        (0x103, 33),          // ecnt
    ] {
        let mut bad = rom.clone();
        bad[at] = val;
        let vb = Vbios::new(&bad, 0, bad.len() as u32, 0).unwrap();
        assert_eq!(gp106_pmgr_shape(&vb), None, "byte {at:#x} = {val}");
        assert_eq!(emit_pmgr_gp106(&vb, idx, &mut |_, _| {}), None);
    }
    let mut bad = rom.clone();
    let e7 = 0x106 + 7 * 22;
    bad[e7 + 14] = 32;
    let vb = Vbios::new(&bad, 0, bad.len() as u32, 0).unwrap();
    assert_eq!(gp106_pmgr_shape(&vb), None);
    assert_eq!(emit_pmgr_gp106(&vb, idx, &mut |_, _| {}), None);
}

/// P[11] v3.0 (hsz 39, esz 54, cnt 20) with the P106 policy entry types; the
/// sub-tables used by the group are present at BIT P slots 0x44 and 0x4c.
fn rom_with_gp106_p11(version: u8, count: u8) -> Vec<u8> {
    let mut rom = vec![0u8; 0x2000];
    rom[0..12].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 0, 12, 6, 1, 0]);
    rom[12..18].copy_from_slice(&[0x50, 2, 0x80, 0, 0x40, 0]);
    let put = |rom: &mut [u8], slot: usize, ptr: u32| {
        rom[0x40 + slot..0x40 + slot + 4].copy_from_slice(&ptr.to_le_bytes());
    };
    put(&mut rom, 0x2c, 0x100);
    put(&mut rom, 0x4c, 0x1000);
    put(&mut rom, 0x44, 0x1100);
    let t = 0x100usize;
    rom[t] = version;
    rom[t + 1] = 39;
    rom[t + 2] = 54;
    rom[t + 3] = count;
    let types: [(usize, u8); 5] = [(0, 0x0a), (1, 0x04), (3, 0x04), (4, 0x04), (15, 0x0a)];
    for &(i, ty) in &types {
        if i < usize::from(count) {
            rom[t + 39 + i * 54] = ty;
        }
    }
    let rel = 0x1000usize;
    rom[rel..rel + 4].copy_from_slice(&[0x10, 4, 5, 2]);
    let empty = 0x1100usize;
    rom[empty..empty + 4].copy_from_slice(&[0x10, 14, 65, 2]);
    rom
}

#[test]
fn gp106_policy_uses_the_e32_slot_span_instead_of_the_gv100_literal() {
    let rom = rom_with_gp106_p11(0x30, 20);
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let idx = GROUPS.iter().position(|g| g.class == 0x29).unwrap();
    let mut buf = vec![0u8; GROUPS[idx].region as usize];
    emit_pmgr_gp106(&vb, idx, &mut |at, b| buf[at as usize] = b).expect("GP106 pwr_policy");
    assert_eq!(&buf[0..4], &[0x01, 0xff, 0x29, 0x00]);
    assert_eq!(u16::from_le_bytes([buf[4], buf[5]]), 16);
    assert_eq!(u32::from_le_bytes(buf[8..12].try_into().unwrap()), 0x801b);

    // A non-v3.0 P[11] is refused by the GP106 mapping (GV100 path unchanged).
    let old = rom_with_gp106_p11(0x20, 16);
    let vb = Vbios::new(&old, 0, old.len() as u32, 0).unwrap();
    assert_eq!(emit_pmgr_gp106(&vb, idx, &mut |_, _| {}), None);
    assert!(emit(&vb, idx, &mut |_, _| {}).is_some());
}

/// P[16] v1.0 with active entries at slots 0 (type 0x05) and 2 (type 0x03),
/// leaving slot 1 as a hole, as on the P106-090 VBIOS.
fn rom_with_gp106_p16() -> Vec<u8> {
    let mut rom = rom_with_p(0x180);
    rom[0x40 + 0x40..0x40 + 0x44].copy_from_slice(&0x100u32.to_le_bytes());
    rom[0x40 + 0x6c..0x40 + 0x70].copy_from_slice(&0x180u32.to_le_bytes());
    rom[0x100..0x105].copy_from_slice(&[0x10, 5, 25, 3, 0]);
    let e0 = 0x100 + 5;
    let e2 = e0 + 2 * 25;
    rom[e0] = 0x05;
    rom[e0 + 1..e0 + 5].copy_from_slice(&[0x00, 0x10, 0x00, 0x10]);
    rom[e2] = 0x03;
    // Volt device table: header 4 bytes, entry 0 max uV at +12 past the header.
    rom[0x180..0x184].copy_from_slice(&[0x10, 4, 0x18, 1]);
    rom[0x180 + 4 + 12..0x180 + 4 + 16].copy_from_slice(&1_300_000u32.to_le_bytes());
    rom
}

#[test]
fn gp106_pwr_equation_header_count_covers_the_highest_active_slot() {
    let rom = rom_with_gp106_p16();
    let vb = Vbios::new(&rom, 0, rom.len() as u32, 0).unwrap();
    let idx = GROUPS.iter().position(|g| g.class == 0x26).unwrap();
    let mut buf = vec![0u8; GROUPS[idx].region as usize];
    emit_pmgr_gp106_into(&vb, idx, &mut buf).expect("GP106 PWR_EQUATION");
    assert_eq!(&buf[0..4], &[0x01, 0xff, 0x26, 0x00]);
    assert_eq!(u16::from_le_bytes([buf[4], buf[5]]), 3);
    assert_eq!(u32::from_le_bytes(buf[8..12].try_into().unwrap()), 0x5);
    assert_eq!(
        e32_slot_span(0x5),
        3,
        "active slots 0 and 2 have a hole at 1"
    );
    assert_eq!(e32_slot_span(0x1), 1);
    assert_eq!(e32_slot_span(0x8000_0000), 32);
}

#[test]
fn gp106_real_vbios_builds_all_five_pmgr_groups_when_fixture_present() {
    let Ok(path) = std::env::var("NV_RS_P106_VBIOS") else {
        return;
    };
    let rom = std::fs::read(path).unwrap();
    let vb = Vbios::from_rom(&rom).expect("BIT 'P'");
    let shape = gp106_pmgr_shape(&vb).expect("P[15] v2.0");
    assert_eq!(
        shape,
        Gp106PmgrShape {
            mask: 0xc9b,
            slots: 12,
            smask: 0x63,
            top: 7,
            total_gpu_slot: Some(0),
        }
    );
    for (index, count, mask) in [
        (4usize, 1u16, 1u32),
        (5, 3, 0x5),
        (6, 7, 0x61),
        (7, 12, 0xc9b),
        (8, 16, 0x801b),
    ] {
        let g = &GROUPS[index];
        let mut buf = vec![0u8; g.region as usize];
        assert_eq!(
            emit_pmgr_gp106_into(&vb, index, &mut buf),
            Some(()),
            "class {:#x}",
            g.class
        );
        assert_eq!(
            u16::from_le_bytes([buf[4], buf[5]]),
            count,
            "class {:#x} count",
            g.class
        );
        assert_eq!(
            u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            mask,
            "class {:#x} mask",
            g.class
        );
    }
}
