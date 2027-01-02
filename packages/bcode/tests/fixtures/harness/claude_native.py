#!/usr/bin/python3
"""Managed Claude subprocess double. No provider, network, or real native auth.

Scenario and effect oracle live in the explicit CLAUDE_CONFIG_DIR. Fixed-label
files are test oracles only. Never persist incoming frames or callback material.
"""
import json
import os
from pathlib import Path
import select
import sys
import time
import uuid

VERSION = "2.1.308 (Claude Code)"
LIMIT = 65536


def emit(value):
    data = json.dumps(value, separators=(",", ":"))
    if len(data.encode()) > LIMIT:
        raise ValueError()
    print(data, flush=True)


def receive(timeout_seconds=15):
    data = bytearray()
    deadline = time.monotonic() + timeout_seconds
    while len(data) <= LIMIT:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([sys.stdin], [], [], left)[0]:
            raise ValueError()
        byte = os.read(0, 1)
        if not byte:
            raise EOFError()
        if byte == b"\n":
            return json.loads(data)
        data.extend(byte)
    raise ValueError()


def effect(root, label):
    try:
        with open(root / (label + ".effect"), "x", encoding="utf-8") as file:
            file.write("observed\n")
            file.flush()
            os.fsync(file.fileno())
    except FileExistsError:
        (root / (label + ".duplicate")).touch()
        raise ValueError()


def session_effect(root, session, label):
    """An effect that each session may have once."""
    try:
        (root / (label + "." + str(session))).touch(exist_ok=False)
    except FileExistsError:
        effect(root, label)
    (root / (label + ".effect")).write_text("observed\n", encoding="utf-8")


def kept_sign_in():
    """The end of the name of the credential that Bcode gave for this process, or nothing when it
    signs in by itself. Credentials are made up, and no other process is told them."""
    path = next((after for flag, after in zip(sys.argv, sys.argv[1:]) if flag == "--settings"), None)
    if path is None:
        return None
    if os.stat(path).st_mode & 0o077:
        raise ValueError()
    variables = json.loads(Path(path).read_text(encoding="utf-8"))["env"]
    given = [variables.get(name) for name in ("ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN")]
    [credential] = [value for value in given if value]
    if any(credential in arg for arg in sys.argv):
        raise ValueError()
    return credential.rsplit("-", 1)[1]


def without_agent_block(frame):
    # Bcode may announce its agent at the start of a message; the fixture reads past it.
    message = frame.get("message", {})
    content = message.get("content")
    if isinstance(content, str) and content.startswith("<bcode-agent name=\""):
        end = content.find("</bcode-agent>")
        if end >= 0:
            message["content"] = content[end + len("</bcode-agent>"):].lstrip("\n")
    return frame


def mark(root, label):
    # Fixed-label timing only: no frames, credentials or account data.
    (root / (label + ".monotonic_ns")).write_text(str(time.monotonic_ns()), encoding="ascii")


def wait_for(root, label, seconds=60):
    # Bounded test-controlled pause; never consults native state or credentials.
    deadline = time.monotonic() + seconds
    while not (root / label).exists():
        if time.monotonic() >= deadline:
            (root / (label + ".wait-expired")).touch()
            raise ValueError()
        time.sleep(0.01)


def stream_event(session, event):
    emit({"type":"stream_event", "session_id":session, "uuid":str(uuid.uuid4()),
          "parent_tool_use_id":None, "event":event})


def noisy_turn(session, content):
    """Frames a current native CLI sends that older adapters treated as fatal, a background
    task that starts and finishes, and a burst of streaming deltas.

    Enabled only by the explicit `noisy` oracle."""
    emit({"type":"tool_progress", "tool_use_id":"fixture-progress", "tool_name":"Bash",
          "elapsed_time_seconds":21, "session_id":session})
    emit({"type":"keep_alive"})
    emit({"type":"future_frame_kind", "session_id":session})
    emit({"type":"system", "subtype":"task_started", "task_id":"fixture-task-" + content,
          "task_type":"local_bash", "description":"Type-check the crate", "session_id":session})
    message_id = "msg_noisy_" + content
    stream_event(session, {"type":"message_start", "message":{"id":message_id,
                 "type":"message", "role":"assistant", "content":[],
                 "model":"claude-fixture", "usage":{"input_tokens":1, "output_tokens":0}}})
    stream_event(session, {"type":"content_block_start", "index":0,
                 "content_block":{"type":"text", "text":""}})
    for _ in range(500):
        stream_event(session, {"type":"content_block_delta", "index":0,
                     "delta":{"type":"text_delta", "text":"."}})
    stream_event(session, {"type":"content_block_stop", "index":0})
    stream_event(session, {"type":"message_stop"})
    emit({"type":"system", "subtype":"task_notification", "task_id":"fixture-task-" + content,
          "status":"completed", "summary":"no errors", "session_id":session})


