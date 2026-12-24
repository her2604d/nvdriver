"""profile_values honours its prefix, including source-choice fields and the FMC zeroing fallback.

A heap-only caller (`fw_heap`, prefix `layout.fw_heap.`) must not see `uvm_faults.prefetch_fatal`, and a
narrow FMC prefix must not gain the offsets the no-TDISP fallback writes for a full extraction.
"""
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import gmc_facts  # noqa: E402

UVM_REL = "kernel-open/nvidia-uvm/uvm_gpu_replayable_faults.c"
# The 620 shape: prefetch is not fatal. The 615 shape is the same assignment without the access-type test.
UVM_620 = (
    "current_entry->is_fatal = (current_entry->fault_type >= UVM_FAULT_TYPE_FATAL)"
    " && (current_entry->fault_access_type != UVM_FAULT_ACCESS_TYPE_PREFETCH);\n"
)
HEAP_H = "src/nvidia/inc/kernel/gpu/gsp/gsp_fw_heap.h"
HEAP_C = "src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c"
FMC_OFFSETS = (
    "layout.fmc.boot_gsp_rm_params",
    "layout.fmc.gsp_rm_params",
    "layout.fmc.gsp_rm_mem_params",
    "layout.fmc.gsp_tdisp_params",
)


def write(root: Path, rel: str, text: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def heap_tree(root: Path, uvm: str) -> dict:
    """A tree whose heap source facts resolve, plus a UVM file that would otherwise leak into the result."""
    write(root, UVM_REL, uvm)
    write(root, HEAP_H,
          "#define GSP_FW_HEAP_PARAM_UCODE_RECLAIM_TU10X (3 << 20)\n"
          "#define GSP_FW_HEAP_PARAM_UCODE_RECLAIM_GA10X (5 << 20)\n")
    write(root, HEAP_C, "void use(void) { fwHeapParamUcodeReclaim = 1; }\n")
    return {fact: 1 for field, fact in gmc_facts.PROFILE_FACTS.items() if field.startswith(gmc_facts.FW_HEAP_PREFIX)}


class PrefixFilter(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def test_heap_only_extraction_returns_only_heap_fields(self):
        facts = heap_tree(self.root, UVM_620)
        values, missing = gmc_facts.profile_values(self.root, facts, gmc_facts.FW_HEAP_PREFIX)
        self.assertEqual(missing, {})
        self.assertTrue(values)
        for field in values:
            self.assertTrue(field.startswith(gmc_facts.FW_HEAP_PREFIX), field)
        self.assertNotIn("uvm_faults.prefetch_fatal", values)
        # The same keys fw_heap keeps after stripping the prefix.
        stripped = {field.removeprefix(gmc_facts.FW_HEAP_PREFIX) for field in values}
        self.assertNotIn("uvm_faults.prefetch_fatal", stripped)
        self.assertEqual(values["layout.fw_heap.ucode_reclaim_tu10x"], 3 << 20)
        self.assertEqual(values["layout.fw_heap.ucode_reclaim_ga10x"], 5 << 20)
        self.assertEqual(values["layout.fw_heap.os_size_libos2"], 1)

    def test_unmatched_uvm_choice_does_not_fail_a_heap_extraction(self):
        facts = heap_tree(self.root, "int unrelated;\n")
        values, missing = gmc_facts.profile_values(self.root, facts, gmc_facts.FW_HEAP_PREFIX)
        self.assertEqual(missing, {})
        self.assertNotIn("uvm_faults.prefetch_fatal", values)

    def test_empty_prefix_still_extracts_the_uvm_choice(self):
        heap_tree(self.root, UVM_620)
        values, missing = gmc_facts.profile_values(self.root, {}, "")
        self.assertIs(values["uvm_faults.prefetch_fatal"], False)
        self.assertNotIn("uvm_faults.prefetch_fatal", missing)

    def test_fmc_prefix_keeps_the_zeroed_size_and_drops_offsets(self):
        write(self.root, UVM_REL, UVM_620)
        facts = {"fmc.sizeof": 128, "fmc.bootGspRmParams": 8, "fmc.gspRmParams": 16, "fmc.gspRmMemParams": 24}
        values, missing = gmc_facts.profile_values(self.root, facts, "layout.fmc.bytes")
        self.assertEqual(values, {"layout.fmc.bytes": 0})
        for field in FMC_OFFSETS:
            self.assertNotIn(field, values)
            self.assertNotIn(field, missing)
        self.assertNotIn("uvm_faults.prefetch_fatal", values)
        self.assertNotIn("uvm_faults.prefetch_fatal", missing)

    def test_full_extraction_zeros_the_whole_fmc_block_without_tdisp(self):
        facts = {"fmc.sizeof": 128, "fmc.bootGspRmParams": 8, "fmc.gspRmParams": 16, "fmc.gspRmMemParams": 24}
        values, missing = gmc_facts.profile_values(self.root, facts, "")
        self.assertEqual(values["layout.fmc.bytes"], 0)
        for field in FMC_OFFSETS:
            self.assertEqual(values[field], 0)
        self.assertNotIn("layout.fmc.gsp_tdisp_params", missing)

    def test_fmc_prefix_of_the_block_zeros_every_fmc_field(self):
        facts = {"fmc.sizeof": 128, "fmc.bootGspRmParams": 8}
        values, _missing = gmc_facts.profile_values(self.root, facts, "layout.fmc.")
        self.assertEqual(values["layout.fmc.bytes"], 0)
        for field in FMC_OFFSETS:
            self.assertEqual(values[field], 0)

    def test_a_single_fmc_field_has_its_full_extraction_value(self):
        facts = {"fmc.sizeof": 128, "fmc.bootGspRmParams": 64, "fmc.gspRmParams": 16, "fmc.gspRmMemParams": 24}
        full, _missing = gmc_facts.profile_values(self.root, facts, "")
        for field in ("layout.fmc.bytes", *FMC_OFFSETS):
            with self.subTest(field=field):
                values, missing = gmc_facts.profile_values(self.root, facts, field)
                self.assertEqual(values, {field: full[field]})
                self.assertEqual(missing, {})

    def test_tdisp_fact_keeps_the_measured_fmc_layout(self):
        facts = {"fmc.sizeof": 128, "fmc.gspTdispParams": 32, "fmc.bootGspRmParams": 8}
        values, _missing = gmc_facts.profile_values(self.root, facts, "")
        self.assertEqual(values["layout.fmc.bytes"], 128)
        self.assertEqual(values["layout.fmc.gsp_tdisp_params"], 32)
        self.assertEqual(values["layout.fmc.boot_gsp_rm_params"], 8)


if __name__ == "__main__":
    unittest.main()
