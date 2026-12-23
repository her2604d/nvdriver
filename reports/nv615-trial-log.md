# GSP-RM 615.71.09 on the RTX 4090: the `nv615` branch's trial log

Copied verbatim from `HANDOFF.md` section 0-615 of branch `nv615` (at `2b1bb50e`, plus the trial 615-9 item of `96f488ac`)
when its commits were ported onto master
as `nv615-renew` (2026-12-05). Git hashes below are `nv615`'s; file and symbol names are as they were there (since then:
`gpu/cpu_rm_info_615.rs` is `gpu/cpu_rm_info.rs`, master's `gpu/gmcapi.rs` is gone in favour of `nvkv`/`gsp_615`). The
current status is in `HANDOFF.md` section 0-615.

## Branch `nv615`: GSP-RM 615.71.09 boots on the RTX 4090 (nvidia-smi, CUDA, parity suite and benchmark run on 615, trial 615-8, 2026-12-03 UTC)

- **Trial 615-9 (2026-12-03 07:03 local, `run-20261203-070339`, git `2b1bb50`, replacement-driver hardware
  execution, installed 615.71.09 userspace, ECC off on both sides; the stock reference was recorded by `prepare` in
  the same mode): P1-a..d on silicon.** Every step rc 0 except the FB probe, machine healthy (taint 12288, no stuck
  task, clean sysrq restart). CUDA capture against the new stock capture: 579 vs 580 records, same order (only UVM
  0x46 not issued: pageable memory access). Now equal: 0x1f0, the device class list, CE caps, bus info, GPU info,
  0x2080012f and 0x90e60102 (those two were ECC artefacts of the old capture). Parity suite: every digest equal;
  differences `pageable_memory_access` (0 vs 1) and `total_mem` 25339887616 vs 25333661696, exactly the predicted
  0x5f0000 (was 414 MiB). Benchmark medians (stock -> nvidia_rs): HBM D2D 857.8 -> 918.6 GB/s, triad 846 -> 925,
  fp16 GEMM 168.4 -> 170.4 TFLOPS, fp32 54.2 -> 60.1, graph 51.6 -> 46.5 us, eager launch 4.22 -> 4.73 us,
  transformer 5.54 -> 5.77 ms, PCIe H2D 24.1 -> 20.6 GB/s, D2H 24.5 -> 15.7 GB/s. nvidia-smi -q: power draw N/A
  (stock 32.9 W average): RUSD, P1-e.
  Remaining CUDA field differences, worked off after the trial (offline):
  * GPU id flags 8 vs 9 (IN_USE): stock's `gpuIsInUse` also counts `externalKernelClientCount`, which
    `NV_ESC_ATTACH_GPUS_TO_FD` raises per attached GPU (`nvidia_dev_get`) until the file is closed; libcuda asks
    right after attaching. The node now keeps the attached GPU mask per file (`AttachedFd`), test
    `id_info_in_use_follows_attached_files`.
  * BUS_GET_PCI_BAR_INFO BAR 3 offset 0xf000 vs 0: the Linux open RM never sets `GPUATTACHARG.ioPhysAddr`, so
    GSP_INIT's `GPU_PHYS_IO_ADDR` is 0 on stock; the 615 system info now sends 0 too (boot input, 615 only).
  * The stock FB probe failed (device alloc 0x1f: the probe passed no NV0080 parameters; nvidia-smi passes a
    pointer with paramsSize 0) and on nvidia_rs (no /proc/driver/nvidia/version): fixed for the next prepare/run.
  * Left: FB_CAPS VIDMEM_ALLOCS_ARE_CLEARED (scrub on free, a feature), HOST_CAPS byte 2 0x40
    (EXPLICIT_CACHE_FLUSH_REQD set here, 0 on stock: to look at), 0x20801218 context buffer total 0x260b000 vs
    0x2a1a000 (stock sums every buffer `kgrctxGetCtxBufferInfo` lists, global ones included, with alignment
    padding), the first work-submit token 0x10010 vs 0x10006 (channel id allocation), 0x13a (P2P unlock); the rest
    are pointers and handles.
