"""Both activation paths read the InfoROM flash file system.

No host test can run an activation, so this checks the source order of the calls."""

import re
import unittest
from pathlib import Path

KERNEL = Path(__file__).resolve().parents[2] / "src/nvidia/kernel"


class FlashInfoRomActivationTests(unittest.TestCase):
    def calls(self, name, file="rmapi_node.rs"):
        """The InfoROM steps the function `name` calls, in source order, comments left out."""
        functions = re.findall(
            rf"^(?:pub\S* )?unsafe fn {name}\(.*?^}}$", (KERNEL / file).read_text(encoding="utf-8"), re.M | re.S
        )
        self.assertEqual(len(functions), 1, name)
        code = re.sub(r"//[^\n]*|/\*.*?\*/", "", functions[0].split(f"{name}(", 1)[1], flags=re.S)
        return re.findall(
            r"\b((?:populate_live_inforom|refresh_flash_inforom|seed_legacy_inforom|read_legacy_inforom"
            r"|activate_tesla_clocks|activate_gp100_inforom|run_without_node_lock"
            r"|apply_live_inforom_retired_pages)(?=\()|read_gv100_ecc_units\([^;]*;)",
            " ".join(code.split()),
        )

    def test_gv100_reads_it_between_the_flat_scan_and_the_retired_pages(self):
        self.assertEqual(
            self.calls("finish_runtime_activation"),
            ["populate_live_inforom", "refresh_flash_inforom",
             "read_gv100_ecc_units( ecc_report_disabled(), try_rd, );", "apply_live_inforom_retired_pages"],
        )

    def test_pascal_reads_it_once_before_the_flat_scan(self):
        self.assertEqual(
            self.calls("activate_legacy_runtime"),
            [
                "seed_legacy_inforom",
                "read_legacy_inforom",
                "populate_live_inforom",
                "apply_live_inforom_retired_pages",
            ],
        )
        self.assertEqual(
            self.calls("seed_legacy_inforom", "rmapi_inforom.rs"), ["activate_tesla_clocks"]
        )
        self.assertEqual(
            self.calls("read_legacy_inforom", "rmapi_inforom.rs"),
            ["run_without_node_lock", "activate_gp100_inforom"],
        )


if __name__ == "__main__":
    unittest.main()
