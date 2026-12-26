#!/usr/bin/env python3
"""Mark the items that the questions ask about as deprecated, or remove the marks again.

rustc then reports every use it resolves, which gives expected answers that come neither from a
text search nor from a language server. `collect` turns cargo's JSON messages into those answers.

  mark_uses.py mark
  cargo check --workspace --all-targets --message-format=json > messages.json
  mark_uses.py unmark
  mark_uses.py collect messages.json > expected-rust.json
"""

import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[3]

# Question, file, and the exact text that the mark goes above.
ITEMS = [
    ("retained-runtime-get", "packages/model-provider-runtime/src/retained_runtime.rs",
     "    pub fn get(&self) -> Result<&ProviderRuntime, ProviderRuntimeError> {"),
    ("permission-mode-trait-method", "packages/session/models/src/application.rs",
     "    fn set_session_permission_mode("),
    ("call-service-trait-method", "packages/plugin-sdk/src/application.rs",
     "    fn call_plugin_service("),
    ("page-surface-trait-method", "packages/plugin-sdk/src/tui.rs",
     "    fn page_surface(&self) -> Option<PluginTuiPageSurface> {"),
    ("path-display", "packages/path-display/src/lib.rs",
     "pub fn display(path: impl AsRef<Path>, working_directory: impl AsRef<Path>) -> DisplayPath {"),
    ("policy-summary-field", "packages/agent-profile/src/lib.rs",
     "    pub summary: Option<String>,\n}\n\nimpl ToolPolicyPreparation {"),
    ("read-only-variant", "packages/agent-profile/src/lib.rs", "    ReadOnly,"),
    ("sdk-is-cancelled", "packages/plugin-sdk/src/lib.rs",
     "    pub fn is_cancelled(&self) -> bool {"),
    ("invocation-context", "packages/plugin-sdk/src/tool_service.rs",
     "pub fn invocation_context("),
    ("surface-factory-trait", "packages/plugin-sdk/src/tui.rs",
     "pub trait PluginTuiSurfaceFactory: Send + Sync {"),
]
# Names that a use must contain, for items whose mark also covers others.
NAMES = {"surface-factory-trait": "PluginTuiSurfaceFactory"}


def mark(name, line):
    indent = line[: len(line) - len(line.lstrip())]
    return f'{indent}#[deprecated(note = "question:{name}")]\n'


def main():
    command = sys.argv[1]
    if command == "collect":
        return collect(sys.argv[2])
    for name, file, line in ITEMS:
        path = ROOT / file
        text = path.read_text()
        added = mark(name, line)
        text = text.replace(added, "")
        if command == "mark":
            if text.count(line + "\n") != 1:
                raise SystemExit(f"{name}: the marked text must occur exactly once in {file}")
            text = text.replace(line + "\n", added + line + "\n")
        path.write_text(text)


def collect(messages):
    # Lines below a mark were one further down than they are in the unmarked file.
    marks = {}
    for _, file, line in ITEMS:
        text = (ROOT / file).read_text()
        marks.setdefault(file, []).append(text[: text.index(line + "\n")].count("\n") + 1)
    marks = {file: [number + above for above, number in enumerate(sorted(numbers))]
             for file, numbers in marks.items()}
    found = {name: set() for name, _, _ in ITEMS}
    for text in open(messages):
        message = json.loads(text)
        if message.get("reason") != "compiler-message":
            continue
        diagnostic = message["message"]
        match = re.search(r"question:([\w-]+)", diagnostic["message"])
        if not match:
            continue
        for span in diagnostic["spans"]:
            if not span["is_primary"]:
                continue
            while span.get("expansion") and not (ROOT / span["file_name"]).exists():
                span = span["expansion"]["span"]
            file, line = span["file_name"], span["line_start"]
            line -= sum(1 for number in marks.get(file, []) if number < line)
            # A trait passes its mark on to its methods, whose calls are not uses of its name.
            named = NAMES.get(match[1], "")
            if named in (ROOT / file).read_text().splitlines()[line - 1]:
                found[match[1]].add(f"{file}:{line}")
    print(json.dumps({name: sorted(rows) for name, rows in found.items()}, indent=1))


main()
