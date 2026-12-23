#!/usr/bin/env python3
"""Offline unit and C-build tests for tools/ioctl_capture/{nv_ioctl_capture.c,replay_diff.py}."""

from __future__ import annotations

import io
import json
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "ioctl_capture"))

import replay_diff  # noqa: E402


def _group_capture_controls(json_path: Path) -> Counter[tuple[int, int, int]]:
    data = json.loads(json_path.read_text(encoding="utf-8"))
    counts: Counter[tuple[int, int, int]] = Counter()
    for steps in data["workloads"].values():
        for step in steps:
            if step.get("kind") == "control":
                counts[(int(step["cmd"]), int(step["size"]), int(step["status"]))] += 1
    return counts


def _diff_controls_tsv(json_path: Path, tsv_path: Path) -> list[str]:
    expected = _group_capture_controls(json_path)
    actual: dict[tuple[int, int, int], int] = {}
    mismatches: list[str] = []

    for lineno, raw in enumerate(tsv_path.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 4:
            mismatches.append(f"line {lineno}: expected 4 tab-separated columns, got {len(cols)}: {raw!r}")
            continue
        cmd = int(cols[0], 0)
        size = int(cols[1], 0)
        status = int(cols[2], 0)
        count = int(cols[3], 0)
        key = (cmd, size, status)
        if key in actual:
            mismatches.append(
                f"duplicate row at line {lineno}: cmd=0x{cmd:x} size={size} status=0x{status:x}"
            )
            continue
        actual[key] = count

    for key in sorted(set(expected) | set(actual)):
        exp_count = expected.get(key, 0)
        act_count = actual.get(key, 0)
        if exp_count != act_count:
            cmd, size, status = key
            mismatches.append(
                f"cmd=0x{cmd:x} size={size} status=0x{status:x}: expected count={exp_count}, actual count={act_count}"
            )
    return mismatches


def _make_rm_control_record(dev: str, cmd: int, size: int, status: int) -> dict:
    # NVOS54_PARAMETERS: hClient(0), hObject(4), cmd(8), flags(12), params(16..24), paramsSize(24), status(28)
    buf = struct.pack("<IIIIQII", 1, 2, cmd, 0, 0, size, status)
    req = (3 << 30) | (len(buf) << 16) | (0x46 << 8) | 0x2A
    return {
        "seq": 0,
        "tid": 1,
        "dev": dev,
        "request": hex(req),
        "nr": "0x2a",
        "rc": 0,
        "errno": 0,
        "in": buf.hex(),
        "out": buf.hex(),
    }


def _make_rm_alloc_48_record(dev: str, cls: int, size: int, status: int) -> dict:
    # NVOS64_PARAMETERS (48 bytes): hRoot, hParent, hNew, hClass, pAllocParms, pRights, paramsSize, flags, status, pad
    buf = struct.pack("<IIIIQQIIII", 1, 2, 3, cls, 0, 0, size, 0, status, 0)
    req = (3 << 30) | (len(buf) << 16) | (0x46 << 8) | 0x2B
    return {
        "seq": 1,
        "tid": 1,
        "dev": dev,
        "request": hex(req),
        "nr": "0x2b",
        "rc": 0,
        "errno": 0,
        "in": buf.hex(),
        "out": buf.hex(),
    }


class IoctlCaptureTests(unittest.TestCase):
    def test_event_payload_masks_only_opaque_data(self) -> None:
        masks = replay_diff.load_field_masks()
        for cls in (0x05, 0x79):
            stock = dict(kind="alloc", status=0, pout="00" * 24, **{"class": cls})
            ours = dict(stock, pout="00" * 16 + "ff" * 8)
            self.assertEqual(replay_diff.compare_step_payload(stock, ours, masks), (16, 16, [], []))
            ours["pout"] = "00" * 15 + "ff" * 9
            compared, matched, diffs, volatile = replay_diff.compare_step_payload(stock, ours, masks)
            self.assertEqual((compared, matched, volatile), (16, 15, []))
            self.assertEqual([diff["offset"] for diff in diffs], [15])

    def test_capture_implicit_event_params(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            source = root / "events.c"
            source.write_text("""
#include "nv_ioctl_capture.c"

ssize_t readlink(const char *path, char *buf, size_t n) {
    (void)path;
    return snprintf(buf, n, "/dev/nvidiactl");
}
static int reply(int fd, unsigned long req, ...) {
    (void)fd;
    (void)req;
    va_list ap;
    va_start(ap, req);
    unsigned char *top = va_arg(ap, void *);
    va_end(ap);
    uint64_t ptr;
    memcpy(&ptr, top + 16, 8);
    if (ptr) *(unsigned char *)(uintptr_t)ptr = 0xa5;
    return 0;
}
static void alloc(unsigned size, uint32_t cls, uint32_t len, uint64_t ptr) {
    unsigned char top[48] = {0};
    if (ptr) *(unsigned char *)(uintptr_t)ptr = 0x5a;
    memcpy(top + 12, &cls, 4);
    memcpy(top + 16, &ptr, 8);
    memcpy(top + (size == 48 ? 32 : 24), &len, 4);
    ioctl(7, (size << 16) | ('F' << 8) | 0x2b, (void *)top);
}
int main(void) {
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = reply;
    unsigned char params[32];
    memset(params, 0x5a, sizeof params);
    uint64_t ptr = (uintptr_t)params;
    alloc(32, 0x05, 0, ptr);
    alloc(48, 0x79, 0, ptr);
    alloc(48, 0x79, 4, ptr);
    alloc(48, 0x80, 0, ptr);
    alloc(48, 0x05, 0, 0);
}
""")
            probe = root / "events"
            subprocess.run(["gcc", "-Wall", "-Wextra", "-Werror", "-I", str(ROOT / "tools/ioctl_capture"),
                            "-o", str(probe), str(source), "-ldl", "-pthread"], check=True)
            trace = root / "events.jsonl"
            subprocess.run([str(probe)], env=dict(os.environ, NV_CAPTURE_OUT=str(trace)), check=True)
            rows = [json.loads(line) for line in trace.read_text().splitlines()]
            for field, first in (("pin", "5a"), ("pout", "a5")):
                block = first + "5a" * 23
                self.assertEqual([row.get(field) for row in rows], [block, block, block[:8], None, None])

    def test_multi_gpu_node_kind_and_step_decoding(self) -> None:
        self.assertEqual(replay_diff.node_kind("/dev/nvidiactl"), "ctl")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia0"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia7"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-rs-rmapi-gpu3"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-uvm"), "uvm")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-rs-uvm"), "uvm")

        ctrl = replay_diff.step_of(_make_rm_control_record("/dev/nvidia3", 0x20800101, 16, 0))
        self.assertEqual(ctrl, {"kind": "control", "cmd": 0x20800101, "size": 16, "status": 0})

        alloc = replay_diff.step_of(_make_rm_alloc_48_record("/dev/nvidia-rs-rmapi-gpu5", 0x40, 128, 0))
        self.assertEqual(alloc, {"kind": "alloc", "class": 0x40, "size": 128, "status": 0})

    def test_cli_golden_diff_and_error_guards(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            raw = root / "sample.jsonl"
            recs = [
                _make_rm_control_record("/dev/nvidia1", 0x20800101, 16, 0),
                _make_rm_alloc_48_record("/dev/nvidia1", 0x40, 128, 0),
            ]
            raw.write_text("\n".join(json.dumps(r) for r in recs) + "\n")
            golden = root / "golden.json"
            baseline = root / "baseline.json"

            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(["golden", str(raw), "-o", str(golden)])
            self.assertEqual(rc, 0)

            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(["diff", str(golden), "sample", str(raw)])
            self.assertEqual(rc, 0)

            # --update-baseline without --baseline fails cleanly with exit 2.
            err = io.StringIO()
            with redirect_stderr(err):
                rc = replay_diff.main(["diff", str(golden), "sample", str(raw), "--update-baseline"])
            self.assertEqual(rc, 2)
            self.assertIn("--baseline", err.getvalue())

            # Unknown workload fails cleanly with exit 1 instead of KeyError.
            err = io.StringIO()
            with redirect_stderr(err):
                rc = replay_diff.main(["diff", str(golden), "missing", str(raw)])
            self.assertEqual(rc, 1)
            self.assertIn("not found", err.getvalue())

            # Baseline write/read round-trip.
            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(
                    ["diff", str(golden), "sample", str(raw), "--baseline", str(baseline), "--update-baseline"]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(baseline.read_text()), [])

    def test_baseline_counts_new_and_fixed_occurrences(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            raw = root / "candidate.jsonl"
            golden = root / "golden.json"
            baseline = root / "baseline.json"
            good = _make_rm_control_record("/dev/nvidiactl", 0x20800101, 16, 0)
            bad = _make_rm_control_record("/dev/nvidiactl", 0x20800101, 16, 0x56)
            steps = [replay_diff.step_of(good)] * 3
            golden.write_text(json.dumps({"workloads": {"sample": steps}}))
            args = ["diff", str(golden), "sample", str(raw), "--baseline", str(baseline)]

            raw.write_text("\n".join(map(json.dumps, [bad, bad, good])))
            with redirect_stdout(io.StringIO()):
                self.assertEqual(replay_diff.main([*args, "--update-baseline"]), 0)
            accepted = json.loads(baseline.read_text())
            self.assertEqual(len(accepted), 2)
            self.assertEqual(accepted[0], accepted[1])

            for count, report, code in [(3, "new 1, fixed 0", 1), (1, "new 0, fixed 1", 0)]:
                with self.subTest(count=count):
                    raw.write_text("\n".join(map(json.dumps, [bad] * count + [good] * (3 - count))))
                    output = io.StringIO()
                    with redirect_stdout(output):
                        self.assertEqual(replay_diff.main(args), code)
                    self.assertIn(report, output.getvalue())
                    self.assertEqual(json.loads(baseline.read_text()), accepted)

    def test_capture_uvm_status_uses_selected_abi(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            probe = root / "probe"
            source = root / "probe.c"
            source.write_text("""
#include "nv_ioctl_capture.c"

ssize_t readlink(const char *path, char *buf, size_t n) {
    (void)path;
    return snprintf(buf, n, "/dev/nvidia-uvm");
}
static int reply(int fd, unsigned long req, ...) {
    (void)fd;
    va_list ap;
    va_start(ap, req);
    unsigned char *block = va_arg(ap, void *);
    va_end(ap);
    if (req == 0x17) block[8] = 7;
    if (req == 0x21) block[9260] = 6;
    return req == 0x25 || req == 0x44 ? -1 : 0;
}
int main(void) {
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = reply;
    unsigned long requests[] = {0x17, 0x18, 0x1c, 0x22, 0x21, 0x25, 0x26, 0x44, 0xffff};
    for (size_t i = 0; i < sizeof requests / sizeof *requests; i++) {
        unsigned char block[9264] = {[8] = 3, [16] = 4, [24] = 5};
        ioctl(7, requests[i], (void *)block);
    }
}
""")
            subprocess.run(["gcc", "-Wall", "-Wextra", "-Werror", "-I", str(ROOT / "tools/ioctl_capture"),
                            "-o", str(probe), str(source), "-ldl", "-pthread"], check=True)
            for abi, expected in (
                ("580", [(16, 7), (16, 3), (512, None), (512, None)]),
                ("620", [(512, None)] * 4),
                ("unknown", [(512, None)] * 4),
            ):
                trace = root / abi
                env = dict(os.environ, NV_CAPTURE_UVM_ABI=abi, NV_CAPTURE_OUT=str(trace))
                subprocess.run([str(probe)], env=env, check=True)
                rows = [json.loads(line) for line in trace.read_text().splitlines()]
                self.assertLessEqual(max(len(r["in"]) for r in rows), 512 * 2)
                if abi == "580":
                    self.assertEqual(bytes.fromhex(rows[0]["in"])[8], 3)
                    self.assertEqual(bytes.fromhex(rows[0]["out"])[8], 7)
                rest = [(512, None)] * 5 if abi == "unknown" else [
                    (512, 6), (40, None), (20, 4), (512, None), (512, None),
                ]
                self.assertEqual([(len(r["out"]) // 2, r.get("rm_status")) for r in rows],
                                 expected + rest)

    def test_cli_rates_require_comparable_steps_and_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            gold, raw, report = (Path(td) / name for name in ("gold.json", "ours.jsonl", "report.json"))
            stock = _make_rm_control_record("/dev/nvidiactl", 0x20800102, 2, 0)
            step = replay_diff.step_of(dict(stock, pout="0102"), keep_payload=True)
            gold.write_text(json.dumps({"workloads": {"sample": [step]}}))
            cli = [sys.executable, str(ROOT / "tools/ioctl_capture/replay_diff.py")]
            for candidate, expected, summary in (
                (_make_rm_alloc_48_record("/dev/nvidia1", 0x40, 16, 0), None, "status n/a"),
                (stock, 100.0, "status 100.0%, payload 0/1 (n/a bytes)"),
                (_make_rm_control_record("/dev/nvidiactl", 0x20800102, 2, 1), 0.0, "status 0.0%"),
            ):
                with self.subTest(summary=summary):
                    raw.write_text(json.dumps(candidate) + "\n")
                    diff = subprocess.run(
                        [*cli, "diff", str(gold), "sample", str(raw), "--diff-payload",
                         "--json-report", str(report)], capture_output=True, text=True)
                    self.assertEqual(diff.returncode, 1, diff.stderr)
                    self.assertIn(summary, diff.stdout)
                    metrics = json.loads(report.read_text())["metrics"]
                    self.assertEqual(metrics["status_match_rate_pct"], expected)
                    self.assertIsNone(metrics["payload_byte_match_rate_pct"])
                    score = subprocess.run(
                        [*cli, "score", str(gold), f"sample:{raw}"], capture_output=True, text=True)
                    self.assertEqual(score.returncode, 0, score.stderr)
                    self.assertEqual(json.loads(score.stdout)["workloads"][0]["metrics"], metrics)

    def test_alignment_distinguishes_rm_parameter_sizes(self) -> None:
        for kind, field, identifier in (("control", "cmd", 0x20800101),
                                        ("alloc", "class", 0x40)):
            with self.subTest(kind=kind):
                first = {"kind": kind, field: identifier, "size": 16, "status": 0}
                last = dict(first, size=32, status=0x57)
                extra = dict(first, size=48)
                issues, metrics = replay_diff.analyze_workload(
                    "sample", [first, last], [first, extra, last])
                self.assertEqual(metrics["matched_steps"], 2)
                self.assertEqual(metrics["status_matches"], 2)
                self.assertEqual(issues, [
                    f"sample: extra in ours: {kind} {field}={identifier:#x} status=0 size=48",
                ])

                issues, metrics = replay_diff.analyze_workload(
                    "sample", [first], [dict(first, size=32)])
                self.assertEqual(metrics["matched_steps"], 0)
                self.assertEqual(issues, [
                    f"sample: missing in ours: {kind} {field}={identifier:#x} status=0 size=16",
                    f"sample: extra in ours: {kind} {field}={identifier:#x} status=0 size=32",
                ])

                # A single-size divergence also carries its stable size.
                issues, _ = replay_diff.analyze_workload(
                    "sample", [first], [first, first])
                self.assertEqual(issues, [
                    f"sample: extra in ours: {kind} {field}={identifier:#x} status=0 size=16",
                ])

    def test_baseline_keeps_size_identity_after_other_size_disappears(self) -> None:
        for kind, make, identifier in (
            ("control", _make_rm_control_record, 0x20800101),
            ("alloc", _make_rm_alloc_48_record, 0x40),
        ):
            for direction in ("extra", "missing"):
                with self.subTest(kind=kind, direction=direction), tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    golden, candidate, baseline, report = (
                        root / name for name in ("gold.json", "cand.jsonl", "base.json", "report.json")
                    )
                    records = [make("/dev/nvidia1", identifier, size, 0) for size in (16, 32, 48)]
                    def compare(gold, cand, update=False):
                        golden.write_text(json.dumps({"workloads": {"sample": [
                            replay_diff.step_of(r) for r in gold
                        ]}}))
                        candidate.write_text("".join(json.dumps(r) + "\n" for r in cand))
                        args = ["diff", str(golden), "sample", str(candidate),
                                "--baseline", str(baseline), "--json-report", str(report)]
                        with redirect_stdout(io.StringIO()):
                            rc = replay_diff.main(args + (["--update-baseline"] if update else []))
                        return rc, json.loads(report.read_text())

                    gold, cand = ([], records[:2]) if direction == "extra" else (records[:2], [])
                    self.assertEqual(compare(gold, cand, update=True)[0], 0)
                    accepted = json.loads(baseline.read_text())
                    self.assertEqual(len(accepted), 2)
                    # Keep the same golden transcript for both comparisons.
                    reduced = (gold, records[:1]) if direction == "extra" else (gold, records[1:2])
                    rc, result = compare(*reduced)
                    self.assertEqual(rc, 0)
                    self.assertEqual(result["new"], [])
                    self.assertEqual(len(result["fixed"]), 1)
                    self.assertTrue(result["fixed"][0].endswith("size=32"))
                    self.assertEqual(len(result["divergences"]), 1)
                    self.assertTrue(result["divergences"][0].endswith("size=16"))
                    # A different size is never accepted by a prior entry.
                    if direction == "extra":
                        rc, result = compare(gold, records[2:])
                    else:
                        rc, result = compare([*gold, records[2]], records[:2])
                    self.assertEqual(rc, 1)
                    self.assertEqual(len(result["new"]), 1)
                    self.assertTrue(result["new"][0].endswith("size=48"))
                    # A size-free legacy entry cannot identify the accepted size.
                    baseline.write_text(json.dumps([s.rsplit(" size=", 1)[0] for s in accepted]))
                    self.assertEqual(compare(*reduced)[0], 1)

    def test_inforom_object_input_selector(self) -> None:
        for pin, expected in (
            ("4543430000", "454343"),
            ("454343ffff", "454343"),
            ("454343", None),
            ("bad hex", None),
            (None, None),
        ):
            with self.subTest(pin=pin):
                record = _make_rm_control_record("/dev/nvidiactl", 0x2080014b, 5, 0)
                record["pin"] = pin
                self.assertEqual(replay_diff.step_of(record).get("inforom_object"), expected)

    def test_inforom_alignment_distinguishes_objects_and_preserves_legacy_labels(self) -> None:
        def query(tag, status):
            record = _make_rm_control_record("/dev/nvidiactl", 0x2080014b, 5, status)
            record["pin"] = (tag + bytes(2)).hex()
            return replay_diff.step_of(record)

        obd, pwr, ecc = query(b"OBD", 0), query(b"PWR", 0x57), query(b"ECC", 0)
        gold = [obd, pwr]
        issues, metrics = replay_diff.analyze_workload("smi", gold, [obd, ecc, pwr])
        self.assertEqual(issues, [
            "smi: extra in ours: control cmd=0x2080014b inforom_object=454343 status=0 size=5",
        ])
        self.assertEqual(metrics["status_matches"], 2)
        oversized = _make_rm_control_record("/dev/nvidiactl", replay_diff.INFOROM_OBJECT_VERSION, 6, 0x57)
        oversized["pin"] = "505752000000"
        step = replay_diff.step_of(oversized)
        self.assertNotIn("inforom_object", step)
        issues, _ = replay_diff.analyze_workload("smi", [pwr], [step])
        self.assertEqual(len(issues), 2)
        changed = dict(pwr, status=0)
        issues, _ = replay_diff.analyze_workload("smi", gold, [obd, changed])
        self.assertEqual(issues, [
            "smi: control cmd=0x2080014b inforom_object=505752: stock status=87 size=5 ours status=0 size=5",
        ])
        legacy = [{k: v for k, v in step.items() if k != "inforom_object"} for step in gold]
        for left, right in ((legacy, gold), (gold, legacy)):
            with self.subTest(left=left, right=right):
                self.assertEqual(replay_diff.analyze_workload("smi", left, right)[0], [])
        # A partial trace must retain the legacy label rather than split a query
        # whose selector was not recorded.
        issues, _ = replay_diff.analyze_workload("smi", gold, [legacy[0], changed])
        self.assertEqual(issues, [
            "smi: control cmd=0x2080014b: stock status=87 size=5 ours status=0 size=5",
        ])

    def test_shim_compiles_cleanly_and_preserves_errno_on_non_nvidia_fd(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            so_path = root / "nv_ioctl_capture.so"
            next_so = root / "next_ioctl.so"
            next_c = root / "next_ioctl.c"
            probe_c = root / "probe.c"
            probe_bin = root / "probe"

            subprocess.run(
                [
                    "gcc",
                    "-shared",
                    "-fPIC",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-o",
                    str(so_path),
                    str(ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"),
                    "-ldl",
                    "-pthread",
                ],
                check=True,
            )

            # Second LD_PRELOAD shim standing in for libc ioctl(): verifies incoming errno
            # was restored after readlink("/proc/self/fd/-1") failed with ENOENT, and returns
            # 0 without modifying errno so a missing restore after real_ioctl() would fail too.
            next_c.write_text(
                """
#include <errno.h>
#include <stdio.h>

int ioctl(int fd, unsigned long req, ...) {
    (void)fd;
    if (req == 0x1234UL) {
        if (errno != EACCES) {
            fprintf(stderr, "incoming errno clobbered before real_ioctl: got %d expected %d\\n", errno, EACCES);
            errno = EIO;
            return -1;
        }
        return 0;
    }
    errno = ENOTTY;
    return -1;
}
"""
            )
            subprocess.run(
                ["gcc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", "-o", str(next_so), str(next_c)],
                check=True,
            )

            probe_c.write_text(
                """
#include <errno.h>
#include <stdio.h>
#include <sys/ioctl.h>

int main(void) {
    errno = EACCES;
    int rc = ioctl(-1, 0x1234UL, (void *)0);
    if (rc != 0 || errno != EACCES) {
        fprintf(stderr, "sentinel errno not preserved: rc=%d errno=%d\\n", rc, errno);
        return 1;
    }
    errno = 0;
    rc = ioctl(-1, 0x5678UL, (void *)0);
    if (rc != -1 || errno != ENOTTY) {
        fprintf(stderr, "real_ioctl errno not preserved: rc=%d errno=%d\\n", rc, errno);
        return 2;
    }
    return 0;
}
"""
            )
            subprocess.run(["gcc", "-O2", "-o", str(probe_bin), str(probe_c)], check=True)
            env = dict(
                os.environ,
                LD_PRELOAD=f"{so_path}:{next_so}",
                NV_CAPTURE_OUT=str(root / "out.jsonl"),
            )
            subprocess.run([str(probe_bin)], env=env, check=True)
            self.assertFalse((root / "out.jsonl").exists())

    def test_golden_rejects_duplicate_workload_names_before_writing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            output = root / "golden.json"
            output.write_text("previous golden")
            args = ["golden"]
            for index in range(2):
                raw = root / str(index) / "sample.jsonl"
                raw.parent.mkdir()
                raw.write_text(json.dumps(_make_rm_control_record("/dev/nvidiactl", 0x20800101, 16, index)))
                args.append(str(raw))
            error = io.StringIO()
            with redirect_stderr(error):
                self.assertEqual(replay_diff.main([*args, "-o", str(output)]), 2)
            self.assertIn("duplicate workload 'sample'", error.getvalue())
            self.assertEqual(output.read_text(), "previous golden")

    def test_controls_cli_reproduces_stock_table(self) -> None:
        capture = ROOT / "captures" / "golden" / "stock-620.73.04.json"
        expected = (ROOT / "captures" / "golden" / "controls.tsv").read_text()
        result = subprocess.run(
            [sys.executable, str(ROOT / "tools/ioctl_capture/replay_diff.py"),
             "controls", str(capture)], capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], "# cmd\tparams_size\tstatus\tcount")
        self.assertEqual(
            result.stdout.splitlines()[1:],
            [line for line in expected.splitlines() if line and not line.startswith("#")],
        )

    def test_controls_cli_rejects_malformed_input_without_partial_output(self) -> None:
        good = {"kind": "control", "cmd": 1, "size": 4, "status": 0}
        for bad in [dict(good, size=None), dict(good, cmd=True), dict(good, status=-1),
                    {"kind": "control", "cmd": 1, "size": 4}]:
            with self.subTest(bad=bad), tempfile.TemporaryDirectory() as td:
                path = Path(td) / "golden.json"
                path.write_text(json.dumps({"workloads": {"sample": [good, bad]}}))
                result = subprocess.run(
                    [sys.executable, str(ROOT / "tools/ioctl_capture/replay_diff.py"),
                     "controls", str(path)], capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertIn("sample: incomplete RM control record", result.stderr)

    def test_golden_controls_tsv_matches_stock_capture(self) -> None:
        capture = ROOT / "captures" / "golden" / "stock-620.73.04.json"
        tsv = ROOT / "captures" / "golden" / "controls.tsv"
        expected = _group_capture_controls(capture)
        self.assertGreater(len(expected), 0)
        mismatches = _diff_controls_tsv(capture, tsv)
        self.assertEqual(mismatches, [], "\n".join(mismatches))

    def test_controls_tsv_detects_missing_or_altered_counts(self) -> None:
        capture = ROOT / "captures" / "golden" / "stock-620.73.04.json"
        tsv = ROOT / "captures" / "golden" / "controls.tsv"
        lines = tsv.read_text(encoding="utf-8").splitlines()
        first_data_idx = next(i for i, line in enumerate(lines) if line.strip() and not line.lstrip().startswith("#"))
        first_cols = lines[first_data_idx].split("\t")
        first_cmd = first_cols[0]

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)

            # Dropping a row from controls.tsv must fail and identify the missing command.
            dropped = root / "dropped.tsv"
            dropped.write_text(
                "\n".join(lines[:first_data_idx] + lines[first_data_idx + 1 :]) + "\n",
                encoding="utf-8",
            )
            mismatches = _diff_controls_tsv(capture, dropped)
            self.assertEqual(len(mismatches), 1)
            self.assertIn(f"cmd={first_cmd}", mismatches[0])
            self.assertIn("actual count=0", mismatches[0])

            # Changing a count by one must fail and report both expected and actual counts.
            altered = root / "altered.tsv"
            orig_count = int(first_cols[3], 0)
            altered_cols = [*first_cols[:3], str(orig_count + 1)]
            altered_lines = list(lines)
            altered_lines[first_data_idx] = "\t".join(altered_cols)
            altered.write_text("\n".join(altered_lines) + "\n", encoding="utf-8")
            mismatches = _diff_controls_tsv(capture, altered)
            self.assertEqual(len(mismatches), 1)
            self.assertIn(f"cmd={first_cmd}", mismatches[0])
            self.assertIn(f"expected count={orig_count}", mismatches[0])
            self.assertIn(f"actual count={orig_count + 1}", mismatches[0])


if __name__ == "__main__":
    unittest.main()
