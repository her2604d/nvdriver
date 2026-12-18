# Offline testing

Host-only tests that need no GPU and no loaded module. They run as part of `cargo test --workspace`.

## Fake GSP (page-ring transport)

```sh
cd src/nvidia && cargo test -p nv-rs-core --lib fake_gsp
```

Code: `src/nvidia/src/gpu/fake_gsp.rs` (model) and `fake_gsp/tests.rs` (tests), `#[cfg(test)]` only.

### What is modelled

- `LegacyGsp` plays GSP-RM's side of the page-ring transport in `gpu::gsp_transport`
  (`send_rpc`, `recv_rpc`, `send_rpc_fragmented`, `recv_rpc_reassembled`,
  `wait_for_rm_init_done`): the `NV_PGSP_QUEUE_HEAD` / `CMDQ_TAIL` / `QUEUE_TAIL` / `MSGQ_TAIL`
  registers of queue 0, a small wrapping ring, multi-page elements. It decodes every element
  the driver publishes (XOR checksum, element count, sequence) and records violations, and it
  writes replies, including ones split into `CONTINUATION_RECORD`s, into the status ring.
- Faults: a reply with a bad checksum (persistent, or gone on the next read), a status element
  whose `seqNum` is ahead of or behind the driver's receive counter, a full command ring (with or
  without GSP freeing it during the wait), a continuation record with a skipped RPC sequence, a
  reply cut short after its primary packet, a `GSP_INIT_DONE` that never comes or carries an
  `rpc_result`. The model keeps a clock that only the driver's `delay_us` advances.

### What the tests pin

The tests assert stock 580.178.04 CPU-RM's statuses and queue state for the same wire input. They
were derived from the closed binary (`nv-kernel.o_binary`: `_nv000342rm` `GspMsgQueueReceiveStatus`,
`_nv000343rm` `GspMsgQueueSendCommand`, `_nv013989rm` `_kgspRpcSendMessage`, `_nv013893rm`
`_issueRpcLarge`, `_nv013982rm` `_kgspRpcDrainOneEvent`) and the open-gpu-kernel-modules 580.178.04
sources: `message_queue_cpu.c` and `kernel_gsp.c` in `src/nvidia/src/kernel/gpu/gsp/`, `rpc.c` in
`src/nvidia/src/kernel/vgpu/`, `nvstatuscodes.h` in `src/common/sdk/nvidia/inc/`.

- A status element with one payload byte flipped (headers still valid) fails the XOR checksum.
  `recv_rpc` reads it three times (`nMaxRetries = 3`, `message_queue_cpu.c:615`), returns
  `NV_ERR_INVALID_DATA` (`0x25`, `:685-688`), marks it consumed and advances its receive counter
  (`:772-782`). A corruption the second read no longer sees is received normally.
- Every status element's `seqNum` must equal the driver's receive counter (`RingIndices::rx_seq`,
  `message_queue_cpu.c:693-717`). Any other element fails like a bad checksum (three reads,
  `0x25`, consumed, counter advanced), except that an older element which brings the reads closer
  to the counter is skipped and earns one more read; when only such elements were queued the
  receive ends with an empty queue.
- A full command ring: `send_rpc` waits up to 1 s for each element's space
  (`message_queue_cpu.c:522-547`), then returns `NV_ERR_BUSY_RETRY` (`0x03`, `:549-556`) without
  publishing; `send_rpc_fragmented` turns that into `NV_ERR_GENERIC` (`0xffff`, `rpc.c:2081`,
  `:2118`). The RPC header's sequence (`RingIndices::next_seq`, stock `pRpc->sequence`) was taken
  before the queue was tried (`kernel_gsp.c:405`) and stays advanced; the element counter
  (`RingIndices::tx_seq`, stock `txSeqNum`) advances only on success (`:588`). If GSP frees the ring
  during the wait, the send goes through.
- A large request goes out as a primary packet plus `CONTINUATION_RECORD`s; a split reply is
  reassembled; a continuation record whose RPC header sequence is skipped (the element's own
  `seq_num` stays in order) is dropped as an unexpected message, like every later record that no
  longer matches, and the wait ends in `NV_ERR_TIMEOUT` (`0x65`; `kernel_gsp.c:1814-1820`,
  `:1648-1658`); a reply cut short times out (`0x65`).
- `wait_for_rm_init_done` times out without `GSP_INIT_DONE` and returns the `rpc_result` that
  `GSP_INIT_DONE` carries. Same as stock `kgspWaitForRmInitDone_IMPL` (`kernel_gsp.c:5266-5273`).

### What is NOT modelled

- Real GSP-RM behaviour. Statuses, reply sizes and ordering are chosen by the test; they only
  exist on hardware. A passing test means the driver handles that wire behaviour, not that
  GSP-RM produces it.
