#!/usr/bin/env python3
"""Install a plugin's packaged backend into a discovery root, as BMUX publishes plugins.

Packages the plugin crate itself with the selected shared packager
(scripts/package-plugin.py; no wrapper crate) and installs the artifact with
the declaration it embeds into ROOT/<plugin id>/backend/<digests>/, the layout
Bcode discovers. Used by smoke scripts; never installs into a user plugin root
unless told to.
"""
import argparse
from pathlib import Path
import runpy


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("plugin", type=Path, help="plugin crate directory with Cargo.toml")
    parser.add_argument("destination", type=Path, help="discovery root to install into")
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    implementation = (root / args.plugin).resolve()
    packager = runpy.run_path(str(root / "scripts/package-plugin.py"))["shared_packager"]()
    shared = runpy.run_path(str(packager))
    artifact, _ = shared["build_direct"](implementation / "Cargo.toml", "backend", [], args.release,
                                         None, None, "smoke")
    print(shared["install"](artifact, args.destination.resolve(), "backend", "smoke"))


if __name__ == "__main__":
    main()
