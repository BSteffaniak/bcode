"""A Chat Completions endpoint that records requests. Usage: endpoint.py PORT DIR [UPSTREAM]

Each request body goes to DIR/<number>.json. With UPSTREAM, the base URL of a local model, the
request is passed on. Without it a script answers: it does the steps in tasks.json for the task
whose prompt was sent. It calls a tool directly if the request has its definition; otherwise it
searches with the task's words and calls the tool only if the search returned it.
"""
import http.server
import json
import pathlib
import re
import sys
import threading
import urllib.request

PORT, DIRECTORY = int(sys.argv[1]), pathlib.Path(sys.argv[2])
UPSTREAM = sys.argv[3] if len(sys.argv) > 3 else None
TASKS = json.loads((pathlib.Path(__file__).parent / "tasks.json").read_text())
lock, count = threading.Lock(), 0


def wire(name):
    return re.sub(r"[^A-Za-z0-9_-]", "_", name)


def text(message):
    content = message.get("content") or ""
    return content if isinstance(content, str) else "".join(p.get("text", "") for p in content)


def next_call(request):
    """The next tool call of the script, or None at its end."""
    messages = request["messages"]
    tools = {tool["function"]["name"] for tool in request.get("tools", [])}
    user = max((i for i, m in enumerate(messages) if m["role"] == "user"), default=-1)
    task = next((t for t in TASKS if t["prompt"] in text(messages[user])), None)
    if task is None or not tools:
        return None
    results = [text(m) for m in messages[user:] if m["role"] == "tool"]
    if wire(task["tool"]) in tools:
        return (wire(task["tool"]), task["arguments"]) if not results else None
    if not results:
        return ("tool_find", {"query": task["query"]}) if "tool_find" in tools else None
    if len(results) == 1 and f'"name":"{task["tool"]}"' in results[0]:
        return "tool_call", {"name": task["tool"], "arguments": task["arguments"]}
    return None


def scripted(request, number):
    call = next_call(request)
    if call is None:
        delta, finish = {"role": "assistant", "content": "Finished."}, "stop"
    else:
        function = {"name": call[0], "arguments": json.dumps(call[1])}
        delta = {"role": "assistant", "tool_calls": [
            {"index": 0, "id": f"call_{number}", "type": "function", "function": function}]}
        finish = "tool_calls"
    usage = {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    chunks = [{"id": "1", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]},
              {"id": "1", "choices": [], "usage": usage}]
    return "".join(f"data: {json.dumps(c)}\n\n" for c in chunks).encode() + b"data: [DONE]\n\n"


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *arguments):
        pass

    def reply(self, body, kind):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        models = {"object": "list", "data": [{"id": "local", "object": "model"}]}
        self.reply(json.dumps(models).encode(), "application/json")

    def do_POST(self):
        global count
        body = self.rfile.read(int(self.headers["Content-Length"]))
        with lock:
            count += 1
            number = count
        (DIRECTORY / f"{number:03}.json").write_bytes(body)
        if UPSTREAM is None:
            self.reply(scripted(json.loads(body), number), "text/event-stream")
            return
        request = json.loads(body)
        request.update(temperature=0, chat_template_kwargs={"enable_thinking": False})
        upstream = urllib.request.Request(UPSTREAM + "/chat/completions", json.dumps(request).encode(),
                                          {"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(upstream, timeout=1800) as response:
                answer = response.read()
        except urllib.error.HTTPError as error:
            answer = error.read()
            (DIRECTORY / f"{number:03}.error").write_bytes(answer)
        (DIRECTORY / f"{number:03}.answer").write_bytes(answer)
        self.reply(answer, "text/event-stream")


http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
