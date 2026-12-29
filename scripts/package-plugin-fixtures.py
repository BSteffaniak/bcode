#!/usr/bin/env python3
"""Package the dynamic plugin fixtures that Bcode's tests load, and export them.

Each fixture is a plugin crate packaged wrapper-free by BMUX's packager (see
scripts/package-plugin.py): `cargo rustc --crate-type cdylib` with one role
feature and `--cfg bmux_plugin_dylib`, in its own `target/plugin-dylib`
directory. Every artifact is copied to `target/plugin-fixtures/<fixture>/`
because several fixtures share one crate (and so one Cargo output name), and
its absolute path is published under the environment variable the tests read.
They are also installed in BMUX's packaged layout under
`target/plugin-fixtures/roots/<fixture>/`, published as `BCODE_*_PLUGIN_ROOT`.

    python3 scripts/package-plugin-fixtures.py              # build, print the report
    eval "$(python3 scripts/package-plugin-fixtures.py --print-env)"  # for cargo test
    python3 scripts/package-plugin-fixtures.py --nextest-env  # nextest setup script

`cargo nextest run` runs this automatically for the tests that need it
(.config/nextest.toml). Rebuilds are incremental. Python 3.11+.

Run directly or as nextest's setup script, the fixtures build identically, so
either reuses the other's build: always into this checkout's
`target/plugin-dylib` and always with this checkout's toolchain (the `rustc`
on PATH), whatever `CARGO_TARGET_DIR` and `RUSTC` the caller inherited. A
parent BMUX session, for one, exports both for its own checkout. plug-rt's
build script reruns whenever `RUSTC` changes (it fingerprints the compiler),
so building once with `RUSTC` set and once without rebuilt plug-rt and every
crate above it (the SDKs, Bcode's own crates and the plugins) each time.
"""
import argparse
import json
import os
from pathlib import Path
import runpy
import shutil
import sys

# (fixture, crate directory, component, extra features, environment variable)
FIXTURES = [
    # Hosts under test build the static hello example with `tui`, so the
    # dynamic backend carries the same declarations.
    ("hello-backend", "examples/hello-plugin", "backend", ["tui"], "BCODE_HELLO_BACKEND_ARTIFACT"),
    ("hello-frontend", "examples/hello-plugin", "frontend", [], "BCODE_HELLO_FRONTEND_ARTIFACT"),
    ("git-frontend", "plugins/git-plugin", "frontend", [], "BCODE_GIT_FRONTEND_ARTIFACT"),
    ("question-backend", "plugins/question-plugin", "backend", [], "BCODE_QUESTION_BACKEND_ARTIFACT"),
    ("question-frontend", "plugins/question-plugin", "frontend", [], "BCODE_QUESTION_FRONTEND_ARTIFACT"),
    ("filesystem-backend", "plugins/filesystem-plugin", "backend", [], "BCODE_FILESYSTEM_BACKEND_ARTIFACT"),
    ("filesystem-frontend", "plugins/filesystem-plugin", "frontend", [], "BCODE_FILESYSTEM_FRONTEND_ARTIFACT"),
    ("shell-backend", "plugins/shell-plugin", "backend", [], "BCODE_SHELL_BACKEND_ARTIFACT"),
    ("shell-frontend", "plugins/shell-plugin", "frontend", [], "BCODE_SHELL_FRONTEND_ARTIFACT"),
    ("default-agents-backend", "plugins/default-agents-plugin", "backend", [], "BCODE_DEFAULT_AGENTS_BACKEND_ARTIFACT"),
    ("fake-provider-backend", "plugins/fake-provider-plugin", "backend", [], "BCODE_FAKE_PROVIDER_BACKEND_ARTIFACT"),
    ("worktree-backend", "plugins/worktree-plugin", "backend", [], "BCODE_WORKTREE_BACKEND_ARTIFACT"),
    ("metrics-backend", "plugins/metrics-plugin", "backend", [], "BCODE_METRICS_BACKEND_ARTIFACT"),
    ("graphite-backend", "plugins/graphite-plugin", "backend", [], "BCODE_GRAPHITE_BACKEND_ARTIFACT"),
    ("xray-backend", "plugins/xray-plugin", "backend", [], "BCODE_XRAY_BACKEND_ARTIFACT"),
]


