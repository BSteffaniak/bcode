#!/usr/bin/env python3
"""Run real Chromium directly against an explicit test-owned production Actix server.

No proxy, header injection, daemon discovery, provider config, or builds. The Rust
parent owns the isolated fake provider and verifies canonical history afterward.
"""

import argparse
import base64
import contextlib
import hashlib
import html
import http.client
import http.server
import json
from pathlib import Path
import os
import re
import select
import signal
import sys
import time
import shutil
import subprocess
import tempfile
import threading
from urllib.parse import urlsplit

REQUIRED = {
    "index.html", "bootstrap.js", "browser-session.js", "session-list.js",
    "launch-token.js", "interactive-surface.js",
    "bcode_tui_web.js", "bcode_tui_web_bg.wasm",
}
PROTOCOL = {"session_view": 1, "browser_bridge": 1, "canvas": 1}


def verified_assets(bundle):
    """Check bytes, exact inventory and compatibility, never source text."""
    manifest = json.loads((bundle / "manifest.json").read_text())
    files = manifest["files"]
    if (manifest["schema_version"] != 2 or set(files) != REQUIRED
            or manifest.get("protocol") != PROTOCOL):
        raise ValueError("unsupported bundle inventory/version/protocol")
    identity = hashlib.sha256(
        json.dumps(files, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()
    if identity != manifest["artifact_sha256"]:
        raise ValueError("bundle identity mismatch")
    for name, info in files.items():
        path = bundle / name
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"invalid bundle path: {name}")
        if not 0 < info["bytes"] <= 64 * 1024 * 1024:
            raise ValueError("invalid asset bounds")
        data = path.read_bytes()
        if len(data) != info["bytes"] or hashlib.sha256(data).hexdigest() != info["sha256"]:
            raise ValueError(f"bundle digest mismatch: {name}")
    return identity


def backend_address(value):
    address = urlsplit(value)
    if (address.scheme != "http" or address.hostname != "127.0.0.1"
            or not address.port or address.username or address.password
            or address.path or address.query or address.fragment):
        raise ValueError("backend must be explicit test-owned IPv4 loopback origin")
    return address.hostname, address.port


def request(backend, method, path, body=None, headers=None, *, max_bytes=8 * 1024 * 1024):
    connection = http.client.HTTPConnection(*backend, timeout=20)
    try:
        connection.request(method, path, body=body, headers=headers or {})
        response = connection.getresponse()
        data = response.read(max_bytes + 1)
        if len(data) > max_bytes:
            raise ValueError("unbounded backend response")
        return response.status, {key.lower(): value for key, value in response.getheaders()}, data
    finally:
        connection.close()


def security_checks(backend, args, identity):
    """Exercise actual middleware and route boundaries over sockets."""
    status, headers, data = request(backend, "GET", "/tui/compatibility.json")
    handshake = json.loads(data)
    assert status == 200 and handshake == {
        "schema_version": 1, "artifact_sha256": identity, "protocol": PROTOCOL,
    }, "production compatibility mismatch"
    status, _, unauthorized = request(backend, "GET", f"/api/session-view/{args.session}?token=wrong-token")
    assert status in (200, 401, 403), "unexpected authentication response"
    assert b"unauthorized" in unauthorized, "unauthenticated snapshot disclosed"
    for path in ("/tui/index.html", "/tui/browser-session.js", "/tui/bcode_tui_web_bg.wasm"):
        name = path.removeprefix("/tui/")
        info = json.loads((args.bundle / "manifest.json").read_text())["files"][name]
        status, headers, asset = request(backend, "GET", path, max_bytes=info["bytes"])
        assert len(asset) == info["bytes"] and hashlib.sha256(asset).hexdigest() == info["sha256"], \
            f"served asset differs from verified bundle: {name}"
        assert status == 200, f"asset unavailable: {path}"
        assert headers.get("cache-control") == "no-store", "sensitive cache policy missing"
        assert headers.get("referrer-policy") == "no-referrer", "referrer policy missing"
    path = f"/api/session-view/{args.session}?token={args.token}"
    status, headers, data = request(backend, "GET", path, headers={"Origin": "https://evil.invalid"})
    assert status == 200 and json.loads(data).get('error') == 'unauthorized', "foreign origin reached authenticated snapshot"
    assert "access-control-allow-origin" not in headers, "foreign CORS granted"
    for origin in ('null', 'https://evil.invalid', args.backend + '/', 'https://embed.example.invalid.evil.invalid'):
        status, _, data = request(backend, 'GET', path, headers={'Origin': origin})
        assert status == 200 and json.loads(data).get('error') == 'unauthorized', 'non-exact origin admitted'
    for origin in (args.backend, 'https://embed.example.invalid'):
        status, _, data = request(backend, 'GET', path, headers={'Origin': origin})
        assert status == 200 and 'snapshot' in json.loads(data), 'configured exact origin rejected'
    for route, body in (
        ('/api/sessions', {}),
        ('/api/sessions/create', {'directory':'/'}),
        ('/api/session-view/submit-message', {'session_id':args.session,'submission_id':'foreign-origin-e2e','text':'must never be admitted'}),
        ('/api/session-view/control', {'session_id':args.session,'epoch':args.session,'revision':1,'action':{'type':'permission','permission_id':'foreign','approved':True,'remember':False}}),
        ('/api/session-view/card', {'session_id':args.session,'request':{'card':'foreign','invocation_id':'foreign','schema':'foreign','schema_version':1,'payload':{},'width':80}}),
        ('/api/session-view/artifact', {'session_id':args.session,'epoch':args.session,'revision':1,'item_id':'foreign','reference_key':'foreign','offset':0,'length':1}),
    ):
        status, _, data = request(backend, 'POST', f'{route}?token={args.token}', json.dumps(body).encode(),
            {'Origin':'https://evil.invalid','Content-Type':'application/json'})
        assert status == 200 and json.loads(data).get('error') == 'unauthorized', 'foreign origin mutation/range admitted'
    status, _, data = request(backend, 'GET', f'/api/session-view/artifact/download?token={args.token}&request=%7B%7D',
        headers={'Origin':'https://evil.invalid'})
    assert status == 200 and json.loads(data).get('error') == 'unauthorized', 'foreign download admitted'
    status, headers, _ = request(backend, "OPTIONS", path, headers={
        "Origin": "https://evil.invalid", "Access-Control-Request-Method": "POST",
        "Access-Control-Request-Headers": "content-type",
    })
    assert status in (400, 403), f"foreign preflight accepted: {status}"
    assert "access-control-allow-origin" not in headers, "foreign preflight CORS granted"
    submit = f"/api/session-view/submit-message?token={args.token}"
    json_body = {"Content-Type": "application/json"}
    status, _, data = request(backend, "POST", submit, b"x" * 65537, json_body)
    assert status == 200 and json.loads(data).get("error") == "request_too_large", "oversized submission accepted"
    # Only a card may be larger. The server itself refuses what is larger still, on any route.
    status, _, data = request(backend, "POST", f"/api/session-view/card?token={args.token}",
                              b"x" * 65537, json_body)
    assert status == 200 and json.loads(data).get("error") == "invalid_request", "large card not read"
    for body, chunked in ((b"x" * (1024 * 1024 + 1), False), (iter([b"x" * 32768] * 33), True)):
        connection = http.client.HTTPConnection(*backend, timeout=20)
        try:
            try:
                connection.request("POST", submit, body=body, headers=json_body, encode_chunked=chunked)
            except (BrokenPipeError, ConnectionResetError):
                pass  # It answered before it got everything.
            response = connection.getresponse()
            assert response.status == 413, f"request beyond the body limit accepted, chunked: {chunked}"
            response.read(65536)
        finally:
            connection.close()
    status, _, data = request(backend, "POST", submit, b"{}", {"Content-Type": "text/plain"})
    assert (status in (400, 415) or b"invalid_content_type" in data
            or b"invalid_request" in data), "content-type accepted"
    return ["production Actix compatibility", "asset cache/referrer policy",
            "foreign read/write/artifact denied and exact listener/embed origins admitted", "body and content-type limits"]


def wait_for_browser_group(process, timeout):
    """Whether every process of our new-session Chromium group exited within `timeout`."""
    deadline = time.monotonic() + timeout
    while True:
        process.poll()
        try:
            os.killpg(process.pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            pass  # macOS: what is left of the group exited and waits to be reaped.
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.05)


def signal_browser_group(process, signum):
    try:
        os.killpg(process.pid, signum)
    except (ProcessLookupError, PermissionError):
        pass


def stop_browser_group(process, close_over_cdp=None):
    """Close only our new-session Chromium group, letting it exit normally if it will.

    Chromium on macOS runs from a copy of its app bundle (about 1.5 GB, under the
    per-user code_sign_clone directory) that it removes only when it exits normally,
    so a killed browser leaks a copy. Ask it to close over CDP, then SIGTERM it, and
    SIGKILL only a group still running after both; wait for the whole group, not
    just the parent, before the caller removes the profile.
    """
    if close_over_cdp is not None and process.poll() is None:
        try:
            close_over_cdp()
        except OSError:
            pass
        if wait_for_browser_group(process, 30):
            process.wait(timeout=10)
            return
    signal_browser_group(process, signal.SIGTERM)
    if not wait_for_browser_group(process, 30):
        signal_browser_group(process, signal.SIGKILL)
        wait_for_browser_group(process, 10)
    process.wait(timeout=10)


def press_keys(call, session, keys):
    """Dispatch trusted key presses; an editing command is what the browser would run for them."""
    for press in keys:
        key = press["key"]
        event = {
            "key": key,
            "code": f"Key{key.upper()}" if len(key) == 1 and key.isalpha() else key,
            "windowsVirtualKeyCode": ord(key.upper()) if len(key) == 1 else 39 if key == "ArrowRight" else 0,
            "modifiers": 2 * bool(press.get("ctrl")) + 8 * bool(press.get("shift")),
        }
        down = dict(event, type="rawKeyDown")
        if press.get("command"):
            down["commands"] = [press["command"]]
        elif len(key) == 1 and not press.get("ctrl"):
            down.update(type="keyDown", text=key)
        call("Input.dispatchKeyEvent", down, session)
        call("Input.dispatchKeyEvent", dict(event, type="keyUp"), session)


def browser_dom(command, url, evidence_dir=None, on_checkpoint=None):
    """Drive real Chromium over its private CDP pipe using wall-clock deadlines."""
    command_read, command_write = os.pipe()
    response_read, response_write = os.pipe()
    launch = ["bash", "-c", 'exec 3<&"$1" 4>&"$2"; shift 2; exec "$@"',
              "chromium-pipe", str(command_read), str(response_write),
              *command, "--remote-debugging-pipe", "about:blank"]
    try:
        with tempfile.TemporaryFile() as errors, subprocess.Popen(
                launch, pass_fds=(command_read, response_write),
                stdout=subprocess.DEVNULL, stderr=errors,
                start_new_session=True) as process:
            os.close(command_read)
            os.close(response_write)
            command_read = response_write = None
            pending = bytearray()
            sequence = 0
            deadline = time.monotonic() + 600
            captured = set()
            # Bounded transport observations complement canonical backend counts.
            # Retain no query strings, headers, payloads, or authentication tokens.
            submission_network = []
            submission_request_ids = set()
            if evidence_dir is not None:
                evidence_dir.mkdir(parents=True, exist_ok=True)

            def chromium_exit():
                # Chromium reports launch failures (a missing sandbox, say) only on
                # stderr: keep its tail with the error and the evidence.
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
                errors.seek(0)
                tail = errors.read()[-8192:].decode(errors="replace")
                if evidence_dir is not None:
                    (evidence_dir / 'chromium-stderr.txt').write_text(tail)
                return f"exit status {process.returncode}; stderr tail:\n{tail}"

            def close_over_cdp():
                # No reply is awaited: the browser closes the pipe as it exits.
                message = {"id": sequence + 1, "method": "Browser.close", "params": {}}
                os.write(command_write, json.dumps(message).encode() + b"\0")

            def call(method, params, session=None):
                nonlocal sequence
                sequence += 1
                message = {"id": sequence, "method": method, "params": params}
                if session is not None:
                    message["sessionId"] = session
                os.write(command_write, json.dumps(message).encode() + b"\0")
                while time.monotonic() < deadline:
                    if b"\0" not in pending:
                        if not select.select([response_read], [], [], 1)[0]:
                            continue
                        data = os.read(response_read, 65536)
                        if not data:
                            raise RuntimeError(f"Chromium CDP pipe closed; {chromium_exit()}")
                        pending.extend(data)
                        continue
                    raw, _, rest = pending.partition(b"\0")
                    pending[:] = rest
                    reply = json.loads(raw)
                    method = reply.get('method')
                    params = reply.get('params', {})
                    request_id = params.get('requestId')
                    if method == 'Network.requestWillBeSent':
                        request = params.get('request', {})
                        if (urlsplit(request.get('url', '')).path.endswith('/submit-message')
                                and len(submission_request_ids) < 32):
                            submission_request_ids.add(request_id)
                            if len(submission_network) < 128:
                                submission_network.append({'event': 'request', 'id': request_id,
                                                           'method': request.get('method')})
                    elif request_id in submission_request_ids and len(submission_network) < 128:
                        if method == 'Network.responseReceived':
                            submission_network.append({'event': 'response', 'id': request_id,
                                                       'status': params.get('response', {}).get('status')})
                        elif method == 'Network.loadingFailed':
                            submission_network.append({'event': 'failed', 'id': request_id,
                                                       'cancelled': params.get('canceled', False)})
                    if reply.get("id") == sequence:
                        if "error" in reply:
                            raise RuntimeError(reply["error"])
                        return reply["result"]
                raise TimeoutError("Chromium behavioral acceptance deadline exceeded")

            try:
                target = call("Target.createTarget", {"url": "about:blank"})["targetId"]
                session = call("Target.attachToTarget", {"targetId": target, "flatten": True})["sessionId"]
                call('Emulation.setDeviceMetricsOverride', {
                    'width': 1100, 'height': 800, 'deviceScaleFactor': 1, 'mobile': False,
                }, session)
                # The created target is not necessarily the window's active tab, and an
                # unfocused page fires no focus events: a fresh surface would then drop
                # pointer input it never saw focus for. Give the page focus explicitly.
                call('Emulation.setFocusEmulationEnabled', {'enabled': True}, session)
                call('Network.enable', {}, session)
                call("Page.navigate", {"url": url}, session)
                while time.monotonic() < deadline:
                    checkpoint_result = call('Runtime.evaluate', {
                        'expression': 'globalThis.__bcodeAcceptanceCheckpoint',
                        'returnByValue': True,
                    }, session)
                    checkpoint = checkpoint_result.get('result', {}).get('value')
                    if isinstance(checkpoint, dict) and checkpoint.get('label') not in captured:
                        label = checkpoint['label']
                        if evidence_dir is None or not re.fullmatch(r'[a-z0-9-]{1,64}', label):
                            raise ValueError('checkpoint requires an evidence directory and safe label')
                        if on_checkpoint is not None:
                            on_checkpoint(checkpoint)
                        screenshot = call('Page.captureScreenshot', {'format': 'png'}, session)
                        png = base64.b64decode(screenshot['data'], validate=True)
                        if not png.startswith(b'\x89PNG\r\n\x1a\n'):
                            raise ValueError('Chromium returned invalid screenshot')
                        (evidence_dir / f'{label}.png').write_bytes(png)
                        checkpoint['screenshot_sha256'] = hashlib.sha256(png).hexdigest()
                        (evidence_dir / f'{label}.json').write_text(json.dumps(checkpoint, sort_keys=True))
                        captured.add(label)
                        if checkpoint.get('click') is not None:
                            point = checkpoint['click']
                            if not all(isinstance(point.get(axis), (int, float)) and 0 <= point[axis] <= 16384 for axis in ('x', 'y')):
                                raise ValueError('invalid committed input point')
                            for event in ('mousePressed', 'mouseReleased'):
                                call('Input.dispatchMouseEvent', {
                                    'type': event, 'x': point['x'], 'y': point['y'],
                                    'button': 'left', 'clickCount': 1,
                                }, session)
                        call('Runtime.evaluate', {
                            'expression': f'globalThis.__bcodeAcceptanceAcknowledged = {json.dumps(label)}',
                        }, session)
                    pressed = call("Runtime.evaluate", {
                        "expression": "globalThis.__bcodeTrustedInput",
                        "returnByValue": True,
                    }, session).get("result", {}).get("value")
                    if isinstance(pressed, dict) and pressed["id"] not in captured:
                        captured.add(pressed["id"])
                        press_keys(call, session, pressed["keys"])
                        call("Runtime.evaluate", {
                            "expression": f"globalThis.__bcodeTrustedInputDone = {json.dumps(pressed['id'])}",
                        }, session)
                    result = call("Runtime.evaluate", {
                        "expression": "document.querySelector('#result')?.textContent",
                        "returnByValue": True,
                    }, session)
                    value = result.get("result", {}).get("value")
                    if isinstance(value, str) and value != "pending":
                        if evidence_dir is not None:
                            screenshot = call('Page.captureScreenshot', {'format':'png'}, session)
                            (evidence_dir / 'final.png').write_bytes(base64.b64decode(screenshot['data'], validate=True))
                            (evidence_dir / 'browser-result.txt').write_text(value)
                        return f'<pre id="result">{html.escape(value)}</pre>'
                    time.sleep(0.05)
                raise TimeoutError("Chromium did not finish behavioral acceptance")
            finally:
                if evidence_dir is not None:
                    (evidence_dir / 'submission-network.json').write_text(
                        json.dumps(submission_network, sort_keys=True))
                initiating_error = sys.exception()
                try:
                    stop_browser_group(process, close_over_cdp)
                except Exception as cleanup_error:
                    if initiating_error is None:
                        raise
                    raise ExceptionGroup(
                        "browser acceptance and owned-process cleanup failed",
                        [initiating_error, cleanup_error],
                    ) from None
    finally:
        for descriptor in (command_read, command_write, response_read, response_write):
            if descriptor is not None:
                os.close(descriptor)


@contextlib.contextmanager
def framing_origin():
    """Serve, on a port of its own, a page that frames the address after its `#`."""
    page = b"<!doctype html><iframe></iframe><script>document.querySelector('iframe').src = location.hash.slice(1)</script>"

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(page)))
            self.end_headers()
            self.wfile.write(page)

        def log_message(self, *_args):
            pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()


