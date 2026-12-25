#!/usr/bin/env python3
"""Exercise the actual PCIe DSN capability walk with scripted config reads.

Extracts the production extended-capability walk and both capability helpers
verbatim. Checks that a completed walk proves absence while a failed header read
is reported as unreadable (nonzero), not absent. Does not validate kernel config
locking or hardware.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from test_bar_resources import function


def main():
    root = Path(__file__).resolve().parents[2]
    out = root / "target/dsn-capability"
    out.mkdir(parents=True, exist_ok=True)
    source = root / "kernel-open/nvidia/gpu_owner.c"
    fixture = root / "tests/pci-mock/dsn_capability_fixture.c"
    text = source.read_text()
    names = [
        "nv_rs_pci_ext_capability_present",
        "nv_rs_pci_dsn_capable",
        "nv_rs_pci_upstream_bridge_dsn_capable",
    ]
    generated = "".join(function(text, name) for name in names)
    (out / "dsn_capability_production.inc").write_text(generated)
    cc = os.environ.get("CC", "cc")
    cmd = [cc, "-std=c11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter",
           "-I" + str(out), str(fixture), "-o", str(out / "fixture")]
    inputs = [source, fixture, Path(__file__).resolve(), root / "tools/test_bar_resources.py"]
    receipt = {
        "inputs": {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
                   for p in inputs},
        "extracted_sha256": hashlib.sha256(generated.encode()).hexdigest(),
        "actual_methods": names,
        "scope": __doc__,
    }
    build = subprocess.run(cmd, capture_output=True, text=True)
    receipt["build"] = {"exit_code": build.returncode, "stdout": build.stdout,
                        "stderr": build.stderr}
    result = build.returncode
    print(build.stdout, end="")
    print(build.stderr, end="", file=sys.stderr)
    if build.returncode == 0:
        run = subprocess.run([str(out / "fixture")], capture_output=True, text=True)
        receipt["run"] = {"exit_code": run.returncode, "stdout": run.stdout,
                          "stderr": run.stderr}
        print(run.stdout, end="")
        print(run.stderr, end="", file=sys.stderr)
        result = run.returncode
    receipt["passed"] = result == 0
    (out / "result.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return result


class DsnCapabilityWalkTest(unittest.TestCase):
    def test_fixture_passes(self):
        self.assertEqual(main(), 0)


if __name__ == "__main__":
    sys.exit(main())
