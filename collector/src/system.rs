//! Shared OS, bounded subprocess, streaming journal, HTTP client, and systemd helpers.

use crate::unix_socket::poll_fd;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use crate::proc_scan::{scan_processes, ProcScan, RexProc};
pub use crate::text::{
    calendar_last_n_days, format_ymd, gemini_status_from_line, is_forbidden_char, parse_dur,
    parse_iso, parse_ymd, sanitize_text, strip_ansi, today,
};

pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Per-message read timeout of the Codex app-server.
pub const RPC_READ: Duration = Duration::from_secs(8);
/// Hard stdout cap for `run_timeout` (16 MiB) so runaway child output cannot exhaust memory.
pub const MAX_CMD_BYTES: usize = 16 * 1024 * 1024;
/// Per-line cap for streaming journal reads (64 KiB).
pub const MAX_JOURNAL_LINE: usize = 64 * 1024;

pub const CLAUDE_UNIT: &str = "claude-remote-control.service";
pub const CODEX_UNIT: &str = "codex-remote-control.service";
pub const CODEX_TIMER: &str = "codex-remote-control.timer";
pub const GEMINI_UNIT: &str = "antigravity-cli-daemon.service";
pub const REX_UNIT: &str = "rex.service";
pub const REX_SOCKET: &str = "rex.socket";

const KNOWN_UNITS: [&str; 6] = [
    CLAUDE_UNIT,
    CODEX_UNIT,
    CODEX_TIMER,
    GEMINI_UNIT,
    REX_UNIT,
    REX_SOCKET,
];

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn env_on(k: &str) -> bool {
    std::env::var_os(k).is_some_and(|v| !v.is_empty() && v != "0")
}

pub fn is_offline() -> bool {
    env_on("AGENT_USAGE_OFFLINE") || std::env::args().any(|a| a == "--offline")
}

/// Build a shared `ureq::Agent` that NEVER follows HTTP redirects (`.redirects(0)`)
/// and enforces HTTPS-only transport whenever `https_only` is true.
pub fn http_agent(https_only: bool) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .https_only(https_only)
        .build()
}

// ---------- tracing (AGENT_USAGE_TRACE=1; timings only, never values) ----------

static T0: OnceLock<Instant> = OnceLock::new();
static TRACE: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn init_trace(t0: Instant) {
    let _ = T0.set(t0);
}

pub fn trace(what: impl AsRef<str>) {
    if let Some(t0) = T0.get() {
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        if let Ok(mut v) = TRACE.lock() {
            v.push(format!("{ms:7.1} ms  {}", what.as_ref()));
        }
    }
}

pub fn flush_trace() {
    if T0.get().is_some() {
        trace("output written");
        if let Ok(v) = TRACE.lock() {
            eprintln!("{}", v.join("\n"));
        }
    }
}

// ---------- subprocesses ----------

/// Prefer ~/.local/bin/<name> (GNOME Shell's PATH may not include it), else rely on PATH.
pub fn tool(name: &str) -> String {
    let p = home().join(".local/bin").join(name);
    if p.exists() {
        p.to_string_lossy().into_owned()
    } else {
        name.to_string()
    }
}

fn kill_and_wait(c: &mut Child) {
    let _ = c.kill();
    let _ = c.wait();
}

/// Run a command with a timeout and an explicit stdout byte cap.
pub fn run_timeout_capped(
    cmd: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Option<(i32, String)> {
    let deadline = Instant::now() + timeout;
    let mut child = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut b = Vec::new();
        let cap = (max_bytes as u64).saturating_add(1);
        let _ = stdout.take(cap).read_to_end(&mut b);
        let truncated = b.len() > max_bytes;
        if truncated {
            b.truncate(max_bytes);
        }
        let _ = tx.send((b, truncated));
    });
    let rem = deadline.saturating_duration_since(Instant::now());
    let Ok((out, truncated)) = rx.recv_timeout(rem) else {
        kill_and_wait(&mut child);
        return None;
    };
    let wait_until = if truncated {
        Instant::now()
            + Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now()))
    } else {
        deadline
    };
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let text = crate::text::decode_untrusted_bytes(&out);
                return Some((st.code().unwrap_or(-1), text));
            }
            Ok(None) if Instant::now() < wait_until => thread::sleep(Duration::from_micros(500)),
            _ => {
                kill_and_wait(&mut child);
                if truncated {
                    let text = crate::text::decode_untrusted_bytes(&out);
                    return Some((-1, text));
                }
                return None;
            }
        }
    }
}

