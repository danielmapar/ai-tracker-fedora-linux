//! Shared OS, bounded subprocess, HTTP client and Rex unit helpers.
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use crate::proc_scan::{scan_processes, ProcScan, RexProc};
pub use crate::text::{
    calendar_last_n_days, format_ymd, is_forbidden_char, parse_iso, parse_ymd, sanitize_text,
    strip_ansi, today,
};

pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Per-message read timeout of the Codex app-server.
pub const RPC_READ: Duration = Duration::from_secs(8);
/// Hard stdout cap for `run_timeout` (16 MiB) so runaway child output cannot exhaust memory.
pub const MAX_CMD_BYTES: usize = 16 * 1024 * 1024;
pub const REX_UNIT: &str = "rex.service";
pub const REX_SOCKET: &str = "rex.socket";

const KNOWN_UNITS: [&str; 2] = [REX_UNIT, REX_SOCKET];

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
        "Result",
        "MainPID",
        "NRestarts",
        "ControlGroup",
        "ExecStart",
        "Listen",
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

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        // SAFETY: getuid has no preconditions and cannot fail.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_user_units_rejects_unknown_ids_and_handles_reordering() {
        let out = "\
Id=unknown-foreign.service\nActiveState=active\n\n\
Id=rex.socket\nLoadState=loaded\nActiveState=active\n\n\
Id=rex.service\nLoadState=loaded\nActiveState=inactive\n";
        let units = parse_user_units_output(out);
        assert_eq!(units.len(), 2);
        assert_eq!(units[REX_SOCKET]["ActiveState"], "active");
        assert_eq!(units[REX_UNIT]["ActiveState"], "inactive");
        assert!(!units.contains_key("unknown-foreign.service"));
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
}
