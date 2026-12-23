#!/usr/bin/env python3
"""Offline evidence tests for per-chip class/engine delta reporting."""
import copy
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import driver_profile as profile


class ClassDeltaTests(unittest.TestCase):
    def setUp(self):
        self.old = {"source_version": "1", "chips": {"A": [["FOO", 1, "ENG_GPU", None],
                                                           ["BAR", 2, "ENG_CE", 0]]},
                    "engine_types": {"NV2080_ENGINE_TYPE_COPY0": 5}}
        self.new = copy.deepcopy(self.old)
        self.new["source_version"] = "2"

    def report(self):
        return profile.class_db_delta_items("2", "1", self.new, self.old)

    def test_equal_metadata_is_only_coverage(self):
        self.assertEqual(len(self.report()), 1)
        self.assertFalse(self.report()[0]["blocking"])
        self.assertIn("unlisted chips are unknown", self.report()[0]["text"])

    def test_order_and_instance_change_block_and_bind_evidence(self):
        self.new["chips"]["A"].reverse()
        item = self.report()[1]
        self.assertTrue(item["blocking"])
        self.new["chips"]["A"][0][3] = 1
        self.assertNotEqual(item["evidence"], self.report()[1]["evidence"])

    def test_added_removed_and_engine_type_change(self):
        self.new["chips"] = {"B": []}
        self.new["engine_types"]["NV2080_ENGINE_TYPE_COPY0"] = 6
        self.assertEqual([x["id"] for x in self.report()[1:]],
                         ["hardware:class-db:A", "hardware:class-db:B",
                          "hardware:engine-type:NV2080_ENGINE_TYPE_COPY0"])
        self.assertTrue(all(x["blocking"] for x in self.report()[1:]))

    def test_release_binding(self):
        self.new["source_version"] = "wrong"
        with self.assertRaises(ValueError):
            self.report()


if __name__ == "__main__":
    unittest.main()
