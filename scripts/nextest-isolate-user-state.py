#!/usr/bin/env python3
"""Keep every test out of the user's real Bcode state (nextest setup script).

Appends to $NEXTEST_ENV, for every test:

* BCODE_STATE_DIR: a disposable state root under the Cargo target directory, so a test (or a
  program it spawns) that does not choose its own state uses that instead of the user's. It is
  shared across runs so daemon images there stay bounded by image collection and reuse the
  target directory's file system (copy-on-write clones of the test binaries).
* BCODE_TEST_FORBIDDEN_STATE_DIRS: every directory the runner's own environment would select as
  Bcode state ($BCODE_STATE_DIR, $XDG_STATE_HOME/bcode and $HOME/.local/state/bcode). Debug
  builds panic when a state directory resolves inside one of them, so a test that escapes the
  isolation above (clearing BCODE_STATE_DIR but keeping the real HOME, say) fails loudly.
"""
import os
import sys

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
with open(target, "a", encoding="utf-8") as stream:
    stream.write(f"BCODE_STATE_DIR={state}\n")
    if forbidden:
        stream.write(f"BCODE_TEST_FORBIDDEN_STATE_DIRS={os.pathsep.join(forbidden)}\n")
