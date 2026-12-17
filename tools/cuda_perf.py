import ctypes as C
import faulthandler
import os
import statistics
import sys
import subprocess
import threading
import time

T0 = time.time()
STAGE = "start"
DONE = threading.Event()


def step(s):
    global STAGE
    STAGE = s
    print(f"[{time.time() - T0:6.2f}s] [cuda_perf] {s}", flush=True)


def read_proc(rel):
    try:
        return open(f"/proc/self/{rel}").read().strip()
    except OSError as exc:
        return f"<{exc}>"


def dump_threads():
    print(f"[{time.time() - T0:6.2f}s] [cuda_perf] WATCHDOG still in stage={STAGE!r}; dumping userspace + kernel thread state", flush=True)
    try:
        faulthandler.dump_traceback(file=sys.stdout, all_threads=True)
    except Exception as exc:  # noqa: BLE001
        print(f"[cuda_perf] dump_traceback failed: {exc!r}", flush=True)
    try:
        tids = sorted(os.listdir("/proc/self/task"), key=int)
    except OSError as exc:
        print(f"[cuda_perf] task list failed: {exc!r}", flush=True)
        return
    for tid in tids:
        comm = read_proc(f"task/{tid}/comm")
        wchan = read_proc(f"task/{tid}/wchan")
        syscall = read_proc(f"task/{tid}/syscall")
        info = read_proc(f"task/{tid}/status")
        state = " ".join(
            line for line in info.splitlines()
            if line.startswith(("State:", "ShdPnd:", "SigBlk:"))
        )
        print(f"[cuda_perf] watchdog tid={tid} comm={comm!r} wchan={wchan!r} syscall={syscall!r} {state}", flush=True)
        kstack = read_proc(f"task/{tid}/stack")
        if kstack and not kstack.startswith("<"):
            print(f"[cuda_perf] watchdog tid={tid} kernel_stack:\n{kstack}", flush=True)


def gdb_bt():
    try:
        r = subprocess.run(
            ["gdb", "-q", "-batch", "-p", str(os.getpid()),
             "-ex", "set pagination off", "-ex", "thread apply all bt 12"],
            capture_output=True, text=True, timeout=12)
        out = (r.stdout + r.stderr)[:12000]
        print(f"[cuda_perf] gdb backtrace rc={r.returncode}:\n{out}", flush=True)
        try:
            maps = [ln.strip() for ln in open("/proc/self/maps") if "libcuda.so" in ln]
            print(f"[cuda_perf] libcuda maps:\n" + "\n".join(maps[:20]), flush=True)
        except Exception as exc2:  # noqa: BLE001
            print(f"[cuda_perf] maps failed: {exc2!r}", flush=True)
    except Exception as exc:  # noqa: BLE001
        print(f"[cuda_perf] gdb attach failed: {exc!r}", flush=True)


dumped = set()


def watchdog():
    last = 0.0
    while not DONE.is_set():
        time.sleep(1.0)
        now = time.time() - T0
        if now >= 12.0 and now - last >= 5.0:
            last = now
            dump_threads()
            if STAGE not in dumped:
                dumped.add(STAGE)
                gdb_bt()


threading.Thread(target=watchdog, daemon=True).start()

step("start")
cu = C.CDLL("libcuda.so.1")
step("libcuda loaded")


def bind(n, r, a):
    f = getattr(cu, n)
    f.restype = r
    f.argtypes = a
    return f


def ck(r, w):
    if r:
        s = C.c_char_p()
        cu.cuGetErrorString(r, C.byref(s))
        raise SystemExit(f"{w}: {r} {s.value}")


step("cuInit")
ck(bind("cuInit", C.c_int, [C.c_uint])(0), "init")
step("cuInit done")
d = C.c_int()
ck(bind("cuDeviceGet", C.c_int, [C.POINTER(C.c_int), C.c_int])(C.byref(d), 0), "dev")
step("cuCtxCreate")
ctx = C.c_void_p()
ck(bind("cuCtxCreate_v2", C.c_int, [C.POINTER(C.c_void_p), C.c_uint, C.c_int])(C.byref(ctx), 0, d.value), "ctx")
step("cuCtxCreate done")
sync = bind("cuCtxSynchronize", C.c_int, [])
alloc = bind("cuMemAlloc_v2", C.c_int, [C.POINTER(C.c_uint64), C.c_size_t])
free = bind("cuMemFree_v2", C.c_int, [C.c_uint64])
d2d = bind("cuMemcpyDtoD_v2", C.c_int, [C.c_uint64, C.c_uint64, C.c_size_t])
mset = bind("cuMemsetD8_v2", C.c_int, [C.c_uint64, C.c_ubyte, C.c_size_t])
ml = bind("cuModuleLoadData", C.c_int, [C.POINTER(C.c_void_p), C.c_void_p])
gf = bind("cuModuleGetFunction", C.c_int, [C.POINTER(C.c_void_p), C.c_void_p, C.c_char_p])
launch = bind("cuLaunchKernel", C.c_int, [C.c_void_p, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_uint, C.c_void_p, C.POINTER(C.c_void_p), C.c_void_p])
SIZE = 256 << 20
step("alloc a/b 256MiB")
a = C.c_uint64()
b = C.c_uint64()
ck(alloc(C.byref(a), SIZE), "a")
ck(alloc(C.byref(b), SIZE), "b")
step("alloc done")


def timed(fn, n=3):
    v = []
    for _ in range(n):
        t0 = time.perf_counter()
        fn()
        ck(sync(), "sync")
        v.append(time.perf_counter() - t0)
    return statistics.median(v), v


step("warm memset")
ck(mset(a, 0x11, SIZE), "warm")
step("warm done; D2D")
t, _ = timed(lambda: ck(d2d(b, a, SIZE), "d2d copy"))
print(f"VRAM D2D copy: {SIZE / t / 1e9:.3f} GB/s", flush=True)
step("D2D done; memset")
t, _ = timed(lambda: ck(mset(a, 0x22, SIZE), "memset"))
print(f"VRAM memset  : {SIZE / t / 1e9:.3f} GB/s", flush=True)
step("memset done")
ptx = b""".version 7.0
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
step("ptx load")
mod = C.c_void_p()
ck(ml(C.byref(mod), ptx), "ptx")
fn = C.c_void_p()
ck(gf(C.byref(fn), mod, b"fma_bench"), "fn")
step("ptx loaded")
iters = 500000
blocks = 1024
threads = 256
ap = C.c_uint64(a.value)
ai = C.c_uint32(iters)
args = (C.c_void_p * 2)(C.cast(C.pointer(ap), C.c_void_p), C.cast(C.pointer(ai), C.c_void_p))


def run():
    ck(launch(fn.value, blocks, 1, 1, threads, 1, 1, 0, None, args, None), "launch")


step("fma launch")
t, v = timed(run)
fl = blocks * threads * iters * 8 * 2
print(f"FP32 FMA     : {fl / t / 1e12:.3f} TFLOP/s ({t * 1000:.1f} ms)", flush=True)
step("fma done; free")
free(a)
free(b)
step("freed")
DONE.set()
