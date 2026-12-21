"""Exercise verbatim GV100 VOLT_RAIL status and load callers with scripted IO."""

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
FUNCTIONS = [
    "pmu_log_halt_icd",
    "pmu_handle_halted_cpuctl",
    "pmu_handle_if_halted",
    "pmu_stage_volt_group",
    "pmu_encode_rpc_status",
    "pmu_exec_boardobjgrp_rpc",
    "pmu_exec_unit_grp_rpc",
    "pmu_exec_volt_grp_rpc",
    "runtime_pmu_therm_load",
    "runtime_pmu_volt_rail_status",
    "runtime_pmu_volt_get_live_uv",
    "runtime_pmu_volt_step_live",
    "runtime_pmu_volt_ask",
    "runtime_pmu_volt_load",
    "runtime_pmu_volt_init_and_scale",
    "runtime_pmu_volt_restore_to",
]


def extract_production(bringup_path: Path) -> str:
    source = bringup_path.read_text(encoding="utf-8")
    chunks = []
    for name in FUNCTIONS:
        marker = f"fn {name}("
        start = source.index(marker)
        end = source.index("\n}", start) + 2
        body = source[start:end]
        body = body.replace("crate::clock::", "clock::")
        body = body.replace(
            "field!(io, transport).has_failed()",
            "io.state.transport.borrow().has_failed()",
        )
        body = body.replace(
            "field!(io, volt_pacing).due(",
            "io.state.volt_pacing.borrow().due(",
        )
        body = re.sub(r"unsafe \{\s*(nv_rs_[^}]*?)\s*\}", r"\1", body, flags=re.S)
        chunks.append(body)
    return "\n\n".join(chunks) + "\n"


class VoltRailStatusCallerTests(unittest.TestCase):
    def test_volt_rail_status_callers(self):
        production = extract_production(ROOT / "src/nvidia/kernel/pmu_bringup.rs")
        harness = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        libs = subprocess.check_output(
            [sys.executable, "tools/ensure_host_rlibs.py"], cwd=ROOT, text=True
        ).strip()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "volt_rail_status.rs"
            path.write_text(harness.replace("/* PRODUCTION */", production), encoding="utf-8")
            runner = path.with_suffix("")
            subprocess.run(
                [
                    os.environ.get("RUSTC", "rustc"),
                    "--edition=2024",
                    "--test",
                    "-Dwarnings",
                    "-L",
                    f"dependency={libs}",
                    "--extern",
                    f"nv_rs_abi={libs}/libnv_rs_abi.rlib",
                    "--extern",
                    f"nv_rs_core={libs}/libnv_rs_core.rlib",
                    path,
                    "-o",
                    runner,
                ],
                cwd=ROOT,
                check=True,
            )
            subprocess.run([runner, "--test-threads=1"], check=True)


if __name__ == "__main__":
    unittest.main()
