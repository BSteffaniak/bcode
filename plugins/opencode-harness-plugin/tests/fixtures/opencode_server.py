"""A stand-in for `opencode` that speaks the part of its public HTTP API the adapter uses.

The model is the prompt itself: each line is one step, such as `say hello`. Conversations are kept
in the data directory, so that a second process finds them, as OpenCode's own database does.
Files in the data directory change its behaviour; `requests.jsonl` there records what it was asked.
"""
import base64
import json
import os
import re
import sys
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DATA = os.path.join(os.environ["XDG_DATA_HOME"], "opencode")
os.makedirs(DATA, exist_ok=True)
LOCK = threading.RLock()
CHANGED = threading.Condition(LOCK)
BUILTIN = [{"action": "*", "resource": "*", "effect": "allow"}]
MODELS = [
    {"id": "small", "providerID": "fake", "name": "Small", "variants": [], "enabled": True},
    {"id": "big", "providerID": "fake", "name": "Big", "variants": [{"id": "high"}], "enabled": True},
    {"id": "off", "providerID": "fake", "name": "Off", "variants": [], "enabled": False},
]


def data_path(name):
    return os.path.join(DATA, name)


def setting(name):
    try:
        with open(data_path(name)) as file:
            return file.read().strip()
    except FileNotFoundError:
        return None


def once(name):
    """Whether the file `name` was there; it is removed."""
    try:
        os.remove(data_path(name))
        return True
    except FileNotFoundError:
        return False


VERSION = setting("VERSION") or "2.6.7"
CONFIG = json.loads(os.environ.get("OPENCODE_CONFIG_CONTENT", "{}"))
# A server that may use no model provider.
MODELLESS = any(policy["action"] == "provider.use" for policy in CONFIG.get("policies", []))


class Interrupted(Exception):
    pass


class Failed(Exception):
    pass


class World:
    def __init__(self):
        self.streams = []
        self.count = int(time.time() * 1000)
        self.asked = {}
        self.stopping = set()
        self.later = {}
        self.running = set()
        self.agent_looks = 0
        self.model_looks = 0
        self.mcp = None
        self.sessions = {}
        self.stored = None
        self.load()

    def new_id(self, prefix):
        with LOCK:
            self.count += 1
            return f"{prefix}{self.count}"

    def load(self):
        """Read what another process stored."""
        stored = setting("sessions.json")
        if stored and stored != self.stored:
            self.stored = stored
            self.sessions = json.loads(stored)
            # That process may have counted ahead of the clock.
            times = [time for known in self.sessions.values() for time in known.get("time", {}).values()]
            self.count = max([self.count, *times])

    def save(self):
        self.stored = json.dumps(self.sessions)
        with open(data_path("sessions.new"), "w") as file:
            file.write(self.stored)
        os.replace(data_path("sessions.new"), data_path("sessions.json"))

    def now(self):
        """A time that no other one is equal to."""
        with LOCK:
            # Another process may have counted further.
            self.count = max(self.count + 1, int(time.time() * 1000))
            return self.count

    def stamp(self, session, key):
        """Note when `session` became `busy` or `idle`."""
        with LOCK:
            self.sessions[session].setdefault("time", {})[key] = self.now()
            self.save()

    def emit(self, kind, session=None, **data):
        if session:
            data["sessionID"] = session
        event = {"id": self.new_id("evt_"), "created": 0, "type": kind, "data": data}
        with LOCK:
            for stream in self.streams:
                stream.append(event)
            CHANGED.notify_all()


WORLD = World()


def wait_for(session, ready):
    """Wait for `ready()`, or raise if the turn is interrupted."""
    with LOCK:
        while True:
            if session in WORLD.stopping:
                raise Interrupted()
            found = ready()
            if found is not None:
                return found
            CHANGED.wait(5)


def call_mcp(method, params, authorization=True):
    config = WORLD.mcp
    headers = {
        "content-type": "application/json",
        "accept": "application/json, text/event-stream",
        "mcp-protocol-version": "2025-06-18",
    }
    if authorization:
        headers.update(config["headers"])
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    request = urllib.request.Request(config["url"], data=body, headers=headers)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request) as response:
        text = response.read().decode()
    if text.startswith("{"):
        return json.loads(text)
    return json.loads(re.findall(r"^data: ?(\{.*)$", text, re.M)[-1])