pub fn run_timeout(cmd: &[&str], timeout: Duration) -> Option<(i32, String)> {
    run_timeout_capped(cmd, timeout, MAX_CMD_BYTES)
}

pub fn run(cmd: &[&str]) -> Option<(i32, String)> {
    run_timeout(cmd, TIMEOUT)
}

struct NonBlockingPipe<R> {
    inner: R,
    deadline: Instant,
}

impl<R: Read + AsRawFd> Read for NonBlockingPipe<R> {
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

fn set_nonblocking(fd: libc::c_int) -> bool {
    // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a valid open pipe descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    }
}

/// Stream stdout of `cmd` line-by-line in O(1) memory under a single monotonic `timeout`.
pub fn run_streaming_lines(
    cmd: &[&str],
    timeout: Duration,
    max_line_bytes: usize,
    mut on_line: impl FnMut(&str),
) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    let mut child = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    if !set_nonblocking(stdout.as_raw_fd()) {
        kill_and_wait(&mut child);
        return None;
    }
    let mut reader = BufReader::with_capacity(
        16 * 1024,
        NonBlockingPipe {
            inner: stdout,
            deadline,
        },
    );
    let mut line_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut discarding = false;

    loop {
        let chunk = match reader.fill_buf() {
            Ok([]) => {
                if !line_buf.is_empty() {
                    emit_line_buf(&mut line_buf, &mut on_line);
                }
                break;
            }
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                kill_and_wait(&mut child);
                return None;
            }
        };
        let mut consumed = 0usize;
        while consumed < chunk.len() {
            if let Some(nl) = memchr::memchr(b'\n', &chunk[consumed..]) {
                let seg = &chunk[consumed..consumed + nl];
                if !discarding {
                    let room = max_line_bytes.saturating_sub(line_buf.len());
                    line_buf.extend_from_slice(&seg[..seg.len().min(room)]);
                }
                emit_line_buf(&mut line_buf, &mut on_line);
                discarding = false;
                consumed += nl + 1;
            } else {
                let seg = &chunk[consumed..];
                if !discarding {
                    let room = max_line_bytes.saturating_sub(line_buf.len());
                    if seg.len() <= room {
                        line_buf.extend_from_slice(seg);
                    } else {
                        line_buf.extend_from_slice(&seg[..room]);
                        discarding = true;
                    }
                }
                consumed = chunk.len();
            }
        }
        reader.consume(consumed);
    }
    drop(reader);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st.code().unwrap_or(-1)),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_micros(500)),
            _ => {
                kill_and_wait(&mut child);
                return None;
            }
        }
    }
}

fn emit_line_buf(buf: &mut Vec<u8>, on_line: &mut impl FnMut(&str)) {
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match std::str::from_utf8(buf) {
        Ok(s) => on_line(s),
        Err(_) => {
            let s = crate::text::decode_untrusted_bytes(buf);
            on_line(&s);
        }
    }
    buf.clear();
}

// ---------- systemd & journal helpers ----------

/// Result of querying `systemctl --user show` with explicit observation status.
#[derive(Default)]
pub struct UnitsSnapshot {
    pub ok: bool,
    pub units: HashMap<&'static str, HashMap<String, String>>,
}

impl UnitsSnapshot {
    pub fn prop(&self, unit: &str, key: &str) -> Option<&str> {
        if !self.ok {
            return None;
        }
        self.units
            .get(unit)
            .and_then(|m| m.get(key))
            .map(String::as_str)
    }

