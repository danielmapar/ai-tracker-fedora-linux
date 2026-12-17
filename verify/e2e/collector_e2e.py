"""End-to-end tests of the real collector binary (collector/target/release/agent-usage).

Each test runs it in a throwaway HOME with made-up data:
  - Claude Code files: login, account, settings, terminal sessions and today's transcripts;
  - Gemini (Antigravity) files: settings, today's brain transcripts, fake `secret-tool` keyring and
    a local loopback HTTP server mocking Cloud Code `loadCodeAssist`, `retrieveUserQuotaSummary`, and `retrieveUserQuota`;
  - fake `systemctl` / `journalctl` answering from fixture files and recording every call;
  - a fake Codex background service on the real control-socket path (fake_codex.py), and a fake
    `codex` for the private fallback;
  - stand-in processes for the managed Codex service, a stray server, Claude sessions and `agy` sessions.
Nothing touches your real files, services, logins or the network.

Usage: python3 -I verify/e2e/collector_e2e.py [--bin PATH] [--out DIR]
--out writes the healthy run's stream for the widget's contract test (real-collector.stream).
"""
import base64, hashlib, http.server, json, os, resource, selectors, shutil, signal, socket, stat, struct, subprocess, sys, tempfile, threading, time, traceback

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
import fake_codex  # noqa: E402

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
        src = b"""use std::os::unix::net::UnixListener;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut _listener = None;
    if std::env::var_os("STANDIN_BIND").is_some() {
        let mut i = 1;
        while i < args.len() {
            let sock = if args[i] == "--listen" && i + 1 < args.len() {
                args[i + 1].strip_prefix("unix://")
            } else {
                args[i].strip_prefix("--listen=unix://")
            };
            if let Some(p) = sock {
                let _ = std::fs::remove_file(p);
                if let Some(dir) = std::path::Path::new(p).parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                _listener = Some(UnixListener::bind(p).expect("bind stand-in sock"));
                break;
            }
            i += 1;
        }
    }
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
        # The fake background service runs in this process; the private one in the collector's.
        os.environ["FAKE_CODEX_CONFIG"], os.environ["FAKE_CODEX_LOG"] = self.codex_cfg, self.codex_log
        self.set_codex({})
        self.gemini_reqs = []
        self.gemini_cfg = {}
        self._start_gemini_http()
        self._fake_tools()
        self._claude_files()
        self._gemini_files()
        self._journals()
        self.daemon = None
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
  "is-active sshd") cat {fx}/sshd.txt ;;
  *) exit 1 ;;
esac
""")
        # journalctl: `-o cat` -> recent lines; `-o short-unix` (without --show-cursor) ->
        # invocation-scoped or recent records; `--show-cursor` / `--after-cursor` -> incremental day log.
        self._script("journalctl", f"""#!/bin/sh
echo "journalctl $*" >> {calls}
unit=$3
if [ -f "{fx}/$unit.delay" ]; then sleep "$(cat "{fx}/$unit.delay")"; fi
case "$*" in
  *--after-cursor*)
    cur=$(echo "$*" | sed 's/.*--after-cursor \\([^ ]*\\).*/\\1/')
    total=$(wc -l < "{fx}/$unit.unix" 2>/dev/null || echo 0)
    case $cur in c*) ;; *) exit 1 ;; esac
    tail -n +$(( ${{cur#c}} + 1 )) "{fx}/$unit.unix" 2>/dev/null
    echo "-- cursor: c$total" ;;
  *--show-cursor*)
    cat "{fx}/$unit.unix" 2>/dev/null
    echo "-- cursor: c$(wc -l < "{fx}/$unit.unix" 2>/dev/null || echo 0)" ;;
  *" -o short-unix "*)
    inv=""
    for arg in "$@"; do
      case "$arg" in _SYSTEMD_INVOCATION_ID=*) inv="${{arg#_SYSTEMD_INVOCATION_ID=}}" ;; esac
    done
    if [ -n "$inv" ] && [ -f "{fx}/$unit.inv.$inv" ]; then
      cat "{fx}/$unit.inv.$inv" 2>/dev/null
    elif [ -f "{fx}/$unit.recent.unix" ]; then
      cat "{fx}/$unit.recent.unix" 2>/dev/null
    else
      cat "{fx}/$unit.cat" 2>/dev/null
    fi ;;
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
        self.write(".claude/settings.json", {"remoteControlAtStartup": True})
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

    def _journals(self):
        rc = "claude-remote-control.service"
        wd = "codex-remote-control.service"
        gd = "antigravity-cli-daemon.service"
        with open(os.path.join(self.fx, f"{rc}.cat"), "w") as f:
            f.write("Remote Control server for my-laptop\n"
                    "\x1b[32m✔ Connected\x1b[0m · my-laptop · Ready\n"
                    "Capacity: 2/32\n"
                    "Refactor auth flow\n"
                    "Fix flaky tests\n"
                    "Continue coding in the Claude app or https://claude.ai/code?environment=env_FAKE123\n")
        drops = [(MIDNIGHT + 3600, 3), (MIDNIGHT + 7200, 14)]
        with open(os.path.join(self.fx, f"{rc}.unix"), "w") as f:
            f.write(f"{MIDNIGHT - 100}.000001 my-laptop claude[11]: [23:58:20] Reconnected after 9s\n")  # yesterday
            for at, secs in drops:
                f.write(f"{at}.000001 my-laptop claude[11]: status line\n")
                f.write(f"{at}.500000 my-laptop claude[11]: [x] Reconnected after {secs}s\n")
        with open(os.path.join(self.fx, f"{wd}.cat"), "w") as f:
            f.write("Starting codex-remote-control.service...\nbackground service is back\n"
                    "Finished codex-remote-control.service.\n")
        with open(os.path.join(self.fx, f"{wd}.unix"), "w") as f:
            for i, msg in enumerate(["relay status=unknown (miss 1 of 3)", "relay status=unknown (miss 2 of 3)",
                                     "relay status=unknown (miss 3 of 3)", "restarting background service",
                                     "connected again"]):
                f.write(f"{MIDNIGHT + 5000 + i}.000001 my-laptop codex-remote-control-watchdog[22]: {msg}\n")
                f.write(f"{MIDNIGHT + 5000 + i}.000002 my-laptop systemd[1]: Finished codex-remote-control.service.\n")
        with open(os.path.join(self.fx, f"{gd}.cat"), "w") as f:
            f.write("[RemoteControl] Starting Antigravity daemon\n"
                    "[RemoteControl] Instance name: my-laptop\n"
                    "\x1b[32m✔ Connected\x1b[0m · https://antigravity.google.com/remote/env_GEMINI1\n")
        with open(os.path.join(self.fx, f"{gd}.unix"), "w") as f:
            f.write(f"{MIDNIGHT - 200}.000001 my-laptop agy[44]: [RemoteControl] Reconnected after 8s\n")  # yesterday
            f.write(f"{MIDNIGHT + 1800}.000001 my-laptop agy[44]: [RemoteControl] Reconnected after 5s\n")
            f.write(f"{MIDNIGHT + 4000}.000001 my-laptop agy[44]: [RemoteControl] stream disconnected, Reconnecting\n")
            f.write(f"{MIDNIGHT + 4011}.000001 my-laptop agy[44]: [RemoteControl] Connected\n")
        self.units(claude=True, timer=True, gemini=True)
        with open(os.path.join(self.fx, "sshd.txt"), "w") as f:
            f.write("active\n")

    def units(self, claude=True, claude_inv="inv-claude-1", timer=True, last_ok=True, gemini=True, gemini_inv="inv-gem-1", rex="absent",
              rex_pid=0, rex_cg="", rex_exec="", rex_restarts=0, rex_result="success",
              rex_has_socket=True, rex_socket_active=None, rex_socket_file_state="enabled",
              rex_svc_file_state="static", rex_listen=None):
        inv_line = f"InvocationID={claude_inv}" if (claude and claude_inv) else "InvocationID="
        ginv_line = f"InvocationID={gemini_inv}" if (gemini and gemini_inv) else "InvocationID="
        blocks = [
            f"Id=claude-remote-control.service\nLoadState=loaded\nActiveState={'active' if claude else 'inactive'}\nSubState={'running' if claude else 'dead'}\nActiveEnterTimestamp=@{NOW - 6 * 3600}\nExecMainExitTimestamp=\nResult=success\n{inv_line}",
            f"Id=codex-remote-control.service\nLoadState=loaded\nActiveState=inactive\nSubState=dead\nActiveEnterTimestamp=\nExecMainExitTimestamp=@{NOW - 40}\nResult={'success' if last_ok else 'exit-code'}",
            f"Id=codex-remote-control.timer\nLoadState=loaded\nActiveState={'active' if timer else 'inactive'}\nSubState={'waiting' if timer else 'dead'}\nActiveEnterTimestamp=@{NOW - 9 * 3600}\nExecMainExitTimestamp=\nResult=success",
            f"Id=antigravity-cli-daemon.service\nLoadState=loaded\nActiveState={'active' if gemini else 'inactive'}\nSubState={'running' if gemini else 'dead'}\nActiveEnterTimestamp={'@' + str(NOW - 4 * 3600) if gemini else ''}\nExecMainExitTimestamp=\nResult=success\n{ginv_line}",
        ]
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

    def append_journal(self, unit, lines):
        with open(os.path.join(self.fx, f"{unit}.unix"), "a") as f:
            for at, ident, msg in lines:
                f.write(f"{at}.000001 my-laptop {ident}[33]: {msg}\n")

    def start_daemon(self):
        self.daemon = fake_codex.serve_socket(self.path(".codex/app-server-control/app-server-control.sock"))

    def stop_daemon(self):
        if self.daemon:
            self.daemon.close()
            os.unlink(self.path(".codex/app-server-control/app-server-control.sock"))
            self.daemon = None

    def spawn(self, exe_path, *argv, bind=False):
        """A stand-in process whose /proc exe is `exe_path` and whose exact arguments are `argv`,
        for the collector's process scan."""
        os.makedirs(os.path.dirname(exe_path), exist_ok=True)
        shutil.copy(sleeper_bin(), exe_path)
        env = os.environ.copy()
        if bind:
            env["STANDIN_BIND"] = "1"
        else:
            env.pop("STANDIN_BIND", None)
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
        self.stop_daemon()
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
    sb.start_daemon()
    # OpenAI-backed calls take a while: they must arrive in later frames, not hold up the first.
    sb.set_codex({"slow": {"account/rateLimits/read": 0.3, "account/usage/read": 0.6}})
    sb.spawn(sb.path(".codex/packages/app-server-daemon/releases/0.0/bin/codex"), "app-server", "--remote-control")
    sb.spawn(os.path.join(sb.root, "agy-stream/agy"), "--remote-control")
    time.sleep(0.2)
    frames, first, total = sb.collect("--stream")
    assert "codex.tokens" in frames[0]["pending"], frames[0]["pending"]
    assert total > 0.55, f"whole run {total:.2f} s: the slow call was not waited for"
    assert len(frames) >= 2, f"only {len(frames)} frame(s)"
    assert first < 0.3, f"first frame after {first:.3f} s"
    assert frames[0]["pending"], "first frame lists no loading parts"
    eq(frames[-1]["pending"], [], "last frame's pending")
    eq(frames[-1]["gemini"]["account"]["plan"], "ultra", "healthy gemini plan in stream")
    eq(len(frames[-1]["gemini"]["usage"]["windows"]), 4, "healthy gemini windows in stream")
    assert frames[-1]["gemini"]["workers"]["sessions"]["connected"] >= 1, frames[-1]["gemini"]["workers"]["sessions"]
    for a, b in zip(frames, frames[1:]):
        assert set(b["pending"]) <= set(a["pending"]), "a part went back to loading"
    if OUT:
        os.makedirs(OUT, exist_ok=True)
        with open(os.path.join(OUT, "real-collector.stream"), "w") as f:
            for i, fr in enumerate(frames):
                f.write(f"{0.05 if i == 0 else 0.3} {json.dumps(fr)}\n")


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


@test("Claude tokens today: counted from today's transcripts, duplicates once, yesterday excluded")
def _(sb):
    t = last(sb.collect()[0])["claude"]["tokens"]
    eq((t["today_uncached_input"], t["today_output"], t["today_total"]), (110, 220, 110 + 220 + 330 + 4400), "tokens")


@test("Claude remote server: state, capacity, session titles and the claude.ai link from its journal")
def _(sb):
    s = last(sb.collect()[0])["claude"]["workers"]["server"]
    eq((s["service_active"], s["state"], s["capacity"], s["sessions"], s["link"]),
       (True, "Connected", "2/32", ["Refactor auth flow", "Fix flaky tests"], "https://claude.ai/code?environment=env_FAKE123"),
       "server")


@test("Claude remote server: today's drops from 'Reconnected after' lines; yesterday's ignored")
def _(sb):
    drops = last(sb.collect()[0])["claude"]["workers"]["server"]["drops_today"]
    eq([d["secs"] for d in drops], [3, 14], "drops")


@test("journals are read incrementally: a second run adds only new lines, never counts twice")
def _(sb):
    sb.collect()
    sb.append_journal("claude-remote-control.service", [(NOW - 5, "claude", "[x] Reconnected after 6s")])
    sb.append_journal("codex-remote-control.service", [(NOW - 4, "codex-remote-control-watchdog", "restarting background service")])
    sb.append_journal("antigravity-cli-daemon.service", [(NOW - 3, "agy", "[RemoteControl] Reconnected after 4s")])
    w = last(sb.collect()[0])
    eq([d["secs"] for d in w["claude"]["workers"]["server"]["drops_today"]], [3, 14, 6], "claude drops after append")
    eq(w["codex"]["workers"]["watchdog"]["events_today"]["restarts"], 2, "codex restarts after append")
    eq([d["secs"] for d in w["gemini"]["workers"]["daemon"]["drops_today"]], [5, 11, 4], "gemini drops after append")
    assert any("--after-cursor" in c for c in sb.calls_log()), "second run did not use the saved cursor"


@test("Claude terminal sessions: live ones counted, the one not on Remote Control named")
def _(sb):
    a = sb.spawn(os.path.join(sb.root, "procs/claude"), "claude")
    b = sb.spawn(os.path.join(sb.root, "procs2/claude"), "claude")
    dead = 4_000_000  # no such pid: ignored
    sb.write(".claude/sessions/1.json", {"kind": "interactive", "entrypoint": "cli", "pid": a.pid, "bridgeSessionId": "b1", "name": "one"})
    sb.write(".claude/sessions/2.json", {"kind": "interactive", "entrypoint": "cli", "pid": b.pid, "name": "api-refactor"})
    sb.write(".claude/sessions/3.json", {"kind": "interactive", "entrypoint": "cli", "pid": dead, "name": "gone"})
    sb.write(".claude/sessions/4.json", {"kind": "background", "entrypoint": "cli", "pid": a.pid, "name": "bg"})
    w = last(sb.collect()[0])["claude"]["workers"]
    eq(
        w["sessions"],
        {"total": 2, "connected": 1, "not_connected": ["api-refactor"], "observation": "verified"},
        "sessions",
    )
    eq(w["auto_connect"], True, "auto-connect")


@test("Codex via its background service: account, limits, credits, token totals and phone link")
def _(sb):
    sb.start_daemon()
    c = last(sb.collect()[0])["codex"]
    eq((c["account"]["email"], c["account"]["plan"]), ("codex-user@example.com", "plus"), "account")
    eq([(w["label"], w["pct"]) for w in c["usage"]["windows"]], [("5-hour", 7), ("Weekly", 11)], "windows")
    eq(c["usage"]["credits"], "500", "credits")
    eq((c["tokens"]["today"], c["tokens"]["last_7_days"], c["tokens"]["lifetime"]),
       (1_000_000, sum(range(1, 8)) * 1_000_000, 1_840_000_000), "tokens")
    eq(c["workers"]["service"]["relay"], {"status": "connected", "name": "my-laptop", "observation": "verified"}, "relay")


@test("Codex token totals fail: the last good totals come back marked stale with typed error")
def _(sb):
    sb.start_daemon()
    sb.collect()
    sb.set_codex({"fail": {"account/usage/read": "simulated outage"}})
    t = last(sb.collect()[0])["codex"]["tokens"]
    assert "not load" in t.get("error", ""), t
    assert "simulated outage" not in t.get("error", ""), "raw peer error text must not leak"
    eq(t.get("error_code"), "failed", "typed error code")
    eq(t["stale"]["lifetime"], 1_840_000_000, "saved lifetime")


@test("Codex limits fail: the last good limits come back marked stale with typed error")
def _(sb):
    sb.start_daemon()
    sb.collect()
    sb.set_codex({"fail": {"account/rateLimits/read": "simulated outage"}})
    u = last(sb.collect()[0])["codex"]["usage"]
    assert "Could not read limits" in u.get("error", ""), u
    assert "simulated outage" not in u.get("error", ""), "raw peer error text must not leak"
    eq(u.get("error_code"), "failed", "typed error code")
    eq(len(u["stale"]["windows"]), 2, "saved windows")


@test("Codex service not running: a private, short-lived app-server answers instead")
def _(sb):
    c = last(sb.collect()[0])["codex"]
    eq(c["account"]["email"], "codex-user@example.com", "account via private app-server")
    eq(c["workers"]["service"]["relay"], {"status": "service not running", "observation": "verified"}, "relay")
    eq((c["workers"]["service"]["running"], c["workers"]["service"]["service_state"]), (False, "stopped"), "running")


@test("Codex processes: managed service and ONLY exact control-socket-owning stray server are counted (R2-03)")
def _(sb):
    # The scan sees every process of this user, so compare against baseline.
    base = last(sb.collect()[0])["codex"]["workers"]
    eq(base["service"]["running"], False, "managed service before the stand-in starts")
    control_sock = sb.path(".codex/app-server-control/app-server-control.sock")
    sb.spawn(sb.path(".codex/packages/app-server-daemon/releases/0.0/bin/codex"), "app-server", "--remote-control", "--listen", "unix://")
    # Unrelated Unix listener MUST NOT count as blocking stray!
    sb.spawn(os.path.join(sb.root, "elsewhere/codex"), "app-server", "--listen", f"unix://{sb.root}/unrelated.sock", bind=True)
    # Matching argv WITHOUT owning the control socket MUST NOT count!
    sb.spawn(os.path.join(sb.root, "nobind/codex"), "app-server", "--listen", f"unix://{control_sock}", bind=False)
    sb.spawn(os.path.join(sb.root, "proxy/codex"), "app-server", "proxy")
    time.sleep(0.25)
    w_no_blocker = last(sb.collect()[0])["codex"]["workers"]
    eq((w_no_blocker["service"]["running"], w_no_blocker["stray_servers"] - base["stray_servers"]),
       (True, 0), "unrelated listener and non-owner produce zero blocking strays")
    assert abs(w_no_blocker["service"]["since"] - NOW) < 120, w_no_blocker["service"]["since"]

    # Genuine blocking stray ACTUALLY bound to $CONTROL_SOCK produces delta == 1!
    sb.spawn(os.path.join(sb.root, "blocker/codex"), "app-server", "--listen", f"unix://{control_sock}", bind=True)
    time.sleep(0.25)
    w = last(sb.collect()[0])["codex"]["workers"]
    eq(w["stray_servers"] - base["stray_servers"], 1, "genuine control-socket owner counted as 1 stray")


@test("Codex watchdog: timer, last run, result, last message and today's restarts and misses")
def _(sb):
    sb.units(timer=True, last_ok=False)
    wd = last(sb.collect()[0])["codex"]["workers"]["watchdog"]
    eq((wd["timer_active"], wd["last_ok"], wd["last_message"]), (True, False, "background service is back"), "watchdog")
    eq(wd["last_run"], NOW - 40, "last run")
    eq((wd["events_today"]["restarts"], wd["events_today"]["relay_misses"]), (1, 3), "today's counts")
    eq(wd["relay_held_by"], None, "held by")


@test("Codex phone link held by Codex Desktop: read from the watchdog's note, ignored once stale")
def _(sb):
    held = os.path.join(sb.run, "codex-remote-control-watchdog.held")
    with open(held, "w") as f:
        f.write("Codex Desktop\n")
    eq(last(sb.collect()[0])["codex"]["workers"]["watchdog"]["relay_held_by"], "Codex Desktop", "fresh note")
    os.utime(held, (NOW - 600, NOW - 600))
    eq(last(sb.collect()[0])["codex"]["workers"]["watchdog"]["relay_held_by"], None, "stale note")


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


@test("Gemini remote daemon & agy terminal sessions: journal state, drops and /proc session classification")
def _(sb):
    base = last(sb.collect()[0])["gemini"]["workers"]["sessions"]
    sb.spawn(os.path.join(sb.root, "agy1/agy"), "--remote-control")
    sb.spawn(os.path.join(sb.root, "agy2/agy"), "--model", "models")  # --model value must NOT count as subcommand
    sb.spawn(os.path.join(sb.root, "agy3/agy"), "models")            # subcommand: ignored
    sb.spawn(os.path.join(sb.root, "agy4/agy"), "remote-control")    # daemon subcommand: ignored
    sb.spawn(os.path.join(sb.root, "agy5/agy"), "-p", "summarize")   # headless prompt: ignored
    time.sleep(0.2)
    w = last(sb.collect()[0])["gemini"]["workers"]
    d = w["daemon"]
    eq((d["service_active"], d["since"], d["state"], d["instance_name"], d["link"]),
       (True, NOW - 4 * 3600, "Connected", "my-laptop", "https://antigravity.google.com/remote/env_GEMINI1"),
       "gemini daemon")
    eq([x["secs"] for x in d["drops_today"]], [5, 11], "gemini drops")
    s = w["sessions"]
    eq((s["total"] - base["total"], s["connected"] - base["connected"]), (2, 1), "agy sessions delta")


@test("Claude server down, Gemini daemon down and watchdog timer off are reported as such")
def _(sb):
    sb.units(claude=False, timer=False, gemini=False)
    w = last(sb.collect()[0])
    eq(w["claude"]["workers"]["server"]["service_active"], False, "claude server active")
    eq(w["codex"]["workers"]["watchdog"]["timer_active"], False, "codex timer active")
    eq((w["gemini"]["workers"]["daemon"]["service_active"], w["gemini"]["workers"]["daemon"]["since"]),
       (False, None), "gemini daemon inactive")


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


@test("read-only: only `systemctl show/is-active`, `journalctl` and `secret-tool lookup` reads")
def _(sb):
    sb.start_daemon()
    sb.collect("--stream")
    calls = sb.calls_log()
    bad = [
        c for c in calls
        if not (
            c.startswith("systemctl --user show ")
            or c == "systemctl is-active sshd"
            or c.startswith("journalctl --user -u ")
            or c == "secret-tool lookup service gemini username antigravity"
            or c == "secret-tool lookup service gemini username antigravity-unified"
        )
    ]
    eq(bad, [], "unexpected commands")
    codex = open(sb.codex_log).read()
    assert "account/usage/read" in codex, "the fake Codex service saw no calls"
    assert "UNEXPECTED" not in codex, codex
    methods = set(codex.split())
    assert methods <= {"initialize", "account/read", "account/rateLimits/read", "account/usage/read", "remoteControl/status/read"}, methods


@test("secrets: login tokens never reach the output or the cache; cache is private (0700/0600)")
def _(sb):
    sb.start_daemon()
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
    sb2 = frames[-1]
    eq(snap["codex"]["workers"]["stray_servers"], sb2["codex"]["workers"]["stray_servers"], "saved workers")


@test("the next run's first frame starts from the saved values of the slow parts (including Gemini plan)")
def _(sb):
    sb.start_daemon()
    sb.collect("--stream")
    sb.set_codex({"slow": {"account/usage/read": 1.5}})
    sb.gemini_cfg["delay"] = 0.4
    frames, _, _ = sb.collect("--stream")
    assert "codex.tokens" in frames[0]["pending"], frames[0]["pending"]
    assert "gemini.usage" in frames[0]["pending"], frames[0]["pending"]
    eq(frames[0]["codex"]["tokens"]["lifetime"], 1_840_000_000, "placeholder from the saved snapshot")
    eq(frames[0]["gemini"]["account"]["plan"], "ultra", "Frame 1 gemini plan reused from saved snapshot")
    eq(frames[0]["gemini"]["usage"]["credits"], 500, "Frame 1 gemini usage placeholder from saved snapshot")


@test("plain mode (no --stream): one complete JSON object, same data")
def _(sb):
    sb.start_daemon()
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
        # Warm journals so all other soft parts finish fast and rex.live is the ONLY slow part:
        # Frame 1 must emit immediately without waiting for Rex's 50 ms RPC timeout or SOFT_WAIT (60 ms).
        sb.start_daemon()
        frames, first, total = sb.collect("--stream", "--offline")
        assert len(frames) >= 2, f"expected passive Frame 1 before stalled rex.live: got {len(frames)} frame(s)"
        assert first < 0.05, f"stalled rex.live delayed Frame 1: {first:.3f}s"
        assert total < 0.35, f"stalled Rex socket delayed collector: {total:.3f}s"
        eq(frames[0]["rex"]["tailscale"]["state"], "checking", "Frame 1 emits checking while live probe is in flight")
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

    sb.start_daemon()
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
    sb.start_daemon()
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
        assert fr["gemini"]["account"].get("plan") != "ultra", f"frame {i} leaked Account A Gemini plan: {fr['gemini']}"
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


@test("delayed local probes (R2-06): 2s secret-tool/systemctl/journal/proc/sessions/tokens ALL emit Frame 1 <= 100 ms")
def _(sb):
    sb.start_daemon()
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
    f_sc = assert_fast_first_frame(
        "delayed systemctl",
        ["claude.server"],
        setup_file=os.path.join(sb.fx, "systemctl.delay"),
    )
    eq(f_sc[-1]["claude"]["workers"]["server"]["service_active"], True, "final server verified")

    # 3) 2-second delayed journalctl
    assert_fast_first_frame(
        "delayed journalctl",
        ["claude.server"],
        setup_file=os.path.join(sb.fx, "claude-remote-control.service.delay"),
    )

    # 4) 2-second delayed /proc process discovery
    assert_fast_first_frame(
        "delayed proc scan",
        ["codex.service", "gemini.sessions", "claude.sessions"],
        env_extra={"AGENT_USAGE_TEST_DELAY_PROCS_MS": "2000"},
    )

    # 5) 2-second delayed Claude session file discovery
    assert_fast_first_frame(
        "delayed claude sessions",
        ["claude.sessions"],
        env_extra={"AGENT_USAGE_TEST_DELAY_SESSIONS_MS": "2000"},
    )

    # 6) 2-second delayed transcript token analysis
    assert_fast_first_frame(
        "delayed token scan",
        ["claude.tokens", "gemini.tokens"],
        env_extra={"AGENT_USAGE_TEST_DELAY_TOKENS_MS": "2000"},
    )


@test("private codex app-server streams early account and limits while usage is delayed 1.2s")
def _(sb):
    # Daemon NOT started -> forces private `codex app-server` over stdio!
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


@test("canary redaction & URL hardening: injected secrets/canaries/spoofed links never reach NDJSON, cache, or stderr")
def _(sb):
    sb.start_daemon()
    canaries = [
        "CANARY_RPC_SECRET_999",
        "sk-canary-live-12345",
        "ya29.canary_token_888",
        "victim@secret.internal",
        "CANARY_SIG_XYZ",
        "antigravity.google.com.evil.com",
        "attacker.com@claude.ai",
    ]
    sb.set_codex({
        "fail": {
            "account/rateLimits/read": "RPC err Bearer CANARY_RPC_SECRET_999 victim@secret.internal https://s3/x?sig=CANARY_SIG_XYZ",
            "account/usage/read": "RPC err sk-canary-live-12345 ya29.canary_token_888",
        }
    })
    with open(os.path.join(sb.fx, "codex-remote-control.service.cat"), "w") as f:
        f.write("FATAL CANARY_RPC_SECRET_999 victim@secret.internal\n")
    with open(os.path.join(sb.fx, "codex-remote-control.service.unix"), "w") as f:
        f.write(f"{MIDNIGHT + 6000}.000001 my-laptop codex-remote-control-watchdog[22]: crash Bearer CANARY_RPC_SECRET_999 victim@secret.internal\n")
    with open(os.path.join(sb.fx, "claude-remote-control.service.cat"), "w") as f:
        f.write(
            "✔ Connected · my-laptop · Ready\n"
            "Capacity: 2/32\n"
            "Investigate Capacity: 0/32 bug\u202E\n"
            "Continue coding in https://attacker.com@claude.ai/code?environment=env_BAD\n"
        )
    with open(os.path.join(sb.fx, "antigravity-cli-daemon.service.cat"), "w") as f:
        f.write("✔ Connected · https://antigravity.google.com.evil.com/pwn\n")

    frames, _, _ = sb.collect("--stream")
    out_blob = json.dumps(frames)
    for c in canaries:
        assert c not in out_blob, f"canary {c!r} leaked to stdout"
        assert c not in sb.last_stderr, f"canary {c!r} leaked to stderr"
    assert "\u202e" not in out_blob.lower(), "BiDi RLO override leaked to stdout"

    # Anchored capacity parser must NOT be fooled by session title
    eq(frames[-1]["claude"]["workers"]["server"]["capacity"], "2/32", "anchored capacity")
    eq(frames[-1]["claude"]["workers"]["server"]["link"], None, "userinfo claude link rejected")
    eq(frames[-1]["gemini"]["workers"]["daemon"]["link"], "https://antigravity.google.com", "spoofed antigravity subdomain rejected")

    cache = sb.path(".cache/agent-usage")
    for name in os.listdir(cache):
        data = open(os.path.join(cache, name), "rb").read()
        for c in canaries:
            assert c.encode() not in data, f"canary {c!r} leaked to cache file {name}"


@test("explicit observation states: failed systemctl, unreadable Gemini journal, and failed keyring never produce false states")
def _(sb):
    # 1) Failed systemctl (exit 1) -> null service_active/timer_active + observation=unavailable (never false stopped)
    with open(os.path.join(sb.fx, "systemctl.exit"), "w") as f:
        f.write("1\n")
    w1 = last(sb.collect("--offline")[0])
    os.unlink(os.path.join(sb.fx, "systemctl.exit"))
    eq(w1["claude"]["workers"]["server"]["service_active"], None, "claude server active null on systemctl failure")
    eq(w1["claude"]["workers"]["server"]["observation"], "unavailable", "claude server unavailable")
    eq(w1["codex"]["workers"]["watchdog"]["timer_active"], None, "codex timer null on systemctl failure")
    eq(w1["gemini"]["workers"]["daemon"]["service_active"], None, "gemini daemon active null on systemctl failure")

    # 2) Active Gemini daemon with empty journal -> state='Unknown' (NEVER false 'Connected')
    with open(os.path.join(sb.fx, "antigravity-cli-daemon.service.cat"), "w") as f:
        f.write("")
    w2 = last(sb.collect("--offline")[0])
    eq(w2["gemini"]["workers"]["daemon"]["service_active"], True, "gemini daemon active")
    eq(w2["gemini"]["workers"]["daemon"]["state"], "Unknown", "missing journal status never reports Connected")
    eq(w2["gemini"]["workers"]["daemon"]["observation"], "unverified", "missing journal status marked unverified")

    # 3) Failed secret-tool (exit 2) -> observation=unavailable + error (NEVER silent SignedOut)
    with open(os.path.join(sb.fx, "secret-tool.exit"), "w") as f:
        f.write("2\n")
    w3 = last(sb.collect("--offline")[0])
    os.unlink(os.path.join(sb.fx, "secret-tool.exit"))
    eq(w3["gemini"]["account"]["logged_in"], False, "keyring error not logged in")
    eq(w3["gemini"]["account"]["observation"], "unavailable", "keyring error marked unavailable")
    assert "Keyring" in w3["gemini"]["account"].get("error", ""), w3["gemini"]["account"]


@test("custom XDG_CACHE_HOME and 100k synthetic journal events stay bounded and accurate")
def _(sb):
    custom_xdg = os.path.join(sb.root, "xdg-cache")
    # Write 100,000 synthetic watchdog events (50k misses + 50k restarts)
    with open(os.path.join(sb.fx, "codex-remote-control.service.unix"), "w") as f:
        base = MIDNIGHT + 10
        lines = []
        for i in range(50_000):
            lines.append(f"{base + i}.000001 h codex-remote-control-watchdog[22]: relay status=errored (miss 1 of 3)\n")
            lines.append(f"{base + i}.000002 h codex-remote-control-watchdog[22]: restarting background service\n")
        f.writelines(lines)

    frames, _, _ = sb.collect("--stream", "--offline", XDG_CACHE_HOME=custom_xdg)
    final = frames[-1]
    ev = final["codex"]["workers"]["watchdog"]["events_today"]
    eq((ev["relay_misses"], ev["restarts"]), (50_000, 50_000), "exact 100k journal fold counts")
    eq(len(ev["recent"]), 40, "recent timeline bounded to 40")
    frame_bytes = len(json.dumps(final).encode("utf-8"))
    assert frame_bytes < 64 * 1024, f"final frame unexpectedly large: {frame_bytes} bytes"
    # Custom XDG_CACHE_HOME was honored (with private 0700 dir)
    cache_dir = os.path.join(custom_xdg, "agent-usage")
    assert os.path.isdir(cache_dir), f"custom XDG_CACHE_HOME not used: {cache_dir}"
    eq(stat.S_IMODE(os.stat(cache_dir).st_mode), 0o700, "custom XDG cache dir 0700")
    assert os.path.exists(os.path.join(cache_dir, "codex-events-v2.json")), "events cache in custom XDG dir"


@test("invocation-bound Claude capacity & separate connectivity/occupancy observation (R2-02, R4-05)")
def _(sb):
    rc = "claude-remote-control.service"
    # 1) Fresh verified-empty 0/32 in current invocation inv-fresh-1 -> both connectivity & occupancy verified
    sb.units(claude=True, claude_inv="inv-fresh-1")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-1"), "w") as f:
        f.write(
            f"{NOW - 60}.000001 my-laptop claude[1]: Remote Control server for my-laptop\n"
            f"{NOW - 59}.000001 my-laptop claude[1]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 58}.000001 my-laptop claude[1]: Capacity: 0/32\n"
            f"{NOW - 58}.000002 my-laptop claude[1]: Continue coding in https://claude.ai/code?environment=env_OK1\n"
        )
    s1 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s1["capacity"], s1["capacity_verified"], s1["observation"], s1["connectivity_observation"], s1["occupancy_observation"]),
        ("0/32", True, "verified", "verified", "verified"),
        "fresh 0/32",
    )

    # 2) Real journal-observed Reconnecting after old 0/32 (R4-05 / Neon R4-01):
    #    connectivity stays verified (so UI shows Reconnecting + Restart button!),
    #    while occupancy_observation is unverified & capacity_verified is False!
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-1"), "a") as f:
        f.write(f"{NOW - 5}.000001 my-laptop claude[1]: Reconnecting...\n")
    s2 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s2["state"], s2["capacity_verified"], s2["observation"], s2["connectivity_observation"], s2["occupancy_observation"]),
        ("Reconnecting", False, "verified", "verified", "unverified"),
        "real Reconnecting has verified connectivity & unverified occupancy",
    )

    # 3) New invocation inv-fresh-2 has Connected but NO capacity line -> old 0/32 is NEVER reused!
    sb.units(claude=True, claude_inv="inv-fresh-2")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-2"), "w") as f:
        f.write(f"{NOW - 2}.000001 my-laptop claude[2]: ✔ Connected · my-laptop · Ready\n")
    s3 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s3["capacity"], s3["capacity_verified"], s3["observation"], s3["connectivity_observation"], s3["occupancy_observation"]),
        (None, False, "verified", "verified", "unverified"),
        "new invocation does not inherit old 0/32",
    )

    # 4) Active service with no journal status line -> both connectivity & occupancy unverified
    sb.units(claude=True, claude_inv="inv-fresh-3")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-3"), "w") as f:
        f.write("")
    s4 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s4["state"], s4["observation"], s4["connectivity_observation"], s4["occupancy_observation"]),
        (None, "unverified", "unverified", "unverified"),
        "active service without status line is unverified",
    )

    # 5) R5-05: Session titles containing status keywords after Connected + Capacity MUST stay Connected
    #    and preserve every session title intact!
    sb.units(claude=True, claude_inv="inv-fresh-4")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-4"), "w") as f:
        f.write(
            f"{NOW - 30}.000001 my-laptop claude[4]: Remote Control server for my-laptop\n"
            f"{NOW - 29}.000001 my-laptop claude[4]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 28}.000001 my-laptop claude[4]: Capacity: 4/32\n"
            f"{NOW - 28}.000002 my-laptop claude[4]: Investigate Error handling\n"
            f"{NOW - 28}.000003 my-laptop claude[4]: Fix Reconnecting loop\n"
            f"{NOW - 28}.000004 my-laptop claude[4]: Disconnected client retry\n"
            f"{NOW - 28}.000005 my-laptop claude[4]: Ready for release\n"
            f"{NOW - 28}.000006 my-laptop claude[4]: Continue coding in https://claude.ai/code?environment=env_OK5\n"
        )
    s5 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s5["state"], s5["capacity"], s5["capacity_verified"], s5["observation"], s5["connectivity_observation"], s5["occupancy_observation"]),
        ("Connected", "4/32", True, "verified", "verified", "verified"),
        "R5-05 status-word session titles never spoof connectivity state",
    )
    eq(
        s5["sessions"],
        ["Investigate Error handling", "Fix Reconnecting loop", "Disconnected client retry", "Ready for release"],
        "R5-05 session titles preserved intact",
    )

    # 6) R6-07 / Neon R6-N3: Status-shaped session title (`Error: ...`) INSIDE a footer-bounded
    #    `Capacity: 1/32 ... Continue coding in ...` block MUST stay Connected & preserve title!
    sb.units(claude=True, claude_inv="inv-fresh-5")
    inv5_path = os.path.join(sb.fx, f"{rc}.inv.inv-fresh-5")
    with open(inv5_path, "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[5]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[5]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[5]: Capacity: 1/32\n"
            f"{NOW - 18}.000002 my-laptop claude[5]: Error: investigate failed deployment\n"
            f"{NOW - 18}.000003 my-laptop claude[5]: Continue coding in https://claude.ai/code?environment=env_OK7\n"
        )
    s6 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s6["state"], s6["capacity"], s6["capacity_verified"], s6["observation"], s6["connectivity_observation"], s6["occupancy_observation"]),
        ("Connected", "1/32", True, "verified", "verified", "verified"),
        "R6-07 bounded Error: title stays Connected",
    )
    eq(s6["sessions"], ["Error: investigate failed deployment"], "R6-07 Error: title preserved")

    # 7) R6-07: Genuine `Error: ...` OUTSIDE the bounded block IS classified as Error!
    with open(inv5_path, "a") as f:
        f.write(f"{NOW - 5}.000001 my-laptop claude[5]: Error: websocket disconnected\n")
    s7 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s7["state"], s7["capacity_verified"], s7["observation"], s7["connectivity_observation"], s7["occupancy_observation"]),
        ("Error", False, "verified", "verified", "unverified"),
        "R6-07 genuine Error outside block classified as Error",
    )

    # 8) R7-06: Earlier bounded `Capacity: 1/32` block with `"Error: ..."` title followed by a
    #    newer `Capacity: 0/32` block in the same invocation MUST stay Connected with 0/32!
    sb.units(claude=True, claude_inv="inv-fresh-6")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-6"), "w") as f:
        f.write(
            f"{NOW - 30}.000001 my-laptop claude[6]: Remote Control server for my-laptop\n"
            f"{NOW - 29}.000001 my-laptop claude[6]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 28}.000001 my-laptop claude[6]: Capacity: 1/32\n"
            f"{NOW - 28}.000002 my-laptop claude[6]: Error: investigate failed deployment\n"
            f"{NOW - 28}.000003 my-laptop claude[6]: Continue coding in https://claude.ai/code?environment=env_OK8\n"
            f"{NOW - 10}.000001 my-laptop claude[6]: Capacity: 0/32\n"
            f"{NOW - 10}.000002 my-laptop claude[6]: Continue coding in https://claude.ai/code?environment=env_OK8\n"
        )
    s8 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s8["state"], s8["capacity"], s8["capacity_verified"], s8["sessions"], s8["observation"], s8["connectivity_observation"], s8["occupancy_observation"]),
        ("Connected", "0/32", True, [], "verified", "verified", "verified"),
        "R7-06 earlier bounded Error: title never overwrites Connected after later Capacity: 0/32",
    )

    # 9) R8-06: Two-session block with `"Starting migration"` + `"Error: investigate deployment"`
    #    followed by genuine footer and later `Capacity: 0/32` MUST stay Connected (never false Error)!
    sb.units(claude=True, claude_inv="inv-fresh-7")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-7"), "w") as f:
        f.write(
            f"{NOW - 30}.000001 my-laptop claude[7]: Remote Control server for my-laptop\n"
            f"{NOW - 29}.000001 my-laptop claude[7]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 28}.000001 my-laptop claude[7]: Capacity: 2/32\n"
            f"{NOW - 28}.000002 my-laptop claude[7]: Starting migration\n"
            f"{NOW - 28}.000003 my-laptop claude[7]: Error: investigate deployment\n"
            f"{NOW - 28}.000004 my-laptop claude[7]: Continue coding in https://claude.ai/code?environment=env_OK9\n"
            f"{NOW - 10}.000001 my-laptop claude[7]: Capacity: 0/32\n"
            f"{NOW - 10}.000002 my-laptop claude[7]: Continue coding in https://claude.ai/code?environment=env_OK9\n"
        )
    s9 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s9["state"], s9["capacity"], s9["capacity_verified"], s9["sessions"], s9["observation"], s9["connectivity_observation"], s9["occupancy_observation"]),
        ("Connected", "0/32", True, [], "verified", "verified", "verified"),
        "R8-06 Starting migration + Error: title never breaks bounded interval",
    )

    # 10) R8-06 active titles: `"Starting migration"` + `"Error: investigate deployment"` kept verbatim!
    sb.units(claude=True, claude_inv="inv-fresh-8")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-8"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[8]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[8]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[8]: Capacity: 2/32\n"
            f"{NOW - 18}.000002 my-laptop claude[8]: Starting migration\n"
            f"{NOW - 18}.000003 my-laptop claude[8]: Error: investigate deployment\n"
            f"{NOW - 18}.000004 my-laptop claude[8]: Continue coding in https://claude.ai/code?environment=env_OK10\n"
        )
    s10 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s10["state"], s10["capacity"], s10["capacity_verified"], s10["sessions"]),
        ("Connected", "2/32", True, ["Starting migration", "Error: investigate deployment"]),
        "R8-06 active Starting migration + Error: titles preserved",
    )

    # 11) R9-06: Session title `"Continue coding the migration"` inside `Capacity: 2/32` MUST NOT
    #     terminate footer discovery early or let `"Error: investigate deployment"` leak as Error!
    sb.units(claude=True, claude_inv="inv-fresh-9")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-9"), "w") as f:
        f.write(
            f"{NOW - 30}.000001 my-laptop claude[9]: Remote Control server for my-laptop\n"
            f"{NOW - 29}.000001 my-laptop claude[9]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 28}.000001 my-laptop claude[9]: Capacity: 2/32\n"
            f"{NOW - 28}.000002 my-laptop claude[9]: Continue coding the migration\n"
            f"{NOW - 28}.000003 my-laptop claude[9]: Error: investigate deployment\n"
            f"{NOW - 28}.000004 my-laptop claude[9]: Continue coding in https://claude.ai/code?environment=env_OK9\n"
            f"{NOW - 10}.000001 my-laptop claude[9]: Capacity: 0/32\n"
            f"{NOW - 10}.000002 my-laptop claude[9]: Continue coding in https://claude.ai/code?environment=env_OK9\n"
        )
    s11 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s11["state"], s11["capacity"], s11["capacity_verified"], s11["sessions"], s11["observation"], s11["connectivity_observation"], s11["occupancy_observation"]),
        ("Connected", "0/32", True, [], "verified", "verified", "verified"),
        "R9-06 Continue coding prose title never breaks bounded interval",
    )

    # 12) R9-06 active titles: `"Continue coding the migration"` + `"Error: investigate deployment"` kept verbatim!
    sb.units(claude=True, claude_inv="inv-fresh-10")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-10"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[10]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[10]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[10]: Capacity: 2/32\n"
            f"{NOW - 18}.000002 my-laptop claude[10]: Continue coding the migration\n"
            f"{NOW - 18}.000003 my-laptop claude[10]: Error: investigate deployment\n"
            f"{NOW - 18}.000004 my-laptop claude[10]: Continue coding in https://claude.ai/code?environment=env_OK11\n"
        )
    s12 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s12["state"], s12["capacity"], s12["capacity_verified"], s12["sessions"]),
        ("Connected", "2/32", True, ["Continue coding the migration", "Error: investigate deployment"]),
        "R9-06 active Continue coding prose + Error: titles preserved",
    )

    # 13) R10-07: Literal session title `"Capacity: 0/32"` inside a footer-bounded `Capacity: 1/32`
    #     block MUST remain a protected title slot (used == 1, NOT verified 0/32)!
    sb.units(claude=True, claude_inv="inv-fresh-11")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-11"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[11]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[11]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[11]: Capacity: 1/32\n"
            f"{NOW - 18}.000002 my-laptop claude[11]: Capacity: 0/32\n"
            f"{NOW - 18}.000003 my-laptop claude[11]: Continue coding in https://claude.ai/code?environment=env_OK\n"
        )
    s13 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s13["state"], s13["capacity"], s13["capacity_verified"], s13["sessions"], s13["link"]),
        ("Connected", "1/32", True, ["Capacity: 0/32"], "https://claude.ai/code?environment=env_OK"),
        "R10-07 interior Capacity: 0/32 title stays protected under outer 1/32",
    )

    # 14) R10-07 ambiguous unclosed conflict: `Capacity: 1/32` followed by `Capacity: 0/32` with NO footer -> unverified!
    sb.units(claude=True, claude_inv="inv-fresh-12")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-12"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[12]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[12]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[12]: Capacity: 1/32\n"
            f"{NOW - 18}.000002 my-laptop claude[12]: Capacity: 0/32\n"
        )
    s14 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s14["capacity_verified"], s14["occupancy_observation"]),
        (False, "unverified"),
        "R10-07 ambiguous unclosed Capacity conflict is never verified 0/32",
    )

    # 15) R10-04: Claude dashboard links reject extra query params (`&token=CANARY_QUERY`) and ignore title links!
    sb.units(claude=True, claude_inv="inv-fresh-13")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-13"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[13]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[13]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[13]: Capacity: 1/32\n"
            f"{NOW - 18}.000002 my-laptop claude[13]: Check https://claude.ai/code?environment=env_TITLE_ONLY\n"
            f"{NOW - 18}.000003 my-laptop claude[13]: Continue coding in https://claude.ai/code?environment=env_OK&token=CANARY_QUERY\n"
        )
    sb.start_daemon()
    frames_15, _, _ = sb.collect("--stream")
    s15 = frames_15[-1]["claude"]["workers"]["server"]
    eq(s15["link"], None, "R10-04 Claude query-param link & title link both rejected")
    assert "CANARY_QUERY" not in json.dumps(frames_15), "R10-04 CANARY_QUERY leaked into Claude frames"
    snap15 = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
    assert b"CANARY_QUERY" not in snap15, "R10-04 CANARY_QUERY leaked into last-snapshot.json"

    # 16) R11-06: Truncated `Capacity: 2/32` with footer-shaped title (`env_TITLE`) + `Capacity: 0/32`
    #     title MUST stay ambiguous/unverified (NEVER verified 0/32!) and MUST NOT emit `env_TITLE`!
    sb.units(claude=True, claude_inv="inv-fresh-14")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-14"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[14]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[14]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[14]: Capacity: 2/32\n"
            f"{NOW - 18}.000002 my-laptop claude[14]: Continue coding in https://claude.ai/code?environment=env_TITLE\n"
            f"{NOW - 18}.000003 my-laptop claude[14]: Capacity: 0/32\n"
        )
    s16 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s16["capacity_verified"], s16["occupancy_observation"], s16["link"]),
        (False, "unverified", None),
        "R11-06 ambiguous truncated block with footer-shaped + 0/32 titles never verifies 0/32 or leaks title link",
    )

    # 17) R12-05: Truncated `Capacity: 2/32` with `Notes` + footer-shaped title (`env_TITLE`) at slot 2
    #     (no real daemon footer at exact slot 3) MUST stay ambiguous/unverified and NEVER emit `env_TITLE`!
    sb.units(claude=True, claude_inv="inv-fresh-15")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-15"), "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[15]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[15]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[15]: Capacity: 2/32\n"
            f"{NOW - 18}.000002 my-laptop claude[15]: Notes\n"
            f"{NOW - 18}.000003 my-laptop claude[15]: Continue coding in https://claude.ai/code?environment=env_TITLE\n"
        )
    s17 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s17["state"], s17["connectivity_observation"], s17["capacity_verified"], s17["occupancy_observation"], s17["link"]),
        ("Connected", "verified", False, "unverified", None),
        "R12-05 truncated 2/32 block with short footer in slot 2 stays unverified and never emits title link",
    )

    # 18) R13-04 (a): Without invocation filtering, a declared session title starting with
    #     `"Remote Control server for "` MUST NOT forge a start boundary or expose a footer-shaped title link!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            f"Id={rc}\nLoadState=loaded\nActiveState=active\nSubState=running\n"
            f"ActiveEnterTimestamp=@{NOW - 30}\nInvocationID=\n"
        )
    recent_rc = os.path.join(sb.fx, f"{rc}.recent.unix")
    with open(recent_rc, "w") as f:
        f.write(
            f"{NOW - 20}.000001 my-laptop claude[16]: Remote Control server for my-laptop\n"
            f"{NOW - 19}.000001 my-laptop claude[16]: ✔ Connected · my-laptop · Ready\n"
            f"{NOW - 18}.000001 my-laptop claude[16]: Capacity: 2/32\n"
            f"{NOW - 18}.000002 my-laptop claude[16]: Remote Control server for my-laptop (debug)\n"
            f"{NOW - 18}.000003 my-laptop claude[16]: Continue coding in https://claude.ai/code?environment=env_SPOOF\n"
            f"{NOW - 18}.000004 my-laptop claude[16]: Continue coding in https://claude.ai/code?environment=env_REAL\n"
        )
    s18 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s18["state"], s18["capacity"], s18["capacity_verified"], s18["link"]),
        ("Connected", "2/32", True, "https://claude.ai/code?environment=env_REAL"),
        "R13-04(a) unscoped spoofed start title inside block never leaks env_SPOOF",
    )

    # 19) R13-04 & R14-04: `Capacity: 65/65` (> MAX_VERIFIED_CAPACITY=64) MUST NEVER certify as
    #     verified or extract any link (even with a 66th-slot footer!), while `Capacity: 64/64`
    #     with a genuine 65th-slot footer verifies cleanly!
    sb.units(claude=True, claude_inv="inv-fresh-65")
    lines65 = [
        f"{NOW - 20}.000001 my-laptop claude[17]: Remote Control server for my-laptop\n",
        f"{NOW - 19}.000001 my-laptop claude[17]: ✔ Connected · my-laptop · Ready\n",
        f"{NOW - 18}.000001 my-laptop claude[17]: Capacity: 65/65\n",
    ] + [
        f"{NOW - 18}.{idx + 2:06d} my-laptop claude[17]: Session {idx}\n" for idx in range(1, 65)
    ] + [
        f"{NOW - 18}.000090 my-laptop claude[17]: Continue coding in https://claude.ai/code?environment=env_TITLE_65\n",
    ]
    inv65_path = os.path.join(sb.fx, f"{rc}.inv.inv-fresh-65")
    with open(inv65_path, "w") as f:
        f.write("".join(lines65))
    s19_trunc = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s19_trunc["capacity_verified"], s19_trunc["occupancy_observation"], s19_trunc["link"]),
        (False, "unverified", None),
        "R13-04(b) Capacity 65/65 truncated at footer-shaped 65th title stays unverified with no link",
    )
    with open(inv65_path, "a") as f:
        f.write(f"{NOW - 18}.000091 my-laptop claude[17]: Continue coding in https://claude.ai/code?environment=env_REAL_65\n")
    s19_full = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s19_full["capacity_verified"], s19_full["occupancy_observation"], s19_full["link"]),
        (False, "unverified", None),
        "R14-04 Capacity 65/65 (> MAX_VERIFIED_CAPACITY=64) never verifies or extracts link",
    )

    # 19b) Positive control: `Capacity: 64/64` (<= MAX_VERIFIED_CAPACITY) with real 65th footer verifies cleanly!
    sb.units(claude=True, claude_inv="inv-fresh-64")
    lines64 = [
        f"{NOW - 20}.000001 my-laptop claude[18]: Remote Control server for my-laptop\n",
        f"{NOW - 19}.000001 my-laptop claude[18]: ✔ Connected · my-laptop · Ready\n",
        f"{NOW - 18}.000001 my-laptop claude[18]: Capacity: 64/64\n",
    ] + [
        f"{NOW - 18}.{idx + 2:06d} my-laptop claude[18]: Session {idx}\n" for idx in range(1, 65)
    ] + [
        f"{NOW - 18}.000091 my-laptop claude[18]: Continue coding in https://claude.ai/code?environment=env_REAL_64\n",
    ]
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-fresh-64"), "w") as f:
        f.write("".join(lines64))
    s19_64 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s19_64["capacity"], s19_64["capacity_verified"], s19_64["link"], len(s19_64["sessions"])),
        ("64/64", True, "https://claude.ai/code?environment=env_REAL_64", 64),
        "R14-04 Capacity 64/64 with genuine 65th footer verifies cleanly",
    )

    # 20) R14-04: Truncated journal tail (>= 200 records where top records are orphaned titles of a
    #     clipped block mimicking Connected + Capacity: 0/32 + dashboard footer) MUST fail closed!
    sb.units(claude=True, claude_inv="inv-trunc-200")
    trunc200 = [
        f"{NOW - 18}.{idx:06d} my-laptop claude[19]: Orphaned title {idx}\n" for idx in range(1, 77)
    ] + [
        f"{NOW - 18}.000077 my-laptop claude[19]: ✔ Connected · my-laptop · Ready\n",
        f"{NOW - 18}.000078 my-laptop claude[19]: Capacity: 0/32\n",
        f"{NOW - 18}.000079 my-laptop claude[19]: Continue coding in https://claude.ai/code?environment=env_SPOOF_TRUNC\n",
    ] + [
        f"{NOW - 18}.{idx:06d} my-laptop claude[19]: Tail filler {idx}\n" for idx in range(80, 205)
    ]
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-trunc-200"), "w") as f:
        f.write("".join(trunc200))
    s20 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s20["capacity_verified"], s20["occupancy_observation"], s20["link"]),
        (False, "unverified", None),
        "R14-04 truncated 200-record tail danger zone never verifies spoofed 0/32 or leaks link",
    )
    assert any("-n 200" in c for c in sb.calls_log()), "R14-04 collector must fetch bounded -n 200 Claude tail"

    # 21) R15-04: 200 raw timestamped records including an empty timestamped record yield 199
    #     filtered entries (< 200), yet raw_record_count == 200 MUST still activate the truncation
    #     danger zone and block spoofed leading records + link!
    sb.units(claude=True, claude_inv="inv-trunc-empty-200")
    trunc_empty_200 = [
        f"{NOW - 18}.000001 my-laptop claude[20]: ✔ Connected · my-laptop · Ready\n",
        f"{NOW - 18}.000002 my-laptop claude[20]: Capacity: 0/32\n",
        f"{NOW - 18}.000003 my-laptop claude[20]: Continue coding in https://claude.ai/code?environment=env_EMPTY_TRUNC\n",
        f"{NOW - 18}.000004 my-laptop claude[20]: \n",
    ] + [
        f"{NOW - 18}.{idx:06d} my-laptop claude[20]: Heartbeat filler {idx}\n" for idx in range(5, 201)
    ]
    eq(len(trunc_empty_200), 200, "R15-04 fixture must emit exactly 200 raw timestamped records")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-trunc-empty-200"), "w") as f:
        f.write("".join(trunc_empty_200))
    s21 = last(sb.collect("--offline")[0])["claude"]["workers"]["server"]
    eq(
        (s21["capacity_verified"], s21["occupancy_observation"], s21["link"]),
        (False, "unverified", None),
        "R15-04 200 raw records (199 filtered) MUST activate truncation danger zone and block spoofed link",
    )


