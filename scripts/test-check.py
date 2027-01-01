"""Offline checks for the contributor entry point."""

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import check


class Checks(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("check.py", "check.sh"):
            shutil.copy(Path(__file__).with_name(name), scripts)
        self.env = dict(PATH=f"{self.root}:/usr/bin:/bin", HOME=str(self.root), CARGO_NET_OFFLINE="true")
        # A nested model crate, an optional renamed dependency and a cycle.
        packages = []
        for name, directory, deps in (
            ("models", "lib/models", []),
            ("lib", "lib", ["lib/models", "app"]),
            ("app", "app", ["lib"]),
            ("other", "other", []),
        ):
            packages.append(dict(
                name=name, manifest_path=str(self.root / directory / "Cargo.toml"),
                dependencies=[dict(path=str(self.root / d), optional=True, rename="alias")
                              for d in deps],
            ))
        (self.root / "metadata").write_text(json.dumps(dict(packages=packages)))
        self.tool("git", """
case "$1" in
  merge-base) echo base ;;
  diff) test "$4" = -z && printf '%s\\0' "$TRACKED" ;;
  ls-files) printf '%s\\0' "$NEW" ;;
  *) exit 2 ;;
esac
""")
        self.tool("cargo", """
if [ "$1" = metadata ]; then cat metadata; exit; fi
test "$(umask)" = 0077 || exit 2
echo "$*" >>calls
exit "${FAIL:-0}"
""")

    def tool(self, name, body):
        path = self.root / name
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o755)

    def invoke(self, *args, tracked="", new="", fail=0):
        result = subprocess.run(
            [self.root / "scripts/check.sh", *args], cwd=self.root.parent,
            env=dict(self.env, TRACKED=tracked, NEW=new, FAIL=str(fail)),
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, fail, result.stderr)
        return result.stdout

    def test_dependents_and_untracked(self):
        plan = self.invoke("--plan", "--part", "test", new="lib/models/a b\nc.rs")
        self.assertIn("cargo nextest run --locked -p app -p lib -p models", plan)
        self.assertNotIn("other", plan)
        self.assertFalse((self.root / "calls").exists())
        self.assertNotIn("-p models", self.invoke("--plan", tracked="lib/deleted.rs"))

    def test_shared_and_full(self):
        full = self.invoke("--full", "--plan")
        self.assertIn("--workspace", full)
        self.assertIn("bcode/static-bundled-fake-provider-plugin", full)
        self.assertIn("architecture", full)
        self.assertIn("check-prompt-cache-eval.sh", full)
        for path in ("lib/Cargo.toml", "Cargo.lock", "scripts/unknown"):
            self.assertEqual(full, self.invoke("--plan", tracked=path))

    def test_docs(self):
        self.assertNotIn("cargo", self.invoke("--plan", tracked="README.md"))

    def test_mixed_docs_keep_code_scope(self):
        code = self.invoke("--plan", tracked="other/lib.rs")
        self.assertIn("clippier fmt", code)
        self.assertIn("-p other", code)
        for doc in ("README.md", "docs/guide.md", "lib/README.md"):
            with self.subTest(doc=doc):
                self.assertEqual(code, self.invoke("--plan", tracked=doc, new="other/lib.rs"))

    def test_git_revision_is_text_and_paths_are_nul_delimited(self):
        def git(args, **options):
            self.assertTrue(all(isinstance(arg, str) for arg in args))
            if args[1] == "merge-base":
                return "abc\n" if options.get("text") else b"abc\n"
            if args[1] == "diff":
                self.assertIn("abc", args)
                return b"path with\nnewline\0"
            return b""
        with patch("subprocess.check_output", side_effect=git):
            self.assertEqual(check.changed_files("origin/master"), {Path("path with\nnewline")})

    def test_application_suites(self):
        self.invoke("--full", "--part", "test")
        calls = [shlex.split(line) for line in (self.root / "calls").read_text().splitlines()]
        suites = [args for args in calls if args[0] == "nextest" and "--features" in args]
        self.assertTrue(suites)
        targets = {}
        for args in suites:
            self.assertIn("--no-default-features", args)
            self.assertIn("--test", args)
            features = args[args.index("--features") + 1].split(",")
            self.assertNotIn("bcode/static-bundled-plugins", features)
            for i, arg in enumerate(args):
                if arg == "--test":
                    self.assertNotIn(args[i + 1], targets)
                    targets[args[i + 1]] = features
        self.assertEqual(targets["cli_process"], ["bcode/app"])
        self.assertIn("bcode/embedded-plugins", targets["embedded_scoped_plugin"])
        self.assertIn("bcode/config", targets["provider_defaults"])
        self.assertIn("bcode/static-bundled-fake-provider-plugin", targets["first_start"])
        self.assertIn("bcode/static-bundled-harness-plugin", targets["harness_chain_acceptance"])
        self.assertIn("bcode/static-bundled-workflow-plugin", targets["workflow_daemon"])

    def test_failure_stops_later_parts(self):
        self.invoke("--part", "lint", "--part", "test", tracked="other/x.rs", fail=7)
        self.assertEqual((self.root / "calls").read_text().splitlines(),
                         ["clippy --locked -p other --all-targets -- -D warnings"])

    def test_cache_trial(self):
        self.env["RUSTC_WRAPPER"] = "sccache"
        self.tool("sccache", 'echo "stats $*"')
        output = self.invoke("--cache-trial", "--part", "check", tracked="other/x.rs")
        self.assertEqual(output.count("stats --show-stats"), 2)
        self.assertIn("total ", output)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux machine layer")
    def test_preparation_and_reuse(self):
        home = self.root / "home"
        tools = home / ".local/bin"
        tools.mkdir(parents=True)
        for name in ("trim-target", "settle-target", "bcode"):
            self.tool(name, "exit 0")
            shutil.copy(self.root / name, tools)
        state = home / ".local/state"
        state.mkdir()
        (state / "machine-base-bcode").write_text("fixture")
        self.tool("git", "echo fixture")
        self.tool("uname", 'echo "${ARCH:-fixture}"')
        self.tool("curl", 'echo corrupt >"$4"')
        self.tool("cargo", """
set -eu
if [ "$1" = install ]; then
    mkdir -p "$4/bin"
    for last do :; done
    echo "$last" >>installs
    cp "$HOME/.local/bin/bcode" "$4/bin/${last%-cli}"
else
    test "$CARGO_INCREMENTAL:$CARGO_PROFILE_DEV_DEBUG" = 0:0
    echo "$*" >>builds
fi
""")
        for name in ("cargo", "git", "curl", "uname"):
            shutil.copy(self.root / name, tools)
        layer = Path(__file__).parent / "machine-layers/bcode.sh"

        def prepare(arch):
            return subprocess.run(
                ["bash", layer.resolve()], cwd=self.root,
                env=dict(self.env, HOME=str(home), ARCH=arch), capture_output=True,
            )

        failed = prepare("x86_64")
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn(b"FAILED", failed.stdout)
        self.assertFalse((tools / "cargo-nextest").exists())
        (self.root / "installs").unlink()
        for _ in range(2):
            result = prepare("fixture")
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "installs").read_text().splitlines(),
                         ["clippier", "taplo-cli", "cargo-nextest"])
        builds = (self.root / "builds").read_text().splitlines()
        self.assertEqual([line.split()[0] for line in builds], ["build", "check", "clippy"] * 2)
        strict = "clippy --locked --workspace --all-targets -- -D warnings"
        self.assertEqual(builds[2::3], [strict, strict])
        self.assertIn("cargo " + strict, self.invoke("--full", "--plan", "--part", "lint"))
        for tool in ("clippier", "taplo", "cargo-nextest"):
            self.assertTrue(os.access(tools / tool, os.X_OK))

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux machine layer")
    def test_low_disk(self):
        import fcntl

        target = self.root / "target"
        crate = target / "debug/incremental/crate"
        crate.mkdir(parents=True)
        deps = target / "debug/deps"
        deps.mkdir()
        binary = deps / "suite-0123456789abcdef"
        with binary.open("wb") as file:
            file.truncate(21 * 1024**2)
        binary.chmod(0o755)

        out = target / "debug/build/suite/0123456789abcdef/out"
        out.mkdir(parents=True)
        stale = out / "suite"
        with stale.open("wb") as file:
            file.truncate(1200 * 1024**2)
        stale.chmod(0o755)
        now = binary.stat().st_mtime
        os.utime(stale, (now - 60, now - 60))
        current = out / "current"
        with current.open("wb") as file:
            file.truncate(1200 * 1024**2)
        current.chmod(0o755)
        (target / "debug/current").hardlink_to(current)
        (out / "alias").symlink_to(binary)
        old = crate / "s-a-b"
        busy = crate / "s-a-working"
        fresh = crate / "s-c-d"
        for path in (old, busy, fresh):
            path.mkdir()
        for path in (old, busy):
            os.utime(path, (1, 1))
        (crate / "s-e-f").symlink_to(self.root)
        with patch("shutil.disk_usage") as usage:
            usage.return_value.free = 0
            check.trim_target(target)
            self.assertTrue(old.exists())
            (target / ".compiler").touch()
            usage.return_value.free = 10 * 1024**3
            check.trim_target(target)
            self.assertTrue(old.exists())
            usage.return_value.free = 0
            for name in (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"):
                with (target / "debug" / name).open("wb") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    check.trim_target(target)
                    self.assertTrue(old.exists() and stale.exists() and binary.exists())
            # Reclaim just the oldest executable when that suffices.
            usage.side_effect = lambda _: SimpleNamespace(free=0 if stale.exists() else 9 * 1024**3)
            check.trim_target(target)
            self.assertFalse(stale.exists())
            self.assertTrue(binary.exists() and old.exists())
            usage.side_effect = None
            check.trim_target(target)
        self.assertFalse(binary.exists())
        self.assertTrue(current.exists() and (out / "alias").is_symlink())
        self.assertFalse(old.exists())
        self.assertTrue(busy.exists() and fresh.exists() and self.root.exists())


if __name__ == "__main__":
    unittest.main()
