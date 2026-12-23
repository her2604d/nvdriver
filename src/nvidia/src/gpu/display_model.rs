//! NVC67D push-buffer replay model.
//!
//! The emulator path (round 28b) captures the method streams NVKMS writes into
//! display-channel push buffers (`METHOD_LOG`, `PATH-B-NOTES.md` round 29); the
//! stock-driver bring-up proved the *real* front end executes those streams on a
//! cold gsp-native boot. This module turns one captured stream into a replayable
//! **shape**: every FIFO header decoded, every data word accounted, each method
//! observed as an operation against a [`MethodSink`]. It is deliberately pure:
//! no device, no allocation, no floats, so the same decode runs in unit tests,
//! in the guest rig, and (later) inside `disp_engine_service` as the engine's
//! semantics grow method by method.
//!
//! Evidence categories (per the repo rules): the fixture below is `[O]` — raw
//! words captured via `/proc/kcore` from the live channel-0x3e push buffer on
//! 2026-12-05 (RTX 3090, stock 580.196.07 nvidia-modeset, emulator path). The
//! Method identity is cited from NVIDIA's public MIT documentation
//! (`NVIDIA/open-gpu-doc`, `classes/display/clc67d.h`, `[S]` public source
//! match): offset `0x2214`
//! is `NVC67D_HEAD_SET_OUTPUT_SCALER_COEFF_VALUE(a)` with `INDEX = 19:12`,
//! `DATA = 9:0` — the capture's per-word +1 counter is the coefficient bank
//! index. What remains open is the HEADER SPLIT of the stream (which words are
//! headers vs the `0x8000_0000` interleaves); the split is not endorsed, see
//! the pinned test. The notification chain this model must eventually close is
//! also public: `NVC67D_SET_CONTEXT_DMA_NOTIFIER (0x208)` binds the notifier
//! DMA, `NVC67D_SET_NOTIFIER_CONTROL (0x20c)` has `MODE_WRITE_AWAKEN` +
//! `NOTIFY_ENABLE` — the awaken event that arms GSP's `EVENT_POST_EVENT`, i.e.
//! the exact link measured dead (MSI count 0) on the gsp-native path.

/// FIFO header field positions (NV_HOST class method stream):
/// `[28:18] count - 1`, `[17:2] method address (dword units)`, `[1:0]` mode.
pub const HDR_ADDR_SHIFT: u32 = 2;
pub const HDR_COUNT_SHIFT: u32 = 18;
pub const HDR_COUNT_MASK: u32 = 0x7ff;
pub const HDR_ADDR_MASK: u32 = 0xffff;
/// Header mode 0: each data word advances the method address by four bytes.
pub const HDR_MODE_INCREMENT: u32 = 0;

/// `NV_C67D_SET_OBJECT` rebinds a subchannel; observed at address 0 with the
/// subchannel bits set (header `0x8000_0000`, subchannel 4) interleaved once
/// per pair word in the captured core-channel stream.
pub const NVC67D_SET_OBJECT: u32 = 0x0000;

/// `NVC67D_HEAD_SET_OUTPUT_SCALER_COEFF_VALUE(0)` (open-gpu-doc `clc67d.h:998`), the
/// output-scaler coefficient write observed in the captured stream: data word
/// carries `INDEX = 19:12` (the +1 counter pinned by tests) and `DATA = 9:0`.
/// Confirmed by Ghidra decompilation of the pusher (`_nv003053kms`,
/// `build/ghidra/decomp4.txt`): NVKMS stores literal headers each followed by
/// 1-2 data-word stores plus a reserve/put bookkeeping update.
pub const NVC67D_OBS_2214: u32 = 0x2214;

/// Header word observed at every other position of the captured stream. Its
/// address field is zero and bit 31 is set — under the high-bits-subchannel
/// reading this is `SET_OBJECT` on the object/subchannel binding; the
/// coefficient-pair cadence (INDEX +1 across BOTH following-word families)
/// means it introduces real writes either way, so it is recorded, never
/// endorsed, until the encoding (count field vs count minus one) is settled.
pub const NVC67D_HDR_SC4_METHOD0: u32 = 0x8000_0000;

