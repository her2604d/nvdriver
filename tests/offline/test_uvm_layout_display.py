"""Exercise --show for ioctls that only one of the compared releases defines."""
import contextlib
import io
from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import diff_uvm_ioctls as diff


class LayoutDisplayTest(unittest.TestCase):
    def test_show_uses_the_release_that_defines_the_command(self):
        older = ({"UVM_REMOVED": "4", "UVM_SHARED": "5"},
                 {"UVM_REMOVED_PARAMS": "int removed_field;", "UVM_SHARED_PARAMS": "int shared_field;"})
        newer = ({"UVM_NEW": "6", "UVM_SHARED": "5"},
                 {"UVM_NEW_PARAMS": "int new_field;", "UVM_SHARED_PARAMS": "int shared_field;"})
        for requested, shown, hidden in (("UVM_REMOVED", "removed_field", "new_field"),
                                         ("UVM_NEW", "new_field", "removed_field"),
                                         ("UVM_SHARED", "shared_field", "new_field")):
            with (
                self.subTest(requested=requested),
                mock.patch.object(diff, "checkout_release", side_effect=lambda root, *_: Path(root)),
                mock.patch.object(diff, "collect", side_effect=[older, newer]),
                mock.patch.object(sys, "argv", ["diff", "--root580", "older", "--root615", "newer",
                                                "--show", requested]),
                contextlib.redirect_stdout(io.StringIO()) as output,
            ):
                self.assertEqual(diff.main(), 1)
                self.assertIn(shown, output.getvalue())
                self.assertNotIn(hidden, output.getvalue())
