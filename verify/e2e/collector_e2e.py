"""End-to-end tests of the real collector binary (collector/target/release/agent-usage).

Each test runs it in a throwaway HOME with made-up data:
  - Claude Code files: login, account, settings and today's transcripts;
  - Gemini (Antigravity) files: settings, today's brain transcripts, fake `secret-tool` keyring and
    a local loopback HTTP server mocking Cloud Code `loadCodeAssist`, `retrieveUserQuotaSummary`, and `retrieveUserQuota`;
  - fake `systemctl` / `journalctl` answering from fixture files and recording every call;
  - a local stdio Codex fixture and stand-in Rex processes.
Nothing touches your real files, services, logins or the network.

Usage: python3 -I verify/e2e/collector_e2e.py [--bin PATH] [--out DIR]
--out writes the healthy run's stream for the widget's contract test (real-collector.stream).
"""
import base64, hashlib, http.server, json, os, resource, selectors, shutil, signal, socket, stat, struct, subprocess, sys, tempfile, threading, time, traceback

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))

args = sys.argv[1:]
PROD_BIN = os.path.join(REPO, "collector/target/release/agent-usage")
EXPLICIT_BIN = args[args.index("--bin") + 1] if "--bin" in args else None
TEST_BIN_DEFAULT = os.path.join(REPO, "collector/target/e2e-test-endpoints/release/agent-usage")
BIN = EXPLICIT_BIN or TEST_BIN_DEFAULT
OUT = args[args.index("--out") + 1] if "--out" in args else None


def ensure_e2e_binaries():
    """Ensure the test-endpoints binary is up to date when --bin was not explicitly passed,
    leaving the production release binary untouched without test-endpoints."""
    global BIN
    if EXPLICIT_BIN is not None:
        assert os.access(BIN, os.X_OK), f"no collector binary at {BIN}"
        return
    env = os.environ.copy()
    cargo_bin = os.path.expanduser("~/.cargo/bin")
    if cargo_bin not in env.get("PATH", ""):
        env["PATH"] = f"{cargo_bin}:{env.get('PATH', '')}"
    cargo = shutil.which("cargo", path=env["PATH"]) or os.path.join(cargo_bin, "cargo")
    subprocess.run(
        [
            cargo, "build", "--release",
            "--features", "test-endpoints",
            "--target-dir", os.path.join(REPO, "collector/target/e2e-test-endpoints"),
            "--manifest-path", os.path.join(REPO, "collector/Cargo.toml"),
            "--quiet",
        ],
        env=env,
        check=True,
    )
    BIN = TEST_BIN_DEFAULT
    assert os.access(BIN, os.X_OK), f"no test-endpoints collector binary at {BIN}"
TOKEN = "fake-access-token-must-never-leak"
REFRESH = "fake-refresh-token-must-never-leak"
GEMINI_TOKEN = "fake-gemini-access-token-must-never-leak"
GEMINI_REFRESH = "fake-gemini-refresh-token-must-never-leak"
GEMINI_UA = "antigravity/hub/2.24.0 (aidev_client; os_type=linux; arch=x64; cl=963137146)"
NOW = int(time.time())
MIDNIGHT = int(time.mktime(time.localtime(NOW)[:3] + (0, 0, 0, 0, 0, -1)))
SLEEPER = None


def sleeper_bin():
    global SLEEPER
    if SLEEPER is None:
        fd, path = tempfile.mkstemp(prefix="au-e2e-sleeper.", dir="/tmp")
        os.close(fd)
        rustc = shutil.which("rustc") or os.path.expanduser("~/.cargo/bin/rustc")
        src = b"""fn main() {
    loop { std::thread::park(); }
}
"""
        subprocess.run([rustc, "-O", "-", "-o", path], input=src, check=True)
        SLEEPER = path
    return SLEEPER


def iso(ts):
    return time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(ts))


def _ws_read_frame(conn):
    hdr = b""
    while len(hdr) < 2:
        chunk = conn.recv(2 - len(hdr))
        if not chunk:
            return None, None
        hdr += chunk
    opcode = hdr[0] & 0x0F
    masked = bool(hdr[1] & 0x80)
    length = hdr[1] & 0x7F
    if length == 126:
        ext = b""
        while len(ext) < 2:
            ext += conn.recv(2 - len(ext))
        length = struct.unpack("!H", ext)[0]
    elif length == 127:
        ext = b""
        while len(ext) < 8:
            ext += conn.recv(8 - len(ext))
        length = struct.unpack("!Q", ext)[0]
    mask = b""
    if masked:
        while len(mask) < 4:
            mask += conn.recv(4 - len(mask))
    payload = b""
    while len(payload) < length:
        chunk = conn.recv(length - len(payload))
        if not chunk:
            return None, None
        payload += chunk
    if masked:
        payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    return opcode, payload


def _ws_send_text(conn, text):
    data = text.encode("utf-8")
    n = len(data)
    if n < 126:
        hdr = bytes([0x81, n])
    elif n < 65536:
        hdr = struct.pack("!BBH", 0x81, 126, n)
    else:
        hdr = struct.pack("!BBQ", 0x81, 127, n)
    conn.sendall(hdr + data)


class FakeRexServer:
    """Minimal RFC 6455 WebSocket server over AF_UNIX speaking rex.control.v1."""

    def __init__(self, path, payload):
        self.path = path
        self.payload = payload
        self.connections = 0
        self.methods = []
        self._stop = False
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if os.path.exists(path):
            os.unlink(path)
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(path)
        self.sock.listen(8)
        self.sock.settimeout(0.2)
        self.thr = threading.Thread(target=self._serve, daemon=True)
        self.thr.start()

    def _serve(self):
        while not self._stop:
            try:
                conn, _ = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self.connections += 1
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn):
        try:
            conn.settimeout(2.0)
            req = b""
            while b"\r\n\r\n" not in req and len(req) < 8192:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                req += chunk
            headers = {}
            for line in req.decode("utf-8", errors="replace").split("\r\n")[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            key = headers.get("sec-websocket-key", "")
            accept = base64.b64encode(
                hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
            ).decode()
            resp = (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n"
                "Sec-WebSocket-Protocol: rex.control.v1\r\n\r\n"
            )
            conn.sendall(resp.encode())
            while True:
                op, data = _ws_read_frame(conn)
                if op is None or op == 0x8:
                    break
                if op != 0x1:
                    continue
                msg = json.loads(data.decode("utf-8"))
                mtype = msg.get("type")
                if mtype == "hello":
                    _ws_send_text(conn, json.dumps({"type": "welcome", "api_revision": 31}))
                elif mtype == "request":
                    method = msg.get("method", "")
                    self.methods.append(method)
                    if method == "server.status":
                        _ws_send_text(conn, json.dumps({
                            "type": "response",
                            "id": msg.get("id"),
                            "payload": self.payload,
                        }))
                    else:
                        _ws_send_text(conn, json.dumps({
                            "type": "response",
                            "id": msg.get("id"),
                            "error": {"code": "unsupported", "message": method},
                        }))
        except OSError:
            pass
        finally:
            conn.close()

    def close(self):
        self._stop = True
        try:
            self.sock.close()
        except OSError:
            pass
        if os.path.exists(self.path):
            try:
                os.unlink(self.path)
            except OSError:
                pass


class Sandbox:
    def __init__(self):
        # /tmp, not $TMPDIR: unix socket paths must stay under 108 bytes
        self.root = tempfile.mkdtemp(prefix="au-collector-e2e.", dir="/tmp")
        self.home = os.path.join(self.root, "home")
        self.run = os.path.join(self.root, "run")
        self.bin = os.path.join(self.root, "bin")
        self.fx = os.path.join(self.root, "fixtures")
        self.calls = os.path.join(self.root, "calls.log")
        self.procs = []
        for d in (self.home, self.run, self.bin, self.fx):
            os.makedirs(d)
        os.chmod(self.run, 0o700)
        self.codex_cfg = os.path.join(self.root, "codex.json")
        self.codex_log = os.path.join(self.root, "codex-calls.log")
        self.set_codex({})
        self.gemini_reqs = []
        self.gemini_cfg = {}
        self._start_gemini_http()
        self._fake_tools()
        self._claude_files()
        self._gemini_files()
        self.units()
        self.rex_srvs = []

    def path(self, *p):
        return os.path.join(self.home, *p)

    def write(self, rel, text, mode=0o644):
        p = self.path(rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w") as f:
            f.write(text if isinstance(text, str) else json.dumps(text))
        os.chmod(p, mode)
        return p

    def set_codex(self, cfg):
        with open(self.codex_cfg, "w") as f:
            json.dump(cfg, f)

    def set_gemini_secret(self, obj):
        p = os.path.join(self.fx, "gemini-secret.json")
        if obj is None:
            if os.path.exists(p):
                os.unlink(p)
        else:
            with open(p, "w") as f:
                json.dump(obj, f)

    def set_gemini_unified_secret(self, obj, flag=True):
        p = os.path.join(self.fx, "gemini-secret-unified.json")
        if obj is None:
            if os.path.exists(p):
                os.unlink(p)
        else:
            with open(p, "w") as f:
                json.dump(obj, f)
        flag_path = self.path(".gemini/antigravity-unified-session")
        if flag:
            os.makedirs(os.path.dirname(flag_path), exist_ok=True)
            with open(flag_path, "wb") as f:
                pass
            os.chmod(flag_path, 0o600)
        elif os.path.lexists(flag_path):
            os.unlink(flag_path)

    def _start_gemini_http(self):
        sb = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length).decode("utf-8", errors="replace")
                ua = self.headers.get("User-Agent", "")
                auth = self.headers.get("Authorization", "")
                track = self.headers.get("X-Aicode-Account-Track")
                sb.gemini_reqs.append({"path": self.path, "ua": ua, "auth": auth, "track": track, "body": body})
                if ua != GEMINI_UA:
                    self.send_response(403)
                    self.end_headers()
                    return
                if auth != f"Bearer {GEMINI_TOKEN}":
                    self.send_response(401)
                    self.end_headers()
                    return
                delay = sb.gemini_cfg.get("delay", 0)
                if delay:
                    time.sleep(delay)
                redirect_to = sb.gemini_cfg.get("redirect_to")
                if redirect_to:
                    self.send_response(302)
                    self.send_header("Location", redirect_to)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                status = sb.gemini_cfg.get("status", 200)
                if status != 200:
                    self.send_response(status)
                    self.end_headers()
                    return
                path_status = sb.gemini_cfg.get("path_status", {}).get(self.path, 200)
                if path_status != 200:
                    if not (path_status == 400 and "project" in body and sb.gemini_cfg.get("accept_project_retry")):
                        self.send_response(path_status)
                        self.end_headers()
                        return
                if self.path == "/v1internal:loadCodeAssist":
                    resp = sb.gemini_cfg.get("loadCodeAssist") or {
                        "cloudaicompanionProject": "proj-fake-1",
                        "currentTier": {"id": "standard-tier", "name": "Gemini Code Assist"},
                        "paidTier": {
                            "id": "g1-ultra-tier",
                            "name": "Google AI Ultra",
                            "availableCredits": [{"creditType": "GOOGLE_ONE_AI", "creditAmount": "500"}],
                        },
                    }
                elif self.path == "/v1internal:retrieveUserQuotaSummary":
                    resp = (
                        sb.gemini_cfg["retrieveUserQuotaSummary"]
                        if "retrieveUserQuotaSummary" in sb.gemini_cfg
                        else {
                            "groups": [
                                {
                                    "displayName": "Gemini Models",
                                    "buckets": [
                                        {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.54, "resetTime": iso(NOW + 5 * 86400)},
                                        {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.78, "resetTime": iso(NOW + 7200)},
                                    ],
                                },
                                {
                                    "displayName": "Claude and GPT models",
                                    "buckets": [
                                        {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.30, "resetTime": iso(NOW + 6 * 86400)},
                                        {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.65, "resetTime": iso(NOW + 5400)},
                                    ],
                                },
                            ]
                        }
                    )
                elif self.path == "/v1internal:retrieveUserQuota":
                    resp = sb.gemini_cfg.get("retrieveUserQuota") or {
                        "buckets": [
                            {"modelId": "gemini-4-carbon-high", "remainingFraction": 0.78, "resetTime": iso(NOW + 7200)},
                            {"modelId": "gemini-3-flash", "remainingFraction": 0.78, "resetTime": iso(NOW + 7200)},
                            {"modelId": "claude-sonnet-4-5", "remainingFraction": 0.65, "resetTime": iso(NOW + 5400)},
                            {"modelId": "gpt-oss-120b", "remainingFraction": 0.80, "resetTime": iso(NOW + 7200)},
                            {"modelId": "tab_flash_lite_preview", "remainingFraction": 0.10, "resetTime": iso(NOW + 3600)},
                        ]
                    }
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                payload = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        self.gemini_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.gemini_port = self.gemini_srv.server_address[1]
        self.gemini_thr = threading.Thread(target=self.gemini_srv.serve_forever, daemon=True)
        self.gemini_thr.start()

    def _script(self, name, body):
        p = os.path.join(self.bin, name)
        with open(p, "w") as f:
            f.write(body)
        os.chmod(p, 0o755)

    def _fake_tools(self):
        calls, fx = self.calls, self.fx
        self._script("systemctl", f"""#!/bin/sh
echo "systemctl $*" >> {calls}
if [ -f "{fx}/systemctl.delay" ]; then sleep "$(cat "{fx}/systemctl.delay")"; fi
if [ -f "{fx}/systemctl.exit" ]; then exit "$(cat "{fx}/systemctl.exit")"; fi
case "$*" in
  "--user show "*) cat {fx}/units.txt ;;
  *) exit 1 ;;
esac
""")
        self._script("journalctl", f"""#!/bin/sh
echo "journalctl $*" >> {calls}
unit=$3
if [ -f "{fx}/$unit.delay" ]; then sleep "$(cat "{fx}/$unit.delay")"; fi
case "$*" in
  *" -o cat "*) cat "{fx}/$unit.cat" 2>/dev/null ;;
esac
""")
        self._script("secret-tool", f"""#!/bin/sh
echo "secret-tool $*" >> {calls}
if [ -f "{fx}/secret-tool.delay" ]; then sleep "$(cat "{fx}/secret-tool.delay")"; fi
if [ -f "{fx}/secret-tool.exit" ]; then exit "$(cat "{fx}/secret-tool.exit")"; fi
case "$*" in
  "lookup service gemini username antigravity")
    if [ -f "{fx}/gemini-secret.json" ]; then
      cat "{fx}/gemini-secret.json"
    else
      exit 1
    fi ;;
  "lookup service gemini username antigravity-unified")
    if [ -f "{fx}/gemini-secret-unified.json" ]; then
      cat "{fx}/gemini-secret-unified.json"
    else
      exit 1
    fi ;;
  *) exit 1 ;;
esac
""")
        # Spies: the collector must never run these (it reads files directly).
        self._script("claude", f"""#!/bin/sh
echo "claude $*" >> {calls}
case "$*" in "auth status --json") echo '{{"loggedIn": false}}' ;; *) exit 1 ;; esac
""")
        os.makedirs(self.path(".local/bin"), exist_ok=True)
        # Never run a real AGY installation in this sandbox. The simulated
        # usage command can rotate the fixture login, fail or stall.
        self.write(".local/bin/agy", f"""#!/bin/sh
echo "agy $*" >> "{calls}"
[ "$*" = "usage --json" ] || exit 2
[ ! -t 0 ] && [ -z "$DISPLAY$WAYLAND_DISPLAY" ] && [ "$BROWSER" = /usr/bin/false ] || exit 3
echo 'CLI-PRIVATE-OUTPUT'
echo 'CLI-PRIVATE-ERROR' >&2
if [ -f "{fx}/agy.lock" ]; then echo 2 > "{fx}/secret-tool.exit"; exit 1; fi
if [ -f "{fx}/agy.signed-out" ]; then rm -f "{fx}/gemini-secret.json"; exit 1; fi
if [ -f "{fx}/agy.block" ]; then
    echo $$ > "{fx}/agy.pid"
    exec sleep 30
fi
if [ -f "{fx}/agy.delay" ]; then sleep "$(cat "{fx}/agy.delay")"; fi
for slot in gemini-secret gemini-secret-unified; do
    if [ -f "{fx}/$slot.next" ]; then
        mv "{fx}/$slot.next" "{fx}/$slot.json"
        exit 0
    fi
done
exit 1
""", 0o755)
        with open(self.path(".local/bin/codex"), "w") as f:
            f.write(f"#!/bin/sh\nexec python3 -I {HERE}/fake_codex.py \"$@\"\n")
        os.chmod(self.path(".local/bin/codex"), 0o755)

    def _claude_files(self):
        self.write(".claude/.credentials.json", {"claudeAiOauth": {
            "accessToken": TOKEN, "refreshToken": REFRESH, "expiresAt": (NOW + 3600) * 1000,
            "scopes": ["user:inference", "user:profile", "user:sessions:claude_code"],
            "subscriptionType": "max", "rateLimitTier": "default_claude_max_20x"}}, 0o600)
        self.write(".claude.json", {"oauthAccount": {
            "emailAddress": "user@example.com", "organizationName": "Example Org",
            "organizationRateLimitTier": "default_claude_max_20x"}})
        # today's transcript: two requests (one logged twice: counted once) + one from yesterday
        def entry(ts, mid, rid, i, o, cw, cr):
            return json.dumps({"type": "assistant", "timestamp": iso(ts), "requestId": rid,
                               "message": {"id": mid, "role": "assistant", "usage": {
                                   "input_tokens": i, "output_tokens": o,
                                   "cache_creation_input_tokens": cw, "cache_read_input_tokens": cr}}})
        t = max(MIDNIGHT + 60, NOW - 600)
        lines = [entry(MIDNIGHT - 3600, "m0", "r0", 999, 999, 999, 999),
                 json.dumps({"type": "user", "timestamp": iso(t), "message": {"role": "user", "content": "hi"}}),
                 entry(t, "m1", "r1", 100, 200, 300, 4000),
                 entry(t + 1, "m1", "r1", 100, 200, 300, 4000),
                 entry(t + 2, "m2", "r2", 10, 20, 30, 400)]
        self.write(".claude/projects/-home-user-project/session-1.jsonl", "\n".join(lines) + "\n")

    def _gemini_files(self):
        self.write(".gemini/antigravity-cli/settings.json", {"modelProvider": "antigravity"})
        self.set_gemini_secret({
            "token": {
                "access_token": GEMINI_TOKEN,
                "refresh_token": GEMINI_REFRESH,
                "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.615636742Z", time.gmtime(NOW + 3600)),
            },
            "auth_method": "consumer",
            "id_token_email": "gemini-user@example.com",
        })
        t = max(MIDNIGHT + 60, NOW - 600)
        conv1 = [
            json.dumps({"step_index": 0, "type": "PLANNER_RESPONSE", "created_at": iso(MIDNIGHT - 3600),
                        "input_tokens": 999, "output_tokens": 999, "cache_read_tokens": 999}),
            json.dumps({"step_index": 1, "type": "USER_INPUT", "created_at": iso(t), "content": "hello"}),
            json.dumps({"step_index": 2, "type": "PLANNER_RESPONSE", "created_at": iso(t + 1),
                        "input_tokens": 200, "output_tokens": 50, "cache_creation_tokens": 100, "cache_read_tokens": 1000}),
            json.dumps({"step_index": 2, "type": "PLANNER_RESPONSE", "created_at": iso(t + 2),
                        "input_tokens": 200, "output_tokens": 50, "cache_creation_tokens": 100, "cache_read_tokens": 1000}),
            json.dumps({"step_index": 3, "type": "PLANNER_RESPONSE", "created_at": iso(t + 3),
                        "input_tokens": 30, "output_tokens": 10, "cache_read_tokens": 500}),
        ]
        self.write(".gemini/antigravity-cli/brain/conv-1/.system_generated/logs/transcript.jsonl",
                   "\n".join(conv1) + "\n")
        # Must NEVER be scanned (only exact `transcript.jsonl`):
        self.write(".gemini/antigravity-cli/brain/conv-1/.system_generated/logs/transcript_full.jsonl",
                   json.dumps({"step_index": 99, "type": "PLANNER_RESPONSE", "created_at": iso(t + 4),
                               "input_tokens": 500_000, "output_tokens": 500_000}) + "\n")
        # Same step_index=2 in another conversation must NOT collide:
        self.write(".gemini/antigravity-cli/brain/conv-2/.system_generated/logs/transcript.jsonl",
                   json.dumps({"step_index": 2, "type": "PLANNER_RESPONSE", "created_at": iso(t + 5),
                               "input_tokens": 70, "output_tokens": 40, "cache_read_tokens": 200}) + "\n")

    def units(self, rex="absent",
              rex_pid=0, rex_cg="", rex_exec="", rex_restarts=0, rex_result="success",
              rex_has_socket=True, rex_socket_active=None, rex_socket_file_state="enabled",
              rex_svc_file_state="static", rex_listen=None):
        blocks = []
        if rex == "absent":
            blocks.append("Id=rex.service\nLoadState=not-found\nActiveState=inactive\nSubState=dead\nMainPID=0\nNRestarts=0")
            blocks.append("Id=rex.socket\nLoadState=not-found\nActiveState=inactive\nSubState=dead")
        else:
            svc_active, svc_sub, sock_active, sock_sub = {
                "running": ("active", "running", "active", "running"),
                "standby": ("inactive", "dead", "active", "listening"),
                "stopped": ("inactive", "dead", "inactive", "dead"),
                "starting": ("activating", "start", "active", "running"),
                "stopping": ("deactivating", "stop-sigterm", "active", "running"),
                "failed": ("failed", "failed", "active", "listening"),
                "restarting": ("activating", "auto-restart", "active", "running"),
            }[rex]
            if rex_socket_active is False:
                sock_active, sock_sub = "inactive", "dead"
            since = f"@{NOW - 3 * 3600}" if rex == "running" else ""
            blocks.append(
                f"Id=rex.service\nLoadState=loaded\nActiveState={svc_active}\nSubState={svc_sub}\n"
                f"UnitFileState={rex_svc_file_state}\nActiveEnterTimestamp={since}\nExecMainExitTimestamp=\n"
                f"Result={rex_result}\nMainPID={rex_pid}\nNRestarts={rex_restarts}\n"
                f"ControlGroup={rex_cg}\nExecStart={rex_exec}"
            )
            if rex_socket_file_state == "masked":
                blocks.append(
                    "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=dead\nUnitFileState=masked"
                )
            elif rex_has_socket:
                listen = rex_listen or f"{os.path.join(self.run, 'rex/server.sock')} (Stream)"
                listen_lines = "\n".join(f"Listen={line}" for line in (listen if isinstance(listen, list) else [listen]))
                blocks.append(
                    f"Id=rex.socket\nLoadState=loaded\nActiveState={sock_active}\nSubState={sock_sub}\n"
                    f"UnitFileState={rex_socket_file_state}\n{listen_lines}"
                )
            else:
                blocks.append("Id=rex.socket\nLoadState=not-found\nActiveState=inactive\nSubState=dead")
        with open(os.path.join(self.fx, "units.txt"), "w") as f:
            f.write("\n\n".join(blocks) + "\n")

    def start_rex(self, payload, rel="rex/server.sock"):
        srv = FakeRexServer(os.path.join(self.run, rel), payload)
        self.rex_srvs.append(srv)
        return srv

    def stop_rex(self):
        for srv in getattr(self, "rex_srvs", []):
            srv.close()
        self.rex_srvs = []

    def spawn(self, exe_path, *argv):
        """A stand-in process whose /proc exe is `exe_path` and whose exact arguments are `argv`,
        for the collector's process scan."""
        os.makedirs(os.path.dirname(exe_path), exist_ok=True)
        shutil.copy(sleeper_bin(), exe_path)
        env = os.environ.copy()
        p = subprocess.Popen([exe_path, *argv], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             env=env, start_new_session=True)
        self.procs.append(p)
        return p

    def env(self, **extra):
        e = {"HOME": self.home, "PATH": f"{self.bin}:/usr/bin:/bin", "LANG": "C.UTF-8",
             "XDG_RUNTIME_DIR": self.run, "XDG_CONFIG_HOME": self.path(".config"),
             "XDG_CACHE_HOME": self.path(".cache"), "TZ": os.environ.get("TZ", ""),
             "FAKE_CODEX_CONFIG": self.codex_cfg, "FAKE_CODEX_LOG": self.codex_log,
             "AGENT_USAGE_GEMINI_URL": f"http://127.0.0.1:{self.gemini_port}"}
        e.update(extra)
        return {k: v for k, v in e.items() if v != ""}

    def collect(self, *flags, timeout=20.0, raw_lines=False, binary=None, **env):
        """Run the collector while enforcing `timeout` across stdout/stderr draining.
        Returns (frames, first_frame_seconds, total_seconds)."""
        t0 = time.monotonic()
        deadline = t0 + timeout
        exe = binary or BIN
        p = subprocess.Popen([exe, *flags], stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env(**env))
        stderr_chunks = []

        def drain_stderr():
            total_err = 0
            while True:
                chunk = p.stderr.read(4096)
                if not chunk:
                    break
                if total_err < 256 * 1024:
                    stderr_chunks.append(chunk)
                    total_err += len(chunk)

        err_thr = threading.Thread(target=drain_stderr, daemon=True)
        err_thr.start()

        os.set_blocking(p.stdout.fileno(), False)
        sel = selectors.DefaultSelector()
        sel.register(p.stdout, selectors.EVENT_READ)
        buf = b""
        frames, first = [], None
        try:
            eof = False
            while not eof:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    p.kill()
                    p.wait(timeout=5)
                    raise AssertionError(f"collector timed out after {timeout}s draining stdout (got {len(frames)} frames)")
                events = sel.select(timeout=min(rem, 0.2))
                if not events:
                    if p.poll() is not None:
                        # Process exited; drain any remaining buffered bytes.
                        try:
                            chunk = os.read(p.stdout.fileno(), 65536)
                        except BlockingIOError:
                            chunk = b""
                        if chunk:
                            buf += chunk
                        else:
                            eof = True
                    continue
                try:
                    chunk = os.read(p.stdout.fileno(), 65536)
                except BlockingIOError:
                    continue
                if not chunk:
                    eof = True
                else:
                    buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    if first is None:
                        first = time.monotonic() - t0
                    if raw_lines:
                        frames.append(line.decode("utf-8", errors="replace"))
                    else:
                        frames.append(json.loads(line))
            if buf.strip():
                if first is None:
                    first = time.monotonic() - t0
                if raw_lines:
                    frames.append(buf.decode("utf-8", errors="replace"))
                else:
                    frames.append(json.loads(buf))
        finally:
            sel.close()
        rem = max(0.1, deadline - time.monotonic())
        try:
            p.wait(timeout=rem)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait(timeout=5)
            raise AssertionError(f"collector timed out waiting for exit after {timeout}s")
        err_thr.join(timeout=2)
        self.last_stderr = b"".join(stderr_chunks).decode("utf-8", errors="replace")
        assert p.returncode == 0, f"collector exited {p.returncode}: {self.last_stderr[:400]}"
        return frames, first, time.monotonic() - t0

    def calls_log(self):
        try:
            with open(self.calls) as f:
                return f.read().splitlines()
        except OSError:
            return []

    def close(self):
        self.stop_rex()
        self.gemini_srv.shutdown()
        self.gemini_srv.server_close()
        for p in self.procs:
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            p.wait()
        shutil.rmtree(self.root, ignore_errors=True)