def run(args):
    backend = backend_address(args.backend)
    chromium = args.chromium.resolve(strict=True)
    if not args.chromium.is_absolute() or not chromium.is_file():
        raise ValueError("Chromium must be an explicit absolute executable")
    identity = verified_assets(args.bundle.resolve(strict=True))
    security = security_checks(backend, args, identity)
    with tempfile.TemporaryDirectory(prefix="bcode-e2e-chromium-") as profile:
        command = [str(chromium), "--headless", "--disable-gpu", "--no-first-run",
                   "--disable-background-networking", "--disable-component-update",
                   # The switching page opens a second tab without a click.
                   "--disable-popup-blocking",
                   "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
                   f"--user-data-dir={profile}"]
        if args.no_sandbox:
            command.append("--no-sandbox")
        evidence_dir = args.evidence_dir or Path(tempfile.mkdtemp(prefix='bcode-browser-evidence-'))
        def verify_pending(checkpoint):
            kind = checkpoint['label']
            paths = {
                'permission-approve-pending': ['approved.txt'],
                'permission-deny-pending': ['denied.txt'],
                'batch-approve-pending': ['batch-true-0.txt', 'batch-true-1.txt'],
                'batch-deny-pending': ['batch-false-0.txt', 'batch-false-1.txt'],
            }.get(kind, [])
            if kind == 'cancel-terminal':
                if args.fixture_root is None:
                    raise RuntimeError('cancel gate requires isolated fixture root')
                (args.fixture_root / 'release-cancel-gate').write_bytes(b'release-after-terminal')
                until = time.monotonic() + 10
                while not (args.fixture_root / 'cancel-gate-released').exists():
                    if time.monotonic() > until:
                        raise TimeoutError('cancel gate release not acknowledged')
                    time.sleep(0.025)
            if kind == 'question-option-pending-reconnect':
                if args.fixture_root is None:
                    raise RuntimeError('restart requires isolated fixture root')
                (args.fixture_root / 'backend-restart-request').write_bytes(b'restart-test-owned-backend')
                until = time.monotonic() + 45
                while not (args.fixture_root / 'backend-restart-complete').exists():
                    if time.monotonic() > until:
                        raise TimeoutError('isolated backend did not restart')
                    time.sleep(0.025)
            if paths and args.fixture_root is None:
                raise RuntimeError('permission acceptance requires explicit test-owned fixture root')
            for path in paths:
                if (args.fixture_root / path).exists():
                    raise RuntimeError('filesystem side effect preceded actual permission approval')
        def result(fixture, directory, on_checkpoint=None):
            dom = browser_dom(command, f"{args.backend}/{fixture}", directory, on_checkpoint)
            match = re.search(r'<pre id="result">(.*?)</pre>', dom, re.DOTALL)
            if match is None:
                raise RuntimeError("Chromium did not emit browser acceptance evidence")
            report = json.loads(html.unescape(match[1]))
            if report.get("passed") is not True:
                raise RuntimeError(f"{report.get('error', 'browser did not pass')}; evidence_dir={directory}")
            return report
        with framing_origin() as other:
            switching = result(f"session-switching.html?other={other}", evidence_dir / "switching")
        report = result("backend-e2e.html", evidence_dir, verify_pending)
        report["switching"] = switching
    required_checkpoints = {'initial', 'editor', 'transcript', 'history-resize'}
    checkpoints = report.get('checkpoints', [])
    if not required_checkpoints.issubset({checkpoint.get('label') for checkpoint in checkpoints}):
        raise RuntimeError('incomplete committed Canvas evidence')
    for checkpoint in checkpoints:
        recorded = json.loads((evidence_dir / f"{checkpoint['label']}.json").read_text())
        if recorded['pixel_sha256'] != checkpoint['pixel_sha256']:
            raise RuntimeError('screenshot checkpoint differs from browser evidence')
    if report.get('negative_controls') != 7 or report.get('disposed_requests') != 0:
        raise RuntimeError('missing negative control/disposal evidence')
    expected_scenarios = {'permission-approve', 'permission-deny', 'batch-approve', 'batch-deny',
        'question-option', 'question-custom', 'question-cancel', 'image', 'artifact', 'rich', 'cancel', 'config'}
    scenarios = report.get('scenarios', [])
    if {scenario.get('kind') for scenario in scenarios} != expected_scenarios or not all(scenario.get('passed') is True for scenario in scenarios):
        raise RuntimeError('incomplete real production scenarios')
    for scenario in scenarios:
        for label in ('terminal', 'reconnect'):
            if not (evidence_dir / f"{scenario['kind']}-{label}.png").is_file():
                raise RuntimeError('missing production scenario screenshot')
    report['evidence_dir'] = str(evidence_dir.resolve())
    report["bundle_sha256"] = identity
    report["chromium_sha256"] = hashlib.sha256(chromium.read_bytes()).hexdigest()
    report["security"] = security
    return report