class Turn:
    """One execution of a session."""

    # A message that came too late for this execution waits for the next one.
    late = False

    def __init__(self, session):
        self.session = session
        self.message = WORLD.new_id("msg_assistant")
        self.ordinal = 0

    def emit(self, kind, **data):
        WORLD.emit(kind, self.session, assistantMessageID=self.message, **data)

    def write(self, stream, text, end=True):
        for start in range(0, len(text), 4):
            self.emit(f"session.{stream}.delta", ordinal=self.ordinal, delta=text[start : start + 4])
        if end:
            self.emit(f"session.{stream}.ended", ordinal=self.ordinal, text=text)
            self.ordinal += 1

    def tool(self, name, arguments, run):
        call = WORLD.new_id("call_")
        self.emit("session.tool.input.started", id=call, name=name)
        self.emit("session.tool.called", id=call, input=arguments, executed=False)
        try:
            text = run(call)
        except Interrupted:
            error = {"type": "aborted", "message": "Tool execution interrupted"}
            self.emit("session.tool.failed", id=call, error=error)
            raise
        except Failed as failure:
            error = {"type": "tool.execution", "message": str(failure)}
            self.emit("session.tool.failed", id=call, error=error)
            return
        self.emit("session.tool.success", id=call, content=[{"type": "text", "text": text}])

    def permission(self, action, resource, call):
        request = WORLD.new_id("per_")
        with LOCK:
            WORLD.asked[request] = None
        source = {"type": "tool", "messageID": self.message, "id": call}
        fields = {"action": action, "resources": [resource], "save": ["*"], "source": source}
        WORLD.emit("permission.asked", self.session, id=request, **fields)
        try:
            answer = wait_for(self.session, lambda: WORLD.asked[request])
        finally:
            with LOCK:
                del WORLD.asked[request]
        if answer["decision"] == "reject":
            raise Failed(answer.get("message", "The user rejected permission"))
        return f"ran {resource}"

    def question(self, fields):
        form = WORLD.new_id("frm_")
        with LOCK:
            WORLD.asked[form] = None
        WORLD.emit("form.created", form={"id": form, "sessionID": self.session, "fields": fields})
        try:
            answer = wait_for(self.session, lambda: WORLD.asked[form])
        except Interrupted:
            WORLD.emit("form.cancelled", self.session, id=form)
            raise
        finally:
            with LOCK:
                del WORLD.asked[form]
        if answer == "cancelled":
            raise Failed("The user dismissed the question")
        return json.dumps(answer, sort_keys=True)

    def mcp(self, name, arguments):
        result = {}

        def call():
            result.update(call_mcp("tools/call", {"name": name, "arguments": arguments}))
            with LOCK:
                CHANGED.notify_all()

        threading.Thread(target=call, daemon=True).start()
        answer = wait_for(self.session, lambda: result or None)
        if "error" in answer:
            raise Failed(answer["error"]["message"])
        text = answer["result"]["content"][0]["text"]
        if answer["result"].get("isError"):
            raise Failed(text)
        return text

    def subagent(self, script, background=False):
        child = WORLD.new_id("ses_child")
        with LOCK:
            parent = WORLD.sessions[self.session]
            WORLD.sessions[child] = {
                "id": child, "parentID": self.session, "agent": "explore", "title": "Look",
                "location": parent["location"], "inbox": [], "messages": [], "instructions": {},
            }
            WORLD.running.add(child)
        WORLD.emit("session.created", child, parentID=self.session, title="Look", agent="explore")
        if background:
            # Its end starts a turn of the parent.
            report = lambda: start(self.session, ["hold"])
            threading.Thread(target=run, args=(child, [script], report), daemon=True).start()
        else:
            run(child, [script])
        return child

    def step(self, line):
        with LOCK:
            if self.session in WORLD.stopping:
                raise Interrupted()
        verb, _, rest = line.partition(" ")
        if verb == "say":
            self.write("text", rest)
        elif verb == "think":
            self.write("reasoning", rest)
        elif verb == "write":
            # Text that is still being written.
            self.write("text", rest, end=False)
        elif verb == "ask":
            action, resource = rest.split(" ", 1)
            arguments = {"command": resource} if action == "shell" else {"path": resource}
            self.tool(action, arguments, lambda call: self.permission(action, resource, call))
        elif verb == "form":
            fields = json.loads(rest)
            self.tool("question", {}, lambda call: self.question(fields))
        elif verb == "mcp":
            name, arguments = rest.split(" ", 1)
            arguments = json.loads(arguments)
            self.tool(f"bcode-tools_{name}", arguments, lambda call: self.mcp(name, arguments))
        elif verb == "subagent":
            self.tool("subagent", {"agent": "explore"}, lambda call: self.subagent(rest))
        elif verb == "background":
            self.tool("subagent", {}, lambda call: self.subagent(rest, background=True))
        elif verb == "later":
            # Something that OpenCode does on its own once this turn is over.
            WORLD.later[self.session] = rest
        elif verb == "hold":
            wait_for(self.session, lambda: None)
        elif verb == "await-steer":
            wait_for(self.session, lambda: waiting(self.session, "steer") or None)
        elif verb == "end-before-steer":
            wait_for(self.session, lambda: waiting(self.session, "steer") or None)
            self.late = True
        elif verb == "fail":
            raise Failed(rest)
        elif verb == "die":
            # What was written before must be sent first.
            time.sleep(0.2)
            os._exit(9)
        elif verb == "end-events":
            with LOCK:
                WORLD.streams.clear()
                CHANGED.notify_all()


