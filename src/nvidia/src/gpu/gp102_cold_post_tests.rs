extern crate std;

use super::*;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn rom_image(b: &mut [u8], at: usize, len: usize, kind: u8, last: bool, device_id: u16) {
    b[at..at + 2].copy_from_slice(b"\x55\xaa");
    put16(b, at + 0x18, 0x40);
    b[at + 0x40..at + 0x44].copy_from_slice(b"PCIR");
    put16(b, at + 0x44, 0x10de);
    put16(b, at + 0x46, device_id);
    put16(b, at + 0x4a, 0x16);
    put16(b, at + 0x50, (len / 512) as u16);
    b[at + 0x54] = kind;
    b[at + 0x55] = if last { 0x80 } else { 0 };
}

/// Synthetic GP102 (`10de:1b06`) ROM image with 256-byte aligned IMEM boot/code and valid
/// `pmu_args` pointer chain (`args + 8 -> base`, `base + 0x08 -> tables`, `base + 0x10 -> scripts`).
fn gp102_rom(device_id: u16) -> Vec<u8> {
    let mut b = vec![0u8; 0x3000];
    rom_image(&mut b, 0, 0x1000, 0, false, device_id);
    rom_image(&mut b, 0x1000, 0x400, 3, true, device_id);

    let bit = 0x100;
    b[bit..bit + 6].copy_from_slice(b"\xff\xb8BIT\x00");
    b[bit + 8..bit + 11].copy_from_slice(&[12, 6, 2]);
    b[bit + 12..bit + 14].copy_from_slice(b"p\x02");
    put16(&mut b, bit + 14, 4);
    put16(&mut b, bit + 16, 0x180);
    b[bit + 18..bit + 20].copy_from_slice(b"I\x01");
    put16(&mut b, bit + 20, 0x1c);
    put16(&mut b, bit + 22, 0x1a0);

    // PMU table logical 0x1000 -> physical 0x1400.
    put32(&mut b, 0x180, 0x1000);
    // Init tables at logical 0x400 (len 7 -> 8-byte upload), scripts at odd logical 0x503 (len 10 -> 12-byte upload),
    // exercising unaligned ROM source offsets as seen on real GP102 VBIOS (scripts_at = 0x840b).
    put16(&mut b, 0x1a0 + 0x14, 0x400);
    put16(&mut b, 0x1a0 + 0x16, 7);
    put16(&mut b, 0x1a0 + 0x18, 0x503);
    put16(&mut b, 0x1a0 + 0x1a, 10);
    b[0x400..0x408].copy_from_slice(b"TABLES01");
    b[0x503..0x50f].copy_from_slice(b"SCRIPTS01234");

    // PMU table at physical 0x1400: 2 entries (PRE_OS type 1, DEVINIT type 4).
    b[0x1400..0x1404].copy_from_slice(&[1, 4, 6, 2]);
    b[0x1404..0x1406].copy_from_slice(&[1, 1]);
    put32(&mut b, 0x1406, 0x1100);
    b[0x140a..0x140c].copy_from_slice(&[4, 1]);
    put32(&mut b, 0x140c, 0x1600);

    for (logical, fill) in [(0x1100usize, 0x11u8), (0x1600usize, 0x22u8)] {
        let p = logical + 0x400;
        let stored = 0x300u32;
        put32(&mut b, p, stored);
        put32(&mut b, p + 8, 0); // entry
        put32(&mut b, p + 0x0c, 0x4c); // args
        put32(&mut b, p + 0x10, 0); // base
        put32(&mut b, p + 0x18, 0); // boot_offset
        put32(&mut b, p + 0x1c, 0x100); // boot_end -> boot_size = 0x100
        put32(&mut b, p + 0x20, 0x100); // code_size = 0x100
        put32(&mut b, p + 0x24, 0x200); // data_offset = 0x200
        put32(&mut b, p + 0x28, 0); // data_destination = 0
        put32(&mut b, p + 0x2c, 0x100); // data_size = 0x100
        b[p + 0x30..p + 0x30 + 0x200].fill(fill);
        let data = p + 0x30 + 0x200;
        // pmu_args: DMEM[args + 8] = 0x14; DMEM[0x14 + 0x08] = 0x4e0; DMEM[0x14 + 0x10] = 0xb00.
        put32(&mut b, data + 0x4c + 8, 0x14);
        put32(&mut b, data + 0x14 + 0x08, 0x4e0);
        put32(&mut b, data + 0x14 + 0x10, 0xb00);
    }

    b
}

