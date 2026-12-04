//! Rex Server status: systemd units, cgroup terminal/AI-tool counts, and sub-millisecond
//! read-only `server.status` RPC over a Rex-owned Unix socket (`rex.control.v1`).
//!
//! Zero-activation invariant: the collector NEVER connects to a systemd socket-activation
//! listener (`rex.socket`, default `$XDG_RUNTIME_DIR/rex/server.sock` or any `Listen=` path)
//! whenever `rex.socket` is installed and usable — not even while `rex.service` appears running
//! or `rex.socket` appears inactive, eliminating any activation race. Live RPC runs against a
//! separate Rex-owned `--extra-listen unix://...` socket whose resolved path differs from every
//! `rex.socket` listener, or against `server.sock` only when `rex.socket` is absent or masked-and-inactive.
//! Live RPC and any rare `needs_login` journal lookup run asynchronously via the collector's
//! `--stream` channel so Frame 1 emits passive Rex status immediately (~0.1 ms).

use crate::system::{
    journal_lines_timeout, parse_iso, runtime_dir, trace, ProcScan, RexProc, REX_SOCKET, REX_UNIT,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::WebSocketConfig;

/// Hard monotonic deadline covering connect, WebSocket upgrade, hello, and `server.status`.
const REX_RPC_BUDGET: Duration = Duration::from_millis(50);
/// Tight deadline for the rare `needs_login` journal fallback so Frame 1 never stalls.
const REX_JOURNAL_BUDGET: Duration = Duration::from_millis(120);
/// Cap incoming control messages so a misbehaving peer cannot exhaust memory.
const MAX_REX_MSG: usize = 128 * 1024;

/// Parse systemd's `ExecStart={ path=... ; argv[]=... ; ... }` value into argv tokens.
pub fn parse_exec_start_argv(raw: &str) -> Vec<String> {
    let last = raw.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(raw);
    let Some(start) = last.find("argv[]=") else {
        return Vec::new();
    };
    let rest = &last[start + 7..];
    let body = rest.split(" ; ").next().unwrap_or(rest).trim();
    body.split_whitespace().map(String::from).collect()
}

/// Extract Unix filesystem socket paths from systemd's multi-line `Listen=` property (e.g.
/// `/run/user/1000/rex/server.sock (Stream)`), preserving spaces in paths.
pub fn parse_listen_paths(raw: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let path_part = match trimmed.rsplit_once(" (") {
            Some((head, tail)) if tail.ends_with(')') => head.trim(),
            _ => trimmed,
        };
        if path_part.starts_with('/') {
            out.push(PathBuf::from(path_part));
        }
    }
    out
}

/// Resolve a path for safe equivalence comparison, resolving symlinks on either the file itself
/// or its parent directory so a symlink pointing to an activation socket is still caught.
fn resolve_path(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        if let Ok(cp) = fs::canonicalize(parent) {
            return cp.join(name);
        }
    }
    p.to_path_buf()
}

/// True when `a` and `b` denote the same filesystem path (raw, symlink-resolved, or same inode).
pub fn paths_same(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if a == b || resolve_path(a) == resolve_path(b) {
        return true;
    }
    if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
        if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
            return true;
        }
    }
    false
}

/// Extract Tailscale config (`--tailscale`, `--tailscale-hostname`) and any non-activating
/// `--extra-listen unix://...` socket path from `rex server run` arguments.
pub fn parse_rex_args(args: &[String], runtime: &Path) -> (bool, Option<String>, Option<PathBuf>) {
    let mut ts_on = false;
    let mut ts_host = None;
    let mut extra_unix = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--tailscale" {
            ts_on = true;
        } else if let Some(h) = a.strip_prefix("--tailscale-hostname=") {
            if !h.is_empty() {
                ts_host = Some(h.to_string());
            }
        } else if a == "--tailscale-hostname" {
            if let Some(h) = args.get(i + 1).filter(|s| !s.is_empty() && !s.starts_with('-')) {
                ts_host = Some(h.clone());
                i += 1;
            }
        } else if let Some(ep) = a.strip_prefix("--extra-listen=") {
            if let Some(p) = parse_extra_unix(ep, runtime) {
                extra_unix = Some(p);
            }
        } else if a == "--extra-listen" {
            if let Some(ep) = args.get(i + 1) {
                if let Some(p) = parse_extra_unix(ep, runtime) {
                    extra_unix = Some(p);
                }
                i += 1;
            }
        }
        i += 1;
    }
    (ts_on, ts_host, extra_unix)
}