def use_checkout_toolchain() -> None:
    """Build with the `rustc` on PATH (this checkout's toolchain), never an inherited `RUSTC`."""
    inherited = os.environ.pop("RUSTC", None)
    checkout = shutil.which("rustc")
    if inherited and not (checkout and os.path.realpath(shutil.which(inherited) or inherited)
                          == os.path.realpath(checkout)):
        print(f"package-plugin-fixtures: ignoring RUSTC={inherited}; building with "
              f"{checkout} (this checkout's toolchain)", file=sys.stderr)


def reuse_workspace_metadata(shared: dict, metadata: dict) -> None:
    """Answer the packager's `cargo metadata` for this workspace's crates from `metadata`.

    The packager resolves each crate's workspace before building it, which takes
    several seconds here; every fixture crate is a member of this one workspace.
    The packager's functions read `cargo_metadata` from `shared`, its globals.
    """
    resolve = shared["cargo_metadata"]
    members = {Path(package["manifest_path"]).resolve() for package in metadata["packages"]
               if package["id"] in metadata["workspace_members"]}

    def cargo_metadata(manifest: Path) -> dict:
        return metadata if Path(manifest).resolve() in members else resolve(manifest)

    shared["cargo_metadata"] = cargo_metadata


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--fixture", action="append", choices=[fixture[0] for fixture in FIXTURES],
                        help="package only this fixture; repeatable (default: all)")
    parser.add_argument("--release", action="store_true")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--print-env", action="store_true", help="print `export NAME=path` lines")
    output.add_argument("--nextest-env", action="store_true",
                        help="append NAME=path lines to $NEXTEST_ENV (nextest setup scripts)")
    args = parser.parse_args()
    use_checkout_toolchain()
    packaging = runpy.run_path(str(root / "scripts/package-plugin.py"))
    metadata = packaging["workspace_metadata"](root)
    shared = runpy.run_path(str(packaging["shared_packager"](metadata)))
    reuse_workspace_metadata(shared, metadata)
    selected = [fixture for fixture in FIXTURES if not args.fixture or fixture[0] in args.fixture]
    destination_root = root / "target/plugin-fixtures"
    target_dir = root / "target/plugin-dylib"
    environment = {}
    for name, crate, component, features, variable in selected:
        library, _ = shared["build_direct"](root / crate / "Cargo.toml", component, features,
                                            args.release, None, target_dir, f"bcode-fixture-{name}")
        destination = destination_root / name / library.name
        destination.parent.mkdir(parents=True, exist_ok=True)
        staged = destination.with_name(f".{library.name}.staged")
        shutil.copy2(library, staged)
        os.replace(staged, destination)
        environment[variable] = str(destination)
        # Also install it as BMUX's packager publishes plugins, in a root of its
        # own that tests discover (or link plugin directories from) instead of
        # copying the library: every test then loads one file, which the
        # system inspects once rather than on each fresh copy.
        plugin_root = destination_root / "roots" / name
        packaging["install_replacing"](shared, library, plugin_root, component, f"bcode-fixture-{name}")
        environment[variable.removesuffix("_ARTIFACT") + "_PLUGIN_ROOT"] = str(plugin_root)
    report = {"schema_version": 1, "environment": environment}
    (destination_root / "artifacts.json").write_text(json.dumps(report, indent=2) + "\n")
    if args.nextest_env:
        target = os.environ.get("NEXTEST_ENV")
        if not target:
            parser.error("--nextest-env runs as a nextest setup script, which sets NEXTEST_ENV")
        with open(target, "a", encoding="utf-8") as stream:
            for variable, path in environment.items():
                stream.write(f"{variable}={path}\n")
    elif args.print_env:
        for variable, path in environment.items():
            print(f"export {variable}='{path}'")
    else:
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