#[derive(Default)]
struct TestLatch {
    state: Option<bool>,
    deny_claim: bool,
}

impl Latch for TestLatch {
    fn attempted(&self) -> Option<bool> {
        self.state
    }
    fn claim(&mut self) -> bool {
        if self.deny_claim || self.state.is_some() {
            return false;
        }
        self.state = Some(false);
        true
    }
    fn finish(&mut self, ok: bool) {
        self.state = Some(ok);
    }
}

struct FakeGp102 {
    regs: BTreeMap<u32, u32>,
    rom: Vec<u8>,
    dmem: BTreeMap<u32, u32>,
    imemc: u32,
    imemt: u32,
    dmemc: u32,
    writes: Vec<(u32, u32)>,
    notes: Vec<(u32, u32)>,
    resets: u32,
    waits: u32,
    executions: u32,
    done_after_waits: u32,
    devinit_waits_done: u32,
    floorswept_fbp: u32,
    post_cstatus: u32,
    post_post: u32,
    prom_corrupt_on_second_read: Option<usize>,
    prom_reads_at_offset: BTreeMap<usize, u32>,
    flip_once: Option<(u32, u32)>,
}

impl FakeGp102 {
    fn cold(rom: Vec<u8>) -> Self {
        let mut regs = BTreeMap::new();
        regs.insert(BOOT0, GP102_BOOT0);
        regs.insert(POST, 0);
        regs.insert(CSTATUS, 0);
        regs.insert(ROM_SHADOW, 0);
        for &(reg, val) in &POWER_ON {
            regs.insert(reg, val);
        }
        Self {
            regs,
            rom,
            dmem: BTreeMap::new(),
            imemc: 0,
            imemt: 0,
            dmemc: 0,
            writes: Vec::new(),
            notes: Vec::new(),
            resets: 0,
            waits: 0,
            executions: 0,
            done_after_waits: 2,
            devinit_waits_done: 0,
            floorswept_fbp: 0,
            post_cstatus: 0x0000_02c8, // 11 GiB
            post_post: POST_DONE,
            prom_corrupt_on_second_read: None,
            prom_reads_at_offset: BTreeMap::new(),
            flip_once: None,
        }
    }

    fn warm(rom: Vec<u8>) -> Self {
        let mut dev = Self::cold(rom);
        dev.regs.insert(POST, POST_DONE);
        dev.regs.insert(CSTATUS, 0x0000_02c8);
        dev.regs.insert(PMC_ENABLE, 0x4060_b1e1);
        dev.regs.insert(pio::CPUCTL, 0x10);
        dev
    }

    fn populate_posted_geometry(&mut self) {
        self.regs.insert(POST, self.post_post);
        self.regs.insert(CSTATUS, self.post_cstatus);
        self.regs.insert(FBP_COUNT, GP102_FBPS);
        self.regs.insert(FBP_DISABLE, 0);
        self.regs.insert(LTC_COUNT, GP102_LTCS_PER_FBP);
        self.regs.insert(FBPA_PER_FBP, GP102_FBPAS_PER_FBP);
        self.regs.insert(FBPA_DISABLE, 0);
        for fbp in 0..GP102_FBPS {
            let ltc_mask = if fbp == self.floorswept_fbp { 1 } else { 0 };
            let mib = if fbp == self.floorswept_fbp {
                1024
            } else {
                2048
            };
            self.regs.insert(LTC_MASK + 4 * fbp, ltc_mask);
            self.regs.insert(FBPA_AMOUNT + 0x4000 * fbp, mib);
        }
    }
}

