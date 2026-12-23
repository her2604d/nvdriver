#!/usr/bin/env python3
"""Offline unit tests for tools/{dual_gpu_parity.py,gpu_binding.py,run_stage8b.sh}."""

from __future__ import annotations

import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import dual_gpu_parity  # noqa: E402
import gpu_binding  # noqa: E402


class DualGpuParityTests(unittest.TestCase):
    def test_health_requires_a_successful_process_listing(self) -> None:
        failed = subprocess.CompletedProcess(["ps"], 1, "", "process list unavailable")
        with (mock.patch.object(dual_gpu_parity.Path, "read_text", return_value="0"),
              mock.patch.object(subprocess, "run", return_value=failed)):
            with self.assertRaisesRegex(SystemExit, "process list unavailable"):
                dual_gpu_parity.check_health()

    def test_health_detects_a_blocked_nvidia_task(self) -> None:
        for listing, healthy in (("STAT COMMAND\nS nvidia-helper\n", True),
                                 ("STAT COMMAND\nD nv_open_q\n", False)):
            with self.subTest(listing=listing):
                ps = subprocess.CompletedProcess(["ps"], 0, listing, "")
                with (mock.patch.object(dual_gpu_parity.Path, "read_text", return_value="128"),
                      mock.patch.object(subprocess, "run", return_value=ps)):
                    self.assertEqual(dual_gpu_parity.check_health(), (128, healthy))

    def test_dmesg_timestamp_and_filter(self) -> None:
        sample = "\n".join([
            "[   10.500000] nvidia_rs: old line",
            "[   12.250000] unrelated kernel line",
            "[  100.125000] nvidia_rs: 0000:b3:00.0 4752001a 00000000",
            "[  101.000000] pci 0000:b3:00.0: unbound",
        ])
        self.assertEqual(dual_gpu_parity.last_dmesg_timestamp(sample), 101.0)
        filtered = dual_gpu_parity.filter_dmesg_since(sample, 12.25, "0000:b3:00.0")
        self.assertNotIn("old line", filtered)
        self.assertNotIn("unrelated", filtered)
        self.assertIn("4752001a 00000000", filtered)
        self.assertIn("unbound", filtered)

    def test_parse_last_json_skips_trailing_braced_noise(self) -> None:
        stdout = "\n".join([
            "starting test",
            '{"passed": true, "digest": "abc"}',
            "{non-json diagnostic line}",
            '{"diagnostic": "valid JSON but not a CUDA result"}',
        ])
        self.assertEqual(dual_gpu_parity.parse_last_json(stdout), {"passed": True, "digest": "abc"})

    def test_compare_distinct_gpu_uuids_but_keep_all_functional_fields(self) -> None:
        stock = {"passed": True, "uuid": "a" * 32, "attributes": {"clock_rate": 1300}}
        rust = {**stock, "uuid": "b" * 32}
        self.assertEqual(dual_gpu_parity.compare_suite_results(stock, rust), [])
        rust["attributes"] = {"clock_rate": 1200}
        diff = dual_gpu_parity.compare_suite_results(stock, rust)
        self.assertEqual(diff, [{"field": "attributes.clock_rate", "stock": 1300, "rust": 1200}])
        self.assertEqual(stock["uuid"], "a" * 32)
        self.assertEqual(rust["uuid"], "b" * 32)

    def test_compare_rejects_missing_invalid_and_shared_gpu_uuids(self) -> None:
        stock = {"passed": True, "uuid": "a" * 32}
        for uuid in (None, "malformed", "0" * 32, stock["uuid"]):
            with self.subTest(uuid=uuid):
                diffs = dual_gpu_parity.compare_suite_results(stock, {**stock, "uuid": uuid})
                self.assertEqual([diff["field"] for diff in diffs], ["uuid"])

    def test_main_passes_for_identical_results_from_distinct_devices(self) -> None:
        stock = {"passed": True, "uuid": "a" * 32, "kernel_digests": ["0x1234"]}
        rust = {**stock, "uuid": "b" * 32}
        stdout = iter([
            json.dumps(stock), "[   1.0] nvidia_rs: previous run", "", "", json.dumps(rust),
            "[   2.0] nvidia_rs: 0000:b3:00.0 4752001a 00000000",
        ])
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            suite = base / "suite"
            suite.touch()
            report = base / "report.json"

            def fake_exists(path):
                if path == Path(f"/sys/bus/pci/devices/{dual_gpu_parity.RUST_BDF}/driver"):
                    return True
                return path == suite

            def fake_run(cmd, **_kwargs):
                return subprocess.CompletedProcess(cmd, 0, next(stdout), "")

            with (mock.patch.object(sys, "argv", ["dual_gpu_parity", "--no-rebind"]),
                  mock.patch.object(Path, "exists", fake_exists),
                  mock.patch.multiple(dual_gpu_parity, SUITE_BIN=suite, SUITE_SRC=suite,
                                      REPORT_OUT=report, OUT_DIR=base),
                  mock.patch.object(dual_gpu_parity, "check_health", return_value=(0, True)),
                  mock.patch.object(dual_gpu_parity, "sh", side_effect=fake_run),
                  mock.patch.object(dual_gpu_parity, "teardown_nvidia_rs", return_value=[]),
                  contextlib.redirect_stdout(io.StringIO())):
                self.assertEqual(dual_gpu_parity.main(), 0)
            result = json.loads(report.read_text())
            self.assertTrue(result["passed"])
            self.assertEqual(result["stock_result"], stock)
            self.assertEqual(result["rust_result"], rust)
            self.assertEqual(result["diffs"], [])

    def test_has_new_oops_taint(self) -> None:
        self.assertFalse(dual_gpu_parity.has_new_oops_taint(12288, 12288))
        self.assertTrue(dual_gpu_parity.has_new_oops_taint(12288, 12288 | (1 << 7)))
        # Pre-existing oops bit does not falsely count as a new oops.
        self.assertFalse(dual_gpu_parity.has_new_oops_taint(1 << 7, 1 << 7))

    def test_teardown_nvidia_rs_attempts_all_steps_and_reports_failures(self) -> None:
        calls: list[str] = []

        def fake_run(cmd: str, check: bool = True):
            calls.append(cmd)
            rc = 1 if "unbind" in cmd or "rmmod" in cmd else 0
            return subprocess.CompletedProcess(cmd, rc, "", "")

        errors = dual_gpu_parity.teardown_nvidia_rs(
            "0000:b3:00.0",
            insmod_done=True,
            run_cmd=fake_run,
            path_exists=lambda _p: True,
        )
        self.assertEqual(len(calls), 3)
        self.assertTrue(any("unbind" in e for e in errors))
        self.assertTrue(any("rmmod" in e for e in errors))

    def test_teardown_nvidia_rs_continues_after_timeout_exception(self) -> None:
        calls: list[str] = []

        def fake_run(cmd: str, check: bool = True):
            calls.append(cmd)
            if "unbind" in cmd:
                raise subprocess.TimeoutExpired(cmd, 45)
            return subprocess.CompletedProcess(cmd, 0, "", "")

        errors = dual_gpu_parity.teardown_nvidia_rs(
            "0000:b3:00.0",
            insmod_done=True,
            run_cmd=fake_run,
            path_exists=lambda _p: True,
        )
        self.assertEqual(len(calls), 3)
        self.assertTrue(any("TimeoutExpired" in e for e in errors))


