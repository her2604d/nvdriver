#!/usr/bin/env python3
"""Unicorn oracle for Maxwell (GM10x/GM20x) framebuffer sizing against the original
580.178.04 `nv-kernel.o_binary`.

Static analysis [D] of the original:
- `_nv005925rm` (local-memory-size HAL slot +0x108) wires `_nv041677rm` for every Maxwell chip and GP100;
  that function returns NV_ERR_NOT_SUPPORTED (0x56) without a register read. `_nv041679rm`
  (0x100ce0) is wired only from GP102 on. GP100 takes `_nv043987rm` too; this patch does not change GP100.
- `_nv005935rm` slot +0x340 wires `_nv043986rm` (GM107/GM108) and `_nv043987rm` (GM200/GM204/
  GM206, GP100). Both sum the per-FBPA `NV_PFBPA_CSTATUS` (`[16:0]`, MiB) of every enabled partition;
  GM20x walks the FBP mask first and indexes FBPA `fbp * per_fbp + j`.

This oracle executes [E] the original leaf functions those routines call (HAL wiring, the
NOT_SUPPORTED stub, the FBPA address builder, the CSTATUS reader, the FBP/FBPA mask HALs and the
fuse resolver) on fixture register files, composes them in the stock loop order (FBP mask, LTC-mask skip, FBPA sub-mask, CSTATUS), and checks the
totals the Rust `read_maxwell_fb_bytes` tests pin (GTX 970: 4096 MiB; GM107 2x4096: 8192 MiB;
floorswept GM20x: 5120 / 3072 / 1536 MiB). It does not execute the whole `_nv043987rm` body.

Exports `run_checks()` returning `[{"name", "passed", "diffs"}]`.
"""

from __future__ import annotations

import json
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

GM107, GM108, GM200, GM204, GM206 = 0x18, 0x19, 0x1A, 0x1B, 0x1C
GP100, GP102 = 0x1D, 0x1E  # legacy_hal_data.rs MAXWELL_PASCAL_PROFILES
# Second HAL selector the per-chip dispatch in these init functions is taken under.
HAL_VARIANT = 2
BADF = 0xBADF1100

LTC2 = {0x22450: 2, **{0x21D70 + 4 * i: 0 for i in range(8)}}
GTX_970 = {
    **LTC2, 0x21D70: 0x1,  # measured on the board (#615): LTC 0 of FBP 0 is fused
    0x22438: 4, 0x2243C: 4, 0x22458: 1, 0x21C14: 0, 0x21D38: 0,
    0x10F20C: 0x400, 0x11020C: 0x400, 0x11120C: 0x400, 0x11220C: 0x400, 0x11320C: 0x400,
}
GM107_8G = {0x2243C: 2, 0x21C14: 0, 0x10F20C: 0x1000, 0x11020C: 0x1000, 0x11120C: 0x1000}
SIX_FBP_ONE_OFF = {
    **LTC2,
    0x22438: 6, 0x2243C: 6, 0x22458: 1, 0x21C14: 0x20, 0x21D38: 0x20,
    **{0x11020C + i * 0x1000: 0x400 for i in range(5)},
}
TWO_PER_FBP = {
    **LTC2,
    0x22438: 2, 0x2243C: 4, 0x22458: 2, 0x21C14: 0x2, 0x21D38: 0,
    0x11020C: 0x200, 0x11220C: 0x200, 0x11320C: 0x200,
}


