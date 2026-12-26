"""The remover of a test run's temporary directory waits for the runner, however that ends."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

SCRIPT = Path(__file__).with_name("nextest-isolate-user-state.py")
# The same script where the system cannot report the end of a process.
POLLING = """
import os, runpy, select, sys
for module, name in ((os, "pidfd_open"), (select, "kqueue")):
    if hasattr(module, name):
        delattr(module, name)
def kill(pid, number):
    raise PermissionError
if sys.argv[1] == "foreign":
    os.kill = kill
sys.argv = sys.argv[2:]
runpy.run_path(sys.argv[0], run_name="__main__")
"""


@unittest.skipUnless(os.name == "posix", "the directory is made on Unix only")
class RemoverTests(unittest.TestCase):
    def setUp(self):
        self.parent = tempfile.TemporaryDirectory()
        self.addCleanup(self.parent.cleanup)
        self.directory = Path(self.parent.name) / "run"
        self.directory.mkdir()
        (self.directory / "file").write_text("left by a test")
        self.runner = subprocess.Popen(["sleep", "600"])
        self.addCleanup(self.runner.wait)
        self.addCleanup(self.runner.kill)

    def remover(self, *prefix):
        process = subprocess.Popen([sys.executable, *prefix, str(SCRIPT), "--remove-after",
                                    str(self.runner.pid), str(self.directory)])
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        return process

    def test_waits_for_the_runner_and_does_not_need_it_reaped(self):
        remover = self.remover()
        time.sleep(1)
        self.assertTrue(self.directory.exists())
        self.runner.kill()
        self.assertEqual(remover.wait(20), 0)
        self.assertFalse(self.directory.exists())

    def test_polls_where_the_end_is_not_reported(self):
        remover = self.remover("-c", POLLING, "own")
        time.sleep(1)
        self.assertTrue(self.directory.exists())
        self.runner.kill()
        self.runner.wait()
        self.assertEqual(remover.wait(20), 0)
        self.assertFalse(self.directory.exists())

    def test_a_number_reused_by_another_user_counts_as_ended(self):
        self.assertEqual(self.remover("-c", POLLING, "foreign").wait(20), 0)
        self.assertFalse(self.directory.exists())


if __name__ == "__main__":
    unittest.main()