- Timing. Stock's 1 s command-queue timeout is wall-clock time (`gpuSetTimeout`); master counts the
  time it spends in `delay_us` (10 µs steps) and not the register reads between them, and the model
  advances its clock only on `delay_us`. Stock's retry log throttling (`txBufferFull`) is not
  reproduced.
- Status elements stock reads differently and master still refuses with its own `0x2f` without
  consuming them: an element count past the queued pages (stock reads it three times with
  `NV_ERR_NOT_READY`, then fails to mark it consumed and returns `NV_ERR_GENERIC` without advancing
  its receive counter), an element count of 0 (stock checks the first page as the whole element and
  marks zero pages consumed), an RPC header whose version or signature is wrong (stock's queue does not
  check these), and an RPC length out of range (stock checks it after the checksum and sequence,
  returns `NV_ERR_INVALID_PARAM_STRUCT` and consumes the element). These are outside the tested
  faults and were left as they are.
- The kernel's `GspRpcEngine` (`gsp_bringup`) reassembles replies with its own loop: it skips late
  replies of timed-out requests but still refuses any other message that does not match the
  awaited function and sequence with `0x25`, where stock drops it and keeps waiting. Its tests run
  the 620 path (`DEFAULT_GSP_ABI`), so the R580 element changes above are not exercised there.
- The 620 MCTP+NVDM element on the same rings (`send_rpc_620`, `recv_rpc_620`,
  `send_rpc_fragmented_620`), which `gsp_bringup` uses when `gsp_abi` is 620. The element has
  no checksum (`unpack_message_620`) and no `seqNum`; a full command ring still refuses the RPC
  at once with master's `0x1a`, which was not checked against a 620 binary.
- The kernel crate: `gsp_bringup::GspRpcEngine`, DMA allocation and coherency, session
  teardown, interrupts, timing, the CPU sequencer and boot (`execute_gsp_boot`), and the GA10x
  runtime's own queues (`ga10x*.rs`). Their GMCAPI-generation queue library and GMCAPI/NVKV exchange are
  checked separately, in two steps:
  - *Generated reference vectors.* The oracle tools (`tools/oracle_gmc_*.py`, `tools/gmc_facts.py`) compile
    NVIDIA's sources of a release (`msgq.c`, the GMCAPI dispatch, the NVKV and static-info code, the HS-binary
    loader) and record their behaviour as `src/nvidia/src/profile/v<release>/vectors/*.rs`.
    `tools/driver_profile.py add` generates them for each profile's release (`docs/DRIVER_PROFILES.md`). They
    are data only: generating them for a release tests nothing by itself.
  - *Rust test coverage* (`cargo test -p nv-rs-core gmc`, `cargo test -p nv-rs-core nvkv`):
    - every profile (615.71.09, 620.85.02, 621.73.03, through `profile::with_profiles!`): the GMCAPI event and
      drain steps of `vectors/gmcapi.rs` (`gmcapi_events_and_drains_match_every_profile`) and the system-info
      calls of `vectors/sysinfo.rs` (the `gsp_gmc` tests), each replayed under its own profile;
    - **615.71.09** only (`profile/v615_71_09/vectors/`, included by path): the GMCAPI request steps
      (`gmcapi_matches_reference_trace`; 620.85.02 changed `gpuSendGmcRpc_KERNEL`, not ported yet) and the
      `msgq_gmc` and `nvkv` vectors.

## Fuzz / property tests

`src/nvidia/src/rmapi/fuzz_tests.rs` (seeded xorshift, no extra dependencies):

```sh
cd src/nvidia && cargo test -p nv-rs-core --lib fuzz_
NV_RS_FUZZ_ITERS=30 cargo test -p nv-rs-core --lib fuzz_   # random payloads per case (default 2); scales the codec rounds too
```

- **Control sweep**: every exported method of `control_table::METHODS` (plus unknown, null and
  deprecated-converter commands) goes through `ControlNode::prepare` + `execute` as
  `NV_ESC_RM_CONTROL`, on a client, device, subdevice and BinaryApi object of a modelled GV100.
  Sizes: declared, 0, declared±1, `MAX_PARAMS+1`; payloads zero / 0xff / random; random flags.
  Asserts: no panic, status defined (`< 0x80`, a `NV_WARN_*` in `0x1xxxx`, or `0xffff`),
  copy plan `<= MAX_PARAMS`, and an identical transcript hash for the same seed.
- Other tests: `execute` with a block of the wrong length is refused (no panic, a defined
  status other than OK), repeated calls do not regain OK after a refusal, oversized plans are
  capped.
- **Codec properties**: PTE encode/decode round trip and canonical decode (all architectures
  and page sizes), PDE/leaf-plan never panic, GSP message pack/unpack round trip plus
  single-bit corruption detection, RM control/alloc header round trips, and random-byte
  decoders that must not panic (CrashCat packets, the GA10x `GspStaticConfigInfo` parser
  `ga10x_gsp::parse_static_info`, the GMCAPI NVKV walker `nvkv::decode` and
  `gsp_gmc::decode_static_info`).
