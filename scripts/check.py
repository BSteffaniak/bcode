"""Plan and run contributor checks. See CONTRIBUTING.md."""

import argparse
from contextlib import ExitStack
import json
import os
import re
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time

ROOT = Path.cwd()
PARTS = ("fmt", "check", "lint", "test", "architecture", "eval", "scripts")
# Exercise the application gates alongside the default SDK configuration.
APP = ["--no-default-features", "--features", ",".join([
    "bcode/app", "bcode/config", "bcode/daemon-client", "bcode/embedded-plugins",
    *("bcode/static-bundled-" + name + "-plugin" for name in (
        "antigravity-harness", "claude-code", "claude-code-session-import",
        "codex-harness", "codex-session-import", "default-agents", "eval",
        "fake-provider", "harness", "machines", "openai-compatible-provider",
        "opencode-harness", "question", "shell", "ssh", "workflow",
    )),
])]
# The CI feature suites plus the two multi-feature offline acceptance targets.
# Run ordinary CLI tests separately because they assume plugins are absent.
APP_TESTS = (
    "application_complete_path", "application_interface", "application_interface_parity",
    "changed_settings", "eval_cli", "first_start", "harness_chain_acceptance",
    "harness_cli_acceptance", "harness_codex_acceptance", "harness_delegation_acceptance",
    "harness_native_acceptance", "installed_bcode_consumer", "machine_run_wakes",
    "provider_plugin_conformance", "provider_setup_report", "restart_answers",
    "session_import_daemon", "session_start", "workflow_daemon",
)
FREE_SPACE = 8 * 1024**3


def changed_files(base):
    ancestor = subprocess.check_output(["git", "merge-base", base, "HEAD"], text=True).strip()
    paths = set()
    for command in (
        ["diff", "--name-only", "--no-renames", "-z", ancestor, "--"],
        ["ls-files", "--others", "--exclude-standard", "-z"],
    ):
        paths.update(Path(os.fsdecode(p)) for p in
                     subprocess.check_output(["git", *command]).split(b"\0") if p)
    return paths


def affected(paths, packages):
    # Include optional, build, dev and target-specific edges even when disabled.
    owners = {Path(p["manifest_path"]).parent: p["name"] for p in packages}
    reverse = {name: set() for name in owners.values()}
    for package in packages:
        for dep in package["dependencies"]:
            owner = owners.get(Path(dep["path"])) if dep.get("path") else None
            if owner:
                reverse[owner].add(package["name"])
    pending = []
    for path in paths:
        for parent in (ROOT / path).parents:
            if parent in owners:
                pending.append(owners[parent])
                break
        else:
            return None  # Shared or unknown input
    selected = set()
    while pending:
        name = pending.pop()
        if name not in selected:
            selected.add(name)
            pending.extend(reverse[name])
    return selected


def scope(args):
    if args.full:
        return None, set(PARTS)
    paths = {path for path in changed_files(args.base) if path.suffix != ".md"}
    if not paths:
        return set(), {"fmt"}
    if any(p.name in ("Cargo.toml", "Cargo.lock") or len(p.parts) == 1 for p in paths):
        return None, set(PARTS)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    ))
    selected = affected(paths, metadata["packages"])
    if selected is None:
        return None, set(PARTS)
    parts = {"fmt", "check", "lint", "test"}
    if "xtask" in selected:
        parts.add("architecture")
    if selected.intersection({"bcode", "bcode_eval", "bcode_fake_provider_plugin"}):
        parts.add("eval")
    return selected, parts


def commands(selected, base):
    targets = ["--workspace"] if selected is None else [
        arg for p in sorted(selected) for arg in ("-p", p)
    ]
    yield "fmt", ["clippier", "fmt", "--check", "--scope", "branch", "--git-base", base]
    if not targets:
        return
    yield "check", ["cargo", "check", "--locked", *targets]
    yield "lint", ["cargo", "clippy", "--locked", *targets, "--all-targets", "--", "-D", "warnings"]
    app = selected is None or "bcode" in selected
    if app:
        yield "check", ["cargo", "check", "--locked", "-p", "bcode", "--no-default-features"]
        yield "lint", ["cargo", "clippy", "--locked", "-p", "bcode", *APP,
                       "--all-targets", "--", "-D", "warnings"]
        yield "test", ["cargo", "build", "--locked", "-p", "bcode_shell_plugin",
                       "-p", "bcode_filesystem_plugin"]
    yield "test", ["cargo", "nextest", "run", "--locked", *targets, "--no-tests=pass"]
    if app:
        nextest = ["cargo", "nextest", "run", "--locked", "-p", "bcode"]
        yield "test", [*nextest, "--no-default-features", "--features", "bcode/app",
                       "--test", "cli_process", "--test", "process_exit"]
        yield "test", [*nextest, "--no-default-features", "--features",
                       "bcode/config,bcode/embedded-plugins",
                       "--test", "configured_provider_context", "--test", "provider_defaults",
                       "--test", "embedded_scoped_plugin", "--test", "question_exchange"]
        tests = [arg for name in APP_TESTS for arg in ("--test", name)]
        yield "test", [*nextest, *APP, *tests]
    yield "architecture", ["cargo", "run", "--locked", "-p", "xtask", "--", "architecture"]
    yield "eval", ["scripts/check-prompt-cache-eval.sh"]
    yield "scripts", ["python3", "-B", "scripts/test-check.py"]
    yield "scripts", ["bash", "scripts/machine-layers/test-refresh.sh"]


