# nv615: scope of moving the GA10x/Ada path from GSP-RM 580.178.04 to 615.71.09

Status 2026-12-02: analysis done; step 6 (oracle) and the first layouts of steps 3-4 implemented (see
"Progress" at the end). Branch `nv615`, based on the AD102 trial work
(`HANDOFF.md` section 0: RTX 4090 runs CUDA on nvidia_rs with GSP-RM 580.178.04, parity digests equal to stock).

## Sources

NVIDIA's open kernel modules, tags `580.178.04`, `615.71.09` and `620.70.06`
(`https://github.com/NVIDIA/open-gpu-kernel-modules`). For the GSP-RM transport, the boot handshake and the
userspace ABI these are the authoritative source: the kernel-side RM in them is the code that talks to the very
`gsp_*.bin` of the same release. This is the same evidence class the 620 work used (`tools/oracle_gsp_620.py`,
compiler-exact header probes). The 580 closed binaries (REA) remain the reference for anything the open modules
do not contain.

## Finding: 615 belongs to the 620 protocol generation, not to 580

| Area | 580.178.04 (what `ga10x_gsp.rs` speaks) | 615.71.09 | Evidence |
|---|---|---|---|
| Queue element framing | 48-byte element header with XOR checksum | MCTP transport header + NVDM type (`mctpMagic`, `mctpPayloadSize`, `mctpCreateTransportHeader`, `mctpCreateNvdmHeader`); no checksum | `src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c:49,501-523` (615) vs `:477-519` (580) |
| System info to GSP | RPC 72 `GSP_SET_SYSTEM_INFO`, fixed `GspSystemInfo` struct (0x3a8) | RPC 72/73 marked deprecated; system info and registry are NVKV key/value buffers (`NVGMC_SI_*`) sent through GMCAPI | `rpc_global_enums.h`; `kernel_gsp.c:4894-5040` (`_kgspEncodePackedRegistryKeys`, NVKV system info) |
| Boot handshake | `GSP_INIT_DONE` event after booter-load | GMCAPI commands (`GMCAPI_CMD_GSP_INIT`, `GSP_RESUME_DONE`), GSP-initiated `GSP_LOAD_EXEC_GENERIC_BOOTLOADER` (0x1026) / `GSP_LOAD_EXEC_HS_BINARY` (0x1027) events served by `gmcapiLoadAndExec*` | `kernel_gsp.c:500-549,1989-2009,3298-3304,5221-5334`; `rpc_global_enums.h` |
| RPC function numbers | 0..228 | unchanged 0..228, three appended (229-231) | `rpc_global_enums.h` |
| Events | up to 0x1023 | `NVLINK_ABM_FABRIC_HEALTH_MASK_UPDATE` moved 0x1023 -> 0x102d, ten inserted | `rpc_global_enums.h` |
| `GspStaticConfigInfo` | layout used by `ga10x_gsp.rs` `static_info` (0x700, offsets 0x18..0x6c8) | fields removed (ecid*, grCapsBits, fbio/fbp masks, unicode name, displayless params) and added (pdi, vbios revisions, CMP SKU, bus-reset, PCIe power...) | `gsp_static_config.h` diff |
| `GspFwWprMeta` | as in 580 | 33 lines changed (615 -> 620: 1 line) | `gsp_fw_wpr_meta.h` |
| Booter / FWSEC | as in 580 | `kernel_gsp_booter.c`, `kernel_gsp_fwsec.c`, `arch/ada/kernel_gsp_ad102.c` unchanged | file diff = 0 lines |

Size of the change in the reference code: `kernel_gsp.c` 3787 changed lines of 7886, `message_queue_cpu.c` 309 of
822, `arch/turing/kernel_gsp_tu102.c` (boot sequence shared by TU10x..AD10x) 622 of 1392.

## Userspace ABI (libcuda / NVML / nvidia-smi 615.71.09 against nvidia_rs)

| Interface | Change 580 -> 615 |
|---|---|
| `nv-ioctl.h` / `nv-ioctl-numbers.h` (escapes) | 4 / 14 lines |
| `nvos.h` (RM alloc/control/map parameters) | 76 lines |
| `uvm_ioctl.h` (UVM ioctl structs) | 272 lines |
| `sdk/nvidia/inc/ctrl/*` (RM control parameters) | 89 files differ |
| `sdk/nvidia/inc/class/*` (class allocation parameters) | 73 files differ |

nvidia_rs's control/class tables are generated for 580.178.04 (plus the R620 resized controls). Each changed
control or class that 615 userspace uses needs its 615 size and layout; most controls are forwarded to GSP-RM, so
only the size check and the kernel-side handled ones matter.

## What the port consists of

