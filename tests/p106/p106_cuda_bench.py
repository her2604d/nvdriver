#!/usr/bin/env python3
"""P106 (GP106, sm_61) CUDA Driver API micro-benchmark and smoke check.

Runs the same three measurements as the P106-090 parity report (VRAM D2D copy,
VRAM memset, FP32 FMA) against the active libcuda.so.1 through ctypes — no
torch, no CUDA runtime, no nvcc. PTX is sm_61 so it works on P106-090/P106-100
(compute capability 6.1) as well as newer GPUs through JIT.

Prints progress lines, then one final JSON line with `passed` and the medians.
Use it on the stock arm for a baseline and inside tools/rmapi_namespace_launcher.py
for the nvidia_rs arm:
    python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \
        --bdf 0=0000:01:00.0 -- python3 tests/p106/p106_cuda_bench.py --runs 3 --json
"""
from __future__ import annotations

import argparse
import ctypes as C
import json
import statistics
import sys
import time

PTX_FMA_SM61 = b""".version 7.0
.target sm_61
.address_size 64
.visible .entry fma_bench(.param .u64 ptr, .param .u32 iters) {
 .reg .u64 %rd<4>; .reg .u32 %r<8>; .reg .f32 %f<5>; .reg .pred %p<2>;
 ld.param.u64 %rd1, [ptr];
 ld.param.u32 %r1, [iters];
 mov.u32 %r2, %ctaid.x; mov.u32 %r3, %ntid.x; mov.u32 %r4, %tid.x;
 mad.lo.u32 %r5, %r2, %r3, %r4;
 cvt.rn.f32.u32 %f1, %r5;
 mov.f32 %f2, 0f3F800001; mov.f32 %f3, 0f3F7FFFFF; mov.f32 %f4, %f1;
 mov.u32 %r6, 0;
LOOP:
 add.u32 %r6, %r6, 1;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 fma.rn.f32 %f4, %f4, %f2, %f3;
 setp.lt.u32 %p1, %r6, %r1;
 @%p1 bra LOOP;
 mul.wide.u32 %rd2, %r5, 4; add.u64 %rd3, %rd1, %rd2; st.global.f32 [%rd3], %f4;
 ret;
}
"""

STAGE = "start"
T0 = 0.0


def stage(name: str) -> None:
    global STAGE
    STAGE = name
    print(f"[{time.time() - T0:6.2f}s] [p106-bench] {name}", flush=True)


def load_cuda():
    for name in ("libcuda.so.1", "libcuda.so"):
        try:
            return C.CDLL(name)
        except OSError:
            continue
    raise RuntimeError("libcuda.so.1 not found")


def bind(cuda, name: str, restype, argtypes):
    fn = getattr(cuda, name)
    fn.restype = restype
    fn.argtypes = argtypes
    return fn


def ck(rc: int, what: str) -> None:
    if rc != 0:
        raise RuntimeError(f"{what} failed with CUDA status {rc}")


def select_device(cuda, bdf: str | None) -> int:
    dev = C.c_int()
    if bdf:
        by_bdf = bind(cuda, "cuDeviceGetByPCIBusId", C.c_int, [C.POINTER(C.c_int), C.c_char_p])
        rc = by_bdf(C.byref(dev), bdf.encode())
        ck(rc, f"cuDeviceGetByPCIBusId({bdf})")
    else:
        get = bind(cuda, "cuDeviceGet", C.c_int, [C.POINTER(C.c_int), C.c_int])
        ck(get(C.byref(dev), 0), "cuDeviceGet(0)")
    return dev.value


def device_name(cuda, dev: int) -> str:
    name = C.create_string_buffer(128)
    get_name = bind(cuda, "cuDeviceGetName", C.c_int, [C.c_char_p, C.c_int, C.c_int])
    ck(get_name(name, 128, dev), "cuDeviceGetName")
    return name.value.decode(errors="replace")