impl Io for FakeGp102 {
    fn read32(&mut self, register: u32) -> Result<u32, i32> {
        if let Some((reg, alt)) = self.flip_once {
            if reg == register {
                self.flip_once = None;
                return Ok(alt);
            }
        }
        if (PROM_BASE..PROM_BASE + PROM_BYTES as u32).contains(&register) {
            let off = (register - PROM_BASE) as usize;
            let count = self.prom_reads_at_offset.entry(off).or_insert(0);
            *count += 1;
            let mut val = if off + 4 <= self.rom.len() {
                u32::from_le_bytes(self.rom[off..off + 4].try_into().unwrap())
            } else {
                u32::MAX
            };
            if self.prom_corrupt_on_second_read == Some(off) && *count >= 2 {
                val ^= 0x1;
            }
            return Ok(val);
        }
        match register {
            pio::IMEMC => Ok(self.imemc),
            pio::IMEMT => Ok(self.imemt),
            pio::DMEMC => Ok(self.dmemc),
            pio::DMEMD => {
                let addr = self.dmemc & 0x00ff_ffff;
                Ok(*self.dmem.get(&addr).unwrap_or(&0))
            }
            _ => Ok(*self.regs.get(&register).unwrap_or(&0)),
        }
    }

    fn write32(&mut self, register: u32, value: u32) -> Result<(), i32> {
        self.writes.push((register, value));
        match register {
            pio::IMEMC => self.imemc = value,
            pio::IMEMT => self.imemt = value,
            pio::IMEMD => {
                if self.imemc & (1 << 24) != 0 {
                    self.imemc = (self.imemc & !0xffff) | ((self.imemc + 4) & 0xffff);
                }
            }
            pio::DMEMC => self.dmemc = value,
            pio::DMEMD => {
                let addr = self.dmemc & 0xffff;
                self.dmem.insert(addr, value);
                if self.dmemc & (1 << 24) != 0 {
                    self.dmemc = (self.dmemc & !0xffff) | ((addr + 4) & 0xffff);
                }
            }
            pio::CPUCTL if value == 2 => {
                self.executions += 1;
                if self.executions == 1 && self.done_after_waits == 0 {
                    self.regs.insert(pio::MAILBOX0, seq::DEVINIT_DONE);
                    self.populate_posted_geometry();
                }
            }
            _ => {
                self.regs.insert(register, value);
            }
        }
        Ok(())
    }

    fn wait_one_ms(&mut self) {
        self.waits += 1;
        if self.executions == 1 {
            self.devinit_waits_done += 1;
            if self.devinit_waits_done >= self.done_after_waits {
                self.regs.insert(pio::MAILBOX0, seq::DEVINIT_DONE);
                self.populate_posted_geometry();
            }
        }
    }

    fn reset_pmu(&mut self) -> Result<(), i32> {
        self.resets += 1;
        self.dmem.clear();
        self.regs.insert(pio::MAILBOX0, 0);
        self.regs.insert(pio::DMACTL, 1);
        Ok(())
    }

    fn note(&mut self, code: u32, value: u32) {
        self.notes.push((code, value));
    }
}

