"""Measure eager and on-demand loading of tools with a real bcode binary.

Usage: measure.py BCODE WORK DEFINITIONS [--upstream URL] [--only SCENARIO...] [--fresh]

BCODE is a binary built with the feature static-bundled-mcp-plugin, WORK a new directory, and
DEFINITIONS a directory with github.json, browser.json and files.json: each the `tools` array of
a real server. One session does the tasks in tasks.json in order; with --fresh each task has its own. No model is called unless
--upstream names a local one. Tokens are counted by tiktoken (o200k_base) over compact JSON, so
they are close to, but not, what a provider bills.
"""
import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import time

import tiktoken

HERE = pathlib.Path(__file__).parent
ENCODING = tiktoken.get_encoding("o200k_base")
# What a coding agent uses in nearly every session.
CORE = ["shell.run", "filesystem.read", "filesystem.edit", "filesystem.write",
        "filesystem.list", "filesystem.find", "filesystem.grep"]
SCENARIOS = {
    "native-eager": ("eager", False),
    "native-on-demand": ("on-demand", False),
    "mcp-eager": ("eager", True),
    "mcp-on-demand": ("on-demand", True),
}


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def tokens(text):
    return ENCODING.encode(text, disallowed_special=())


def wire(name):
    return re.sub(r"[^A-Za-z0-9_-]", "_", name)


def shared(left, right):
    count = 0
    for a, b in zip(left, right):
        if a != b:
            break
        count += 1
    return count


def configure(root, loading, with_mcp, definitions, tasks, port):
    config = root / "xdg/bcode"
    config.mkdir(parents=True)
    for name in ("home", "work"):
        (root / name).mkdir()
    (root / "work/notes.txt").write_text("buy milk\n")
    enabled = json.dumps(CORE)
    lines = ['[model]', 'provider_plugin_id = "bcode.openai-compatible"', 'model_id = "local"',
             # Ends the task of a model that repeats itself.
             'max_tool_rounds = 12',
             '[model.settings]', f'base_url = "http://127.0.0.1:{port}/v1"',
             '[tools.loading]', f'mode = "{loading}"', f'always = {enabled}',
             # Nobody answers here, so what would ask is refused.
             '[agent.build.permission]', 'refuse_instead_of_asking = true',
             '[agent.build.permission.tools]']
    lines += [f'"{tool}" = "allow"' for tool in sorted({task["tool"] for task in tasks})]
    if with_mcp:
        servers = {"notes": HERE / "notes.json"}
        servers.update({name: definitions / f"{name}.json" for name in ("github", "browser", "files")})
        # The default agents offer only the tools they know, so each other one is turned on by name.
        lines += ["[agent.build.tools]"]
        lines += [f'"mcp.{name}.{tool["name"]}" = true'
                  for name, path in servers.items() for tool in json.loads(path.read_text())]
        (config / "mcp.toml").write_text("".join(
            f'[servers.{name}]\ncommand = "python3"\nargs = '
            f'{json.dumps([str(HERE / "replay_server.py"), str(path), str(root / "calls")])}\n'
            for name, path in servers.items()))
    (root / "bcode.toml").write_text("\n".join(lines) + "\n")


def completed(root, number):
    """Names and arguments of the calls after request `number` that got a result."""
    paths = sorted((root / "requests").glob("*.json"))[number:]
    messages = json.loads(paths[-1].read_bytes())["messages"] if paths else []
    last = max((i for i, m in enumerate(messages) if m["role"] == "user"), default=0)
    answered = {m["tool_call_id"] for m in messages[last:] if m["role"] == "tool"}
    for message in messages[last:]:
        for call in message.get("tool_calls") or []:
            if call["id"] in answered:
                name, arguments = call["function"]["name"], json.loads(call["function"]["arguments"])
                if name == "tool_call":
                    name, arguments = arguments.get("name", ""), arguments.get("arguments", {})
                yield wire(name), arguments