- **P1, the remaining 615 field differences against stock (offline, after 615-8, not yet on silicon).** Stock =
  the installed 615.71.09 open kernel module; each answer derived from its CPU-RM source, all under `ga10x_gsp_rm=615`
  only (580 mode unchanged):
  * P1-a (`ab0cd4d`): GPU id info flags IN_USE | BOOT_MASTER and sliStatus 0x41 (0x202/0x205).
  * P1-b (`ab0cd4d`): the device class list 0x800292 built as the open CPU-RM builds it (class DB generic + no-eng +
    eng, removal per engine instance, `gpu/class_list_615.rs`, `generate_class_db_615.py --check`).
  * P1-c (`09963c7`): system features 0x1f0 = 8 (IMEX channels 2048, no SLI bit); HEAP_SIZE / CUDA total memory
    = PMA total (`gpu/fb_heap_615.rs`: usable FB minus `memmgrCalcReservedFbSpaceHal_GM107`), 0x5f0000 short of
    stock 0x5e6010000 still unexplained: `tools/probe_fb_stats.py` (run by `prepare` on stock and by the 615 run)
    reads stock's reservation table to settle it.
  * P1-d: CE caps 0x20802a0a without nvdriver's SYSMEM_READ/WRITE (stock AD10x sets them only with a KernelNvlink:
    `kceAssignCeCaps_GP100`; stock e2 on the async CEs); BUS_GET_INFO(_V2) GPU/root/upstream/downstream/board link
    caps from config space (`kbifControlGetPCIEInfo`: the GPU's and the root port's raw LNKCAP, new C helper
    `nv_rs_ga10x_link_caps`) and COHERENT/NONCOHERENT_DMA_FLAGS 5; GPU_GET_INFO_V2 DMABUF_CAPABILITY 1
    (`gpu/cpu_rm_info_615.rs`). PCIE_GEN_INFO (0x2d, 0x313000 vs 0x303000) is GSP-RM's on stock too (runtime state).
  * Not changed, by design: 0x13a p2pCaps (0x67 for the GPU with itself): the PCIe P2P unlock (`force_p2p`,
    `docs/PARITY_AND_UNLOCKS.md`; stock gates GeForce through 0x20800ab8). `pageable_memory_access`: stock reports 1
    through kernel HMM, which nvdriver does not have; faking it breaks malloc-pointer kernels.
    VIDMEM_ALLOCS_ARE_CLEARED: stock scrubs video memory on free with a CE, nvdriver does not.
  * Probably ECC artefacts of the old stock capture (`cap615`, taken with ECC on): 0x2080012f, 0x90e60102 and the
    1536 MiB smaller TOTAL_RAM. `prepare` now records stock captures of `cuda_basic.py` and `nvidia-smi -q` in the
    card's current mode (`reference-capture-*.jsonl`, in the tarball) to confirm.
  * Open, next (P1-e): RUSD (0xde). Stock allocates one sysmem buffer per GPU, hands it to GSP-RM
    (`NV2080_CTRL_CMD_INTERNAL_INIT_USER_SHARED_DATA` 0x20800afe), maps it for every 0xde object and forwards the
    union of the objects' poll masks (0xde0001) as `INTERNAL_USER_SHARED_DATA_SET_DATA_POLL` (0x20800aff); GSP-RM then
    writes clocks, perf, memory, power, thermal and PCIe data into it. nvdriver gives each 0xde object its own zeroed
    16 KiB and answers 0xde0001 NOT_SUPPORTED, so NVML queries the telemetry itself ("power usage N/A"). Needs a boot,
    unload and mmap change, so its own trial.

