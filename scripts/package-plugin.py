#!/usr/bin/env python3
"""Use BMUX's shared packager; Bcode does not own another one.

`install_replacing` installs through it and retires the plugin's previous
artifacts, for roots that hold one build of each plugin.

The packager is taken from the BMUX revision this workspace actually resolves
`bmux_plugin_sdk` to (`cargo metadata`): the git-pinned checkout, or a local
path patch when one is selected. Plugin crates package themselves wrapper-free
(`declared_plugin!` plus the `dynamic-backend`/`dynamic-frontend` role features);
see docs/dynamic-plugin-packaging.md. `BMUX_PLUGIN_PACKAGER` overrides the
location only to test other tooling.
"""
from pathlib import Path
import json
import os
import runpy
import shutil
import subprocess

SDK_PACKAGE = "bmux_plugin_sdk"


def workspace_root() -> Path:
    return Path(__file__).resolve().parents[1]


def workspace_metadata(root: Path | None = None) -> dict:
    """`cargo metadata` of this workspace (several seconds in a workspace this size)."""
    root = root or workspace_root()
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(root / "Cargo.toml")],
        check=True, stdout=subprocess.PIPE, text=True, cwd=root)
    return json.loads(result.stdout)


def selected_sdk_manifest(root: Path | None = None, metadata: dict | None = None) -> Path:
    """The `bmux_plugin_sdk` manifest this workspace resolves, as Cargo selected it.

    `metadata` is this workspace's `cargo metadata`, when the caller already has it.
    """
    metadata = metadata or workspace_metadata(root)
    candidates = {Path(package["manifest_path"]) for package in metadata["packages"]
                  if package["name"] == SDK_PACKAGE}
    if len(candidates) != 1:
        raise RuntimeError(f"expected one resolved {SDK_PACKAGE}, found {len(candidates)}")
    return candidates.pop()


def shared_packager(metadata: dict | None = None) -> Path:
    """BMUX's `scripts/package-plugin.py` from the selected SDK's own source tree.

    `metadata` is this workspace's `cargo metadata`, when the caller already has it.
    """
    explicit = os.environ.get("BMUX_PLUGIN_PACKAGER")
    if explicit:
        path = Path(explicit).resolve()
    else:
        # <bmux>/packages/plugin-sdk/Cargo.toml -> <bmux>/scripts/package-plugin.py
        path = selected_sdk_manifest(metadata=metadata).parents[2] / "scripts/package-plugin.py"
    if not path.is_file():
        raise RuntimeError(f"selected shared packager is unavailable: {path}")
    return path


# Artifacts being removed by `install_replacing`; hidden, so discovery skips them.
RETIRED_PREFIX = ".retired-"


def install_replacing(shared: dict, library: Path, root: Path, component: str, artifact_id: str) -> Path:
    """Install `library` with the shared packager, then retire the plugin's other artifacts.

    The shared `install` publishes immutable artifacts and never removes one, so
    reinstalling a rebuilt plugin would leave two backends of one plugin in the
    root, which discovery refuses. The new artifact is published first (atomically,
    by the shared installer); each other artifact of the same plugin id and
    component is then renamed to a hidden name, which discovery skips, before it
    is deleted, so no reader ever sees a partly deleted artifact. Only directories
    whose receipt names this plugin and component are retired: links, files and
    anything else in the directory are left alone, as is every other plugin.
    """
    installed = shared["install"](library, root, component, artifact_id)
    parent = installed.parent
    plugin_id = parent.parent.name
    for entry in sorted(parent.iterdir()):
        if entry.name.startswith(RETIRED_PREFIX) and entry.is_dir() and not entry.is_symlink():
            # Left behind by an interrupted retirement; already invisible to discovery.
            shutil.rmtree(entry)
            continue
        if entry == installed or entry.name.startswith(".") or entry.is_symlink() or not entry.is_dir():
            continue
        try:
            receipt = json.loads((entry / "artifact.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if not isinstance(receipt, dict) or (receipt.get("plugin_id"), receipt.get("component")) != (plugin_id, component):
            continue
        retired = parent / f"{RETIRED_PREFIX}{entry.name}"
        entry.rename(retired)
        shared["sync_directory"](parent)
        shutil.rmtree(retired)
    return installed


if __name__ == "__main__":
    runpy.run_path(str(shared_packager()), run_name="__main__")
