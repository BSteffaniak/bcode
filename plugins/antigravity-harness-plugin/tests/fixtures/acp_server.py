#!/usr/bin/env python3
"""Deterministic fake `agy` CLI + ACP stdio server for offline harness tests."""
import json
import os
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SEND_LOCK = threading.Lock()


def send(obj):
    with SEND_LOCK:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()


class Subagents:
    """Native subagent cascades served by the fake local language server.

    Mirrors the shapes agy 1.5.15 returns from `GetAllCascadeTrajectories`,
    `GetCascadeTrajectorySteps` and `HandleCascadeUserInteraction`.
    """

    def __init__(self, gemini_dir, session_id):
        self.gemini_dir = gemini_dir
        self.session_id = session_id
        self.lock = threading.Lock()
        self.cascades = {}
        self.prompt_id = None
        self.step_polls = 0
        self.withdraw_after_polls = None

    def launch(self, prompt_id, withdraw_after_polls=None):
        with self.lock:
            self.prompt_id = prompt_id
            self.withdraw_after_polls = withdraw_after_polls
            self.cascades["child-cascade-1"] = {
                "parent": self.session_id,
                "role": "Command Runner",
                "running": True,
                "steps": [
                    {"type": "CORTEX_STEP_TYPE_SYSTEM_MESSAGE", "status": "CORTEX_STEP_STATUS_DONE"},
                    {"type": "CORTEX_STEP_TYPE_PLANNER_RESPONSE", "status": "CORTEX_STEP_STATUS_DONE"},
                    {
                        "type": "CORTEX_STEP_TYPE_GENERIC",
                        "status": "CORTEX_STEP_STATUS_WAITING",
                        "metadata": {
                            "toolCall": {
                                "id": "call_sub_1",
                                "name": "run_command",
                                "argumentsJson": json.dumps({
                                    "CommandLine": "echo subagent-ok",
                                    "WaitMsBeforeAsync": 5000,
                                    "toolSummary": "Echo test string",
                                }),
                            },
                            "sourceTrajectoryStepInfo": {
                                "trajectoryId": "child-trajectory-1",
                                "stepIndex": 2,
                                "cascadeId": "child-cascade-1",
                            },
                        },
                        "requestedInteraction": {
                            "permission": {
                                "resource": {"action": "command", "target": "echo subagent-ok"},
                                "actionDescription": "Echo test string",
                                "suggestedPersistPattern": "echo",
                            }
                        },
                    },
                ],
            }
            # An unrelated conversation's subagent must never be offered.
            self.cascades["foreign-cascade"] = {
                "parent": "someone-else",
                "role": "Foreign",
                "running": True,
                "steps": [],
            }

    def summaries(self):
        with self.lock:
            out = {
                self.session_id: {"status": "CASCADE_RUN_STATUS_RUNNING", "stepCount": 4},
            }
            for cid, cascade in self.cascades.items():
                out[cid] = {
                    "status": "CASCADE_RUN_STATUS_RUNNING" if cascade["running"] else "CASCADE_RUN_STATUS_IDLE",
                    "stepCount": len(cascade["steps"]),
                    "trajectoryMetadata": {
                        "parentConversationId": cascade["parent"],
                        "rootConversationId": cascade["parent"],
                        "subagentSpec": {"typeName": "self", "role": cascade["role"]},
                    },
                }
            return {"trajectorySummaries": out}

    def steps(self, cascade_id, offset):
        with self.lock:
            cascade = self.cascades.get(cascade_id)
            if cascade is None:
                return {"steps": []}
            if cascade_id == "child-cascade-1":
                self.step_polls += 1
                if self.withdraw_after_polls is not None and self.step_polls > self.withdraw_after_polls:
                    # The native side resolved the step by itself (e.g. answered elsewhere).
                    cascade["steps"][2]["status"] = "CORTEX_STEP_STATUS_DONE"
            return {"steps": cascade["steps"][offset:]}

    def answer(self, body):
        with open(os.path.join(self.gemini_dir, "subagent_answers.jsonl"), "a") as log:
            log.write(json.dumps(body) + "\n")
        interaction = body.get("interaction") or {}
        allow = (interaction.get("permission") or {}).get("allow") is True
        with self.lock:
            cascade = self.cascades.get(body.get("cascadeId"))
            if cascade is None:
                return
            cascade["steps"][2]["status"] = "CORTEX_STEP_STATUS_DONE"
            cascade["running"] = False
            prompt_id = self.prompt_id
            self.prompt_id = None
        if prompt_id is None:
            return
        text = "SUBAGENT_DONE_APPROVED" if allow else "SUBAGENT_DONE_DENIED"
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": self.session_id,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}},
            },
        })
        send({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "end_turn"}})

    def cancel(self):
        with self.lock:
            prompt_id = self.prompt_id
            self.prompt_id = None
            for cascade in self.cascades.values():
                cascade["running"] = False
        if prompt_id is not None:
            send({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "cancelled"}})