- **Trial 615-4 (2026-12-02 19:45 local, `run-20261202-194545`, git `e8fdffe`, replacement-driver hardware execution
  with the INSTALLED 615.71.09 userspace): nvidia-smi 615 works against nvidia_rs on GSP-RM 615.** Machine healthy
  throughout (taint 12288, no stuck task, clean sysrq restart). `nvidia-smi`: "KMD Version: 615.71.09", RTX 4090,
  47 C, P0, 0 / 23028 MiB, cap 500 W, power usage N/A; `-L` with the UUID; `-q` 277 lines, all steps rc 0. Ioctl
  comparison with the stock 615 captures (same commands): 15/7, 45/15 and 95/43 controls with identical/different
  output (`-L`, plain, `-q`); differences, most of them environment (timestamps, heap use, processes):
  display class 0x73 refused (NOT_SUPPORTED; stock allocates it, so NVML falls back to BINAPI 0x2081 calls);
  0xde0001 (GPU shared data, RUSD) NOT_SUPPORTED where stock answers, so NVML issues the telemetry controls directly
  (probably the source of "power usage N/A"); 0x3d0f MEMACCT_GET_IMPL NOT_SUPPORTED (stock: impl 1, FALLBACK; a whole
  cgroup accounting feature, left as a gap); the device class list is GSP-RM's (16 classes stock does not list,
  12 it lists missing: stock's open-flavor kernel RM builds it itself); GPU id info flags 0 (stock IN_USE|BOOT_MASTER
  = 9, sliStatus 0x41); a few controls answered differently by the kernel side (0x208001a3, 0x20801322, 0x20808546,
  0x90e70113). Fixed after the trial (offline): see the next item.
- **Trial 615-8 (2026-12-03 00:30 local, `run-20261203-003051`, git `5e577fe`, replacement-driver hardware
  execution, installed 615.71.09 userspace, ECC off on both sides): parity suite and benchmark under GSP-RM 615.**
  Every step rc 0, machine healthy (taint 12288, no stuck task, clean sysrq restart). Parity suite against the stock
  615 reference recorded by `prepare` (same card, ECC off): passed, every digest equal (cuBLAS/cuBLASLt, cuFFT,
  cuRAND, cuSPARSE, cuSOLVER, NVRTC, graphs, VMM, IPC, multi-context, managed memory, textures/surfaces, kernels);
  differences only `pageable_memory_access` (0 here, 1 stock) and `total_mem` (24899616768 vs 25333661696 bytes,
  414 MiB less for CUDA). Benchmark, median of 3 (stock 615 -> nvidia_rs): HBM D2D 812.8 -> 918.2 GB/s, triad 842 ->
  925 GB/s, fp16 GEMM 172.7 -> 171.1 TFLOPS, fp32 GEMM 55.7 -> 60.1, CUDA graph 45.3 -> 45.6 us, eager launch 4.09 ->
  4.61 us, transformer fwd+bwd 5.46 -> 5.76 ms, PCIe H2D 23.9 -> 20.3 GB/s, D2H 24.6 -> 15.6 GB/s (bimodal: one run
  reached 23.4 / 22.9, the other two ~20 / ~15.5). Caveat: the stock reference runs in the normal boot (desktop
  possibly on the GPU), this one in the text-only test boot, so bandwidth/clock-bound numbers are not like for like.
  Open: PCIe D2H variance, eager launch +0.5 us, pageable memory access, the CUDA heap 414 MiB smaller, and the
  nvidia-smi/RM gaps listed under 615-4 and 615-7.
