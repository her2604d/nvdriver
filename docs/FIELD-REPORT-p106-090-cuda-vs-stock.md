# Field report: P106-090 (GP106) CUDA head-to-head against stock 580.196.11 — parity on a development branch

Status: **observed on physical silicon, 2026-12-17.** Single card, bare metal, one cold boot. The
`nvidia_rs` arm is a development branch, not `master`: on plain `master` CUDA context creation on
this P106-090 still fails with error 999 ([#1593](https://github.com/nvdriver/nvdriver/issues/1593)).
No overclocking, undervolting, or VBIOS/InfoROM flashing was used.

- **Result:** `nvidia_rs` matches stock within measurement spread on all three metrics: VRAM D2D
  `-0.10%`, VRAM memset `+0.03%`, FP32 FMA `-0.50%`. Stock clocks are direct `nvidia-smi`
  readings taken immediately after the timed runs (a post-run snapshot, not sampled during the
  run; SM `1873` MHz, memory `4006` MHz). For `nvidia_rs`, the SM value `1874` MHz
  is the **programmed boost target** read back from the bring-up notes (the branch predates
  #1762/#1787, so its hwmon/NVML clock fields are stale and cannot confirm it), and memory at P0
  is **inferred** from the matched D2D bandwidth (`79.53` vs `79.61` GB/s; P8 on this card is about
  `7.1` GB/s). The P106-090 CUDA cell is therefore a parity cell, not a speed-up.

Tags: `[O]` observed on the card.

## Environment

| Item | Value |
|---|---|
| GPU | NVIDIA P106-090 (`10de:1c09`, GP106, 6 GiB GDDR5 192-bit, 5 SM / 1 GPC, VBIOS `86.06.5B.00.0A`) |
| Host | CachyOS, kernel `7.3.9-1-cachyos`, x86_64; display on Intel i915 (P106-090 is compute-only) |
| Link | PCIe `2.5 GT/s x4` during the test |
| Stock arm | `nvidia` module `580.196.11` (loaded at boot), `libcuda.so.580.196.11` |
| `nvidia_rs` arm | `p106-090-gp106-mclk-sync` @ `bea3b187bdec`, branch under PR [tillo88/nvdriver#2](https://github.com/tillo88/nvdriver/pull/2), based on upstream PR [#1483](https://github.com/nvdriver/nvdriver/pull/1483) `914ab2bc` (signed-PMU SM boost + GP106 MCLK P8↔P0); same `libcuda.so.580.196.11` through the namespace launcher |
| Isolation | one-shot systemd unit before `display-manager`; no other GPU users |

## Method

One cold boot, two phases in the same boot:

1. **Stock (`nvidia` 580.196.11):** the stock module is already bound after boot. Three runs of the
   benchmark (below) with `nvidia-smi` snapshots before and after.
2. Unload stock (`nvidia_uvm nvidia_drm nvidia_modeset nvidia`), install the pre-GSP firmware pack
   (`gp10x.fw`, `gp107-acr.fw`, `gp107-pmu.fw` under `/lib/firmware/nvidia-rs/580.178.04/`), load
   `nvidia_rs` (`pci_target=0000:01:00.0 driver_version=580.178.04 runtime_engines=1
   gp107_pmu_runtime_clock_control=1 gp10x_boost3=0 gp10x_fan_pmu=0`), open the RMAPI session, then
   three runs of the same benchmark under the namespace launcher. A `barregs` snapshot checks the
   P8 register state before the first open and after the last restore.

**Benchmark (`cuda_perf`, 256 MiB buffers, timed around `cuCtxSynchronize`):**

- `VRAM D2D copy`: `cuMemcpyDtoD_v2` 256 MiB, 3 timed launches, median.
- `VRAM memset`: `cuMemsetD8_v2` 256 MiB, 3 timed launches, median (one warm-up memset first).
- `FP32 FMA`: inline PTX `sm_61` kernel, 1024 blocks × 256 threads, 500,000 iterations of 8 `fma.rn.f32`
  per iteration (2 FLOP per FMA), 3 timed launches, median.
- Three runs per arm in the same boot; the table reports the median of the three runs.

## Results

| Metric (median of 3 runs) | Stock `580.196.11` | `nvidia_rs` `bea3b187` | Delta |
|---|---:|---:|---:|
| VRAM D2D copy | **79.607 GB/s** | **79.530 GB/s** | **-0.10%** |
| VRAM memset | **174.600 GB/s** | **174.649 GB/s** | **+0.03%** |
| FP32 FMA | **2.020 TFLOP/s** (1038.3 ms) | **2.010 TFLOP/s** (1043.4 ms) | **-0.50%** |

Raw runs:

| Arm | Run | D2D GB/s | memset GB/s | FP32 TFLOP/s (ms) |
|---|---:|---:|---:|---:|
| stock | 1 | 79.868 | 159.377* | 2.010 (1043.3) |
| stock | 2 | 79.606 | 174.600 | 2.021 (1037.7) |
| stock | 3 | 79.607 | 174.633 | 2.020 (1038.3) |
| nvidia_rs | 1 | 79.476 | 174.649 | 2.010 (1043.3) |
| nvidia_rs | 2 | 79.562 | 174.425 | 2.009 (1043.9) |
| nvidia_rs | 3 | 79.530 | 174.673 | 2.010 (1043.4) |

\* First stock memset run is a warm-up outlier (159.4 vs 174.6 in the next two); D2D and FMA are
stable from run 1.

## Clocks and state `[O]`

- **Stock:** `nvidia-smi` immediately after the runs (post-run snapshot; clocks were not sampled
  during the run) reads `P0`, Graphics/SM `1873 MHz`, Memory
  `4006 MHz`, power `31.42 W`, temperature `35 °C`; `nvidia-smi -q` shows Max Clocks `1911/4004 MHz`
  and power limit `75.00 W` (min `60`, max `75`). The driver's own idle query after wake showed
  `P0 1354 MHz`, `24.47 W`, `30 °C`.
- **`nvidia_rs` (programmed target / inferred memory state):** the SM boost operating point
  programmed on each of the three cycles is `4c4701a1 = 0x003928d0` (GPC target `1874.0 MHz`),
  `4c4701a4 = 0x00103664` (VFE `1.06875 V`), actual target `4c4701b3 = 0x003928d0` (`1874 MHz`);
  these are programmed target values from the bring-up notes, not an independent clock
  measurement. Memory at P0 is inferred from the matched D2D bandwidth (`79.53` vs `79.61` GB/s;
  P8 on this card is about `7.1 GB/s`). Temperature at the end of the last run was `34 °C`;
  hwmon `in0_input = 687` mV.
- **Telemetry caveat:** the development branch is based on `914ab2bc`, before upstream PRs
  [#1762](https://github.com/nvdriver/nvdriver/pull/1762) and
  [#1787](https://github.com/nvdriver/nvdriver/pull/1787); its hwmon/NVML clock fields therefore
  return stale decoded values (`gpc_clock_mhz 607`, `mem_clock_mhz 1251`) and `pstate`,
  `power1_average`, `power1_cap`, `temp1_max/crit` stay empty. The benchmark numbers are taken
  inside the CUDA process; the clock values above come from the boost notes and the matched
  bandwidth.
- **Restore:** each of the three cycles raised and restored the clock; `barregs` after the last
  run shows the stock P8 signature (`132000=98010002`, `088a10=08640864`, `08b900=53ff0000`,
  `9a0248=c4145547`, `9a0604=00000201`, `9a0910/9a0914=08020000`). Cleanup unloaded `nvidia_rs`,
  reloaded stock `580.196.11` and removed the unit and payload.

## Limitations

- One card, one boot, 3 runs per arm; the stock arm ran first in the boot, the `nvidia_rs` arm
  after it (no run-level interleaving); ambient temperature `30–35 °C`.
- This is a microbenchmark (copy, memset, FP32 FMA), not a full parity suite, GEMM/LLM workload,
  or NVENC/NVDEC test.
- The `nvidia_rs` arm requires the development stack (`#1483` + `tillo88/nvdriver#2`); plain
  `master` cannot open a CUDA context on this P106-090 yet (#1593).
- Both arms ran at stock VBIOS limits; no overclock/undervolt/flash.
- The `nvidia_rs` SM clock is a programmed target and its memory P0 state is inferred from D2D
  bandwidth (branch telemetry is stale); the stock clocks are direct `nvidia-smi` readings.

## Reproduce

Benchmark source: [`tools/cuda_perf.py`](../tools/cuda_perf.py) (Python 3 + stock `libcuda`; no
build step). The benchmark script itself runs unprivileged on the stock arm; the `nvidia_rs`
procedure below needs a root shell for the module load/unload and `tools/rmapi_namespace_launcher.py`
(which exits unless it runs as root). Both arms use unmodified stock userspace `580.196.11`
(`libcuda.so.580.196.11`), and the display stays on the Intel iGPU.

**Stock arm** (stock `nvidia` module bound after boot, before `display-manager`):

```sh
timeout 60 python3 tools/cuda_perf.py
```

Run three times; the stock row is the median of the three runs.

**`nvidia_rs` arm** (`p106-090-gp106-mclk-sync` @ `bea3b187`, base #1483 `914ab2bc`; run as root,
in bash):

```sh
# 0. record the initial stock state (persistenced active? which companion modules loaded,
#    in load order so the swap can unload them in reverse and reload them in this order)
persistenced_active=0
systemctl is-active --quiet nvidia-persistenced.service && persistenced_active=1
companions=()
for m in nvidia_modeset nvidia_drm nvidia_uvm; do
  grep -q "^$m " /proc/modules && companions+=("$m")
done

# 1. build the development-branch module (output: kernel-open/nvidia_rs.ko) and install the
#    pre-GSP firmware pack under /lib/firmware/nvidia-rs/580.178.04/
#    (gp10x.fw, gp107-acr.fw, gp107-pmu.fw from the 580.178.04 package) before touching
#    the loaded stock driver. Abort here if the build fails or a firmware file is missing:
#    the stock driver is still loaded and working at this point.
make modules            # or: LLVM=1 make modules
test -s kernel-open/nvidia_rs.ko || { echo "build failed: kernel-open/nvidia_rs.ko" >&2; exit 1; }
for fw in gp10x.fw gp107-acr.fw gp107-pmu.fw; do
  test -s "/lib/firmware/nvidia-rs/580.178.04/$fw" || { echo "missing firmware: $fw" >&2; exit 1; }
done

# 2. stop persistenced if it was active, then settle pending device events
[ "$persistenced_active" = 1 ] && systemctl stop nvidia-persistenced.service
udevadm settle --timeout=10

# 3. swap the drivers in one root shell. udev's exec queue is stopped only around the
#    rmmod/insmod pair (so its PCI modalias rule cannot reload stock nvidia before insmod)
#    and a trap always restarts it, including when a step fails or the session is
#    interrupted, so an aborted run never leaves device-event execution paused system-wide.
#    Only the companion modules recorded in step 0 are removed (reverse load order), so an
#    absent companion does not fail the swap; a genuine unload failure still stops it.
(
  set -e
  trap 'udevadm control --start-exec-queue' EXIT
  udevadm control --stop-exec-queue
  for ((i = ${#companions[@]} - 1; i >= 0; i--)); do rmmod "${companions[$i]}"; done
  rmmod nvidia
  insmod kernel-open/nvidia_rs.ko pci_target=0000:01:00.0 driver_version=580.178.04 \
      runtime_engines=1 gp107_pmu_runtime_clock_control=1 gp10x_boost3=0 gp10x_fan_pmu=0
)

# 4. open the RMAPI node once (resolves /dev/nvidia-rs-rmapi-gpu0; see
#    /proc/driver/nvidia/gpus/0000:01:00.0/information for "Device Minor")
python3 -c "import os,time; fd=os.open('/dev/nvidia-rs-rmapi-gpu0', os.O_RDWR); time.sleep(1); os.close(fd)"

# 5. run the same benchmark through the namespace launcher, three times with a 3 s pause
for i in 1 2 3; do
  timeout 75 python3 tools/rmapi_namespace_launcher.py \
      --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=0000:01:00.0 -- \
      python3 tools/cuda_perf.py
  sleep 3
done

# 6. restore stock: unbind nvidia_rs, reload nvidia and the companion modules recorded in
#    step 0 (load order). Every reload is attempted and every failure is reported; the
#    block exits nonzero when any of them failed, and the udev guard restarts the exec
#    queue on an aborted restore as well.
(
  rc=0
  trap 'udevadm control --start-exec-queue' EXIT
  # No device rebind while the exec queue runs: stop it before unbinding, or abort
  # the restore here without touching the loaded nvidia_rs.
  udevadm control --stop-exec-queue || exit 1
  echo 0000:01:00.0 > /sys/bus/pci/drivers/nvidia_rs/unbind || rc=1
  rmmod nvidia_rs || rc=1
  modprobe nvidia || { echo "restore failed: nvidia" >&2; rc=1; }
  for m in "${companions[@]}"; do
    modprobe "$m" || { echo "restore failed: $m" >&2; rc=1; }
  done
  exit "$rc"
)
rc=$?
if [ "$persistenced_active" = 1 ]; then
  systemctl start nvidia-persistenced.service || { echo "restore failed: nvidia-persistenced" >&2; rc=1; }
fi
exit "$rc"
```

- The boost/restore register evidence is from the driver's bring-up notes (`4c4701a1/a4/b3`) and
  the read-only `barregs` snapshot (`132000=98010002`, `088a10=08640864`, `08b900=53ff0000`,
  `9a0248=c4145547`, `9a0604=00000201`, `9a0910/9a0914=08020000` after the last restore).
- `tools/cuda_perf.py` in this PR is the exact script that produced the numbers (sha256
  `5ad4c899b10845cec48593d64ccdbce3571ff0fb88950ad9c7a2f858aedbdc0b`; both timed copy/memset
  calls go through `ck` so a failed operation cannot report a bandwidth).