def waiting(session, delivery):
    return [item for item in WORLD.sessions[session]["inbox"] if item["delivery"] == delivery]


def deliver(session, items):
    with LOCK:
        known = WORLD.sessions[session]
        for item in items:
            known["inbox"].remove(item)
            known["messages"].append({**item, "time": {"created": WORLD.now()}})
        WORLD.save()
    for item in items:
        WORLD.emit("session.inbox.delivered", session, inboxID=item["id"])
    return [line for item in items for line in item["text"].splitlines()]


def run(session, lines, report=lambda: None):
    """Execute until nothing is left to do."""
    WORLD.stamp(session, "busy")
    WORLD.emit("session.execution.started", session)
    if setting("SLOW_START") is not None:
        time.sleep(0.3)
    turn = Turn(session)
    tokens = {"input": 7, "output": 3, "reasoning": 2, "cache": {"read": 5, "write": 1}}
    try:
        if MODELLESS:
            raise Failed("provider.no-route")
        while True:
            with LOCK:
                if turn.late:
                    WORLD.running.discard(session)
                    break
                items = waiting(session, "steer") or (
                    waiting(session, "queue")[:1] if not lines else []
                )
                if not items and not lines:
                    WORLD.running.discard(session)
                    break
            lines = deliver(session, items) + lines
            model = WORLD.sessions[session].get("model") or {"providerID": "fake", "id": "small"}
            turn.emit("session.step.started", model=model)
            while lines and not turn.late and not waiting(session, "steer"):
                turn.step(lines.pop(0))
            turn.emit("session.step.ended", finish="stop", tokens=tokens, cost=0.25)
        WORLD.stamp(session, "idle")
        WORLD.emit("session.execution.succeeded", session)
        if turn.late:
            start(session)
        if session in WORLD.later:
            start(session, [WORLD.later.pop(session)])
    except Interrupted:
        with LOCK:
            WORLD.stopping.discard(session)
            WORLD.running.discard(session)
        error = {"type": "aborted", "message": "Step interrupted"}
        turn.emit("session.step.failed", error=error)
        WORLD.stamp(session, "idle")
        WORLD.emit("session.execution.interrupted", session, reason="user")
    except Failed as failure:
        with LOCK:
            WORLD.running.discard(session)
        error = {"type": str(failure), "message": "native text with sk-secret"}
        WORLD.stamp(session, "idle")
        WORLD.emit("session.execution.failed", session, error=error)
    report()


