import importlib.util
from pathlib import Path
import unittest
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_mmu_arena_zero.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_counts(self):
  self.assertEqual(mod.validated_counts({(64,4096,1)}),(64,4096,1))
  for counts in [set(),{(1,1,1),(2,1,1)}]:
   with self.assertRaises(ValueError):mod.validated_counts(counts)
 def test_reduction(self):
  a={'tables':1,'bytes':4096,'writes':64};b={**a,'writes':1};mod.validate_reduction(a,b)
  for bad in [{**b,'tables':2},{**b,'bytes':2},{**b,'writes':2}]:
   with self.assertRaises(ValueError):mod.validate_reduction(a,bad)
