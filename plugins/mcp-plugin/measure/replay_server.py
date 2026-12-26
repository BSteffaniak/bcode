"""An MCP server with the tool definitions of a JSON file. Usage: replay_server.py TOOLS LOG

Its tools do nothing: each valid call is appended to LOG and gets the same short answer. So the
definitions of a real server can be measured without its account or its effects. A call without a
required argument, or with a value that is not in an enum, gets an error, as a real server gives.
"""
import json
import sys

TOOLS, LOG = json.load(open(sys.argv[1], encoding="utf-8")), sys.argv[2]


def problem(call):
    schema = next(tool for tool in TOOLS if tool["name"] == call["name"])["inputSchema"]
    for name in schema.get("required", []):
        if name not in call["arguments"]:
            return f"missing required argument: {name}"
    for name, value in call["arguments"].items():
        allowed = schema.get("properties", {}).get(name, {}).get("enum")
        if allowed and value not in allowed:
            return f"{name} must be one of {allowed}"
    return None


def answer(message):
    method = message["method"]
    if method == "server/discover":
        return {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "tools/call":
        call = message["params"]
        if error := problem(call):
            return {"content": [{"type": "text", "text": error}], "isError": True}
        with open(LOG, "a", encoding="utf-8") as log:
            log.write(json.dumps({"name": call["name"], "arguments": call["arguments"]}) + "\n")
        return {"content": [{"type": "text", "text": "Done."}]}
    return None


for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    result = answer(message)
    body = {"result": result} if result else {"error": {"code": -32601, "message": "unknown"}}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], **body}), flush=True)