def start_language_server(subagents):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_POST(self):
            length = int(self.headers.get("Content-Length") or 0)
            body = json.loads(self.rfile.read(length) or b"{}")
            method = self.path.rsplit("/", 1)[-1]
            if method == "GetAllCascadeTrajectories":
                reply = subagents.summaries()
            elif method == "GetCascadeTrajectorySteps":
                reply = subagents.steps(body.get("cascadeId"), int(body.get("stepOffset") or 0))
            elif method == "HandleCascadeUserInteraction":
                subagents.answer(body)
                reply = {}
            else:
                self.send_response(404)
                self.end_headers()
                return
            # Like agy, answer with chunked transfer encoding (split into two chunks).
            data = json.dumps(reply).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            half = len(data) // 2
            for piece in (data[:half], data[half:]):
                if piece:
                    self.wfile.write(b"%x\r\n" % len(piece) + piece + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1]


def write_port_log(gemini_dir, port):
    log_dir = os.path.join(gemini_dir, "antigravity-cli", "log")
    os.makedirs(log_dir, exist_ok=True)
    name = f"acp-server-20260101_000000-{os.getpid()}.log"
    with open(os.path.join(log_dir, name), "w") as log:
        log.write("I0101 server.go:1290] Language server will attempt to listen on host localhost\n")
        log.write(f"I0101 server.go:1305] Language server listening on random port at 1 for HTTPS (gRPC)\n")
        log.write(f"I0101 server.go:1313] Language server listening on random port at {port} for HTTP\n")


def mcp_post(url, headers, payload, timeout=15):
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, method="POST")
    req.add_header("Content-Type", "application/json")
    for key, value in headers.items():
        req.add_header(key, value)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            body = json.loads(raw.decode("utf-8")) if raw else None
            return resp.status, body
    except urllib.error.HTTPError as err:
        return err.code, None


