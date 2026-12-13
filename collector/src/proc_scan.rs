//! Single-pass `/proc` scanner for Codex app-servers, interactive CLI sessions, and Rex servers.

use crate::rex::paths_same;
use crate::system::{home, runtime_dir};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn boot_time_and_hz() -> Option<(i64, i64)> {
    static CACHE: OnceLock<Option<(i64, i64)>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let btime: i64 = fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())?;
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (hz > 0).then_some((btime, hz as i64))
    })
}

/// Start time (Unix seconds) of a process: `<proc_root>/<pid>/stat` field 22 (clock ticks since boot).
fn process_start(proc_root: &Path, pid: u32) -> Option<i64> {
    let (btime, hz) = boot_time_and_hz()?;
    let stat = fs::read_to_string(proc_root.join(format!("{pid}/stat"))).ok()?;
    let ticks: i64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    Some(btime + ticks / hz)
}

pub struct RexProc {
    pub pid: u32,
    pub deleted: bool,
    pub since: Option<i64>,
    pub in_service_cgroup: bool,
    pub cmdline_tailscale: bool,
    pub cmdline_hostname: Option<String>,
    pub extra_unix_sock: Option<PathBuf>,
}

#[derive(Default)]
pub struct ProcScan {
    /// True ONLY when `read_dir("/proc")` succeeded cleanly (R6-06).
    pub scan_ok: bool,
    pub codex_managed: bool,
    pub codex_since: Option<i64>,
    pub codex_stray: i32,
    pub agy_total: i32,
    pub agy_connected: i32,
    pub claude_cli_pids: HashSet<u32>,
    pub rex_servers: Vec<RexProc>,
    pub rex_claude_terms: HashSet<String>,
    pub rex_codex_terms: HashSet<String>,
    pub rex_gemini_terms: HashSet<String>,
}

fn proc_rex_terminal(proc_root: &Path, pid: u32) -> Option<String> {
    let cg = fs::read_to_string(proc_root.join(format!("{pid}/cgroup"))).ok()?;
    crate::rex::rex_terminal_from_cgroup(&cg)
}

/// Extract the exact Unix socket path from `--listen unix://<path>` or `--listen=unix://<path>`.
pub(crate) fn extract_unix_listen_path(args: &[&[u8]]) -> Option<PathBuf> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == b"--listen" {
            if let Some(val) = args.get(i + 1) {
                if let Some(rest) = val.strip_prefix(b"unix://") {
                    if !rest.is_empty() {
                        return Some(PathBuf::from(String::from_utf8_lossy(rest).into_owned()));
                    }
                }
            }
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix(b"--listen=unix://") {
            if !rest.is_empty() {
                return Some(PathBuf::from(String::from_utf8_lossy(rest).into_owned()));
            }
        }
        i += 1;
    }
    None
}

fn split_proc_unix_line(line: &str) -> Option<(&str, &str)> {
    let mut rest = line.trim_start();
    // Skip columns 0..=5: Num, RefCount, Protocol, Flags, Type, St
    for _ in 0..6 {
        let idx = rest.find(|c: char| c.is_ascii_whitespace())?;
        rest = rest[idx..].trim_start();
    }
    let idx = rest.find(|c: char| c.is_ascii_whitespace())?;
    let ino = &rest[..idx];
    let path = rest[idx..].trim();
    if ino.is_empty() || path.is_empty() || !ino.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((ino, path))
}

/// Parse `/proc/net/unix` content and collect `socket:[<ino>]` entries bound to `target`.
pub(crate) fn parse_proc_net_unix_inodes(content: &str, target: &Path) -> HashSet<String> {
    let mut inodes = HashSet::new();
    for line in content.lines().skip(1) {
        let Some((ino, path)) = split_proc_unix_line(line) else {
            continue;
        };
        if path.starts_with('/') && paths_same(Path::new(path), target) {
            inodes.insert(format!("socket:[{ino}]"));
        }
    }
    inodes
}

fn proc_owns_any_socket(proc_root: &Path, pid: u32, target_inodes: &HashSet<String>) -> bool {
    if target_inodes.is_empty() {
        return false;
    }
    let Ok(rd) = fs::read_dir(proc_root.join(format!("{pid}/fd"))) else {
        return false;
    };
    for e in rd.flatten() {
        if let Ok(link) = fs::read_link(e.path()) {
            if let Some(s) = link.to_str() {
                if target_inodes.contains(s) {
                    return true;
                }
            }
        }
    }
    false
}