def run(bcode, root, tasks, port, upstream, fresh):
    (root / "requests").mkdir()
    (root / "calls").touch()
    endpoint = subprocess.Popen([sys.executable, HERE / "endpoint.py", str(port),
                                 root / "requests", *([upstream] if upstream else [])])
    environment = {"PATH": os.environ["PATH"], "HOME": str(root / "home"),
                   "XDG_CONFIG_HOME": str(root / "xdg"), "BCODE_CONFIG": str(root / "bcode.toml"),
                   "BCODE_STATE_DIR": str(root / "state"), "OPENAI_API_KEY": "none"}

    def call(*arguments):
        done = subprocess.run([bcode, *arguments], env=environment, cwd=root / "work", text=True,
                              capture_output=True, timeout=3000)
        if done.returncode:
            sys.stderr.write(done.stdout[-600:] + done.stderr[-600:])
        return done.stdout

    outcomes = []
    try:
        session = call("session", "create").split()[-1]
        for task in tasks:
            if fresh:
                session = call("session", "create").split()[-1]
            before, start = len((root / "calls").read_text().splitlines()), time.monotonic()
            requests = len(list((root / "requests").glob("*.json")))
            call("send", session, task["prompt"], "--wait", "--json", "--timeout-secs", "2400")
            calls = [json.loads(c) for c in (root / "calls").read_text().splitlines()[before:]]
            if not task["tool"].startswith("mcp."):
                calls = [{"name": name, "arguments": arguments}
                         for name, arguments in completed(root, requests)]
            remote = task["tool"].split(".", 2)[2] if calls and task["tool"].startswith("mcp.") \
                else wire(task["tool"])
            outcomes.append({
                "tool": task["tool"],
                "ok": any(c["name"] == remote and task["expect"] in json.dumps(c["arguments"])
                          for c in calls),
                "other_calls": [c["name"] for c in calls if c["name"] != remote],
                "requests": len(list((root / "requests").glob("*.json"))) - requests,
                "seconds": round(time.monotonic() - start, 1)})
    finally:
        call("server", "stop")
        endpoint.terminate()
    return outcomes


def analyse(root):
    requests = [json.loads(path.read_bytes()) for path in sorted((root / "requests").glob("*.json"))]
    return analyse_requests([request for request in requests if request.get("tools")])


def analyse_requests(requests):
    """Tokens of requests that offer tools, with what a prefix cache would reuse."""
    total = reused = 0
    previous, first = [], None
    for request in requests:
        # Providers put tools before messages, so that is the order of the prefix.
        encoded = tokens(compact(request["tools"]) + compact(request["messages"]))
        first = first or {"tools": len(request["tools"]),
                          "tool_tokens": len(tokens(compact(request["tools"]))),
                          "request_tokens": len(encoded)}
        total += len(encoded)
        reused += shared(previous, encoded)
        previous = encoded
    fresh = total - reused
    # Reading the cache costs a tenth of an input token, writing it a quarter more (Anthropic).
    return {**(first or {}), "input": total, "reused": reused, "fresh": fresh,
            "cost_cached": round(reused * 0.1 + fresh * 1.25)}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("bcode", type=pathlib.Path)
    parser.add_argument("work", type=pathlib.Path)
    parser.add_argument("definitions", type=pathlib.Path)
    parser.add_argument("--upstream")
    parser.add_argument("--only", nargs="*", default=list(SCENARIOS))
    parser.add_argument("--fresh", action="store_true")
    options = parser.parse_args()
    tasks = json.loads((HERE / "tasks.json").read_text())
    options.work.mkdir()
    for index, name in enumerate(options.only):
        with_mcp = SCENARIOS[name][1]
        chosen = [task for task in tasks if with_mcp or not task["tool"].startswith("mcp.")]
        root = options.work.resolve() / name
        root.mkdir()
        port = 18931 + index
        configure(root, *SCENARIOS[name], options.definitions.resolve(), chosen, port)
        outcomes = run(options.bcode.resolve(), root, chosen, port, options.upstream, options.fresh)
        result = {"scenario": name, **analyse(root), "tasks": outcomes}
        (root / "result.json").write_text(json.dumps(result, indent=1))
        print(json.dumps({**result, "tasks": f'{sum(o["ok"] for o in outcomes)}/{len(outcomes)}',
                          "requests": sum(o["requests"] for o in outcomes),
                          "seconds": round(sum(o["seconds"] for o in outcomes), 1)}), flush=True)


if __name__ == "__main__":
    main()