#[test]
fn cold_gp102_posts_to_11gib_gddr5x_and_runs_pre_os() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut dev = FakeGp102::cold(rom.clone());
    let mut latch = TestLatch::default();
    let mut buf = vec![0u8; rom.len()];

    let outcome = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap();
    assert_eq!(
        outcome,
        Outcome::Posted {
            waited_ms: 2,
            cstatus: 0x0000_02c8
        }
    );
    assert_eq!(dev.resets, 2); // DEVINIT + PRE_OS
    assert_eq!(dev.executions, 2);
    assert_eq!(latch.state, Some(true));
    assert!(dev.notes.contains(&(note::CLASS, Class::Cold as u32)));
    assert!(dev.notes.contains(&(note::POST_AFTER, POST_DONE)));
    assert!(dev.notes.contains(&(note::CSTATUS_AFTER, 0x0000_02c8)));
    assert!(dev.notes.contains(&(note::FBPA_MIB, 11264)));
    assert!(dev.notes.contains(&(note::OUTCOME, 0)));
}

#[test]
fn cold_gp102_accepts_any_single_floorswept_ltc_slot() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut dev = FakeGp102::cold(rom.clone());
    dev.floorswept_fbp = 4;
    let mut latch = TestLatch::default();
    let mut buf = vec![0u8; rom.len()];

    let outcome = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap();
    assert_eq!(
        outcome,
        Outcome::Posted {
            waited_ms: 2,
            cstatus: 0x0000_02c8
        }
    );
}

#[test]
fn warm_gp102_is_untouched_with_zero_writes() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut dev = FakeGp102::warm(rom);
    let mut latch = TestLatch::default();

    let outcome = post_if_cold(&mut dev, None, &mut latch).unwrap();
    assert_eq!(outcome, Outcome::Warm);
    assert!(dev.writes.is_empty());
    assert_eq!(dev.resets, 0);
    assert_eq!(latch.state, None);
    assert!(dev.notes.contains(&(note::CLASS, Class::Warm as u32)));
    assert!(dev.notes.contains(&(note::OUTCOME, 1)));
}

#[test]
fn refuses_wrong_boot0_and_non_power_on_mailbox0() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut buf = vec![0u8; rom.len()];

    // GP104 BOOT0 refused.
    let mut dev = FakeGp102::cold(rom.clone());
    dev.regs.insert(BOOT0, 0x1340_00a1);
    let mut latch = TestLatch::default();
    let err = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err.code(), reason::BOOT0);
    assert!(!err.wrote_pmu);
    assert!(dev.writes.is_empty());

    // GP100 MAILBOX0=0x300 refused on GP102 classifier.
    let mut dev = FakeGp102::cold(rom);
    dev.regs.insert(pio::MAILBOX0, 0x0000_0300);
    let mut latch = TestLatch::default();
    let err = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err.code(), reason::NOT_POWER_ON);
    assert_eq!(err.reason & 0x00ff_ffff, pio::MAILBOX0);
    assert!(!err.wrote_pmu);
    assert!(dev.writes.is_empty());
}

#[test]
fn refuses_mixed_post_and_cstatus_or_unstable_read() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut buf = vec![0u8; rom.len()];

    let mut dev = FakeGp102::cold(rom.clone());
    dev.regs.insert(POST, POST_DONE);
    let mut latch = TestLatch::default();
    let err = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err.code(), reason::MIXED);
    assert!(dev.writes.is_empty());

    let mut dev = FakeGp102::cold(rom);
    dev.flip_once = Some((PMC_ENABLE, 0x4000_3120));
    let mut latch = TestLatch::default();
    let err = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err.code(), reason::UNSTABLE);
    assert!(dev.writes.is_empty());
}

#[test]
fn restores_rom_shadow_on_both_success_and_prom_mismatch() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut buf = vec![0u8; rom.len()];

    // Success path clears bit 0 then restores it before PMU launch.
    let mut dev = FakeGp102::cold(rom.clone());
    dev.regs.insert(ROM_SHADOW, 0x0000_0001);
    let mut latch = TestLatch::default();
    post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap();
    assert_eq!(dev.regs[&ROM_SHADOW], 0x0000_0001);
    assert!(dev.writes.contains(&(ROM_SHADOW, 0x0000_0000)));
    assert!(dev.writes.contains(&(ROM_SHADOW, 0x0000_0001)));

    // PROM mismatch restores ROM_SHADOW and refuses before touching PMU.
    let mut dev = FakeGp102::cold(rom);
    dev.regs.insert(ROM_SHADOW, 0x0000_0001);
    dev.prom_corrupt_on_second_read = Some(0x100);
    let mut latch = TestLatch::default();
    let err = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err.code(), reason::PROM_MISMATCH);
    assert_eq!(err.reason & 0x00ff_ffff, 0x100);
    assert!(!err.wrote_pmu);
    assert_eq!(dev.resets, 0);
    assert_eq!(dev.regs[&ROM_SHADOW], 0x0000_0001);
}