def self_test(bundle):
    """Exercise tamper rejection and rollback on a real, already built distribution."""
    identity = verified_assets(bundle)
    with tempfile.TemporaryDirectory(prefix="bcode-bundle-check-") as temporary:
        root = Path(temporary) / "bundle"
        shutil.copytree(bundle, root)
        manifest = json.loads((root / "manifest.json").read_text())
        bootstrap = (root / "bootstrap.js").read_bytes()
        path = root / "manifest.json"
        def publish():
            path.write_text(json.dumps(manifest))
        def rejected():
            try:
                verified_assets(root)
            except ValueError:
                return
            raise AssertionError("invalid distribution accepted")
        publish()
        assert verified_assets(root) == identity
        for key in PROTOCOL:
            manifest["protocol"][key] = 2
            publish()
            rejected()
            manifest["protocol"][key] = 1
        publish()
        (root / "bootstrap.js").write_bytes(b"mixed release")
        rejected()
        (root / "bootstrap.js").write_bytes(bootstrap)
        assert verified_assets(root) == identity
        manifest["artifact_sha256"] = "0" * 64
        publish()
        rejected()
        manifest["artifact_sha256"] = identity
        del manifest["files"]["browser-session.js"]
        publish()
        rejected()
    for address in ("https://127.0.0.1:1", "http://evil.invalid:1", "http://127.0.0.1:1/path", "http://u@127.0.0.1:1"):
        try:
            backend_address(address)
        except ValueError:
            continue
        raise AssertionError("unsafe backend accepted")
    assert backend_address("http://127.0.0.1:1234") == ("127.0.0.1", 1234)
    print("offline bundle tamper, mixed-version, rollback and confinement checks passed")


def main():
    import sys
    # A terminated harness still runs its teardown, closing the browser it started.
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, lambda received, _frame: sys.exit(128 + received))
    if sys.argv[1:2] == ["--self-test"]:
        parser = argparse.ArgumentParser(description="Validate a real built distribution")
        parser.add_argument("--self-test", action="store_true")
        parser.add_argument("--bundle", type=Path, required=True)
        self_test(parser.parse_args().bundle.resolve(strict=True))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--chromium", type=Path, required=True)
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--backend", required=True)
    parser.add_argument("--session", required=True)
    parser.add_argument("--token", required=True)
    parser.add_argument('--fixture-root', type=Path)
    parser.add_argument('--evidence-dir', type=Path)
    parser.add_argument("--no-sandbox", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-fA-F-]{36}", args.session) or not args.token:
        parser.error("explicit fixture session/token required")
    print(json.dumps(run(args), sort_keys=True))


if __name__ == "__main__":
    main()