# ---------- tiny test runner ----------

RESULTS = []


def test(name):
    def deco(fn):
        RESULTS.append((name, fn))
        return fn
    return deco


def eq(got, want, what):
    assert got == want, f"{what}: got {got!r}, want {want!r}"


def last(frames):
    return frames[-1]


@test("streams: a first frame within 300 ms listing the parts still loading, then a final frame with none")
def _(sb):
    # OpenAI-backed calls take a while: they must arrive in later frames, not hold up the first.
    sb.set_codex({"slow": {"account/rateLimits/read": 0.3, "account/usage/read": 0.6}})
    # Exercise the actual expiry recovery path in the GNOME contract fixture.
    sb.set_gemini_secret(oauth_fixture("fake-expired", -60))
    prepare_renewal(sb, oauth_fixture())
    frames, first, total = sb.collect("--stream", "--account-only")
    eq(agy_calls(sb), ["agy usage --json"], "session renewed during widget refresh")
    assert "codex.tokens" in frames[0]["pending"], frames[0]["pending"]
    assert total > 0.55, f"whole run {total:.2f} s: the slow call was not waited for"
    assert len(frames) >= 2, f"only {len(frames)} frame(s)"
    assert first < 0.3, f"first frame after {first:.3f} s"
    assert frames[0]["pending"], "first frame lists no loading parts"
    eq(frames[-1]["pending"], [], "last frame's pending")
    eq(frames[-1]["gemini"]["account"]["plan"], "ultra", "healthy gemini plan in stream")
    eq(len(frames[-1]["gemini"]["usage"]["windows"]), 4, "healthy gemini windows in stream")
    for frame in frames:
        for provider in ("claude", "codex", "gemini"):
            eq(set(frame[provider]), {"account", "usage", "tokens"}, "provider schema")
    for a, b in zip(frames, frames[1:]):
        assert set(b["pending"]) <= set(a["pending"]), "a part went back to loading"
    if OUT:
        os.makedirs(OUT, exist_ok=True)
        with open(os.path.join(OUT, "real-collector.stream"), "w") as f:
            for i, fr in enumerate(frames):
                f.write(f"{0.05 if i == 0 else 0.3} {json.dumps(fr)}\n")


@test("Account-only mode never replays local counts, even from a same-day diagnostic snapshot")
def _(sb):
    previous = last(sb.collect("--stream")[0])
    for key in ("claude", "gemini"):
        assert previous[key]["tokens"]["today_total"] > 0, "fixture requires local activity"
    sb.set_codex({"slow": {"account/usage/read": 0.3}})
    frames, _, _ = sb.collect("--stream", "--account-only")
    assert len(frames) > 1
    for frame in frames + sb.collect("--account-only")[0]:
        for key in ("claude", "gemini"):
            assert f"{key}.tokens" not in frame.get("pending", [])
            eq(frame[key]["tokens"], None, f"{key} local tokens")
    eq(last(frames)["pending"], [], "finished account-only stream")
    eq(last(frames)["codex"]["tokens"]["today"], 1_000_000, "account token report")
    eq(len(last(frames)["gemini"]["usage"]["windows"]), 4, "AGY account quotas")


@test("Two devices with the same accounts and different transcripts show the same provider usage")
def _(sb):
    other = Sandbox()
    try:
        # Keep both logins but give only the first machine any local history.
        for folder in (".claude/projects", ".gemini/antigravity-cli/brain"):
            shutil.rmtree(other.path(folder))
        for machine in (sb, other):
            data = last(machine.collect("--stream", "--account-only")[0])
            eq(data["codex"]["tokens"]["today"], 1_000_000, "Codex daily report")
            eq([w["pct"] for w in data["codex"]["usage"]["windows"]], [7, 11], "Codex quotas")
            eq(sorted(round(w["pct"]) for w in data["gemini"]["usage"]["windows"]),
               [22, 35, 46, 70], "AGY quotas")
            # Claude has no test origin. Exercise a matching saved account reading offline.
            machine.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
            machine.write(".cache/agent-usage/claude-usage-last.json", {
                "_account": "user@example.com", "_account_kind": "email", "fetched_at": NOW - 10,
                "windows": [{"label": "Weekly", "pct": 2.0, "resets_at": NOW + 86400}],
            }, 0o600)
            cached = last(machine.collect("--offline", "--account-only")[0])
            eq(cached["claude"]["usage"]["stale"]["windows"][0]["pct"], 2, "saved weekly usage")
            for frame in (data, cached):
                for key in ("claude", "gemini"):
                    eq(frame[key]["tokens"], None, f"{key} device-local tokens")
    finally:
        other.close()


@test("Claude account: email, organisation and the Ultra plan (Max 20x login), read from files")
def _(sb):
    a = last(sb.collect()[0])["claude"]["account"]
    eq((a["logged_in"], a["email"], a["org"], a["plan"], a["auth_method"]),
       (True, "user@example.com", "Example Org", "ultra", "claude.ai"), "account")
    assert not any(c.startswith("claude ") for c in sb.calls_log()), "ran the claude CLI"


@test("Claude plan: a Max 5x login stays Max")
def _(sb):
    p = sb.path(".claude/.credentials.json")
    d = json.load(open(p))
    d["claudeAiOauth"]["rateLimitTier"] = "default_claude_max_5x"
    sb.write(".claude/.credentials.json", d, 0o600)
    sb.write(".claude.json", {"oauthAccount": {"emailAddress": "user@example.com"}})
    eq(last(sb.collect()[0])["claude"]["account"]["plan"], "max", "plan")


@test("Claude live limits are off by default: no network call, a calm 'off' marker")
def _(sb):
    eq(last(sb.collect()[0])["claude"]["usage"], {"off": True}, "usage")


@test("Claude live limits on but unreachable: the last good numbers come back marked stale (untagged legacy discarded)")
def _(sb):
    sb.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
    cache = sb.path(".cache/agent-usage")
    os.makedirs(cache, mode=0o700, exist_ok=True)
    # 1) Legacy untagged cache without `_account` MUST be discarded, never surfaced!
    legacy = {"windows": [{"label": "Weekly", "pct": 99.0, "resets_at": NOW + 86400}], "extra_usage": None, "fetched_at": NOW - 300}
    sb.write(".cache/agent-usage/claude-usage-last.json", legacy, 0o600)
    u_legacy = last(sb.collect("--offline")[0])["claude"]["usage"]
    assert "stale" not in u_legacy, f"untagged legacy cache must not surface: {u_legacy}"
    # 2) Properly account-tagged cache (with explicit _account_kind) for the current user returns as stale
    saved = {"_account": "user@example.com", "_account_kind": "email", "windows": [{"label": "Weekly", "pct": 32.0, "resets_at": NOW + 86400}], "extra_usage": None, "fetched_at": NOW - 300}
    sb.write(".cache/agent-usage/claude-usage-last.json", saved, 0o600)
    u = last(sb.collect("--offline")[0])["claude"]["usage"]
    assert "offline" in u.get("error", ""), u
    eq(u["stale"]["windows"][0]["pct"], 32.0, "saved Weekly %")


CLAUDE_USAGE_CMD = "claude -p /usage --no-session-persistence --safe-mode --strict-mcp-config --tools "


class ClaudeRenewal:
    """A usage server accepting only the renewed token, and a fake CLI that saves a new login."""
    OLD, NEW = "fake-claude-old", "fake-claude-new"

    def __init__(self, sb, expires=-60):
        self.sb, self.seen, self.status = sb, [], 200
        sb.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
        self.login(self.OLD, expires)
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                token = self.headers.get("Authorization", "").removeprefix("Bearer ")
                outer.seen.append(token)
                status = outer.status if outer.status != 200 or token == outer.NEW else 401
                body = json.dumps({"five_hour": {"utilization": 12, "resets_at": iso(NOW + 3600)}}).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.cli("")

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.srv.shutdown()
        self.srv.server_close()

    def login(self, token, expires, rel=".claude/.credentials.json"):
        self.sb.write(rel, {"claudeAiOauth": {
            "accessToken": token, "refreshToken": REFRESH, "expiresAt": (NOW + expires) * 1000,
            "scopes": ["user:inference"], "subscriptionType": "max"}}, 0o600)

    def cli(self, before, renew=True):
        """`before` is shell run by the fake CLI ahead of saving the new login."""
        self.login(self.NEW, 3600, "next-login.json")
        save = f'cp "{self.sb.path("next-login.json")}" "{self.sb.path(".claude/.credentials.json")}"'
        self.sb._script("claude", f"""#!/bin/sh
echo "claude $*" >> "{self.sb.calls}"
[ "$1 $2" = "-p /usage" ] || exit 2
[ ! -t 0 ] && [ -z "$DISPLAY$WAYLAND_DISPLAY" ] && [ "$BROWSER" = /usr/bin/false ] || exit 3
echo 'CLI-PRIVATE-OUTPUT'
{before}
{save if renew else "exit 1"}
""")

    def collect(self, *flags, **env):
        port = self.srv.server_address[1]
        return self.sb.collect(*flags, AGENT_USAGE_CLAUDE_URL=f"http://127.0.0.1:{port}/", **env)

    def usage(self, *flags):
        return last(self.collect(*flags)[0])["claude"]["usage"]

    def calls(self):
        return [c for c in self.sb.calls_log() if c.startswith("claude ")]


@test("Claude expired login: Claude Code renews it without a session and live limits resume")
def _(sb):
    with ClaudeRenewal(sb) as c:
        frames, first, _ = c.collect("--stream", DISPLAY=":99", AGENT_USAGE_TRACE="1")
        usage = last(frames)["claude"]["usage"]
        assert first < 0.3, first
        eq((usage["windows"][0]["pct"], "stale" in usage), (12, False), "fresh limits")
        eq(c.calls(), [CLAUDE_USAGE_CMD], "one local command")
        eq(c.seen, [c.NEW], "the expired token is never sent")
        output = json.dumps(frames) + sb.last_stderr
        for private in ("CLI-PRIVATE", c.OLD, c.NEW, REFRESH):
            assert private not in output, private
        c.usage()
        eq(len(c.calls()), 1, "a valid token skips the CLI")


@test("Claude 401 on an unexpired token renews and retries once")
def _(sb):
    with ClaudeRenewal(sb, expires=3600) as c:
        eq(c.usage()["windows"][0]["pct"], 12, "limits after retry")
        eq((c.seen, len(c.calls())), ([c.OLD, c.NEW], 1), "one renewal, one retry")


@test("Claude simultaneous collectors share one renewal")
def _(sb):
    from concurrent.futures import ThreadPoolExecutor
    with ClaudeRenewal(sb) as c:
        c.cli("sleep 0.4")
        with ThreadPoolExecutor(2) as pool:
            readings = list(pool.map(lambda _: c.usage("--stream"), range(2)))
        eq([u["windows"][0]["pct"] for u in readings], [12, 12], "both get limits")
        eq(len(c.calls()), 1, "renewals")


@test("Claude failed renewal keeps the dated reading, backs off, then recovers")
def _(sb):
    with ClaudeRenewal(sb) as c:
        fetched = c.usage()["fetched_at"]
        cooldown = ".cache/agent-usage/claude-renewal.json"
        os.unlink(sb.path(cooldown))
        c.login(c.OLD, -60)
        c.cli("", renew=False)
        for _ in range(2):
            usage = c.usage()
            assert "Could not renew" in usage["error"], usage
            eq(usage["stale"]["fetched_at"], fetched, "saved reading")
        eq(len(c.calls()), 2, "cooldown after a failure")
        with open(sb.path(cooldown)) as f:
            saved = json.load(f)
        saved["at"] -= 61
        sb.write(cooldown, saved, 0o600)
        c.cli("")
        assert "stale" not in c.usage(), "recovers after the cooldown"


@test("Claude account change during renewal discards the previous account's limits")
def _(sb):
    with ClaudeRenewal(sb) as c:
        c.usage()
        os.unlink(sb.path(".cache/agent-usage/claude-renewal.json"))
        c.login(c.OLD, -60)
        c.seen.clear()
        c.cli(f"""echo '{{"oauthAccount":{{"emailAddress":"other@example.com"}}}}' > "{sb.path('.claude.json')}" """)
        usage = c.usage()
        assert "changed" in usage["error"] and "stale" not in usage, usage
        eq(c.seen, [], "requests for the changed account")


