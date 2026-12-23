import importlib.util
from pathlib import Path
import unittest
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_nvkms_mode_select.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_oracle(self):
  good=b'x\n'*32768;mod.validate_oracle({'baseline':good,'candidate':good})
  for a,b in [(good,good+b'wrong'),(b'',b'')]:
   with self.assertRaises(ValueError):mod.validate_oracle({'baseline':a,'candidate':b})

 def test_current_fixture(self):
  source=(mod.ROOT/mod.SRC).read_bytes()
  fixture=mod.base_fixture('HEAD',source)
  self.assertEqual(bytes(fixture[:8]),bytes.fromhex('00 ff ff ff ff ff ff 00'))
  self.assertEqual(len(fixture),128)
  self.assertEqual(sum(fixture) % 256,0)

 def test_historical_embedded_fixture(self):
  data=[1,255]+[0]*126
  literal=', '.join(f'0x{x:02x}' for x in data)
  source=f'const VIRTUAL_EDID: [u8; 128] = [{literal}];'.encode()
  self.assertEqual(mod.base_fixture('unused',source),data)
