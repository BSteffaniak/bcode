#!/usr/bin/env python3
"""Stop only this harness's daemons, then remove its scratch directory.

BCODE_KEEP_ARTIFACTS=1 keeps the reports and canonical state and only prunes the offline
disposable images, which an incomplete or busy cleanup preserves. All control and ownership
decisions remain in the supported Bcode application APIs.
"""
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scratch_directory import keeps_artifacts, report_scratch


def state_roots(work):
    """Every state root below `work` that ran a daemon, with an environment that reaches only it."""
    for root in sorted({p.parent for p in work.rglob("daemon-images") if p.is_dir()}):
        env = os.environ.copy()
        env.update(HOME=str(work / "home"), XDG_CONFIG_HOME=str(work / "xdg"),
                   BCODE_STATE_DIR=str(root))
        for config in (work / "config.toml", work / "bcode.toml"):
            if config.is_file():
                env["BCODE_CONFIG"] = str(config)
                break
        # Prevent inherited routing from reaching the user's daemon.
        for key in ("BCODE_SOCKET", "BCODE_IPC_ENDPOINT", "BCODE_IPC_ENDPOINT_NAMESPACE",
                    "BCODE_CONFIG_TOML", "BCODE_SESSION_STORE_DIR", "BCODE_STATE_PROFILE"):
            env.pop(key, None)
        yield root, env


def daemon_sockets(work):
    """The sockets that the daemon records below `work` name."""
    sockets = set()
    for record in Path(work).rglob("daemons/*.json"):
        try:
            endpoint = json.loads(record.read_text(encoding="utf-8"))["endpoint"]
            if endpoint["kind"] == "unix_socket":
                sockets.add(Path(endpoint["path"]))
        except (OSError, ValueError, KeyError, TypeError):
            continue
    return sockets


def remove_dead_sockets(sockets):
    """Remove sockets that no daemon listens on any more, with their then empty directories."""
    for path in sockets:
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                client.settimeout(5)
                client.connect(str(path))
            continue
        except ConnectionRefusedError:
            path.unlink(missing_ok=True)
        except FileNotFoundError:
            pass
        except OSError:
            continue
        try:
            path.parent.rmdir()
        except OSError:
            pass


def force_stop(binary, work):
    """Stop daemons that would otherwise keep running on removed state."""
    for root, env in state_roots(Path(work).absolute()):
        try:
            subprocess.run([binary, "--state-root", str(root), "server", "stop", "--force", "--yes"],
                           env=env, capture_output=True, timeout=40, check=False)
        except (OSError, subprocess.TimeoutExpired):
            pass


def cleanup(binary, work):
    work = Path(work).absolute()
    if not work.is_dir():
        raise ValueError("harness root unavailable")
    success = True
    for root, env in state_roots(work):
        try:
            subprocess.run([binary, "--state-root", str(root), "server", "stop-if-idle", "--wait"],
                           env=env, capture_output=True, timeout=40, check=False)
        except (OSError, subprocess.TimeoutExpired):
            pass
        try:
            result = subprocess.run([binary, "--state-root", str(root), "server", "prune-idle-images"],
                                    env=env, capture_output=True, timeout=40, check=False)
            if result.returncode:
                success = False
                print(f"runtime images preserved; cleanup unverified: {root}", file=sys.stderr)
        except (OSError, subprocess.TimeoutExpired):
            success = False
            print(f"runtime images preserved; cleanup incomplete: {root}", file=sys.stderr)
    return success


def finish(binary, work):
    """Release the runtime, then remove all of `work` unless its artifacts are to be kept."""
    sockets = daemon_sockets(work)
    released = cleanup(binary, work)
    if keeps_artifacts():
        remove_dead_sockets(sockets)
        report_scratch(work)
        return released
    if not released:
        force_stop(binary, work)
    remove_dead_sockets(sockets)
    shutil.rmtree(work, ignore_errors=True)
    return not Path(work).exists()


if __name__ == "__main__":
    sys.exit(0 if finish(sys.argv[1], sys.argv[2]) else 1)