@test("Claude renewal survives a closed menu: a killed collector never interrupts the CLI")
def _(sb):
    with ClaudeRenewal(sb) as c:
        started = os.path.join(sb.fx, "claude.started")
        c.cli(f'touch "{started}"; sleep 0.6')
        p = subprocess.Popen([BIN, "--stream"], env=sb.env(), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            end = time.monotonic() + 4
            while not os.path.exists(started) and time.monotonic() < end:
                time.sleep(0.02)
            assert os.path.exists(started), "CLI did not start"
        finally:
            p.kill()
            p.wait(timeout=2)
        end = time.monotonic() + 4
        while time.monotonic() < end:
            with open(sb.path(".claude/.credentials.json")) as f:
                if c.NEW in f.read():
                    return
            time.sleep(0.05)
        raise AssertionError("the renewed login was not saved")


@test("Claude slow renewal: the stream finishes without waiting for the CLI")
def _(sb):
    with ClaudeRenewal(sb) as c:
        c.cli("exec sleep 14")
        frames, first, total = c.collect("--stream")
        assert first < 0.3 and total < 11, (first, total)
        assert "Could not renew" in last(frames)["claude"]["usage"]["error"]


@test("Claude offline, disabled, 403 and 429 never run the CLI")
def _(sb):
    with ClaudeRenewal(sb) as c:
        c.usage("--offline")
        sb.write(".config/ai-tracker/config.json", {"claude_live_limits": False})
        eq(c.usage(), {"off": True}, "disabled")
        sb.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
        c.login(c.OLD, 3600)
        for c.status in (403, 429, 503):
            assert "error" in c.usage()
        eq(c.calls(), [], "CLI calls")


@test("Claude tokens today: counted from today's transcripts, duplicates once, yesterday excluded")
def _(sb):
    t = last(sb.collect()[0])["claude"]["tokens"]
    eq((t["today_uncached_input"], t["today_output"], t["today_total"]), (110, 220, 110 + 220 + 330 + 4400), "tokens")
    eq((t["today_cache_write"], t["today_cache_read"]), (330, 4400), "cache writes and hits")


@test("Codex stdio account, limits, credits and token totals")
def _(sb):
    c = last(sb.collect()[0])["codex"]
    eq((c["account"]["email"], c["account"]["plan"]), ("codex-user@example.com", "plus"), "account")
    eq([(w["label"], w["pct"]) for w in c["usage"]["windows"]], [("5-hour", 7), ("Weekly", 11)], "windows")
    eq(c["usage"]["credits"], "500", "credits")
    eq((c["tokens"]["today"], c["tokens"]["last_7_days"], c["tokens"]["lifetime"]),
       (1_000_000, sum(range(1, 8)) * 1_000_000, 1_840_000_000), "tokens")


@test("Codex missing days survive streaming, caching and a subsequent reported zero")
def _(sb):
    from datetime import date, timedelta
    today = date.today()
    buckets = [{"startDate": (today - timedelta(days=i)).isoformat(), "tokens": i}
               for i in range(1, 8)]
    sb.set_codex({"dailyUsageBuckets": buckets})
    t = last(sb.collect("--stream")[0])["codex"]["tokens"]
    eq((t["today"], t["last_7_days"], t["reported_days"]), (None, 21, 6), "delayed reporting")
    sb.set_codex({"fail": {"account/usage/read": "simulated outage"}})
    t = last(sb.collect("--stream")[0])["codex"]["tokens"]["stale"]
    eq((t["today"], t["reported_days"]), (None, 6), "no synthetic zero in stale data")
    buckets.append({"startDate": today.isoformat(), "tokens": 0})
    sb.set_codex({"dailyUsageBuckets": buckets})
    t = last(sb.collect("--stream")[0])["codex"]["tokens"]
    eq((t["today"], t["last_7_days"], t["reported_days"]), (0, 21, 7), "explicit zero")
    for bad in ({}, {"dailyUsageBuckets": "invalid"}):
        sb.set_codex({"raw_usage_result": bad})
        t = last(sb.collect("--stream")[0])["codex"]["tokens"]
        eq(t["error_code"], "invalid_response", "reject malformed daily data")
        eq(t["stale"]["reported_days"], 7, "malformed data does not overwrite verified readings")
    sb.set_codex({"raw_usage_result": {"summary": {"lifetimeTokens": 999}}})
    t = last(sb.collect("--stream")[0])["codex"]["tokens"]
    eq((t["today"], t["last_7_days"], t["lifetime"]), (None, None, 999), "lifetime-only data")
    sb.set_codex({"dailyUsageBuckets": []})
    t = last(sb.collect("--stream")[0])["codex"]["tokens"]
    eq((t["today"], t["last_7_days"], t["reported_days"]), (None, None, 0), "no daily data")
    eq(t["lifetime"], 1_840_000_000, "lifetime survives")


@test("Codex token totals fail: the last good totals come back marked stale with typed error")
def _(sb):
    sb.collect()
    sb.set_codex({"fail": {"account/usage/read": "simulated outage"}})
    t = last(sb.collect()[0])["codex"]["tokens"]
    assert "not load" in t.get("error", ""), t
    assert "simulated outage" not in t.get("error", ""), "raw peer error text must not leak"
    eq(t.get("error_code"), "failed", "typed error code")
    eq(t["stale"]["lifetime"], 1_840_000_000, "saved lifetime")


@test("Codex limits fail: the last good limits come back marked stale with typed error")
def _(sb):
    sb.collect()
    sb.set_codex({"fail": {"account/rateLimits/read": "simulated outage"}})
    u = last(sb.collect()[0])["codex"]["usage"]
    assert "Could not read limits" in u.get("error", ""), u
    assert "simulated outage" not in u.get("error", ""), "raw peer error text must not leak"
    eq(u.get("error_code"), "failed", "typed error code")
    eq(len(u["stale"]["windows"]), 2, "saved windows")


@test("Gemini account, 5-hour + weekly quota windows and G1 credits via retrieveUserQuotaSummary")
def _(sb):
    g = last(sb.collect()[0])["gemini"]
    eq((g["account"]["logged_in"], g["account"]["email"], g["account"]["plan"], g["account"]["auth_method"]),
       (True, "gemini-user@example.com", "ultra", "google"), "gemini account")
    eq([(w["label"], w["pct"], w["resets_at"]) for w in g["usage"]["windows"]],
       [
           ("5-hour · Gemini", 22.0, NOW + 7200),
           ("Weekly · Gemini", 46.0, NOW + 5 * 86400),
           ("5-hour · Claude & GPT", 35.0, NOW + 5400),
           ("Weekly · Claude & GPT", 70.0, NOW + 6 * 86400),
       ],
       "gemini windows")
    eq(g["usage"]["credits"], 500, "gemini credits")
    paths = {r["path"] for r in sb.gemini_reqs}
    eq(paths, {"/v1internal:loadCodeAssist", "/v1internal:retrieveUserQuotaSummary"}, "Cloud Code endpoints called")
    assert all(r["ua"] == GEMINI_UA for r in sb.gemini_reqs), sb.gemini_reqs
    assert all(r["track"] is None for r in sb.gemini_reqs), f"legacy login must not send track header: {sb.gemini_reqs}"


@test("Gemini unified OAuth slot: antigravity-unified keyring lookup and X-Aicode-Account-Track header")
def _(sb):
    # 1) Active unified session flag + antigravity-unified consumer token
    sb.set_gemini_secret(None)
    sb.set_gemini_unified_secret({
        "token": {
            "access_token": GEMINI_TOKEN,
            "refresh_token": GEMINI_REFRESH,
            "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
        },
        "auth_method": "consumer",
        "unified": True,
        "id_token_email": "unified-consumer@example.com",
    }, flag=True)
    sb.gemini_reqs.clear()
    g = last(sb.collect()[0])["gemini"]
    eq((g["account"]["logged_in"], g["account"]["email"], g["account"]["plan"], g["account"]["auth_method"]),
       (True, "unified-consumer@example.com", "ultra", "google"), "unified consumer account")
    eq(len(g["usage"]["windows"]), 4, "unified consumer quota windows")
    assert sb.gemini_reqs, "expected Cloud Code requests"
    assert all(r["track"] == "consumer" for r in sb.gemini_reqs), sb.gemini_reqs
    calls = [c for c in sb.calls_log() if c.startswith("secret-tool ")]
    eq(calls[-1], "secret-tool lookup service gemini username antigravity-unified", "queried unified slot")

    # 2) Unified business token sends X-Aicode-Account-Track: business
    sb.set_gemini_unified_secret({
        "token": {
            "access_token": GEMINI_TOKEN,
            "refresh_token": GEMINI_REFRESH,
            "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
        },
        "auth_method": "business",
        "unified": True,
        "id_token_email": "unified-biz@example.com",
    }, flag=True)
    sb.gemini_reqs.clear()
    g_biz = last(sb.collect()[0])["gemini"]
    eq((g_biz["account"]["logged_in"], g_biz["account"]["email"], g_biz["account"]["auth_method"]),
       (True, "unified-biz@example.com", "enterprise"), "unified business account")
    assert sb.gemini_reqs and all(r["track"] == "business" for r in sb.gemini_reqs), sb.gemini_reqs

    # 3) Unified flag present but unified keyring item absent must NOT fall back to a stale legacy entry
    sb.set_gemini_secret({
        "token": {
            "access_token": GEMINI_TOKEN,
            "refresh_token": GEMINI_REFRESH,
            "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
        },
        "auth_method": "consumer",
        "id_token_email": "stale-legacy@example.com",
    })
    sb.set_gemini_unified_secret(None, flag=True)
    g_out = last(sb.collect()[0])["gemini"]
    eq(g_out["account"]["logged_in"], False, "must not resurrect stale legacy account when unified flag exists")

    # 4) Flag absent + legacy absent + unified present -> fallback finds antigravity-unified and sends track header
    sb.set_gemini_secret(None)
    sb.set_gemini_unified_secret({
        "token": {
            "access_token": GEMINI_TOKEN,
            "refresh_token": GEMINI_REFRESH,
            "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
        },
        "auth_method": "consumer",
        "id_token_email": "unified-noflag@example.com",
    }, flag=False)
    sb.gemini_reqs.clear()
    g_fb = last(sb.collect()[0])["gemini"]
    eq((g_fb["account"]["logged_in"], g_fb["account"]["email"]), (True, "unified-noflag@example.com"), "fallback unified slot")
    assert sb.gemini_reqs and all(r["track"] == "consumer" for r in sb.gemini_reqs), sb.gemini_reqs


def oauth_fixture(access=GEMINI_TOKEN, expires=3600, email="gemini-user@example.com", method="consumer"):
    return {"token": {"access_token": access, "refresh_token": GEMINI_REFRESH, "expiry": iso(NOW + expires)},
            "auth_method": method, "id_token_email": email}


def agy_calls(sb):
    return [c for c in sb.calls_log() if c.startswith("agy ")]


def prepare_renewal(sb, new, unified=False):
    name = "gemini-secret-unified.next" if unified else "gemini-secret.next"
    with open(os.path.join(sb.fx, name), "w") as f:
        json.dump(new, f)


@test("Gemini expired OAuth: AGY renews without interaction and direct API reads resume")
def _(sb):
    sb.set_gemini_secret(oauth_fixture("fake-expired", -60))
    prepare_renewal(sb, oauth_fixture())
    frames, _, _ = sb.collect("--stream", DISPLAY=":99", WAYLAND_DISPLAY="test", AGENT_USAGE_TRACE="1")
    g = last(frames)["gemini"]
    eq(agy_calls(sb), ["agy usage --json"], "single noninteractive refresh")
    eq((g["account"]["plan"], g["usage"]["credits"], len(g["usage"]["windows"])),
       ("ultra", 500, 4), "fresh plan, credits and all windows")
    assert "stale" not in g["usage"] and g["usage"]["fetched_at"] >= NOW
    assert len(sb.gemini_reqs) == 2 and all(r["auth"] == f"Bearer {GEMINI_TOKEN}" for r in sb.gemini_reqs)
    output = json.dumps(frames) + sb.last_stderr
    for private in ("CLI-PRIVATE", GEMINI_TOKEN, GEMINI_REFRESH, "fake-expired"):
        assert private not in output
    sb.collect()
    eq(agy_calls(sb), ["agy usage --json"], "valid token skips CLI")


@test("Gemini unified refresh-only login: one CLI renewal across simultaneous collectors")
def _(sb):
    from concurrent.futures import ThreadPoolExecutor
    sb.set_gemini_unified_secret(oauth_fixture(None, method="business"))
    prepare_renewal(sb, oauth_fixture(method="business"), unified=True)
    with open(os.path.join(sb.fx, "agy.delay"), "w") as f:
        f.write("0.35")
    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(lambda _: sb.collect("--stream"), range(2)))
    for frames, first, _ in results:
        assert first < 0.30 and "gemini.usage" in frames[0]["pending"]
        eq(len(last(frames)["gemini"]["usage"]["windows"]), 4, "both readers get fresh quota")
    eq(agy_calls(sb), ["agy usage --json"], "no concurrent refresh races")
    assert all(r["track"] == "business" for r in sb.gemini_reqs)


@test("Gemini 401 renews once, failed renewal backs off and retains dated same-account limits")
def _(sb):
    sb.set_gemini_secret(oauth_fixture("fake-revoked"))
    prepare_renewal(sb, oauth_fixture())
    g = last(sb.collect()[0])["gemini"]
    eq(g["usage"]["credits"], 500, "401 retry used new access token")
    eq(agy_calls(sb), ["agy usage --json"], "401 renewal count")
    eq(len(sb.gemini_reqs), 4, "one original request pair and one retry")
    os.unlink(sb.path(".cache/agent-usage/gemini-renewal.json"))
    sb.set_gemini_secret(oauth_fixture("fake-expired", -1))
    sb.gemini_reqs.clear()
    for _ in range(2):
        usage = last(sb.collect()[0])["gemini"]["usage"]
        assert "renew" in usage["error"] and "logout" not in usage["error"]
        eq(usage["stale"]["fetched_at"], g["usage"]["fetched_at"], "old reading stays dated")
    eq(len(agy_calls(sb)), 2, "failed renewal has a cooldown")
    eq(sb.gemini_reqs, [], "never send expired tokens")
    cooldown = ".cache/agent-usage/gemini-renewal.json"
    with open(sb.path(cooldown)) as f:
        saved = json.load(f)
    saved["at"] -= 61
    sb.write(cooldown, saved, 0o600)
    prepare_renewal(sb, oauth_fixture())
    usage = last(sb.collect()[0])["gemini"]["usage"]
    eq(usage["credits"], 500, "next refresh recovers when cooldown expires")
    assert "stale" not in usage


@test("Gemini keyring lock after AGY is distinct from sign-out and a changed account")
def _(sb):
    previous = last(sb.collect()[0])["gemini"]
    sb.set_gemini_secret(oauth_fixture("fake-expired", -1))
    open(os.path.join(sb.fx, "agy.lock"), "w").close()
    g = last(sb.collect("--stream")[0])["gemini"]
    eq(g["account"], previous["account"], "keep the account verified before renewal")
    assert "verify" in g["usage"]["error"] and "changed" not in g["usage"]["error"]
    eq(g["usage"]["stale"]["fetched_at"], previous["usage"]["fetched_at"], "dated matching reading")
    for name in ("agy.lock", "secret-tool.exit"):
        os.unlink(os.path.join(sb.fx, name))
    os.unlink(sb.path(".cache/agent-usage/gemini-renewal.json"))
    open(os.path.join(sb.fx, "agy.signed-out"), "w").close()
    g = last(sb.collect("--stream")[0])["gemini"]
    assert not g["account"]["logged_in"] and g["account"]["observation"] == "verified"
    assert "stale" not in g["usage"] and "changed" not in g["usage"]["error"]


@test("Gemini unchanged rejected access token is never sent a second time")
def _(sb):
    sb.set_gemini_secret(oauth_fixture("fake-revoked"))
    g = last(sb.collect()[0])["gemini"]
    assert "renew" in g["usage"]["error"]
    eq(len(sb.gemini_reqs), 2, "no retry of the rejected token")
    eq(agy_calls(sb), ["agy usage --json"], "at most one renewal")