def link_directories(debug):
    # Cargo stores linked outputs together or under individual build units.
    yield debug / "deps"
    build = debug / "build"
    if build.is_dir() and not build.is_symlink():
        for crate in build.iterdir():
            if crate.is_dir() and not crate.is_symlink():
                for unit in crate.iterdir():
                    if (re.fullmatch("[0-9a-f]{16}", unit.name)
                            and unit.is_dir() and not unit.is_symlink()):
                        yield unit / "out"


def trim_target(target):
    # Only on prepared machines, before compilation. Never follow directory links.
    debug = target / "debug"
    marker = target / ".compiler"
    if (not marker.is_file() or marker.is_symlink() or debug.resolve() != debug
            or shutil.disk_usage(target).free >= FREE_SPACE):
        return
    if not sys.platform.startswith("linux"):
        return
    import fcntl

    with ExitStack() as locks:
        for name in (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"):
            path = debug / name
            if path.is_symlink():
                return
            if path.is_file():
                handle = locks.enter_context(path.open("rb"))
                try:
                    fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return
        remove_old_outputs(debug)


def remove_old_outputs(debug):
    cutoff = time.time() - 7 * 86400
    # settle-target normalizes timestamps on each refresh. Rank disposable
    # executables by age instead of waiting days for a fresh machine to qualify.
    candidates = []
    for directory in link_directories(debug):
        if not directory.is_dir() or directory.is_symlink():
            continue
        for binary in directory.iterdir():
            if binary.is_symlink() or not binary.is_file() or not os.access(binary, os.X_OK):
                continue
            info = binary.stat()
            if info.st_nlink != 1:
                continue  # Cargo hard-links the current executable into debug/.
            hashed = re.fullmatch(r"[A-Za-z0-9_]+-[0-9a-f]{16}", binary.name)
            unit = directory.name == "out" and re.fullmatch(r"[A-Za-z0-9_-]+", binary.name)
            if ((hashed and info.st_size >= 16 * 1024**2)
                    or (unit and info.st_size >= 100 * 1024**2)):
                candidates.append((info.st_mtime_ns, -info.st_size, binary))
    for _, _, binary in sorted(candidates):
        binary.unlink()
        if shutil.disk_usage(debug).free >= FREE_SPACE:
            return
    incremental = debug / "incremental"
    if not incremental.is_dir() or incremental.is_symlink():
        return
    for crate in incremental.iterdir():
        if crate.is_symlink() or not crate.is_dir():
            continue
        for session in crate.glob("s-*-*"):
            if (session.is_dir() and not session.is_symlink()
                    and not session.name.endswith("-working")
                    and session.stat().st_mtime < cutoff):
                shutil.rmtree(session)
                if shutil.disk_usage(debug).free >= FREE_SPACE:
                    return


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="origin/master")
    parser.add_argument("--full", action="store_true")
    parser.add_argument("--plan", action="store_true", help="print commands without running checks")
    parser.add_argument("--cache-trial", action="store_true",
                        help="measure an isolated, preconfigured sccache trial")
    parser.add_argument("--part", choices=PARTS, action="append")
    args = parser.parse_args()
    if args.base.startswith("-"):
        parser.error("expected a base revision")
    if args.cache_trial and not args.plan and os.environ.get("RUSTC_WRAPPER") != "sccache":
        parser.error("cache trials require RUSTC_WRAPPER=sccache")
    start_run = time.monotonic()
    selected, parts = scope(args)
    if args.part:
        parts.intersection_update(args.part)
    if not args.plan and parts.intersection({"check", "lint", "test"}):
        trim_target(ROOT / "target")
    if args.cache_trial and not args.plan:
        subprocess.run(["sccache", "--show-stats"], check=True)
    for part, command in commands(selected, args.base):
        if part not in parts:
            continue
        print(part, shlex.join(command), flush=True)
        if not args.plan:
            start = time.monotonic()
            if not shutil.which(command[0]):
                raise SystemExit(f"{part} requires {command[0]} on PATH")
            result = subprocess.run(command, check=False)
            print(f"{part} {time.monotonic() - start:.2f}s exit={result.returncode}", flush=True)
            if result.returncode:
                raise SystemExit(result.returncode)
    if not args.plan:
        print(f"total {time.monotonic() - start_run:.2f}s", flush=True)
        if args.cache_trial:
            subprocess.run(["sccache", "--show-stats"], check=True)


if __name__ == "__main__":
    main()