def wake_by_itself(root, session, content):
    """What the real CLI does when a background command ends after its turn: it starts a turn
    that no message asked for, so none of its frames names one.

    The order is that of `background_sleep_three_seconds` in the recorded native evidence."""
    task = "fixture-wake-" + content
    emit({"type":"system", "subtype":"task_updated", "task_id":task,
          "patch":{"status":"completed"}, "session_id":session})
    emit({"type":"system", "subtype":"task_notification", "task_id":task,
          "status":"completed", "summary":"done", "session_id":session})
    emit({"type":"system", "subtype":"background_tasks_changed", "tasks":[],
          "session_id":session})
    emit({"type":"system", "subtype":"session_state_changed",
          "session_id":session, "state":"running"})
    emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
          "message":{"role":"assistant",
                     "content":[{"type":"text","text":"woke after " + content}]}})
    if (root / "works-until-interrupted").exists():
        mark(root, "at-work-by-itself")
        while True:
            frame = receive(60)
            if answer_mcp_control(frame):
                continue
            if frame.get("request", {}).get("subtype") != "interrupt":
                raise ValueError()
            effect(root, "interrupt")
            emit({"type":"control_response", "response":{"subtype":"success",
                  "request_id":frame["request_id"], "response":{}}})
            # Like the real CLI: an interrupted turn has a result without text.
            emit({"type":"result", "subtype":"error_during_execution", "session_id":session,
                  "is_error":True, "uuid":str(uuid.uuid4()), "queued_turn_count":0})
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"idle"})
            return
    emit({"type":"result", "subtype":"success", "session_id":session, "is_error":False,
          "result":"woke after " + content, "uuid":str(uuid.uuid4()), "queued_turn_count":0})
    emit({"type":"system", "subtype":"session_state_changed",
          "session_id":session, "state":"idle"})
    effect(root, "woke-" + content)


def end_at_limit(session, submission_uuid, content, how):
    """A turn that a usage limit ends. `how` says what tells of it: a `limit` event, the turn's
    `result` before the message about the limit (`late`) or after it, the `idle` marker, the `exit`
    of the process, or nothing. With `task` a background command goes on."""
    if "limit" in how:
        info = {"status":"rejected", "rateLimitType":"five_hour", "isUsingOverage":False,
                "resetsAt":int(time.time()) + 7200}
        emit({"type":"rate_limit_event", "rate_limit_info":info,
              "session_id":session, "uuid":str(uuid.uuid4())})
    if "task" in how:
        emit({"type":"system", "subtype":"task_started", "task_id":"fixture-task-" + content,
              "task_type":"local_bash", "description":"Build", "session_id":session})
    text = "You've hit your session limit"
    reply = {"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
             "error":"rate_limit", "user_message_uuid":submission_uuid,
             "message":{"role":"assistant", "model":"<synthetic>",
                        "content":[{"type":"text","text":text}]}}
    result = {"type":"result", "subtype":"success", "session_id":session, "is_error":True,
              "api_error_status":429, "result":text, "uuid":str(uuid.uuid4()),
              "user_message_uuid":submission_uuid, "queued_turn_count":0}
    if "late" in how:
        emit(result)
    emit(reply)
    if "result" in how:
        emit(result)
    if "idle" in how:
        emit({"type":"system", "subtype":"session_state_changed",
              "session_id":session, "state":"idle"})
    if "exit" in how:
        raise SystemExit(90)


def end_without_credit(session, submission_uuid):
    """What Claude Code 2.1.358 sends when an API key has no credit left."""
    text = "Credit balance is too low"
    emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
          "error":"billing_error", "is_api_error_message":True, "api_error_status":400,
          "user_message_uuid":submission_uuid,
          "message":{"role":"assistant", "model":"<synthetic>",
                     "content":[{"type":"text","text":text}]}})
    emit({"type":"result", "subtype":"success", "session_id":session, "is_error":True,
          "api_error_status":400, "result":text, "uuid":str(uuid.uuid4()),
          "user_message_uuid":submission_uuid, "queued_turn_count":0})
    emit({"type":"system", "subtype":"session_state_changed",
          "session_id":session, "state":"idle"})