@test("Gemini cancelling a collector stops its detached AGY subprocess")
def _(sb):
    sb.set_gemini_secret(oauth_fixture("fake-expired", -1))
    open(os.path.join(sb.fx, "agy.block"), "w").close()
    pid_file = os.path.join(sb.fx, "agy.pid")
    p = subprocess.Popen([BIN, "--stream"], env=sb.env(), stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            if os.path.exists(pid_file) and os.path.getsize(pid_file):
                break
            time.sleep(0.02)
        with open(pid_file) as f:
            pid = int(f.read())
    finally:
        p.kill()
        p.wait(timeout=2)
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        try:
            with open(f"/proc/{pid}/stat") as f:
                if f.read().split()[2] == "Z":
                    return
        except FileNotFoundError:
            return
        time.sleep(0.02)
    raise AssertionError("AGY still running after collector was cancelled")


@test("Gemini blocked renewal times out and leaves the stream usable")
def _(sb):
    sb.set_gemini_secret(oauth_fixture("fake-expired", -60))
    with open(os.path.join(sb.fx, "agy.delay"), "w") as f:
        f.write("30")
    frames, first, elapsed = sb.collect("--stream", timeout=12)
    assert first < 0.30 and elapsed < 10, (first, elapsed)
    eq(agy_calls(sb), ["agy usage --json"], "one bounded renewal")
    eq(last(frames)["pending"], [], "no hanging parts")
    assert "renew" in last(frames)["gemini"]["usage"]["error"]
    assert not sb.gemini_reqs


@test("Gemini account or track change during renewal discards previous quotas")
def _(sb):
    sb.collect()
    sb.gemini_reqs.clear()
    sb.set_gemini_secret(oauth_fixture("fake-expired", -60))
    prepare_renewal(sb, oauth_fixture(email="other@example.com"))
    frames, _, _ = sb.collect("--stream")
    g = last(frames)["gemini"]
    eq(g["account"]["email"], "other@example.com", "report current login")
    assert "changed" in g["usage"]["error"]
    assert "stale" not in g["usage"] and not g["account"]["plan"]
    sb.set_gemini_unified_secret(oauth_fixture("fake-expired", -60, email="other@example.com"))
    prepare_renewal(sb, oauth_fixture(email="other@example.com", method="business"), unified=True)
    g = last(sb.collect()[0])["gemini"]
    assert "changed" in g["usage"]["error"] and "stale" not in g["usage"]
    eq(sb.gemini_reqs, [], "no requests on behalf of a changed account")
    # Same email, previously working business login, now a consumer account.
    previous = last(sb.collect()[0])["gemini"]
    sb.set_gemini_unified_secret(oauth_fixture(email="other@example.com"))
    g = last(sb.collect("--offline")[0])["gemini"]
    assert previous["account"]["account_id"] != g["account"]["account_id"]
    assert not g["account"]["plan"] and "stale" not in g["usage"]


@test("Gemini offline, disabled, API key, signed out, 403 and 429 never run AGY")
def _(sb):
    for code in (403, 429, 503):
        sb.gemini_cfg["status"] = code
        sb.collect()
    sb.set_gemini_secret(oauth_fixture("fake-expired", -60))
    sb.collect("--offline")
    sb.write(".config/ai-tracker/config.json", {"gemini_live_limits": False})
    sb.collect()
    sb.write(".config/ai-tracker/config.json", {"gemini_live_limits": True})
    sb.write(".gemini/antigravity-cli/settings.json", {"modelProvider": "gemini"})
    sb.collect(GEMINI_API_KEY="AIzaSyFakeKey")
    sb.set_gemini_secret(None)
    sb.collect()
    eq(agy_calls(sb), [], "no AGY call")


@test("Gemini quota summary: 400 project retry, 403/404/empty fallbacks, and global 403 short-circuit")
def _(sb):
    # 1) 400 on summary retries once with loadCodeAssist project ID
    sb.gemini_cfg["path_status"] = {"/v1internal:retrieveUserQuotaSummary": 400}
    sb.gemini_cfg["accept_project_retry"] = True
    g = last(sb.collect()[0])["gemini"]
    eq(len(g["usage"]["windows"]), 4, "summary retry with project succeeded")
    summary_bodies = [json.loads(r["body"]) for r in sb.gemini_reqs if r["path"] == "/v1internal:retrieveUserQuotaSummary"]
    eq(summary_bodies, [{}, {"project": "proj-fake-1"}], "summary retried with loadCodeAssist project")

    # 2) 403 and 404 on summary (with healthy loadCodeAssist) fall back to retrieveUserQuota
    sb.gemini_cfg["accept_project_retry"] = False
    for code in (403, 404):
        sb.gemini_reqs.clear()
        sb.gemini_cfg["path_status"] = {"/v1internal:retrieveUserQuotaSummary": code}
        g_fb = last(sb.collect()[0])["gemini"]
        eq([(w["label"], w["pct"]) for w in g_fb["usage"]["windows"]],
           [("5-hour · Gemini", 22.0), ("5-hour · Claude & GPT", 35.0)],
           f"fallback retrieveUserQuota windows on {code}")
        assert "/v1internal:retrieveUserQuota" in [r["path"] for r in sb.gemini_reqs], sb.gemini_reqs

    # 3) Empty 200 {} summary falls back to retrieveUserQuota, and surfaces transient fallback errors
    sb.gemini_reqs.clear()
    sb.gemini_cfg["path_status"] = {}
    sb.gemini_cfg["retrieveUserQuotaSummary"] = {}
    g_empty = last(sb.collect()[0])["gemini"]
    eq([(w["label"], w["pct"]) for w in g_empty["usage"]["windows"]],
       [("5-hour · Gemini", 22.0), ("5-hour · Claude & GPT", 35.0)],
       "empty summary falls back to retrieveUserQuota")
    sb.gemini_cfg["path_status"] = {"/v1internal:retrieveUserQuota": 503}
    g_err = last(sb.collect()[0])["gemini"]
    assert "HTTP 503" in g_err["usage"].get("error", ""), g_err["usage"]
    eq(len(g_err["usage"]["stale"]["windows"]), 2, "stale cache preserved on empty-summary fallback 503")

    # 4) Global 403 (loadCodeAssist + summary both rejected) short-circuits without calling retrieveUserQuota
    sb.gemini_reqs.clear()
    sb.gemini_cfg.clear()
    sb.gemini_cfg["status"] = 403
    g_403 = last(sb.collect()[0])["gemini"]
    assert "rejected" in g_403["usage"].get("error", ""), g_403["usage"]
    assert "/v1internal:retrieveUserQuota" not in [r["path"] for r in sb.gemini_reqs], sb.gemini_reqs


@test("Gemini API key mode: logged in as apikey, empty windows, no keyring or Cloud Code calls")
def _(sb):
    sb.write(".gemini/antigravity-cli/settings.json", {"modelProvider": "gemini"})
    g = last(sb.collect(GEMINI_API_KEY="AIzaSyFakeKey")[0])["gemini"]
    eq(g["account"], {"logged_in": True, "email": None, "plan": None, "auth_method": "apikey", "observation": "verified"}, "apikey account")
    eq(g["usage"], {"windows": [], "credits": None}, "apikey usage")
    eq(sb.gemini_reqs, [], "no HTTP requests in apikey mode")
    assert not any(c.startswith("secret-tool ") for c in sb.calls_log()), "ran secret-tool in apikey mode"


@test("Gemini stale fallback when quota endpoint rate-limits or --offline, keeping plan")
def _(sb):
    sb.collect()  # populate gemini-usage-last.json and last-snapshot.json
    sb.gemini_cfg["status"] = 429
    g429 = last(sb.collect()[0])["gemini"]
    assert "rate-limiting" in g429["usage"].get("error", ""), g429["usage"]
    eq(g429["usage"]["stale"]["credits"], 500, "stale credits on 429")
    eq(len(g429["usage"]["stale"]["windows"]), 4, "stale windows on 429")
    eq(g429["account"]["plan"], "ultra", "account plan preserved on 429")

    os.unlink(sb.path(".cache/agent-usage/last-snapshot.json"))
    goff = last(sb.collect("--offline")[0])["gemini"]
    assert "offline" in goff["usage"].get("error", ""), goff["usage"]
    eq(goff["account"]["plan"], "ultra", "account plan restored from stale usage when offline")

    # Switching to a different Google account must never leak the previous account's stale limits or plan
    sb.set_gemini_secret({
        "token": {
            "access_token": GEMINI_TOKEN,
            "refresh_token": GEMINI_REFRESH,
            "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
        },
        "auth_method": "consumer",
        "id_token_email": "other-user@example.com",
    })
    gother = last(sb.collect("--offline")[0])["gemini"]
    eq(gother["account"]["email"], "other-user@example.com", "switched gemini email")
    eq(gother["account"]["plan"], None, "previous account plan not leaked on switch")
    assert "stale" not in gother["usage"], gother["usage"]


@test("Gemini live limits opt-out: calm 'off' marker and zero Cloud Code requests")
def _(sb):
    sb.write(".config/ai-tracker/config.json", {"gemini_live_limits": False})
    g = last(sb.collect()[0])["gemini"]
    eq(g["usage"], {"off": True}, "gemini usage off")
    eq(sb.gemini_reqs, [], "no HTTP requests when gemini_live_limits is false")


@test("Gemini tokens today: transcript.jsonl counted, transcript_full.jsonl ignored, step_index deduped per file")
def _(sb):
    t = last(sb.collect()[0])["gemini"]["tokens"]
    eq((t["today_uncached_input"], t["today_output"], t["today_total"]),
       (300, 100, 300 + 100 + 100 + 1700), "gemini tokens")


@test("signed out of Claude Code and Gemini: reported as signed out without leaking stale limits")
def _(sb):
    sb.collect()  # populate gemini-usage-last.json first
    sb.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
    sb.write(".cache/agent-usage/claude-usage-last.json",
             {"windows": [{"label": "Weekly", "pct": 32.0, "resets_at": NOW + 86400}], "fetched_at": NOW - 60}, 0o600)
    os.unlink(sb.path(".claude/.credentials.json"))
    sb.set_gemini_secret(None)
    w = last(sb.collect()[0])
    eq(w["claude"]["account"]["logged_in"], False, "claude logged in")
    assert "stale" not in w["claude"]["usage"], w["claude"]["usage"]
    eq(w["gemini"]["account"]["logged_in"], False, "gemini logged in")
    assert "Not signed in" in w["gemini"]["usage"].get("error", ""), w["gemini"]["usage"]
    assert "stale" not in w["gemini"]["usage"], w["gemini"]["usage"]


@test("read-only: only `systemctl show`, `journalctl` and `secret-tool lookup` reads")
def _(sb):
    sb.collect("--stream")
    calls = sb.calls_log()
    bad = [
        c for c in calls
        if not (
            c.startswith("systemctl --user show rex.service rex.socket -p ")
            or c == "secret-tool lookup service gemini username antigravity"
            or c == "secret-tool lookup service gemini username antigravity-unified"
        )
    ]
    eq(bad, [], "unexpected commands")
    codex = open(sb.codex_log).read()
    assert "account/usage/read" in codex, "the fake Codex CLI saw no calls"
    assert "UNEXPECTED" not in codex, codex
    methods = set(codex.split())
    assert methods <= {"initialize", "account/read", "account/rateLimits/read", "account/usage/read"}, methods


@test("secrets: login tokens never reach the output or the cache; cache is private (0700/0600)")
def _(sb):
    frames, _, _ = sb.collect("--stream")
    blob = json.dumps(frames)
    for secret in (TOKEN, REFRESH, GEMINI_TOKEN, GEMINI_REFRESH):
        assert secret not in blob, f"secret leaked in output: {secret}"
    cache = sb.path(".cache/agent-usage")
    eq(stat.S_IMODE(os.stat(cache).st_mode), 0o700, "cache dir mode")
    for name in os.listdir(cache):
        p = os.path.join(cache, name)
        eq(stat.S_IMODE(os.stat(p).st_mode), 0o600, f"{name} mode")
        with open(p, "rb") as f:
            data = f.read()
        for secret in (TOKEN, REFRESH, GEMINI_TOKEN, GEMINI_REFRESH):
            assert secret.encode() not in data, f"secret in {name}: {secret}"


@test("saved snapshot: the last complete run is saved for the widget's instant first open")
def _(sb):
    frames, _, _ = sb.collect("--stream")
    snap = json.load(open(sb.path(".cache/agent-usage/last-snapshot.json")))
    eq(snap["claude"]["account"]["email"], "user@example.com", "saved claude account")
    eq((snap["gemini"]["account"]["email"], snap["gemini"]["account"]["plan"]),
       ("gemini-user@example.com", "ultra"), "saved gemini account")
    eq(snap["codex"], frames[-1]["codex"], "saved Codex data")


@test("reuse saved quotas only after identity resolves")
def _(sb):
    sb.collect("--stream")
    sb.set_codex({"slow": {"account/usage/read": 1.5}})
    sb.gemini_cfg["delay"] = 0.4
    frames, _, _ = sb.collect("--stream")
    assert "codex.tokens" in frames[0]["pending"], frames[0]["pending"]
    assert "gemini.usage" in frames[0]["pending"], frames[0]["pending"]
    for f in frames:
        for provider in ("codex","gemini"):
            if provider+".account" in f["pending"]:
                assert f[provider]["usage"] is None
    codex = next(f["codex"] for f in frames if "codex.account" not in f["pending"] and "codex.tokens" in f["pending"])
    eq(codex["tokens"]["lifetime"], 1_840_000_000, "verified Codex placeholder")
    gemini = next(f["gemini"] for f in frames if "gemini.account" not in f["pending"] and "gemini.usage" in f["pending"])
    eq(gemini["account"]["plan"], "ultra", "verified Gemini plan")
    eq(gemini["usage"]["credits"], 500, "verified Gemini credits")


@test("plain mode (no --stream): one complete JSON object, same data")
def _(sb):
    frames, _, _ = sb.collect()
    eq(len(frames), 1, "objects printed")
    assert "pending" not in frames[0] or frames[0]["pending"] == [], frames[0].get("pending")
    eq(frames[0]["codex"]["account"]["email"], "codex-user@example.com", "codex account")
    eq(frames[0]["gemini"]["account"]["email"], "gemini-user@example.com", "gemini account")


@test("Rex absent: reports installed=false and never touches a socket")
def _(sb):
    srv = sb.start_rex({"session_count": 3})
    r = last(sb.collect("--offline")[0])["rex"]
    eq(r, {"installed": False, "observation": "off"}, "rex absent")
    eq(srv.connections, 0, "socket connects when rex absent")


@test("Rex zero-activation invariant: rex/server.sock is NEVER touched while rex.socket is active (running -> standby/starting/stopping/stopped/failed)")
def _(sb):
    exe = sb.path(".local/bin/rex")
    proc = sb.spawn(exe, "server", "run", "--tailscale", "--tailscale-hostname", "rex-fedora")
    cg_root = os.path.join(sb.root, "cgroup")
    cg_rel = "/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service"
    for sub in ("server", "terminal-01a", "terminal-02b"):
        os.makedirs(os.path.join(cg_root, cg_rel.lstrip("/"), sub))
    act_srv = sb.start_rex({"session_count": 9})

    # Even while running under rex.socket without --extra-listen: passive unit + cgroup data only, zero activation-socket connects!
    sb.units(rex="running", rex_pid=proc.pid, rex_cg=cg_rel)
    r_run = last(sb.collect("--offline", AGENT_USAGE_CGROUP_ROOT=cg_root)[0])["rex"]
    eq((r_run["installed"], r_run["state"], r_run["sessions"], r_run["terminals"], r_run["socket_active"]),
       (True, "running", None, 2, True), "passive running under rex.socket")
    eq(r_run["tailscale"]["configured"], True, "tailscale configured from cmdline")

    # Stop the stand-in server process, then transition across every non-running state with the
    # activation socket still present: zero connections across the entire transition!
    os.killpg(proc.pid, signal.SIGTERM)
    proc.wait()
    for st in ("standby", "starting", "stopping", "stopped", "failed", "restarting"):
        sb.units(rex=st, rex_restarts=2 if st in ("failed", "restarting") else 0,
                 rex_result="exit-code" if st == "failed" else "success")
        r = last(sb.collect("--offline")[0])["rex"]
        eq((r["installed"], r["state"]), (True, st), f"rex {st}")
        eq(r["sessions"], None, f"sessions in {st}")
    eq(act_srv.connections, 0, "must NEVER connect to activation rex/server.sock")


@test("Rex running: dedicated --extra-listen under rex.socket AND service-only/masked modes work cleanly")
def _(sb):
    exe = sb.path(".local/bin/rex")
    proc = sb.spawn(exe, "server", "run", "--log-format", "text", "--tailscale", "--tailscale-hostname", "rex-fedora",
                    "--extra-listen", "unix://%t/rex/status.sock")
    cg_root = os.path.join(sb.root, "cgroup")
    cg_rel = "/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service"
    for sub in ("server", "terminal-01a", "terminal-02b"):
        os.makedirs(os.path.join(cg_root, cg_rel.lstrip("/"), sub))
    act_srv = sb.start_rex({"session_count": 99}, rel="rex/server.sock")
    extra_srv = sb.start_rex({
        "session_count": 2,
        "started_at": iso(NOW - 3600),
        "tailscale": {
            "state": "running",
            "dns_name": "rex-fedora.tail624f02.ts.net.",
            "https": {"state": "available", "url": "https://rex-fedora.tail624f02.ts.net"},
        },
    }, rel="rex/status.sock")
    sb.units(
        rex="running",
        rex_pid=proc.pid,
        rex_cg=cg_rel,
        rex_exec=f"{{ path={exe} ; argv[]={exe} server run --tailscale --tailscale-hostname rex-fedora --extra-listen unix://%t/rex/status.sock ; ignore_errors=no }}",
    )
    t0 = time.monotonic()
    r = last(sb.collect("--offline", AGENT_USAGE_CGROUP_ROOT=cg_root)[0])["rex"]
    elapsed = time.monotonic() - t0
    assert elapsed < 0.4, f"extra-listen RPC took too long: {elapsed:.3f}s"
    eq((r["installed"], r["state"], r["sessions"], r["terminals"], r["update_pending"], r["enabled"], r["socket_usable"]),
       (True, "running", 2, 2, False, "socket", True), "rex running via extra-listen")
    eq(r["tailscale"], {
        "configured": True,
        "state": "ready",
        "hostname": "rex-fedora",
        "https_url": "https://rex-fedora.tail624f02.ts.net",
        "login_url": None,
    }, "rex tailscale")
    eq(act_srv.connections, 0, "activation socket never touched when extra-listen used")
    eq(extra_srv.methods, ["server.status"], "strictly read-only server.status RPC on extra-listen")

    # Replacing/unlinking the running binary triggers update_pending=true
    os.unlink(exe)
    r2 = last(sb.collect("--offline", AGENT_USAGE_CGROUP_ROOT=cg_root)[0])["rex"]
    eq(r2["update_pending"], True, "update_pending after binary replaced")

    # Service-only install (rex.socket disabled & inactive): never probes server.sock while rex.socket is usable!
    sb.units(rex="stopped", rex_socket_active=False, rex_socket_file_state="disabled", rex_svc_file_state="enabled")
    r_svc = last(sb.collect("--offline")[0])["rex"]
    eq((r_svc["enabled"], r_svc["persists"], r_svc["socket_usable"], r_svc["socket_active"]),
       ("service", True, True, False), "service-only mode")

    # Runtime-enabled socket reports enabled=socket with persists=False
    sb.units(rex="stopped", rex_socket_active=False, rex_socket_file_state="enabled-runtime", rex_svc_file_state="static")
    r_rt = last(sb.collect("--offline")[0])["rex"]
    eq((r_rt["enabled"], r_rt["persists"], r_rt["socket_usable"]), ("socket", False, True), "enabled-runtime mode")

    # Masked socket: socket_usable=False
    sb.units(rex="stopped", rex_socket_active=False, rex_socket_file_state="masked", rex_svc_file_state="enabled")
    r_mask = last(sb.collect("--offline")[0])["rex"]
    eq((r_mask["enabled"], r_mask["persists"], r_mask["socket_usable"], r_mask["socket_active"]),
       ("service", True, False, False), "masked socket")


@test("Rex multi-line Listen= with spaces and /proc cmdline precedence for spaced --extra-listen")
def _(sb):
    # 1) Earlier custom Listen= entry with spaces is never probed
    custom_rel = "rex/custom listener.sock"
    custom_path = os.path.join(sb.run, custom_rel)
    exe = sb.path(".local/bin/rex")
    proc = sb.spawn(exe, "server", "run", "--extra-listen", f"unix://{custom_path}")
    custom_srv = sb.start_rex({"session_count": 7}, rel=custom_rel)
    sb.units(
        rex="running",
        rex_pid=proc.pid,
        rex_listen=[
            f"{custom_path} (Stream)",
            f"{os.path.join(sb.run, 'rex/server.sock')} (Stream)",
        ],
    )
    r = last(sb.collect("--offline")[0])["rex"]
    eq(r["sessions"], None, "extra-listen matching earlier Listen= entry rejected")
    eq(custom_srv.connections, 0, "earlier activation listener never touched")

    # 2) Separate spaced --extra-listen succeeds from /proc/<pid>/cmdline even when ExecStart has spaces
    os.killpg(proc.pid, signal.SIGTERM)
    proc.wait()
    spaced_rel = "rex/my status/ro.sock"
    spaced_path = os.path.join(sb.run, spaced_rel)
    proc2 = sb.spawn(exe, "server", "run", "--extra-listen", f"unix://{spaced_path}")
    spaced_srv = sb.start_rex({"session_count": 2}, rel=spaced_rel)
    sb.units(
        rex="running",
        rex_pid=proc2.pid,
        rex_exec=f"{{ path={exe} ; argv[]={exe} server run --extra-listen unix://{spaced_path} ; ignore_errors=no }}",
    )
    r2 = last(sb.collect("--offline")[0])["rex"]
    eq(r2["sessions"], 2, "spaced --extra-listen resolved intact from /proc cmdline")
    eq(spaced_srv.methods, ["server.status"], "probed spaced extra listener")


@test("Rex missing/incomplete systemctl socket record: never probes server.sock or unverified --extra-listen")
def _(sb):
    exe = sb.path(".local/bin/rex")
    extra_rel = "rex/custom.sock"
    extra_path = os.path.join(sb.run, extra_rel)
    proc = sb.spawn(exe, "server", "run", "--extra-listen", f"unix://{extra_path}")
    srv_def = sb.start_rex({"session_count": 5}, rel="rex/server.sock")
    srv_extra = sb.start_rex({"session_count": 6}, rel=extra_rel)

    # 1) Empty units.txt (failed systemctl show): neither server.sock nor --extra-listen is probed!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write("")
    r = last(sb.collect("--offline")[0])["rex"]
    eq(r["state"], "adhoc", "adhoc process detected")
    eq(r["sessions"], None, "no speculative RPC when socket state unknown")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects on empty units.txt")

    # 2) LoadState=masked with missing ActiveState: still never probes without explicit ActiveState=inactive!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
            "Id=rex.socket\nLoadState=masked\nUnitFileState=masked\n"
        )
    r2 = last(sb.collect("--offline")[0])["rex"]
    eq(r2["sessions"], None, "masked socket with missing ActiveState stays passive")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects when masked inactivity unconfirmed")

    # 3) LoadState=not-found while ActiveState=active/listening: reported listener vetoes server.sock!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
            "Id=rex.socket\nLoadState=not-found\nActiveState=active\nSubState=listening\n"
        )
    r3 = last(sb.collect("--offline")[0])["rex"]
    eq(r3["sessions"], None, "not-found but active/listening socket vetoes probe")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects when not-found socket is listening")

    # 4) Running process already declares --extra-listen but socket file is missing: reports unavailable (not unprobed!)
    os.killpg(proc.pid, signal.SIGTERM)
    proc.wait()
    proc_missing = sb.spawn(exe, "server", "run", "--tailscale", "--extra-listen", f"unix://{os.path.join(sb.run, 'rex/missing.sock')}")
    sb.units(rex="running", rex_pid=proc_missing.pid)
    r4 = last(sb.collect("--offline")[0])["rex"]
    eq(r4["tailscale"]["state"], "unavailable", "declared-but-missing --extra-listen reports unavailable, not unprobed")

    # 5) Running process declares --extra-listen aliasing server.sock (symlink): zero connects AND reports unavailable!
    alias_sock = os.path.join(sb.run, "rex/alias.sock")
    os.symlink(os.path.join(sb.run, "rex/server.sock"), alias_sock)
    os.killpg(proc_missing.pid, signal.SIGTERM)
    proc_missing.wait()
    proc_alias = sb.spawn(exe, "server", "run", "--tailscale", "--extra-listen", f"unix://{alias_sock}")
    sb.units(rex="running", rex_pid=proc_alias.pid)
    r5 = last(sb.collect("--offline")[0])["rex"]
    eq(r5["tailscale"]["state"], "unavailable", "aliased --extra-listen reports unavailable, not unprobed")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects when --extra-listen aliases server.sock")

    # 6) Partial systemctl response (exit 0 with active/listening rex.socket but rex.service omitted):
    #    - With a manual Rex process running -> reports "adhoc" (never "standby"!) and 0 socket connects.
    #    - With no manual Rex process -> reports unreadable (never "standby"!) and 0 socket connects.
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.socket\nLoadState=loaded\nActiveState=active\nSubState=listening\n"
            f"UnitFileState=enabled\nListen={os.path.join(sb.run, 'rex/server.sock')} (Stream)\n"
        )
    r6_adhoc = last(sb.collect("--offline")[0])["rex"]
    eq(r6_adhoc["state"], "adhoc", "omitted rex.service + manual Rex + active socket reports adhoc, never standby")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects on omitted rex.service + adhoc")

    # 6b) rex.service LoadState=loaded + ActiveState=active with SubState omitted + active rex.socket:
    #     must report "running" (never fall through to "standby" / one-click Stop)!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            "Id=rex.service\nLoadState=loaded\nActiveState=active\n\n"
            f"Id=rex.socket\nLoadState=loaded\nActiveState=active\nSubState=listening\n"
            f"UnitFileState=enabled\nListen={os.path.join(sb.run, 'rex/server.sock')} (Stream)\n"
        )
    r6_nosub = last(sb.collect("--offline")[0])["rex"]
    eq(r6_nosub["state"], "running", "active rex.service with omitted SubState reports running, never standby")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects on active service with omitted SubState")

    # 6c) Omitted rex.service + active rex.socket with NO manual Rex process -> unreadable!
    os.killpg(proc_alias.pid, signal.SIGTERM)
    proc_alias.wait()
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.socket\nLoadState=loaded\nActiveState=active\nSubState=listening\n"
            f"UnitFileState=enabled\nListen={os.path.join(sb.run, 'rex/server.sock')} (Stream)\n"
        )
    r6a = last(sb.collect("--offline")[0])["rex"]
    eq(r6a, {"installed": None, "state": "unreadable", "observation": "unavailable"}, "omitted rex.service reports unreadable, never standby")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects on omitted rex.service")

    # 7) Unreachable user systemd bus (`systemctl --user show` exits 1, no ad-hoc Rex process):
    #    must emit {"installed": None, "state": "unreadable"}, NEVER confirmed absence {"installed": False}!
    sb._script("systemctl", "#!/bin/sh\nexit 1\n")
    r6 = last(sb.collect("--offline")[0])["rex"]
    eq(r6, {"installed": None, "state": "unreadable", "observation": "unavailable"}, "failed systemctl show reports unreadable, not absent")
    eq((srv_def.connections, srv_extra.connections), (0, 0), "zero connects on failed systemctl show")


