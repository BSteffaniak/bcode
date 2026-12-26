"""Check the permission of an MCP tool with a real bcode binary. Usage: permission.py BCODE WORK

The scripted model finds the tool on demand and calls it. There is no rule for it, so the call must
wait. It is denied once and approved once; only the approved one may reach the server.
"""
import json
import os
import pathlib
import subprocess
import sys
import time

HERE = pathlib.Path(__file__).parent
BCODE, WORK = pathlib.Path(sys.argv[1]).resolve(), pathlib.Path(sys.argv[2])
PORT = 18990
TASK = json.loads((HERE / "tasks.json").read_text())[0]

WORK.mkdir()
WORK = WORK.resolve()
for name in ("home", "work", "requests", "xdg/bcode"):
    (WORK / name).mkdir(parents=True)
CALLS = WORK / "calls"
CALLS.touch()
(WORK / "bcode.toml").write_text(f"""[model]
provider_plugin_id = "bcode.openai-compatible"
model_id = "local"
[model.settings]
base_url = "http://127.0.0.1:{PORT}/v1"
[tools.loading]
mode = "on-demand"
always = ["shell.run", "filesystem.read"]
[agent.build.tools]
"mcp.notes.add_note" = true
""")
arguments = json.dumps([str(HERE / "replay_server.py"), str(HERE / "notes.json"), str(CALLS)])
(WORK / "xdg/bcode/mcp.toml").write_text(
    f'[servers.notes]\ncommand = "python3"\nargs = {arguments}\n')
ENVIRONMENT = {"PATH": os.environ["PATH"], "HOME": str(WORK / "home"),
               "XDG_CONFIG_HOME": str(WORK / "xdg"), "BCODE_CONFIG": str(WORK / "bcode.toml"),
               "BCODE_STATE_DIR": str(WORK / "state"), "OPENAI_API_KEY": "none"}


def command(*arguments):
    return [str(BCODE), *arguments]


def call(*arguments):
    return subprocess.run(command(*arguments), env=ENVIRONMENT, cwd=WORK / "work", text=True,
                          capture_output=True, timeout=60).stdout


endpoint = subprocess.Popen([sys.executable, HERE / "endpoint.py", str(PORT), WORK / "requests"])
try:
    session = call("session", "create").split()[-1]
    for decision, expected in (("deny", 0), ("approve", 1)):
        turn = subprocess.Popen(command("send", session, TASK["prompt"], "--wait", "--json"),
                                env=ENVIRONMENT, cwd=WORK / "work", stdout=subprocess.DEVNULL)
        pending = []
        for _ in range(100):
            text = call("permission", "list", "--session-id", session, "--json")
            pending = json.loads(text) if text.strip() else []
            pending = pending if isinstance(pending, list) else pending.get("permissions", [])
            if pending:
                break
            time.sleep(0.1)
        assert len(pending) == 1, pending
        request = pending[0]
        assert request["tool_name"] == "mcp.notes.add_note", request
        assert not CALLS.read_text(), "the server was called before the decision"
        print(decision, "->", request["tool_name"], request["arguments_json"],
              "|", request.get("policy_reason"))
        call("permission", decision, request["permission_id"])
        turn.wait(timeout=60)
        assert len(CALLS.read_text().splitlines()) == expected, CALLS.read_text()
    print("only the approved call reached the server:", CALLS.read_text().strip())
finally:
    call("server", "stop")
    endpoint.terminate()