class Fixture:
    def __init__(self, emu) -> None:
        self.emu = emu
        self.regs: dict[int, int] = {}
        self.reads: list[int] = []
        self.fuse_reads: list[int] = []

        def rd32(args):
            reg = args[3] & 0xFFFF_FFFF
            self.reads.append(reg)
            return self.regs.get(reg, BADF)

        def fuse_rd(args):
            off = args[2] & 0xFFFF_FFFF
            self.fuse_reads.append(off)
            emu.cpu.mem_write(args[3], struct.pack("<I", self.regs.get(0x21000 + off, BADF)))
            return 0

        emu.install("_nv053907rm", rd32)
        for sym in ("_nv047869rm", "_nv046745rm", "_nv046744rm"):
            emu.install(sym, lambda _a: 0)
        # Any never-wired stub address serves as the fuse-block reader entry point.
        self.fuse_reader = emu.by_name["_nv041611rm"]
        emu.install(self.fuse_reader, fuse_rd)

    def zero(self, size: int) -> int:
        addr = self.emu.allocate(size)
        self.emu.cpu.mem_write(addr, b"\0" * size)
        return addr

    def slot(self, obj: int, off: int, name: str) -> None:
        self.emu.cpu.mem_write(obj + off, struct.pack("<Q", self.emu.by_name[name]))

    def objects(self, regs: dict[int, int]) -> tuple[int, int]:
        """Fresh OBJGPU + FB HAL object wired with the GM20x leaf functions."""
        self.regs = regs
        gpu, fb, fuse = self.zero(0x6000), self.zero(0x5000), self.zero(0x400)
        self.emu.cpu.mem_write(gpu + 0x1E78, struct.pack("<Q", fuse))
        self.emu.cpu.mem_write(gpu + 0x1EC0, struct.pack("<Q", fb))
        self.emu.cpu.mem_write(fuse + 0x100, struct.pack("<Q", self.fuse_reader))
        self.slot(fuse, 0x110, "_nv028950rm")
        self.slot(fuse, 0x118, "_nv029002rm")
        self.slot(gpu, 0x3A0, "_nv030402rm")
        self.slot(fb, 0x6D0, "_nv045583rm")
        self.slot(fb, 0xB48, "_nv044884rm")
        self.slot(fb, 0xAD8, "_nv044756rm")
        self.slot(fb, 0xB50, "_nv044974rm")
        return gpu, fb


def _probe(emu, fx: Fixture, fn: str, chip: int, slot: int) -> str:
    obj, ch, var = fx.zero(0x2000), fx.zero(0x100), fx.zero(0x100)
    emu.cpu.mem_write(ch + 0x10, struct.pack("<H", chip))
    emu.cpu.mem_write(var + 0x10, struct.pack("<H", HAL_VARIANT))
    emu.call(fn, obj, ch, var)
    ptr = struct.unpack("<Q", bytes(emu.cpu.mem_read(obj + slot, 8)))[0]
    return emu.entry_names.get(ptr, hex(ptr))


def check_hal_wiring(emu, fx: Fixture) -> dict:
    diffs = []
    for chip in (GM107, GM108, GM200, GM204, GM206):
        got = _probe(emu, fx, "_nv005925rm", chip, 0x108)
        if got != "_nv041677rm":
            diffs.append(f"chip {chip:#x} local-memory-size slot: {got}")
    # GP100 shares the GM20x memory-system wiring; the 0x100ce0 reader starts at GP102.
    for chip, want in ((GP100, "_nv041677rm"), (GP102, "_nv041679rm")):
        if (got := _probe(emu, fx, "_nv005925rm", chip, 0x108)) != want:
            diffs.append(f"chip {chip:#x} local-memory-size slot: {got}, expected {want}")
    for chip, want in ((GM107, "_nv043986rm"), (GM108, "_nv043986rm"), (GM200, "_nv043987rm"),
                       (GM204, "_nv043987rm"), (GM206, "_nv043987rm"), (GP100, "_nv043987rm"),
                       (GP102, "_nv043988rm")):
        got = _probe(emu, fx, "_nv005935rm", chip, 0x340)
        if got != want:
            diffs.append(f"chip {chip:#x} FB-size init slot: {got}, expected {want}")
    return {"name": "maxwell_fb_size_hal_wiring", "passed": not diffs, "diffs": diffs}


def check_local_memory_stub(emu, fx: Fixture) -> dict:
    fx.regs, fx.reads = GTX_970, []
    out = fx.zero(0x10)
    st = emu.call("_nv041677rm", fx.zero(0x6000), 0, out) & 0xFFFF_FFFF
    diffs = []
    if st != 0x56 or fx.reads:
        diffs.append(f"_nv041677rm: status {st:#x} reads {fx.reads}, expected 0x56 and none")
    return {"name": "maxwell_local_memory_size_not_supported", "passed": not diffs, "diffs": diffs}