@test("Rex needs_login: login_url shown live and redacted before writing last-snapshot.json")
def _(sb):
    exe = sb.path(".local/bin/rex")
    proc = sb.spawn(exe, "server", "run", "--tailscale")
    sb.start_rex({
        "session_count": 1,
        "tailscale": {
            "state": "needs_login",
            "auth_url": "https://login.tailscale.com/a/secret12345",
        },
    })
    # Masked rex.socket (cannot be socket-activated): Rex owns server.sock directly.
    sb.units(rex="running", rex_pid=proc.pid, rex_socket_active=False, rex_socket_file_state="masked", rex_svc_file_state="enabled")
    r = last(sb.collect("--stream")[0])["rex"]
    eq(r["tailscale"]["state"], "needs_login", "tailscale needs_login")
    eq(r["tailscale"]["login_url"], "https://login.tailscale.com/a/secret12345", "live login_url")
    snap = json.load(open(sb.path(".cache/agent-usage/last-snapshot.json")))
    eq(snap["rex"]["tailscale"]["login_url"], None, "login_url redacted from cache")
    assert "secret12345" not in open(sb.path(".cache/agent-usage/last-snapshot.json")).read(), "secret leaked to cache"


@test("Rex latency ceiling: stalled Unix listener and delayed login journal never stall Frame 1")
def _(sb):
    exe = sb.path(".local/bin/rex")
    proc = sb.spawn(exe, "server", "run", "--tailscale")
    # 1) Stalled Unix listener (binds & listens, never responds): bounded by 50 ms RPC deadline
    sock_path = os.path.join(sb.run, "rex/server.sock")
    os.makedirs(os.path.dirname(sock_path), exist_ok=True)
    stalled = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    stalled.bind(sock_path)
    stalled.listen(4)
    try:
        sb.units(rex="running", rex_pid=proc.pid, rex_socket_active=False, rex_socket_file_state="masked", rex_svc_file_state="enabled")
        # Frame 1 may precede even the passive Rex check.
        frames, first, total = sb.collect("--stream", "--offline")
        assert len(frames) >= 2, f"expected passive Frame 1 before stalled rex.live: got {len(frames)} frame(s)"
        assert first < 0.05, f"stalled rex.live delayed Frame 1: {first:.3f}s"
        assert total < 0.35, f"stalled Rex socket delayed collector: {total:.3f}s"
        passive = next(fr for fr in frames if "rex.passive" not in fr["pending"] and "rex.live" in fr["pending"])
        eq(passive["rex"]["tailscale"]["state"], "checking", "passive result while live probe is in flight")
        eq(frames[-1]["rex"]["sessions"], None, "stalled RPC degrades cleanly")
        eq(frames[-1]["rex"]["tailscale"]["state"], "unavailable", "failed RPC reports unavailable, not unprobed")
    finally:
        stalled.close()
        if os.path.exists(sock_path):
            os.unlink(sock_path)

    # 2) Delayed rex.service journal on needs_login without auth_url: Frame 1 streams passive Rex early; journal capped at 120 ms
    sb.start_rex({"session_count": 1, "tailscale": {"state": "needs_login"}})
    with open(os.path.join(sb.fx, "rex.service.delay"), "w") as f:
        f.write("2\n")
    frames, first, total = sb.collect("--stream", "--offline")
    assert first < 0.25, f"delayed rex journal blocked Frame 1: {first:.3f}s"
    assert total < 0.5, f"delayed rex journal blocked collector: {total:.3f}s"
    eq(frames[-1]["rex"]["tailscale"]["state"], "needs_login", "state preserved on journal timeout")
    eq(frames[-1]["rex"]["tailscale"]["login_url"], None, "login_url null on journal timeout")


@test("Rex ad-hoc: manual rex server run detected when systemd units are absent")
def _(sb):
    exe = sb.path(".local/bin/rex")
    sb.spawn(exe, "server", "run")
    srv = sb.start_rex({"session_count": 1, "tailscale": {"state": "disabled"}})
    sb.units(rex="absent")
    r = last(sb.collect("--offline")[0])["rex"]
    eq((r["installed"], r["state"], r["sessions"]), (True, "adhoc", 1), "rex adhoc")
    eq(srv.methods, ["server.status"], "adhoc probed server.status")


@test("CLI flags: --help and --version exit instantly; --stream --pretty forces compact NDJSON")
def _(sb):
    for flag, needle in (("--help", "Usage: agent-usage"), ("--version", "agent-usage ")):
        t0 = time.monotonic()
        res = subprocess.run([BIN, flag], capture_output=True, text=True, env=sb.env(), timeout=5)
        dt = time.monotonic() - t0
        eq(res.returncode, 0, f"{flag} exit code")
        assert needle in res.stdout, res.stdout
        assert dt < 0.05, f"{flag} took {dt:.3f}s"
    eq(sb.calls_log(), [], "--help/--version must not invoke external commands")

    for flags in (("--stream", "--pretty"), ("--pretty", "--stream")):
        lines, _, _ = sb.collect(*flags, raw_lines=True)
        assert len(lines) >= 1, f"no lines for {flags}"
        parsed = [json.loads(l) for l in lines]
        eq(parsed[-1]["pending"], [], f"final pending for {flags}")

    # Standalone --pretty emits multiline pretty JSON
    res_p = subprocess.run([BIN, "--pretty", "--offline"], capture_output=True, text=True, env=sb.env(), timeout=10)
    eq(res_p.returncode, 0, "--pretty exit code")
    assert res_p.stdout.count("\n") > 10, "standalone --pretty should emit multiline JSON"
    assert isinstance(json.loads(res_p.stdout), dict)


@test("Gemini HTTP security: 302 redirects are NEVER followed and real OAuth tokens refuse loopback/foreign URLs")
def _(sb):
    sink_hits = []

    class SinkHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_a):
            pass

        def do_POST(self):
            sink_hits.append(self.headers.get("Authorization", ""))
            self.send_response(200)
            self.end_headers()

        def do_GET(self):
            sink_hits.append(self.headers.get("Authorization", ""))
            self.send_response(200)
            self.end_headers()

    sink = http.server.ThreadingHTTPServer(("127.0.0.1", 0), SinkHandler)
    sink_port = sink.server_address[1]
    threading.Thread(target=sink.serve_forever, daemon=True).start()
    try:
        # 1) 302 redirect target must receive ZERO requests
        sb.gemini_cfg["redirect_to"] = f"http://127.0.0.1:{sink_port}/steal"
        g = last(sb.collect()[0])["gemini"]
        assert "redirect" in g["usage"].get("error", "").lower(), g["usage"]
        eq(sink_hits, [], "302 redirect must NEVER be followed")

        # 2) Real Google OAuth token (ya29.*) paired with loopback override must send ZERO requests!
        sb.gemini_cfg.clear()
        sb.gemini_reqs.clear()
        sb.set_gemini_secret({
            "token": {
                "access_token": "ya29.real_production_oauth_token_must_not_hit_loopback",
                "refresh_token": GEMINI_REFRESH,
                "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
            },
            "auth_method": "consumer",
            "id_token_email": "prod@example.com",
        })
        g_prod = last(sb.collect()[0])["gemini"]
        assert "error" in g_prod["usage"], g_prod["usage"]
        eq(sb.gemini_reqs, [], "real ya29.* token must NEVER be sent to loopback override")

        # 3) Foreign HTTPS host must send ZERO requests
        g_evil = last(sb.collect(AGENT_USAGE_GEMINI_URL="https://evil.example.com")[0])["gemini"]
        assert "Invalid Gemini endpoint" in g_evil["usage"].get("error", ""), g_evil["usage"]
        eq(sb.gemini_reqs, [], "foreign HTTPS host must receive zero requests")
    finally:
        sink.shutdown()
        sink.server_close()


@test("cross-account isolation: Frame 1 never flashes Account A values after switching to Account B or signing out")
def _(sb):
    # Populate last-snapshot.json + last-good caches under Account A
    sb.collect("--stream")

    # Switch Gemini to Account B with delayed quota, and Codex to Account B with delayed usage
    sb.set_gemini_secret({
        "token": {
            "access_token": GEMINI_TOKEN,
            "refresh_token": GEMINI_REFRESH,
            "expiry": time.strftime("%Y-%m-%dT%H:%M:%S.000000000Z", time.gmtime(NOW + 3600)),
        },
        "auth_method": "consumer",
        "id_token_email": "gemini-b@example.com",
    })
    sb.gemini_cfg["delay"] = 0.35
    sb.gemini_cfg["loadCodeAssist"] = {"currentTier": {"id": "free-tier", "name": "Free"}}
    sb.set_codex({
        "account": {"email": "codex-b@example.com", "planType": "pro", "type": "chatgpt"},
        "slow": {"account/usage/read": 0.45, "account/rateLimits/read": 0.35},
        "lifetimeTokens": 42_000,
    })

    frames, _, _ = sb.collect("--stream")
    assert len(frames) >= 2, f"expected streamed frames, got {len(frames)}"
    for i, fr in enumerate(frames):
        # Account A had Gemini plan='ultra' & credits=500, and Codex lifetime=1_840_000_000.
        assert (fr["gemini"]["account"] or {}).get("plan") != "ultra", f"frame {i} leaked Account A Gemini plan: {fr['gemini']}"
        if isinstance(fr["gemini"]["usage"], dict):
            assert fr["gemini"]["usage"].get("credits") != 500, f"frame {i} leaked Account A Gemini credits"
        if isinstance(fr["codex"]["tokens"], dict):
            assert fr["codex"]["tokens"].get("lifetime") != 1_840_000_000, f"frame {i} leaked Account A Codex lifetime"
    eq(frames[-1]["gemini"]["account"]["email"], "gemini-b@example.com", "final gemini B email")
    eq(frames[-1]["codex"]["account"]["email"], "codex-b@example.com", "final codex B email")
    eq(frames[-1]["codex"]["tokens"]["lifetime"], 42_000, "final codex B lifetime")

    # Now sign out of Codex & Gemini completely -> ZERO previous-account OR default RPC values in ANY frame!
    sb.set_gemini_secret(None)
    # fake_codex.py STILL returns default lifetimeTokens=1_840_000_000 & rateLimits=[7, 11] when account=None!
    sb.set_codex({"account": None, "slow": {"account/usage/read": 0.3}})
    frames_out, _, _ = sb.collect("--stream")
    for i, fr in enumerate(frames_out):
        assert fr["codex"]["tokens"] is None, f"logout frame {i} leaked Codex tokens: {fr['codex']['tokens']}"
        if isinstance(fr["codex"]["usage"], dict):
            assert "windows" not in fr["codex"]["usage"], f"logout frame {i} leaked Codex limits: {fr['codex']['usage']}"
            assert "stale" not in fr["codex"]["usage"], f"logout frame {i} leaked Codex stale: {fr['codex']['usage']}"
        if isinstance(fr["gemini"]["usage"], dict):
            assert "stale" not in fr["gemini"]["usage"], f"logout frame {i} leaked Gemini stale"
    snap_out = json.load(open(sb.path(".cache/agent-usage/last-snapshot.json")))
    assert snap_out["codex"]["tokens"] is None, f"saved snapshot leaked Codex tokens on logout: {snap_out['codex']['tokens']}"
    assert "windows" not in (snap_out["codex"]["usage"] or {}), f"saved snapshot leaked Codex limits on logout"


@test("Claude cross-account isolation (R2-01): CLI fallback Account B and failed auth never attach Account A OAuth usage")
def _(sb):
    sb.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
    # Seed Account A's typed last-good usage cache + Account A's .credentials.json/.claude.json
    sb.write(".cache/agent-usage/claude-usage-last.json", {
        "_account": "user@example.com",
        "_account_kind": "email",
        "account_email": "user@example.com",
        "windows": [{"label": "Weekly", "pct": 32.0, "resets_at": NOW + 86400}],
        "extra_usage": None,
        "fetched_at": NOW - 60,
    }, 0o600)
    # Populate snapshot under Account A first
    sb.collect("--stream", "--offline")

    # 1) CLI fallback resolves Account B (bob@example.com) while local .credentials.json still belongs to Account A!
    sb._script("claude", """#!/bin/sh
case "$*" in
  "auth status --json")
    echo '{"loggedIn": true, "email": "bob@example.com", "subscriptionType": "pro", "authMethod": "claude.ai"}' ;;
  *) exit 1 ;;
esac
""")
    frames_b, _, _ = sb.collect("--stream", "--offline", CLAUDE_CODE_USE_CUSTOM="1")
    for i, fr in enumerate(frames_b):
        blob = json.dumps(fr["claude"]["usage"])
        assert "32.0" not in blob and "user@example.com" not in blob, f"frame {i} leaked Account A Claude usage to Bob: {fr['claude']}"
    eq(frames_b[-1]["claude"]["account"]["email"], "bob@example.com", "active Claude CLI fallback email")
    assert "stale" not in (frames_b[-1]["claude"]["usage"] or {}), frames_b[-1]["claude"]["usage"]
    assert "windows" not in (frames_b[-1]["claude"]["usage"] or {}), frames_b[-1]["claude"]["usage"]

    # 2) Failed CLI auth detection -> observation=unavailable and ZERO Account A usage/stale!
    sb._script("claude", "#!/bin/sh\nexit 1\n")
    frames_fail, _, _ = sb.collect("--stream", "--offline", CLAUDE_CODE_USE_CUSTOM="1")
    for i, fr in enumerate(frames_fail):
        blob = json.dumps(fr["claude"]["usage"])
        assert "32.0" not in blob and "user@example.com" not in blob, f"frame {i} leaked Account A on failed auth: {fr['claude']}"
    eq(frames_fail[-1]["claude"]["account"]["observation"], "unavailable", "failed auth marked unavailable")
    assert "stale" not in (frames_fail[-1]["claude"]["usage"] or {}), frames_fail[-1]["claude"]["usage"]


@test("delayed local probes (R2-06): 2s secret-tool/systemctl/proc/tokens ALL emit Frame 1 <= 100 ms")
def _(sb):
    sb.collect("--stream")  # warm snapshot first

    def assert_fast_first_frame(label, expected_pending, flags=("--stream", "--offline"), env_extra=None, setup_file=None):
        if setup_file:
            with open(setup_file, "w") as f:
                f.write("2\n")
        try:
            frames, first, total = sb.collect(*flags, **(env_extra or {}))
            assert first <= 0.10, f"{label}: Frame 1 took {first * 1000:.1f} ms (> 100 ms budget)"
            assert total >= 1.9, f"{label}: collector did not wait for delayed probe ({total:.3f}s)"
            for key in expected_pending:
                assert key in frames[0]["pending"], f"{label}: expected {key!r} in Frame 1 pending={frames[0]['pending']}"
            eq(frames[-1]["pending"], [], f"{label}: final frame pending empty")
            return frames
        finally:
            if setup_file and os.path.exists(setup_file):
                os.unlink(setup_file)

    # 1) 2-second delayed secret-tool (and unknown identity must NOT leak cached Account A Gemini usage)
    f_st = assert_fast_first_frame(
        "delayed secret-tool",
        ["gemini.account"],
        flags=("--stream",),
        setup_file=os.path.join(sb.fx, "secret-tool.delay"),
    )
    assert f_st[0]["gemini"]["usage"] is None, f"unknown identity leaked placeholder: {f_st[0]['gemini']['usage']}"
    eq(f_st[-1]["gemini"]["account"]["email"], "gemini-user@example.com", "final gemini account")

    # 2) 2-second delayed systemctl
    assert_fast_first_frame(
        "delayed systemctl",
        ["rex.passive"],
        setup_file=os.path.join(sb.fx, "systemctl.delay"),
    )
    # 4) 2-second delayed /proc process discovery
    assert_fast_first_frame(
        "delayed proc scan",
        ["rex.passive"],
        env_extra={"AGENT_USAGE_TEST_DELAY_PROCS_MS": "2000"},
    )

    # 6) 2-second delayed transcript token analysis
    assert_fast_first_frame(
        "delayed token scan",
        ["claude.tokens", "gemini.tokens"],
        env_extra={"AGENT_USAGE_TEST_DELAY_TOKENS_MS": "2000"},
    )


