"""The dispatch inventory only counts executable RM code."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest import mock

TOOL = Path(__file__).resolve().parents[2] / "tools/build_parity_ledger.py"
spec = importlib.util.spec_from_file_location("build_parity_ledger", TOOL)
ledger = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ledger)


class ProductionDispatch(unittest.TestCase):
    def test_examples_and_inline_test_modules_do_not_supply_dispatch_evidence(self):
        src = '''
fn before(cmd: u32) -> bool { cmd == 0x20800101 }
#[cfg(test)]
mod nested_tests {
    const CASE: u32 = 0x20800202;
    fn fake(cmd: u32) -> bool {
        let marker = '}';
        let example = r#"a "quoted" } // example"#;
        matches!(cmd, CASE)
    }
}
const EXAMPLE: &str = "cmd == 0x20800303";
#[cfg(test)]
pub(crate) mod client_tests {
    pub fn from_fixture(cmd: u32) -> bool { cmd == 0x20800505 }
}
fn after(cmd: u32) -> bool { cmd == 0x20800404 }
'''
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rmapi = root / "src/nvidia/src/rmapi"
            rmapi.mkdir(parents=True)
            (rmapi / "device.rs").write_text(src)
            with mock.patch.object(ledger, "ROOT", root):
                self.assertEqual(ledger.collect_dispatched_rm_controls(), {0x20800101, 0x20800404})