def work_on_by_itself(root, session, content):
    """A background command ends together with the turn that started it, so the session goes on
    with a turn of its own, which writes for a while. No marker tells that it runs: the host sees
    the state between the two turns."""
    emit({"type":"system", "subtype":"task_notification", "task_id":"fixture-task-" + content,
          "status":"completed", "summary":"done", "session_id":session})
    for step in range(40):
        emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
              "message":{"role":"assistant",
                         "content":[{"type":"text","text":"step " + str(step)}]}})
        time.sleep(0.1)
    while select.select([sys.stdin], [], [], 0)[0]:
        early = receive()
        if not answer_mcp_control(early):
            (root / "message-during-own-turn").write_text(json.dumps(early)[:4000])
            raise ValueError()
    emit({"type":"result", "subtype":"success", "session_id":session, "is_error":False,
          "result":"worked on after " + content, "uuid":str(uuid.uuid4()), "queued_turn_count":0})
    emit({"type":"system", "subtype":"session_state_changed",
          "session_id":session, "state":"idle"})
    effect(root, "worked-on-" + content)


def rich_turn(root, session, submission_uuid, content):
    """Partial-message streaming, thinking, one native tool and its result.

    Enabled only by the explicit `rich-output` oracle so ordinary scenarios keep
    their exact frame sequence. All text is fixture display content.
    """
    message_id = "msg_fixture_" + content
    if (root / "gate-stream").exists():
        # Lets a held observation be waiting before any native output for this turn exists.
        mark(root, "stream-gated")
        wait_for(root, "open-stream")
    stream_event(session, {"type":"message_start", "message":{"id":message_id,
                 "type":"message", "role":"assistant", "content":[],
                 "model":"claude-fixture", "usage":{"input_tokens":12, "output_tokens":0}}})
    stream_event(session, {"type":"content_block_start", "index":0,
                 "content_block":{"type":"thinking", "thinking":"", "signature":""}})
    stream_event(session, {"type":"content_block_delta", "index":0,
                 "delta":{"type":"thinking_delta", "thinking":"Considering " + content}})
    stream_event(session, {"type":"content_block_stop", "index":0})
    stream_event(session, {"type":"content_block_start", "index":1,
                 "content_block":{"type":"text", "text":""}})
    stream_event(session, {"type":"content_block_delta", "index":1,
                 "delta":{"type":"text_delta", "text":"Streaming "}})
    stream_event(session, {"type":"content_block_delta", "index":1,
                 "delta":{"type":"text_delta", "text":"reply " + content}})
    mark(root, "stream-deltas-emitted")
    if (root / "hold-stream").exists():
        # Lets a held observation return the live sidecar before durable text exists.
        wait_for(root, "release-stream")
    stream_event(session, {"type":"content_block_stop", "index":1})
    stream_event(session, {"type":"content_block_start", "index":2,
                 "content_block":{"type":"tool_use", "id":"toolu_fixture_" + content,
                                  "name":"Read", "input":{}}})
    stream_event(session, {"type":"content_block_delta", "index":2,
                 "delta":{"type":"input_json_delta",
                          "partial_json":"{\"file_path\":\"/fixture/notes.txt\"}"}})
    stream_event(session, {"type":"content_block_stop", "index":2})
    stream_event(session, {"type":"message_delta", "delta":{"stop_reason":"tool_use"},
                 "usage":{"output_tokens":34}})
    stream_event(session, {"type":"message_stop"})
    emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
          "user_message_uuid":submission_uuid,
          "message":{"id":message_id, "role":"assistant", "model":"claude-fixture",
                     "content":[
                         {"type":"thinking", "thinking":"Considering " + content,
                          "signature":"fixture-signature"},
                         {"type":"text", "text":"Streaming reply " + content},
                         {"type":"tool_use", "id":"toolu_fixture_" + content, "name":"Read",
                          "input":{"file_path":"/fixture/notes.txt"}}]}})
    if (root / ("approve-" + content)).exists():
        # Like the real CLI in default permission mode: the native tool waits for an
        # explicit host decision before it runs and produces a result.
        await_tool_approval(root, session, content)
    emit({"type":"user", "session_id":session, "uuid":str(uuid.uuid4()),
          "parent_tool_use_id":None,
          "message":{"role":"user", "content":[
              {"type":"tool_result", "tool_use_id":"toolu_fixture_" + content,
               "content":"fixture notes", "is_error":False}]}})