fn parse_extra_unix(ep: &str, runtime: &Path) -> Option<PathBuf> {
    let raw = ep.strip_prefix("unix://")?;
    if raw.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = raw.strip_prefix("%t/") {
        runtime.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if !expanded.is_absolute() {
        return None;
    }
    Some(expanded)
}

/// True when a process lives directly in systemd's `rex.service` (or its `/server` child cgroup),
/// as opposed to a user shell or a `terminal-<id>` pane.
pub fn is_rex_service_cgroup(cgroup_content: &str) -> bool {
    for line in cgroup_content.lines() {
        let Some(path) = line.splitn(3, ':').nth(2) else {
            continue;
        };
        let p = path.trim().trim_end_matches('/');
        if p.ends_with("/rex.service") || p.ends_with("/rex.service/server") {
            return true;
        }
    }
    false
}

/// Extract a Rex `terminal-<id>` cgroup name from `/proc/<pid>/cgroup` contents.
pub fn rex_terminal_from_cgroup(cgroup_content: &str) -> Option<String> {
    for line in cgroup_content.lines() {
        let path = line.splitn(3, ':').nth(2)?;
        if let Some(idx) = path.find("/rex.service/terminal-") {
            let after = &path[idx + "/rex.service/".len()..];
            let term = after.split('/').next().unwrap_or(after).trim();
            if term.starts_with("terminal-") && term.len() > "terminal-".len() {
                return Some(term.to_string());
            }
        }
    }
    None
}

/// Count `terminal-*` subdirectories under Rex's delegated cgroup (~20 µs).
fn count_cgroup_terminals(control_group: Option<&str>) -> Option<u64> {
    let cg = control_group?.trim();
    if cg.is_empty() || !cg.starts_with('/') || cg.contains("..") {
        return None;
    }
    let root = std::env::var_os("AGENT_USAGE_CGROUP_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    let dir = root.join(cg.trim_start_matches('/'));
    let rd = fs::read_dir(dir).ok()?;
    let mut count = 0u64;
    for entry in rd.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("terminal-") && entry.file_type().is_ok_and(|t| t.is_dir()) {
            count += 1;
        }
    }
    Some(count)
}

/// Strict validator for a Tailscale HTTPS URL (`https://<labels>.ts.net`, no path/userinfo/query).
pub fn valid_ts_https_url(u: &str) -> Option<String> {
    if u.len() > 256 {
        return None;
    }
    let host = u.strip_prefix("https://")?.trim_end_matches('/');
    if host.is_empty()
        || !host.ends_with(".ts.net")
        || host.contains('/')
        || host.contains('@')
        || host.contains('?')
        || host.contains('#')
        || host.contains(':')
    {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 3 {
        return None;
    }
    let ok_label = |l: &str| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !labels.iter().all(|l| ok_label(l)) {
        return None;
    }
    Some(format!("https://{host}"))
}

/// Strict validator for a Tailscale login URL (`https://login.tailscale.com/...`).
pub fn valid_ts_login_url(u: &str) -> Option<String> {
    if u.len() > 256 || u.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return None;
    }
    let rest = u.strip_prefix("https://login.tailscale.com/")?;
    if rest.is_empty() || rest.contains('@') {
        return None;
    }
    Some(u.to_string())
}

/// Normalize Rex's `tailscale.state` + `tailscale.https.state` into a compact UI state.
pub fn normalize_tailscale_state(ts_state: Option<&str>, https_state: Option<&str>, configured: bool) -> &'static str {
    let raw = ts_state.unwrap_or("").to_ascii_lowercase();
    match raw.as_str() {
        "running" => {
            if https_state.is_some_and(|s| s.eq_ignore_ascii_case("available")) {
                "ready"
            } else {
                "pending"
            }
        }
        "starting" | "pending" => "pending",
        "needs_login" | "needslogin" => "needs_login",
        "needs_machine_approval" | "needsmachineapproval" => "needs_approval",
        "disabled" | "off" => "off",
        "" => {
            if configured {
                "pending"
            } else {
                "off"
            }
        }
        _ => "unknown",
    }
}