class GpuBindingTests(unittest.TestCase):
    def test_check_no_d_state_fails_closed_when_ps_fails(self) -> None:
        failed = subprocess.CompletedProcess(["ps", "-eo", "stat,comm"], 1, "", "permission denied")
        with mock.patch.object(gpu_binding.subprocess, "run", return_value=failed):
            with self.assertRaises(SystemExit) as ctx:
                gpu_binding.check_no_d_state()
        self.assertIn("ps", str(ctx.exception))
    def test_normalize_bdf_and_domain_isolation(self) -> None:
        self.assertEqual(gpu_binding.normalize_bdf("00000000:1A:00.0"), "0000:1a:00.0")
        self.assertEqual(gpu_binding.normalize_bdf("0000:b3:00.0"), "0000:b3:00.0")
        self.assertEqual(gpu_binding.normalize_bdf("00010000:1a:00.0"), "10000:1a:00.0")
        self.assertNotEqual(
            gpu_binding.normalize_bdf("00010000:1a:00.0"),
            gpu_binding.normalize_bdf("0000:1a:00.0"),
        )
        self.assertIsNone(gpu_binding.normalize_bdf("not-a-bdf"))

    def test_parse_smi_row_handles_numeric_and_na(self) -> None:
        out = "\n".join([
            "00000000:1A:00.0, 0, Tesla V100-SXM2-32GB",
            "00000000:B3:00.0, [N/A], Tesla V100-SXM2-32GB",
            "00010000:1A:00.0, 512, Tesla V100-SXM2-32GB",
        ])
        row0 = gpu_binding.parse_smi_row(out, "0000:1a:00.0")
        self.assertEqual(row0["memory_used_mib"], 0)
        row_na = gpu_binding.parse_smi_row(out, "0000:b3:00.0")
        self.assertIsNone(row_na["memory_used_mib"])
        self.assertEqual(row_na["memory_used_raw"], "[N/A]")


class RunStage8bTests(unittest.TestCase):
    def test_shell_syntax_and_posix_awk_under_system_awk(self) -> None:
        subprocess.run(["sh", "-n", str(ROOT / "tools" / "run_stage8b.sh")], check=True)
        dmesg = "[   10.5] nvidia_rs: old\n[  100.25] nvidia_rs: new\n"
        ts_prog = 'END { if (match($0, /^\\[[ ]*[0-9]+\\.[0-9]+\\]/)) { s = substr($0, RSTART, RLENGTH); gsub(/[^0-9.]/, "", s); print s } else print 0 }'
        ts = subprocess.check_output(["awk", ts_prog], input=dmesg, text=True).strip()
        self.assertEqual(ts, "100.25")
        filt_prog = '{ if (match($0, /^\\[[ ]*[0-9]+\\.[0-9]+\\]/)) { s = substr($0, RSTART, RLENGTH); gsub(/[^0-9.]/, "", s); if ((s + 0) > (ts + 0)) print } }'
        filtered = subprocess.check_output(["awk", "-v", "ts=10.5", filt_prog], input=dmesg, text=True)
        self.assertEqual(filtered.strip(), "[  100.25] nvidia_rs: new")


if __name__ == "__main__":
    unittest.main()
