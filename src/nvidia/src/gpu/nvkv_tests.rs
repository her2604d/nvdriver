//! Replays the script of `tools/oracle_nvkv_615.py` against `nvkv.rs` and compares with the outputs of NVIDIA's
//! compiled 615.71.09 `nvkv.h` / `nvkv.c` recorded in `nvkv_vectors.rs`.
extern crate std;

use super::*;
use std::vec::Vec;

#[allow(dead_code)]
pub(super) enum Op {
    Imm32 {
        index: u64,
        key: u64,
        v: u32,
    },
    Seq32 {
        index: u64,
        key: u64,
        v: &'static [u32],
    },
    Seq64 {
        index: u64,
        key: u64,
        v: &'static [u64],
    },
    Array64 {
        index: u64,
        key: u64,
        v: &'static [u64],
    },
    Array32 {
        index: u64,
        key: u64,
        v: &'static [u32],
    },
    Array8 {
        index: u64,
        key: u64,
        v: &'static [u8],
    },
    String8 {
        index: u64,
        key: u64,
        s: &'static [u8],
        max_len: usize,
    },
    Data(u64),
}

mod vectors {
    use super::Op;
    include!("../profile/v615_71_09/vectors/nvkv.rs");
}
use vectors::*;

fn run(e: &mut Encoder<'_>, ops: &[Op]) {
    for op in ops {
        match *op {
            Op::Imm32 { index, key, v } => e.imm32(index, key, v),
            Op::Seq32 { index, key, v } => e.seq32(index, key, v),
            Op::Seq64 { index, key, v } => e.seq64(index, key, v),
            Op::Array64 { index, key, v } => e.array64(index, key, v),
            Op::Array32 { index, key, v } => e.array32(index, key, v),
            Op::Array8 { index, key, v } => e.array8(index, key, v),
            Op::String8 {
                index,
                key,
                s,
                max_len,
            } => e.string8(index, key, s, max_len),
            Op::Data(v) => e.data(v),
        }
    }
}

fn words(bytes: &[u8]) -> Vec<u64> {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect()
}

fn bytes(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// `nvkvDecode` outcome in the recorded form: one row per handler call, and the NV_STATUS.
fn decode_rows(kv: &[u8], max: u64, stop_after: usize) -> (Vec<Vec<u64>>, u32) {
    let mut rows = Vec::new();
    let r = decode(kv, max, |item| {
        let (ty, values): (u64, Vec<u64>) = match item.value {
            Value::U32(v) => (2, [u64::from(v)].to_vec()),
            Value::U64(v) => (3, [v].to_vec()),
            Value::Array8(b) => (0, b.iter().map(|&x| u64::from(x)).collect()),
            Value::Array32(b) => (
                2,
                b.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u64::from(u32::from_le_bytes(*c)))
                    .collect(),
            ),
            Value::Array64(b) => (3, words(b)),
        };
        let mut row = [
            item.decode_index,
            item.index,
            item.key,
            ty,
            item.value.count() as u64,
        ]
        .to_vec();
        row.extend(values);
        rows.push(row);
        stop_after == 0 || rows.len() < stop_after
    });
    let status = match r {
        Ok(()) => 0,
        Err(DecodeError::OutOfRange { .. }) => 0x5b,
        Err(DecodeError::InvalidCommand { .. }) => 0x24,
    };
    (rows, status)
}

fn expected(rows: &[&[u64]]) -> Vec<Vec<u64>> {
    rows.iter().map(|r| r.to_vec()).collect()
}

#[test]
fn encoder_matches_reference_words() {
    let mut buf = [0u8; 256 * 8];
    let mut e = Encoder::new(&mut buf, 0);
    run(&mut e, SCRIPT);
    assert!(e.fits());
    let n = e.index() as usize;
    assert_eq!(n, ENCODED.len());
    assert_eq!(words(&buf[..n * 8]), ENCODED);
}

#[test]
fn overflow_writes_what_fits_and_still_counts() {
    let mut buf = [0xa5u8; 64];
    let len = OVERFLOW_LIMIT * 8;
    let mut e = Encoder::new(&mut buf[..len], 0);
    run(&mut e, OVERFLOW_SCRIPT);
    assert_eq!(e.index(), OVERFLOW_INDEX);
    assert!(!e.fits());
    assert_eq!(words(&buf[..len]), OVERFLOW_WORDS);
    assert!(buf[len..].iter().all(|&b| b == 0xa5));
}

#[test]
fn decoder_matches_reference_calls() {
    let kv = bytes(ENCODED);
    let n = ENCODED.len() as u64;
    assert_eq!(
        decode_rows(&kv, n, 0),
        (expected(DECODE_FULL), DECODE_FULL_STATUS)
    );
    assert_eq!(
        decode_rows(&kv, n, STOP_AFTER),
        (expected(DECODE_STOP), DECODE_STOP_STATUS)
    );
    let t = bytes(TRUNCATED);
    assert_eq!(
        decode_rows(&t, TRUNCATED.len() as u64, 0),
        (expected(DECODE_TRUNCATED), DECODE_TRUNCATED_STATUS)
    );
    let i = bytes(INVALID);
    assert_eq!(
        decode_rows(&i, INVALID.len() as u64, 0),
        (expected(DECODE_INVALID), DECODE_INVALID_STATUS)
    );
}

#[test]
fn decode_never_reads_past_the_buffer() {
    // max_words larger than the buffer is clamped; a short buffer stops with OutOfRange, never a panic
    let kv = bytes(&[instruction(OPCODE_ARRAY64, 0, 1, 4), 1]);
    assert_eq!(
        decode(&kv, 100, |_| true),
        Err(DecodeError::OutOfRange { decode_index: 0 })
    );
    assert_eq!(decode(&kv[..7], 100, |_| true), Ok(()));
}
