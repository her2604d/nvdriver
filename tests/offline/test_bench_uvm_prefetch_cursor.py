import importlib.util
from pathlib import Path
import unittest
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_uvm_prefetch_cursor.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_sources(self):
  mod.validate_sources(['same','same'],b'cursor.find(va)')
  for a,b in [(['a','b'],b'cursor.find(va)'),([],b'cursor.find(va)'),(['a','a'],b'missing')]:
   with self.assertRaises(ValueError):mod.validate_sources(a,b)
