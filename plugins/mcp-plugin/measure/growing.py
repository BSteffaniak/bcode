"""What growing the `tools` array would cost. Usage: growing.py RUN_OF_AN_ON_DEMAND_SCENARIO

Rewrites the recorded requests as if each found definition were added to `tools` and the search
answered with names only, then counts them like measure.py.
"""
import json
import pathlib
import sys

from measure import analyse_requests


def rewrite(request, known):
    messages = json.loads(json.dumps(request["messages"]))
    for message in messages:
        if message["role"] != "tool" or '"input_schema"' not in str(message["content"]):
            continue
        text = message["content"]
        text = text if isinstance(text, str) else "".join(part.get("text", "") for part in text)
        found = [json.loads(line) for line in text.splitlines()[1:]]
        for tool in found:
            known.setdefault(tool["name"], {"type": "function", "function": {
                "name": tool["name"], "description": tool.get("description", ""),
                "parameters": tool.get("input_schema", {})}})
        message["content"] = "Loaded: " + ", ".join(tool["name"] for tool in found)
    base = [tool for tool in request["tools"] if tool["function"]["name"] != "tool_call"]
    return {"tools": base + list(known.values()), "messages": messages}


known = {}
paths = sorted((pathlib.Path(sys.argv[1]) / "requests").glob("*.json"))
requests = [json.loads(path.read_bytes()) for path in paths]
print(json.dumps(analyse_requests([rewrite(r, known) for r in requests if r.get("tools")])))
