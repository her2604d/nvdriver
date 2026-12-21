"""Run the actual level-9 caller and NVDEC sequence with scripted time and IO."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class StartupBudgetTests(unittest.TestCase):
    def test_startup(self):
        source = (ROOT / "src/nvidia/kernel/pmu_bringup.rs").read_text()

        # Like test_rmapi_gr_interrupt.py, link only the kernel code under test.
        # Omit unrelated engine setup between the NVDEC and shared video passes.
        def between(start, end, text=source):
            first = text.index(start)
            return text[first:text.index(end, first)]

        def function(name):
            return between(f"fn {name}(", "\n}\n") + "\n}"

        fbq = source.split("impl pmu_fbq::Io for PmuIo", 1)[1]
        runtime = source.split("fn run_runtime_engines(", 1)[1].split(") {", 1)[1]
        production = "\n".join([
            between("const STEP_FILLS:", "const PAGE:"),
            function("status_code"),
            between("macro_rules! field", "/// Register, BAR2"),
            "impl PmuIo<'_, '_> {",
            between("    fn deadline(", "    fn expired("),
            between("    fn write32(", "    fn surface_read(", fbq),
            "}",
            function("runtime_nvdec_boot"),
            between("const NVENC_FALCON_BASES:", "fn runtime_video_mask"),
            function("runtime_video_mask"),
            function("runtime_video_unload"),
            "impl Start<'_> { fn run(&mut self, guard: &mut Registers, loaded: (), reload: ()) {",
            between("        if self.steps & STEP_FILLS", "\n}\n") + "\n}",
            "fn run_runtime_engines(io: &mut PmuIo, nvdec_wpr_addr: Option<u64>,"
            " _: (), _: (), _: (), _: &mut ()) {",
            runtime.split("let mut nvlink_ready", 1)[0],
            between("let video_mask = runtime_video_mask", "let mut pmu_stack").rsplit("{", 1)[0],
            "    steady_state(io); }",
            "fn reset_budget(mut reset_io: &mut PmuIo, loaded: ()) -> bool {",
            between("*field!(reset_io, budget) = Some", "// Clear PFIFO TRIGGER"),
            "    fecs_ok }",
        ])
        libs = subprocess.check_output(
            [sys.executable, "tools/ensure_host_rlibs.py"], cwd=ROOT, text=True
        ).strip()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "startup.rs"
            path.write_text(production + Path(__file__).with_suffix(".rs").read_text())
            runner = path.with_suffix("")
            subprocess.run([
                os.environ.get("RUSTC", "rustc"), "--edition=2024", "--test", "-Dwarnings",
                "-L", f"dependency={libs}", "--extern", f"nv_rs_abi={libs}/libnv_rs_abi.rlib",
                "--extern", f"nv_rs_core={libs}/libnv_rs_core.rlib", path, "-o", runner,
            ], cwd=ROOT, check=True)
            subprocess.run([runner], check=True)


if __name__ == "__main__":
    unittest.main()