    pub fn stamp(&self, unit: &str, key: &str) -> Option<i64> {
        self.prop(unit, key)
            .and_then(|v| v.trim_start_matches('@').parse::<i64>().ok())
            .filter(|&t| t > 0)
    }

    /// Classify systemd `ActiveState` strictly without collapsing transitional or unknown states
    /// into `false` (`stopped`) (R4-04):
    /// - `"active"` -> `(Some(true), "running")`
    /// - `"inactive"` -> `(Some(false), "stopped")`
    /// - `"failed"` -> `(Some(false), "failed")`
    /// - `"activating"` -> `(None, "activating")`
    /// - `"deactivating"` -> `(None, "deactivating")`
    /// - `"reloading"` -> `(None, "reloading")`
    /// - missing / unknown / failed systemctl -> `(None, "unavailable")`
    pub fn unit_state(&self, unit: &str) -> (Option<bool>, &'static str) {
        match self.prop(unit, "ActiveState").filter(|s| !s.is_empty()) {
            Some("active") => (Some(true), "running"),
            Some("inactive") => (Some(false), "stopped"),
            Some("failed") => (Some(false), "failed"),
            Some("activating") => (None, "activating"),
            Some("deactivating") => (None, "deactivating"),
            Some("reloading") => (None, "reloading"),
            _ => (None, "unavailable"),
        }
    }

    #[cfg(test)]
    pub fn active(&self, unit: &str) -> Option<bool> {
        self.unit_state(unit).0
    }
}

/// Parse `systemctl --user show` output strictly by known `Id=` (never positional fallback on unknown IDs).
pub fn parse_user_units_output(out: &str) -> HashMap<&'static str, HashMap<String, String>> {
    let mut res = HashMap::new();
    for block in out.split("\n\n") {
        if block.trim().is_empty() {
            continue;
        }
        let mut props: HashMap<String, String> = HashMap::new();
        for (k, v) in block.lines().filter_map(|l| l.split_once('=')) {
            let val = v.trim();
            props
                .entry(k.to_string())
                .and_modify(|existing| {
                    if !existing.is_empty() && !val.is_empty() {
                        existing.push('\n');
                        existing.push_str(val);
                    } else if existing.is_empty() {
                        existing.push_str(val);
                    }
                })
                .or_insert_with(|| val.to_string());
        }
        if let Some(unit) = props
            .get("Id")
            .and_then(|id| KNOWN_UNITS.iter().copied().find(|u| *u == id.as_str()))
        {
            res.insert(unit, props);
        }
    }
    res
}

pub fn user_units() -> UnitsSnapshot {
    let mut cmd: Vec<&str> = vec!["systemctl", "--user", "show"];
    cmd.extend_from_slice(&KNOWN_UNITS);
    for p in [
        "Id",
        "LoadState",
        "ActiveState",
        "SubState",
        "UnitFileState",
        "ActiveEnterTimestamp",
        "ExecMainExitTimestamp",
        "Result",
        "MainPID",
        "NRestarts",
        "ControlGroup",
        "ExecStart",
        "Listen",
        "InvocationID",
    ] {
        cmd.extend(["-p", p]);
    }
    cmd.push("--timestamp=unix");
    let Some((0, out)) = run(&cmd) else {
        return UnitsSnapshot::default();
    };
    UnitsSnapshot {
        ok: true,
        units: parse_user_units_output(out.trim()),
    }
}

pub fn sshd_active() -> Option<bool> {
    let ev = fs::read_to_string("/sys/fs/cgroup/system.slice/sshd.service/cgroup.events")
        .unwrap_or_default();
    if ev.lines().any(|l| l.trim() == "populated 1") {
        return Some(true);
    }
    let (_, out) = run(&["systemctl", "is-active", "sshd"])?;
    match out.trim() {
        "active" => Some(true),
        "inactive" | "failed" => Some(false),
        _ => None,
    }
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        // SAFETY: getuid has no preconditions and cannot fail.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
}

/// Parsed journal record preserving optional Unix timestamp (`short-unix`) alongside clean text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub ts: Option<i64>,
    pub msg: String,
}

