//! Host-only test of actual GSP ELF parsing and section lookup.
use nv_rs_core::gpu::gsp_image::GspFirmware;
use std::{hint::black_box, time::Instant};
fn fixture(n: usize, long: usize) -> Vec<u8> {
    let mut b = vec![0u8; 64];
    b[..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[6] = 1;
    let mut strtab = vec![0];
    let mut names = Vec::new();
    for i in 0..n {
        names.push(strtab.len() as u32);
        if i == n - 1 {
            strtab.extend_from_slice(b".fwimage");
        } else {
            strtab.extend_from_slice(format!(".ignored{i:03}").as_bytes());
            strtab.extend(std::iter::repeat_n(b'x', long));
        }
        strtab.push(0);
    }
    let shstr = strtab.len() as u32;
    strtab.extend_from_slice(b".shstrtab\0");
    let off = b.len();
    b.extend_from_slice(&strtab);
    let payload = b.len();
    b.extend_from_slice(b"payload");
    let shoff = b.len();
    b[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
    b[58..60].copy_from_slice(&64u16.to_le_bytes());
    b[60..62].copy_from_slice(&((n + 2) as u16).to_le_bytes());
    b[62..64].copy_from_slice(&((n + 1) as u16).to_le_bytes());
    b.extend_from_slice(&[0; 64]);
    for name in names.into_iter().chain([shstr]) {
        let mut h = [0; 64];
        h[..4].copy_from_slice(&name.to_le_bytes());
        let (kind, at, len) = if name == shstr {
            (3u32, off, strtab.len())
        } else {
            (1u32, payload, 7)
        };
        h[4..8].copy_from_slice(&kind.to_le_bytes());
        h[24..32].copy_from_slice(&(at as u64).to_le_bytes());
        h[32..40].copy_from_slice(&(len as u64).to_le_bytes());
        b.extend_from_slice(&h);
    }
    b
}
fn main() {
    let arg = std::env::args().nth(1).unwrap();
    if arg == "verify" {
        let mut seed = 19u64;
        for i in 0..1024 {
            let mut b = fixture(i % 126 + 1, i % 73);
            if i % 3 == 0 {
                let at = 64 + (i * 17) % (b.len() - 64);
                b[at] ^= 0x5a;
            }
            if i % 7 == 0 {
                b.truncate(b.len() - i % 65);
            }
            if let Ok(fw) = GspFirmware::parse(&b) {
                for name in [
                    ".fwimage",
                    ".fw",
                    ".ignored000",
                    ".shstrtab",
                    ".fwimage\0",
                    "",
                    "\0",
                    "missing",
                ] {
                    println!("{i}:{name:?}:{:?}", fw.section(name));
                }
                for _ in 0..4 {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let name = format!(".ignored{:03}", (seed >> 32) % 126);
                    println!("{i}:{name}:{:?}", fw.section(&name));
                }
            } else {
                println!("{i}:parse-failed");
            }
        }
        return;
    }
    let n: usize = arg.parse().unwrap();
    let long: usize = std::env::args().nth(2).unwrap().parse().unwrap();
    let mode = std::env::args().nth(3).unwrap();
    let b = fixture(n, long);
    let fw = GspFirmware::parse(&b).unwrap();
    let name = if mode == "hit" {
        ".fwimage"
    } else {
        ".missing"
    };
    let expected = if mode == "hit" { 7 } else { 0 };
    let ops = if long > 128 { 4096 } else { 32768 };
    for sample in 0..12 {
        let start = Instant::now();
        let mut sum = 0;
        for _ in 0..ops {
            sum += black_box(&fw)
                .section(black_box(name))
                .map_or(0, |x| black_box(x.len()));
        }
        let ns = start.elapsed().as_nanos();
        assert_eq!(sum, expected * ops);
        if sample > 0 {
            println!("{}", ns as f64 / ops as f64);
        }
    }
}