/// `NVC67D_SET_CONTEXT_DMA_NOTIFIER` (open-gpu-doc `clc67d.h:126`): binds the notifier DMA
/// object a completion event writes through — the method whose absence makes
/// the gsp-native awaken chain dead.
pub const NVC67D_SET_CONTEXT_DMA_NOTIFIER: u32 = 0x0208;

/// `NVC67D_SET_NOTIFIER_CONTROL` (open-gpu-doc `clc67d.h:128`): `MODE_WRITE_AWAKEN` (bit 0)
/// and `NOTIFY_ENABLE` (bit 12) arm the awaken notification. When the pusher
/// REA names this method in the stream, the model's notify publication should
/// be driven by it, not by an unconditional tick write.
pub const NVC67D_SET_NOTIFIER_CONTROL: u32 = 0x020c;

/// Header whose dword fields all read zero except bit 31. A count of zero is
/// illegal for a method header, so the captured streams' `0x8000_0000` words
/// are modelled as padding/keep-alive, not as executed methods.
pub const NVC67D_PAD_WORD: u32 = 0x8000_0000;

/// One decoded operation handed to a [`MethodSink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkOp {
    /// Subchannel rebinding: `(subchannel, data_word)`.
    SetObject(u32, u32),
    /// One data word observed on `HEAD_SET_OUTPUT_SCALER_COEFF_VALUE` (`0x2214`).
    Obs2214(u32),
    /// A padding/keep-alive header (count field zero).
    Pad,
    /// Any other method: `(byte_address, subchannel, index_within_run, word)`.
    Other(u32, u32, u32, u32),
}

/// Why a replay stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A header promised more data words than the stream holds.
    Truncated,
}

/// Decode tallies, for shape comparison without retaining the stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub headers: u32,
    pub data_words: u32,
    pub pads: u32,
    pub set_object: u32,
    pub obs_2214: u32,
    pub other: u32,
}

/// Accepts decoded operations in stream order.
pub trait MethodSink {
    fn op(&mut self, op: SinkOp);
}

/// Decode and dispatch a push-buffer word stream. `limit` caps every operation
/// handed to the sink, padding included (shape sampling); the scan still tallies
/// every header, so a short `limit` never hides a stream change beyond the
/// sample window.
///
/// Header format is the standard NV host FIFO one-word header:
/// count-minus-one at `[28:18]` (count 0 -> [`SinkOp::Pad`]), dword method
/// address at `[17:2]`, mode at `[1:0]` (both observed modes — fixed address
/// and +4 increment — carry one word per observed header in the fixture, so
/// increment mode is decoded per spec and does not alter `Stats`).
pub fn replay(stream: &[u32], sink: &mut dyn MethodSink, limit: u32) -> Result<Stats, Fault> {
    let mut stats = Stats::default();
    let mut emitted = 0u32;
    let mut i = 0usize;
    while i < stream.len() {
        let hdr = stream[i];
        i += 1;
        let mode = hdr & 3;
        if mode == 3 {
            // Subchannel-set headers are padding in the observed streams and
            // carry no data word; count them and move on.
            stats.headers = stats.headers.wrapping_add(1);
            stats.pads = stats.pads.wrapping_add(1);
            if emitted < limit {
                sink.op(SinkOp::Pad);
            }
            emitted = emitted.wrapping_add(1);
            continue;
        }
        let count_field = (hdr >> HDR_COUNT_SHIFT) & HDR_COUNT_MASK;
        let addr = ((hdr >> HDR_ADDR_SHIFT) & HDR_ADDR_MASK) << 2;
        stats.headers = stats.headers.wrapping_add(1);
        if count_field == 0 {
            stats.pads = stats.pads.wrapping_add(1);
            if emitted < limit {
                sink.op(SinkOp::Pad);
            }
            emitted = emitted.wrapping_add(1);
            continue;
        }
        let count = count_field;
        if (stream.len() - i) < count as usize {
            return Err(Fault::Truncated);
        }
        for word_index in 0..count {
            let data = stream[i];
            i += 1;
            stats.data_words = stats.data_words.wrapping_add(1);
            // Increment mode advances the method address per data word; fixed
            // address mode keeps the header address for every word.
            let word_addr = if mode == HDR_MODE_INCREMENT {
                addr.wrapping_add(word_index.wrapping_mul(4))
            } else {
                addr
            };
            let op = match addr {
                NVC67D_SET_OBJECT => {
                    stats.set_object = stats.set_object.wrapping_add(1);
                    SinkOp::SetObject((hdr >> 29) & 7, data)
                }
                NVC67D_OBS_2214 => {
                    stats.obs_2214 = stats.obs_2214.wrapping_add(1);
                    SinkOp::Obs2214(data)
                }
                _ => {
                    stats.other = stats.other.wrapping_add(1);
                    SinkOp::Other(word_addr, (hdr >> 29) & 7, word_index, data)
                }
            };
            if emitted < limit {
                sink.op(op);
            }
            emitted = emitted.wrapping_add(1);
        }
    }
    Ok(stats)
}

