"""Compare captures in which RM assigns a previously released root handle again."""
import json
from pathlib import Path
import runpy
import unittest


ROOT = Path(__file__).resolve().parents[2]
compare = runpy.run_path(str(ROOT / "tools/compare_software_controls.py"))["compare_records"]


def with_handle(encoded, handle, *offsets):
    data = bytearray.fromhex(encoded)
    for offset in offsets:
        data[offset:offset + 4] = handle.to_bytes(4, "little")
    return data.hex()


def captured_lifetime(handle):
    rows = json.loads((ROOT / "reports/software-controls-replay-original.json").read_bytes())["records"]
    alloc = rows[0]
    free = next(row for row in rows if row["label"] == "cleanup")
    alloc["response"] = with_handle(alloc["response"], handle, 8)
    for key in ("input_top", "response"):
        free[key] = with_handle(free[key], handle, 0, 8)
    return alloc, free


class RootHandleLifetimeTests(unittest.TestCase):
    def compare_two_allocations(self, old, new, *, free=True, successful=True, child=False):
        def capture(first, second):
            alloc, release = captured_lifetime(first)
            if child:
                for key in ("input_top", "response"):
                    release[key] = with_handle(release[key], 31, 8)
            if not successful:
                release["status"] = 31
            return {"records": [alloc] + ([release] if free else []) + [captured_lifetime(second)[0]]}
        return [r["passed"] for r in compare(capture(*old), capture(*new))]

    def test_either_driver_can_reuse_a_released_handle(self):
        for old, new in (((11, 12), (31, 31)), ((11, 11), (31, 32))):
            with self.subTest(old=old, new=new):
                self.assertEqual(self.compare_two_allocations(old, new), [True, True, True])

    def test_live_mappings_still_have_to_be_injective(self):
        for kwargs in ({"free": False}, {"successful": False}, {"child": True}):
            with self.subTest(kwargs=kwargs):
                self.assertFalse(self.compare_two_allocations((11, 12), (31, 31), **kwargs)[-1])