/// Derive the top-level Rex state from explicit systemd unit properties and `/proc` scan.
/// Never defaults missing properties to `inactive`/`dead`: `"standby"` and `"stopped"` require
/// explicit `ActiveState=inactive` and `SubState=dead|exited` (and no manual ad-hoc Rex process).
pub fn derive_rex_state(
    svc_active: Option<&str>,
    svc_sub: Option<&str>,
    sock_active: Option<&str>,
    restarts: u64,
    has_adhoc: bool,
) -> &'static str {
    match (svc_active, svc_sub, sock_active) {
        (Some("active" | "reloading"), _, _) => "running",
        (Some("activating"), sub, _) => {
            if sub == Some("auto-restart") || restarts > 0 {
                "restarting"
            } else {
                "starting"
            }
        }
        (Some("deactivating"), _, _) => "stopping",
        (Some("failed"), _, _) | (_, _, Some("failed")) => "failed",
        (Some("inactive"), Some("dead" | "exited"), Some("active" | "activating")) if !has_adhoc => "standby",
        (Some("inactive"), Some("dead" | "exited"), Some("inactive")) if !has_adhoc => "stopped",
        _ if has_adhoc => "adhoc",
        _ => "unreadable",
    }
}

// ---------- Non-blocking Unix socket with single monotonic deadline ----------

fn poll_fd(fd: RawFd, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
        }
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd { fd, events, revents: 0 };
        // SAFETY: `pfd` is a valid stack pointer to one pollfd.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 {
            return Ok(());
        }
        if rc == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "poll timed out"));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn connect_unix_nonblocking(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid socket path"));
    }
    // SAFETY: zero-initialized sockaddr_un is valid for AF_UNIX.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }

    // SAFETY: creating a non-blocking close-on-exec Unix stream socket.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Wrap immediately so any early return closes `fd` cleanly.
    // SAFETY: `fd` is a newly created valid socket file descriptor owned exclusively here.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };

    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: `addr` and `addr_len` point to our initialized sockaddr_un.
    let rc = unsafe { libc::connect(stream.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), addr_len) };
    if rc == 0 {
        return Ok(stream);
    }
    let err = io::Error::last_os_error();
    let code = err.raw_os_error();
    if code != Some(libc::EINPROGRESS) && code != Some(libc::EAGAIN) {
        return Err(err);
    }
    poll_fd(stream.as_raw_fd(), libc::POLLOUT, deadline)?;
    let mut so_err: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: querying SO_ERROR into stack integer `so_err`.
    let g = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut so_err as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if g != 0 {
        return Err(io::Error::last_os_error());
    }
    if so_err != 0 {
        return Err(io::Error::from_raw_os_error(so_err));
    }
    Ok(stream)
}

/// Non-blocking `UnixStream` wrapper governed by one monotonic deadline across every read/write.
struct DeadlineStream {
    inner: UnixStream,
    deadline: Instant,
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
            }
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.inner.as_raw_fd(), libc::POLLIN, self.deadline)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"));
            }
            match self.inner.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_fd(self.inner.as_raw_fd(), libc::POLLOUT, self.deadline)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Query `server.status` directly over a Rex-owned Unix socket via `rex.control.v1` WebSocket.
