#!/usr/bin/env bash
# Tests remote-workers/codex-remote-control-watchdog in a sandbox: a fake HOME with a fake Codex
# (status from a file, restarts recorded), fake Codex log/state databases, a fake `systemd-run`,
# and stand-in managed / stray / unrelated processes. Never touches real Codex, services or files.
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
T=$(mktemp -d)
PIDS=()
cleanup() {
    local p
    for p in "${PIDS[@]}"; do
        pkill -P "$p" 2>/dev/null || true
        kill "$p" 2>/dev/null || true
    done
    rm -rf -- "$T"
}
trap cleanup EXIT

# Build a tiny compiled stand-in binary named `codex` BEFORE changing HOME so rustup finds its toolchain.
RUSTC=$(command -v rustc || echo "$HOME/.cargo/bin/rustc")
mkdir -p "$T/procs"
"$RUSTC" -O - -o "$T/procs/codex" <<'RSEOF' || { echo "failed to build stand-in codex binary" >&2; exit 1; }
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, Ordering};

static GOT_TERM: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

extern "C" fn handle_term(_sig: i32) {
    GOT_TERM.store(true, Ordering::SeqCst);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut sock_path: Option<String> = None;
    let mut _listener = None;
    if std::env::var_os("STANDIN_BIND").is_some() {
        let mut i = 1;
        while i < args.len() {
            let sock = if args[i] == "--listen" && i + 1 < args.len() {
                args[i + 1].strip_prefix("unix://")
            } else {
                args[i].strip_prefix("--listen=unix://")
            };
            if let Some(path) = sock {
                let _ = std::fs::remove_file(path);
                if let Some(p) = std::path::Path::new(path).parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                _listener = Some(UnixListener::bind(path).expect("bind stand-in sock"));
                sock_path = Some(path.to_string());
                break;
            }
            i += 1;
        }
    }
    if std::env::var_os("STANDIN_IGNORE_TERM").is_some() {
        // SIGTERM (15) -> SIG_IGN (1)
        unsafe { signal(15, 1); }
        loop { std::thread::park(); }
    }
    if std::env::var_os("STANDIN_REPLACE_SOCK_ON_TERM").is_some() {
        unsafe { signal(15, handle_term as *const () as usize); }
        while !GOT_TERM.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Replace the socket with a brand-new inode before exiting!
        drop(_listener);
        if let Some(path) = sock_path {
            let _ = std::fs::remove_file(&path);
            let _new_sock = UnixListener::bind(&path).expect("rebind replacement sock");
            std::mem::forget(_new_sock);
        }
        std::process::exit(0);
    }
    if let Ok(pid_file) = std::env::var("STANDIN_REPLACE_LIVE_PIDFILE") {
        unsafe { signal(15, handle_term as *const () as usize); }
        while !GOT_TERM.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Replace with a LIVE accepting Unix listener process before exiting (R4-06).
        drop(_listener);
        if let Some(path) = sock_path {
            let _ = std::fs::remove_file(&path);
            let script = r#"
import os, socket, sys, time
path, pidfile = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(path)
s.listen(8)
with open(pidfile, "w") as f:
    f.write(str(os.getpid()))
while True:
    try:
        c, _ = s.accept()
        c.close()
    except OSError:
        time.sleep(0.05)
"#;
            let _ = std::process::Command::new("python3")
                .args(["-I", "-c", script, &path, &pid_file])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            for _ in 0..100 {
                if std::path::Path::new(&pid_file).exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        std::process::exit(0);
    }
    loop { std::thread::park(); }
}
RSEOF

export HOME="$T/home" XDG_RUNTIME_DIR="$T/run"
mkdir -p "$HOME/.local/bin" "$HOME/.codex/packages/app-server-daemon" "$HOME/.codex/app-server-control" "$XDG_RUNTIME_DIR" "$T/bin"
chmod 700 "$XDG_RUNTIME_DIR"

cat > "$HOME/.local/bin/codex" <<'EOF'
#!/bin/sh
case "$*" in
  "remote-control start --json") printf '{"status":"%s"}\n' "$(cat "$HOME/status")" ;;
  *)
    if [ "$*" = "app-server daemon restart" ] && [ -f "$HOME/pause-restart" ]; then
      : > "$HOME/restart-entered"
      i=0
      while [ ! -f "$HOME/release-restart" ] && [ "$i" -lt 200 ]; do
        sleep 0.05
        i=$((i + 1))
      done
    fi
    echo "$*" >> "$HOME/codex-calls"
    if [ -f "$HOME/fail-cmd" ] && grep -qxF "$*" "$HOME/fail-cmd"; then
      exit 1
    fi
    ;;
esac
EOF
printf '#!/bin/sh\nwhile [ "$1" != "--" ]; do shift; done; shift; exec "$@"\n' > "$T/bin/systemd-run"
chmod +x "$HOME/.local/bin/codex" "$T/bin/systemd-run"
export PATH="$T/bin:$PATH"

# The stand-in managed service: a copy of bash under the managed path, with the service's arguments.
cp "$(command -v bash)" "$HOME/.codex/packages/app-server-daemon/codex"
"$HOME/.codex/packages/app-server-daemon/codex" -c 'sleep 600; :' app-server --remote-control 2>/dev/null &
SVC=$!
PIDS+=("$SVC")
sleep 0.3

