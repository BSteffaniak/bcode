#!/usr/bin/env python3
"""Package selected bundled plugin crates as shared-ABI dynamic components.

Each crate packages itself (role features plus `declared_plugin!`) through the
selected shared packager; no wrapper crate is generated. Each artifact is
installed immutably, with the crate's embedded declaration as its sidecar, and
replaces the plugin's previously installed artifact of that component, so the
root holds one build of each plugin. This does not activate plugins, replace a
running daemon, or silently override bundled selection.
"""
import argparse
from pathlib import Path
import runpy
import sys
import tomllib


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("install_root", type=Path, nargs="?", default=root / "target/debug/plugins")
    parser.add_argument("--plugin", action="append", default=[], help="bundled Cargo dependency name; repeatable")
    parser.add_argument("--all", action="store_true", help="package every declared bundled plugin")
    parser.add_argument("--component", choices=["backend", "frontend"], default="backend")
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--target")
    args = parser.parse_args()
    workspace = tomllib.loads((root / "Cargo.toml").read_text())
    bundled = tomllib.loads((root / "packages/bundled-plugins/Cargo.toml").read_text())
    dependencies = workspace["workspace"]["dependencies"]
    declared = {selection[4:] for feature, selections in bundled["features"].items()
                if feature.startswith("static-bundled-") for selection in selections
                if selection.startswith("dep:")}
    selected = sorted(declared) if args.all else args.plugin or [
        "bcode_filesystem_plugin", "bcode_shell_plugin",
        "bcode_openai_compatible_provider_plugin", "bcode_default_agents_plugin",
    ]
    unknown = set(selected) - declared
    if unknown:
        parser.error(f"not bundled implementation dependencies: {sorted(unknown)}")
    packaging = runpy.run_path(str(root / "scripts/package-plugin.py"))
    shared = runpy.run_path(str(packaging["shared_packager"]()))
    install_root = args.install_root.resolve()
    role = shared["ROLE_FEATURE"].format(args.component)
    for package in dict.fromkeys(selected):
        dependency = dependencies[package]
        if not isinstance(dependency, dict) or "path" not in dependency:
            parser.error(f"{package} has no declared local implementation path")
        implementation = (root / dependency["path"]).resolve()
        if role not in tomllib.loads((implementation / "Cargo.toml").read_text()).get("features", {}):
            # Its crate offers no such package: a plugin without a terminal interface or commands
            # has no frontend.
            if not args.all:
                parser.error(f"{package} has no {args.component}")
            print(f"{package} has no {args.component}", file=sys.stderr)
            continue
        # One stable artifact id per build of a package, so a rebuild replaces its own
        # library snapshot (`<target>/artifacts/<id>/`) instead of adding one, and an
        # unchanged rebuild reproduces the installed artifact exactly.
        profile = "release" if args.release else "debug"
        artifact_id = "-".join(["bcode-bundled", package, args.component, profile, *filter(None, [args.target])])
        library, _ = shared["build_direct"](implementation / "Cargo.toml", args.component, [], args.release,
                                            args.target, None, artifact_id)
        print(packaging["install_replacing"](shared, library, install_root, args.component, artifact_id))


if __name__ == "__main__":
    main()
