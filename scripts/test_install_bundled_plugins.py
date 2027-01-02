"""Behavioral tests for reinstalling bundled plugins into one discovery root.

The shared packager is replaced (through `BMUX_PLUGIN_PACKAGER`) by a fake whose
builds are cheap: each library's bytes are its package and the generation named
by `FAKE_PLUGIN_GENERATION`, and it installs as BMUX's packager does, one
immutable `<root>/<plugin id>/<component>/<digest>/` directory per distinct
library, never removing one.

    python3 -m unittest scripts/test_install_bundled_plugins.py
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/install-bundled-plugins.py"

FAKE_PACKAGER = textwrap.dedent('''
    import argparse
    import hashlib
    import json
    import os
    from pathlib import Path

    ROLE_FEATURE = "dynamic-{}"


    def build_direct(implementation, role, features, release, target, cargo_target_dir, artifact_id, locked=False):
        package = Path(implementation).parent.name
        output = Path(os.environ["FAKE_PLUGIN_BUILD_DIR"]) / f"{package}-{role}.lib"
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(f"{package}:{role}:{os.environ['FAKE_PLUGIN_GENERATION']}")
        return output, {}


    def install(library, root, component, artifact_id):
        plugin_id = library.name.removesuffix(f"-{component}.lib")
        digest = hashlib.sha256(library.read_bytes()).hexdigest()
        destination = root / plugin_id / component / f"{digest}-0"
        receipt = {"schema_version": 1, "plugin_id": plugin_id, "component": component, "sha256": digest}
        if destination.exists():
            return destination
        destination.mkdir(parents=True)
        (destination / library.name).write_bytes(library.read_bytes())
        (destination / "artifact.json").write_text(json.dumps(receipt))
        return destination


    def sync_directory(path):
        pass


    if __name__ == "__main__":
        parser = argparse.ArgumentParser()
        parser.add_argument("--implementation-manifest", type=Path)
        parser.add_argument("--output", type=Path)
        parser.add_argument("--component", default="backend")
        parser.add_argument("--build", action="store_true")
        parser.add_argument("--release", action="store_true")
        parser.add_argument("--target")
        parser.add_argument("--install-root", type=Path)
        args = parser.parse_args()
        library, _ = build_direct(args.implementation_manifest, args.component, [], args.release,
                                  args.target, None, "cli")
        print(install(library, args.install_root, args.component, "cli"))
''')


class InstallBundledPluginsTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        base = Path(self.directory.name)
        self.root = base / "plugins"
        self.packager = base / "fake-packager.py"
        self.packager.write_text(FAKE_PACKAGER)
        self.builds = base / "builds"

    def tearDown(self):
        self.directory.cleanup()

    def install(self, generation, *plugins):
        environment = dict(os.environ, BMUX_PLUGIN_PACKAGER=str(self.packager),
                           FAKE_PLUGIN_BUILD_DIR=str(self.builds), FAKE_PLUGIN_GENERATION=str(generation))
        selection = [argument for plugin in plugins for argument in ("--plugin", plugin)]
        subprocess.run([sys.executable, "-B", str(SCRIPT), str(self.root), *selection],
                       check=True, env=environment, cwd=ROOT, stdout=subprocess.DEVNULL)

    def artifacts(self, plugin_id, component="backend"):
        return sorted(entry.name for entry in (self.root / plugin_id / component).iterdir())

    @staticmethod
    def digest(plugin_id, generation, component="backend"):
        return hashlib.sha256(f"{plugin_id}:{component}:{generation}".encode()).hexdigest() + "-0"

    def test_reinstall_replaces_the_previous_artifact(self):
        self.install(1, "bcode_shell_plugin", "bcode_filesystem_plugin")
        self.install(2, "bcode_shell_plugin", "bcode_filesystem_plugin")
        for plugin in ("shell-plugin", "filesystem-plugin"):
            self.assertEqual(self.artifacts(plugin), [self.digest(plugin, 2)])

    def test_unchanged_reinstall_keeps_the_installed_artifact(self):
        self.install(1, "bcode_shell_plugin")
        installed = self.root / "shell-plugin/backend" / self.digest("shell-plugin", 1) / "artifact.json"
        before = installed.stat().st_ino
        self.install(1, "bcode_shell_plugin")
        self.assertEqual(self.artifacts("shell-plugin"), [self.digest("shell-plugin", 1)])
        self.assertEqual(installed.stat().st_ino, before)

    def test_reinstall_leaves_other_plugins_and_foreign_entries_alone(self):
        self.install(1, "bcode_shell_plugin", "bcode_filesystem_plugin")
        component = self.root / "shell-plugin/backend"
        foreign = component / "not-an-artifact"
        foreign.mkdir()
        (foreign / "keep").write_text("keep")
        other_receipt = component / "other-plugins-artifact"
        other_receipt.mkdir()
        (other_receipt / "artifact.json").write_text(json.dumps({"plugin_id": "filesystem-plugin",
                                                                 "component": "backend"}))
        linked = component / "linked"
        linked.symlink_to(self.root / "filesystem-plugin/backend" / self.digest("filesystem-plugin", 1))
        frontend = self.root / "shell-plugin/frontend/kept"
        frontend.mkdir(parents=True)
        (frontend / "artifact.json").write_text(json.dumps({"plugin_id": "shell-plugin", "component": "frontend"}))

        self.install(2, "bcode_shell_plugin")

        self.assertEqual(self.artifacts("shell-plugin"),
                         sorted([self.digest("shell-plugin", 2), "linked", "not-an-artifact",
                                 "other-plugins-artifact"]))
        self.assertEqual((foreign / "keep").read_text(), "keep")
        self.assertEqual(self.artifacts("filesystem-plugin"), [self.digest("filesystem-plugin", 1)])
        self.assertEqual(self.artifacts("shell-plugin", "frontend"), ["kept"])

    def test_interrupted_retirement_is_finished(self):
        self.install(1, "bcode_shell_plugin")
        leftover = self.root / "shell-plugin/backend/.retired-interrupted"
        leftover.mkdir()
        (leftover / "artifact.json").write_text("{}")
        self.install(2, "bcode_shell_plugin")
        self.assertEqual(self.artifacts("shell-plugin"), [self.digest("shell-plugin", 2)])

    def test_a_plugin_without_a_frontend_is_named_and_not_built(self):
        environment = dict(os.environ, BMUX_PLUGIN_PACKAGER=str(self.packager),
                           FAKE_PLUGIN_BUILD_DIR=str(self.builds), FAKE_PLUGIN_GENERATION="1")
        provider = "bcode_openai_compatible_provider_plugin"
        command = [sys.executable, "-B", str(SCRIPT), str(self.root), "--component", "frontend"]
        named = subprocess.run([*command, "--plugin", provider], env=environment, cwd=ROOT,
                               capture_output=True, text=True)
        self.assertNotEqual(named.returncode, 0)
        self.assertIn(f"{provider} has no frontend", named.stderr)
        every = subprocess.run([*command, "--all"], env=environment, cwd=ROOT, capture_output=True,
                               text=True, check=True)
        self.assertIn(f"{provider} has no frontend", every.stderr)
        self.assertFalse((self.root / "openai-compatible-provider-plugin").exists())
        self.assertEqual(self.artifacts("shell-plugin", "frontend"),
                         [self.digest("shell-plugin", 1, "frontend")])


if __name__ == "__main__":
    unittest.main()