/// A [`MethodSink`] that records the operation shape into a fixed ring, and a
/// per-method address histogram — the "VM state" a replay run is compared on.
pub struct Recorder<const N: usize> {
    pub ops: [Option<SinkOp>; N],
    pub written: u32,
    pub hist_addr: [(u32, u32); 16],
    pub hist_len: usize,
}

impl<const N: usize> Recorder<N> {
    pub fn new() -> Self {
        Recorder {
            ops: [None; N],
            written: 0,
            hist_addr: [(0, 0); 16],
            hist_len: 0,
        }
    }

    /// Number of distinct method addresses seen (saturating at the table size).
    pub fn distinct_methods(&self) -> usize {
        self.hist_len
    }

    fn bump(&mut self, addr: u32) {
        let mut i = 0;
        while i < self.hist_len {
            if self.hist_addr[i].0 == addr {
                self.hist_addr[i].1 = self.hist_addr[i].1.wrapping_add(1);
                return;
            }
            i += 1;
        }
        if self.hist_len < self.hist_addr.len() {
            self.hist_addr[self.hist_len] = (addr, 1);
            self.hist_len += 1;
        }
    }
}

impl<const N: usize> Default for Recorder<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> MethodSink for Recorder<N> {
    fn op(&mut self, op: SinkOp) {
        let addr = match op {
            SinkOp::SetObject(..) => NVC67D_SET_OBJECT,
            SinkOp::Obs2214(..) => NVC67D_OBS_2214,
            SinkOp::Pad => return,
            SinkOp::Other(addr, ..) => addr,
        };
        self.bump(addr);
        if (self.written as usize) < N {
            self.ops[self.written as usize] = Some(op);
            self.written = self.written.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[O]` captured 2026-12-05: first 64 words of the core-channel push
    /// buffer (0x3e object, kcore VA 0xffff894955207000) written by stock
    /// 580.196.07 nvidia-modeset during device bring-up on the desktop GA102.
    const CAPTURED_CORE_STREAM: &[u32] = &[
        0x8000_0000,
        0x0007_501a,
        0x0004_2214,
        0x0007_6063,
        0x8000_0000,
        0x0007_7010,
        0x0004_2214,
        0x0007_8000,
        0x8000_0000,
        0x0007_9018,
        0x0004_2214,
        0x0007_a066,
        0x8000_0000,
        0x0007_b011,
        0x0004_2214,
        0x0007_c000,
        0x8000_0000,
        0x0007_d016,
        0x0004_2214,
        0x0007_e069,
        0x8000_0000,
        0x0007_f013,
        0x0004_2214,
        0x0008_0004,
        0x8000_0000,
        0x0008_103e,
        0x0004_2214,
        0x0008_2017,
        0x8000_0000,
        0x0008_3069,
        0x0004_2214,
        0x0008_4004,
        0x8000_0000,
        0x0008_503b,
        0x0004_2214,
        0x0008_6040,
        0x8000_0000,
        0x0008_7005,
        0x0004_2214,
        0x0008_8003,
        0x8000_0000,
        0x0008_9038,
        0x0004_2214,
        0x0008_a043,
        0x8000_0000,
        0x0008_b006,
        0x0004_2214,
        0x0008_c003,
        0x8000_0000,
        0x0008_d035,
        0x0004_2214,
        0x0008_e046,
        0x8000_0000,
        0x0008_f007,
        0x0004_2214,
        0x0009_0002,
        0x8000_0000,
        0x0009_1033,
        0x0004_2214,
        0x0009_2049,
        0x8000_0000,
        0x0009_3008,
        0x0004_2214,
        0x0009_4002,
    ];

    #[test]
    fn captured_stream_shape_is_pinned_as_observed() {
        // Pure `[O]` facts about the capture, independent of any header split.
        let pads = CAPTURED_CORE_STREAM
            .iter()
            .filter(|w| **w == 0x8000_0000)
            .count();
        let markers = CAPTURED_CORE_STREAM
            .iter()
            .filter(|w| **w == 0x0004_2214)
            .count();
        assert_eq!(pads, 16, "16 interleaved 0x8000_0000 words in the capture");
        assert_eq!(
            markers, 16,
            "16 interleaved 0x0004_2214 words in the capture"
        );
        // The 32 remaining (non-marker) words form a STRICT address counter:
        // (word >> 12) increases by exactly 1 per word in stream order (4 KiB
        // strides — LUT/RAMIN block writes), with a 12-bit payload below. This
        // holds across the [23:16] nibble carries (0x7f013 -> 0x80004: both
        // are consecutive >>12 values), so it is the stream's real invariant.
        let mut prev: Option<u32> = None;
        let mut seen = 0usize;
        let mut k = 0usize;
        while k < CAPTURED_CORE_STREAM.len() {
            let w = CAPTURED_CORE_STREAM[k];
            if w != 0x8000_0000 && w != 0x0004_2214 {
                let step = w >> 12;
                if let Some(p) = prev {
                    assert_eq!(step, p + 1, "stream word {k} breaks the +1 address scan");
                }
                prev = Some(step);
                seen += 1;
            }
            k += 1;
        }
        assert_eq!(seen, 32);
    }

    #[test]
    fn current_decode_interpretation_is_pinned() {
        // Measured output of the model's `count = [28:18]` decode on the
        // capture. NOTE FOR REA: neither plain reading of the header fields
        // reproduces the observed 4-word cadence — this interpretation eats
        // marker words as data (headers=37, not 48) and so is almost certainly
        // wrong. It is pinned here to make the correction visible: when the
        // pusher (`_nv0007xx` family in the modeset blob) is REA'd, THIS test
        // flipping to headers=48 / m2214=16 IS the fix landing. Do not adjust
        // these numbers to whatever a refactor produces without that REA.
        let mut rec = Recorder::<128>::new();
        let stats = replay(CAPTURED_CORE_STREAM, &mut rec, u32::MAX).expect("fixture decodes");
        assert_eq!(stats.headers, 37);
        assert_eq!(stats.pads, 17);
        assert_eq!(stats.data_words, 27);
        assert_eq!(stats.set_object, 0);
        assert_eq!(stats.obs_2214, 4);
        assert_eq!(stats.other, 23);
    }

    #[test]
    fn truncated_tail_is_a_fault_not_a_panic() {
        let mut rec = Recorder::<4>::new();
        // header: count=3, addr 0x2214, but only one data word follows
        let header: u32 = (3 << HDR_COUNT_SHIFT) | ((NVC67D_OBS_2214 >> 2) << 2);
        let stream = [header, 0x1111_1111];
        assert_eq!(
            replay(&stream, &mut rec, u32::MAX),
            Err(Fault::Truncated),
            "a header must not read past the captured region"
        );
    }

    #[test]
    fn multi_word_run_is_attributed_per_word() {
        let mut rec = Recorder::<8>::new();
        let header: u32 = (2 << HDR_COUNT_SHIFT) | (0x2214 >> 2) << 2;
        let stream = [header, 0xaaaa_aaaa, 0xbbbb_bbbb];
        let stats = replay(&stream, &mut rec, u32::MAX).expect("two-word run");
        assert_eq!(stats.data_words, 2);
        assert_eq!(stats.obs_2214, 2);
        assert_eq!(rec.ops[0], Some(SinkOp::Obs2214(0xaaaa_aaaa)));
        assert_eq!(rec.ops[1], Some(SinkOp::Obs2214(0xbbbb_bbbb)));
    }

    #[test]
    fn limit_caps_every_emitted_operation() {
        // A pad, a data word, and another pad: limit 0 emits nothing, limit 1
        // emits only the first operation. Stats still describe the whole stream.
        let pad_header: u32 = 0x8000_0000; // count 0 -> Pad
        let data_header: u32 = (1 << HDR_COUNT_SHIFT) | ((0x0140 >> 2) << 2);
        let stream = [data_header, 0x1111_2222, pad_header, pad_header];
        // Recorder drops Pads, so count every callback with a dedicated sink.
        struct CountSink {
            ops: u32,
            pads: u32,
        }
        impl MethodSink for CountSink {
            fn op(&mut self, op: SinkOp) {
                self.ops = self.ops.wrapping_add(1);
                if matches!(op, SinkOp::Pad) {
                    self.pads = self.pads.wrapping_add(1);
                }
            }
        }
        let mut none = CountSink { ops: 0, pads: 0 };
        let stats = replay(&stream, &mut none, 0).expect("decodes");
        assert_eq!(
            (none.ops, none.pads),
            (0, 0),
            "limit 0 emitted an operation"
        );
        assert_eq!((stats.headers, stats.pads, stats.data_words), (3, 2, 1));
        let mut one = CountSink { ops: 0, pads: 0 };
        replay(&stream, &mut one, 1).expect("decodes");
        assert_eq!((one.ops, one.pads), (1, 0), "limit 1 emitted more than one");
        let mut all = CountSink { ops: 0, pads: 0 };
        replay(&stream, &mut all, u32::MAX).expect("decodes");
        assert_eq!((all.ops, all.pads), (3, 2));
    }

    #[test]
    fn increment_mode_advances_the_method_address() {
        // Mode 0 (increment), count 2, method 0x140: words report 0x140/0x144.
        let inc: u32 = (2 << HDR_COUNT_SHIFT) | ((0x0140 >> 2) << 2) | HDR_MODE_INCREMENT;
        let mut rec = Recorder::<8>::new();
        replay(&[inc, 0xaaaa_0001, 0xbbbb_0002], &mut rec, u32::MAX).expect("increment run");
        assert_eq!(rec.ops[0], Some(SinkOp::Other(0x140, 0, 0, 0xaaaa_0001)));
        assert_eq!(rec.ops[1], Some(SinkOp::Other(0x144, 0, 1, 0xbbbb_0002)));
        // Mode 1 (fixed) keeps the header address for both words.
        let fixed: u32 = (2 << HDR_COUNT_SHIFT) | ((0x0140 >> 2) << 2) | 1;
        let mut rec = Recorder::<8>::new();
        replay(&[fixed, 0xaaaa_0001, 0xbbbb_0002], &mut rec, u32::MAX).expect("fixed run");
        assert_eq!(rec.ops[0], Some(SinkOp::Other(0x140, 0, 0, 0xaaaa_0001)));
        assert_eq!(rec.ops[1], Some(SinkOp::Other(0x140, 0, 1, 0xbbbb_0002)));
    }

    #[test]
    fn unknown_method_addresses_pass_through() {
        let mut rec = Recorder::<4>::new();
        let header: u32 = (1 << HDR_COUNT_SHIFT) | ((0x0140 >> 2) << 2);
        let stream = [header, 0x7777_7777];
        let stats = replay(&stream, &mut rec, u32::MAX).expect("known-bad is still shaped");
        assert_eq!(stats.other, 1);
        assert_eq!(rec.ops[0], Some(SinkOp::Other(0x0140, 0, 0, 0x7777_7777)));
    }

    #[test]
    fn garbage_streams_never_panic_and_always_consume_or_fault_bounded() {
        // Deterministic xorshift — no floats, no std RNG, kernel-safe pattern.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut stream = [0u32; 512];
        let mut i = 0usize;
        while i < stream.len() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            stream[i] = (state & 0xffff_ffff) as u32;
            i += 1;
        }
        let mut rec = Recorder::<32>::new();
        let outcome = replay(&stream, &mut rec, 16);
        assert!(
            outcome.is_ok() || outcome == Err(Fault::Truncated),
            "the only failure mode is a bounded truncation"
        );
        if let Ok(stats) = outcome {
            assert!(stats.data_words <= 512);
            assert!(rec.written <= 16);
        }
    }
}