/// Single-pass `/proc` scan for Codex app-servers, interactive `agy`/`claude`/`codex` sessions,
/// and `rex server run` processes. Filters by UID and `exe` before reading `cmdline`/`cgroup`.
///
/// Blocking Codex stray criterion (R2-03, shared identically with `codex-remote-control-watchdog`):
/// an unmanaged `codex app-server` counts as `codex_stray` ONLY when its `--listen unix://...`
/// targets the exact managed `$HOME/.codex/app-server-control/app-server-control.sock` AND the
/// process holds an open socket fd bound to that exact path in `/proc/net/unix`.
pub fn scan_processes() -> ProcScan {
    #[cfg(any(test, feature = "test-endpoints"))]
    if let Ok(ms_s) = std::env::var("AGENT_USAGE_TEST_DELAY_PROCS_MS") {
        if let Ok(ms) = ms_s.trim().parse::<u64>() {
            if ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(ms.min(5_000)));
            }
        }
    }
    scan_proc_root(Path::new("/proc"))
}

/// Scan a process tree rooted at `proc_root` (extracted for deterministic R6-06 testing).
pub(crate) fn scan_proc_root(proc_root: &Path) -> ProcScan {
    let h = home();
    let managed_dir = h.join(".codex/packages/app-server-daemon");
    let control_sock = h.join(".codex/app-server-control/app-server-control.sock");
    let claude_versions_dir = h.join(".local/share/claude/versions");
    let rt = runtime_dir();
    let mut out = ProcScan::default();
    let mut control_sock_inodes: Option<HashSet<String>> = None;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let Ok(rd) = fs::read_dir(proc_root) else {
        return out;
    };
    out.scan_ok = true;
    for e in rd.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(md) = e.metadata() else { continue };
        if md.uid() != uid {
            continue;
        }
        let Ok(exe_link) = fs::read_link(proc_root.join(format!("{pid}/exe"))) else {
            continue;
        };
        let exe = exe_link.to_string_lossy();
        let exe_deleted = exe.ends_with(" (deleted)");
        let exe_path = Path::new(exe.strip_suffix(" (deleted)").unwrap_or(&exe));
        let exe_name = exe_path.file_name().and_then(|s| s.to_str());
        let is_agy = exe_name == Some("agy");
        let is_managed = exe_path.starts_with(&managed_dir);
        let is_codex = exe_name == Some("codex");
        let is_rex = exe_name == Some("rex");
        let is_claude_cli =
            exe_name == Some("claude") || exe_path.starts_with(&claude_versions_dir);
        if !is_agy && !is_managed && !is_codex && !is_rex && !is_claude_cli {
            continue;
        }
        let Ok(raw) = fs::read(proc_root.join(format!("{pid}/cmdline"))) else {
            continue;
        };
        let args: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
        if args.is_empty() {
            continue;
        }
        if is_rex {
            let is_server_run = args[1..]
                .windows(2)
                .any(|w| w[0] == b"server" && w[1] == b"run");
            if is_server_run {
                let sargs: Vec<String> = args
                    .iter()
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                let (ts_on, ts_host, extra_sock) = crate::rex::parse_rex_args(&sargs, &rt);
                let in_service_cgroup = fs::read_to_string(proc_root.join(format!("{pid}/cgroup")))
                    .is_ok_and(|cg| crate::rex::is_rex_service_cgroup(&cg));
                out.rex_servers.push(RexProc {
                    pid,
                    deleted: exe_deleted,
                    since: process_start(proc_root, pid),
                    in_service_cgroup,
                    cmdline_tailscale: ts_on,
                    cmdline_hostname: ts_host,
                    extra_unix_sock: extra_sock,
                });
            }
            continue;
        }
        if is_claude_cli {
            out.claude_cli_pids.insert(pid);
            let non_interactive = args[1..].iter().any(|a| {
                matches!(
                    *a,
                    b"-p"
                        | b"--print"
                        | b"--version"
                        | b"-v"
                        | b"auth"
                        | b"mcp"
                        | b"remote-control"
                )
            });
            if !non_interactive {
                if let Some(term) = proc_rex_terminal(proc_root, pid) {
                    out.rex_claude_terms.insert(term);
                }
            }
            continue;
        }
        if is_agy {
            if let Some(conn) = crate::gemini::agy_interactive_session(&args[1..]) {
                out.agy_total += 1;
                if conn {
                    out.agy_connected += 1;
                }
                if let Some(term) = proc_rex_terminal(proc_root, pid) {
                    out.rex_gemini_terms.insert(term);
                }
            }
            continue;
        }
        let sub_args = &args[1..];
        let is_app_server = sub_args.first() == Some(&&b"app-server"[..])
            && !sub_args.iter().any(|a| *a == b"daemon" || *a == b"proxy");
        if is_app_server {
            if is_managed {
                if sub_args.contains(&&b"--remote-control"[..]) {
                    out.codex_managed = true;
                    out.codex_since = process_start(proc_root, pid);
                }
            } else if is_codex {
                if let Some(listen_path) = extract_unix_listen_path(&sub_args[1..]) {
                    if paths_same(&listen_path, &control_sock) {
                        let inodes = control_sock_inodes.get_or_insert_with(|| {
                            fs::read_to_string(proc_root.join("net/unix"))
                                .map(|c| parse_proc_net_unix_inodes(&c, &control_sock))
                                .unwrap_or_default()
                        });
                        if proc_owns_any_socket(proc_root, pid, inodes) {
                            out.codex_stray += 1;
                        }
                    }
                }
            }
        } else if is_codex
            && !sub_args.iter().any(|a| {
                matches!(
                    *a,
                    b"app-server" | b"daemon" | b"proxy" | b"exec" | b"mcp" | b"--version" | b"-V"
                )
            })
        {
            if let Some(term) = proc_rex_terminal(proc_root, pid) {
                out.rex_codex_terms.insert(term);
            }
        }
    }
    out
}