def answer_mcp_control(frame):
    """Reply to host MCP status/notification control requests; False if not one."""
    request = frame.get("request", {}) if frame.get("type") == "control_request" else {}
    if request.get("subtype") == "mcp_status":
        emit({"type":"control_response", "response":{"subtype":"success",
              "request_id":frame["request_id"], "response":{"mcpServers":[
                  {"name":"bcode-tools", "status":"connected"}]}}})
        return True
    if (request.get("subtype") == "mcp_message"
            and request.get("server_name") == "bcode-tools"
            and request.get("message", {}).get("method")
                == "notifications/tools/list_changed"):
        # Acknowledge notification receipt only, never invent catalog completion.
        emit({"type":"control_response", "response":{"subtype":"success",
              "request_id":frame["request_id"], "response":{}}})
        return True
    return False


class Interrupted(Exception):
    """The host interrupted the turn while a tool of Bcode ran."""


def ask_bcode_tools(method, params):
    """Ask the server of Bcode's tools like the real CLI."""
    request_id = "bcode-tool-" + str(uuid.uuid4())
    emit({"type":"control_request", "request_id":request_id,
          "request":{"subtype":"mcp_message", "server_name":"bcode-tools",
                     "message":{"jsonrpc":"2.0", "id":1, "method":method, "params":params}}})
    while True:
        frame = receive(240)
        if answer_mcp_control(frame):
            continue
        if frame.get("request", {}).get("subtype") == "interrupt":
            emit({"type":"control_response", "response":{"subtype":"success",
                  "request_id":frame["request_id"], "response":{}}})
            raise Interrupted()
        response = frame.get("response", {}) if frame.get("type") == "control_response" else {}
        if response.get("request_id") != request_id:
            raise ValueError()
        return response["response"]["mcp_response"]


def call_bcode_tool(root, name, arguments):
    """Call one of Bcode's tools: whether it failed, and what the agent reads."""
    answer = ask_bcode_tools("tools/call", {"name":name, "arguments":arguments})
    failed = "error" in answer or answer["result"]["isError"]
    text = answer["error"]["message"] if "error" in answer else answer["result"]["content"][0]["text"]
    with open(root / "tool-answers.jsonl", "a", encoding="utf-8") as log:
        log.write(json.dumps({"tool":name, "failed":failed, "text":text}) + "\n")
    return failed, text


def ordered_call(root, order):
    """The one tool call that a message of a test orders, and with `follow` the child's result."""
    failed, text = call_bcode_tool(root, order["tool"], order["arguments"])
    if failed or not order.get("follow"):
        return text
    child = json.loads(text)["session_id"]
    while True:
        failed, text = call_bcode_tool(root, "harness_result", {"session_id":child})
        if failed:
            return text
        summary = json.loads(text)
        if summary["activity"] in ("settled", "interrupted", "failed"):
            return summary["activity"] + ": " + str(summary["latest_result"])
        time.sleep(0.2)


def ordered_turn(root, session, submission_uuid, order):
    try:
        # The tools can be others than in the turn before.
        ask_bcode_tools("tools/list", {})
        reply = ordered_call(root, order)
    except Interrupted:
        reply = "interrupted here"
    emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
          "user_message_uuid":submission_uuid,
          "message":{"role":"assistant", "content":[{"type":"text", "text":reply}]}})
    emit({"type":"result", "subtype":"success", "session_id":session,
          "is_error":False, "result":reply, "uuid":str(uuid.uuid4()),
          "user_message_uuid":submission_uuid, "queued_turn_count":0})
    emit({"type":"system", "subtype":"session_state_changed",
          "session_id":session, "state":"idle"})
    with open(root / "replies.jsonl", "a", encoding="utf-8") as log:
        log.write(json.dumps({"order":order, "reply":reply}) + "\n")


def await_tool_approval(root, session, content):
    """Request native tool permission and require an explicit allow for this exact tool."""
    request_id = "native-permission-" + content
    emit({"type":"control_request", "request_id":request_id,
          "request":{"subtype":"can_use_tool", "tool_name":"Read",
                     "input":{"file_path":"/fixture/notes.txt"},
                     "tool_use_id":"toolu_fixture_" + content}})
    mark(root, "permission-requested")
    for _ in range(32):
        frame = receive(120)
        if answer_mcp_control(frame):
            continue
        response = frame.get("response", {}) if frame.get("type") == "control_response" else {}
        if response.get("request_id") != request_id or response.get("subtype") != "success":
            raise ValueError()
        decision = response.get("response", {})
        if (decision.get("behavior") != "allow"
                or decision.get("updatedInput") != {"file_path":"/fixture/notes.txt"}):
            (root / ("approve-" + content + ".denied")).touch()
            raise ValueError()
        effect(root, "approved-" + content)
        return
    raise ValueError()