1. **Firmware set** for 615: `gsp_ga10x.bin` 615.71.09 (the user's install has it), and the AD102 boot ucode from
   the 615 `kernel-open` RM object (`tools/extract_gsp_boot_ucode.py --suffix 615`; the booter sources are
   unchanged, so the same symbols are expected).
2. **Transport:** MCTP/NVDM element framing in the GA10x path. Core code for the 620 framing exists
   (`gsp_rpc.rs` `GmcApiHeader`, `gsp_transport.rs` `send_rpc_fragmented_620` / `recv_rpc_620`) but was never run on
   silicon; it has to be checked against the 615 headers field by field.
3. **Boot handshake:** GMCAPI `GSP_INIT`, NVKV-encoded system info and registry (new encoder: `nvkv.h`,
   `gmcapi_system_info.h`), and serving the GSP's load/exec requests for the generic bootloader and HS binaries.
4. **Static info and the RM objects the kernel side allocates** (`ga10x.rs`, `ga10x_mem.rs`, `ga10x_objects.rs`,
   `ga10x_events.rs`): new `GspStaticConfigInfo` offsets, class/control parameter layouts of 615.
5. **Userspace ABI:** escape structs, `nvos.h`, UVM ioctls, control/class size tables for 615.
6. **Oracle:** a `tools/oracle_gsp_615.py` in the style of `oracle_gsp_620.py` that compiles probes against the 615
   headers and checks every constant and offset the Rust side uses; unit tests per encoder (NVKV, MCTP, GMCAPI).
7. **Hardware trials** with `tools/ada_single_gpu_trial.sh` adapted to 615 (firmware paths, `driver_version`,
   615 userspace instead of an extracted 580 one).

## Assessment

This is a new transport and boot protocol plus a userspace ABI update, not a table refresh. Steps 1, 2, 6 and the
encoders of step 3 can be built and verified offline against the headers; the boot handshake (step 3) can only be
proven on silicon, and every hardware iteration costs one blind test boot on the user's machine. A realistic order:
oracle and encoders first (offline, verifiable), then a boot-only trial (GSP-RM 615 up, static info), then RMAPI and
UVM for `nvidia-smi`, then CUDA.

Display output (the later goal) is a separate project on either release: nvidia_rs has no live display path on
Ada yet (`docs/PARITY_AND_UNLOCKS.md`: display-attached silicon unvalidated).

## Progress

- `tools/oracle_gsp_615.py`: compiles a probe against the 615.71.09 tree with the flags of its own
  `src/nvidia/Makefile` and the include prelude of `message_queue_cpu.c`; 101 checks, all passing:
  - the 620 constants in `gsp_rpc.rs` (MCTP magic, transport/NVDM headers, element header sizes, GMCAPI header and
    command IDs) equal the 615 headers, so the 620 framing code is the base for the GA10x transport;
  - the RPC function and event numbers the GA10x path uses are unchanged in 615;
  - every constant of `src/nvidia/src/gpu/gsp_615.rs` equals its header fact (`offsetof`/`sizeof`/`#define`) or,
    for values local to `_getMsgQueueParams`, the source text.
  A deliberately wrong `FB_LENGTH` and queue size were both reported (negative check).
- `src/nvidia/src/gpu/gsp_615.rs`: 615 `GSP_ARGUMENTS_CACHED` writer (`kgspPopulateGspRmInitArgs_IMPL`, normal
  boot, no CC), RM queue parameters and page-table sizing (`_getMsgQueueParams`); unit tests. Not yet used by
  the kernel path.
- **Correction:** on the native path 615 no longer sends `GspStaticConfigInfo` as a struct. `kgspSendInitRpcs_IMPL`
  (`kernel_gsp.c:5318`) sends `GMCAPI_CMD_GSP_INIT` with the NVKV-encoded system info and receives the static info
  as NVKV (`_kgspDecodeGspStaticInfo`, `kernel_gsp.c:7864`); `rpcGetGspStaticInfo` remains only on the vGPU path.
  The struct offsets below are RM-internal and were removed from `gsp_615.rs` again.

Layout changes 580 -> 615 found so far that the GA10x path must follow:

| | 580.178.04 (current `ga10x_gsp.rs`) | 615.71.09 |
|---|---|---|
| queue element header | 48 bytes, XOR checksum | 24 bytes MCTP/NVDM (40 with CC) |
| `GSP_ARGUMENTS_CACHED` | queue arguments at offset 0 | `magic` "GSP ", `size`, `flags` first; queue arguments at 16 with element size/alignment fields |
| static info | `GET_GSP_STATIC_INFO` RPC, `GspStaticConfigInfo` struct (0x700 bytes) | NVKV response of GMCAPI `GSP_INIT` (the RM-internal struct is 0x648 bytes) |

- `src/nvidia/src/gpu/nvkv.rs`: NVKV encoder (all `nvkvSet*` helpers, including the "advance the index even
  when it does not fit" behaviour) and decoder (`nvkvDecode`, `OutOfRange` / `InvalidCommand`). Checked word for
  word against NVIDIA's compiled 615.71.09 `nvkv.h`/`nvkv.c` by `tools/oracle_nvkv_615.py`, which records the
  reference outputs in `nvkv_vectors.rs` (28 encodes, an overflowing encode, 4 decodes); `nvkv_tests.rs` replays
  the same script.

- `src/nvidia/src/gpu/nvgmc_keys.rs`, generated by `tools/generate_nvgmc_615.py` from the four GMCAPI key headers
  (`NVGMC_SI_*` system info/registry, `NVGMC_SC_*` static config; values and `hi:lo` fields), `--check` mode.
- `gsp_615.rs` `encode_system_info`: `_kgspEncodeSystemInfo` + `_kgspEncodePackedRegistryKeys` (the NVKV payload
  of `GMCAPI_CMD_GSP_INIT`), every source value as an input field. `tools/oracle_sysinfo_615.py` extracts the
  reference's 42 `NVKV_SET_*` calls in source order (registry calls spliced in at their call site) into
  `gsp_615_sysinfo_vectors.rs`; the Rust encoder with every optional section present produces the same opcode,
  key and count sequence. Registry rules (skip zero-length and >4096-byte binary values, name limit 256) and the
  buffer-too-small result are tested.

- `gsp_615.rs` `decode_static_info`: `_kgspDecodeGspStaticInfo` / `_kgspStaticInfoKeyHandler` (the NVKV answer
  to `GSP_INIT` into the `GspStaticConfigInfo` fields, at the reference field widths) with the engine-type
  translation `gpuGetRmEngineTypeCapsFromGMCEngineIdMasks`; `nvgmc_keys.rs` `engine::GMC_TO_RM` is
  `_NV_ENGINE_MAPPINGS` evaluated by the compiler. RM_ENGINE_TYPE numbering is identical in 580.178.04 and
  615.71.09 (all 84 values compared), so existing `engineCaps` consumers stay valid.
  `tools/oracle_static_info_615.py` compiles NVIDIA's handler, the engine translation, `nvkvDecode` and
  `portStringCopy` from the 615 source text (only the RM context is stubbed) and runs 7 cases (typical answer,
  too many regions, region index out of range, wrong value type, long strings, field truncation, scalar with an
  index); the Rust decoder reproduces status and all ~190 fields of every case. A deliberately swapped field is
  reported (negative check).

- `src/nvidia/src/gpu/msgq615.rs`, queue layer: the 615 `msgq.c` (`msgqTxCreate`, `msgqRxLink` with all its error
  codes, free space / pending / available including the register-reset recovery, write/read buffer, submit,
  consume) with head and tail in the GSP registers (`gsp_queue_head/tail`, `gsp_msgq_head/tail`).
  `tools/oracle_msgq_615.py` compiles NVIDIA's `msgq.c` against a logging register file and runs a two-ended
  script (creation, every link error, full ring, wrap-around, register reset); `msgq615_tests.rs` produces the
  identical 112-line trace of results and register accesses. A changed comparison was reported (negative check).
- `msgq615.rs`, element layer: `send_command` / `receive_status` = `GspMsgQueueSendCommand` /
  `GspMsgQueueReceiveStatus` without CC (MCTP/NVDM header, whole-element copies, per-element wait with timeout,
  `SEEN` marking, up to 16 stale records skipped, 3 retries, the elements of the last attempt consumed at exit).
  `tools/oracle_msgq_elem_615.py` cuts both functions and the `GSP_MSG_QUEUE_ELEMENT`/`MESSAGE_QUEUE_INFO`
  definitions out of the 615 source and runs them over the real `msgq.c`: every send size class (1 element,
  exactly 1, 2, maximum, one byte over), a full command ring with timeout, both rings wrapping, and status records
  with each header defect (size below/above the limits, MCTP version, vendor, magic), stale records (one and two
  elements, 17 in a row), and a record whose last element is missing. Results, register accesses, timeout checks,
  the elements GSP reads and hashes of both stores after every step (346 lines) match. Four mutations (stale-skip
  retry budget, `nvdmPayloadSize`, the `SEEN` write, the element count of the stale-skip consume) are each
  reported; the last one only after a two-element stale record was added to the script.
  Not yet used by the kernel path.

- `gsp_615.rs`, GMCAPI layer: `stage_gmc_request` (`gpuSendGmcRpc_KERNEL` up to `kgspSendRpc`: `GMCAPI_HEADER`
  with the RPC sequence counter, `max_response_size`, request limit `maxRpcSize - 40`), `classify_status_record`
  (`_kgspRpcDrainOneEvent`: awaited RPC by function + sequence, awaited GMCAPI by command ID + sequence except
  for `expectedFunc == 0`, RM RPC events, GMCAPI events, other NVDM types dropped), `finish_gmc_response`
  (oversized answer = `NV_ERR_GMCAPI_INTERNAL_RM_ERROR`, error status = no data) and `check_gmc_event`
  (`gmcapiDispatch` for an event: command 0, unknown ID, request too small, output that does not fit, kernel-side
  vs. GSP-side command), plus `HsBinaryParams` (`GspLoadExecHsBinaryParams`). `nvgmc_keys.rs` gains
  `gmcapi::TABLE`, `gmcapi_table.h` expanded by the compiler (ID, kernel/physical, request/response size, flags).
  `tools/oracle_gmcapi_615.py` compiles the three reference functions with logging stubs and runs every table
  entry as an event at five request sizes, unknown IDs, requests at and over the limit, error and oversized
  answers, and 14 matching cases; the Rust replay produces the same 356-line log. Six mutations (each check and
  match rule) are reported. `oracle_gsp_615.py` now also checks the `GspLoadExecHsBinaryParams` offsets, the
  GMCAPI status codes, `maxRpcSize`, `FLCN_DMEM_VA_INVALID` and the 48 KiB `GSP_INIT` answer limit (110 checks;
  a deliberately wrong offset was reported).
  Not yet used by the kernel path.

## 615 boot flow on AD10x (read call by call, 2026-12-02)

`kgspBootstrap_TU102` (shared by TU10x..AD10x) is unchanged up to Booter Load: scrubber, FWSEC-FRTS, reset into
RISC-V, LibOS boot args, Booter Load, `FALCON_OS`, RISC-V active check. Then, for a normal boot:

| | 580.178.04 | 615.71.09 |
|---|---|---|
| before boot | `GSP_SET_SYSTEM_INFO` (72) and `SET_REGISTRY` (73) queued in the command queue | nothing queued (both RPCs deprecated) |
| after Booter Load | link the status queue, wait for event `GSP_INIT_DONE` | link the status queue (`GspStatusQueueInit`), then `kgspSendInitRpcs`: GMCAPI `GSP_INIT` (NVDM type `GMCAPI`, `GMCAPI_HEADER` + NVKV system info + registry, `max_response_size` 48 KiB), answer = NVKV static info |
| static info | RPC `GET_GSP_STATIC_INFO` (65), struct | decoded from the `GSP_INIT` answer (`decode_static_info`) |
| queue pointers | `writePtr` / `readPtr` in the shared-memory queue headers (`rxHdrOff`) | GSP registers `NV_PGSP_QUEUE_HEAD/TAIL(0)` (0x110c00/0x110c04, command queue) and `NV_PGSP_MSGQ_HEAD/TAIL(0)` (status queue) via `gpuGetGspMsgQueueRegisters_TU102`; `msgqTxHeader` has no `writePtr`/`rxHdrOff`, `entryOff = align(32, 1 << entryAlign)` |
| element framing | 48-byte header, XOR checksum, `seqNum`, `elemCount` | 24-byte MCTP/NVDM header (shared 620 code, oracle-checked) |
| GSP -> CPU requests | - | GMCAPI events on the status queue, dispatched locally while waiting: on AD10x `EXEC_HS_BINARY` is live (`kgspLoadAndExecuteHsBinary_GA102`: wait for GSP processor suspend, falcon reset, DMA IMEM/DMEM from the given physical addresses, PKC params, `MAILBOX0 = NOT_STARTED`, `BOOTVEC`, start, wait for halt, `kgspExecuteCoreResume`); `EXEC_GENERIC_BOOTLOADER` is TU102/GA100 only |
| response matching | RPC function + sequence | GMCAPI: command ID + `GMCAPI_HEADER.sequence` (from the RPC sequence counter), response flag set |

## Kernel-side RM on 615 (step 1 of the RM port, 2026-12-02)

`tools/diff_rm_layouts_615.py` compiles both trees with `-g` and compares `ptype /o` of every RM structure the GA10x
kernel side sends (RPC payloads, control parameters, alloc parameters) plus their command numbers:

| structure | 580 -> 615 | where |
|---|---|---|
| RPC header, `rpc_gsp_rm_alloc_v03_00`, `rpc_gsp_rm_control_v03_00`, `rpc_free_v03_00` | same (the RPC transport is MCTP/NVDM `RM_RPC`) | all |
| `NV2080_CTRL_INTERNAL_STATIC_KGR_GET_INFO_PARAMS` (0x20800a2a) | 3712 -> 4032 bytes (`infoList` 58 -> 63; index 0x2c unchanged) | `boot_rm` |
| `NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS` (0x20801112) | entry 100 -> 104 bytes (`engineData` 16 -> 17, `IS_PREEMPTABLE` at 15; indices 2/3 unchanged) | `boot_rm` |
| context buffers info, PDB properties, interrupt table, VA space PDEs, CE fault buffer, promote/evict ctx, stop channel, page directory | same | `boot_rm`, events, objects |
| `NV2080_CTRL_GR_GET_INFO_V2_PARAMS` (0x20801228) | 488 -> 528 bytes (`grInfoList` 58 -> 63) | route (step 2) |
| `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` | 20 -> 28 bytes (`reserved`, `internalFlags`) | objects/route (step 2) |
| `NV_CHANNEL_ALLOC_PARAMS` | 368 -> 376 bytes (`hHandleVASpace` inserted at 32, everything after moves) | objects/route (step 2) |
| root, device, subdevice, context share, VA space, memory alloc parameters | same | |

Implemented for 615: RM RPCs over the 615 queues (`rpc_615`), the static info from the `GSP_INIT` answer mapped to
the kernel side's form (`static_info_for_ga10x`, equal to the 580 parser on an equivalent struct), and the two
`boot_rm` layouts (`rm_layout`, checked by `oracle_gsp_615.py`). In 615 mode `boot_rm` runs in full, then everything
is unloaded again (trial 615-3).

## 580 -> 615 boot path, function by function (AD10x, normal boot, 2026-12-02)

Compared in the open kernel modules at tags 580.178.04 and 615.71.09 (`src/kernel/gpu/gsp/`, `message_queue_cpu.c`,
`gsp_fw_wpr_meta.h`, `gsp_fw_heap.h`, `gsp_init_args.h`, `osinit.c`):

| item | result |
|---|---|
| AD102 boot ucode (bootloader, Booter Load/Unload, scrubber) | **byte-identical**: `tools/extract_gsp_boot_ucode.py` on the compiled 615 `g_bindata.c` gives the same four files as the pinned 580 set (the extractor now strips the NvU64 alignment padding of 615 bindata items) |
| `kgspExecuteBooterLoad_TU102`, `kgspExecuteBooterUnloadIfNeeded_TU102`, `kgspExecuteScrubberIfNeeded_AD102`, `kgspGetFrtsSize_TU102`, `kgspGetPrescrubbedTopFbSize_TU102`, `kgspGetFwHeapSize_IMPL` | identical |
| `_kgspCalculateFwHeapSize` | same result on Ada (only Hopper+/vGPU constants changed) |
| `kgspGetWprEndMargin` | 0 on a first boot in both (no override, `bootAttempts == 0`) |
| `kgspPopulateWprMeta_TU102` | same values; the former `padding[2]` is `pagingConfig` (default registry value 0) |
| `kgspExecuteHsFalcon_GA102` | PKC register writes moved into `_kgspSetupPkcParams`, same writes |
| CPU sequencer (`GSP_RUN_CPU_SEQUENCER`, `kgspExecuteSequencerBuffer`) | **removed**; GSP-RM asks for HS binaries through GMCAPI `EXEC_HS_BINARY` instead |
| GSP-RM firmware | **two files**: `gsp_ga10x.bin` and `ucodes_ga10x.bin` (`RmFetchGspRmImages`: both required on AD10x); the second goes to GSP-RM as a radix3 table in `GSP_ARGUMENTS_CACHED.bindataArgs` (`radix3`, `size`) and is freed after `GSP_INIT` |
| queues | one shared block: page table (129 entries, one page), command queue 256 KiB, status queue 256 KiB; `msgqTxCreate` on the command queue with `NV_PGSP_QUEUE_HEAD/TAIL(0)`; after Booter Load `GspStatusQueueInit` retries `msgqRxLink` on the status queue (`NV_PGSP_MSGQ_HEAD/TAIL(0)`) for up to 4 s |
| init | `kgspSendInitRpcs`: GMCAPI `GSP_INIT` replaces waiting for `GSP_INIT_DONE` |
| unload | `kgspUnloadRm_IMPL`: GMCAPI `GSP_SUSPEND` (`flags` 0 for a normal unload, fire-and-forget), wait for `MAILBOX0 & 0x80000000` while handling events, then `kgspTeardown_TU102` (GSP reset, FWSEC-SB, Booter Unload) as before |
| LibOS logs | 615 adds `MNOC`, `ROOT` and `RM_STATE_MONITOR` buffers to the init/intr/RM logs; the GA10x path keeps the three logs it gives 580 (as nouveau does) - a risk to watch in trial 615-1 |

## Integration plan for the GA10x path (behind a 615 mode, 580 stays as it is)

1. Queue transport (`msgq.c` 615: register-based head/tail, new `msgqTxHeader`, `msgqRxLink`). **Done** (core,
   oracle-checked, see Progress).
2. MCTP element send/receive on that transport. **Done** (core, oracle-checked, see Progress).
3. Boot: 615 `GSP_ARGUMENTS_CACHED`, no pre-boot RPCs, `GSP_INIT` exchange with event handling (LibOS prints,
   `EXEC_HS_BINARY`; there is no CPU sequencer in 615), static info decoded. **Done as a boot-only mode**
   (`ga10x_gsp_rm=615`, `src/nvidia/kernel/ga10x_gsp.rs`): unloads again after `GSP_INIT` (`GSP_SUSPEND`); the
   kernel-side RM objects are not ported. `exec_hs_binary` is checked against the compiled
   `kgspLoadAndExecuteHsBinary_GA102` (`tools/oracle_hs_binary_615.py`).
4. Firmware set for 615: `gsp_ga10x.bin` and `ucodes_ga10x.bin` 615.71.09 from the installed driver; the AD102 boot
   ucode is identical to 580's. **Done**; `tools/ada_single_gpu_trial.sh` has `GSP_RM=615`.
5. Trials 615-1/615-2 (boot only): **615-2 passed on the RTX 4090** (GSP_INIT NV_OK with `EXEC_HS_BINARY` on the
   way, static info decoded, clean unload; 615-1 failed before the status queue with the 580 path's three LibOS log
   buffers). Next: the kernel-side RM objects (RM control/alloc parameters of 615), `nvidia-smi`, CUDA.

## Userspace interface (step 2): what changed 580 -> 615 (2026-12-02)

- **Escape ioctls:** all `NVOS*` RM API blocks and `nv_ioctl_*` structs (30 types) and the `NV_ESC_*` numbers are
  identical (`tools/diff_rm_layouts_615.py --set userspace`); only a VMware-only escape was added.
- **Control methods:** `tools/extract_nvoc_methods.py` compiles every `g_*_nvoc.c` of a tree and prints its
  `NVOC_EXPORTED_METHOD_DEF` arrays (methodId, paramSize, flags, accessRight). Validation on 580: of the 1283 controls
  that are both in the open source and in the closed `nv-kernel.o_binary` table the driver uses
  (`analysis/closed-driver-580/rmapi-userspace.json`), 1281 match in size, flags and access right; the closed build has
  ~810 more (internal, unnamed) and two config-dependent variants (0x2080270d GC6 entry, a 0x906f0102 flag variant).
- **580 -> 615 (open trees):** 1349 -> 1381 control ids; **92 added, 60 removed, 70 changed size, 10 changed only flags
  or access right**. Size changes include frequently used ones (`0x20800102` GPU_GET_INFO_V2 564 -> 580, `0x20801228`
  GR_GET_INFO_V2 488 -> 528, `0x20801112` device info 3212 -> 3340, `0x00801110` 488 -> 528, `0x104` 152 -> 156,
  `0x2080012f`, `0x2080019f`, `0x2080110e`, `0x2080121b`, `0x20803002`, ...). 615 is not 620: e.g. 0x20800102 is 588
  bytes on 620.73.04 (the driver's existing 620 exception list) and 580 on 615.71.09.
- **Plan:** a 615 control table = the closed 580 table with the open-source 580 -> 615 delta applied (closed-only
  controls keep their 580 values: no source for them); every control the kernel side interprets itself (not a plain
  pass-through to GSP-RM) checked against the changed list; class allocation parameters (channel, channel group
  changed); UVM ioctls for CUDA; `driver_version=615.71.09`; then the 615 mode keeps the GPU published.

## Step 2a: the 615 RM API for nvidia-smi (2026-12-02)

- **Stock 615 captures** ([O], installed 615.71.09 on the RTX 4090, LD_PRELOAD recorder: `nvidia-smi`, `-L`, `-q`, a
  basic CUDA program; kept privately, they hold the GPU UUID): 132 distinct RM controls, 21 allocation classes, the
  escapes `0xd2 0xd6 0xc8 0xc9 0xda 0xd7 0x4e 0x4f 0x5e 0xce 0xcf 0x27 0x29 0x2a 0x2b` and the UVM ioctls listed below.
  `CHECK_VERSION_STR` carries "615.71.09".
- **The plan above ("580 closed table + open-source delta") was not good enough.** 14 of the captured controls are
  closed-only (no source) and changed size in 615, some a lot (`0x20808536` 1812 -> 24532, `0x2080a612` 11680 ->
  54352, `0x2080a0a8` 19724 -> 32908). So the tables come from the closed 615 object instead:
  `tools/decode_rmapi_tables.py` decodes the resource list, every NVOC class definition (size, constructor, destructor,
  ancestry from the cast table) and every exported method array straight from `nv-kernel.o_binary` (ELF section bytes
  plus `.rela.*`). **Validated on 580.178.04:** it reproduces `analysis/closed-driver-580/rmapi-userspace.json`
  exactly (2105 methods with handler symbols, 279 resource records, 113 class definitions with ancestry) and the
  rights counts in `src/nvidia/src/resources.rs` (`--check-dossier`). [A]
- **615.71.09 object** (`NVIDIA-Linux-x86_64-615.71.09.run`, MD5 in its header checked, extracted without running
  it; `nv-kernel.o_binary` sha256 `56a870c6...919bc`): 2141 methods, 233 resource records (Maxwell/Pascal/Volta engine
  classes gone), 115 class definitions -> `analysis/closed-driver-615/rmapi-tables.json` ->
  `src/nvidia/src/rmapi/tables_615.rs` (`tools/generate_rmapi_tables_615.py`, `--check` in `make check`). Closed
  580 -> 615: 170 methods added, 133 removed, 197 changed. **Every one of the 129 table controls in the stock 615
  captures has exactly the captured `paramsSize` in this table** [O] vs [A] (`rmapi::abi` tests); the other 3
  (`0x101`, `0x20800802`, `0x20801802`) are deprecated-command converters outside the tables in both releases.
  Allocation parameter sizes changed: channels 368 -> 376, channel group 20 -> 28, `0x503b` 72 -> 88, `0xc572` 376
  -> 384 (step 2b).
- **Build identity** (`.rodata` of the 615 object; the `0x13e` handler `_nv020310rm` stores the changelist in both
  fields like 580's `_nv019691rm`, and the `0x101` converter `_nv013378rm` copies both like 580's `_nv012971rm`):
  "615.71.09", "rel/gpu_drv/r615/r616_69-202", branch "r616_69", "Private r616_69 rel/gpu_drv/r615/r616_69-202
  unknown", changelist 0x025164fa. Open point: the captured `0x101` reply has changelist 0 at +32 and 0x025164fa at
  +36, while the code stores the same value in both; not resolved (no effect on nvidia-smi).
- **Implementation:** `rmapi::abi` (580 default; 615 set at module load by `nv_rs_rmapi_set_rm_abi` when
  `ga10x_gsp_rm=615`): `control_info` and the object's method lookup use the 615 tables (the object's NVOC class is
  re-resolved through the 615 resource list by its external class: the event classes' NVOC ids differ), the 620
  extra-size list is off in 615 mode, `0x101`/`0x13e` and `CHECK_VERSION_STR` report the 615 identity
  (`driver_version` defaults to 615.71.09 in that mode; an explicit other value is kept). Allocation semantics stay
  on the 580 resource list in step 2a (the classes nvidia-smi allocates have identical sizes).
- **Kernel side:** in 615 mode the GPU stays published after `boot_rm`. Controls the kernel side converts or patches,
  checked against 615: `GR_GET_INFO` -> `GR_GET_INFO_V2` uses the 615 layout (63 entries, route info at +512, 528
  bytes; oracle-checked against the compiled 615 headers); FB_GET_INFO_V2 heap indices (0x09/0x12/0x16), engine type
  numbering (all 86 `NV2080_ENGINE_TYPE_*`), and the sizes of GET_ENGINES_V2, CE_GET_ALL_CAPS, BIOS/BUS info V2,
  time correlation, GET_PIDS/PID_INFO, ctx buffer size, work submit token and channel list are unchanged; the hwmon
  mirror of thermal/power/clock replies is off in 615 mode (its parsers read 580 layouts; `0x2080a613` grew 16916 ->
  79936). `0x0073010c` (DISP GET_ACTIVE, 16 -> 20: `staleSorIndex` appended) is answered natively without reading
  the layout, as on 580.
- **UVM** (`tools/diff_uvm_ioctls_615.py`, every ioctl number and `UVM_*_PARAMS` layout of both trees): 59 same, 9
  changed, 12 removed (sessions, range groups, MPS registration, system-wide atomics, RUN_TEST), 5 added (residency
  query, dma-buf import/map). nvidia-smi's (`INITIALIZE`, `MM_INITIALIZE`, `PAGEABLE_MEM_ACCESS`, `DEINITIALIZE`) are
  unchanged; of the basic CUDA program's, `UVM_FREE` (length dropped) and `UVM_UNREGISTER_CHANNEL` (GPU UUID dropped)
  changed (step 2b).
- **Not done yet (step 2b, CUDA):** 615 allocation sizes and layouts for channels / channel groups (and whatever the
  kernel side parses in them), the two UVM layouts, then the rest of the CUDA capture.

## Trial 615-4 and the open-kernel flavor (2026-12-02)

- **Result** (replacement-driver hardware execution, installed 615.71.09 userspace): `nvidia-smi`, `-L`, `-q` all
  rc 0 on GSP-RM 615 with the 615 RM API; see HANDOFF.md for the output and the ioctl comparison with stock.
- **Which RM the stock driver is:** the "Open Kernel Module" flavor. Its RM (`kernel-open/nvidia/nv-kernel.o_binary`,
  sha256 `cf9b2198...86a21`) is built with NVOC debug strings (`NVOC_CLASS_INFO.name`, `NVOC_EXPORTED_METHOD_DEF.func`),
  which `tools/decode_rmapi_tables.py` detects (open-kernel class-def layout). 1347 methods + 43 in ancestor-only
  classes, 223 resource records. Against the proprietary 615 flavor: 1334 common ids, all equal except `0x2080270d`
  (12 vs 20 bytes) and a flag variant of `0x906f0102`; 794 ids proprietary-only; 17 resource classes proprietary-only
  (0x72, 0x83df, 0x85b6, 0x90cf, 0x90e8, 0x91, 0x93, 0x95a1, 0xa082, 0xb297, 0xb6b9, 0xc1, 0xc310, 0xc572, 0xc58b,
  0xcbcb, 0xcbcc), 7 open-only (0xc87x).
- **Ancestor-only classes export methods too** (Memory, ProfilerBase): `objGetExportedMethodDef` walks every relative.
  The 580 dossier and `control_table.rs` lack these 63 methods (two of them were added to the 580 file by hand, which
  is why `generate_rmapi_tables.py --check` reports it stale); the 615 tables include them.
- **Resolved (from upstream PR QuixiAI/nvdriver#291's R620 work, checked against the 615 source and object):**
  the telemetry controls are GSS-legacy commands (bit 15 of the command). `_nv04ControlWithSecInfo` asks
  `RmDeprecatedGetControlHandler` first, which hands every such command to `RmGssLegacyRpcCmd`
  (rmapi_deprecated_control.c:95-122, rmapi_gss_legacy_control.c; identical in 615.71.09 and 620.70.06, called in the
  open-flavor object) before any export table is searched: administrator check for bits 15+14, size/pointer
  agreement, 2 MiB (32 MiB privileged) limit, then the block goes to GSP-RM as it is. Likewise `BinaryApi` (0x2081)
  and `BinaryApiPrivileged` (0x2082) override `resControl` and forward every non-NULL command
  (binary_api.c). So the proprietary-only merge is dropped: `tables_615.rs` is the open flavor alone (1390 methods,
  99 classes, 223 resources), and `rmapi::abi::{gss_legacy, gss_legacy_check, binary_api}` +
  `gsp_route::pass_through_615` implement the two forwards (never a 580 body; a block larger than one 615 RPC is
  NOT_SUPPORTED until continuation records are sent). Of the 132 captured commands: 25 GSS-legacy, 1 BinaryApi,
  3 deprecated converters, 103 table methods with exactly the captured size. Trial 615-4 showed why it matters:
  `0x2080a0a4` (67396 bytes, too large for one RPC) fell back to the 580 body and was answered with V100 data.
- **Open question (earlier text):** the stock open flavor answers 26 subdevice telemetry controls (0x208085xx, 0x208090xx,
  0x2080a0xx, 0x2080a6xx) that are in none of its tables and whose ids occur nowhere in the object; the forwarding
  path is not identified. nvidia_rs forwards them to GSP-RM, which gives the same observable result (status 0 with
  data). The device class list: stock builds it in the kernel RM; nvidia_rs passes GSP-RM's through.
- **Gaps for nvidia-smi parity:** display common 0x73, GPU shared data (0xde, RUSD polling), memory accounting
  (0x3d0f), GPU id info flags, the kernel-built class list.

## Upstream PR QuixiAI/nvdriver#291 (R620 Ada runtime): what it offers for 615 (2026-12-02)

Open PR (not merged): CUDA, PyTorch and nvidia-smi on an RTX 4090 with GSP-RM 620.70.06 under 620.73.04 userspace,
through a separate "R620 Ada runtime" in `kernel/gsp_bringup.rs` (not the GA10x path this branch extends). 615 is the
same protocol generation, so its findings are directly relevant; its code is not a drop-in. Taken so far: the
GSS-legacy and BinaryApi rules (above). Candidates for step 2b and the nvidia-smi gaps, each to be checked against
615 first: RUSD (class 0xde: shared page, `REQUEST_DATA_POLL` answered in CPU-RM when GSP-RM polls, 250 ms interval),
large control replies (continuation records), CPU-RM answers for BUS_GET_INFO_V2 and fabric probe info, the display
common 0x730102/0x730107 answers, the CUDA bring-up items (usermode window, GR/SM-order controls), and its R620 UVM
ioctl and channel allocation layouts.

## Step 2b: CUDA on the 615 interface (2026-12-02, offline)

- **Allocations** (stock 615 CUDA capture: 0x41, 0xcb33, 0x80, 0x2080, 0x2081, 0xc461, 0x90e6, 0xde, 0x90f1,
  0x50a0, 0x40, 0xa06c, 0x9067, 0x3e, 0xc56f, 0xc9c0, 0xc7b5, 0x79, 0x83de): parameter blocks compared with
  `tools/diff_rm_layouts_615.py --set kernel` (gdb `ptype /o` of both trees). Changed: `NV_CHANNEL_ALLOC_PARAMS`
  (376 bytes, `hHandleVASpace` at +0x20, unused anywhere in the 615 source: passed through) and
  `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` (28 bytes). 615's `kchannelConstruct_IMPL` adds a `subDeviceId` one-hot
  check; the rest of the CPU-side construction is unchanged for this path.
- **Implementation:** `rmapi::abi::parameter_size` (615 resource list in 615 mode), `gsp_615::rm_layout::ChannelAlloc`
  (580/615 offsets; 615 oracle-checked), used by `ga10x_objects::channel_alloc`, the golden channel and
  `gsp_route::channel`; TSG blocks are forwarded at their full 615 size.
- **UVM:** `uvm::ioctl::{ROUTES_615, REMOVED_615, route_in}` (checked against the 615 headers by
  `tools/diff_uvm_ioctls_615.py --check-rust`); `free_615` (615 `uvm_free(va_space, base)`), the 615
  `UVM_UNREGISTER_CHANNEL` layout; session/counter/event-queue and residency/dma-buf commands NOT_SUPPORTED (gap).
- **Controls the kernel side sends itself:** all compared 580 vs the 615 open-flavor table; differing ones are either
  ported (KGR info, device info, GR info V2) or GSS-legacy telemetry, which is off in 615 mode.
- **Not covered yet:** the device class list as stock builds it (GSP-RM's is passed through), RUSD (0xde polling),
  memory accounting (0x3d0f), the parity suite and benchmarks under 615.