@test("private codex app-server streams early account and limits while usage is delayed 1.2s")
def _(sb):
    sb.set_codex({"slow": {"account/usage/read": 1.2}})
    frames, first, total = sb.collect("--stream")
    assert total >= 1.15, f"expected >= 1.15s total for delayed usage, got {total:.3f}s"
    # Find an early frame where codex.account and codex.usage ALREADY arrived while codex.tokens is still pending!
    early_with_limits = [
        fr for fr in frames
        if "codex.tokens" in fr["pending"]
        and isinstance(fr["codex"]["account"], dict)
        and fr["codex"]["account"].get("email") == "codex-user@example.com"
        and isinstance(fr["codex"]["usage"], dict)
        and len(fr["codex"]["usage"].get("windows", [])) == 2
    ]
    assert early_with_limits, f"private app-server did not stream early account+limits before slow usage: {[(f['pending'], f['codex']['account'], f['codex']['usage']) for f in frames]}"
    eq(frames[-1]["pending"], [], "final pending empty")
    eq(frames[-1]["codex"]["tokens"]["lifetime"], 1_840_000_000, "final private tokens loaded")


@test("interrupted Codex transport preserves saved limits for an unanswered request")
def _(sb):
    sb.set_codex({})
    sb.collect("--stream")
    sb.set_codex({"disconnect_on_method": "account/rateLimits/read"})
    c = sb.collect("--stream")[0][-1]["codex"]
    eq(c["usage"]["error_code"], "unavailable", "no limits response before EOF")
    eq(c["usage"]["stale"]["windows"][0]["pct"], 7, "same-account saved limits")


@test("EOF after a Codex response but before identity verification suppresses both live and saved data")
def _(sb):
    sb.set_codex({})
    sb.collect("--stream")
    for verify_id, part in ((7, "usage"), (8, "tokens")):
        sb.set_codex({"disconnect_on_id": verify_id})
        frames, _, _ = sb.collect("--stream")
        result = frames[-1]["codex"][part]
        eq(result.get("error_code"), "account_verification_unavailable", "verification interrupted")
        assert not {"stale", "windows", "today", "lifetime"}.intersection(result), result


@test("Codex workspace limits, recovery permissions and reset credits")
def _(sb):
    sb.set_codex({"raw_limits_result": {
        "ordinaryUsageAllowed": False,
        "rateLimits": {"credits": {"unlimited": True}},
        "rateLimitsByLimitId": {
            "codex": {
                "primary": {"usedPercent": 10, "windowDurationMins": 300},
                "credits": {"hasCredits": True, "balance": "2.25"},
                "rateLimitReachedType": "workspace_owner_usage_limit_reached",
                "spendControlReached": True,
                "individualLimit": {"limit": "10", "remainingPercent": 0, "resetsAt": NOW + 3600},
            },
        },
        "rateLimitResetCredits": {"availableCount": 2, "credits": [{"id": "PRIVATE_RESET"}]},
    }})
    frames, _, _ = sb.collect("--stream")
    quota = frames[-1]["codex"]["usage"]
    eq(quota["limit_reached"], "workspace_owner_usage_limit_reached", "workspace cap")
    eq(quota["credits"], "2.25", "current Codex pool balance")
    eq(quota["reset_credits"], 2, "available count independent of detail rows")
    eq(quota["ordinary_usage_allowed"], False, "low percentage does not clear denial")
    eq(quota["spend_control_reached"], True, "spending limit")
    eq(quota["windows"][-1], {"label": "Spending limit", "pct": 100, "resets_at": NOW + 3600},
       "spending window and reset")
    assert "PRIVATE_RESET" not in json.dumps(frames)
    for reason in ("rate_limit_reached", "workspace_owner_credits_depleted", "workspace_member_credits_depleted",
                   "workspace_member_usage_limit_reached"):
        sb.set_codex({"raw_limits_result": {
            "rateLimits": {"rateLimitReachedType": reason, "individualLimit": {"limit": "unlimited",
                                                                               "remainingPercent": 100}},
            "rateLimitResetCredits": {"availableCount": 0},
        }})
        q = sb.collect("--stream")[0][-1]["codex"]["usage"]
        eq(q["limit_reached"], reason, "legacy pool preserves server reason")
        eq(q["windows"], [], "unlimited cap omitted")
        eq(q["reset_credits"], 0, "zero is a known count")
        eq(q["ordinary_usage_allowed"], None, "unknown permission stays unknown")
    sb.set_codex({"raw_limits_result": {"rateLimits": {}, "rateLimitResetCredits": {"availableCount": -1}}})
    q = sb.collect("--stream")[0][-1]["codex"]["usage"]
    eq(q["limit_reached"], None, "denial does not survive a fresh snapshot")
    eq(q["reset_credits"], None, "invalid reset count suppressed")


@test("Codex workspace identity and non-subscription CLI logins")
def _(sb):
    acct = {"account": {"type": "chatgpt", "email": "same@example.com", "planType": "promax"},
            "workspaceRouting": {"chatgptAccountId": "workspace-a"}, "userId": "user-1"}
    sb.set_codex({"raw_account_result": acct,
                  "raw_limits_result": {"accountId": "workspace-b", "rateLimits": {"primary": {"usedPercent": 99}}}})
    c = sb.collect("--stream")[0][-1]["codex"]
    eq(c["account"]["plan"], "promax", "new plan type")
    eq(c["usage"].get("error_code"), "account_changed", "mismatched quota workspace")
    assert "windows" not in c["usage"] and "stale" not in c["usage"]
    assert c["tokens"]["account_id"] == c["account"]["account_id"]
    assert "workspace-a" not in json.dumps(c) and "user-1" not in json.dumps(c)
    for kind in ("amazonBedrock", "gcp", "apiKey"):
        sb.set_codex({"account": {"type": kind}})
        c = sb.collect("--stream")[0][-1]["codex"]
        eq(c["account"]["type"], kind, "recognized login")
        eq(c["usage"], {"windows": []}, "external credentials have no ChatGPT quota")
        eq(c["tokens"], None, "no ChatGPT totals")


@test("private codex app-server streams tokens while limits are delayed")
def _(sb):
    sb.set_codex({"slow": {"account/rateLimits/read": 0.5}})
    frames, _, _ = sb.collect("--stream")
    assert any("codex.usage" in fr["pending"] and "codex.tokens" not in fr["pending"]
               and (fr["codex"]["tokens"] or {}).get("lifetime") == 1_840_000_000 for fr in frames)
    eq(len(frames[-1]["codex"]["usage"]["windows"]), 2, "final limits loaded")


@test("canary redaction: injected secrets/canaries never reach NDJSON, cache, or stderr")
def _(sb):
    canaries = [
        "CANARY_RPC_SECRET_999",
        "sk-canary-live-12345",
        "ya29.canary_token_888",
        "victim@secret.internal",
        "CANARY_SIG_XYZ",
    ]
    sb.set_codex({
        "fail": {
            "account/rateLimits/read": "RPC err Bearer CANARY_RPC_SECRET_999 victim@secret.internal https://s3/x?sig=CANARY_SIG_XYZ",
            "account/usage/read": "RPC err sk-canary-live-12345 ya29.canary_token_888",
        }
    })
    frames, _, _ = sb.collect("--stream")
    out_blob = json.dumps(frames)
    for c in canaries:
        assert c not in out_blob, f"canary {c!r} leaked to stdout"
        assert c not in sb.last_stderr, f"canary {c!r} leaked to stderr"
    assert "\u202e" not in out_blob.lower(), "BiDi RLO override leaked to stdout"

    cache = sb.path(".cache/agent-usage")
    for name in os.listdir(cache):
        data = open(os.path.join(cache, name), "rb").read()
        for c in canaries:
            assert c.encode() not in data, f"canary {c!r} leaked to cache file {name}"


@test("explicit observation states: failed systemctl, and failed keyring never produce false states")
def _(sb):
    with open(os.path.join(sb.fx, "systemctl.exit"), "w") as f:
        f.write("1\n")
    w1 = last(sb.collect("--offline")[0])
    os.unlink(os.path.join(sb.fx, "systemctl.exit"))
    eq(w1["rex"]["observation"], "unavailable", "Rex status unavailable")
    # Failed secret-tool (exit 2) -> observation=unavailable + error (NEVER silent SignedOut)
    with open(os.path.join(sb.fx, "secret-tool.exit"), "w") as f:
        f.write("2\n")
    w3 = last(sb.collect("--offline")[0])
    os.unlink(os.path.join(sb.fx, "secret-tool.exit"))
    eq(w3["gemini"]["account"]["logged_in"], False, "keyring error not logged in")
    eq(w3["gemini"]["account"]["observation"], "unavailable", "keyring error marked unavailable")
    assert "Keyring" in w3["gemini"]["account"].get("error", ""), w3["gemini"]["account"]


@test("custom XDG_CACHE_HOME is private and honored")
def _(sb):
    custom_xdg = os.path.join(sb.root, "xdg-cache")
    frames, _, _ = sb.collect("--stream", "--offline", XDG_CACHE_HOME=custom_xdg)
    final = frames[-1]
    frame_bytes = len(json.dumps(final).encode("utf-8"))
    assert frame_bytes < 64 * 1024, f"final frame unexpectedly large: {frame_bytes} bytes"
    # Custom XDG_CACHE_HOME was honored (with private 0700 dir)
    cache_dir = os.path.join(custom_xdg, "agent-usage")
    assert os.path.isdir(cache_dir), f"custom XDG_CACHE_HOME not used: {cache_dir}"
    eq(stat.S_IMODE(os.stat(cache_dir).st_mode), 0o700, "custom XDG cache dir 0700")


@test("per-provider 32-window cap (R13-10) & 1 MiB shared serialization cap (R2-07): bounded, valid JSON, and recovers")
def _(sb):
    # 1) R13-10: High-cardinality upstream payload (500 custom limits + primary codex) MUST be capped
    #    deterministically to 32 windows preserving primary codex first, with `omitted_windows` set!
    big_limits = {
        "codex": {
            "limitId": "codex",
            "primary": {"usedPercent": 12.0, "windowDurationMins": 300, "resetsAt": NOW + 3600},
            "secondary": {"usedPercent": 24.0, "windowDurationMins": 10080, "resetsAt": NOW + 86400},
        }
    }
    for i in range(500):
        big_limits[f"aaa-{i:05d}"] = {
            "limitId": f"aaa-{i:05d}",
            "limitName": f"CustomLimit{i:05d}",
            "primary": {"usedPercent": float(i % 100), "windowDurationMins": 300, "resetsAt": NOW + 3600},
            "secondary": {"usedPercent": float((i * 3) % 100), "windowDurationMins": 10080, "resetsAt": NOW + 86400},
        }
    sb.set_codex({"rateLimitsByLimitId": big_limits})
    raw_lines, _, _ = sb.collect("--stream", raw_lines=True)
    assert len(raw_lines) >= 1, "no frames emitted"
    for idx, line in enumerate(raw_lines):
        nbytes = len(line.encode("utf-8")) + 1
        assert nbytes <= 1024 * 1024, f"frame {idx} exceeded 1 MiB: {nbytes} bytes"
        parsed = json.loads(line)
        assert isinstance(parsed, dict)
    final = json.loads(raw_lines[-1])
    eq(final["pending"], [], "final frame pending empty")
    wins = final["codex"]["usage"]["windows"]
    eq(len(wins), 32, "R13-10 Codex windows deterministically capped at 32")
    eq((wins[0]["label"], wins[1]["label"]), ("5-hour", "Weekly"), "R13-10 primary codex windows preserved first")
    eq(wins[2]["pct"], 99.0, "R14-07 highest-utilization secondary window (99%) retained first after primaries")
    assert all(w["pct"] >= 97.0 for w in wins[2:]), f"R14-07 secondary slots should hold top utilization windows: {[w['pct'] for w in wins[2:]]}"
    eq(final["codex"]["usage"].get("omitted_windows"), 1002 - 32, "R13-10 omitted_windows count accurate")
    eq(final["codex"]["usage"].get("highest_pct"), 99.0, "R14-07 highest_pct computed across full pre-cap list")

    # 2) R2-07: Exercise serialize_bounded's frame byte cap directly via test-endpoints budget override!
    sb.set_codex({})
    raw_cap, _, _ = sb.collect("--stream", raw_lines=True, AGENT_USAGE_TEST_MAX_FRAME_BYTES="1536")
    for idx, line in enumerate(raw_cap):
        nbytes = len(line.encode("utf-8")) + 1
        assert nbytes <= 1536, f"R2-07 frame {idx} exceeded 1536-byte cap: {nbytes}"
        json.loads(line)
    final_cap = json.loads(raw_cap[-1])
    eq(final_cap.get("truncated"), True, "R2-07 byte-capped frame marked truncated")
    snap_path = sb.path(".cache/agent-usage/last-snapshot.json")
    snap_bytes = open(snap_path, "rb").read()
    assert len(snap_bytes) <= 1536, f"R2-07 last-snapshot.json exceeded cap: {len(snap_bytes)} bytes"
    eq(json.loads(snap_bytes.decode("utf-8")).get("truncated"), True, "R2-07 saved snapshot marked truncated")

    # Subsequent normal refresh succeeds cleanly without truncation!
    frames_ok, _, _ = sb.collect("--stream")
    eq(frames_ok[-1].get("truncated"), None, "recovered normal refresh is not truncated")
    eq(len(frames_ok[-1]["codex"]["usage"]["windows"]), 2, "recovered normal Codex windows")


@test("production release binary (R2-09 / R2-SEC-1): unconditionally refuses loopback AGENT_USAGE_GEMINI_URL")
def _(sb):
    assert os.access(PROD_BIN, os.X_OK), f"production release binary missing at {PROD_BIN} (build without test-endpoints)"
    sb.gemini_reqs.clear()
    g = last(sb.collect(binary=PROD_BIN)[0])["gemini"]
    assert "disabled in production build" in g["usage"].get("error", ""), f"expected production refusal, got {g['usage']}"
    eq(sb.gemini_reqs, [], "production binary MUST send zero requests to loopback override even with synthetic token")


@test("Writable cache rejection")
def _(sb):
        # Also test R3-06: same-owner world-writable (0o666) claude-usage-last.json MUST be rejected!
        sb.write(".config/ai-tracker/config.json", {"claude_live_limits": True})
        cache_p = sb.write(".cache/agent-usage/claude-usage-last.json", {
            "_account": "user@example.com",
            "_account_kind": "email",
            "account_email": "user@example.com",
            "windows": [{"label": "Weekly", "pct": 77.0, "resets_at": NOW + 3600}],
            "fetched_at": NOW - 60,
        }, mode=0o666)
        os.chmod(sb.path(".cache/agent-usage"), 0o700)
        w_off = last(sb.collect("--offline")[0])
        assert "stale" not in w_off["claude"]["usage"], f"0666 cache file must be rejected: {w_off['claude']['usage']}"
        # Positive control: tightening the same file to 0o600 allows reading it cleanly
        os.chmod(cache_p, 0o600)
        w_ok = last(sb.collect("--offline")[0])
        eq(w_ok["claude"]["usage"]["stale"]["windows"][0]["pct"], 77.0, "0600 cache file accepted")


@test("Rex strict activation-state + parsed Listen= evidence (R3-08): malformed/incomplete Listen never probes")
def _(sb):
    exe = sb.path(".local/bin/rex")
    extra_rel = "rex/extra-strict.sock"
    extra_path = os.path.join(sb.run, extra_rel)
    proc = sb.spawn(exe, "server", "run", "--tailscale", "--extra-listen", f"unix://{extra_path}")
    srv_extra = sb.start_rex({"session_count": 9}, rel=extra_rel)
    time.sleep(0.15)

    # 1) Non-empty malformed Listen= with complete socket state -> zero socket probes!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
            "Id=rex.socket\nLoadState=loaded\nActiveState=active\nSubState=listening\nListen=malformed-garbage\n"
        )
    r1 = last(sb.collect("--offline")[0])["rex"]
    eq(r1["sessions"], None, "malformed Listen= must not probe extra socket")
    eq(srv_extra.connections, 0, "zero connects on malformed Listen=")

    # 2) Valid Listen= but missing ActiveState & SubState -> zero socket probes!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
            f"Id=rex.socket\nLoadState=loaded\nListen={os.path.join(sb.run, 'rex/server.sock')} (Stream)\n"
        )
    r2 = last(sb.collect("--offline")[0])["rex"]
    eq(r2["sessions"], None, "incomplete socket state must not probe extra socket")
    eq(r2["observation"], "unverified", "incomplete socket state marked unverified")
    eq(srv_extra.connections, 0, "zero connects on incomplete socket state")

    # 3) R4-07: masked/inactive socket with unrecognized non-empty SubState -> zero socket probes!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
            "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=arbitrary-unknown-sub\n"
        )
    r3 = last(sb.collect("--offline")[0])["rex"]
    eq(r3["sessions"], None, "unrecognized inactive SubState must not probe extra socket")
    eq(r3["observation"], "unverified", "unrecognized inactive SubState marked unverified")
    eq(srv_extra.connections, 0, "zero connects on unrecognized inactive SubState")

    # 4) R4-07: masked/inactive/dead socket with contradictory malformed Listen= -> zero socket probes!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
            "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=dead\nListen=malformed-garbage\n"
        )
    r4 = last(sb.collect("--offline")[0])["rex"]
    eq(r4["sessions"], None, "contradictory malformed Listen= must not probe extra socket")
    eq(r4["observation"], "unverified", "contradictory malformed Listen= marked unverified")
    eq(srv_extra.connections, 0, "zero connects on contradictory malformed Listen=")

    # 5-8) R5-07 & R6-08: masked/not-found inactive socket with absent, empty, or "condition" SubState,
    #      AND masked/inactive condition/dead with contradictory valid Listen= -> ZERO probes & unverified!
    valid_listen = f"Listen={os.path.join(sb.run, 'rex/server.sock')} (Stream)\n"
    for label, sock_block in [
        ("missing SubState", "Id=rex.socket\nLoadState=masked\nActiveState=inactive\n"),
        ("empty SubState", "Id=rex.socket\nLoadState=not-found\nActiveState=inactive\nSubState=\n"),
        ("condition SubState", "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=condition\n"),
        (
            "R6-08 masked inactive condition + valid Listen=",
            f"Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=condition\n{valid_listen}",
        ),
        (
            "R6-08 masked inactive dead + contradictory valid Listen=",
            f"Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=dead\n{valid_listen}",
        ),
    ]:
        with open(os.path.join(sb.fx, "units.txt"), "w") as f:
            f.write(
                f"Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID={proc.pid}\n\n"
                f"{sock_block}"
            )
        rx = last(sb.collect("--offline")[0])["rex"]
        eq(rx["sessions"], None, f"{label} must not probe extra socket")
        eq(rx["observation"], "unverified", f"{label} marked unverified")
        eq(srv_extra.connections, 0, f"zero connects on {label}")


