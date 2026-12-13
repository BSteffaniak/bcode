"""Development-only smoke controls; never open or grade held-out workspaces."""
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
import unittest

BASE = Path(__file__).resolve().parents[1]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


oracle = load('development_oracle', BASE/'oracles'/'grade.py')
reference = load('development_reference', BASE/'controls'/'reference.py')


class DevelopmentSmokeTests(unittest.TestCase):
    def test_local_and_parallel_references_and_negative_controls(self):
        for case in ('train-local', 'train-parallel'):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temp:
                workspace = Path(temp)/case
                shutil.copytree(BASE/'workspaces'/case, workspace)
                self.assertFalse(oracle.grade(workspace, case))
                reference.produce(workspace, case)
                self.assertTrue(oracle.grade(workspace, case))
                answer = (workspace/'answer.json').read_bytes()
                (workspace/'answer.json').write_text('{"result":true}')
                self.assertFalse(oracle.grade(workspace, case))
                (workspace/'answer.json').write_bytes(answer)
                original = (workspace/'input.json').read_bytes()
                (workspace/'input.json').write_text('{}')
                self.assertFalse(oracle.grade(workspace, case))
                (workspace/'input.json').write_bytes(original)
                (workspace/'app.py').write_text('import sys; sys.exit(0)\n')
                self.assertFalse(oracle.grade(workspace, case))



if __name__ == '__main__':
    unittest.main()