/// One monotonic `budget` strictly caps connect + WebSocket upgrade + hello + status response.
pub fn probe_rex_socket(path: &Path, budget: Duration) -> Option<Value> {
    let deadline = Instant::now() + budget;
    let inner = connect_unix_nonblocking(path, deadline).ok()?;
    let stream = DeadlineStream { inner, deadline };

    let mut req = "ws://localhost/api/control".into_client_request().ok()?;
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("rex.control.v1"));

    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_REX_MSG);
    cfg.max_frame_size = Some(MAX_REX_MSG);
    let (mut ws, _) = tungstenite::client::client_with_config(req, stream, Some(cfg)).ok()?;

    let hello = json!({
        "type": "hello",
        "api_revision": 31,
        "api_min_revision": 0,
        "client": {
            "kind": "cli",
            "platform": "linux",
            "name": "agent-usage",
            "version": env!("CARGO_PKG_VERSION"),
        }
    });
    ws.send(tungstenite::Message::Text(hello.to_string())).ok()?;

    let welcome = read_ws_json(&mut ws, deadline)?;
    if welcome["type"].as_str() != Some("welcome") {
        return None;
    }

    let status_req = json!({
        "type": "request",
        "id": "1",
        "method": "server.status",
        "payload": {}
    });
    ws.send(tungstenite::Message::Text(status_req.to_string())).ok()?;

    for _ in 0..8 {
        if Instant::now() >= deadline {
            return None;
        }
        let msg = read_ws_json(&mut ws, deadline)?;
        if msg["type"].as_str() == Some("response") && msg["id"].as_str() == Some("1") {
            let _ = ws.close(None);
            if msg.get("error").is_some_and(|e| !e.is_null()) {
                return None;
            }
            return msg.get("payload").cloned().filter(|v| v.is_object());
        }
    }
    None
}

fn read_ws_json(ws: &mut tungstenite::WebSocket<DeadlineStream>, deadline: Instant) -> Option<Value> {
    for _ in 0..16 {
        if Instant::now() >= deadline {
            return None;
        }
        match ws.read().ok()? {
            tungstenite::Message::Text(t) => return serde_json::from_str(&t).ok(),
            tungstenite::Message::Close(_) => return None,
            _ => continue,
        }
    }
    None
}

/// Extract the newest Tailscale login URL from recent `rex.service` logs (called ONLY when
/// Tailscale reports `needs_login` without an `auth_url`, strictly capped at 120 ms).
fn login_url_from_journal() -> Option<String> {
    for line in journal_lines_timeout(REX_UNIT, "30", REX_JOURNAL_BUDGET).into_iter().rev() {
        if let Some(i) = line.find("https://login.tailscale.com/") {
            let cand = line[i..].split_whitespace().next().unwrap_or("");
            if let Some(valid) = valid_ts_login_url(cand) {
                return Some(valid);
            }
        }
    }
    None
}

/// Deferred live RPC work for Rex so Frame 1 emits passive status immediately (~0.1 ms) and
/// streams live RPC / login-URL enrichment asynchronously via `PARTS`.
pub struct RexLiveTask {
    sock_path: PathBuf,
    state: &'static str,
    svc_since: Option<i64>,
    proc_since: Option<i64>,
    ts_cfg: bool,
    ts_host: Option<String>,
}