@test("malformed Codex RPC {} & Claude CLI missing loggedIn emit observation=unavailable, never verified sign-out (R6-04)")
def _(sb):
    # 1) Codex account/read returns `{}` (missing `"account"` key) -> observation="unavailable"
    sb.set_codex({"raw_account_result": {}})
    # 2) Claude CLI fallback returns `{}` (missing `"loggedIn"` boolean) -> observation="unavailable"
    sb._script("claude", """#!/bin/sh
case "$*" in
  "auth status --json") echo '{}' ;;
  *) exit 1 ;;
esac
""")
    w = last(sb.collect(CLAUDE_CODE_USE_CUSTOM="1")[0])
    ca = w["codex"]["account"]
    eq((ca["logged_in"], ca["observation"]), (False, "unavailable"), "R6-04 malformed Codex {} is unavailable")
    assert "error" in ca, f"R6-04 expected error on malformed Codex account: {ca}"
    cla = w["claude"]["account"]
    eq((cla["logged_in"], cla["observation"]), (False, "unavailable"), "R6-04 malformed Claude {} is unavailable")
    assert "error" in cla, f"R6-04 expected error on malformed Claude account: {cla}"

    # 3) R7-03: Codex account/read returns `{"account": {}}` or missing identity -> observation="unavailable"!
    for bad_acc in ({}, {"type": "chatgpt"}, {"email": "orphan@example.com"}):
        sb.set_codex({"raw_account_result": {"account": bad_acc}})
        wb = last(sb.collect()[0])["codex"]["account"]
        eq((wb["logged_in"], wb["observation"]), (False, "unavailable"), f"R7-03 malformed account {bad_acc!r} is unavailable")
        assert "error" in wb, f"R7-03 expected error for {bad_acc!r}: {wb}"

    # 4) R7-10: Relative AGENT_USAGE_CACHE_DIR ('.' or 'relative/cache') is rejected cleanly (never mutates CWD!)
    rel_work = sb.path("rel-cache-cwd")
    os.makedirs(rel_work, mode=0o755)
    os.chmod(rel_work, 0o755)
    res_rel = subprocess.run(
        [BIN, "--offline"],
        cwd=rel_work,
        capture_output=True,
        text=True,
        env={**sb.env(), "AGENT_USAGE_CACHE_DIR": "."},
        timeout=15,
    )
    eq(res_rel.returncode, 0, f"R7-10 relative cache dir run failed: {res_rel.stderr[:200]}")
    eq(stat.S_IMODE(os.stat(rel_work).st_mode), 0o755, "R7-10 relative '.' MUST NOT chmod CWD")
    eq(os.listdir(rel_work), [], "R7-10 relative '.' MUST NOT write cache files into CWD")

    # Positive control: explicit `"account": null` and `{"loggedIn": false}` ARE verified sign-out!
    sb.set_codex({"account": None})
    sb._script("claude", """#!/bin/sh
case "$*" in
  "auth status --json") echo '{"loggedIn": false}' ;;
  *) exit 1 ;;
esac
""")
    w2 = last(sb.collect(CLAUDE_CODE_USE_CUSTOM="1")[0])
    eq((w2["codex"]["account"]["logged_in"], w2["codex"]["account"]["observation"]),
       (False, "verified"), "R6-04 explicit Codex null account is verified sign-out")
    eq((w2["claude"]["account"]["logged_in"], w2["claude"]["account"]["observation"]),
       (False, "verified"), "R6-04 explicit Claude loggedIn=false is verified sign-out")


@test("run-start anchored collection_day/collected_at (R4-10)")
def _(sb):
    # Part B (R4-10): collection_day & collected_at are anchored ONCE at run start across all streamed frames + snapshot!
    sb.units()
    sb.set_codex({"slow": {"account/usage/read": 0.25}})
    frames, _, _ = sb.collect("--stream")
    assert len(frames) >= 2, f"expected >= 2 streamed frames, got {len(frames)}"
    day0 = frames[0].get("collection_day")
    ts0 = frames[0].get("collected_at")
    midnight0 = frames[0].get("_meta", {}).get("day")
    assert isinstance(day0, str) and len(day0) == 10, f"missing/invalid collection_day: {day0!r}"
    assert isinstance(ts0, int) and ts0 > 0, f"missing/invalid collected_at: {ts0!r}"
    assert isinstance(midnight0, int) and midnight0 > 0, f"missing/invalid _meta.day: {midnight0!r}"
    for idx, fr in enumerate(frames):
        eq(fr.get("collection_day"), day0, f"frame {idx} collection_day anchored to start")
        eq(fr.get("collected_at"), ts0, f"frame {idx} collected_at anchored to start")
        eq(fr.get("_meta", {}).get("collection_day"), day0, f"frame {idx} _meta.collection_day anchored")
        eq(fr.get("_meta", {}).get("day"), midnight0, f"frame {idx} _meta.day anchored")
        eq(fr.get("_meta", {}).get("collected_at"), ts0, f"frame {idx} _meta.collected_at anchored")
    final = frames[-1]
    for provider in ("claude", "gemini", "codex"):
        tok = final[provider]["tokens"]
        eq(tok.get("collection_day"), day0, f"{provider}.tokens.collection_day anchored")
        eq(tok.get("collected_at"), ts0, f"{provider}.tokens.collected_at anchored")
    snap = json.loads(open(sb.path(".cache/agent-usage/last-snapshot.json"), "r").read())
    eq(snap.get("collection_day"), day0, "saved snapshot collection_day anchored")
    eq(snap.get("_meta", {}).get("collection_day"), day0, "saved snapshot _meta.collection_day anchored")
    eq(snap.get("_meta", {}).get("collected_at"), ts0, "saved snapshot _meta.collected_at anchored")

    # Part C (R5-09): codex-tokens-last.json persists calculation day BEFORE write; a midnight-spanning
    # Day 1 save (fetched_at on Day 2, collection_day on Day 1) followed by a Day 2 failure MUST NOT
    # restore yesterday's `today` total as Day 2's total, while preserving last_7_days & lifetime!
    tok_cache_path = sb.path(".cache/agent-usage/codex-tokens-last.json")
    tok_cache = json.loads(open(tok_cache_path, "r").read())
    eq(tok_cache.get("collection_day"), day0, "R5-09 codex-tokens-last.json persists collection_day")
    eq(tok_cache.get("day"), midnight0, "R5-09 codex-tokens-last.json persists day epoch")

    yesterday = time.strftime("%Y-%m-%d", time.localtime(MIDNIGHT - 43_200))
    tok_cache["collection_day"] = yesterday
    tok_cache["day"] = MIDNIGHT - 86_400
    tok_cache["today"] = 24_500_000
    tok_cache["fetched_at"] = NOW  # written AFTER midnight on Day 2!
    sb.write(".cache/agent-usage/codex-tokens-last.json", tok_cache, 0o600)

    sb.set_codex({"fail": {"account/usage/read": "simulated Day 2 outage"}})
    w_fail = last(sb.collect()[0])
    ctok = w_fail["codex"]["tokens"]
    assert "error" in ctok, f"expected Day 2 token error, got {ctok}"
    stale = ctok.get("stale")
    assert isinstance(stale, dict), f"expected stale fallback dict, got {ctok}"
    eq(stale.get("today"), None, "R5-09 yesterday's 24.5M MUST NOT be restored on Day 2")
    eq(stale.get("collection_day"), yesterday, "R5-09 stale preserves Day 1 calculation_day")
    eq(stale.get("last_7_days"), tok_cache["last_7_days"], "R5-09 stale preserves last_7_days")
    eq(stale.get("lifetime"), tok_cache["lifetime"], "R5-09 stale preserves lifetime")

    # Part D (R5-02 sanity): offline unavailable Codex account emits observation="unavailable"
    w_off = last(sb.collect("--offline")[0])
    eq((w_off["codex"]["account"]["logged_in"], w_off["codex"]["account"]["observation"]),
       (False, "unavailable"), "R5-02 offline Codex account emits unavailable observation")


@test("batched token FD scanning (R3-10): 250 changed transcripts succeed with exact totals under RLIMIT_NOFILE=64")
def _(sb):
    # Clear default transcript so expected count is exact
    shutil.rmtree(sb.path(".claude/projects"), ignore_errors=True)
    t = max(MIDNIGHT + 60, NOW - 300)
    for i in range(250):
        line = json.dumps({
            "type": "assistant",
            "timestamp": iso(t),
            "requestId": f"fd-req-{i}",
            "message": {"id": f"fd-msg-{i}", "usage": {"input_tokens": 13, "output_tokens": 7}},
        }) + "\n"
        sb.write(f".claude/projects/fd-proj/s-{i:03d}.jsonl", line)

    def limit_fds():
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        lim = min(64, hard)
        resource.setrlimit(resource.RLIMIT_NOFILE, (lim, hard))

    res = subprocess.run(
        [BIN, "--offline"],
        capture_output=True,
        text=True,
        env=sb.env(),
        preexec_fn=limit_fds,
        timeout=15,
    )
    eq(res.returncode, 0, f"collector under RLIMIT_NOFILE=64 failed: {res.stderr[:300]}")
    data = json.loads(res.stdout)
    eq(data["claude"]["tokens"]["today_total"], 250 * 20, "exact total across 250 files under RLIMIT_NOFILE=64")
    # Warm rescan also succeeds with exact total
    res2 = subprocess.run(
        [BIN, "--offline"],
        capture_output=True,
        text=True,
        env=sb.env(),
        preexec_fn=limit_fds,
        timeout=15,
    )
    eq(res2.returncode, 0, f"warm run under RLIMIT_NOFILE=64 failed: {res2.stderr[:300]}")
    eq(json.loads(res2.stdout)["claude"]["tokens"]["today_total"], 250 * 20, "warm total under RLIMIT_NOFILE=64")


@test("multi-shard token cache overflow & stale-generation shard rejection (R4-09 E2E)")
def _(sb):
    shutil.rmtree(sb.path(".claude/projects"), ignore_errors=True)
    t = max(MIDNIGHT + 60, NOW - 300)
    # 1,600 unique winners with 8 KiB test shard budget -> spills across >= 3 generation-bound overflow shards!
    lines = []
    for i in range(1600):
        lines.append(json.dumps({
            "type": "assistant",
            "timestamp": iso(t),
            "requestId": f"sh-req-{i}",
            "message": {"id": f"sh-msg-{i}", "usage": {"input_tokens": 10, "output_tokens": 5}},
        }) + "\n")
    tx_path = sb.write(".claude/projects/sh-proj/big.jsonl", "".join(lines))

    # Cold run writes primary + >= 3 shards
    f1, _, _ = sb.collect("--offline", AGENT_USAGE_TEST_SHARD_BUDGET="8192", AGENT_USAGE_TRACE="1")
    eq(last(f1)["claude"]["tokens"]["today_total"], 1600 * 15, "cold multi-shard total")
    cdir = sb.path(".cache/agent-usage")
    for idx in range(3):
        sp = os.path.join(cdir, f"claude-tokens-v1.bin.s{idx}")
        assert os.path.exists(sp), f"missing overflow shard {idx}: {sp}"
        assert os.path.getsize(sp) <= 8192, f"shard {idx} exceeded 8 KiB budget"
    gen1_shard1 = open(os.path.join(cdir, "claude-tokens-v1.bin.s1"), "rb").read()

    # Warm reload reads 0 files across all overflow shards
    f2, _, _ = sb.collect("--offline", AGENT_USAGE_TEST_SHARD_BUDGET="8192", AGENT_USAGE_TRACE="1")
    eq(last(f2)["claude"]["tokens"]["today_total"], 1600 * 15, "warm multi-shard total")
    assert "0 read" in sb.last_stderr, f"expected 0 read on multi-shard warm reload: {sb.last_stderr}"

    # Append 20 records -> gen2 shards written; plant gen1 shard 1 over gen2 shard 1 -> MUST reject & rebuild!
    with open(tx_path, "a") as f:
        for i in range(1600, 1620):
            f.write(json.dumps({
                "type": "assistant",
                "timestamp": iso(t),
                "requestId": f"sh-req-{i}",
                "message": {"id": f"sh-msg-{i}", "usage": {"input_tokens": 10, "output_tokens": 5}},
            }) + "\n")
    f3, _, _ = sb.collect("--offline", AGENT_USAGE_TEST_SHARD_BUDGET="8192")
    eq(last(f3)["claude"]["tokens"]["today_total"], 1620 * 15, "gen2 multi-shard total")
    with open(os.path.join(cdir, "claude-tokens-v1.bin.s1"), "wb") as f:
        f.write(gen1_shard1)
    f4, _, _ = sb.collect("--offline", AGENT_USAGE_TEST_SHARD_BUDGET="8192", AGENT_USAGE_TRACE="1")
    eq(last(f4)["claude"]["tokens"]["today_total"], 1620 * 15, "rebuilt total after stale-generation shard")
    assert "cold" in sb.last_stderr, f"stale shard should trigger clean cold rebuild: {sb.last_stderr}"


@test("Codex accountId-only wire & cache alignment (R8-03)")
def _(sb):
    # 1) R8-03: Codex accountId-only account emits account_id on wire, tags usage/tokens/_meta,
    #    allows same-account stale fallback, and isolates a second accountId!
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": None,
                "accountId": "acct_id_only_01",
                "planType": "plus",
            }
        }
    })
    w1 = last(sb.collect("--stream")[0])
    ca = w1["codex"]["account"]
    eq(
        (ca["logged_in"], ca["email"], ca.get("account_id"), ca["observation"]),
        (True, None, "acct_id_only_01", "verified"),
        "R8-03 accountId-only account serialized on wire",
    )
    eq(w1["codex"]["usage"].get("account_id"), "acct_id_only_01", "R8-03 usage tagged with account_id")
    eq(w1["codex"]["tokens"].get("account_id"), "acct_id_only_01", "R8-03 tokens tagged with account_id")
    eq(w1["_meta"]["accounts"].get("codex"), "id:acct_id_only_01", "R8-03 _meta account id aligned")

    # Same accountId under rate-limit outage -> preserves stale fallback tagged with acct_id_only_01
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": None,
                "accountId": "acct_id_only_01",
                "planType": "plus",
            }
        },
        "fail": {"account/rateLimits/read": "simulated outage"},
    })
    w2 = last(sb.collect("--stream")[0])
    eq(w2["codex"]["usage"]["stale"].get("account_id"), "acct_id_only_01", "R8-03 same-account stale preserved")

    # Switch to second accountId under outage -> MUST NOT inherit acct_id_only_01 stale limits!
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": None,
                "accountId": "acct_id_only_02",
                "planType": "pro",
            }
        },
        "fail": {"account/rateLimits/read": "simulated outage"},
    })
    w3 = last(sb.collect("--stream")[0])
    assert "stale" not in w3["codex"]["usage"], f"R8-03 cross-account stale leaked: {w3['codex']['usage']}"
    eq(w3["_meta"]["accounts"].get("codex"), "id:acct_id_only_02", "R8-03 switched account id updated")

    # 1b) R9-05: accountId containing `@` (`acct@example.invalid`) MUST emit `account_id` (NEVER
    #     `account_email`) across account/usage/tokens/stale, and MUST NOT collide with an Email account
    #     carrying the identical string!
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": None,
                "accountId": "acct@example.invalid",
                "planType": "plus",
            }
        }
    })
    w_at = last(sb.collect("--stream")[0])
    eq(
        (w_at["codex"]["account"]["email"], w_at["codex"]["account"].get("account_id")),
        (None, "acct@example.invalid"),
        "R9-05 accountId with @ emitted as account_id only",
    )
    eq(w_at["codex"]["usage"].get("account_id"), "acct@example.invalid", "R9-05 usage tagged account_id")
    assert "account_email" not in w_at["codex"]["usage"], f"R9-05 usage misclassified as email: {w_at['codex']['usage']}"
    eq(w_at["codex"]["tokens"].get("account_id"), "acct@example.invalid", "R9-05 tokens tagged account_id")
    assert "account_email" not in w_at["codex"]["tokens"], f"R9-05 tokens misclassified as email: {w_at['codex']['tokens']}"
    eq(w_at["_meta"]["accounts"].get("codex"), "id:acct@example.invalid", "R9-05 _meta uses id: prefix")

    # Same Id account under outage -> preserves stale tagged with account_id only
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": None,
                "accountId": "acct@example.invalid",
                "planType": "plus",
            }
        },
        "fail": {"account/rateLimits/read": "simulated outage"},
    })
    w_at_stale = last(sb.collect("--stream")[0])
    eq(w_at_stale["codex"]["usage"]["stale"].get("account_id"), "acct@example.invalid", "R9-05 stale preserves account_id")
    assert "account_email" not in w_at_stale["codex"]["usage"]["stale"], "R9-05 stale must not have account_email"

    # Switch to Email account with identical string under outage -> MUST NOT inherit Id stale cache!
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": "acct@example.invalid",
                "planType": "plus",
            }
        },
        "fail": {"account/rateLimits/read": "simulated outage"},
    })
    w_email_same = last(sb.collect("--stream")[0])
    assert "stale" not in w_email_same["codex"]["usage"], f"R9-05 cross-kind stale leaked: {w_email_same['codex']['usage']}"
    eq(w_email_same["_meta"]["accounts"].get("codex"), "email:acct@example.invalid", "R9-05 email uses email: prefix")

    # 1c) R10-06: Legacy pre-typed Codex cache WITHOUT `_account_kind` (tagged with `account_email`
    #     by the old `@`-heuristic for `acct@example.invalid`) MUST be rejected & discarded!
    legacy_codex_path = sb.write(".cache/agent-usage/codex-usage-last.json", {
        "_account": "acct@example.invalid",
        "account_email": "acct@example.invalid",
        "windows": [{"label": "5-hour", "pct": 91.0, "resets_at": NOW + 3600}],
        "fetched_at": NOW - 60,
    }, mode=0o600)
    w_leg_codex = last(sb.collect("--stream")[0])
    assert "stale" not in w_leg_codex["codex"]["usage"], f"R10-06 legacy untyped Codex cache leaked: {w_leg_codex['codex']['usage']}"
    assert not os.path.exists(legacy_codex_path), "R10-06 legacy untyped Codex cache should be discarded"

    # 1d) R11-07: Two distinct Codex accounts sharing the SAME email (`shared@example.com`,
    #     `acct_A` vs `acct_B`) MUST always emit & prefer `account_id` and NEVER share caches!
    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": "shared@example.com",
                "accountId": "acct_A",
                "planType": "plus",
            }
        }
    })
    w_sh_a = last(sb.collect("--stream")[0])
    eq(w_sh_a["codex"]["account"].get("account_id"), "acct_A", "R11-07 account_id emitted even with email present")
    eq(w_sh_a["codex"]["usage"].get("account_id"), "acct_A", "R11-07 usage tagged account_id")
    eq(w_sh_a["codex"]["tokens"].get("account_id"), "acct_A", "R11-07 tokens tagged account_id")
    eq(w_sh_a["_meta"]["accounts"].get("codex"), "id:acct_a", "R11-07 _meta prefers id: over email:")

    sb.set_codex({
        "raw_account_result": {
            "account": {
                "type": "chatgpt",
                "email": "shared@example.com",
                "accountId": "acct_B",
                "planType": "pro",
            }
        },
        "fail": {
            "account/rateLimits/read": "simulated outage",
            "account/usage/read": "simulated outage",
        },
    })
    w_sh_b = last(sb.collect("--stream")[0])
    assert "stale" not in w_sh_b["codex"]["usage"], f"R11-07 Account B inherited Account A limits: {w_sh_b['codex']['usage']}"
    assert "stale" not in w_sh_b["codex"]["tokens"], f"R11-07 Account B inherited Account A tokens: {w_sh_b['codex']['tokens']}"
    eq(w_sh_b["_meta"]["accounts"].get("codex"), "id:acct_b", "R11-07 Account B uses id:acct_b")