#[test]
fn post_check_rejects_wrong_vram_size_and_latch_prevents_retry() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut buf = vec![0u8; rom.len()];
    let mut dev = FakeGp102::cold(rom);
    dev.post_cstatus = 0x0000_0208; // 8 GiB instead of 11 GiB
    let mut latch = TestLatch::default();

    let err = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err.code(), reason::CSTATUS);
    assert!(err.wrote_pmu);
    assert_eq!(latch.state, Some(false));

    // A second call on the same device is refused immediately as Spent.
    let err2 = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap_err();
    assert_eq!(err2.class, Class::Spent);
    assert_eq!(err2.code(), reason::SPENT);
}

#[test]
fn allowlist_blocks_fbpa_broadcast_window() {
    assert!(!read_allowed(0x009a_0000));
    assert!(!read_allowed(0x009a_020c));
    assert!(!read_allowed(0x009a_0ffc));
    assert!(read_allowed(0x0090_020c));
    assert!(read_allowed(0x0091_420c));
    assert!(!read_allowed(0x0091_820c)); // beyond 6 GP102 FBPAs
    assert!(write_allowed(ROM_SHADOW));
    assert!(!write_allowed(PMC_ENABLE));
}

#[test]
fn two_simulated_adapters_isolate_cold_post_latches() {
    let rom = gp102_rom(GP102_DEVICE_ID);
    let mut card0 = FakeGp102::cold(rom.clone());
    card0.post_cstatus = 0;
    let mut card1 = FakeGp102::cold(rom.clone());
    let mut latch0 = TestLatch::default();
    let mut latch1 = TestLatch::default();
    let mut buf0 = vec![0u8; rom.len()];
    let mut buf1 = vec![0u8; rom.len()];

    let err0 = post_if_cold(&mut card0, Some(&mut buf0), &mut latch0).unwrap_err();
    assert_eq!(err0.code(), reason::CSTATUS);
    assert_eq!(latch0.state, Some(false));
    assert_eq!(latch1.state, None);

    let ok1 = post_if_cold(&mut card1, Some(&mut buf1), &mut latch1).unwrap();
    assert_eq!(
        ok1,
        Outcome::Posted {
            waited_ms: 2,
            cstatus: 0x0000_02c8,
        }
    );
    assert_eq!(latch1.state, Some(true));
    assert_eq!(
        post_if_cold(&mut card0, Some(&mut buf0), &mut latch0)
            .unwrap_err()
            .class,
        Class::Spent
    );
}

#[test]
#[ignore = "requires NV_RS_GP102_PROM pointing to a dumped GP102 PROM binary"]
fn real_gp102_prom_parses_validates_and_runs_in_model() {
    let path = std::env::var("NV_RS_GP102_PROM").expect("set NV_RS_GP102_PROM");
    let rom = std::fs::read(&path).expect("read GP102 PROM");
    let mut dev = FakeGp102::cold(rom.clone());
    let mut latch = TestLatch::default();
    let mut buf = vec![0u8; rom.len()];
    let outcome = post_if_cold(&mut dev, Some(&mut buf), &mut latch).unwrap();
    assert_eq!(
        outcome,
        Outcome::Posted {
            waited_ms: 2,
            cstatus: 0x0000_02c8
        }
    );
}