/// Collect passive Rex status from already-fetched systemd properties, `/proc`, and cgroups
/// (~0.1 ms, zero socket or journal I/O), plus an optional safe live RPC task.
pub fn collect_rex_passive(
    units: &HashMap<&'static str, HashMap<String, String>>,
    ps: &ProcScan,
) -> (Value, Option<RexLiveTask>) {
    let prop = |u: &str, k: &str| -> Option<&str> {
        units.get(u).and_then(|m| m.get(k)).map(String::as_str).filter(|s| !s.is_empty())
    };
    let svc_load_opt = prop(REX_UNIT, "LoadState");
    let sock_load_opt = prop(REX_SOCKET, "LoadState");
    let sock_load = sock_load_opt.unwrap_or("unknown");
    let svc_loaded = matches!(svc_load_opt, Some(s) if s != "not-found");
    let sock_loaded = matches!(sock_load_opt, Some(s) if s != "not-found");

    let svc_active_opt = svc_load_opt.and(prop(REX_UNIT, "ActiveState"));
    let svc_sub_opt = prop(REX_UNIT, "SubState");
    let sock_active_opt = prop(REX_SOCKET, "ActiveState");
    let sock_sub = prop(REX_SOCKET, "SubState");
    let sock_unit_file = prop(REX_SOCKET, "UnitFileState").unwrap_or("");
    let svc_unit_file = prop(REX_UNIT, "UnitFileState").unwrap_or("");
    let sock_usable = sock_loaded
        && sock_load != "masked"
        && sock_unit_file != "masked"
        && sock_unit_file != "masked-runtime";
    let sock_activating = matches!(sock_active_opt, Some("active" | "activating"))
        || matches!(sock_sub, Some("listening" | "running"));
    // Positive proof that systemd cannot activate `rex.socket`: we actually received `rex.socket`'s
    // LoadState (`not-found` or `masked`) AND explicit `ActiveState=inactive` with a non-listening,
    // non-running SubState. Missing or active socket states stay strictly passive.
    let sock_confirmed_unactivatable = match (sock_load_opt, sock_active_opt, sock_sub) {
        (Some("not-found") | Some("masked"), Some("inactive"), sub)
            if !matches!(sub, Some("listening" | "running")) => true,
        _ => false,
    };

    let main_pid: u32 = prop(REX_UNIT, "MainPID").and_then(|s| s.parse().ok()).unwrap_or(0);
    let restarts: u64 = prop(REX_UNIT, "NRestarts").and_then(|s| s.parse().ok()).unwrap_or(0);
    let result = prop(REX_UNIT, "Result").map(String::from);
    let svc_since = prop(REX_UNIT, "ActiveEnterTimestamp")
        .and_then(|v| v.trim_start_matches('@').parse::<i64>().ok())
        .filter(|&t| t > 0);

    let matched_proc: Option<&RexProc> = if main_pid > 0 {
        ps.rex_servers.iter().find(|p| p.pid == main_pid)
    } else {
        None
    };
    let adhoc_proc: Option<&RexProc> = if !svc_loaded || svc_active_opt != Some("active") {
        ps.rex_servers.iter().find(|p| p.pid != main_pid && !p.in_service_cgroup)
    } else {
        None
    };

    // Confirmed absent ONLY when systemd answered `not-found` for both units and no manual Rex runs.
    if adhoc_proc.is_none() && svc_load_opt == Some("not-found") && sock_load_opt == Some("not-found") {
        return (json!({ "installed": false }), None);
    }

    let state = derive_rex_state(svc_active_opt, svc_sub_opt, sock_active_opt, restarts, adhoc_proc.is_some());
    if state == "unreadable" {
        return (json!({ "installed": null, "state": "unreadable" }), None);
    }

    let rt = runtime_dir();
    let exec_argv = prop(REX_UNIT, "ExecStart").map(parse_exec_start_argv).unwrap_or_default();
    let (exec_ts_cfg, exec_ts_host, exec_extra_sock) = parse_rex_args(&exec_argv, &rt);
    let active_proc = matched_proc.or(adhoc_proc);
    // Prefer the matched live process's NUL-delimited `/proc/<pid>/cmdline` (preserves spaces
    // in `--extra-listen` paths) over systemd's whitespace-delimited `ExecStart` string.
    let ts_cfg = exec_ts_cfg || active_proc.is_some_and(|p| p.cmdline_tailscale);
    let ts_host = active_proc
        .and_then(|p| p.cmdline_hostname.clone())
        .or(exec_ts_host);
    let extra_sock = active_proc
        .and_then(|p| p.extra_unix_sock.clone())
        .or(exec_extra_sock);

    let enabled = if sock_usable && matches!(sock_unit_file, "enabled" | "enabled-runtime") {
        "socket"
    } else if matches!(svc_unit_file, "enabled" | "enabled-runtime") {
        "service"
    } else {
        "none"
    };
    let persists = (sock_usable && sock_unit_file == "enabled") || svc_unit_file == "enabled";

    let update_pending = active_proc.is_some_and(|p| p.deleted);
    let terminals = if state == "running" {
        count_cgroup_terminals(prop(REX_UNIT, "ControlGroup"))
    } else {
        None
    };

    // Collect every systemd activation listener path so we never touch any of them.
    // We only trust an `--extra-listen` path when we positively know `rex.socket` is absent/masked
    // OR we received its `Listen=` property to exclude all configured activation listeners.
    let default_sock_path = rt.join("rex/server.sock");
    let mut activation_paths = vec![default_sock_path.clone()];
    let sock_listen = prop(REX_SOCKET, "Listen");
    if let Some(listen) = sock_listen {
        activation_paths.extend(parse_listen_paths(listen));
    }
    let declared_extra = extra_sock.is_some();
    let sock_listen_known = sock_confirmed_unactivatable || sock_listen.is_some();
    let safe_extra = if sock_listen_known {
        extra_sock.filter(|p| p.exists() && !activation_paths.iter().any(|ap| paths_same(p, ap)))
    } else {
        None
    };
    let default_sock = || default_sock_path.exists().then(|| default_sock_path.clone());

    // Zero-activation probe selection:
    //  - Dedicated Rex-owned `--extra-listen` socket excluded from all confirmed `rex.socket`
    //    `Listen=` paths is safe when the Rex process is running.
    //  - Default `$XDG_RUNTIME_DIR/rex/server.sock` is probed ONLY with positive systemd proof
    //    that `rex.socket` is absent or masked-and-inactive (`sock_confirmed_unactivatable`).
    let can_probe = (state == "running" && main_pid > 0 && matched_proc.is_some())
        || (state == "adhoc" && !sock_activating);
    let probe_sock = if !can_probe {
        None
    } else if sock_confirmed_unactivatable {
        safe_extra.or_else(default_sock)
    } else {
        safe_extra
    };

    let proc_since = active_proc.and_then(|p| p.since);
    let since = match state {
        "running" => svc_since.or(proc_since),
        "adhoc" => proc_since,
        _ => None,
    };
    let ts_state = if !matches!(state, "running" | "adhoc") || !ts_cfg {
        "off"
    } else if probe_sock.is_some() {
        "checking"
    } else if declared_extra {
        "unavailable"
    } else {
        "unprobed"
    };

    let by_tool = if state == "running" {
        json!({
            "claude": ps.rex_claude_terms.len(),
            "codex": ps.rex_codex_terms.len(),
            "gemini": ps.rex_gemini_terms.len(),
        })
    } else {
        json!({ "claude": 0, "codex": 0, "gemini": 0 })
    };

    let base = json!({
        "installed": true,
        "state": state,
        "since": since,
        "result": result,
        "restarts": restarts,
        "has_socket": sock_loaded,
        "socket_usable": sock_usable,
        "socket_active": sock_activating,
        "socket": if sock_loaded { json!(sock_sub) } else { Value::Null },
        "enabled": enabled,
        "persists": persists,
        "update_pending": update_pending,
        "sessions": Value::Null,
        "terminals": terminals,
        "by_tool": by_tool,
        "tailscale": {
            "configured": ts_cfg,
            "state": ts_state,
            "hostname": ts_host,
            "https_url": Value::Null,
            "login_url": Value::Null,
        },
    });

    let task = probe_sock.map(|sock_path| RexLiveTask {
        sock_path,
        state,
        svc_since,
        proc_since,
        ts_cfg,
        ts_host,
    });
    (base, task)
}