def check_fbpa_cstatus_reader(emu, fx: Fixture) -> dict:
    diffs = []
    gpu, fb = fx.objects(GTX_970)
    if (a := emu.call("_nv045583rm", gpu, fb, 0, 0, 0x20C) & 0xFFFF_FFFF) != 0x10F20C:
        diffs.append(f"broadcast CSTATUS address {a:#x}")
    for i in range(4):
        a = emu.call("_nv045583rm", gpu, fb, 1, i, 0x20C) & 0xFFFF_FFFF
        if a != 0x11020C + i * 0x1000:
            diffs.append(f"unicast FBPA {i} address {a:#x}")
        fx.reads = []
        fx.regs = {0x11020C + i * 0x1000: 0x7FE_0400}
        v = emu.call("_nv045067rm", gpu, fb, i) & 0xFFFF_FFFF
        if v != 0x400 or fx.reads != [0x11020C + i * 0x1000]:
            diffs.append(f"_nv045067rm({i}): {v:#x} reads {fx.reads}, expected 0x400 (mask [16:0])")
    return {"name": "maxwell_fbpa_cstatus_reader", "passed": not diffs, "diffs": diffs}


def stock_total_mb(emu, fx: Fixture, regs: dict[int, int], gm20x: bool) -> int:
    """Compose the original leaf functions in the `_nv043986rm`/`_nv043987rm` loop order."""
    gpu, fb = fx.objects(regs)
    total = 0
    if not gm20x:
        mask = emu.call("_nv030402rm", gpu)
        for i in range(64):
            if mask >> i & 1:
                total += emu.call("_nv045067rm", gpu, fb, i) & 0xFFFF_FFFF
        return total
    fbp_mask = emu.call("_nv044748rm", gpu, fb) & 0xFFFF_FFFF
    per = emu.call("_nv044884rm", gpu, fb) & 0xFFFF_FFFF
    i = 0
    while (1 << i) <= fbp_mask:
        if fbp_mask >> i & 1 and emu.call("_nv044756rm", gpu, fb, i) & 0xFFFF_FFFF:
            sub = emu.call("_nv044742rm", gpu, fb, i) & 0xFFFF_FFFF
            j = 0
            while sub and (1 << j) <= sub:
                if sub >> j & 1:
                    total += emu.call("_nv045067rm", gpu, fb, i * per + j) & 0xFFFF_FFFF
                j += 1
        i += 1
    return total


def check_stock_totals(emu, fx: Fixture) -> dict:
    diffs = []
    for name, regs, gm20x, want in (
        ("GTX 970 (GM204)", GTX_970, True, 4096),
        ("GM107 2x4096 (#245 layout)", GM107_8G, False, 8192),
        ("GM20x 6 FBP, FBP/FBPA 5 fused", SIX_FBP_ONE_OFF, True, 5120),
        ("GTX 970 with FBP 3 fused only", {**GTX_970, 0x21D38: 0x8}, True, 3072),
        ("GM20x 2 FBPAs per FBP, FBPA 1 fused", TWO_PER_FBP, True, 1536),
        ("GTX 970 with both LTCs of FBP 2 fused", {**GTX_970, 0x21D78: 0x3}, True, 3072),
    ):
        got = stock_total_mb(emu, fx, regs, gm20x)
        if got != want:
            diffs.append(f"{name}: stock composition {got} MiB, expected {want}")
    gpu, fb = fx.objects(GTX_970)
    fx.fuse_reads = []
    emu.call("_nv044748rm", gpu, fb)
    emu.call("_nv030402rm", gpu)
    emu.call("_nv044756rm", gpu, fb, 0)
    if fx.fuse_reads != [0xD38, 0xC14, 0xD70]:
        diffs.append(
            f"fuse words read {[hex(o) for o in fx.fuse_reads]}, expected [0xd38, 0xc14, 0xd70]"
        )
    if (m := emu.call("_nv044756rm", gpu, fb, 0) & 0xFFFF_FFFF) != 0x2:
        diffs.append(f"GTX 970 FBP 0 LTC mask {m:#x}, expected 0x2")
    return {"name": "maxwell_fb_size_stock_totals", "passed": not diffs, "diffs": diffs}


def run_checks() -> list[dict]:
    from rmapi_binary_emulator import Emulator

    emu = Emulator()
    fx = Fixture(emu)
    return [
        check_hal_wiring(emu, fx),
        check_local_memory_stub(emu, fx),
        check_fbpa_cstatus_reader(emu, fx),
        check_stock_totals(emu, fx),
    ]


def main() -> int:
    results = run_checks()
    for r in results:
        print(f"[{'PASS' if r['passed'] else 'FAIL'}] {r['name']}")
        for d in r["diffs"]:
            print(f"    DIFF: {d}")
    if "--json" in sys.argv:
        print(json.dumps(results, indent=2))
    return 0 if all(r["passed"] for r in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