def main():
    if sys.argv[1:] == ["--version"]:
        print(VERSION)
        return
    if sys.argv[-2:] == ["auth", "status"]:
        root = Path(os.environ["CLAUDE_CONFIG_DIR"])
        ready = not (root / "auth-login-required").exists()
        # As Claude Code 2.1.358, which looks at `--settings` before the environment.
        variables = dict(os.environ)
        if sys.argv[1] == "--settings":
            variables.update(json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))["env"])
        token = variables.get("CLAUDE_CODE_OAUTH_TOKEN")
        emit({"loggedIn":ready,
              "authMethod":("oauth_token" if token else "claude.ai") if ready else "none",
              "configDirectory":str(root),
              "diagnostic":"fixture-secret-DO-NOT-PERSIST"})
        raise SystemExit(0 if ready else 1)
    if sys.argv[1:] == ["auth", "login"]:
        root = Path(os.environ["CLAUDE_CONFIG_DIR"])
        if (root / "scenario").read_text(encoding="ascii").strip() != "terminal_auth":
            (root / "unexpected-auth-login").touch()
            raise SystemExit(86)
        if not sys.stdin.isatty() or not sys.stdout.isatty():
            raise ValueError()
        effect(root, "terminal-login")
        # Only the explicitly configured offline scenario simulates native login.
        # No browser, account, socket, credential store or provider is consulted.
        print("OFFLINE NATIVE TERMINAL fixture-secret-DO-NOT-PERSIST", flush=True)
        # Outlast the competitor's 40-second startup phase, but remain bounded
        # independently of the driver's 120-second total watchdog.
        deadline = time.monotonic() + 90
        while not (root / "terminal-login.release").exists():
            if time.monotonic() >= deadline:
                (root / "terminal-login.wait-expired").touch()
                raise ValueError()
            time.sleep(0.01)
        (root / "auth-login-required").unlink()
        (root / "terminal-login.finished").touch()
        return
    root = Path(os.environ["CLAUDE_CONFIG_DIR"])
    scenario = (root / "scenario").read_text(encoding="utf-8").strip()
    if scenario not in {"question", "approval", "lost_ack", "lost_before_confirmation", "sensitive_error", "cancel", "terminal_auth", "multi_turn"}:
        raise ValueError()
    # Count only actual stream processes; version/auth inspection is not creation.
    for sequence in range(32):
        try:
            with open(root / ("launch-" + str(sequence)), "x", encoding="utf-8") as marker:
                marker.write("observed\n")
            break
        except FileExistsError:
            continue
    else:
        raise ValueError()
    mark(root, "stream-started")
    # The library supplies a retained native UUID on new and resume paths, and none when it only
    # asks for the models.
    session = next((arg.split("=", 1)[1] for arg in sys.argv
                    if arg.startswith(("--session-id=", "--resume="))), None)
    frame = receive()
    if frame.get("request", {}).get("subtype") != "initialize":
        raise ValueError()
    mark(root, "initialize-received")
    if (root / "hold-resume").exists() and any(arg.startswith("--resume=") for arg in sys.argv):
        # The daemon has recorded the resume, and nobody has the agent yet.
        (root / "resume-held").touch()
        wait_for(root, "release-resume")
    # Real initialize negotiation does not confirm a native session identity.
    # A pre-turn identity waiter deadlocks here and must fail the application
    # acceptance deadline instead of receiving fabricated fixture confirmation.
    # Like the real CLI, initialize advertises the model keys mid-session switching accepts.
    emit({"type":"control_response", "response":{"subtype":"success",
          "request_id":frame["request_id"], "response":{"models":[
              {"value":"claude-fixture", "displayName":"Claude Fixture"}]}}})
    if (root / "asks-before-first-message").exists():
        emit({"type":"control_request", "request_id":"native-permission-early",
              "request":{"subtype":"can_use_tool", "tool_name":"Read",
                         "input":{"file_path":"/fixture/notes.txt"},
                         "tool_use_id":"toolu_fixture_early"}})
    mark(root, "initialize-replied")
    (root / "initialized.waiting").touch()
    idle_seconds = 15
    timeout_file = root / "application-idle-seconds"
    if timeout_file.exists():
        idle_seconds = int(timeout_file.read_text(encoding="ascii"))
        if not 15 <= idle_seconds <= 120:
            raise ValueError()
    submission_uuid = None
    submission_uuid_seen = None
    asking = None
    for _ in range(32):
        frame = without_agent_block(receive(idle_seconds))
        if frame.get("type") == "user" and scenario == "multi_turn":
            # Sequential foreground turns on one live process; each ends with its own
            # attributed result. Only the first turn confirms the native identity.
            content = frame.get("message", {}).get("content")
            if isinstance(content, str) and content.startswith("A usage limit stopped you"):
                content = "turn-after-limit"
            if not isinstance(content, str) or not content.startswith("turn-"):
                (root / "unexpected-user.rejected").touch()
                raise ValueError()
            submission_uuid = str(uuid.UUID(frame["uuid"]))
            order = None
            if content.startswith("turn-orders "):
                order = json.loads(content.removeprefix("turn-orders "))
            else:
                effect(root, content)
            if submission_uuid_seen is None:
                emit({"type":"system", "subtype":"init", "session_id":session})
                (root / "binding-confirmed.emitted").touch()
            submission_uuid_seen = submission_uuid
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"running"})
            if order is not None:
                ordered_turn(root, session, submission_uuid, order)
                continue
            crash = root / "crash-on"
            if crash.exists() and crash.read_text(encoding="utf-8").strip() == content:
                # The native process dies mid-turn; the host must resume the conversation.
                crash.unlink()
                raise SystemExit(90)
            if (root / "noisy").exists():
                noisy_turn(session, content)
            if (root / ("holds-" + content)).exists():
                wait_for(root, "end-" + content)
            sign_in = kept_sign_in()
            (root / (content + ".signed-in")).write_text(sign_in or "own", encoding="ascii")
            if sign_in and (root / ("no-credit-" + sign_in)).exists():
                end_without_credit(session, submission_uuid)
                continue
            limit = root / "usage-limit"
            if sign_in and not (root / ("limited-" + sign_in)).exists():
                limit = root / "no-limit"
            if limit.exists():
                # What Claude Code 2.1.358 sends when a plan limit ends the turn. The file holds
                # in how many seconds the limit resets.
                info = {"status":"rejected", "rateLimitType":"five_hour", "isUsingOverage":False,
                        "resetsAt":int(time.time()) + int(limit.read_text(encoding="ascii"))}
                emit({"type":"rate_limit_event", "rate_limit_info":info,
                      "session_id":session, "uuid":str(uuid.uuid4())})
                emit({"type":"result", "subtype":"success", "session_id":session,
                      "is_error":True, "terminal_reason":"api_error", "api_error_status":429,
                      "api_error":"usage_limit_reached",
                      "result":"You've hit your 5-hour limit", "uuid":str(uuid.uuid4()),
                      "user_message_uuid":submission_uuid, "queued_turn_count":0})
                emit({"type":"system", "subtype":"session_state_changed",
                      "session_id":session, "state":"idle"})
                if (root / ("asks-after-" + content)).exists():
                    # The next message is refused as long as this waits.
                    emit({"type":"control_request", "request_id":"native-permission-late",
                          "request":{"subtype":"can_use_tool", "tool_name":"Bash",
                                     "input":{"command":"fixture-build"},
                                     "tool_use_id":"toolu_fixture_late"}})
                    wait_for(root, "asks-no-longer", 240)
                    while select.select([sys.stdin], [], [], 0)[0]:
                        if not answer_mcp_control(receive()):
                            (root / "message-while-asking.rejected").touch()
                            raise ValueError()
                    emit({"type":"control_cancel_request",
                          "request_id":"native-permission-late"})
                continue
            ending = root / ("ends-" + content)
            if ending.exists():
                end_at_limit(session, submission_uuid, content,
                             ending.read_text(encoding="ascii").split())
                continue
            wakes = (root / "wakes-by-itself").exists()
            if wakes:
                emit({"type":"system", "subtype":"task_started",
                      "task_id":"fixture-wake-" + content, "task_type":"local_bash",
                      "description":"Build", "session_id":session})
            rich = (root / "rich-output").exists()
            if rich:
                rich_turn(root, session, submission_uuid, content)
            emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
                  "user_message_uuid":submission_uuid,
                  "message":{"role":"assistant",
                             "content":[{"type":"text","text":"reply " + content}]}})
            result = {"type":"result", "subtype":"success", "session_id":session,
                      "is_error":False, "result":"reply " + content, "uuid":str(uuid.uuid4()),
                      "user_message_uuid":submission_uuid, "queued_turn_count":0}
            if rich:
                result.update({"duration_ms":1500, "total_cost_usd":0.0012,
                               "usage":{"input_tokens":12, "output_tokens":34,
                                        "cache_read_input_tokens":5,
                                        "cache_creation_input_tokens":6}})
            works_on = root / "works-on-by-itself"
            if works_on.exists():
                works_on.unlink()
                wait_for(root, "end-turn")
                emit(result)
                work_on_by_itself(root, session, content)
                continue
            emit(result)
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"idle"})
            if wakes:
                wake_by_itself(root, session, content)
        elif (frame.get("type") == "user" and submission_uuid is not None
              and frame.get("message", {}).get("content") == "queued-follow-up"):
            # The follow-up a client sent while the answered turn was still running. The host
            # must hold it and deliver it exactly once, only after that turn ended.
            if not (root / "first-turn-finished").exists():
                (root / "follow-up-during-turn.rejected").touch()
                raise ValueError()
            follow_up = str(uuid.UUID(frame["uuid"]))
            effect(root, "queued-follow-up")
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"running"})
            emit({"type":"assistant", "session_id":session, "uuid":str(uuid.uuid4()),
                  "user_message_uuid":follow_up,
                  "message":{"role":"assistant","content":[{"type":"text","text":"follow-up reply"}]}})
            emit({"type":"result", "subtype":"success", "session_id":session,
                  "is_error":False, "result":"follow-up reply", "uuid":str(uuid.uuid4()),
                  "user_message_uuid":follow_up, "queued_turn_count":0})
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"idle"})
        elif frame.get("type") == "user":
            # Only the actual admitted first user input may trigger native init.
            if frame.get("message", {}).get("content") != "fixture-only":
                (root / "unexpected-user.rejected").touch()
                raise ValueError()
            submission_uuid = str(uuid.UUID(frame["uuid"]))
            mark(root, "first-user-received")
            effect(root, "submit")
            if scenario == "lost_before_confirmation":
                raise SystemExit(83)
            emit({"type":"system", "subtype":"init", "session_id":session})
            (root / "binding-confirmed.emitted").touch()
            if scenario == "lost_ack":
                raise SystemExit(81)
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"running"})
            emit({"type":"assistant", "session_id":session,
                  "uuid":"66666666-6666-4666-8666-666666666666",
                  "user_message_uuid":submission_uuid,
                  "message":{"role":"assistant", "content":[]}})
            if scenario == "sensitive_error":
                # Deliberately unsafe native diagnostic: host must sanitize.
                emit({"type":"result", "subtype":"error_during_execution",
                      "is_error":True, "session_id":session,
                      "uuid":"77777777-7777-4777-8777-777777777777",
                      "user_message_uuid":submission_uuid, "queued_turn_count":0,
                      "errors":["fixture-secret-DO-NOT-PERSIST"]})
                raise SystemExit(82)
            asking = {"approval":"native-approval-1", "question":"native-question-1"}.get(scenario)
            if scenario == "approval":
                # A native write the host's agent policy must decide without asking the user.
                emit({"type":"control_request", "request_id":"native-approval-1",
                      "request":{"subtype":"can_use_tool", "tool_name":"Write",
                      "input":{"file_path":"fixture.txt", "content":"fixture"},
                      "tool_use_id":"fixture-tool-2"}})
            if scenario == "question":
                emit({"type":"control_request", "request_id":"native-question-1",
                      "request":{"subtype":"can_use_tool", "tool_name":"AskUserQuestion",
                      "input":{"questions":[{"question":"Choose fixture mode",
                      "multiSelect":False,"options":[{"label":"safe"},{"label":"inspect"}]}]},
                      "tool_use_id":"fixture-tool-1"}})
        elif (frame.get("type") == "control_response"
              and frame.get("response", {}).get("request_id") == "native-approval-1"):
            behavior = frame["response"].get("response", {}).get("behavior")
            if behavior not in {"allow", "deny"}:
                raise ValueError()
            asking = None
            effect(root, "approval-" + behavior)
            if behavior == "deny":
                # What the agent was told about the denial.
                (root / "approval-deny.message").write_text(
                    str(frame["response"]["response"].get("message", "")), encoding="utf-8")
            emit({"type":"result", "subtype":"success", "session_id":session,
                  "is_error":False, "result":"approval " + behavior,
                  "uuid":str(uuid.uuid4()),
                  "user_message_uuid":submission_uuid, "queued_turn_count":0})
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"idle"})
        elif frame.get("type") == "control_response":
            response = frame.get("response", {})
            if response.get("request_id") != "native-question-1":
                raise ValueError()
            asking = None
            effect(root, "respond")
            emit({"type":"assistant", "session_id":session, "turn_id":"fixture-turn-1",
                  "message":{"role":"assistant","content":[{"type":"text","text":"fixture complete"}]}})
            if (root / "hold-after-answer").exists():
                # Application cancellation targets an active continuation, not
                # a turn already authoritatively settled by result+idle.
                mark(root, "answer-continuation-running")
                emit({"type":"system", "subtype":"session_state_changed",
                      "session_id":session, "state":"running"})
                continue
            finish_after = root / "finish-after-answer-seconds"
            if finish_after.exists():
                # Keep the answered turn running long enough for a client to send more input.
                emit({"type":"system", "subtype":"session_state_changed",
                      "session_id":session, "state":"running"})
                time.sleep(int(finish_after.read_text(encoding="ascii")))
                (root / "first-turn-finished").touch()
            emit({"type":"result", "subtype":"success", "session_id":session,
                  "is_error":False, "result":"fixture complete",
                  "uuid":"88888888-8888-4888-8888-888888888888",
                  "user_message_uuid":submission_uuid, "queued_turn_count":0})
            emit({"type":"system", "subtype":"session_state_changed",
                  "session_id":session, "state":"idle"})
        elif answer_mcp_control(frame):
            pass
        elif (frame.get("type") == "control_request"
              and frame.get("request", {}).get("subtype") in {"set_model", "set_permission_mode"}):
            # Mid-session configuration: acknowledge and record a bounded fixed-label oracle.
            request = frame["request"]
            value = request.get("model") if request["subtype"] == "set_model" else request.get("mode")
            if not isinstance(value, str) or not value or len(value) > 64 or not value.replace("-", "").replace("_", "").replace(".", "").isalnum():
                raise ValueError()
            if request["subtype"] == "set_model" and value != "claude-fixture":
                # Like the real CLI: it takes the full IDs of models that it does not list, and
                # says so by naming the model. Asking for the models has no session to change.
                # It asks its API, so the answer can also be that it could not find out.
                once = {"claude-busy-1":"rate_limit", "claude-slow-1":"check_unreachable"}
                failed = root / (value + ".failed")
                if value in once and not failed.exists():
                    failed.touch()
                    emit({"type":"control_response", "response":
                          {"subtype":"error", "request_id":frame["request_id"],
                           "error":"fixture could not check", "error_code":once[value]}})
                    continue
                taken = value == "claude-fixture-9" or value in once
                if taken and session is not None:
                    effect(root, "set-model-" + value)
                emit({"type":"control_response", "response":
                      {"subtype":"success", "request_id":frame["request_id"],
                       "response":{"model":value}} if taken else
                      {"subtype":"error", "request_id":frame["request_id"],
                       "error":"Model '" + value + "' not found", "error_code":"not_found"}})
                continue
            session_effect(root, session, request["subtype"].replace("_", "-") + "-" + value)
            emit({"type":"control_response", "response":{"subtype":"success",
                  "request_id":frame["request_id"], "response":{}}})
        elif frame.get("request", {}).get("subtype") == "interrupt":
            session_effect(root, session, "interrupt")
            if asking is not None:
                # Like the real CLI, which takes back what nobody can answer any more.
                emit({"type":"control_cancel_request", "request_id":asking})
                asking = None
            emit({"type":"control_response", "response":{"subtype":"success",
                  "request_id":frame["request_id"], "response":{}}})
            if (root / "hold-after-answer").exists():
                emit({"type":"result", "subtype":"success", "session_id":session,
                      "is_error":False, "result":"fixture interrupted",
                      "uuid":"99999999-9999-4999-8999-999999999999",
                      "user_message_uuid":submission_uuid, "queued_turn_count":0})
                emit({"type":"system", "subtype":"session_state_changed",
                      "session_id":session, "state":"idle"})
        else:
            raise ValueError()


if __name__ == "__main__":
    try:
        main()
    except EOFError:
        pass
    except (ValueError, KeyError, IndexError, OSError, TypeError, StopIteration):
        print("offline native protocol rejected", file=sys.stderr, flush=True)
        raise SystemExit(65)