fn valid_invocation_id(id: &str) -> Option<&str> {
    let s = id.trim();
    if s.is_empty()
        || s.len() > 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(s)
}

/// Result of querying a user unit's recent journal records (`R15-04`).
/// `raw_record_count` counts every pre-filter journal record (including empty timestamped records
/// discarded from `entries`) so tail-truncation checks against `-n <limit>` stay exact.
#[derive(Debug, Clone)]
pub struct JournalUnitOutput {
    pub entries: Vec<JournalEntry>,
    pub invocation_scoped: bool,
    pub raw_record_count: usize,
}

/// Parse `journalctl -o short-unix` output (or raw untimestamped lines from minimal mocks)
/// into `(entries, raw_record_count)` where `raw_record_count` counts EVERY pre-filter journal
/// record (including empty timestamped records discarded from `entries`, `R15-04`).
/// Skips journalctl banner lines (`-- No entries --`, etc.).
///
/// R11-04 & R12-08: Preserves multiline timestamped journal record boundaries and exact leading
/// indentation on message & continuation lines (including records whose initial timestamped line
/// has an empty message body followed by indented continuation lines!) before redaction.
pub fn parse_journal_records_with_raw_count(out: &str) -> (Vec<JournalEntry>, usize) {
    let mut entries: Vec<JournalEntry> = Vec::new();
    let mut pending: Option<JournalEntry> = None;
    let mut saw_ts = false;
    let mut raw_record_count = 0usize;

    let flush_pending = |entries: &mut Vec<JournalEntry>, pending: &mut Option<JournalEntry>| {
        if let Some(mut e) = pending.take() {
            while e.msg.ends_with('\n') {
                e.msg.pop();
            }
            if let Some(stripped) = e.msg.strip_prefix('\n') {
                e.msg = stripped.to_string();
            }
            if !e.msg.trim().is_empty() {
                entries.push(e);
            }
        }
    };

    for raw in out.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let clean_raw = strip_ansi(raw);
        let trimmed = clean_raw.trim();
        if trimmed.is_empty() {
            if let Some(p) = pending.as_mut() {
                p.msg.push('\n');
            }
            continue;
        }
        if trimmed.starts_with("-- ") {
            continue;
        }
        if let (Some(ts), Some((_ident, msg))) = (journal_ts(&clean_raw), journal_msg(&clean_raw)) {
            flush_pending(&mut entries, &mut pending);
            saw_ts = true;
            raw_record_count += 1;
            pending = Some(JournalEntry {
                ts: Some(ts),
                msg: msg.trim_end().to_string(),
            });
        } else if saw_ts {
            // Multiline continuation of the pending timestamped journal record (even if its
            // initial line had an empty message body, R12-08!): attach intact with leading indent.
            if let Some(p) = pending.as_mut() {
                if !p.msg.is_empty() {
                    p.msg.push('\n');
                }
                p.msg.push_str(clean_raw.trim_end());
            }
        } else {
            raw_record_count += 1;
            entries.push(JournalEntry {
                ts: None,
                msg: clean_raw.trim_end().to_string(),
            });
        }
    }
    flush_pending(&mut entries, &mut pending);
    (entries, raw_record_count)
}

/// Convenience wrapper returning only the non-empty parsed `JournalEntry` records.
#[cfg(test)]
pub fn parse_journal_records(out: &str) -> Vec<JournalEntry> {
    parse_journal_records_with_raw_count(out).0
}

/// Query recent journal entries for a user unit, optionally scoped to `_SYSTEMD_INVOCATION_ID`.
/// Returns `Some(JournalUnitOutput)` on exit 0 (including pre-filter `raw_record_count`, `R15-04`),
/// or `None` if journalctl fails/times out.
pub fn journal_unit_records(
    unit: &str,
    n: &str,
    invocation_id: Option<&str>,
    timeout: Duration,
) -> Option<JournalUnitOutput> {
    let inv_arg = invocation_id
        .and_then(valid_invocation_id)
        .map(|id| format!("_SYSTEMD_INVOCATION_ID={id}"));
    let mut cmd: Vec<&str> = vec!["journalctl", "--user", "-u", unit];
    if let Some(ref inv) = inv_arg {
        cmd.push(inv.as_str());
    }
    cmd.extend(["-n", n, "-o", "short-unix", "-a", "--no-pager"]);
    let (0, out) = run_timeout(&cmd, timeout)? else {
        return None;
    };
    let (entries, raw_record_count) = parse_journal_records_with_raw_count(&out);
    Some(JournalUnitOutput {
        entries,
        invocation_scoped: inv_arg.is_some(),
        raw_record_count,
    })
}