@test("strict holder allowlist & legacy/poisoned event cache reclassification (R2-04)")
def _(sb):
    canaries = [
        "CANARY_HELD_FILE_111",
        "CANARY_JOURNAL_HOLDER_222",
        "CANARY_LEGACY_CACHE_333",
        "CANARY_V2_CACHE_444",
    ]
    # Poison .held file, journal holder message, legacy v1 cache, and tampered v2 cache!
    with open(os.path.join(sb.run, "codex-remote-control-watchdog.held"), "w") as f:
        f.write("CANARY_HELD_FILE_111\n")
    with open(os.path.join(sb.fx, "codex-remote-control.service.cat"), "w") as f:
        f.write("phone link held by CANARY_JOURNAL_HOLDER_222 on this computer; not restarting\n")
    with open(os.path.join(sb.fx, "codex-remote-control.service.unix"), "w") as f:
        f.write(f"{MIDNIGHT + 7000}.000001 h codex-remote-control-watchdog[22]: phone link held by CANARY_JOURNAL_HOLDER_222 on this computer; not restarting\n")
    sb.write(".cache/agent-usage/codex-events-v1.json", {
        "day": MIDNIGHT, "cursor": "c1",
        "state": {"restarts": 0, "relay_misses": 0, "recent": [{"at": MIDNIGHT + 10, "kind": "held", "msg": "phone link held by CANARY_LEGACY_CACHE_333 on this computer; not restarting"}]},
    }, 0o600)
    sb.write(".cache/agent-usage/codex-events-v2.json", {
        "day": MIDNIGHT, "cursor": "c1",
        "state": {"restarts": 0, "relay_misses": 0, "recent": [{"at": MIDNIGHT + 10, "kind": "held", "msg": "phone link held by CANARY_V2_CACHE_444 on this computer; not restarting"}]},
    }, 0o600)

    frames, _, _ = sb.collect("--stream")
    wd = frames[-1]["codex"]["workers"]["watchdog"]
    eq(wd["relay_held_by"], "another Codex app", "canary held file collapses to allowlisted generic name")
    eq(wd["last_message"], "phone link held by another Codex app on this computer; not restarting", "canary journal holder collapses")

    out_blob = json.dumps(frames)
    for c in canaries:
        assert c not in out_blob, f"canary {c!r} leaked to NDJSON"
        assert c not in sb.last_stderr, f"canary {c!r} leaked to stderr"
    for fname in ("last-snapshot.json", "codex-events-v2.json"):
        data = open(sb.path(".cache/agent-usage", fname), "rb").read()
        for c in canaries:
            assert c.encode() not in data, f"canary {c!r} leaked to {fname}"


