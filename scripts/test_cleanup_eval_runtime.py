"""Behavioral tests for harness cleanup routing and fail-closed retention."""
import importlib.util
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("cleanup", Path(__file__).with_name("cleanup-eval-runtime.py"))
cleanup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cleanup)


class CleanupTests(unittest.TestCase):
    def test_prune_refusal_preserves_images_and_routes_only_private_root(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "state"
            images = root / "daemon-images"
            images.mkdir(parents=True)
            image = images / "fixture"
            image.write_bytes(b"image")
            calls = []

            def invoke(args, **kwargs):
                calls.append((args, kwargs["env"]))
                return subprocess.CompletedProcess(args, 1)

            with patch.object(cleanup.subprocess, "run", side_effect=invoke):
                self.assertFalse(cleanup.cleanup("/identified/bcode", directory))
            self.assertEqual(image.read_bytes(), b"image")
            self.assertEqual(len(calls), 2)
            for args, env in calls:
                self.assertEqual(args[1:3], ["--state-root", str(root)])
                self.assertNotIn("BCODE_SOCKET", env)
                self.assertEqual(env["BCODE_STATE_DIR"], str(root))

    def test_stop_failure_does_not_claim_release_pruning_decides_independently(self):
        with tempfile.TemporaryDirectory() as directory:
            (Path(directory) / "state" / "daemon-images").mkdir(parents=True)
            with patch.object(cleanup.subprocess, "run", side_effect=[
                subprocess.TimeoutExpired("stop", 40), subprocess.CompletedProcess("prune", 1)
            ]):
                self.assertFalse(cleanup.cleanup("/identified/bcode", directory))

    def test_scratch_goes_even_when_release_fails_unless_kept(self):
        for keep in ("0", "1"):
            with self.subTest(keep=keep), tempfile.TemporaryDirectory() as directory:
                work = Path(directory) / "work"
                (work / "state" / "daemon-images").mkdir(parents=True)
                with patch.dict(cleanup.os.environ, BCODE_KEEP_ARTIFACTS=keep), patch.object(
                        cleanup.subprocess, "run", side_effect=subprocess.TimeoutExpired("stop", 40)):
                    self.assertEqual(cleanup.finish("/identified/bcode", work), keep == "0")
                self.assertEqual(work.exists(), keep == "1")

    def test_only_sockets_without_a_listener_go(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            work = Path(directory) / "work"
            (work / "state" / "daemons").mkdir(parents=True)
            servers = {}
            for name in ("dead", "live"):
                path = Path(directory) / name / "daemon.sock"
                path.parent.mkdir()
                servers[name] = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                servers[name].bind(str(path))
                servers[name].listen()
                (work / "state" / "daemons" / f"{name}.json").write_text(
                    json.dumps({"endpoint": {"kind": "unix_socket", "path": str(path)}}))
            servers["dead"].close()
            sockets = cleanup.daemon_sockets(work)
            self.assertEqual(len(sockets), 2)
            cleanup.remove_dead_sockets(sockets)
            servers["live"].close()
            self.assertFalse((Path(directory) / "dead").exists())
            self.assertTrue((Path(directory) / "live" / "daemon.sock").exists())


if __name__ == "__main__":
    unittest.main()
