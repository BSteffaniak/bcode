#!/usr/bin/env python3
"""Keep every test out of the user's real Bcode state and temporary directory (nextest setup script).

Appends to $NEXTEST_ENV, for every test:

* BCODE_STATE_DIR: a disposable state root under the Cargo target directory, so a test (or a
  program it spawns) that does not choose its own state uses that instead of the user's. It is
  shared across runs so daemon images there stay bounded by image collection and reuse the
  target directory's file system (copy-on-write clones of the test binaries).
* BCODE_TEST_FORBIDDEN_STATE_DIRS: every directory the runner's own environment would select as
  Bcode state ($BCODE_STATE_DIR, $XDG_STATE_HOME/bcode and $HOME/.local/state/bcode). Debug
  builds panic when a state directory resolves inside one of them, so a test that escapes the
  isolation above (clearing BCODE_STATE_DIR but keeping the real HOME, say) fails loudly.
* BCODE_MODEL_CATALOG_CACHE_DIR: a directory without a cached catalog, so tests see the models of
  this checkout and not those that the user's Bcode downloaded.
* TMPDIR (Unix): a private directory for this run. A test that is stopped, or that aborts, cannot
  remove its own files, so a small detached process removes the directory when nextest has ended,
  however it ended. BCODE_KEEP_ARTIFACTS=1 keeps the directory.
"""
import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time


# How long a runner may live where the system cannot report its end.
LONGEST_RUN_SECONDS = 24 * 60 * 60


def wait_for_end(runner):
    """Wait until the process `runner` has ended, also when nothing has reaped it yet."""
    try:
        # These follow the process itself, so another one that gets its number does not matter.
        if hasattr(os, "pidfd_open"):
            select.select([os.pidfd_open(runner)], [], [])
            return
        if hasattr(select, "kqueue"):
            select.kqueue().control([select.kevent(
                runner, select.KQ_FILTER_PROC, select.KQ_EV_ADD, select.KQ_NOTE_EXIT)], 1)
            return
    except ProcessLookupError:
        return
    except OSError:
        pass  # Not supported here.
    deadline = time.monotonic() + LONGEST_RUN_SECONDS
    while time.monotonic() < deadline:
        try:
            os.kill(runner, 0)
        except (ProcessLookupError, PermissionError):
            return  # It ended; somebody else's process may have its number now.
        time.sleep(0.5)


def remove_after(runner, directory):
    """Wait for the process `runner` to end, then remove `directory`."""
    # A stop of the whole run, by Ctrl-C or by the end of the terminal, is what this waits for.
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, signal.SIG_IGN)
    wait_for_end(runner)
    # Tests that were stopped with the runner may still write for a moment.
    for _ in range(20):
        shutil.rmtree(directory, ignore_errors=True)
        time.sleep(0.5)
        if not os.path.lexists(directory):
            break


def private_temporary_directory():
    """Make the directory of this run and arrange for its removal."""
    # Socket paths are short of space, and macOS has a long TMPDIR for each user.
    base = "/tmp" if sys.platform == "darwin" else None
    directory = os.path.realpath(tempfile.mkdtemp(prefix="bcode-t-", dir=base))
    if os.environ.get("BCODE_KEEP_ARTIFACTS", "0") == "1":
        print(f"Temporary files of the tests stay in {directory}", file=sys.stderr)
    else:
        subprocess.Popen(
            [sys.executable, os.path.abspath(__file__), "--remove-after", str(os.getppid()), directory],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            cwd="/", start_new_session=True,
        )
    return directory


if sys.argv[1:2] == ["--remove-after"]:
    remove_after(int(sys.argv[2]), sys.argv[3])
    sys.exit()

forbidden = []
if os.environ.get("BCODE_STATE_DIR"):
    forbidden.append(os.environ["BCODE_STATE_DIR"])
if os.environ.get("XDG_STATE_HOME"):
    forbidden.append(os.path.join(os.environ["XDG_STATE_HOME"], "bcode"))
if os.environ.get("HOME"):
    forbidden.append(os.path.join(os.environ["HOME"], ".local", "state", "bcode"))

target = os.environ.get("NEXTEST_ENV")
if not target:
    sys.exit("runs as a nextest setup script, which sets NEXTEST_ENV")
state = os.path.abspath(os.path.join(os.environ.get("CARGO_TARGET_DIR") or "target", "test-state"))
os.makedirs(state, exist_ok=True)
if os.name == "posix":
    temporary = private_temporary_directory()
with open(target, "a", encoding="utf-8") as stream:
    stream.write(f"BCODE_STATE_DIR={state}\n")
    stream.write(f"BCODE_MODEL_CATALOG_CACHE_DIR={os.path.join(state, 'model-catalog-cache')}\n")
    if os.name == "posix":
        stream.write(f"TMPDIR={temporary}\n")
    if forbidden:
        stream.write(f"BCODE_TEST_FORBIDDEN_STATE_DIRS={os.pathsep.join(forbidden)}\n")