- **Trial 615-7 (2026-12-03 00:11 local, `run-20261203-001115`, git `a8a97dc`, replacement-driver hardware
  execution, installed 615.71.09 userspace): CUDA works on GSP-RM 615 with the 615 libcuda.** Machine healthy
  (taint 12288, no stuck task, clean sysrq restart). nvidia-smi, -L, -q rc 0; `cuda_basic.py`: cuInit, context,
  alloc, H2D/D2H, synchronize, free, destroy all 0, round trip matched. Ioctl comparison with the stock 615 CUDA
  capture: 582 of 583 records in the same order with the same commands; differences: 0x90e60102 NOT_SUPPORTED (stock
  0); UVM 0x46 (PAGEABLE_MEM_ACCESS_ON_GPU) not issued (libcuda skips it: pageable memory access 0 here, as on 580);
  output fields of 0x1f0 (system features 1 vs 8), 0x13a (one P2P matrix field), 0x20800102 (one entry 0 vs 1),
  0x20801823 (one index 0 vs 5), 0x20802a0a (CE caps), 0x202/0x205 (GPU id flags 0 vs IN_USE|BOOT_MASTER), the device
  class list (GSP-RM's), BAR1 (32 GiB window here, 256 MiB on stock). None blocks CUDA; to be worked off.
- **Merged master (78 upstream commits) after 615-7**, no conflicts; all offline gates green (1156 core tests,
  clippy, fmt, 580 RM API oracle, 615 oracle 136 checks, UVM routes, kernel build + object gate).
- **Next (trial 615-8):** `GSP_RM=615` now also runs the parity suite and the 3 perf runs after a matching CUDA
  round trip (CUDA 12 libraries of the suite on LD_LIBRARY_PATH, libcuda/NVML from the system), compared with the
  stock 615 reference `prepare` records. ECC should be off for both before comparing numbers.
- **580 regression check on nv615 (2026-12-03 00:03 local, `run-20261203-000341`, git `a8a97dc`, run without
  `GSP_RM=615`, i.e. 580 mode): all steps ran** (nvidia-smi, cuda_basic round trip, parity suite, 3 perf runs), machine
  healthy. Parity: every digest equal to the stock reference; the differences are the known ones of trial 2
  (`pageable_memory_access`, `total_mem`, CUDA driver version). Perf as in trial 2. The 615 changes leave the 580
  path intact. The 615 CUDA run with the GR_GET_INFO fix is still to do.
- **Trial 615-5 (2026-12-02 23:50 local, `run-20261202-235025`, git `c9b297e`, replacement-driver hardware
  execution, installed 615.71.09 userspace): nvidia-smi steps OK again; CUDA `cuInit` = 100 (NO_DEVICE).** Machine
  healthy (taint 12288, no stuck task, clean sysrq restart). The CUDA capture follows stock 615 ioctl for ioctl up to
  record 57, `GR_GET_INFO` (0x20801201) with 63 entries: INVALID_ARGUMENT here, NV_OK on stock; libcuda then gives
  the device up. Cause: the nested-list plan (`ControlNode::nested_plan`) and the native handler capped the list at
  0x3a (580's `NV2080_CTRL_GR_INFO_MAX_SIZE`); 615's is 0x3f (stock copies the list without a cap of its own,
  `embedded_param_copy.c`, the GR handler checks the maximum). Fixed: `rmapi::abi::gr_info_max_size()` (0x3a / 0x3f,
  the 615 value oracle-checked), test `gr_get_info_takes_63_entries_under_615`. Next run: the same trial.
- **Upstream master (68 new commits after c2a5dc8) not merged yet on purpose:** it merges cleanly, but adds an
  unconditional pre-GSP tensor speed-select register probe to the GA10x boot path and changes native answers in
  `rmapi/gpu.rs`; merged once CUDA runs under 615, so the next trial changes one thing only.
- **Step 2b (offline, for trial 615-5): CUDA with the installed 615.71.09 libcuda.** From the stock 615 CUDA
  capture: of the classes a CUDA context allocates only the channel (`NV_CHANNEL_ALLOC_PARAMS` 368 -> 376 bytes:
  `hHandleVASpace` inserted at +0x20, so +4 up to `hUserdMemory[]`, +8 from `userdOffset` on) and the channel group
  (20 -> 28: `reserved`, `internalFlags` appended) changed (`tools/diff_rm_layouts_615.py --set kernel`, every CUDA
  class compared). Copy-in sizes now come from the 615 resource list (`rmapi::abi::parameter_size`); the kernel side
  fills and reads channels through `gsp_615::rm_layout::{CHANNEL_ALLOC_580, CHANNEL_ALLOC_615}` (offsets oracle-checked
  against the 615 headers, 136 checks) in the user channel, the golden-context channel and the ChID write-back; 615's
  new `subDeviceId` one-hot check is applied. UVM (`tools/diff_uvm_ioctls_615.py --check-rust`, 61 routes):
  `ROUTES_615` (UVM_FREE 16 bytes, base only, the whole range goes as in 615's `uvm_free`; UVM_UNREGISTER_CHANNEL
  12 bytes, handles at +0/+4), the 12 commands 615 dropped unknown, the session/counter/event-queue commands and the
  new residency/dma-buf ones routed at 615 sizes and answered NOT_SUPPORTED (not ported). Every control the kernel
  side itself sends to GSP-RM compared 580 vs 615: only those already ported and the GSS-legacy telemetry (off in 615
  mode) differ. Trial script: `GSP_RM=615` adds `cuda_basic.py` (installed libcuda.so.1, checked to be 615.71.09)
  after the nvidia-smi steps. Evidence: [A]/[S] layouts and handlers from the 615 headers/source, [O] stock captures;
  no hardware run of this code yet.
- **GSS-legacy and BinaryApi forwards (offline, after 615-4, prompted by upstream PR #291):** the 615 RM forwards
  bit-15 commands and every command on BinaryApi objects to GSP-RM before any table lookup; implemented for 615 mode
  (`rmapi::abi`, `gsp_route::pass_through_615`), `tables_615.rs` now the open flavor alone. Fixes the 615-4 case where
  0x2080a0a4 (too large for one RPC) fell back to a 580 body. Details: reports/nv615-port-scope.md.
- **After 615-4: the stock 615 driver is the open-kernel flavor** ("NVIDIA UNIX Open Kernel Module ... 615.71.09
  Release Build"), whose RM object (`kernel-open/nvidia/nv-kernel.o_binary`) the decoder now reads too (it keeps the
  NVOC debug strings: class-def pointers +8, exported methods 40 bytes). `tables_615.rs` = open-flavor methods and
  resource list (223), including the exported methods of ancestor-only classes (Memory 0x41xxxx, ProfilerBase; the
  580 dossier and table lack those too, which is why 0x410110/0x410118 were added to the 580 table by hand), plus 795
  ids only the proprietary flavor has (the subdevice telemetry controls stock answered in the captures; how the open
  flavor forwards them, absent from its tables, is not identified). Build identity: changelistNumber 0, official
  0x025164fa (the open flavor's V2 handler; matches the captured 0x101 reply).
- **Step 2a (offline, for trial 615-4): the 615.71.09 RM API for nvidia-smi.** Control tables, class definitions and
  resource list decoded from the closed 615 `nv-kernel.o_binary` with `tools/decode_rmapi_tables.py` (the same decoder
  reproduces the 580 dossier exactly), generated into `rmapi/tables_615.rs`; all 129 table controls in the stock 615
  captures have exactly the captured sizes. `rmapi::abi` switches tables and build identity (615.71.09, changelist
  0x025164fa) when `ga10x_gsp_rm=615`; the GPU now stays published in 615 mode; GR_GET_INFO uses the 615 V2 layout;
  hwmon mirroring off in 615 mode. Trial script: `GSP_RM=615` runs the INSTALLED 615 `nvidia-smi`, `-L`, `-q` (first
  open recorded), no CUDA. Not done: CUDA (channel/TSG alloc layouts, `UVM_FREE`, `UVM_UNREGISTER_CHANNEL`: step 2b).
  Evidence: [A] tables from the closed object, [O] stock 615 captures; no hardware run of this code yet. Details:
  `reports/nv615-port-scope.md` "Step 2a". Gates: workspace tests, clippy, fmt, generator `--check`s, the 580 RM API
  oracle (`check_rmapi_binary.py` + `oracle_tests`), `oracle_gsp_615.py` (120 checks), kernel build + object gate
  (largest stack 1000 B, IBT enforced).
- **Trial 615-2 (2026-12-02 15:13 local, `run-20261202-151339`, git `cce7cb8`, replacement-driver hardware
  execution, boot-only): GSP-RM 615.71.09 up and answering.** Machine healthy throughout (taint 12288, no stuck task,
  clean sysrq restart). Booter Load as before; status queue linked 228 ms after Booter Load; `GSP_INIT` sent (568
  bytes NVKV system info); **GSP-RM asked for `EXEC_HS_BINARY`** (IMEM 0x4100 / DMEM 0x2500 bytes from FB, engine
  mask 0x400, ucode id 1), which ran and resumed the GSP core; `GSP_INIT` answered **NV_OK** 699 ms after Booter Load
  with 888 bytes of NVKV static info, decoded: "NVIDIA GeForce RTX 4090", 5 FB regions, `fb_length` 23028 MiB (the
  value stock `nvidia-smi` reports), BAR1/BAR2 PDE bases, internal client 0xc2000007 / device 0xabcd0080, engine caps
  0x30083e02 / 0x80044. Unload: `GSP_SUSPEND`, processor suspended (mailbox0 0x80000000), FWSEC-SB 0, Booter Unload
  0 with WPR2 released. Difference to 615-1: the full LibOS 3 log region set and the RM state monitor buffer (which of
  the two GSP-RM 615 needs is not isolated). Evidence category: replacement-driver hardware execution, boot path only.
- **Trial 615-3 (2026-12-02 18:55 local, `run-20261202-185517`, git `2c384c1`, replacement-driver hardware
  execution): kernel-side RM up on GSP-RM 615.** Machine healthy (taint 12288, no stuck task, clean sysrq restart).
  Boot as in 615-2 (status queue 228 ms, `EXEC_HS_BINARY`, `GSP_INIT` NV_OK 701 ms). Then over 615 RM RPCs: static
  info (heap 0x5be0000..0x59242ffff, BAR1 root 0x59376d000, internal client/device/subdevice 0xc2000007 / 0xabcd0080
  / 0xabcd2080), heap split (client VRAM up to 0x5723fffff), BAR1 identity window (check passed), GR0 context buffers
  0x237000 / 0x18700 / 0x6000 / 0x10000, runlists GR0 0 / CE2 1 / CE3 2, events (vectors 0 / 7 / 8) - all equal to
  trial 2 on 580 except the larger client heap (615 reserves about 84 MiB less). Unload clean (events stopped,
  `GSP_SUSPEND`, FWSEC-SB 0, Booter Unload 0, WPR2 released).
- **Step 1 of the RM port (offline, for trial 615-3):** RM RPCs (GSP_RM_ALLOC/CONTROL/FREE, unchanged payloads)
  over the 615 queues; static info from `GSP_INIT`; `boot_rm` with the two changed control layouts (KGR info 4032 bytes,
  device info entries 104 bytes); in 615 mode `boot_rm` (heap split, BAR1 identity window, GR buffers, device info,
  events) runs in full, then everything is unloaded. Layout survey: `tools/diff_rm_layouts_615.py` (channel and
  channel-group alloc and GR info V2 changed too: step 2).
- **Next (after 615-3, done offline as step 2a above):** the 615 userspace ABI for `nvidia-smi`, then CUDA (2b).
- **Trial 615-1 (2026-12-02 14:58 local, `run-20261202-145859`, git `9948e0b`, replacement-driver hardware
  execution, boot-only):** machine healthy throughout (taint 12288 unchanged, no stuck task, clean sysrq restart).
  Everything up to Booter Load as on 580: VBIOS/FWSEC, `gsp_ga10x.bin` 615 (0x19be000 bytes, 13 runs),
  `ucodes_ga10x.bin` (0x3784e00 bytes, 28 runs), queues (msgCount 63, entryOff 0x1000), WPR2, FWSEC-FRTS (error 0),
  scrubber, Booter Load (mbox0 0), RISC-V active. **GSP-RM never created its status queue** within 4 s (peer header
  all zero, `msgqRxLink` -7); GSP `MAILBOX0` = 0xcb (the LibOS address we wrote was replaced; 0xcb is no LibOS,
  NV_STATUS or falcon code), SEC2 mailbox0 0, `0x1180f8` = 0x11000000. Unload clean: FWSEC-SB 0, Booter Unload
  (WPR2 released). The one-boot guard refused the second open as intended. Not captured: CrashCat wayfinder, LibOS
  logs.
- **Changes for trial 615-2:** the 615 mode now maps NVIDIA's full LibOS 3 region set for AD10x (`LOGINIT`,
  `LOGINTR`, `LOGRM`, `LOGMNOC`, `LOGDBG` 64 KiB, `LOGROOT`, `LOGRMON` 4 KiB, `LOGKRNL` 64 KiB; buffer word 1 = its
  own address as in `_setupLogBufferBaremetal`; `LOGRMON` is new in 615), allocates the 4 KiB RM state monitor buffer
  (`rmStateMonitorBufferArgs`, new in 615), and on failure dumps the GSP mailboxes, `DEBUGINFO` (CrashCat wayfinder,
  0xdead signature), the four falcon scratch groups and the start of every LibOS log buffer.
- **Why:** the user's machine runs NVIDIA 615.71.09; 615 belongs to the 620 protocol generation (MCTP/NVDM queue
  elements, GMCAPI `GSP_INIT` with NVKV system/static info, queue pointers in GSP registers). Scope, the 580 -> 615
  function-by-function comparison and the integration plan: `reports/nv615-port-scope.md`.
- **Offline, oracle-checked against NVIDIA's 615.71.09 C compiled from the open kernel modules (`[A]`/`[E]`, no
  hardware):** `msgq615.rs` (msgq.c, element send/receive), `nvkv.rs`, `gsp_615.rs` (GSP_ARGUMENTS_CACHED, system-info
  encoder, static-info decoder, GMCAPI request/response/event layer, `EXEC_HS_BINARY` handler), `nvgmc_keys.rs`
  (generated). Tools: `tools/oracle_*_615.py`, `tools/generate_nvgmc_615.py` (all with `--check`; need
  `OPEN_GPU_ROOT_615`).
- **Kernel:** module parameter `ga10x_gsp_rm=615` (default 580, unchanged path): AD10x only; loads
  `nvidia/615.71.09/{gsp,ucodes}_ga10x.bin` (the installed 615 driver provides them), 615 queues and GSP arguments, no
  pre-boot RPCs, status-queue link, GMCAPI `GSP_INIT`, static info logged, then unload (`GSP_SUSPEND`, FWSEC-SB,
  Booter Unload) and the open is refused (EOPNOTSUPP). At most one boot per module load. Kernel-object gate green
  (largest frame 1000 B, IBT enforced).
- **AD102 boot ucode of 615 = 580** (byte-identical bootloader, Booter Load/Unload, scrubber), so the pinned
  `nvidia/ad102/gsp/*-580.bin` files serve both.
- **Trial 615-1 (boot-only):** `sudo GSP_RM=615 bash tools/ada_single_gpu_trial.sh run` in the same test boot as
  trial 2 (`prepare` unchanged). Only the first-open step runs; `nvidia-smi` fails by design. Success = kernel log
  `615: GSP_INIT answered ... NV_STATUS 0` and `615: GSP-RM suspended`, then the usual booter-unload line; the
  `finish` reason in `summary.txt` carries the verdict. Risks: first execution of the 615 boot on silicon;
  `EXEC_HS_BINARY` (falcon reset + DMA from FB + core resume) runs if GSP-RM asks for it; `ucodes_ga10x.bin` (58 MB, 28 runs of 2 MiB coherent DMA memory) goes to GSP-RM in full; the LibOS log set is the
  580 path's (no MNOC/ROOT/state-monitor buffers); ACPI method data is not sent; `CONSOLE_MEM_SIZE` 0 and the 580
  registry keys (both as on the 580 path, which trial 2 booted with).
- **Independent review (agent, read-only, before trial 615-1):** no critical finding. Fixed from it: the unload wait
  drains the status queue before testing `MAILBOX0` bit 31 and also after each GMCAPI event (`gpuRpcConditionWait`
  order; a GSP-RM suspended for `EXEC_HS_BINARY` sets the same bit), timeout 6 s (1.5 x default); after Booter Load a
  615 GSP-RM that already suspended is accepted (615 `kgspBootstrap_TU102`); the event drain is bounded by the
  caller's deadline; before `GSP_INIT` is answered a failure skips `GSP_SUSPEND`; `msgq615` uses C's wrapping
  arithmetic on the peer header and guards `msgCount == 0` (no kernel oops on a garbage header); the trial verdict
  reports a failed static-info decode, `EXEC_HS_BINARY` or Booter Load.