def main(argv: list[str] | None = None) -> int:
    global T0
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bdf", help="select the card by PCI BDF (default: CUDA device 0)")
    ap.add_argument("--size-mib", type=int, default=256, help="buffer size for D2D/memset (MiB)")
    ap.add_argument("--runs", type=int, default=3, help="timed launches per metric")
    ap.add_argument("--blocks", type=int, default=1024)
    ap.add_argument("--threads", type=int, default=256)
    ap.add_argument("--iters", type=int, default=500_000)
    ap.add_argument("--json", action="store_true", help="print the final JSON line only (plus progress on stderr)")
    ap.add_argument("--self-test", action="store_true", help="validate the embedded PTX targets sm_61 and exit")
    args = ap.parse_args(argv)
    if args.self_test:
        ok = b".target sm_61\n" in PTX_FMA_SM61 and b".entry fma_bench" in PTX_FMA_SM61
        ok = ok and PTX_FMA_SM61.count(b"fma.rn.f32") == 8
        print(json.dumps({"passed": ok, "ptx_target": "sm_61"}))
        return 0 if ok else 1

    # The parity report and progress logs are guarded by an external `timeout`
    # (see tests/p106/README.md); this watchdog only dumps thread state if a
    # stage stalls so a hang is diagnosable without retrying.
    import threading
    stop_dump = threading.Event()

    def watchdog():
        last = STAGE
        stalled = 0.0
        while not stop_dump.wait(1.0):
            if STAGE != last:
                last, stalled = STAGE, 0.0
                continue
            stalled += 1.0
            if stalled in (12.0, 30.0, 60.0):
                print(f"[p106-bench] WATCHDOG stalled stage={STAGE!r} for {int(stalled)}s", file=sys.stderr, flush=True)
    threading.Thread(target=watchdog, daemon=True).start()

    out = sys.stderr if args.json else sys.stdout
    T0 = time.time()
    result: dict = {"passed": False, "stage": STAGE}
    if args.runs < 1:
        raise SystemExit("--runs must be >= 1")
    size = args.size_mib * 1024 * 1024

    cuda = load_cuda()
    cu_init = bind(cuda, "cuInit", C.c_int, [C.c_uint])
    ck(cu_init(0), "cuInit")
    dev = select_device(cuda, args.bdf)
    result["device"] = device_name(cuda, dev)
    result["bdf"] = (args.bdf or "").lower() or None
    for attr, key in ((75, "cc_major"), (76, "cc_minor"), (16, "sm_count")):
        val = C.c_int()
        get_attr = bind(cuda, "cuDeviceGetAttribute", C.c_int, [C.POINTER(C.c_int), C.c_int, C.c_int])
        if get_attr(C.byref(val), attr, dev) == 0:
            result[key] = val.value
    total = C.c_size_t()
    ck(bind(cuda, "cuDeviceTotalMem_v2", C.c_int, [C.POINTER(C.c_size_t), C.c_int])(C.byref(total), dev),
       "cuDeviceTotalMem_v2")
    result["total_mib"] = total.value // (1024 * 1024)
    print(f"[p106-bench] device={result['device']} cc={result.get('cc_major')}.{result.get('cc_minor')} "
          f"sm={result.get('sm_count')} vram={result['total_mib']}MiB", file=out, flush=True)

    ctx = C.c_void_p()
    ck(bind(cuda, "cuCtxCreate_v2", C.c_int, [C.POINTER(C.c_void_p), C.c_uint, C.c_int])(C.byref(ctx), 0, dev),
       "cuCtxCreate_v2")
    result["context_created"] = True
    alloc = bind(cuda, "cuMemAlloc_v2", C.c_int, [C.POINTER(C.c_uint64), C.c_size_t])
    free = bind(cuda, "cuMemFree_v2", C.c_int, [C.c_uint64])
    d2d = bind(cuda, "cuMemcpyDtoD_v2", C.c_int, [C.c_uint64, C.c_uint64, C.c_size_t])
    d2h = bind(cuda, "cuMemcpyDtoH_v2", C.c_int, [C.c_void_p, C.c_uint64, C.c_size_t])
    h2d = bind(cuda, "cuMemcpyHtoD_v2", C.c_int, [C.c_uint64, C.c_void_p, C.c_size_t])
    mset = bind(cuda, "cuMemsetD8_v2", C.c_int, [C.c_uint64, C.c_ubyte, C.c_size_t])
    sync = bind(cuda, "cuCtxSynchronize", C.c_int, [])
    mod_load = bind(cuda, "cuModuleLoadData", C.c_int, [C.POINTER(C.c_void_p), C.c_void_p])
    get_fn = bind(cuda, "cuModuleGetFunction", C.c_int, [C.POINTER(C.c_void_p), C.c_void_p, C.c_char_p])
    launch = bind(cuda, "cuLaunchKernel", C.c_int, [
        C.c_void_p, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint,
        C.c_void_p, C.POINTER(C.c_void_p), C.c_void_p])

    a = C.c_uint64()
    b = C.c_uint64()
    stage("alloc")
    ck(alloc(C.byref(a), size), "alloc a")
    ck(alloc(C.byref(b), size), "alloc b")

    def timed(fn):
        samples = []
        for _ in range(args.runs):
            t = time.perf_counter()
            fn()
            ck(sync(), "sync")
            samples.append(time.perf_counter() - t)
        return samples

    # D2D copy + correctness: dst is poisoned first; a 64 KiB sample of the
    # copied bytes must equal the source byte 0x5A.
    stage("d2d")
    ck(mset(a, 0x5A, size), "memset a")
    ck(mset(b, 0x00, size), "memset b")
    d2d_samples = timed(lambda: ck(d2d(b, a, size), "d2d copy"))
    sample = (C.c_ubyte * 65536)()
    ck(d2h(sample, b, len(sample)), "d2h check")
    ck(d2h(sample, b.value + size - len(sample), len(sample)), "d2h check tail")
    d2d_ok = all(v == 0x5A for v in sample)
    result["d2d_samples_gbps"] = [round(size / s / 1e9, 3) for s in d2d_samples]
    result["d2d_gbps"] = round(statistics.median(size / s for s in d2d_samples) / 1e9, 3)
    result["d2d_verified"] = d2d_ok

    stage("memset")
    memset_samples = timed(lambda: ck(mset(a, 0x22, size), "memset"))
    sample2 = (C.c_ubyte * 4096)()
    ck(d2h(sample2, a, len(sample2)), "d2h memset check")
    memset_ok = all(v == 0x22 for v in sample2)
    result["memset_samples_gbps"] = [round(size / s / 1e9, 3) for s in memset_samples]
    result["memset_gbps"] = round(statistics.median(size / s for s in memset_samples) / 1e9, 3)
    result["memset_verified"] = memset_ok

    stage("fma")
    mod = C.c_void_p()
    fn = C.c_void_p()
    ck(mod_load(C.byref(mod), PTX_FMA_SM61), "cuModuleLoadData fma_bench")
    ck(get_fn(C.byref(fn), mod, b"fma_bench"), "cuModuleGetFunction fma_bench")
    aref = C.c_uint64(a.value)
    iref = C.c_uint32(args.iters)
    kargs = (C.c_void_p * 2)(C.cast(C.pointer(aref), C.c_void_p), C.cast(C.pointer(iref), C.c_void_p))

    def run_fma():
        ck(launch(fn.value, args.blocks, 1, 1, args.threads, 1, 1, 0, None, kargs, None), "launch fma_bench")

    ck(mset(a, 0, 4 * args.blocks * args.threads), "clear fma output")
    run_fma()
    ck(sync(), "sync warmup fma")
    fma_samples = timed(run_fma)
    flops = args.blocks * args.threads * args.iters * 8 * 2
    host_out = (C.c_float * 4096)()
    ck(d2h(host_out, a, C.sizeof(host_out)), "d2h fma output")
    result["fma_samples_tflops"] = [round(flops / s / 1e12, 3) for s in fma_samples]
    result["fma_tflops"] = round(statistics.median(flops / s for s in fma_samples) / 1e12, 3)
    result["fma_nonzero"] = any(v != 0.0 for v in host_out)
    result["fma_finite"] = all(v == v and abs(v) != float("inf") for v in host_out)

    stage("cleanup")
    for ptr in (a, b):
        ck(free(ptr), "cuMemFree")
    ck(bind(cuda, "cuCtxDestroy_v2", C.c_int, [C.c_void_p])(ctx), "cuCtxDestroy_v2")
    result["context_destroyed"] = True
    result["passed"] = bool(
        result["d2d_verified"] and result["memset_verified"] and result["fma_nonzero"]
        and result["fma_finite"] and result["context_destroyed"]
    )
    result["runs"] = args.runs
    result["size_mib"] = args.size_mib
    result["iters"] = args.iters
    result["stage"] = "done"
    stop_dump.set()
    print(f"[p106-bench] D2D={result['d2d_gbps']} GB/s memset={result['memset_gbps']} GB/s "
          f"FMA={result['fma_tflops']} TFLOP/s passed={result['passed']}", file=out, flush=True)
    print(json.dumps(result, sort_keys=True), flush=True)
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