/// Enrich a passive Rex snapshot via one strictly-bounded local `server.status` RPC.
pub fn enrich_rex_live(mut base: Value, task: RexLiveTask) -> Value {
    let live = probe_rex_socket(&task.sock_path, REX_RPC_BUDGET);
    trace(format!("rex rpc: {}", if live.is_some() { "done" } else { "unavailable" }));
    let Some(live) = live else {
        if task.ts_cfg {
            base["tailscale"]["state"] = json!("unavailable");
        }
        return base;
    };
    if let Some(n) = live["session_count"].as_u64() {
        base["sessions"] = json!(n);
    }
    let started = live["started_at"].as_str().and_then(parse_iso);
    let since = match task.state {
        "running" => task.svc_since.or(started).or(task.proc_since),
        "adhoc" => started.or(task.proc_since),
        _ => None,
    };
    if let Some(s) = since {
        base["since"] = json!(s);
    }

    if let Some(ts) = live.get("tailscale").filter(|v| v.is_object()) {
        let ts_state = normalize_tailscale_state(ts["state"].as_str(), ts["https"]["state"].as_str(), task.ts_cfg);
        let https_url = if ts_state == "ready" {
            ts["https"]["url"].as_str().and_then(valid_ts_https_url)
        } else {
            None
        };
        let login_url = if ts_state == "needs_login" {
            ts["auth_url"]
                .as_str()
                .and_then(valid_ts_login_url)
                .or_else(|| if task.state == "running" { login_url_from_journal() } else { None })
        } else {
            None
        };
        let ts_host = task.ts_host.or_else(|| {
            ts["dns_name"]
                .as_str()
                .and_then(|d| d.split('.').next())
                .filter(|h| !h.is_empty())
                .map(String::from)
        });
        base["tailscale"] = json!({
            "configured": task.ts_cfg,
            "state": ts_state,
            "hostname": ts_host,
            "https_url": https_url,
            "login_url": login_url,
        });
    } else {
        base["tailscale"]["state"] = json!(if task.ts_cfg { "unknown" } else { "off" });
    }
    base
}

