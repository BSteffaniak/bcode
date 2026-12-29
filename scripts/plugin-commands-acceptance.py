#!/usr/bin/env python3
"""Compare the commands of plugins between a program that bundles the plugins and one that loads them.

BUNDLED is a `bcode` with every plugin and its interface linked in. INSTALLED is a `bcode` without
them, and PLUGINS the directory with its plugins (scripts/install-bundled-plugins.py, backend and
frontend). Every command line runs with both, in directories of their own and without network or
daemon where it can; standard output, standard error and the exit status must be the same.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile

PLUGINS = [
    "auth-broker-provider", "bedrock", "blims", "bmux-machines", "broker", "code_review", "e2b", "eval",
    "feedback", "git", "github-agents", "github-machines", "inbox", "loop", "machines", "metrics", "open",
    # Its sign-ins are among those that `accounts` lists.
    "openai-compatible",
    "read", "s3-store", "skills", "sprites", "usage", "workflow", "worktree",
]
COMMANDS = [
    "accounts", "auth-broker", "blims", "bmux-machines", "broker", "e2b", "eval", "feedback", "git",
    "github-agents", "github-machines", "goal", "inbox", "machine", "metrics", "open", "provider", "read",
    "review", "s3-store", "skill", "sprites", "usage", "workflows", "worktree",
]
FILES = {
    "page.html": "<!doctype html><title>T</title><h1>Heading</h1><p>Some <b>text</b>.</p>",
    "notes.md": "# Notes\n\nSome *text* and `code`.\n\n- one\n- two\n",
    "bad.toml": "not a workflow [",
    "skills/greet/SKILL.md": "---\nname: greet\ndescription: Greets\n---\nSay hello.\n",
}
# Command lines beyond help, with standard input where they read it.
CASES: list[tuple[list[str], str | None]] = [
    (["accounts", "--json"], None),
    (["auth-broker", "machines", "--device", "missing", "list"], None),
    (["blims", "status"], None),
    (["bmux-machines", "reach"], None),
    (["broker", "places"], None),
    (["broker", "at", "--directory", "broker", "state"], None),
    (["e2b", "login", "nonsense"], "key\n"),
    (["eval", "list", "."], None),
    (["eval", "validate", "bad.toml"], None),
    (["feedback", "list"], None),
    (["git", "--print-config"], None),
    (["github-agents", "verify", "missing"], None),
    (["github-machines", "workflow"], None),
    (["goal", "answer", "missing", "yes"], None),
    (["inbox", "show", "missing"], None),
    (["machine", "list"], None),
    (["machine", "place"], None),
    (["metrics", "--json"], None),
    (["open", "page.html"], None),
    (["open", "missing.html"], None),
    (["open", "-"], FILES["page.html"]),
    (["read", "notes.md"], None),
    (["read", "--color", "always", "notes.md"], None),
    (["read"], FILES["notes.md"]),
    (["read", "missing.md"], None),
    (["provider", "configure", "bedrock", "--help"], None),
    (["review", "unstaged"], None),
    (["s3-store", "logout"], None),
    (["skill", "check"], None),
    (["skill", "describe", "missing"], None),
    (["skill", "list", "--json"], None),
    (["sprites", "login"], "\n"),
    (["usage", "--to-ms", "1"], None),
    (["workflows", "validate", "bad.toml"], None),
    (["worktree", "list", "--json"], None),
    # Options of the program after a command, and what `--` hides from it.
    (["read", "notes.md", "--context", "missing"], None),
    (["read", "--state-root", "elsewhere", "notes.md"], None),
    (["blims", "status", "--state-root", "{directory}/other"], None),
    (["--state-root", "{directory}/other", "skill", "list", "--json"], None),
    (["read", "--", "--context"], None),
    (["read", "--yolo", "notes.md"], None),
    (["read", "--yolo", "--no-tools", "notes.md"], None),
    (["read", "notes.md", "--request-timeout-secs", "none"], None),
    (["read", "--config-only", "missing.toml", "notes.md"], None),
    (["read", "notes.md", "--version"], None),
    (["help", "machine", "list"], None),
    (["help", "worktree", "nonsense"], None),
    (["machine", "help", "create"], None),
]


def cases() -> list[tuple[list[str], str | None]]:
    for command in COMMANDS:
        yield [command, "--help"], None
        yield [command, "-h"], None
        yield ["help", command], None
        yield [command, "--no-such-option"], None
    yield from CASES


def prepare(directory: Path) -> tuple[Path, dict[str, str]]:
    work = directory / "work"
    for name, text in FILES.items():
        path = work / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    config = directory / "bcode.toml"
    enabled = ", ".join(f'"bcode.{plugin}"' for plugin in PLUGINS)
    config.write_text(f'[plugins]\ndefault = "none"\nenabled = [{enabled}, "bcode.fake-provider"]\n'
                      '[model]\nprovider_plugin_id = "bcode.fake-provider"\nmodel_id = "fake-echo"\n')
    environment = {name: value for name, value in os.environ.items() if not name.startswith("BCODE_")}
    environment |= {
        "HOME": str(directory / "home"), "XDG_CONFIG_HOME": str(directory / "config"),
        "BCODE_CONFIG": str(config), "BCODE_STATE_DIR": str(directory / "state"), "BCODE_NO_ONBOARD": "1",
        "BCODE_NO_CREDENTIAL_DISCOVERY": "1", "BCODE_NO_SESSION_RESURRECTION": "1", "NO_COLOR": "1",
    }
    (directory / "home").mkdir()
    subprocess.run(["git", "init", "--quiet", work], check=True)
    return work, environment


def run(program: Path, words: list[str], given: str | None, work: Path, environment: dict[str, str]):
    words = [word.replace("{directory}", str(work.parent)) for word in words]
    ended = subprocess.run([program, *words], cwd=work, env=environment, input=given or "", text=True,
                           capture_output=True, timeout=120)
    return ended.returncode, ended.stdout, ended.stderr


def closed_pipe(program: Path, work: Path, environment: dict[str, str]):
    """A reader that ends after one line, as `head -1` does."""
    child = subprocess.Popen([program, "read", "long.md"], cwd=work, env=environment, text=True,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    first = child.stdout.readline()
    child.stdout.close()
    problems = child.stderr.read()
    return child.wait(timeout=120), first, problems


def interrupted(program: Path, work: Path, environment: dict[str, str]):
    """An interrupt while a command waits for standard input."""
    child = subprocess.Popen([program, "read"], cwd=work, env=environment, text=True, stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        child.wait(timeout=2)
    except subprocess.TimeoutExpired:
        child.send_signal(signal.SIGINT)
    output, problems = child.communicate(timeout=120)
    return child.returncode, output, problems


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    # A background job of a shell ignores interrupts, and the programs would inherit that.
    signal.signal(signal.SIGINT, signal.default_int_handler)
    parser.add_argument("bundled", type=Path)
    parser.add_argument("installed", type=Path)
    parser.add_argument("plugins", type=Path)
    parser.add_argument("--show", action="store_true", help="print what every command line did")
    parser.add_argument("--only", help="command lines with this text")
    args = parser.parse_args()
    programs = [args.bundled.resolve(), args.installed.resolve()]
    different = []
    count = 0
    with tempfile.TemporaryDirectory(prefix="bcode-commands-") as scratch:
        scratch = Path(scratch).resolve()
        places = []
        for name in ["zqa", "zqb"]:
            (scratch / name).mkdir()
            work, environment = prepare(scratch / name)
            (work / "long.md").write_text("A line of text.\n\n" * 200_000)
            places.append((scratch / name, work, environment))
        root = scratch / name / "config" / "bcode"
        root.mkdir(parents=True)
        # Not beside the program: each daemon start reads all that is there.
        (root / "plugins").symlink_to(args.plugins.resolve(), target_is_directory=True)

        both = ThreadPoolExecutor(2)

        def compare(title: str, what) -> None:
            nonlocal count
            if args.only and args.only not in title:
                return
            count += 1

            def end(program: Path, place):
                directory, work, environment = place
                status, output, problems = what(program, work, environment)
                return status, *(text.replace(str(directory), "<directory>").replace(directory.name, "<side>")
                                 for text in (output, problems))

            ends = list(both.map(end, programs, places))
            if args.show or ends[0] != ends[1]:
                print(f"== {title}")
                for name, end in zip(["bundled", "installed"], ends[: 1 if ends[0] == ends[1] else 2]):
                    print(f"-- {name}: status {end[0]}\n{end[1]}\n-- standard error\n{end[2]}", flush=True)
            if ends[0] != ends[1]:
                different.append(title)

        try:
            for words, given in cases():
                compare(" ".join(words), lambda program, work, environment, words=words, given=given:
                        run(program, words, given, work, environment))
            compare("read long.md | head -1", closed_pipe)
            compare("read, interrupted", interrupted)
        finally:
            # Some of the commands start the daemon.
            for program, (_, work, environment) in zip(programs, places, strict=True):
                run(program, ["server", "stop"], None, work, environment)
                # Two of them do so in this one.
                run(program, ["--state-root", "{directory}/other", "server", "stop"], None, work, environment)
    print(f"{count} command lines, {len(different)} different")
    if different:
        sys.exit("different: " + "; ".join(different))


if __name__ == "__main__":
    main()