@test("Gemini daemon honest & invocation-scoped state (R2-13, R7-07): stale Connected & Ready instance name stay Unknown/unverified")
def _(sb):
    gd = "antigravity-cli-daemon.service"
    # 1) Language server listening alone -> Unknown / unverified
    with open(os.path.join(sb.fx, f"{gd}.cat"), "w") as f:
        f.write("Language server listening on 127.0.0.1:41234\n")
    d = last(sb.collect("--offline")[0])["gemini"]["workers"]["daemon"]
    eq((d["service_active"], d["state"], d["observation"]), (True, "Unknown", "unverified"), "listening alone is never Connected")

    # 2) R7-07: Prior startup's Connected followed by fresh startup + Instance name containing "Ready"
    #    with NO new status line -> MUST stay Unknown / unverified (and keep Instance name)!
    with open(os.path.join(sb.fx, f"{gd}.cat"), "w") as f:
        f.write(
            "[RemoteControl] Starting Antigravity daemon\n"
            "✔ Connected · https://antigravity.google.com/remote/env_OLD\n"
            "[RemoteControl] Starting Antigravity daemon\n"
            "[RemoteControl] Instance name: Ready-Workstation\n"
        )
    d2 = last(sb.collect("--offline")[0])["gemini"]["workers"]["daemon"]
    eq(
        (d2["state"], d2["observation"], d2["instance_name"]),
        ("Unknown", "unverified", "Ready-Workstation"),
        "R7-07 stale Connected & Ready instance name stay Unknown/unverified",
    )

    # 3) R7-07: Invocation-scoped journal for a fresh invocation with no status yet -> Unknown / unverified
    sb.units(gemini=True, gemini_inv="inv-gem-fresh")
    with open(os.path.join(sb.fx, f"{gd}.inv.inv-gem-fresh"), "w") as f:
        f.write(f"{NOW - 5}.000001 my-laptop agy[99]: [RemoteControl] Starting Antigravity daemon\n")
    d3 = last(sb.collect("--offline")[0])["gemini"]["workers"]["daemon"]
    eq((d3["state"], d3["observation"]), ("Unknown", "unverified"), "R7-07 fresh invocation without status stays unverified")

    # 4) R8-07: Unscoped fallback (InvocationID empty) with activation t=200 and stale Connected at t=198
    #    MUST reject pre-activation status (zero -5s grace!) and emit Unknown / unverified!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            "Id=antigravity-cli-daemon.service\nLoadState=loaded\nActiveState=active\n"
            "SubState=running\nActiveEnterTimestamp=@200\nInvocationID=\n"
        )
    recent_unix = os.path.join(sb.fx, f"{gd}.recent.unix")
    with open(recent_unix, "w") as f:
        f.write("198.000001 my-laptop agy[99]: ✔ Connected · https://antigravity.google.com/remote/env_STALE198\n")
    d4 = last(sb.collect("--offline")[0])["gemini"]["workers"]["daemon"]
    eq(
        (d4["state"], d4["observation"], d4["link"]),
        ("Unknown", "unverified", "https://antigravity.google.com"),
        "R8-07 unscoped fallback t=198 < since=200 MUST stay Unknown/unverified",
    )

    # 5) R8-07 positive control: Unscoped fallback with strictly post-activation t=200 >= since=200 IS verified!
    with open(recent_unix, "w") as f:
        f.write("200.000001 my-laptop agy[99]: ✔ Connected · https://antigravity.google.com/remote/env_FRESH200\n")
    d5 = last(sb.collect("--offline")[0])["gemini"]["workers"]["daemon"]
    eq(
        (d5["state"], d5["observation"], d5["link"]),
        ("Connected", "verified", "https://antigravity.google.com/remote/env_FRESH200"),
        "R8-07 unscoped fallback t=200 >= since=200 verified",
    )

    # 6) R10-04: Gemini daemon rejects query params (`?token=CANARY_QUERY`) and ignores links in non-status prose!
    with open(recent_unix, "w") as f:
        f.write(
            "200.000001 my-laptop agy[99]: Note https://antigravity.google.com/remote/env_PROSE_ONLY\n"
            "201.000001 my-laptop agy[99]: ✔ Connected · https://antigravity.google.com/remote/env_OK?token=CANARY_QUERY\n"
        )
    sb.start_daemon()
    frames_g6, _, _ = sb.collect("--stream")
    d6 = frames_g6[-1]["gemini"]["workers"]["daemon"]
    eq(
        (d6["state"], d6["observation"], d6["link"]),
        ("Connected", "verified", "https://antigravity.google.com"),
        "R10-04 Gemini query-param link and non-status prose link both rejected",
    )
    assert "CANARY_QUERY" not in json.dumps(frames_g6), "R10-04 CANARY_QUERY leaked into Gemini frames"
    snap_g6 = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
    assert b"CANARY_QUERY" not in snap_g6, "R10-04 CANARY_QUERY leaked into Gemini snapshot"

    # 7) R11-05: Gemini instance_name requires anchored metadata line AND runs full credential redaction!
    with open(recent_unix, "w") as f:
        f.write(
            "200.000001 my-laptop agy[99]: [RemoteControl] Starting Antigravity daemon\n"
            "201.000001 my-laptop agy[99]: [RemoteControl] Instance name: lab token=CANARY_HOST\n"
            "202.000001 my-laptop agy[99]: Prose mentioning Instance name: spoofed-host\n"
            "203.000001 my-laptop agy[99]: [RemoteControl] Connected\n"
        )
    frames_g7, _, _ = sb.collect("--stream")
    d7 = frames_g7[-1]["gemini"]["workers"]["daemon"]
    inst7 = d7.get("instance_name") or ""
    assert "lab" in inst7 and "CANARY_HOST" not in inst7 and "spoofed-host" not in inst7, f"R11-05 bad instance_name: {d7}"
    assert "CANARY_HOST" not in json.dumps(frames_g7), "R11-05 CANARY_HOST leaked into Gemini frames"
    snap_g7 = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
    assert b"CANARY_HOST" not in snap_g7, "R11-05 CANARY_HOST leaked into Gemini snapshot"