/// Strip transient auth URLs before persisting `last-snapshot.json` to disk.
pub fn redact_rex_for_cache(snapshot: &mut Value) {
    if let Some(ts) = snapshot.get_mut("rex").and_then(|r| r.get_mut("tailscale")).and_then(Value::as_object_mut) {
        ts.insert("login_url".into(), Value::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn state_truth_table() {
        assert_eq!(derive_rex_state(Some("active"), Some("running"), Some("active"), 0, false), "running");
        assert_eq!(derive_rex_state(Some("active"), None, Some("active"), 0, false), "running");
        assert_eq!(derive_rex_state(Some("inactive"), Some("dead"), Some("active"), 0, false), "standby");
        assert_eq!(derive_rex_state(Some("inactive"), Some("dead"), Some("inactive"), 0, false), "stopped");
        assert_eq!(derive_rex_state(Some("inactive"), Some("dead"), Some("inactive"), 0, true), "adhoc");
        assert_eq!(derive_rex_state(None, None, Some("active"), 0, true), "adhoc");
        assert_eq!(derive_rex_state(None, None, Some("active"), 0, false), "unreadable");
        assert_eq!(derive_rex_state(Some("inactive"), None, Some("active"), 0, false), "unreadable");
        assert_eq!(derive_rex_state(Some("activating"), Some("start"), Some("active"), 0, false), "starting");
        assert_eq!(derive_rex_state(Some("activating"), Some("auto-restart"), Some("active"), 2, false), "restarting");
        assert_eq!(derive_rex_state(Some("deactivating"), Some("stop-sigterm"), Some("active"), 0, false), "stopping");
        assert_eq!(derive_rex_state(Some("failed"), Some("failed"), Some("active"), 1, false), "failed");
        assert_eq!(derive_rex_state(Some("inactive"), Some("dead"), Some("failed"), 0, false), "failed");
    }

    #[test]
    fn exec_start_args_and_listen_parsing() {
        let raw = "{ path=/home/u/.local/bin/rex ; argv[]=/home/u/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname rex-fedora --extra-listen unix://%t/rex/ro.sock ; ignore_errors=no }";
        let argv = parse_exec_start_argv(raw);
        let (ts, host, extra) = parse_rex_args(&argv, Path::new("/run/user/1000"));
        assert!(ts);
        assert_eq!(host.as_deref(), Some("rex-fedora"));
        assert_eq!(extra, Some(PathBuf::from("/run/user/1000/rex/ro.sock")));

        // Parser preserves any declared --extra-listen unix:// path so probe selection can distinguish
        // a declared-but-unusable/aliased listener ("unavailable") from a missing flag ("unprobed");
        // probe selection itself rejects `server.sock` and all `rex.socket` `Listen=` aliases.
        let def_argv = vec!["rex".into(), "server".into(), "run".into(), "--extra-listen".into(), "unix://%t/rex/server.sock".into()];
        let (_, _, extra_def) = parse_rex_args(&def_argv, Path::new("/run/user/1000"));
        assert_eq!(extra_def, Some(PathBuf::from("/run/user/1000/rex/server.sock")));

        assert_eq!(
            parse_listen_paths("/run/user/1000/rex/server.sock (Stream)\n/tmp/my rex/custom.sock (Stream)"),
            vec![
                PathBuf::from("/run/user/1000/rex/server.sock"),
                PathBuf::from("/tmp/my rex/custom.sock"),
            ]
        );
    }

    #[test]
    fn cgroup_terminal_extraction() {
        assert_eq!(
            rex_terminal_from_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/terminal-01a24009"),
            Some("terminal-01a24009".into())
        );
        assert_eq!(
            rex_terminal_from_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/server"),
            None
        );
        assert_eq!(rex_terminal_from_cgroup("0::/user.slice/other.service"), None);

        assert!(is_rex_service_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/server"));
        assert!(is_rex_service_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service"));
        assert!(!is_rex_service_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/terminal-01a24009"));
        assert!(!is_rex_service_cgroup("0::/user.slice/app-ghostty.scope"));
    }

    #[test]
    fn tailscale_normalization_and_url_validation() {
        assert_eq!(normalize_tailscale_state(Some("running"), Some("available"), true), "ready");
        assert_eq!(normalize_tailscale_state(Some("running"), Some("pending"), true), "pending");
        assert_eq!(normalize_tailscale_state(Some("NeedsLogin"), None, true), "needs_login");
        assert_eq!(normalize_tailscale_state(Some("needs_machine_approval"), None, true), "needs_approval");
        assert_eq!(normalize_tailscale_state(Some("disabled"), None, false), "off");

        assert_eq!(
            valid_ts_https_url("https://rex-fedora.tail624f02.ts.net"),
            Some("https://rex-fedora.tail624f02.ts.net".into())
        );
        assert_eq!(valid_ts_https_url("http://rex-fedora.tail624f02.ts.net"), None);
        assert_eq!(valid_ts_https_url("https://evil.example.com"), None);
        assert_eq!(valid_ts_https_url("https://user@rex.tail.ts.net"), None);
        assert_eq!(valid_ts_https_url("https://rex.tail.ts.net/path"), None);

        assert_eq!(
            valid_ts_login_url("https://login.tailscale.com/a/abc123"),
            Some("https://login.tailscale.com/a/abc123".into())
        );
        assert_eq!(valid_ts_login_url("https://evil.com/a/abc"), None);
    }

    #[test]
    fn stalled_listener_honors_single_monotonic_deadline() {
        let dir = std::env::temp_dir().join(format!("au-rex-stall-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let sock = dir.join("stall.sock");
        let _ = fs::remove_file(&sock);
        let _listener = UnixListener::bind(&sock).unwrap();
        let t0 = Instant::now();
        let res = probe_rex_socket(&sock, Duration::from_millis(40));
        let elapsed = t0.elapsed();
        let _ = fs::remove_file(&sock);
        let _ = fs::remove_dir(&dir);
        assert!(res.is_none());
        assert!(elapsed < Duration::from_millis(120), "stalled probe took {elapsed:?}");
    }

    #[test]
    fn symlink_to_activation_socket_is_rejected() {
        let dir = std::env::temp_dir().join(format!("au-rex-sym-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let real = dir.join("server.sock");
        let link = dir.join("alias.sock");
        let hard = dir.join("hard.sock");
        let _ = fs::remove_file(&link);
        let _ = fs::remove_file(&hard);
        let _ = fs::remove_file(&real);
        fs::write(&real, b"").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        fs::hard_link(&real, &hard).unwrap();
        assert!(paths_same(&link, &real));
        assert!(paths_same(&hard, &real));
        let _ = fs::remove_file(&link);
        let _ = fs::remove_file(&hard);
        let _ = fs::remove_file(&real);
        let _ = fs::remove_dir(&dir);
    }
}
