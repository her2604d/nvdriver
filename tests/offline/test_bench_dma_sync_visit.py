import importlib.util
from pathlib import Path
import unittest
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_dma_sync_visit.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_process_medians(self):
  ps=[{'baseline':[1]*6+[100]*5,'candidate':[1]*11},{'baseline':[2]*6+[100]*5,'candidate':[2]*11},{'baseline':[1000]*11,'candidate':[1000]*11}]
  self.assertEqual(mod.summarize_side(ps,'baseline')['median_ns'],2)
  self.assertEqual(mod.summarize_pairs(ps)['paired_speedup'],1)
 def test_invalid(self):
  for p in [[],[{'baseline':[0],'candidate':[1]}]*2,[{'baseline':[float('nan')],'candidate':[1]}]*2]:
   with self.assertRaises(ValueError):mod.summarize_pairs(p)
