"""Checks leave nothing behind, whether they pass, fail or are stopped."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest

PROGRAM = """
import sys, time
sys.path.insert(0, sys.argv[1])
from scratch_directory import scratch_directory
work = scratch_directory("scratch-test-")
(work / "evidence").write_text("x")
try:
    print(work, flush=True)
    if sys.argv[2] == "fail":
        raise ValueError("failed")
    if sys.argv[2] == "wait":
        time.sleep(60)
finally:
    assert (work / "evidence").exists()
"""


class ScratchDirectoryTests(unittest.TestCase):
    def start(self, how, keep="0"):
        parent = tempfile.TemporaryDirectory()
        self.addCleanup(parent.cleanup)
        process = subprocess.Popen(
            [sys.executable, "-c", PROGRAM, str(Path(__file__).parent), how],
            env=dict(os.environ, TMPDIR=parent.name, BCODE_KEEP_ARTIFACTS=keep, PYTHONDONTWRITEBYTECODE="1"),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(process.communicate)
        return process, Path(process.stdout.readline().strip()), Path(parent.name)

    def test_removed_after_success_and_failure(self):
        for how, code in (("pass", 0), ("fail", 1)):
            with self.subTest(how=how):
                process, _, parent = self.start(how)
                self.assertEqual(process.wait(30), code)
                self.assertEqual(list(parent.iterdir()), [])

    def test_removed_when_stopped(self):
        for number in (signal.SIGTERM, signal.SIGHUP):
            with self.subTest(signal=number):
                process, work, parent = self.start("wait")
                self.assertTrue(work.is_dir())
                process.send_signal(number)
                self.assertEqual(process.wait(30), 128 + number)
                self.assertEqual(list(parent.iterdir()), [])

    def test_kept_on_request(self):
        process, work, _ = self.start("fail", keep="1")
        self.assertEqual(process.wait(30), 1)
        self.assertTrue((work / "evidence").is_file())


if __name__ == "__main__":
    unittest.main()