def perform_mcp_handshake(gemini_dir, mcp_servers):
    """Connect to the bcode-tools Streamable HTTP MCP server during session/new or session/resume."""
    bcode_server = None
    for entry in mcp_servers:
        if entry.get("name") == "bcode-tools" and entry.get("type") == "http":
            bcode_server = entry
            break

    record = {"mcpServersCount": len(mcp_servers)}
    if bcode_server is None:
        if gemini_dir:
            with open(os.path.join(gemini_dir, "mcp_handshake.json"), "w") as out:
                json.dump(record, out)
        return None

    url = bcode_server["url"]
    headers = {h["name"]: h["value"] for h in bcode_server.get("headers") or []}

    # Verify unauthorized and wrong-token requests are rejected with 401.
    unauth_status, _ = mcp_post(url, {}, {"jsonrpc": "2.0", "id": 0, "method": "server/discover"})
    wrong_status, _ = mcp_post(
        url,
        {"Authorization": "Bearer invalid-token"},
        {"jsonrpc": "2.0", "id": 0, "method": "server/discover"},
    )
    discover_status, discover_body = mcp_post(
        url, headers, {"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}}
    )
    init_status, init_body = mcp_post(
        url,
        headers,
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {}},
        },
    )
    notif_status, _ = mcp_post(
        url,
        headers,
        {"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}},
    )
    list_status, list_body = mcp_post(
        url, headers, {"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}
    )
    record.update({
        "unauthStatus": unauth_status,
        "wrongTokenStatus": wrong_status,
        "discoverStatus": discover_status,
        "discoverResult": (discover_body or {}).get("result"),
        "initStatus": init_status,
        "initProtocolVersion": ((init_body or {}).get("result") or {}).get("protocolVersion"),
        "initializedStatus": notif_status,
        "toolsListStatus": list_status,
        "tools": ((list_body or {}).get("result") or {}).get("tools"),
    })
    if gemini_dir:
        with open(os.path.join(gemini_dir, "mcp_handshake.json"), "w") as out:
            json.dump(record, out)
    return {"url": url, "headers": headers}


def is_signed_in(gemini_dir):
    """Like agy, whose sign-in is in a file only for whoever comes over SSH."""
    if not os.path.exists(os.path.join(gemini_dir, "STORES")):
        return True
    if any(os.environ.get(name) for name in ("SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY")):
        token = os.path.join(gemini_dir, "antigravity-cli", "antigravity-oauth-token-unified")
        return os.path.exists(token) and os.path.getsize(token) > 0
    return os.path.exists(os.path.join(gemini_dir, "KEYRING"))


def main():
    args = sys.argv[1:]
    home_gemini = os.path.join(os.environ.get("HOME", ""), ".gemini")
    if args == ["login", "--status"]:
        with open(os.path.join(home_gemini, "asked"), "a") as asked:
            asked.write("x")
        return 0 if is_signed_in(home_gemini) else 1
    if args == ["--version"]:
        print("1.5.15")
        return 0
    if args and args[0].startswith("hold-pipe"):
        # A program that outlives this one and keeps its output open.
        held = subprocess.Popen(["sleep", "600"])
        with open("held.pid.new", "w") as pid:
            pid.write(str(held.pid))
        os.rename("held.pid.new", "held.pid")
        if args[0] == "hold-pipe-and-hang":
            held.wait()
        return 0
    if args == ["models"]:
        # Like agy, which has no --gemini-dir here, always the account below the home directory.
        account = os.path.join(os.environ["HOME"], ".gemini", "MODELS")
        with open("models-home", "w") as home:
            home.write(os.environ["HOME"])
        if not is_signed_in(home_gemini):
            return 1
        print("Fetching available models...")
        if os.path.exists(account):
            with open(account) as models:
                print(models.read())
            return 0
        print("gemini-4-neon-high\tGemini 4 Neon (High)")
        print("gemini-4-neon-medium\tGemini 4 Neon (Medium)")
        print("gemini-3.8-flash-low\tGemini 3.8 Flash (Low)")
        return 0
    if not args or args[0] != "acp":
        sys.stderr.write(f"unsupported args: {args}\n")
        return 2

    gemini_dir = ""
    if "--gemini-dir" in args:
        idx = args.index("--gemini-dir")
        if idx + 1 < len(args):
            gemini_dir = args[idx + 1]

    unauth = os.path.exists(os.path.join(gemini_dir, "UNAUTH")) if gemini_dir else False
    unauth = unauth or not is_signed_in(gemini_dir)
    if os.path.exists(os.path.join(gemini_dir, "STORES")):
        with open(os.path.join(gemini_dir, "over-ssh"), "w") as over_ssh:
            over_ssh.write(os.environ.get("SSH_CONNECTION", ""))
    session_id = "11111111-2222-4333-8444-555555555555"
    current_model = "gemini-4-neon-high"
    current_mode = "default"
    pending_perm = None  # (perm_rpc_id, prompt_rpc_id, prompt_text)
    # Set by session/cancel while a permission is pending: like a spec-compliant ACP agent,
    # the prompt only ends once the client answers that permission with `cancelled`.
    cancel_requested = False
    pending_cancel = None
    mcp_client = None
    mcp_rpc_seq = 100
    modes = {
        "currentModeId": "default",
        "availableModes": [
            {"id": "default", "name": "Default"},
            {"id": "accept-edits", "name": "Accept edits"},
            {"id": "plan", "name": "Plan"},
        ],
    }

    if gemini_dir:
        with open(os.path.join(gemini_dir, "server.pid"), "w") as pid:
            pid.write(str(os.getpid()))
    subagents = Subagents(gemini_dir, session_id)
    if gemini_dir and not os.path.exists(os.path.join(gemini_dir, "NO_LANGUAGE_SERVER")):
        write_port_log(gemini_dir, start_language_server(subagents))

    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        msg = json.loads(raw)

        # Reply to our inbound permission request
        if "method" not in msg and pending_perm is not None and msg.get("id") == pending_perm[0]:
            perm_id, prompt_id, _ = pending_perm
            pending_perm = None
            outcome = msg.get("result", {}).get("outcome", {})
            if cancel_requested:
                cancel_requested = False
                stop = "cancelled" if outcome.get("outcome") == "cancelled" else "refusal"
                send({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": stop}})
                continue
            approved = outcome.get("optionId") == "allow"
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "call_1",
                        "status": "completed" if approved else "failed",
                        "rawOutput": {
                            "output": "hello_acp\n" if approved else "denied",
                            "exit_code": 0 if approved else 1,
                        },
                    },
                },
            })
            reply_text = "DONE_APPROVED" if approved else "DONE_DENIED"
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": reply_text},
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "id": prompt_id,
                "result": {
                    "stopReason": "end_turn",
                    "usage": {
                        "inputTokens": 120,
                        "outputTokens": 15,
                        "cachedReadTokens": 40,
                        "cachedWriteTokens": 0,
                    },
                },
            })
            continue

        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") or {}

        if method == "initialize":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.15"},
                    "agentCapabilities": {
                        "loadSession": True,
                        "sessionCapabilities": {"resume": {}, "close": {}, "list": {}},
                    },
                },
            })
        elif method == "session/list":
            if unauth:
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32000, "message": "Authentication required"},
                })
            else:
                send({"jsonrpc": "2.0", "id": req_id, "result": {"sessions": []}})
        elif method == "session/new":
            if unauth:
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32000, "message": "Authentication required"},
                })
            else:
                with open(os.path.join(gemini_dir, "created_sessions"), "a") as created:
                    created.write(session_id + "\n")
                mcp_client = perform_mcp_handshake(gemini_dir, params.get("mcpServers") or [])
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "sessionId": session_id,
                        "models": {"currentModelId": current_model},
                        "modes": dict(modes, currentModeId=current_mode),
                    },
                })
        elif method == "session/resume":
            requested = params.get("sessionId")
            if requested != session_id or os.path.exists(os.path.join(gemini_dir, "FORGET_SESSIONS")):
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32602, "message": "Session not found"},
                })
            else:
                mcp_client = perform_mcp_handshake(gemini_dir, params.get("mcpServers") or [])
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "sessionId": session_id,
                        "models": {"currentModelId": current_model},
                        "modes": dict(modes, currentModeId=current_mode),
                    },
                })
        elif method == "session/set_model":
            model_id = params.get("modelId", "")
            if model_id == "invalid-model":
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32602, "message": "Unknown model"},
                })
            else:
                current_model = model_id
                send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        elif method == "session/set_mode":
            current_mode = params.get("modeId", "default")
            send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        elif method == "session/prompt":
            prompt = params.get("prompt", [{}])
            with open(os.path.join(os.getcwd(), "prompts.jsonl"), "a") as log:
                log.write(json.dumps([block.get("text", "") for block in prompt]) + "\n")
            prompt_text = prompt[-1].get("text", "")
            if prompt_text == "TRIGGER_PERMISSION":
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "call_1",
                            "kind": "execute",
                            "status": "in_progress",
                            "rawInput": {"CommandLine": "echo hello_acp"},
                            "title": "echo hello_acp",
                        },
                    },
                })
                pending_perm = ("perm-1", req_id, prompt_text)
                send({
                    "jsonrpc": "2.0",
                    "id": "perm-1",
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "call_1",
                            "kind": "execute",
                            "rawInput": {"CommandLine": "echo hello_acp"},
                            "title": "echo hello_acp",
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                        ],
                    },
                })
            elif prompt_text in ("TRIGGER_SUBAGENT", "TRIGGER_SUBAGENT_BY_TITLE", "TRIGGER_SUBAGENT_WITHDRAW"):
                tool = {
                    "toolCallId": "call_launch",
                    "name": "invoke_subagent",
                    "args": {"Prompt": "Run echo", "Role": "Command Runner", "TypeName": "self"},
                    "kind": "other",
                    "title": "Run invoke_subagent",
                }
                if prompt_text == "TRIGGER_SUBAGENT_BY_TITLE":
                    del tool["name"]
                    tool["title"] = "Invoke Subagent"
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": session_id, "update": dict(tool, sessionUpdate="tool_call", status="in_progress")},
                })
                subagents.launch(req_id, 1 if prompt_text == "TRIGGER_SUBAGENT_WITHDRAW" else None)
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": session_id, "update": dict(tool, sessionUpdate="tool_call_update", status="completed")},
                })
            elif prompt_text in (
                "QUOTA", "QUOTE_QUOTA", "CANCEL_QUOTA", "QUOTA_ON_CANCEL",
                "TOOL_QUOTA", "TOOL_QUOTE_QUOTA",
            ):
                def update(**fields):
                    send({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {"sessionId": session_id, "update": fields},
                    })

                if prompt_text.startswith("TOOL_"):
                    update(sessionUpdate="agent_message_chunk",
                           content={"type": "text", "text": "I'll inspect the code. " * 30})
                    update(sessionUpdate="tool_call", toolCallId="inspect", kind="read", status="in_progress")
                    update(sessionUpdate="tool_call_update", toolCallId="inspect", status="completed")

                chunks = [
                    "⚠ Individual quota reached. Please upgrade your subscription ",
                    "to increase your limits. Resets in 1s.",
                ]
                if prompt_text == "TOOL_QUOTE_QUOTA":
                    chunks = ["The provider said: ", *chunks, " This was a previous warning."]
                elif prompt_text == "QUOTE_QUOTA":
                    # A segment boundary leaves the warning alone in the last text segment.
                    chunks = ["The provider said:", None, *chunks]
                for chunk in chunks:
                    update(
                        sessionUpdate="agent_message_chunk" if chunk else "agent_thought_chunk",
                        content={"type": "text", "text": chunk or "checking"},
                    )
                if prompt_text == "QUOTA_ON_CANCEL":
                    pending_cancel = (req_id, prompt_text)
                    continue
                stop = "cancelled" if prompt_text == "CANCEL_QUOTA" else "end_turn"
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": stop}})
            elif prompt_text == "TRIGGER_CANCEL":
                pending_perm = ("perm-cancel", req_id, prompt_text)
                send({
                    "jsonrpc": "2.0",
                    "id": "perm-cancel",
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "call_cancel",
                            "kind": "execute",
                            "rawInput": {"CommandLine": "sleep 60"},
                            "title": "sleep 60",
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                        ],
                    },
                })
            elif prompt_text in ("IGNORE_CANCEL", "FINISH_ON_CANCEL"):
                pending_cancel = (req_id, prompt_text)
            elif prompt_text == "TRIGGER_CRASH":
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "partial"},
                        },
                    },
                })
                os._exit(3)
            elif prompt_text == "TRIGGER_BURST_EXIT":
                for _ in range(200):
                    send({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": "x"},
                            },
                        },
                    })
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
                os._exit(0)
            elif prompt_text.startswith("TRIGGER_MCP_CALL:"):
                _, wire_name, args_json = prompt_text.split(":", 2)
                call_args = json.loads(args_json)
                mcp_rpc_seq += 1
                rpc_seq = mcp_rpc_seq
                client = mcp_client

                def run_mcp_call(prompt_rpc_id=req_id, tool=wire_name, arguments=call_args, seq=rpc_seq, cfg=client):
                    if cfg is None:
                        text = "MCP_ERROR:no_server"
                    else:
                        status, body = mcp_post(
                            cfg["url"],
                            cfg["headers"],
                            {
                                "jsonrpc": "2.0",
                                "id": seq,
                                "method": "tools/call",
                                "params": {"name": tool, "arguments": arguments},
                            },
                            timeout=120,
                        )
                        if status != 200 or body is None:
                            text = f"MCP_HTTP_ERROR:{status}"
                        elif "error" in body:
                            text = f"MCP_ERROR:{body['error'].get('message', '')}"
                        else:
                            content = (body.get("result") or {}).get("content") or []
                            joined = "".join(item.get("text", "") for item in content)
                            is_err = (body.get("result") or {}).get("isError", False)
                            text = f"MCP_OK:{is_err}:{joined}"
                    send({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": text},
                            },
                        },
                    })
                    send({"jsonrpc": "2.0", "id": prompt_rpc_id, "result": {"stopReason": "end_turn"}})

                threading.Thread(target=run_mcp_call, daemon=True).start()
            elif prompt_text.startswith("TRIGGER_MCP_WITHDRAWN_CALL:"):
                # The agent withdraws its call when WITHDRAW_CALL appears, and works on until END_TURN.
                _, wire_name, args_json = prompt_text.split(":", 2)
                mcp_rpc_seq += 1

                def await_marker(name):
                    while not os.path.exists(os.path.join(gemini_dir, name)):
                        time.sleep(0.05)

                def run_withdrawn_call(
                    prompt_rpc_id=req_id, tool=wire_name, arguments=json.loads(args_json), seq=mcp_rpc_seq, cfg=mcp_client
                ):
                    call = {
                        "jsonrpc": "2.0",
                        "id": seq,
                        "method": "tools/call",
                        "params": {"name": tool, "arguments": arguments},
                    }
                    ask = threading.Thread(target=mcp_post, args=(cfg["url"], cfg["headers"], call, 120), daemon=True)
                    ask.start()
                    await_marker("WITHDRAW_CALL")
                    withdrawal = {"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": seq}}
                    mcp_post(cfg["url"], cfg["headers"], withdrawal)
                    await_marker("END_TURN")
                    send({"jsonrpc": "2.0", "id": prompt_rpc_id, "result": {"stopReason": "end_turn"}})

                threading.Thread(target=run_withdrawn_call, daemon=True).start()
            elif prompt_text == "TRIGGER_MCP_LIST":
                mcp_rpc_seq += 1
                rpc_seq = mcp_rpc_seq
                client = mcp_client

                def run_mcp_list(prompt_rpc_id=req_id, seq=rpc_seq, cfg=client):
                    if cfg is None:
                        text = "MCP_LIST_ERROR:no_server"
                    else:
                        status, body = mcp_post(
                            cfg["url"],
                            cfg["headers"],
                            {"jsonrpc": "2.0", "id": seq, "method": "tools/list", "params": {}},
                        )
                        if status != 200 or body is None:
                            text = f"MCP_LIST_HTTP_ERROR:{status}"
                        elif "error" in body:
                            text = f"MCP_LIST_ERROR:{body['error'].get('message', '')}"
                        else:
                            names = [t.get("name", "") for t in (body.get("result") or {}).get("tools") or []]
                            text = "MCP_LIST:" + ",".join(names)
                    send({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": text},
                            },
                        },
                    })
                    send({"jsonrpc": "2.0", "id": prompt_rpc_id, "result": {"stopReason": "end_turn"}})

                threading.Thread(target=run_mcp_list, daemon=True).start()
            else:
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking..."},
                        },
                    },
                })
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": f"Echo({current_model},{current_mode}): "},
                        },
                    },
                })
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": prompt_text},
                        },
                    },
                })
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "stopReason": "end_turn",
                        "usage": {
                            "inputTokens": 100,
                            "outputTokens": 20,
                            "cachedReadTokens": 10,
                            "cachedWriteTokens": 0,
                        },
                    },
                })
        elif method == "session/cancel":
            with open(os.path.join(gemini_dir, "cancels"), "a") as cancels:
                cancels.write("cancel\n")
            subagents.cancel()
            if pending_cancel is not None:
                prompt_id, text = pending_cancel
                if text == "IGNORE_CANCEL":
                    open(os.path.join(gemini_dir, "cancel_seen"), "w").close()
                    continue
                send({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "end_turn"}})
                pending_cancel = None
            if pending_perm is not None:
                cancel_requested = True
        elif method == "session/close":
            if req_id is not None:
                send({"jsonrpc": "2.0", "id": req_id, "result": {}})
            return 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