@test("per-provider 32-window cap (R13-10) & 1 MiB shared serialization cap (R2-07): bounded, valid JSON, and recovers")
def _(sb):
    sb.start_daemon()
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


@test("complete non-vacuous credential redaction (R3-02..R19-05): all 164 shared corpus canaries + raw 0x9B/0xFF/0xE2 bytes + empty journal records")
def _(sb):
    # Load ALL 164 shared corpus canaries from verify/redaction-corpus.json and verify NON-VACUOUSLY:
    # every canary runs in its own uncapped title, journal record (R11-04), or interactive session
    # slot, asserting BOTH every `must_contain` tag SURVIVES in emitted output AND every `forbidden`
    # secret is ABSENT from emitted frames, stderr, AND saved last-snapshot.json!
    corpus_path = os.path.join(REPO, "verify", "redaction-corpus.json")
    with open(corpus_path, "r", encoding="utf-8") as cf:
        corpus = json.load(cf)
    all_items = corpus["canaries"]
    eq(len(all_items), 164, "expected all 164 shared redaction corpus canaries")

    # Add legacy R3-02..R7-01 extra edge cases with explicit benign tags so nothing is vacuous
    jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJDQU5BUllfSldUIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
    extra_single = [
        {"name": "r3_json_pw", "input": "x01 " + r'{"password":"CANARY_JSON_PW","passwd":"CANARY_PASSWD"}', "forbidden": ["CANARY_JSON_PW", "CANARY_PASSWD"], "must_contain": ["x01"]},
        {"name": "r3_cookie", "input": "x02 Cookie: sid=CANARY_COOKIE_1; session=CANARY_COOKIE_2", "forbidden": ["CANARY_COOKIE_1", "CANARY_COOKIE_2"], "must_contain": ["x02"]},
        {"name": "r3_auth_hdr", "input": "x03 Authorization: Bearer CANARY_BEARER_TOKEN", "forbidden": ["CANARY_BEARER_TOKEN"], "must_contain": ["x03"]},
        {"name": "r4_proxy_hdr", "input": "x04 Proxy-Authorization: Token CANARY_PROXY", "forbidden": ["CANARY_PROXY"], "must_contain": ["x04"]},
        {"name": "r4_json_cookie", "input": 'x05 {"err":"Cookie: custom=CANARY_CK"}', "forbidden": ["CANARY_CK"], "must_contain": ["x05"]},
        {"name": "r4_json_sid", "input": 'x06 {"sid":"TEST_JSON_SID","session":"TEST_JSON_SESSION"}', "forbidden": ["TEST_JSON_SID", "TEST_JSON_SESSION"], "must_contain": ["x06"]},
        {"name": "r5_unterm_json", "input": 'x07 {"password":"CANARY_LONG', "forbidden": ["CANARY_LONG"], "must_contain": ["x07"]},
        {"name": "r6_unterm_esc", "input": 'x08 {"password":"ignored\\"CANARY_ESC_TAIL', "forbidden": ["CANARY_ESC_TAIL"], "must_contain": ["x08"]},
        {"name": "r6_spaced", "input": "x09 password = CANARY_SP_EQ passphrase = CANARY_PP_EQ", "forbidden": ["CANARY_SP_EQ", "CANARY_PP_EQ"], "must_contain": ["x09"]},
        {"name": "r6_jwt", "input": f"x10 tok {jwt}", "forbidden": ["JDQU5BUllfSldU", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"], "must_contain": ["x10"]},
    ]
    extra_multi = [
        {"name": "r4_multiline_json", "input": 'm01 {\n  "password":\n  "CANARY_MULTI"\n}', "forbidden": ["CANARY_MULTI"], "must_contain": ["m01"]},
    ]

    single_items = [it for it in all_items if "\n" not in it["input"]] + extra_single
    multi_items = [it for it in all_items if "\n" in it["input"]] + extra_multi

    # 1) Plant EVERY multiline canary as its own short (< 80 char) interactive Claude session so ZERO
    #    are truncated away (R9-08 non-vacuous proof!).
    for idx, it in enumerate(multi_items):
        proc = sb.spawn(sb.path(f".local/share/claude/versions/2.1.{idx}/claude"))
        sb.write(f".claude/sessions/{proc.pid}.json", {
            "pid": proc.pid,
            "kind": "interactive",
            "entrypoint": "cli",
            "name": it["input"],
        })
    time.sleep(0.15)

    # 2) Run single-line canaries in batches of <= 20 (< MAX_CLAUDE_SESSIONS=32) through Claude server
    #    titles + live snapshot saving, verifying EVERY must_contain survives & ZERO forbidden leaks!
    sb.start_daemon()
    batch_size = 20
    for start in range(0, len(single_items), batch_size):
        batch = single_items[start : start + batch_size]
        with open(os.path.join(sb.fx, "claude-remote-control.service.cat"), "w") as f:
            f.write(
                "Remote Control server for my-laptop\n"
                "✔ Connected · my-laptop · Ready\n"
                f"Capacity: {len(batch)}/32\n"
                + "".join(f"{it['input']}\n" for it in batch)
                + "Continue coding in https://claude.ai/code?environment=env_OK9\n"
            )
        frames, _, _ = sb.collect("--stream")
        final = frames[-1]
        server_titles = final["claude"]["workers"]["server"]["sessions"]
        eq(len(server_titles), len(batch), f"R9-08 batch {start} emitted every title without drop")
        titles_joined = "\n".join(server_titles)
        sess_names = "\n".join(final["claude"]["workers"]["sessions"]["not_connected"])
        live_blob = json.dumps(frames)
        snap_bytes = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
        snap_obj = json.loads(snap_bytes.decode("utf-8"))
        snap_titles = "\n".join(snap_obj["claude"]["workers"]["server"]["sessions"])
        snap_sess = "\n".join(snap_obj["claude"]["workers"]["sessions"]["not_connected"])

        for it in batch:
            for m in it["must_contain"]:
                assert m in titles_joined, f"R9-08 single canary {it['name']} dropped tag {m!r} in {server_titles!r}"
                assert m in snap_titles, f"R9-08 single canary {it['name']} tag {m!r} missing from snapshot"
            for forb in it["forbidden"]:
                assert forb not in live_blob, f"R9-01 canary {it['name']} leaked {forb!r} to frames"
                assert forb not in sb.last_stderr, f"R9-01 canary {it['name']} leaked {forb!r} to stderr"
                assert forb.encode() not in snap_bytes, f"R9-01 canary {it['name']} leaked {forb!r} to snapshot"

        if start == 0:
            for it in multi_items:
                for m in it["must_contain"]:
                    assert m in sess_names, f"R9-08 multiline canary {it['name']} dropped tag {m!r} in {sess_names!r}"
                    assert m in snap_sess, f"R9-08 multiline canary {it['name']} tag {m!r} missing from snapshot"
                for forb in it["forbidden"]:
                    assert forb not in live_blob, f"R9-01 multiline canary {it['name']} leaked {forb!r} to frames"
                    assert forb not in sb.last_stderr, f"R9-01 multiline canary {it['name']} leaked {forb!r} to stderr"
                    assert forb.encode() not in snap_bytes, f"R9-01 multiline canary {it['name']} leaked {forb!r} to snapshot"

    # 3) R11-04: Verify ALL multiline corpus canaries ALSO pass through the real timestamped
    #    `journalctl -o short-unix` multiline journal path (`parse_journal_records` preserves
    #    record boundaries + exact indentation until AFTER redaction!).
    sb.units(claude=True, claude_inv="inv-r11-04-ml")
    rc = "claude-remote-control.service"
    ml_lines = [
        f"{NOW - 30}.000001 my-laptop claude[44]: Remote Control server for my-laptop\n",
        f"{NOW - 29}.000001 my-laptop claude[44]: ✔ Connected · my-laptop · Ready\n",
        f"{NOW - 28}.000001 my-laptop claude[44]: Capacity: {len(multi_items)}/32\n",
    ]
    for idx, it in enumerate(multi_items):
        ml_lines.append(f"{NOW - 27}.{idx + 1:06d} my-laptop claude[44]: {it['input']}\n")
    ml_lines.append(f"{NOW - 26}.000001 my-laptop claude[44]: Continue coding in https://claude.ai/code?environment=env_ML11\n")
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-r11-04-ml"), "w", encoding="utf-8") as f:
        f.write("".join(ml_lines))
    frames_ml, _, _ = sb.collect("--stream")
    ml_titles = frames_ml[-1]["claude"]["workers"]["server"]["sessions"]
    eq(len(ml_titles), len(multi_items), "R11-04 journal emitted every multiline title")
    ml_titles_joined = "\n".join(ml_titles)
    ml_blob = json.dumps(frames_ml)
    ml_snap_bytes = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
    ml_snap_text = ml_snap_bytes.decode("utf-8")
    for it in multi_items:
        for m in it["must_contain"]:
            assert m in ml_titles_joined, f"R11-04 journal canary {it['name']} dropped tag {m!r} in {ml_titles!r}"
            assert m in ml_snap_text, f"R11-04 journal canary {it['name']} tag {m!r} missing from snapshot"
        for forb in it["forbidden"]:
            assert forb not in ml_blob, f"R11-04 journal canary {it['name']} leaked {forb!r} to frames"
            assert forb not in sb.last_stderr, f"R11-04 journal canary {it['name']} leaked {forb!r} to stderr"
            assert forb.encode() not in ml_snap_bytes, f"R11-04 journal canary {it['name']} leaked {forb!r} to snapshot"

    # 4) R12-02 & Neon R13-01 (raw invalid-UTF-8 bytes 0x9B/0x90/0xFF/0xE2-0x9B from subprocess
    #    stdout) + R12-08 (empty timestamped journal record owns its indented continuation lines):
    sb.units(claude=True, claude_inv="inv-r12-raw-c1")
    raw_journal = (
        f"{NOW - 30}.000001 my-laptop claude[45]: Remote Control server for my-laptop\n".encode("utf-8")
        + f"{NOW - 29}.000001 my-laptop claude[45]: ✔ Connected · my-laptop · Ready\n".encode("utf-8")
        + f"{NOW - 28}.000001 my-laptop claude[45]: Capacity: 6/32\n".encode("utf-8")
        + f"{NOW - 27}.000001 my-laptop claude[45]: r12raw1 ".encode("utf-8")
        + b"\x9b31msk-ant-api99123456\x9b0m\n"
        + f"{NOW - 27}.000002 my-laptop claude[45]: r12raw2 ".encode("utf-8")
        + b"\x90dcs\x07sk-ant-api88654321\n"
        + f"{NOW - 27}.000003 my-laptop claude[45]: r13ff ".encode("utf-8")
        + b"\xffsk-ant-api77112233\n"
        + f"{NOW - 27}.000004 my-laptop claude[45]: r13e2 ".encode("utf-8")
        + b"\xe2\x9b31msk-ant-api66445566\n"
        + f"{NOW - 27}.000005 my-laptop claude[45]: r12empty_prev password: |\n".encode("utf-8")
        + f"{NOW - 27}.000006 my-laptop claude[45]: \n  r12empty_owned password: |\n    CANARY_EMPTY_REC\n".encode("utf-8")
        + f"{NOW - 26}.000001 my-laptop claude[45]: Continue coding in https://claude.ai/code?environment=env_R12C1\n".encode("utf-8")
    )
    with open(os.path.join(sb.fx, f"{rc}.inv.inv-r12-raw-c1"), "wb") as f:
        f.write(raw_journal)
    frames_raw, _, _ = sb.collect("--stream")
    raw_titles = frames_raw[-1]["claude"]["workers"]["server"]["sessions"]
    eq(len(raw_titles), 6, f"R12-02/R13-01/R12-08 expected 6 distinct titles, got {raw_titles!r}")
    raw_titles_joined = "\n".join(raw_titles)
    raw_blob = json.dumps(frames_raw)
    raw_snap = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
    for tag in ("r12raw1", "r12raw2", "r13ff", "r13e2", "r12empty_prev", "r12empty_owned"):
        assert tag in raw_titles_joined, f"R12-02/R13-01/R12-08 lost benign tag {tag!r} in {raw_titles!r}"
    assert "r12empty_owned" in raw_titles[5], f"R12-08 empty timestamped record merged into previous entry: {raw_titles!r}"
    for secret in ("sk-ant-api99123456", "sk-ant-api88654321", "sk-ant-api77112233", "sk-ant-api66445566", "CANARY_EMPTY_REC"):
        assert secret not in raw_blob, f"R12-02/R13-01/R12-08 leaked {secret!r} to frames"
        assert secret not in sb.last_stderr, f"R12-02/R13-01/R12-08 leaked {secret!r} to stderr"
        assert secret.encode() not in raw_snap, f"R12-02/R13-01/R12-08 leaked {secret!r} to snapshot"


@test("typed observation & Codex daemon failure vs stopped separation (R3-04) + writable cache rejection (R3-06)")
def _(sb):
    # 1) Managed Codex daemon is running and its control socket exists, but the socket rejects/closes
    #    immediately (failed connection, NOT stopped service!).
    sb.spawn(sb.path(".codex/packages/app-server-daemon/releases/0.0/bin/codex"), "app-server", "--remote-control")
    sock_path = sb.path(".codex/app-server-control/app-server-control.sock")
    os.makedirs(os.path.dirname(sock_path), exist_ok=True)
    # Bind a real Unix listener that accepts and immediately closes without WS upgrade (fails daemon RPC)
    bad_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    bad_srv.bind(sock_path)
    bad_srv.listen(4)
    stop_flag = [False]

    def reject_loop():
        bad_srv.settimeout(0.2)
        while not stop_flag[0]:
            try:
                c, _ = bad_srv.accept()
                c.close()
            except socket.timeout:
                continue
            except OSError:
                break

    thr = threading.Thread(target=reject_loop, daemon=True)
    thr.start()
    time.sleep(0.2)
    try:
        # Run without --offline so Codex tries the real failing daemon socket (Claude live limits stays off -> 0 internet calls)
        w = last(sb.collect("--stream")[0])
        svc = w["codex"]["workers"]["service"]
        eq((svc["running"], svc["service_state"]), (True, "running"), "running daemon stays running")
        assert svc["relay"]["status"] != "service not running", f"failed daemon RPC misclassified as stopped: {svc}"
        eq(svc["relay"]["status"], "unknown", "failed daemon RPC reports unknown relay")
        eq(svc["relay"]["observation"], "unavailable", "failed daemon RPC marked unavailable")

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
    finally:
        stop_flag[0] = True
        bad_srv.close()
        thr.join(timeout=2)
        if os.path.exists(sock_path):
            os.unlink(sock_path)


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
    sb.start_daemon()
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


@test("systemd transitional states (R4-04) & run-start anchored collection_day/collected_at (R4-10)")
def _(sb):
    # Part A (R4-04): transitional states activating/deactivating/reloading stay null + exact service_state!
    with open(os.path.join(sb.fx, "units.txt"), "w") as f:
        f.write(
            "Id=claude-remote-control.service\nActiveState=activating\nSubState=start-pre\nInvocationID=inv-act\n\n"
            "Id=antigravity-cli-daemon.service\nActiveState=deactivating\nSubState=stop-sigterm\n\n"
            "Id=codex-remote-control.service\nActiveState=active\nSubState=running\n\n"
            "Id=codex-remote-control.timer\nActiveState=reloading\nSubState=running\n\n"
            "Id=rex.service\nLoadState=not-found\nActiveState=inactive\nSubState=dead\nMainPID=0\n\n"
            "Id=rex.socket\nLoadState=not-found\nActiveState=inactive\nSubState=dead\n"
        )
    w = last(sb.collect("--offline")[0])
    cs = w["claude"]["workers"]["server"]
    gd = w["gemini"]["workers"]["daemon"]
    cw = w["codex"]["workers"]["watchdog"]
    eq((cs["service_active"], cs["service_state"]), (None, "activating"), "Claude activating never collapses to false")
    eq((gd["service_active"], gd["service_state"]), (None, "deactivating"), "Gemini deactivating never collapses to false")
    eq((cw["timer_active"], cw["timer_state"]), (None, "reloading"), "Codex timer reloading never collapses to false")

    # Part B (R4-10): collection_day & collected_at are anchored ONCE at run start across all streamed frames + snapshot!
    sb.units()
    sb.start_daemon()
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


@test("Codex accountId-only wire & cache alignment (R8-03), Claude sessions dir failures (R8-04), Codex empty relay (R8-05)")
def _(sb):
    # 1) R8-03: Codex accountId-only account emits account_id on wire, tags usage/tokens/_meta,
    #    allows same-account stale fallback, and isolates a second accountId!
    sb.start_daemon()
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

    # 2) R8-05: Empty relay status string from daemon -> unknown / unverified (never stopped!)
    sb.set_codex({"relay": ""})
    w_rel = last(sb.collect("--stream")[0])["codex"]["workers"]["service"]["relay"]
    eq((w_rel["status"], w_rel["observation"]), ("unknown", "unverified"), "R8-05 empty relay status is unverified")

    # 3) R8-04: Claude sessions directory PermissionDenied -> unavailable; corrupt JSON -> unverified; absent -> verified
    sess_dir = sb.path(".claude/sessions")
    os.makedirs(sess_dir, exist_ok=True)
    os.chmod(sess_dir, 0o000)
    try:
        if os.geteuid() != 0:
            s_unavail = last(sb.collect("--offline")[0])["claude"]["workers"]["sessions"]
            eq(s_unavail["observation"], "unavailable", "R8-04 unreadable sessions dir is unavailable")
    finally:
        os.chmod(sess_dir, 0o700)

    sb.write(".claude/sessions/corrupt.json", "{not-valid-json")
    s_unver = last(sb.collect("--offline")[0])["claude"]["workers"]["sessions"]
    eq(s_unver["observation"], "unverified", "R8-04 corrupt session JSON is unverified")

    shutil.rmtree(sess_dir)
    s_absent = last(sb.collect("--offline")[0])["claude"]["workers"]["sessions"]
    eq(
        s_absent,
        {"total": 0, "connected": 0, "not_connected": [], "observation": "verified"},
        "R8-04 missing sessions dir is verified 0",
    )


@test("Round 13 hardening: Codex relay redaction (R12-04), mid-collection account switch (R12-06), 256-char identity (R12-09), Gemini 99.9% precision (R12-11)")
def _(sb):
    # 1) R12-04: Codex relay serverName runs full credential redaction and status enforces strict allowlist!
    sb.start_daemon()
    for bad_name, forbidden in [
        ("lab token=TEST_HOST_R1204", "TEST_HOST_R1204"),
        ("lab password: alpha, TEST_TAIL_R1204", "TEST_TAIL_R1204"),
    ]:
        sb.set_codex({"relay": "connected", "relayServerName": bad_name})
        frames_r, _, _ = sb.collect("--stream")
        rel = frames_r[-1]["codex"]["workers"]["service"]["relay"]
        eq((rel["status"], rel["observation"]), ("connected", "verified"), "R12-04 valid status stays verified")
        assert "lab" in (rel.get("name") or ""), f"R12-04 benign relay name prefix lost: {rel}"
        assert forbidden not in json.dumps(frames_r), f"R12-04 leaked {forbidden!r} to frames"
        assert forbidden not in sb.last_stderr, f"R12-04 leaked {forbidden!r} to stderr"
        snap_r = open(sb.path(".cache/agent-usage/last-snapshot.json"), "rb").read()
        assert forbidden.encode() not in snap_r, f"R12-04 leaked {forbidden!r} to snapshot"

    sb.set_codex({"relay": "connected token=LEAK_STAT_R1204", "relayServerName": "clean-box"})
    frames_bad_st, _, _ = sb.collect("--stream")
    rel_bad = frames_bad_st[-1]["codex"]["workers"]["service"]["relay"]
    eq((rel_bad["status"], rel_bad["observation"]), ("unknown", "unverified"), "R12-04 non-allowlisted relay status rejected")
    assert "LEAK_STAT_R1204" not in json.dumps(frames_bad_st), "R12-04 leaked injected relay status"

    # 2) R12-06: Mid-collection Codex account switch (Account A -> Account B triggered right on
    #    account/rateLimits/read) MUST discard the mismatched limits payload with `account_changed`
    #    and MUST NOT emit or cache cross-account limits (tested on BOTH daemon WS and private stdio)!
    cache_usage = sb.path(".cache/agent-usage/codex-usage-last.json")
    for mode in ("daemon", "private"):
        if os.path.exists(cache_usage):
            os.unlink(cache_usage)
        if mode == "private":
            sb.stop_daemon()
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
        eq(cu.get("error_code"), "account_changed", f"R12-06 ({mode}) must reject mid-collection account switch: {cu}")
        assert "windows" not in cu, f"R12-06 ({mode}) leaked mismatched windows: {cu}"
        assert not os.path.exists(cache_usage), f"R12-06 ({mode}) cached mismatched usage to disk!"

    # 3) R12-09: Account identifiers > 256 chars rejected as unavailable; distinct 200-char IDs sharing
    #    a 160-char prefix are preserved in full without truncation and NEVER collide in cache!
    sb.start_daemon()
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
    #    (NOT `account_changed`!) on BOTH daemon WS and private stdio, discards limits, writes ZERO
    #    cache, and uses distinct JSON-RPC IDs (1 initial, 7 limits post-check, 8 usage post-check)!
    id_log_path = os.path.join(sb.root, "codex-ids.log")
    os.environ["FAKE_CODEX_ID_LOG"] = id_log_path
    try:
        for mode in ("daemon", "private"):
            if os.path.exists(cache_usage):
                os.unlink(cache_usage)
            if os.path.exists(id_log_path):
                os.unlink(id_log_path)
            if mode == "private":
                sb.stop_daemon()
            else:
                sb.start_daemon()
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
                f"R13-07 ({mode}) failed post-read must emit account_verification_unavailable: {cu_pf}",
            )
            assert "windows" not in cu_pf, f"R13-07 ({mode}) leaked unverified windows: {cu_pf}"
            assert not os.path.exists(cache_usage), f"R13-07 ({mode}) cached unverified usage!"
            id_lines = open(id_log_path, "r").read().splitlines()
            acct_ids = {line.split(":", 1)[0] for line in id_lines if line.endswith(":account/read")}
            assert "1" in acct_ids and "7" in acct_ids and "8" in acct_ids, (
                f"Neon R13-05 ({mode}) expected distinct account/read RPC IDs {{1,7,8}}, got {acct_ids} ({id_lines})"
            )
    finally:
        os.environ.pop("FAKE_CODEX_ID_LOG", None)

    # 7) R13-06: Untagged account-scoped placeholder in last-snapshot.json MUST NEVER appear in Frame 1!
    sb.start_daemon()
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
    sb.start_daemon()
    sb.set_codex({"slow": {"account/usage/read": 0.12}})
    sb.collect("--stream")  # warm caches once
    warm = []
    for _ in range(100):
        _, first, _ = sb.collect("--stream")
        warm.append(first * 1000.0)
    warm.sort()
    wp50, wp95, wp99 = warm[50], warm[95], warm[99]
    print(f"    [warm Frame 1 (n=100): p50={wp50:.1f} ms, p95={wp95:.1f} ms, p99={wp99:.1f} ms, max={warm[-1]:.1f} ms]")
    assert wp95 <= 50.0, f"warm Frame 1 p95={wp95:.1f} ms exceeded 50 ms budget"

    cold = []
    cache_dir = sb.path(".cache/agent-usage")
    for _ in range(100):
        shutil.rmtree(cache_dir, ignore_errors=True)
        _, first, _ = sb.collect("--stream")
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
