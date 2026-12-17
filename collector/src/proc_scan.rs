//! Discover Rex servers and count distinct Rex panes with interactive AI tools.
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
    pub rex_servers: Vec<RexProc>,
    pub rex_claude_terms: HashSet<String>,
    pub rex_codex_terms: HashSet<String>,
    pub rex_gemini_terms: HashSet<String>,
}

fn proc_rex_terminal(proc_root: &Path, pid: u32) -> Option<String> {
    let cg = fs::read_to_string(proc_root.join(format!("{pid}/cgroup"))).ok()?;
    crate::rex::rex_terminal_from_cgroup(&cg)
}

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

/// The kernel can hide exe for a same-UID, non-dumpable CLI. Only permit
/// these names for Rex pane counts. Never infer server identity from comm.
fn process_executable(dir: &Path, link: std::io::Result<PathBuf>) -> Option<PathBuf> {
    match link {
        Ok(path) => Some(path),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            let name = fs::read_to_string(dir.join("comm")).ok()?;
            match name.trim_end() {
                name @ ("codex" | "claude" | "agy") => Some(PathBuf::from(name)),
                _ => None,
            }
        }
        Err(_) => None,
    }
}

/// Scan a process tree rooted at `proc_root` (extracted for deterministic R6-06 testing).
pub(crate) fn scan_proc_root(proc_root: &Path) -> ProcScan {
    let h = home();
    let claude_versions_dir = h.join(".local/share/claude/versions");
    let rt = runtime_dir();
    let mut out = ProcScan::default();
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
        let dir = e.path();
        let Some(exe_link) = process_executable(&dir, fs::read_link(dir.join("exe"))) else {
            continue;
        };
        let exe = exe_link.to_string_lossy();
        let exe_deleted = exe.ends_with(" (deleted)");
        let exe_path = Path::new(exe.strip_suffix(" (deleted)").unwrap_or(&exe));
        let exe_name = exe_path.file_name().and_then(|s| s.to_str());
        let is_agy = exe_name == Some("agy");
        let is_codex = exe_name == Some("codex");
        let is_rex = exe_name == Some("rex");
        let is_claude_cli =
            exe_name == Some("claude") || exe_path.starts_with(&claude_versions_dir);
        if !is_agy && !is_codex && !is_rex && !is_claude_cli {
            continue;
        }
        let term = if is_rex {
            None
        } else {
            let Some(term) = proc_rex_terminal(proc_root, pid) else {
                continue;
            };
            Some(term)
        };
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
        // Ignore programs outside Rex and noninteractive CLI invocations.
        let Some(term) = term else {
            continue;
        };
        let args = &args[1..];
        if args
            .iter()
            .any(|a| matches!(*a, b"--version" | b"-V" | b"--help" | b"-h" | b"mcp"))
        {
            continue;
        }
        if is_claude_cli {
            if !args
                .iter()
                .any(|a| matches!(*a, b"-p" | b"--print" | b"auth" | b"update"))
            {
                out.rex_claude_terms.insert(term);
            }
        } else if is_agy {
            if !args.iter().any(|a| {
                matches!(
                    *a,
                    b"-p"
                        | b"--print"
                        | b"--prompt"
                        | b"usage"
                        | b"models"
                        | b"acp"
                        | b"update"
                        | b"login"
                        | b"logout"
                        | b"agent"
                        | b"agents"
                        | b"plugin"
                        | b"plugins"
                        | b"changelog"
                        | b"help"
                        | b"install"
                        | b"conversations"
                        | b"mic-serve"
                ) || a.starts_with(b"--print=")
                    || a.starts_with(b"--prompt=")
            }) {
                out.rex_gemini_terms.insert(term);
            }
        } else if is_codex
            && !args.iter().any(|a| {
                matches!(
                    *a,
                    b"app-server"
                        | b"exec"
                        | b"exec-server"
                        | b"review"
                        | b"login"
                        | b"logout"
                        | b"update"
                )
            })
        {
            out.rex_codex_terms.insert(term);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_interactive_tools_in_distinct_rex_panes_count() {
        let root = unique_test_dir("au-procs");
        assert!(!scan_proc_root(&root.join("missing")).scan_ok);
        for (pid, name, pane, args) in [
            ("10", "codex", "1", "codex"),
            ("11", "codex", "1", "codex"),
            ("12", "codex", "2", "codex\0app-server\0--stdio"),
            ("13", "agy", "3", "agy\0--print\0probe"),
            ("14", "agy", "4", "agy"),
            ("15", "claude", "", "claude"),
            ("16", "claude", "5", "claude"),
        ] {
            let dir = root.join(pid);
            fs::create_dir_all(&dir).unwrap();
            symlink(format!("/bin/{name}"), dir.join("exe")).unwrap();
            fs::write(dir.join("cmdline"), args).unwrap();
            fs::write(
                dir.join("cgroup"),
                format!("0::/user.slice/rex.service/terminal-{pane}"),
            )
            .unwrap();
        }
        let ps = scan_proc_root(&root);
        assert!(ps.scan_ok);
        assert_eq!(ps.rex_codex_terms, HashSet::from(["terminal-1".into()]));
        assert_eq!(ps.rex_gemini_terms, HashSet::from(["terminal-4".into()]));
        assert_eq!(ps.rex_claude_terms, HashSet::from(["terminal-5".into()]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restricted_exe_does_not_make_comm_a_server_identity() {
        let dir = unique_test_dir("au-comm");
        let denied = || Err(std::io::ErrorKind::PermissionDenied.into());
        fs::write(dir.join("comm"), "codex\n").unwrap();
        assert_eq!(
            process_executable(&dir, denied()),
            Some(PathBuf::from("codex"))
        );
        assert_eq!(
            process_executable(&dir, Err(std::io::ErrorKind::NotFound.into())),
            None
        );
        fs::write(dir.join("comm"), "rex\n").unwrap();
        assert_eq!(process_executable(&dir, denied()), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