@test("Codex account changes, identity length and precise Gemini percentages")
def _(sb):
    # 2) R12-06: Mid-collection Codex account switch (Account A -> Account B triggered right on
    #    account/rateLimits/read) MUST discard the mismatched limits payload with `account_changed`
    #    and MUST NOT emit or cache cross-account limits (tested on stdio)!
    cache_usage = sb.path(".cache/agent-usage/codex-usage-last.json")
    if os.path.exists(cache_usage):
        os.unlink(cache_usage)
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": "acct-a@example.com", "accountId": "acct_pre_A", "planType": "plus"}
        },
        "switch_on_method": "account/rateLimits/read",
        "switch_to_raw_account": {
            "account": {"type": "chatgpt", "email": "acct-b@example.com", "accountId": "acct_post_B", "planType": "pro"}
        },
        "rateLimits": {
            "primary": {"usedPercent": 88, "windowDurationMins": 300, "resetsAt": NOW + 3600},
            "secondary": {"usedPercent": 77, "windowDurationMins": 10080, "resetsAt": NOW + 86400},
        },
    })
    frames_sw, _, _ = sb.collect("--stream")
    cu = frames_sw[-1]["codex"]["usage"]
    eq(cu.get("error_code"), "account_changed", f"R12-06 (stdio) must reject mid-collection account switch: {cu}")
    assert "windows" not in cu, f"R12-06 (stdio) leaked mismatched windows: {cu}"
    assert not os.path.exists(cache_usage), f"R12-06 (stdio) cached mismatched usage to disk!"

    # 3) R12-09: Account identifiers > 256 chars rejected as unavailable; distinct 200-char IDs sharing
    #    a 160-char prefix are preserved in full without truncation and NEVER collide in cache!
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": None, "accountId": "a" * 260, "planType": "plus"}
        }
    })
    w_over = last(sb.collect("--stream")[0])["codex"]["account"]
    eq((w_over["logged_in"], w_over["observation"]), (False, "unavailable"), "R12-09 >256-char accountId is unavailable")

    long_a = "p" * 160 + "-acct-a-0001"
    long_b = "p" * 160 + "-acct-b-0002"
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": None, "accountId": long_a, "planType": "plus"}
        }
    })
    w_la = last(sb.collect("--stream")[0])
    eq(w_la["codex"]["account"].get("account_id"), long_a, "R12-09 200-char accountId preserved intact")
    eq(w_la["codex"]["usage"].get("account_id"), long_a, "R12-09 usage keeps full 200-char accountId")
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": None, "accountId": long_b, "planType": "pro"}
        },
        "fail": {"account/rateLimits/read": "outage"},
    })
    w_lb = last(sb.collect("--stream")[0])
    assert "stale" not in w_lb["codex"]["usage"], f"R12-09 shared-160-char-prefix account B inherited A's cache: {w_lb['codex']['usage']}"

    # 4) R12-11: Gemini remainingFraction 0.0004 -> 99.9% (NOT 100.0%!), while 0.0 -> 100.0%!
    sb.gemini_cfg["retrieveUserQuotaSummary"] = {
        "groups": [
            {
                "displayName": "Gemini Models",
                "buckets": [
                    {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.0004, "resetTime": iso(NOW + 5 * 86400)},
                    {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.0, "resetTime": iso(NOW + 7200)},
                ],
            }
        ]
    }
    w_gem = last(sb.collect("--stream")[0])["gemini"]["usage"]
    by_lbl = {w["label"]: w["pct"] for w in w_gem["windows"]}
    eq(by_lbl.get("Weekly"), 99.9, f"R12-11 remainingFraction=0.0004 must stay 99.9%: {by_lbl}")
    eq(by_lbl.get("5-hour"), 100.0, f"R12-11 remainingFraction=0.0 must be 100.0%: {by_lbl}")

    # 5) R13-05: Quota metadata credential redaction (`limitName`, `rateLimitReachedType`, `credits.balance`)!
    sb.set_codex({
        "rateLimits": {
            "credits": {"hasCredits": True, "unlimited": False, "balance": "token=CANARY_BAL_R1305"},
            "rateLimitReachedType": "primary token=CANARY_LIM_R1305",
        },
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "primary": {"usedPercent": 10, "windowDurationMins": 300, "resetsAt": NOW + 3600},
            },
            "aux": {
                "limitId": "aux",
                "limitName": "Model token=TEST_OTHER_R1305",
                "primary": {"usedPercent": 20, "windowDurationMins": 300, "resetsAt": NOW + 3600},
            },
        },
    })
    frames_meta, _, _ = sb.collect("--stream")
    mu = frames_meta[-1]["codex"]["usage"]
    eq(mu["credits"], None, "R13-05 non-numeric secret balance rejected")
    eq(mu["limit_reached"], None, "R13-05 non-allowlisted limit_reached rejected")
    meta_blob = json.dumps(frames_meta)
    meta_snap = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
    for forb in ("CANARY_BAL_R1305", "CANARY_LIM_R1305", "TEST_OTHER_R1305"):
        assert forb not in meta_blob, f"R13-05 leaked {forb!r} to frames"
        assert forb.encode() not in meta_snap, f"R13-05 leaked {forb!r} to snapshot"

    # 6) R13-07 & Neon R13-05: Post-RPC account/read failure emits `account_verification_unavailable`
    #    (NOT `account_changed`!) on stdio, discards limits, writes ZERO
    #    cache, and uses distinct JSON-RPC IDs (1 initial, 7 limits post-check, 8 usage post-check)!
    id_log_path = os.path.join(sb.root, "codex-ids.log")
    if os.path.exists(cache_usage):
        os.unlink(cache_usage)
    if os.path.exists(id_log_path):
        os.unlink(id_log_path)
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": "postfail@example.com", "accountId": "acct_postfail", "planType": "plus"}
        },
        "fail_account_after_method": "account/rateLimits/read",
        "rateLimits": {
            "primary": {"usedPercent": 66, "windowDurationMins": 300, "resetsAt": NOW + 3600},
        },
    })
    frames_pf, _, _ = sb.collect("--stream", FAKE_CODEX_ID_LOG=id_log_path)
    cu_pf = frames_pf[-1]["codex"]["usage"]
    eq(
        cu_pf.get("error_code"),
        "account_verification_unavailable",
        f"R13-07 (stdio) failed post-read must emit account_verification_unavailable: {cu_pf}",
    )
    assert "windows" not in cu_pf, f"R13-07 (stdio) leaked unverified windows: {cu_pf}"
    assert not os.path.exists(cache_usage), f"R13-07 (stdio) cached unverified usage!"
    id_lines = open(id_log_path, "r").read().splitlines()
    acct_ids = {line.split(":", 1)[0] for line in id_lines if line.endswith(":account/read")}
    assert "1" in acct_ids and "7" in acct_ids and "8" in acct_ids, (
        f"Neon R13-05 (stdio) expected distinct account/read RPC IDs {{1,7,8}}, got {acct_ids} ({id_lines})"
    )

    # 7) R13-06: Untagged account-scoped placeholder in last-snapshot.json MUST NEVER appear in Frame 1!
    sb.set_codex({"slow": {"account/rateLimits/read": 0.25}})
    sb.collect("--stream")
    snap_p = sb.path(".cache/agent-usage/last-snapshot.json")
    snap_obj = json.loads(open(snap_p, "r").read())
    snap_obj["codex"]["usage"].pop("account_email", None)
    snap_obj["codex"]["usage"].pop("account_id", None)
    snap_obj["codex"]["usage"]["windows"] = [{"label": "5-hour", "pct": 99.0, "resets_at": NOW + 3600}]
    sb.write(".cache/agent-usage/last-snapshot.json", snap_obj, 0o600)
    frames_untag, _, _ = sb.collect("--stream")
    assert "codex.usage" in frames_untag[0]["pending"], "expected codex.usage pending on Frame 1"
    f1_usage = frames_untag[0]["codex"]["usage"]
    assert f1_usage is None or f1_usage.get("windows") != [{"label": "5-hour", "pct": 99.0, "resets_at": NOW + 3600}], (
        f"R13-06 untagged placeholder flashed in Frame 1: {f1_usage}"
    )

    # 8) R14-05 (Codex planType & lifetimeTokens validation) + R14-06 (invalid non-string/empty
    #    account_id in saved placeholder MUST NOT fall back to account_email)!
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": "meta@example.com", "planType": "token=CANARYPLAN_E2E"}
        },
        "lifetimeTokens": "token=CANARYLIFE_E2E",
    })
    frames_r14, _, _ = sb.collect("--stream")
    eq(frames_r14[-1]["codex"]["account"]["plan"], None, "R14-05 injected planType rejected")
    eq(frames_r14[-1]["codex"]["tokens"]["lifetime"], None, "R14-05 non-integer lifetimeTokens rejected")
    r14_blob = json.dumps(frames_r14)
    r14_snap = open(snap_p, "rb").read()
    for forb in ("CANARYPLAN_E2E", "CANARYLIFE_E2E"):
        assert forb not in r14_blob, f"R14-05 leaked {forb!r} to frames"
        assert forb.encode() not in r14_snap, f"R14-05 leaked {forb!r} to snapshot"

    for bad_id in (123, {}, ""):
        sb.set_codex({"slow": {"account/rateLimits/read": 0.2}})
        bad_snap = json.loads(open(snap_p, "r").read())
        bad_snap["codex"]["account"] = {"logged_in": True, "email": "codex-user@example.com", "plan": "plus", "type": "chatgpt"}
        bad_snap["_meta"]["accounts"]["codex"] = "email:codex-user@example.com"
        bad_snap["codex"]["usage"] = {
            "account_id": bad_id,
            "account_email": "codex-user@example.com",
            "windows": [{"label": "5-hour", "pct": 98.0, "resets_at": NOW + 3600}],
        }
        sb.write(".cache/agent-usage/last-snapshot.json", bad_snap, 0o600)
        frames_bi, _, _ = sb.collect("--stream")
        f1_bi = frames_bi[0]["codex"]["usage"]
        assert f1_bi is None or f1_bi.get("windows") != [{"label": "5-hour", "pct": 98.0, "resets_at": NOW + 3600}], (
            f"R14-06 invalid account_id={bad_id!r} placeholder fell back to email in Frame 1: {f1_bi}"
        )

    # 9) R15-05: Present blank/whitespace `accountId` in Codex RPC MUST be rejected as
    #    `observation: "unavailable"` and NEVER restore email-only stale quota!
    sb.write(".cache/agent-usage/codex-usage-last.json", {
        "saved_at": NOW - 60,
        "account_email": "alice@example.com",
        "value": {
            "account_email": "alice@example.com",
            "windows": [{"label": "5-hour", "pct": 77.0, "resets_at": NOW + 3600}],
        },
    }, 0o600)
    for bad_rpc_id in ("", "   "):
        sb.set_codex({
            "raw_account_result": {
                "account": {
                    "type": "chatgpt",
                    "email": "alice@example.com",
                    "accountId": bad_rpc_id,
                    "planType": "plus",
                }
            },
            "rateLimits": {
                "primary": {"usedPercent": 42, "windowDurationMins": 300, "resetsAt": NOW + 3600},
            },
        })
        frames_bid, _, _ = sb.collect("--stream")
        ca_bid = frames_bid[-1]["codex"]["account"]
        cu_bid = frames_bid[-1]["codex"]["usage"]
        eq(
            (ca_bid["logged_in"], ca_bid["observation"]),
            (False, "unavailable"),
            f"R15-05 blank accountId={bad_rpc_id!r} must be rejected as unavailable: {ca_bid}",
        )
        assert "windows" not in cu_bid and "stale" not in cu_bid, (
            f"R15-05 blank accountId={bad_rpc_id!r} restored email-only stale/live quota: {cu_bid}"
        )

    # 10) R15-06 & R16-03 & R16-05 & R17-03: Claude organizationName redacts credentials (including
    #     prefixed `--api-key=`, `_service_token=`, AND space-separated `--api-key VAL` CLI args!)
    #     BEFORE NDJSON AND freshly persisted `last-snapshot.json` on disk (running `--stream` with
    #     live cloud probes disabled — NEVER `--offline`!), omits when equal to email, and preserves
    #     personal `"email's Organization"` intact!
    sb.write(".config/ai-tracker/config.json", {"claude_live_limits": False, "gemini_live_limits": False})
    if os.path.exists(snap_p):
        os.unlink(snap_p)
    assert not os.path.exists(snap_p), "R16-05 prior snapshot must be removed before fresh capture"
    sb.write(".claude.json", {"oauthAccount": {
        "emailAddress": "user@example.com",
        "organizationName": "AcmeSafeOrg --api-key CANARY_CLI_E2E --token=CANARY_ORG_E2E _service_token=CANARY_ORG_E2E_2 password=CANARY_ORG_PW",
        "organizationRateLimitTier": "default_claude_max_20x",
    }})
    frames_org, _, _ = sb.collect("--stream")
    assert os.path.exists(snap_p), "R16-05 streaming run must freshly persist last-snapshot.json"
    snap_org_bytes = open(snap_p, "rb").read()
    snap_org_obj = json.loads(snap_org_bytes.decode("utf-8"))
    org_emitted = frames_org[-1]["claude"]["account"]["org"] or ""
    org_persisted = snap_org_obj["claude"]["account"]["org"] or ""
    assert "AcmeSafeOrg" in org_emitted, f"R16-05 benign org marker missing from frames: {org_emitted!r}"
    assert "AcmeSafeOrg" in org_persisted, f"R16-05 benign org marker missing from fresh snapshot: {org_persisted!r}"
    assert b"AcmeSafeOrg" in snap_org_bytes, "R16-05 fresh snapshot bytes missing AcmeSafeOrg"
    frames_org_blob = json.dumps(frames_org)
    for forb in ("CANARY_CLI_E2E", "CANARY_ORG_E2E", "CANARY_ORG_E2E_2", "CANARY_ORG_PW"):
        assert forb not in frames_org_blob, f"R16-03/R17-03 org secret {forb!r} leaked to frames"
        assert forb not in sb.last_stderr, f"R16-03/R17-03 org secret {forb!r} leaked to stderr"
        assert forb.encode() not in snap_org_bytes, f"R16-03/R17-03 org secret {forb!r} leaked to fresh snapshot"

    os.unlink(snap_p)
    sb.write(".claude.json", {"oauthAccount": {
        "emailAddress": "user@example.com",
        "organizationName": "user@example.com",
        "organizationRateLimitTier": "default_claude_max_20x",
    }})
    frames_org_same, _, _ = sb.collect("--stream")
    assert os.path.exists(snap_p), "R16-05 fresh snapshot missing on email-match org run"
    snap_same_obj = json.loads(open(snap_p, "r").read())
    eq(frames_org_same[-1]["claude"]["account"]["org"], None, "R15-06 org equal to email omitted in frames")
    eq(snap_same_obj["claude"]["account"]["org"], None, "R15-06 org equal to email omitted in fresh snapshot")

    os.unlink(snap_p)
    sb.write(".claude.json", {"oauthAccount": {
        "emailAddress": "user@example.com",
        "organizationName": "user@example.com's Organization",
        "organizationRateLimitTier": "default_claude_max_20x",
    }})
    frames_org_pers, _, _ = sb.collect("--stream")
    assert os.path.exists(snap_p), "R16-05 fresh snapshot missing on personal org run"
    snap_pers_obj = json.loads(open(snap_p, "r").read())
    eq(
        frames_org_pers[-1]["claude"]["account"]["org"],
        "user@example.com's Organization",
        "R15-06 personal org name preserved without email redaction in frames",
    )
    eq(
        snap_pers_obj["claude"]["account"]["org"],
        "user@example.com's Organization",
        "R15-06 personal org name preserved without email redaction in fresh snapshot",
    )

    # 11) R15-07 / Neon R15-05: 32 duplicate `"5-hour"` Codex windows at 2% + 1 window at 100%
    #     MUST reserve AT MOST 1 `"5-hour"` slot and retain the 100% window!
    dup_limits = {}
    for i in range(32):
        dup_limits[f"dup_{i:02d}"] = {
            "limitId": "codex",
            "limitName": "codex",
            "primary": {"usedPercent": 2, "windowDurationMins": 300, "resetsAt": NOW + 3600},
        }
    dup_limits["saturated"] = {
        "limitId": "saturated",
        "limitName": "Saturated",
        "primary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": NOW + 7200},
    }
    sb.set_codex({
        "raw_account_result": {
            "account": {"type": "chatgpt", "email": "dup@example.com", "accountId": "acct_dup", "planType": "plus"}
        },
        "rateLimitsByLimitId": dup_limits,
    })
    frames_dup, _, _ = sb.collect("--stream")
    cu_dup = frames_dup[-1]["codex"]["usage"]
    eq(len(cu_dup["windows"]), 32, "R15-07 capped to 32 windows")
    eq(cu_dup["omitted_windows"], 1, "R15-07 omitted_windows == 1")
    eq(cu_dup["highest_pct"], 100.0, "R15-07 highest_pct == 100.0")
    assert any(w["label"] == "Weekly · Saturated" and w["pct"] == 100.0 for w in cu_dup["windows"]), (
        f"R15-07 100% window was evicted by 32 duplicate 5-hour entries: {cu_dup['windows'][:5]}"
    )


@test("Frame 1 latency benchmark (R2-06): 100 warm runs (p95 <= 50 ms) and 100 cold runs (p95 <= 100 ms)")
def _(sb):
    sb.set_codex({"slow": {"account/usage/read": 0.12}})
    sb.collect("--stream", "--account-only")  # warm widget caches once
    warm = []
    for _ in range(100):
        _, first, _ = sb.collect("--stream", "--account-only")
        warm.append(first * 1000.0)
    warm.sort()
    wp50, wp95, wp99 = warm[50], warm[95], warm[99]
    print(f"    [warm Frame 1 (n=100): p50={wp50:.1f} ms, p95={wp95:.1f} ms, p99={wp99:.1f} ms, max={warm[-1]:.1f} ms]")
    assert wp95 <= 50.0, f"warm Frame 1 p95={wp95:.1f} ms exceeded 50 ms budget"

    cold = []
    cache_dir = sb.path(".cache/agent-usage")
    for _ in range(100):
        shutil.rmtree(cache_dir, ignore_errors=True)
        _, first, _ = sb.collect("--stream", "--account-only")
        cold.append(first * 1000.0)
    cold.sort()
    cp50, cp95, cp99 = cold[50], cold[95], cold[99]
    print(f"    [cold Frame 1 (n=100): p50={cp50:.1f} ms, p95={cp95:.1f} ms, p99={cp99:.1f} ms, max={cold[-1]:.1f} ms]")
    assert cp95 <= 100.0, f"cold Frame 1 p95={cp95:.1f} ms exceeded 100 ms budget"


def main():
    ensure_e2e_binaries()
    assert os.access(BIN, os.X_OK), f"no collector binary at {BIN} (cargo build --release)"
    passed = failed = 0
    for name, fn in RESULTS:
        sb = Sandbox()
        t0 = time.monotonic()
        try:
            fn(sb)
            passed += 1
            print(f"PASS {name}  ({(time.monotonic() - t0) * 1000:.0f} ms)")
        except Exception as e:  # noqa: BLE001
            failed += 1
            print(f"FAIL {name}: {e}")
            if not isinstance(e, AssertionError):
                traceback.print_exc()
        finally:
            sb.close()
    print(f"collector e2e: {passed} passed, {failed} failed")
    if SLEEPER and os.path.exists(SLEEPER):
        os.unlink(SLEEPER)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
