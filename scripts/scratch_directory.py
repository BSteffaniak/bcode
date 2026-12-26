"""Temporary directories for checks: removed when the check ends, fails or is stopped.

BCODE_KEEP_ARTIFACTS=1 keeps them, to look into a failure.
"""
import atexit
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile

KEEP_VARIABLE = "BCODE_KEEP_ARTIFACTS"


def keeps_artifacts():
    return os.environ.get(KEEP_VARIABLE, "0") == "1"


def _stopped(signum, _frame):
    # Unwind once, so that owners stop their daemons before the directory goes.
    signal.signal(signum, signal.SIG_IGN)
    sys.exit(128 + signum)


def scratch_directory(prefix):
    """A private directory, removed at exit unless the caller's environment keeps it.

    SIGTERM and SIGHUP end the program through its `finally` blocks and exit handlers.
    """
    for name in ("SIGTERM", "SIGHUP"):
        number = getattr(signal, name, None)
        if number is not None and signal.getsignal(number) == signal.SIG_DFL:
            signal.signal(number, _stopped)
    work = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    if not keeps_artifacts():
        atexit.register(shutil.rmtree, work, ignore_errors=True)
    return work


def report_scratch(work):
    """Say where the directory stays, or how to keep it the next time."""
    if keeps_artifacts():
        print(f"Artifacts retained: {work}", flush=True)
    else:
        print(f"Artifacts removed; set {KEEP_VARIABLE}=1 to keep them", flush=True)


def link_daemon_image(binary, sha256, state, env):
    """Publish `binary` as the daemon image of the state root `state` by a symbolic link.

    A daemon otherwise copies its executable, well over a gigabyte in debug builds, into every
    new state root. Bcode verifies the image and falls back to a copy of its own when it does
    not accept the link.
    """
    artifact = subprocess.run([str(binary), "artifact-id"], env=env, check=True, capture_output=True,
                              text=True, timeout=120).stdout.strip()
    image = Path(state) / "daemon-images" / artifact / sha256
    image.mkdir(parents=True, mode=0o700)
    (image / "bcode").symlink_to(binary)
    (image / "image.json").write_text(json.dumps(
        {"schema_version": 1, "artifact_id": artifact, "executable_digest": sha256}))


def remove_daemon_images(work):
    """Remove the executables that stopped daemons left below `work`; keep its other evidence."""
    for images in list(Path(work).rglob("daemon-images")):
        if images.is_dir() and not images.is_symlink():
            shutil.rmtree(images, ignore_errors=True)