pass=0 fail=0
check() {
    if [ "$1" = "$2" ]; then
        pass=$((pass + 1))
        echo "PASS $3"
    else
        fail=$((fail + 1))
        echo "FAIL $3: got [$1], want [$2]"
    fi
}
db() { python3 -I - "$@" <<'EOF'
import sqlite3, sys, time
home, what = sys.argv[1], sys.argv[2]
if what == "logs":
    c = sqlite3.connect(f"{home}/.codex/logs_2.sqlite")
    c.execute("create table if not exists logs (id integer primary key, ts integer, process_uuid text, feedback_log_body text)")
    c.execute("delete from logs")
    if sys.argv[3] != "none":
        body = 'failed to connect: HTTP error: 409 Conflict, body: {"detail":"Remote app server already online"}'
        c.execute("insert into logs (ts, process_uuid, feedback_log_body) values (?, ?, ?)", (int(time.time()) - int(sys.argv[4]), f"pid:{sys.argv[3]}:ab", body))
else:
    c = sqlite3.connect(f"{home}/.codex/state_5.sqlite")
    c.execute("create table if not exists remote_control_enrollments (app_server_client_name text, server_id text, remote_control_enabled integer)")
    c.execute("delete from remote_control_enrollments")
    c.executemany("insert into remote_control_enrollments values (?, ?, 1)", [("", "srv"), ("Codex Desktop", "srv"), ("Other", "other-srv")])
c.commit()
EOF
}
run() { bash "$REPO/remote-workers/codex-remote-control-watchdog" "$@" 2>&1; }
stop_stray() { bash "$REPO/remote-workers/codex-remote-stop-stray" "$@" 2>&1; }
ino_of() { stat -c '%d:%i' "$1" 2>/dev/null || echo missing; }
held() { cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.held" 2>/dev/null; }
restarts() { local n; n=$(grep -c 'daemon restart' "$HOME/codex-calls" 2>/dev/null) || true; echo "${n:-0}"; }
mode_of() { stat -c '%a' "$1" 2>/dev/null || echo missing; }

pgrep -u "$(id -u)" -f 'app-server --remote-control' | grep -qx "$SVC" || { echo "stand-in service did not start"; exit 1; }
db "$HOME" state

# 1. Refused with 409 while Codex Desktop holds the link: note it once, never restart.
echo errored > "$HOME/status"; db "$HOME" logs "$SVC" 20
check "$(run)" "phone link held by Codex Desktop on this computer; not restarting" "409: names the holder"
check "$(held)" "Codex Desktop" "409: writes the holder note"
check "$(mode_of "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.held")" "600" "409: holder note is mode 0600"
check "$(run)" "" "409 again: stays quiet"
check "$(restarts)" "0" "409: no restart"

# 2. The link comes back: say so, drop the note.
echo connected > "$HOME/status"
check "$(run)" "connected again" "connected: reports recovery"
check "$(held)" "" "connected: note removed"
check "$(run)" "" "connected again: quiet"

# 3. A 409 older than 3 minutes is not evidence: back to normal misses, restart on the third.
echo errored > "$HOME/status"; db "$HOME" logs "$SVC" 400
check "$(run)" "relay status=errored (miss 1 of 3)" "old 409: counts a miss"
check "$(mode_of "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "600" "miss counter is mode 0600"
db "$HOME" logs none
check "$(run)" "relay status=errored (miss 2 of 3)" "no 409: second miss"

# 3b. --check-only with 2 pre-existing misses MUST be strictly read-only:
#     never calls `codex`, never restarts the running service, and never mutates $STATE or $HELD!
CONTROL_SOCK="$HOME/.codex/app-server-control/app-server-control.sock"
# Start a minimal Unix WebSocket relay status server on $CONTROL_SOCK for --check-only read-only tests.
python3 -I - "$CONTROL_SOCK" "$HOME/status" <<'PYEOF' &
import base64, hashlib, json, os, socket, struct, sys

sock_path, status_file = sys.argv[1], sys.argv[2]
if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(8)

def recv_exact(c, n):
    b = b""
    while len(b) < n:
        ch = c.recv(n - len(b))
        if not ch:
            raise EOFError()
        b += ch
    return b

def read_ws(c):
    h = recv_exact(c, 2)
    op, masked, length = h[0] & 0xF, bool(h[1] & 0x80), h[1] & 0x7F
    if length == 126:
        length = struct.unpack("!H", recv_exact(c, 2))[0]
    mask = recv_exact(c, 4) if masked else b""
    data = recv_exact(c, length)
    if masked:
        data = bytes(x ^ mask[i % 4] for i, x in enumerate(data))
    return op, data

def send_ws(c, obj):
    raw = json.dumps(obj).encode()
    hdr = bytes([0x81, len(raw)]) if len(raw) < 126 else struct.pack("!BBH", 0x81, 126, len(raw))
    c.sendall(hdr + raw)

while True:
    c, _ = srv.accept()
    try:
        c.settimeout(2.0)
        req = b""
        while b"\r\n\r\n" not in req:
            ch = c.recv(4096)
            if not ch:
                break
            req += ch
        key = ""
        for line in req.decode("ascii", "ignore").split("\r\n"):
            if line.lower().startswith("sec-websocket-key:"):
                key = line.split(":", 1)[1].strip()
        acc = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        c.sendall(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acc}\r\n\r\n".encode())
        while True:
            op, data = read_ws(c)
            if op == 8:
                break
            if op != 1:
                continue
            msg = json.loads(data.decode())
            if msg.get("method") == "initialize":
                send_ws(c, {"jsonrpc": "2.0", "id": msg["id"], "result": {"userAgent": "test"}})
            elif msg.get("method") == "remoteControl/status/read":
                st = open(status_file).read().strip()
                send_ws(c, {"jsonrpc": "2.0", "id": msg["id"], "result": {"status": st}})
    except Exception:
        pass
    finally:
        c.close()
PYEOF
CHECK_SOCK_PID=$!
PIDS+=("$CHECK_SOCK_PID")
sleep 0.2

# Case A: errored status + 2 pre-existing misses -> --check-only exits 1, leaves misses=2 & restarts=0
out_co=$(run --check-only); rc_co=$?
check "$rc_co" "1" "--check-only returns non-zero when errored"
check "$out_co" "relay status=errored" "--check-only reports status without restarting"
check "$(restarts)" "0" "--check-only: zero restarts even with 2 prior misses"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "--check-only: leaves misses=2 untouched"

# Case B: connected status + 2 pre-existing misses + pre-existing held note -> --check-only STILL leaves $STATE and $HELD untouched!
printf 'Codex Desktop\n' > "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.held"
echo connected > "$HOME/status"
out_co_ok=$(run --check-only); rc_co_ok=$?
check "$rc_co_ok" "0" "--check-only returns 0 when connected"
check "$out_co_ok" "relay status=connected" "--check-only reports connected status"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "--check-only (connected): leaves misses=2 untouched"
check "$(held)" "Codex Desktop" "--check-only (connected): leaves held note untouched"

# Case C: errored + 409 held + 2 pre-existing misses -> --check-only exits 0 and STILL leaves misses=2 untouched!
rm -f "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.held"
echo errored > "$HOME/status"; db "$HOME" logs "$SVC" 10
out_co_held=$(run --check-only); rc_co_held=$?
check "$rc_co_held" "0" "--check-only returns 0 when held by another Codex app"
check "$out_co_held" "phone link held by Codex Desktop on this computer; not restarting" "--check-only reports holder"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "--check-only (409 held): leaves misses=2 untouched"
check "$(held)" "" "--check-only (409 held): does NOT write held file"
db "$HOME" logs none

# Stop helper check-only socket before continuing
kill "$CHECK_SOCK_PID" 2>/dev/null || true
wait "$CHECK_SOCK_PID" 2>/dev/null || true
rm -f "$CONTROL_SOCK"

# 3b2. --stop-stray with running managed daemon, 2 pre-existing misses, and an UNRELATED Unix listener:
#      MUST leave managed daemon, unrelated listener, and misses=2 100% untouched!
STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$T/unrelated-running.sock" &
UNREL_RUN_PID=$!; PIDS+=("$UNREL_RUN_PID")
sleep 0.2
out_ss_unrel=$(run --stop-stray); rc_ss_unrel=$?
check "$rc_ss_unrel" "0" "--stop-stray exits 0 when only unrelated listener exists"
check "$(kill -0 "$UNREL_RUN_PID" 2>/dev/null && echo alive || echo dead)" "alive" "--stop-stray leaves unrelated listener alive"
check "$(kill -0 "$SVC" 2>/dev/null && echo alive || echo dead)" "alive" "--stop-stray leaves managed daemon alive"
check "$(restarts)" "0" "--stop-stray never restarts managed daemon even with 2 prior misses"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "--stop-stray leaves misses=2 untouched"

# 3b3. --stop-stray AND dedicated codex-remote-stop-stray with running managed daemon, 2 pre-existing
#      misses, and a GENUINE blocking stray on $CONTROL_SOCK:
#      MUST stop ONLY the blocking stray, automatically unlink the unchanged abandoned socket (WITHOUT
#      the test deleting it!), and leave managed daemon, unrelated listener, and misses=2 untouched!
STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
GENUINE_RUN_STRAY=$!; PIDS+=("$GENUINE_RUN_STRAY")
sleep 0.25
out_ss_blk=$(run --stop-stray); rc_ss_blk=$?
check "$rc_ss_blk" "0" "--stop-stray exits 0 after stopping confirmed blocker"
check "$(kill -0 "$GENUINE_RUN_STRAY" 2>/dev/null && echo alive || echo dead)" "dead" "--stop-stray stops confirmed control-socket blocker"
check "$([ -e "$CONTROL_SOCK" ] && echo exists || echo removed)" "removed" "--stop-stray automatically unlinks abandoned unchanged socket"
check "$(kill -0 "$UNREL_RUN_PID" 2>/dev/null && echo alive || echo dead)" "alive" "--stop-stray preserves unrelated listener"
check "$(kill -0 "$SVC" 2>/dev/null && echo alive || echo dead)" "alive" "--stop-stray preserves managed daemon"
check "$(restarts)" "0" "--stop-stray triggers zero restarts on managed daemon"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "--stop-stray still leaves misses=2 untouched"

# 3b4. Direct codex-remote-stop-stray helper (R3-01, R3-07):
#      a) Normal termination + automatic abandoned socket removal
STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
HELPER_STRAY=$!; PIDS+=("$HELPER_STRAY")
sleep 0.25
out_h1=$(stop_stray); rc_h1=$?
check "$rc_h1" "0" "codex-remote-stop-stray exits 0 after verified termination"
check "$(kill -0 "$HELPER_STRAY" 2>/dev/null && echo alive || echo dead)" "dead" "codex-remote-stop-stray confirms blocker exited"
check "$([ -e "$CONTROL_SOCK" ] && echo exists || echo removed)" "removed" "codex-remote-stop-stray automatically unlinks abandoned socket"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "codex-remote-stop-stray leaves misses=2 untouched"

#      b) Process ignoring SIGTERM -> exits non-zero, reports unresolved stop, leaves process & socket untouched!
STANDIN_BIND=1 STANDIN_IGNORE_TERM=1 "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
STUBBORN_STRAY=$!; PIDS+=("$STUBBORN_STRAY")
sleep 0.25
stubborn_ino=$(ino_of "$CONTROL_SOCK")
out_stub=$(stop_stray --timeout-ms 400); rc_stub=$?
check "$rc_stub" "1" "ignored SIGTERM: codex-remote-stop-stray exits non-zero"
check "$(printf '%s\n' "$out_stub" | grep -c 'ignored SIGTERM')" "1" "ignored SIGTERM: reports unresolved stop accurately"
check "$(kill -0 "$STUBBORN_STRAY" 2>/dev/null && echo alive || echo dead)" "alive" "ignored SIGTERM: live process still running"
check "$(ino_of "$CONTROL_SOCK")" "$stubborn_ino" "ignored SIGTERM: leaves live control socket untouched"
# Same verified failure via watchdog --stop-stray
out_stub_wd=$(run --stop-stray --timeout-ms 400); rc_stub_wd=$?
check "$rc_stub_wd" "1" "ignored SIGTERM via watchdog --stop-stray: exits non-zero"
check "$(ino_of "$CONTROL_SOCK")" "$stubborn_ino" "ignored SIGTERM via watchdog --stop-stray: socket untouched"
kill -9 "$STUBBORN_STRAY" 2>/dev/null || true
wait "$STUBBORN_STRAY" 2>/dev/null || true
rm -f "$CONTROL_SOCK"

#      c) Control socket replaced with a new inode before cleanup -> new socket MUST NOT be unlinked!
STANDIN_BIND=1 STANDIN_REPLACE_SOCK_ON_TERM=1 "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
REPLACER_STRAY=$!; PIDS+=("$REPLACER_STRAY")
sleep 0.25
old_sock_ino=$(ino_of "$CONTROL_SOCK")
out_rep=$(stop_stray --timeout-ms 1500); rc_rep=$?
new_sock_ino=$(ino_of "$CONTROL_SOCK")
check "$rc_rep" "1" "replaced socket: codex-remote-stop-stray exits non-zero"
check "$(printf '%s\n' "$out_rep" | grep -c 'replaced before cleanup')" "1" "replaced socket: reports replacement clearly"
check "$([ -S "$CONTROL_SOCK" ] && echo socket || echo gone)" "socket" "replaced socket: new socket was NOT removed"
check "$([ "$new_sock_ino" != "$old_sock_ino" ] && echo changed || echo same)" "changed" "replaced socket: new inode preserved"
wait "$REPLACER_STRAY" 2>/dev/null || true
rm -f "$CONTROL_SOCK"

#      d) Active replacement listener bound right before unlink (R4-06) -> MUST refuse unlink & leave listener alive!
LIVE_REPL_PIDFILE="$T/live-repl.pid"
rm -f "$LIVE_REPL_PIDFILE"
STANDIN_BIND=1 STANDIN_REPLACE_LIVE_PIDFILE="$LIVE_REPL_PIDFILE" "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
REPL_LIVE_STRAY=$!; PIDS+=("$REPL_LIVE_STRAY")
sleep 0.25
out_rep_live=$(stop_stray --timeout-ms 1500); rc_rep_live=$?
wait "$REPL_LIVE_STRAY" 2>/dev/null || true
LIVE_REPL_PID=$(cat "$LIVE_REPL_PIDFILE" 2>/dev/null || echo "")
[ -n "$LIVE_REPL_PID" ] && PIDS+=("$LIVE_REPL_PID")
check "$rc_rep_live" "1" "active replacement listener: codex-remote-stop-stray exits non-zero"
check "$([ -S "$CONTROL_SOCK" ] && echo socket || echo gone)" "socket" "active replacement listener: replacement socket NOT removed"
check "$([ -n "$LIVE_REPL_PID" ] && kill -0 "$LIVE_REPL_PID" 2>/dev/null && echo alive || echo dead)" "alive" "active replacement listener: replacement process alive"
live_conn=$(python3 -I - "$CONTROL_SOCK" <<'PYCONN'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(1.0)
try:
    s.connect(sys.argv[1])
    print("connected")
except OSError as e:
    print(f"err:{e}")
finally:
    s.close()
PYCONN
)
check "$live_conn" "connected" "active replacement listener: real AF_UNIX connect succeeds"
[ -n "$LIVE_REPL_PID" ] && kill "$LIVE_REPL_PID" 2>/dev/null || true
[ -n "$LIVE_REPL_PID" ] && wait "$LIVE_REPL_PID" 2>/dev/null || true
rm -f "$CONTROL_SOCK" "$LIVE_REPL_PIDFILE"

#      e) Direct verification of R4-06 helpers: indeterminate /proc/<pid>/stat (EACCES) never treated as
#         confirmed exit, AND final active-listener kernel probe refuses unlink even after a clear /proc scan!
r406_unit=$(python3 -I - "$REPO/remote-workers/codex-remote-stop-stray" "$T" <<'PYUNIT'
import errno, io, os, signal, socket, sys

helper_path, tmpdir = sys.argv[1], sys.argv[2]
with open(helper_path, "r", encoding="utf-8") as f:
    src = f.read()
body = src.split("<<'PYEOF'\n", 1)[1].rsplit("\nPYEOF", 1)[0]
ns = {"__name__": "stop_stray_test"}
exec(compile(body, helper_path, "exec"), ns)

def raise_eacces(*_a, **_kw):
    raise PermissionError(errno.EACCES, "permission denied")

def raise_enoent(*_a, **_kw):
    raise FileNotFoundError(errno.ENOENT, "no such file")

def return_malformed(*_a, **_kw):
    return io.StringIO("malformed-stat-without-paren")

assert ns["classify_target_exit"](12345, "999", open_fn=raise_eacces) == "indeterminate"
assert ns["classify_target_exit"](12345, "999", open_fn=raise_enoent) == "exited"
assert ns["classify_target_exit"](12345, "999", open_fn=return_malformed) == "indeterminate"

# Simulate an active listener winning the race right after the /proc/net/unix & /proc scan returned clear (same dev/ino):
live_sock = os.path.join(tmpdir, "r406-live-probe.sock")
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(live_sock)
srv.listen(4)
try:
    sid = ns["sock_identity"](live_sock)
    assert sid is not None and sid is not False
    assert ns["probe_socket_abandoned"](live_sock) == "active"
    rc = ns["verify_and_unlink_abandoned_socket"](
        os.getuid(), live_sock, sid, {live_sock}, unix_inodes_fn=lambda _p: set()
    )
    assert rc == 1, f"expected rc=1 for active listener, got {rc}"
    assert os.path.exists(live_sock), "active listener socket was erroneously unlinked!"
finally:
    srv.close()

# Now socket is genuinely closed/abandoned (ECONNREFUSED) -> probe returns 'abandoned' and unlink succeeds!
assert ns["probe_socket_abandoned"](live_sock) == "abandoned"
sid_dead = ns["sock_identity"](live_sock)
rc_dead = ns["verify_and_unlink_abandoned_socket"](os.getuid(), live_sock, sid_dead, {live_sock})
assert rc_dead == 0, f"expected rc=0 for abandoned socket, got {rc_dead}"
assert not os.path.exists(live_sock), "abandoned socket was not unlinked"

# R5-06: Indeterminate /proc/<pid>/fd (EACCES on listdir OR readlink) MUST propagate across the
# full scan, refuse socket deletion, and exit non-zero!
uid = os.getuid()
class FakeStat:
    st_uid = uid

def make_abandoned_sock(name):
    p = os.path.join(tmpdir, name)
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(p)
    s.listen(1)
    s.close()
    return p, ns["sock_identity"](p)

# Case 1: listdir("/proc/<same_uid>/fd") raises EACCES
s1, sid1 = make_abandoned_sock("r506-eacces-dir.sock")
def listdir_eacces(p):
    if p == "/proc":
        return ["424242"]
    raise PermissionError(errno.EACCES, "fd dir denied")
assert ns["any_uid_process_owns"](
    uid, {"socket:[999991]"}, listdir_fn=listdir_eacces, stat_fn=lambda _p: FakeStat()
) == "indeterminate"
rc1 = ns["verify_and_unlink_abandoned_socket"](
    uid, s1, sid1, {s1},
    listdir_fn=listdir_eacces, stat_fn=lambda _p: FakeStat(),
    unix_inodes_fn=lambda _p: {"socket:[999991]"},
)
assert rc1 == 1, f"R5-06 EACCES on fd dir must exit 1, got {rc1}"
assert os.path.exists(s1), "R5-06 EACCES on fd dir must NOT unlink socket!"
os.unlink(s1)

# Case 2: readlink("/proc/<same_uid>/fd/3") raises EACCES
s2, sid2 = make_abandoned_sock("r506-eacces-link.sock")
def listdir_one_fd(p):
    return ["424242"] if p == "/proc" else ["3"]
def readlink_eacces(_p):
    raise PermissionError(errno.EACCES, "fd link denied")
assert ns["any_uid_process_owns"](
    uid, {"socket:[999992]"},
    listdir_fn=listdir_one_fd, stat_fn=lambda _p: FakeStat(), readlink_fn=readlink_eacces,
) == "indeterminate"
rc2 = ns["verify_and_unlink_abandoned_socket"](
    uid, s2, sid2, {s2},
    listdir_fn=listdir_one_fd, stat_fn=lambda _p: FakeStat(), readlink_fn=readlink_eacces,
    unix_inodes_fn=lambda _p: {"socket:[999992]"},
)
assert rc2 == 1, f"R5-06 EACCES on fd readlink must exit 1, got {rc2}"
assert os.path.exists(s2), "R5-06 EACCES on fd readlink must NOT unlink socket!"
os.unlink(s2)

# Case 3: benign ENOENT (process exited mid-scan) returns 'clear' and abandoned socket unlinks cleanly
s3, sid3 = make_abandoned_sock("r506-enoent-clear.sock")
def listdir_enoent(p):
    if p == "/proc":
        return ["424242"]
    raise FileNotFoundError(errno.ENOENT, "gone")
assert ns["any_uid_process_owns"](
    uid, {"socket:[999993]"}, listdir_fn=listdir_enoent, stat_fn=lambda _p: FakeStat()
) == "clear"
rc3 = ns["verify_and_unlink_abandoned_socket"](
    uid, s3, sid3, {s3}, listdir_fn=listdir_enoent, stat_fn=lambda _p: FakeStat(),
)
assert rc3 == 0, f"R5-06 benign ENOENT must succeed, got {rc3}"
assert not os.path.exists(s3), "R5-06 benign ENOENT should unlink abandoned socket"

# Case 4 (R11-08): pidfd_open + pidfd_send_signal helper pins and signals via pidfd, handles ESRCH cleanly,
# and neither script contains legacy numeric `os.kill` or `kill -TERM` calls!
sent = []
def fake_send(fd, sig):
    sent.append((fd, sig))
    if fd == 9992:
        raise ProcessLookupError(errno.ESRCH, "already exited")
errs = ns["signal_pinned_targets"]([(101, "1", 9991), (102, "2", 9992)], signal.SIGTERM, send_fn=fake_send)
assert errs == [], f"R11-08 ESRCH must not be treated as error: {errs}"
assert sent == [(9991, signal.SIGTERM), (9992, signal.SIGTERM)], f"R11-08 unexpected sends: {sent}"
assert "os.kill(" not in src, "R11-08 codex-remote-stop-stray must not use numeric os.kill()"
assert "pidfd_open" in src and "pidfd_send_signal" in src, "R11-08 stop-stray must use pidfd_open + pidfd_send_signal"
wd_src = open(os.path.join(os.path.dirname(helper_path), "codex-remote-control-watchdog"), "r", encoding="utf-8").read()
assert "kill -TERM" not in wd_src and "os.kill(" not in wd_src, "R11-08 watchdog must not use numeric kill -TERM / os.kill()"
assert "pidfd_open" in wd_src and "pidfd_send_signal" in wd_src, "R11-08 watchdog must use pidfd_open + pidfd_send_signal"

# Case 5 (R12-10): pin_verified_strays_pidfd MUST propagate non-ESRCH pidfd_open errors (e.g. EMFILE),
# treat ESRCH as benign exit, and signal_pinned_targets MUST propagate non-ESRCH EPERM errors!
def fake_listdir_one(_p):
    return ["424242"]
def fake_verify_hit(pid, *_args):
    return (pid, "777")
def fake_pidfd_emfile(_pid, _flags):
    raise OSError(errno.EMFILE, "Too many open files")
pinned_em, errs_em = ns["pin_verified_strays_pidfd"](
    uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    pidfd_open_fn=fake_pidfd_emfile, verify_fn=fake_verify_hit, listdir_fn=fake_listdir_one,
)
assert pinned_em == [] and len(errs_em) == 1 and errs_em[0][0] == 424242, f"R12-10 EMFILE not propagated: {pinned_em}, {errs_em}"

def fake_pidfd_esrch(_pid, _flags):
    raise ProcessLookupError(errno.ESRCH, "No such process")
pinned_es, errs_es = ns["pin_verified_strays_pidfd"](
    uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    pidfd_open_fn=fake_pidfd_esrch, verify_fn=fake_verify_hit, listdir_fn=fake_listdir_one,
)
assert pinned_es == [] and errs_es == [], f"R12-10 ESRCH must stay benign: {pinned_es}, {errs_es}"

def fake_send_eperm(_fd, _sig):
    raise PermissionError(errno.EPERM, "Operation not permitted")
errs_ep = ns["signal_pinned_targets"]([(424242, "777", 9993)], signal.SIGTERM, send_fn=fake_send_eperm)
assert len(errs_ep) == 1 and errs_ep[0][0] == 424242, f"R12-10 EPERM not propagated: {errs_ep}"

# Case 6 (R13-08): Post-pin process metadata EACCES MUST return 'indeterminate' and propagate as a
# real pin error in BOTH `codex-remote-stop-stray` AND `codex-remote-control-watchdog` (closing pidfd
# and aborting bootstrap!), while unrelated non-dumpable processes (e.g. ssh-agent) stay 'absent'!
import io
class FakeBytesIO(io.BytesIO):
    def __enter__(self): return self
    def __exit__(self, *a): return False

def fake_open_codex_cmd(path, mode="r", **_kw):
    if path.endswith("/cmdline"):
        return FakeBytesIO(b"/usr/bin/codex\0app-server\0--listen\0unix:///s\0")
    if path.endswith("/stat"):
        return io.StringIO("424242 (codex) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0")
    raise FileNotFoundError(errno.ENOENT, "unexpected")

def fake_open_ssh_agent(path, mode="r", **_kw):
    if path.endswith("/cmdline"):
        return FakeBytesIO(b"/usr/bin/ssh-agent\0-D\0")
    raise FileNotFoundError(errno.ENOENT, "unexpected")

def fake_readlink_eacces(_p):
    raise PermissionError(errno.EACCES, "exe denied")

def fake_listdir_eacces_fd(_p):
    raise PermissionError(errno.EACCES, "fd denied")

def fake_open_stat_eacces(path, mode="r", **_kw):
    if path.endswith("/cmdline"):
        return FakeBytesIO(b"/usr/bin/codex\0app-server\0--listen\0unix:///s\0")
    raise PermissionError(errno.EACCES, "stat denied")

# 6a) codex-remote-stop-stray: EACCES on exe / fd / stat returns ('indeterminate', ...),
#     while ssh-agent (non-codex cmdline) returns ('absent', None) cleanly!
st_ssh, _ = ns["verify_one_stray_status"](
    424242, uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    stat_fn=lambda _p: FakeStat(), open_fn=fake_open_ssh_agent, readlink_fn=fake_readlink_eacces,
)
assert st_ssh == "absent", f"R13-08 unrelated non-dumpable process must stay absent, got {st_ssh}"

st_exe, _ = ns["verify_one_stray_status"](
    424242, uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    stat_fn=lambda _p: FakeStat(), open_fn=fake_open_codex_cmd, readlink_fn=fake_readlink_eacces,
)
assert st_exe == "indeterminate", f"R13-08 stop-stray exe EACCES must be indeterminate, got {st_exe}"

st_fd, _ = ns["verify_one_stray_status"](
    424242, uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    stat_fn=lambda _p: FakeStat(), open_fn=fake_open_codex_cmd,
    readlink_fn=lambda _p: "/usr/bin/codex", listdir_fn=fake_listdir_eacces_fd,
)
assert st_fd == "indeterminate", f"R13-08 stop-stray fd EACCES must be indeterminate, got {st_fd}"

st_st, _ = ns["verify_one_stray_status"](
    424242, uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    stat_fn=lambda _p: FakeStat(), open_fn=fake_open_stat_eacces,
    readlink_fn=lambda p: "/usr/bin/codex" if p.endswith("/exe") else "socket:[1]",
    listdir_fn=lambda _p: ["3"],
)
assert st_st == "indeterminate", f"R13-08 stop-stray stat EACCES must be indeterminate, got {st_st}"

# Post-pin EACCES in stop-stray pin_verified_strays_pidfd closes pidfd & records pin error!
calls_ss = [0]
closed_ss = []
def post_eacces_ss(*_a):
    calls_ss[0] += 1
    return ("verified", (424242, "777")) if calls_ss[0] == 1 else ("indeterminate", "exe unreadable: Permission denied")
p_ss, e_ss = ns["pin_verified_strays_pidfd"](
    uid, "/m/", "/m/", {"/s"}, {"socket:[1]"},
    pidfd_open_fn=lambda _p, _f: 8881,
    verify_status_fn=post_eacces_ss,
    close_fn=lambda fd: closed_ss.append(fd),
    listdir_fn=fake_listdir_one,
)
assert p_ss == [] and len(e_ss) == 1 and closed_ss == [8881], f"R13-08 stop-stray post-pin EACCES failed: {p_ss}, {e_ss}, {closed_ss}"

# 6b) Extract & test codex-remote-control-watchdog's terminate_strays_pidfd Python module directly!
wd_marker = "terminate_strays_pidfd() {\n    python3 -I - \"$MANAGED\" \"$CONTROL_SOCK\" \"$@\" <<'PYEOF'\n"
wd_idx = wd_src.index(wd_marker) + len(wd_marker)
wd_end = wd_src.index("\nPYEOF\n}", wd_idx)
wd_py = wd_src[wd_idx:wd_end]
wd_ns = {"__name__": "watchdog_unit_test"}
exec(compile(wd_py, "codex-remote-control-watchdog", "exec"), wd_ns)

wd_st_exe, _ = wd_ns["verify_pinned_status"](
    424242, "777", uid, "/m/", "/m/", {"/s"}, {"1"},
    stat_fn=lambda _p: FakeStat(), open_fn=fake_open_codex_cmd, readlink_fn=fake_readlink_eacces,
)
assert wd_st_exe == "indeterminate", f"R13-08 watchdog exe EACCES must be indeterminate, got {wd_st_exe}"

wd_st_fd, _ = wd_ns["verify_pinned_status"](
    424242, "777", uid, "/m/", "/m/", {"/s"}, {"1"},
    stat_fn=lambda _p: FakeStat(), open_fn=fake_open_codex_cmd,
    readlink_fn=lambda _p: "/usr/bin/codex", listdir_fn=fake_listdir_eacces_fd,
)
assert wd_st_fd == "indeterminate", f"R13-08 watchdog fd EACCES must be indeterminate, got {wd_st_fd}"

wd_st_enoent, _ = wd_ns["verify_pinned_status"](
    424242, "777", uid, "/m/", "/m/", {"/s"}, {"1"},
    stat_fn=lambda _p: (_ for _ in ()).throw(FileNotFoundError(errno.ENOENT, "gone")),
)
assert wd_st_enoent == "absent", f"R13-08 watchdog ENOENT must be absent, got {wd_st_enoent}"

closed_wd = []
p_wd, e_wd = wd_ns["pin_targets_pidfd"](
    {424242: "777"}, uid, "/m/", "/m/", {"/s"}, {"1"},
    pidfd_open_fn=lambda _p, _f: 8882,
    verify_status_fn=lambda *_a: ("indeterminate", "exe unreadable: Permission denied"),
    close_fn=lambda fd: closed_wd.append(fd),
)
assert p_wd == [] and len(e_wd) == 1 and closed_wd == [8882], f"R13-08 watchdog post-pin EACCES failed: {p_wd}, {e_wd}, {closed_wd}"

# Case 7 (R14-08): Extract & test watchdog's initial `stray_servers()` discovery directly across
# all 3 EACCES conditions: (a) /proc/net/unix EACCES, (b) candidate /proc/<pid>/exe EACCES, and
# (c) candidate /proc/<pid>/fd EACCES — plus verify bash never masks exit status via `< <(stray_servers)`!
disc_marker = "stray_servers() {\n    python3 -I - \"$MANAGED\" \"$CONTROL_SOCK\" <<'PYEOF'\n"
disc_idx = wd_src.index(disc_marker) + len(disc_marker)
disc_end = wd_src.index("\nPYEOF\n}", disc_idx)
disc_py = wd_src[disc_idx:disc_end]
disc_ns = {"__name__": "watchdog_discover_unit_test"}
exec(compile(disc_py, "codex-remote-control-watchdog:stray_servers", "exec"), disc_ns)

# (a) Socket-table /proc/net/unix EACCES -> non-empty errors!
def open_unix_eacces(path, *_a, **_kw):
    raise PermissionError(errno.EACCES, "unix table denied")
d_found_u, d_errs_u = disc_ns["discover_strays"](uid, "/m/", "/m/", {"/s"}, open_fn=open_unix_eacces)
assert d_found_u == [] and len(d_errs_u) == 1 and d_errs_u[0][0] == "proc_net_unix", f"R14-08(a) failed: {d_found_u}, {d_errs_u}"

def open_unix_and_codex(path, mode="r", **_kw):
    if path == "/proc/net/unix":
        return io.StringIO("Num       RefCount Protocol Flags    Type St Inode Path\n00000000: 00000002 00000000 00010000 0001 01 1 /s\n")
    return fake_open_codex_cmd(path, mode=mode)

def open_unix_and_ssh(path, mode="r", **_kw):
    if path == "/proc/net/unix":
        return io.StringIO("Num       RefCount Protocol Flags    Type St Inode Path\n00000000: 00000002 00000000 00010000 0001 01 1 /s\n")
    return fake_open_ssh_agent(path, mode=mode)

# (b) Candidate /proc/<pid>/exe EACCES -> non-empty errors! (Unrelated ssh-agent -> clean empty!)
d_found_exe, d_errs_exe = disc_ns["discover_strays"](
    uid, "/m/", "/m/", {"/s"},
    open_fn=open_unix_and_codex, listdir_fn=fake_listdir_one,
    stat_fn=lambda _p: FakeStat(), readlink_fn=fake_readlink_eacces,
)
assert d_found_exe == [] and len(d_errs_exe) == 1 and d_errs_exe[0][0] == 424242, f"R14-08(b) failed: {d_found_exe}, {d_errs_exe}"

d_found_ssh, d_errs_ssh = disc_ns["discover_strays"](
    uid, "/m/", "/m/", {"/s"},
    open_fn=open_unix_and_ssh, listdir_fn=fake_listdir_one,
    stat_fn=lambda _p: FakeStat(), readlink_fn=fake_readlink_eacces,
)
assert d_found_ssh == [] and d_errs_ssh == [], f"R14-08(b) ssh-agent false positive: {d_found_ssh}, {d_errs_ssh}"

# (c) Candidate /proc/<pid>/fd EACCES -> non-empty errors!
def listdir_proc_then_fd_eacces(p):
    if p == "/proc":
        return ["424242"]
    raise PermissionError(errno.EACCES, "fd dir denied")
d_found_fd, d_errs_fd = disc_ns["discover_strays"](
    uid, "/m/", "/m/", {"/s"},
    open_fn=open_unix_and_codex, listdir_fn=listdir_proc_then_fd_eacces,
    stat_fn=lambda _p: FakeStat(), readlink_fn=lambda _p: "/usr/bin/codex",
)
assert d_found_fd == [] and len(d_errs_fd) == 1 and d_errs_fd[0][0] == 424242, f"R14-08(c) failed: {d_found_fd}, {d_errs_fd}"
assert "< <(stray_servers)" not in wd_src, "R14-08 watchdog MUST NOT mask stray_servers exit status via process substitution"
print("ok")
PYUNIT
)
check "$r406_unit" "ok" "R4-06..R14-08 helpers: EACCES/malformed stat, /proc/fd EACCES, pidfd EMFILE/EPERM/ESRCH, post-pin & discovery EACCES"

#      f) R5-06 shared lock coordination: while cleanup lock is held, watchdog mutating run defers
#         (exit 75, zero restarts, misses=2 untouched), --check-only stays non-blocking, and after
#         unlock both watchdog and --stop-stray proceed cleanly with zero deadlock!
LOCK_HOLD_READY="$T/lock-ready"
rm -f "$LOCK_HOLD_READY"
python3 -I - "$XDG_RUNTIME_DIR/codex-remote-stop-stray.lock" "$LOCK_HOLD_READY" <<'PYLOCK' &
import fcntl, os, sys, time
lock_path, ready_path = sys.argv[1], sys.argv[2]
fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
fcntl.flock(fd, fcntl.LOCK_EX)
with open(ready_path, "w") as f:
    f.write("locked\n")
time.sleep(30)
PYLOCK
LOCK_HOLDER_PID=$!; PIDS+=("$LOCK_HOLDER_PID")
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    [ -f "$LOCK_HOLD_READY" ] && break
    sleep 0.05
done
out_busy=$(WATCHDOG_LOCK_WAIT_MS=200 run); rc_busy=$?
check "$rc_busy" "75" "R5-06 lock busy: watchdog mutating mode defers with exit 75"
check "$(printf '%s\n' "$out_busy" | grep -c 'repair lock busy')" "1" "R5-06 lock busy: reports deferral clearly"
check "$(restarts)" "0" "R5-06 lock busy: zero restarts while cleanup lock held"
check "$(cat "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses")" "2" "R5-06 lock busy: leaves misses=2 untouched"
# --check-only stays strictly read-only and does NOT block on the mutation lock!
out_co_locked=$(WATCHDOG_LOCK_WAIT_MS=200 run --check-only); rc_co_locked=$?
check "$rc_co_locked" "1" "R5-06 lock busy: --check-only returns immediately without waiting on lock"
kill "$LOCK_HOLDER_PID" 2>/dev/null || true
wait "$LOCK_HOLDER_PID" 2>/dev/null || true
rm -f "$LOCK_HOLD_READY"
# After lock release, --stop-stray completes cleanly with zero deadlock!
out_ss_after=$(run --stop-stray); rc_ss_after=$?
check "$rc_ss_after" "0" "R5-06 after lock release: --stop-stray succeeds with zero deadlock"

#      g) R6-02 reverse-direction lock contention: pause watchdog #1 INSIDE its protected 3rd-miss
#         restart section and prove flock IS genuinely held on disk (blocks both a second mutating
#         watchdog with exit 75 AND `codex-remote-stop-stray`) until watchdog #1 completes!
rm -f "$HOME/restart-entered" "$HOME/release-restart"
: > "$HOME/pause-restart"
printf '2\n' > "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses"
run > "$T/wd1.out" 2>&1 &
WD1_PID=$!; PIDS+=("$WD1_PID")
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
    [ -f "$HOME/restart-entered" ] && break
    sleep 0.05
done
check "$([ -f "$HOME/restart-entered" ] && echo entered || echo missed)" "entered" "R6-02 reverse lock: watchdog #1 paused inside protected restart"
flock_held=$(python3 -I - "$XDG_RUNTIME_DIR/codex-remote-stop-stray.lock" <<'PYFLOCK'
import fcntl, os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.flock(fd, fcntl.LOCK_UN)
        print("unlocked")
    except BlockingIOError:
        print("locked")
finally:
    os.close(fd)
PYFLOCK
)
check "$flock_held" "locked" "R6-02 reverse lock: flock genuinely held while watchdog #1 is inside repair"
out_wd2=$(WATCHDOG_LOCK_WAIT_MS=200 run); rc_wd2=$?
check "$rc_wd2" "75" "R6-02 reverse lock: second mutating watchdog defers with exit 75"
stop_stray > "$T/ss-blocked.out" 2>&1 &
SS_BLK_PID=$!; PIDS+=("$SS_BLK_PID")
sleep 0.25
check "$(kill -0 "$SS_BLK_PID" 2>/dev/null && echo blocked || echo exited-early)" "blocked" "R6-02 reverse lock: codex-remote-stop-stray blocks while watchdog #1 holds lock"
: > "$HOME/release-restart"
wait "$WD1_PID"; rc_wd1=$?
wait "$SS_BLK_PID"; rc_ss_blk2=$?
rm -f "$HOME/pause-restart" "$HOME/restart-entered" "$HOME/release-restart"
check "$rc_wd1" "0" "R6-02 reverse lock: watchdog #1 finishes cleanly after release"
check "$rc_ss_blk2" "0" "R6-02 reverse lock: codex-remote-stop-stray unblocks and succeeds after watchdog #1 releases lock"
# Restore misses=2 & clear the synthetic restart call before continuing with the existing 3rd-miss test!
rm -f "$HOME/codex-calls"
printf '2\n' > "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses"

kill "$UNREL_RUN_PID" 2>/dev/null || true
wait "$UNREL_RUN_PID" 2>/dev/null || true
rm -f "$T/unrelated-running.sock"

# Now real 3rd miss restarts cleanly.
check "$(run | tail -n 1)" "restarting background service" "no 409: restarts on the third miss"
check "$(restarts)" "1" "no 409: exactly one restart"

# 3c. Failed restart on 3rd miss exits non-zero (never hides failure as exit 0).
printf 'app-server daemon restart\n' > "$HOME/fail-cmd"
printf '2\n' > "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses"
out_fr=$(run); rc_fr=$?
rm -f "$HOME/fail-cmd"
check "$rc_fr" "1" "failed restart exits non-zero"
check "$(printf '%s\n' "$out_fr" | tail -n 1)" "restart failed" "failed restart reports failure"

# 4. Misses, then a 409: the note replaces the miss count; a later plain miss starts from 1.
db "$HOME" logs none; run >/dev/null
db "$HOME" logs "$SVC" 5
check "$(run)" "phone link held by Codex Desktop on this computer; not restarting" "miss then 409: holder"
db "$HOME" logs none
check "$(run)" "relay status=errored (miss 1 of 3)" "409 gone, still errored: counting restarts from 1"
check "$(held)" "" "409 gone: note removed"

# 5. A 409 from another process (an old service pid) does not count.
db "$HOME" logs 999999 5
check "$(run)" "relay status=errored (miss 2 of 3)" "409 from another pid: ignored"

# 6. No state database: a generic holder name. Also test unrecognized canary holder name collapses cleanly!
rm -f "$HOME/.codex/state_5.sqlite" "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.misses"
db "$HOME" logs "$SVC" 5
check "$(run)" "phone link held by another Codex app on this computer; not restarting" "no state db: generic name"
check "$(restarts)" "2" "no extra restarts"

python3 -I - "$HOME" <<'PYEOF'
import sqlite3, sys
c = sqlite3.connect(f"{sys.argv[1]}/.codex/state_5.sqlite")
c.execute("create table if not exists remote_control_enrollments (app_server_client_name text, server_id text, remote_control_enabled integer)")
c.execute("delete from remote_control_enrollments")
c.executemany("insert into remote_control_enrollments values (?, ?, 1)", [("", "srv"), ("CANARY_CLIENT_SECRET_77", "srv")])
c.commit()
PYEOF
rm -f "$XDG_RUNTIME_DIR/codex-remote-control-watchdog.held"
out_can=$(run)
check "$out_can" "phone link held by another Codex app on this computer; not restarting" "unrecognized canary client collapses to allowlisted generic name"
check "$(held)" "another Codex app" "held file never records unrecognized canary client"

# 7. Safe stray targeting & failed bootstrap when managed service is stopped:
#    Stop stand-in managed service first.
kill "$SVC" 2>/dev/null || true
wait "$SVC" 2>/dev/null || true

CONTROL_SOCK="$HOME/.codex/app-server-control/app-server-control.sock"
# 7a) Unrelated socket app-server (actually binds a different socket) -> MUST SURVIVE!
STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$T/unrelated.sock" &
UNREL_SOCK_PID=$!; PIDS+=("$UNREL_SOCK_PID")
# 7b) Substring-match command (mentions control socket inside --prompt) -> MUST SURVIVE!
"$T/procs/codex" --prompt "app-server --listen unix://$CONTROL_SOCK" &
SUBSTR_PID=$!; PIDS+=("$SUBSTR_PID")
# 7c) Matching argv WITHOUT actually owning the control socket -> MUST SURVIVE!
"$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
NO_SOCK_PID=$!; PIDS+=("$NO_SOCK_PID")
sleep 0.25

# First run with NO genuine blocking stray and failing start: all 3 unrelated processes survive, exits non-zero!
printf 'remote-control start --json\n' > "$HOME/fail-cmd"
out_unrel=$(run); rc_unrel=$?
rm -f "$HOME/fail-cmd"
check "$rc_unrel" "1" "service still down exits non-zero"
check "$(kill -0 "$UNREL_SOCK_PID" 2>/dev/null && echo alive || echo dead)" "alive" "unrelated socket codex survives"
check "$(kill -0 "$SUBSTR_PID" 2>/dev/null && echo alive || echo dead)" "alive" "substring-match codex survives"
check "$(kill -0 "$NO_SOCK_PID" 2>/dev/null && echo alive || echo dead)" "alive" "non-socket-owner codex survives"

# 7d) Genuine blocking stray ACTUALLY owning $CONTROL_SOCK + failing bootstrap:
#     ONLY the genuine blocker is terminated, unrelated 3 survive, failed bootstrap exits non-zero!
STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
BLOCKER_PID=$!; PIDS+=("$BLOCKER_PID")
sleep 0.25

# --start-only refuses to kill even a genuine blocker
out_so=$(run --start-only); rc_so=$?
check "$rc_so" "1" "--start-only refuses when blocker owns socket"
check "$(kill -0 "$BLOCKER_PID" 2>/dev/null && echo alive || echo dead)" "alive" "--start-only does not kill blocker"

# Full watchdog replaces ONLY the genuine blocker; failed bootstrap reports error and exits non-zero
printf 'app-server daemon bootstrap --remote-control\n' > "$HOME/fail-cmd"
out_blk=$(run); rc_blk=$?
rm -f "$HOME/fail-cmd"
check "$rc_blk" "1" "failed bootstrap exits non-zero"
check "$(printf '%s\n' "$out_blk" | grep -c 'bootstrap failed')" "1" "failed bootstrap logged"
check "$(printf '%s\n' "$out_blk" | grep -c 'background service still not running')" "1" "service still down logged"
check "$(kill -0 "$BLOCKER_PID" 2>/dev/null && echo alive || echo dead)" "dead" "genuine socket-owning blocker terminated"
check "$(kill -0 "$UNREL_SOCK_PID" 2>/dev/null && echo alive || echo dead)" "alive" "unrelated socket codex still alive after repair"
check "$(kill -0 "$SUBSTR_PID" 2>/dev/null && echo alive || echo dead)" "alive" "substring-match codex still alive after repair"
check "$(kill -0 "$NO_SOCK_PID" 2>/dev/null && echo alive || echo dead)" "alive" "non-socket-owner codex still alive after repair"

# 7e) R12-10: Blocking stray that ignores SIGTERM -> watchdog MUST fail non-zero and ABORT bootstrap!
rm -f "$HOME/codex-calls"
STANDIN_BIND=1 STANDIN_IGNORE_TERM=1 "$T/procs/codex" app-server --listen "unix://$CONTROL_SOCK" &
IGN_WD_PID=$!; PIDS+=("$IGN_WD_PID")
sleep 0.25
out_ign_wd=$(run); rc_ign_wd=$?
check "$rc_ign_wd" "1" "R12-10 unkillable stray: watchdog exits non-zero"
check "$(printf '%s\n' "$out_ign_wd" | grep -c 'aborting bootstrap')" "1" "R12-10 unkillable stray: logs aborting bootstrap"
boot_calls=$(grep -c 'bootstrap' "$HOME/codex-calls" 2>/dev/null || true)
check "${boot_calls:-0}" "0" "R12-10 unkillable stray: bootstrap NEVER invoked while blocker stays alive"
check "$(kill -0 "$IGN_WD_PID" 2>/dev/null && echo alive || echo dead)" "alive" "R12-10 unkillable stray stays alive"
kill -9 "$IGN_WD_PID" 2>/dev/null || true
wait "$IGN_WD_PID" 2>/dev/null || true
rm -f "$CONTROL_SOCK"

# 7f) Neon R12-05: $HOME containing a space works end-to-end for BOTH stop-stray AND watchdog /proc/net/unix!
SPACE_HOME="$T/home with space"
SPACE_RUN="$T/run space"
SPACE_SOCK="$SPACE_HOME/.codex/app-server-control/app-server-control.sock"
mkdir -p "$SPACE_HOME/.local/bin" "$SPACE_HOME/.codex/packages/app-server-daemon" "$SPACE_HOME/.codex/app-server-control" "$SPACE_RUN"
chmod 700 "$SPACE_RUN"
cp "$HOME/.local/bin/codex" "$SPACE_HOME/.local/bin/codex"
chmod +x "$SPACE_HOME/.local/bin/codex"

STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$SPACE_SOCK" &
SP_PID1=$!; PIDS+=("$SP_PID1")
sleep 0.25
out_sp_ss=$(HOME="$SPACE_HOME" XDG_RUNTIME_DIR="$SPACE_RUN" stop_stray); rc_sp_ss=$?
check "$rc_sp_ss" "0" "Neon R12-05 space in HOME: codex-remote-stop-stray succeeds"
check "$(kill -0 "$SP_PID1" 2>/dev/null && echo alive || echo dead)" "dead" "Neon R12-05 space in HOME: stop-stray terminates blocker"
check "$([ -e "$SPACE_SOCK" ] && echo exists || echo gone)" "gone" "Neon R12-05 space in HOME: stop-stray unlinks abandoned socket"

STANDIN_BIND=1 "$T/procs/codex" app-server --listen "unix://$SPACE_SOCK" &
SP_PID2=$!; PIDS+=("$SP_PID2")
sleep 0.25
printf 'app-server daemon bootstrap --remote-control\n' > "$SPACE_HOME/fail-cmd"
out_sp_wd=$(HOME="$SPACE_HOME" XDG_RUNTIME_DIR="$SPACE_RUN" run); rc_sp_wd=$?
rm -f "$SPACE_HOME/fail-cmd"
check "$rc_sp_wd" "1" "Neon R12-05 space in HOME: watchdog exits non-zero on failing bootstrap"
check "$(kill -0 "$SP_PID2" 2>/dev/null && echo alive || echo dead)" "dead" "Neon R12-05 space in HOME: watchdog terminates blocker via /proc/net/unix"
check "$(printf '%s\n' "$out_sp_wd" | grep -c 'replacing it')" "1" "Neon R12-05 space in HOME: watchdog detected and replaced blocker"
rm -f "$SPACE_SOCK"

# Verify zero leftover temp files in $XDG_RUNTIME_DIR
leftover=$(find "$XDG_RUNTIME_DIR" -name 'codex-remote-control-watchdog.held.*' | wc -l)
check "$leftover" "0" "zero leftover temp files"

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