def start(session, lines=()):
    with LOCK:
        if session in WORLD.running:
            CHANGED.notify_all()
            return
        WORLD.running.add(session)
    threading.Thread(target=run, args=(session, list(lines)), daemon=True).start()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, value=None, status=200):
        body = b"" if value is None else json.dumps(value).encode()
        self.send_response(204 if value is None else status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def events(self):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("connection", "close")
        self.end_headers()
        self.close_connection = True
        stream = [{"id": "evt_0", "type": "server.connected", "data": {}}]
        with LOCK:
            WORLD.streams.append(stream)
        while True:
            with LOCK:
                while not stream:
                    if not any(known is stream for known in WORLD.streams):
                        return
                    CHANGED.wait(5)
                events, stream[:] = stream[:], []
            for event in events:
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.flush()

    def handle_request(self):
        length = int(self.headers.get("content-length") or 0)
        body = json.loads(self.rfile.read(length)) if length else None
        url = urllib.parse.urlsplit(self.path)
        path = url.path
        query = dict(urllib.parse.parse_qsl(url.query))
        method = self.command
        expected = b"opencode:" + os.environ["OPENCODE_PASSWORD"].encode()
        if self.headers.get("authorization") != "Basic " + base64.b64encode(expected).decode():
            return self.answer({"_tag": "UnauthorizedError"}, 401)
        with LOCK, open(data_path("requests.jsonl"), "a") as file:
            file.write(json.dumps([method, path, body]) + "\n")
        if path == "/api/event":
            return self.events()
        if path.startswith("/api/session/") or path.startswith("/api/experimental/session/"):
            return self.session_request(method, path, body, query)
        if (method, path) == ("POST", "/api/session"):
            with LOCK:
                known = WORLD.sessions.setdefault(
                    body["id"], {**body, "inbox": [], "messages": [], "instructions": {}}
                )
                WORLD.save()
            return self.answer({"data": known})
        if (method, path) == ("PUT", "/api/experimental/mcp/bcode-tools"):
            WORLD.mcp = body["config"]
            tools = call_mcp("tools/list", {})
            with open(data_path("tools.json"), "w") as file:
                json.dump(tools, file)
            return self.answer()
        if path == setting("HANG"):
            time.sleep(60)
        if (method, path) == ("GET", "/api/session"):
            with LOCK:
                children = [
                    known for known in WORLD.sessions.values() if known.get("parentID") == query["parentID"]
                ]
            return self.answer({"data": children})
        return self.answer(*self.look(path))

    def look(self, path):
        if path == "/api/info":
            return ({"version": setting("SERVER_VERSION") or VERSION},)
        if path == "/api/config":
            info = {"default_agent": setting("DEFAULT_AGENT") or "build"}
            info["policies"] = json.loads(setting("POLICIES") or "[]")
            return ([{"type": "document", "info": info}, {"type": "document", "info": CONFIG}],)
        if path == "/api/agent":
            # The first look comes before the configuration is read.
            WORLD.agent_looks += 1
            rules = BUILTIN + (CONFIG["permissions"] if WORLD.agent_looks > 1 else [])
            plan = rules + [{"action": "edit", "resource": "*", "effect": "deny"}]
            careful = rules + [{"action": "edit", "resource": "*.lock", "effect": "ask"}]
            agents = [("build", "primary", rules), ("plan", "primary", plan), ("explore", "subagent", careful)]
            return (
                {"data": [{"id": i, "mode": m, "permissions": p} for i, m, p in agents]},
            )
        if path == "/api/model":
            # Models of the user's configuration come a moment after the others.
            WORLD.model_looks += 1
            models = MODELS if WORLD.model_looks > 2 else MODELS[:1]
            if MODELLESS and setting("ENABLED_PROVIDERS") is None:
                # A model that is listed but not enabled is none.
                models = MODELS[2:]
            return ({"data": [] if setting("NO_MODELS") is not None else models},)
        if path == "/api/plugin":
            active = CONFIG["plugins"] and setting("NO_PLUGINS") is None
            state = {"status": "active" if active else "failed"}
            return ({"data": [{"id": "bcode-shell-asks", "state": state}]},)
        if path == "/api/integration":
            return ({"data": [{"id": "fake", "connections": []}]},)
        if path == "/api/experimental/job":
            return ({"data": json.loads(setting("JOBS") or "[]")},)
        if path == "/api/mcp":
            state = {"name": "bcode-tools", "status": {"status": "connected"}}
            return ({"data": [state] if WORLD.mcp else []},)
        return ({"_tag": "NotFound"}, 404)

    def session_request(self, method, path, body, query):
        parts = path.removeprefix("/api/").removeprefix("experimental/").split("/")[1:]
        session, rest = parts[0], parts[1:]
        with LOCK:
            WORLD.load()
        known = WORLD.sessions.get(session)
        if known is None:
            return self.answer({"_tag": "SessionNotFoundError"}, 404)
        with LOCK:
            answer = self.session_change(method, session, known, rest, body, query)
            WORLD.save()
            CHANGED.notify_all()
        if answer == "hang up":
            self.close_connection = True
            return None
        return self.answer(*answer)

    def session_change(self, method, session, known, rest, body, query):
        match (method, *rest):
            case ("GET",):
                return ({"data": known},)
            case ("PATCH",):
                known.update(body)
                return ({"data": known},)
            case ("POST", "agent" | "model" as key):
                known[key] = body[key]
                return ()
            case (_, "instructions", "entries", key):
                if method == "PUT":
                    known["instructions"][key] = body["value"]
                elif known["instructions"].pop(key, None) is None:
                    return ({"_tag": "NotFound"}, 404)
                return ()
            case ("GET", "inbox"):
                return ({"data": known["inbox"]},)
            case ("DELETE", "inbox", item):
                known["inbox"] = [other for other in known["inbox"] if other["id"] != item]
                return ()
            case ("GET", "message"):
                messages = [other for other in known["messages"] if other["type"] == query["type"]]
                return ({"data": messages[::-1]},)
            case ("POST", "synthetic"):
                message = {"id": WORLD.new_id("msg_"), "type": "synthetic", "time": {"created": WORLD.now()}}
                known["messages"].append({**body, **message})
                start(session)
                return ({"data": {}},)
            case ("GET", "message", message):
                if any(other["id"] == message for other in known["messages"]):
                    return ({"data": {"id": message}},)
                return ({"_tag": "MessageNotFoundError"}, 404)
            case ("POST", "prompt"):
                return self.prompt(session, known, body)
            case ("POST", "interrupt"):
                running = session in WORLD.running and session not in WORLD.stopping
                if running:
                    WORLD.stopping.add(session)
                return ({"interrupted": running},)
            case ("POST", "permission", request, "reply"):
                if request not in WORLD.asked or body["decision"] not in ("once", "always", "reject"):
                    return ({"_tag": "PermissionNotFoundError"}, 404)
                WORLD.asked[request] = body
                WORLD.emit("permission.replied", session, requestID=request)
                return "hang up" if once("LOSE_REPLY") else ()
            case ("POST", "form", form, "reply"):
                WORLD.asked[form] = body["answer"]
                WORLD.emit("form.replied", session, id=form)
                return ()
            case ("DELETE", "form", form):
                WORLD.asked[form] = "cancelled"
                WORLD.emit("form.cancelled", session, id=form)
                return ()
        return ({"_tag": "NotFound"}, 404)

    def prompt(self, session, known, body):
        if once("REFUSE_PROMPT"):
            return ({"_tag": "InvalidRequestError"}, 400)
        if once("DROP_PROMPT"):
            return "hang up"
        item = {**body, "type": "user"}
        if all(other["id"] != body["id"] for other in known["inbox"] + known["messages"]):
            known["inbox"].append(item)
            if not once("NEVER_START"):
                start(session)
        return "hang up" if once("LOSE_PROMPT_ANSWER") else ({"data": item},)

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = handle_request


def main():
    if sys.argv[1:] == ["--version"]:
        print(f"opencode v{VERSION}")
        return
    assert sys.argv[1:] == ["serve", "--stdio", "--hostname", "127.0.0.1", "--port", "0"], sys.argv
    if not MODELLESS:
        with open(data_path("environment.json"), "w") as file:
            json.dump(dict(os.environ), file)
        with open(data_path("server.pid"), "w") as file:
            file.write(str(os.getpid()))
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    if setting("SILENT") is not None:
        time.sleep(60)
    print(json.dumps({"url": f"http://127.0.0.1:{server.server_port}"}), flush=True)
    while sys.stdin.read(4096):
        pass
    os._exit(0)


main()