pub fn journal_lines_checked(unit: &str, n: &str, timeout: Duration) -> Option<Vec<String>> {
    let (0, out) = run_timeout(
        &[
            "journalctl",
            "--user",
            "-u",
            unit,
            "-n",
            n,
            "-o",
            "cat",
            "-a",
            "--no-pager",
        ],
        timeout,
    )?
    else {
        return None;
    };
    Some(
        out.lines()
            .map(|l| strip_ansi(l).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

pub fn journal_lines_timeout(unit: &str, n: &str, timeout: Duration) -> Vec<String> {
    journal_lines_checked(unit, n, timeout).unwrap_or_default()
}

pub fn journal_ts(line: &str) -> Option<i64> {
    let end = line.find(['.', ' '])?;
    line[..end].parse().ok()
}

pub fn journal_msg(line: &str) -> Option<(&str, &str)> {
    let rest = line.splitn(3, ' ').nth(2)?;
    if let Some((ident, msg)) = rest.split_once(": ") {
        return Some((ident.split('[').next().unwrap_or(ident), msg));
    }
    if let Some(ident) = rest.strip_suffix(':') {
        return Some((ident.split('[').next().unwrap_or(ident), ""));
    }
    None
}

/// Stream new journal lines of a user unit in O(1) memory since `cursor`, or from `midnight`.
/// Commits `*cursor` ONLY after `journalctl` exits cleanly (0).
pub fn journal_incremental_lines(
    unit: &str,
    midnight: i64,
    cursor: &mut Option<String>,
    all: bool,
    mut on_event: impl FnMut(Option<&str>),
) -> Option<bool> {
    let mut base = vec![
        "journalctl",
        "--user",
        "-u",
        unit,
        "--show-cursor",
        "-o",
        "short-unix",
        "--no-pager",
    ];
    if all {
        base.push("-a");
    }
    if let Some(c) = cursor.clone() {
        let mut cmd = base.clone();
        cmd.extend(["--after-cursor", c.as_str()]);
        let mut next_cursor: Option<String> = None;
        let code = run_streaming_lines(&cmd, TIMEOUT, MAX_JOURNAL_LINE, |line| {
            if let Some(cur) = line.strip_prefix("-- cursor: ") {
                let cur = cur.trim();
                if !cur.is_empty() {
                    next_cursor = Some(cur.to_string());
                }
            } else {
                on_event(Some(line));
            }
        });
        if code == Some(0) {
            if let Some(nc) = next_cursor {
                *cursor = Some(nc);
            }
            return Some(false);
        }
    }

    on_event(None);
    let since = format!("@{midnight}");
    let mut cmd = base;
    cmd.extend(["--since", since.as_str()]);
    let mut next_cursor: Option<String> = None;
    let code = run_streaming_lines(&cmd, TIMEOUT, MAX_JOURNAL_LINE, |line| {
        if let Some(cur) = line.strip_prefix("-- cursor: ") {
            let cur = cur.trim();
            if !cur.is_empty() {
                next_cursor = Some(cur.to_string());
            }
        } else {
            on_event(Some(line));
        }
    });
    if code == Some(0) {
        *cursor = next_cursor;
        Some(true)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_user_units_rejects_unknown_ids_and_handles_reordering() {
        let out = "\
Id=unknown-foreign.service\nActiveState=active\n\n\
Id=antigravity-cli-daemon.service\nLoadState=loaded\nActiveState=active\n\n\
Id=claude-remote-control.service\nLoadState=loaded\nActiveState=inactive\n";
        let units = parse_user_units_output(out);
        assert_eq!(units.len(), 2);
        assert_eq!(units[GEMINI_UNIT]["ActiveState"], "active");
        assert_eq!(units[CLAUDE_UNIT]["ActiveState"], "inactive");
        assert!(!units.contains_key(CODEX_UNIT));
        assert!(!units.contains_key(REX_UNIT));
    }

    #[test]
    fn unit_state_preserves_transitional_and_unknown_states_without_collapsing_to_stopped() {
        let out = "\
Id=claude-remote-control.service\nActiveState=activating\n\n\
Id=antigravity-cli-daemon.service\nActiveState=deactivating\n\n\
Id=codex-remote-control.timer\nActiveState=reloading\n\n\
Id=codex-remote-control.service\nActiveState=failed\n\n\
Id=rex.service\nActiveState=active\n\n\
Id=rex.socket\nActiveState=inactive\n";
        let snap = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(out),
        };
        assert_eq!(snap.unit_state(CLAUDE_UNIT), (None, "activating"));
        assert_eq!(snap.active(CLAUDE_UNIT), None);
        assert_eq!(snap.unit_state(GEMINI_UNIT), (None, "deactivating"));
        assert_eq!(snap.unit_state(CODEX_TIMER), (None, "reloading"));
        assert_eq!(snap.unit_state(CODEX_UNIT), (Some(false), "failed"));
        assert_eq!(snap.unit_state(REX_UNIT), (Some(true), "running"));
        assert_eq!(snap.unit_state(REX_SOCKET), (Some(false), "stopped"));

        // Unreadable snapshot or unknown state stays (None, "unavailable"), never false
        let failed = UnitsSnapshot::default();
        assert_eq!(failed.unit_state(CLAUDE_UNIT), (None, "unavailable"));
        let bogus = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output("Id=claude-remote-control.service\nActiveState=weird\n"),
        };
        assert_eq!(bogus.unit_state(CLAUDE_UNIT), (None, "unavailable"));
    }

    #[test]
    fn run_timeout_capped_limits_runaway_stdout() {
        let res = run_timeout_capped(
            &[
                "python3",
                "-I",
                "-c",
                "import sys; sys.stdout.write('A' * (512 * 1024))",
            ],
            Duration::from_secs(5),
            8 * 1024,
        );
        let (_, text) = res.expect("capped command should complete");
        assert_eq!(text.len(), 8 * 1024);
    }

    #[test]
    fn run_streaming_lines_folds_100k_lines_in_o1_memory() {
        let mut count = 0usize;
        let code = run_streaming_lines(
            &[
                "python3",
                "-I",
                "-c",
                "import sys; sys.stdout.write('line\\n' * 100000)",
            ],
            Duration::from_secs(5),
            MAX_JOURNAL_LINE,
            |l| {
                if l == "line" {
                    count += 1;
                }
            },
        );
        assert_eq!(code, Some(0));
        assert_eq!(count, 100_000);
    }

    #[test]
    fn parse_journal_records_preserves_empty_timestamped_record_ownership() {
        // R12-08: An empty timestamped journal record followed by an indented continuation line
        // MUST own that continuation line (never corrupting the previous `Capacity: 1/32` entry!).
        let raw = concat!(
            "100.000001 host claude[1]: Capacity: 1/32\n",
            "101.000001 host claude[1]: \n",
            "  Notes\n",
            "102.000001 host claude[1]:\n",
            "  Second\n",
            "103.000001 host claude[1]: \n",
            "104.000001 host claude[1]: Done\n",
        );
        let parsed = parse_journal_records(raw);
        assert_eq!(
            parsed,
            vec![
                JournalEntry {
                    ts: Some(100),
                    msg: "Capacity: 1/32".into(),
                },
                JournalEntry {
                    ts: Some(101),
                    msg: "  Notes".into(),
                },
                JournalEntry {
                    ts: Some(102),
                    msg: "  Second".into(),
                },
                JournalEntry {
                    ts: Some(104),
                    msg: "Done".into(),
                },
            ]
        );
    }
}