/// Build the `Part::CodexService` payload from a `ProcScan`, ensuring unreadable `/proc`
/// NEVER emits `running: false, observation: "verified"` (R6-06).
pub fn codex_service_from_scan(ps: &ProcScan) -> serde_json::Value {
    use crate::part::ObservationState;
    if ps.scan_ok {
        serde_json::json!({
            "running": ps.codex_managed,
            "service_state": if ps.codex_managed { "running" } else { "stopped" },
            "since": ps.codex_since,
            "stray_servers": ps.codex_stray,
            "observation": ObservationState::Verified,
        })
    } else {
        serde_json::json!({
            "running": serde_json::Value::Null,
            "service_state": "unavailable",
            "since": serde_json::Value::Null,
            "stray_servers": 0,
            "observation": ObservationState::Unavailable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_unix_listen_path_and_proc_net_unix_matching() {
        assert_eq!(
            extract_unix_listen_path(&[b"--listen", b"unix:///tmp/control.sock"]),
            Some(PathBuf::from("/tmp/control.sock"))
        );
        assert_eq!(
            extract_unix_listen_path(&[b"--listen=unix:///tmp/other.sock"]),
            Some(PathBuf::from("/tmp/other.sock"))
        );
        assert_eq!(
            extract_unix_listen_path(&[b"--listen", b"ws://127.0.0.1:8080"]),
            None
        );

        let proc_unix = "\
Num       RefCount Protocol Flags    Type St Inode Path\n\
0000000000000000: 00000002 00000000 00010000 0001 01 12345 /tmp/other.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 67890 /home/u/.codex/app-server-control/app-server-control.sock\n\
0000000000000000: 00000002 00000000 00010000 0001 01 99999 @abstract-sock\n";
        let inos = parse_proc_net_unix_inodes(
            proc_unix,
            Path::new("/home/u/.codex/app-server-control/app-server-control.sock"),
        );
        assert!(inos.contains("socket:[67890]"));
        assert!(!inos.contains("socket:[12345]"));
        assert!(!inos.contains("socket:[99999]"));
    }

    #[test]
    fn unreadable_or_missing_proc_root_sets_scan_ok_false_and_unavailable_observation() {
        let missing = crate::cache::unique_test_dir("au-proc-missing").join("does-not-exist");
        let ps = scan_proc_root(&missing);
        assert!(!ps.scan_ok, "missing /proc root must set scan_ok = false");
        let svc = codex_service_from_scan(&ps);
        assert!(
            svc["running"].is_null(),
            "running must be null on failed scan: {svc}"
        );
        assert_eq!(svc["service_state"], "unavailable");
        assert_eq!(svc["observation"], "unavailable");

        // Positive control: readable empty proc root sets scan_ok = true
        let empty = crate::cache::unique_test_dir("au-proc-empty");
        let ps_ok = scan_proc_root(&empty);
        assert!(ps_ok.scan_ok);
        let svc_ok = codex_service_from_scan(&ps_ok);
        assert_eq!(svc_ok["running"], false);
        assert_eq!(svc_ok["service_state"], "stopped");
        assert_eq!(svc_ok["observation"], "verified");
        let _ = fs::remove_dir_all(&empty);
    }
}
