//! Pure Rex parsing, cgroup occupancy, Tailscale URL validation, and systemd state derivation.

use crate::system::is_forbidden_char;
use std::fs;
use std::path::{Path, PathBuf};

/// Parse systemd's `ExecStart={ path=... ; argv[]=... ; ... }` value into argv tokens.
pub fn parse_exec_start_argv(raw: &str) -> Vec<String> {
    let last = raw
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(raw);
    let Some(start) = last.find("argv[]=") else {
        return Vec::new();
    };
    let rest = &last[start + 7..];
    let body = rest.split(" ; ").next().unwrap_or(rest).trim();
    body.split_whitespace().map(String::from).collect()
}

/// Extract Unix filesystem socket paths from systemd's multi-line `Listen=` property, preserving spaces.
/// Strict fail-closed parser (R3-08): returns `None` if `raw` has no non-empty lines, contains any
/// malformed/unrecognized listener entry, or yields zero usable absolute filesystem socket paths.
pub fn parse_listen_paths_strict(raw: &str) -> Option<Vec<PathBuf>> {
    const VALID_TYPES: &[&str] = &[
        "Stream",
        "Datagram",
        "SequentialPacket",
        "FIFO",
        "Special",
        "Netlink",
        "MessageQueue",
        "USBFunctionDescriptors",
        "USBFunctionStrings",
    ];
    let mut out = Vec::new();
    let mut saw_any = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_any = true;
        let (path_part, kind_ok) = match trimmed.rsplit_once(" (") {
            Some((head, tail)) => match tail.strip_suffix(')') {
                Some(kind) if VALID_TYPES.contains(&kind) => (head.trim(), true),
                _ => return None,
            },
            None => (trimmed, false),
        };
        if !path_part.starts_with('/') || path_part.contains('\0') || path_part.contains("..") {
            return None;
        }
        if !kind_ok && !path_part.ends_with(".sock") {
            return None;
        }
        out.push(PathBuf::from(path_part));
    }
    (saw_any && !out.is_empty()).then_some(out)
}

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
            if let Some(h) = args
                .get(i + 1)
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            {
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

/// True when a process lives directly in systemd's `rex.service` (or its `/server` child cgroup).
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

/// Count `terminal-*` subdirectories under Rex's delegated cgroup.
/// Honest occupancy (AT-SEC-4): returns `None` if any directory entry or `file_type()` fails.
pub fn count_cgroup_terminals_at(root: &Path, control_group: Option<&str>) -> Option<u64> {
    let cg = control_group?.trim();
    if cg.is_empty() || !cg.starts_with('/') || cg.contains("..") {
        return None;
    }
    let dir = root.join(cg.trim_start_matches('/'));
    let rd = fs::read_dir(dir).ok()?;
    let mut count = 0u64;
    for entry in rd {
        let Ok(entry) = entry else {
            return None;
        };
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("terminal-") {
            match entry.file_type() {
                Ok(ft) if ft.is_dir() => count += 1,
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }
    Some(count)
}

pub fn count_cgroup_terminals(control_group: Option<&str>) -> Option<u64> {
    let root = std::env::var_os("AGENT_USAGE_CGROUP_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    count_cgroup_terminals_at(&root, control_group)
}

/// Strict validator for a Tailscale HTTPS URL (`https://<labels>.ts.net`, no path/userinfo/port/query).
pub fn valid_ts_https_url(u: &str) -> Option<String> {
    if u.len() > 256
        || u.chars()
            .any(|c| is_forbidden_char(c) || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let rest = u.strip_prefix("https://")?;
    let host = rest.strip_suffix('/').unwrap_or(rest);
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
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !labels.iter().all(|l| ok_label(l)) {
        return None;
    }
    Some(format!("https://{host}"))
}

/// Strict validator for a Tailscale login URL (`https://login.tailscale.com/<path>`).
pub fn valid_ts_login_url(u: &str) -> Option<String> {
    if u.len() > 256
        || u.chars().any(|c| {
            is_forbidden_char(c)
                || c.is_whitespace()
                || matches!(c, '@' | '\\' | '#' | '<' | '>' | '"' | '\'')
        })
        || u.contains("..")
    {
        return None;
    }
    let rest = u.strip_prefix("https://login.tailscale.com/")?;
    if rest.is_empty() || rest.contains("//") {
        return None;
    }
    Some(u.to_string())
}

/// Normalize Rex's `tailscale.state` + `tailscale.https.state` into a compact UI state.
pub fn normalize_tailscale_state(
    ts_state: Option<&str>,
    https_state: Option<&str>,
    configured: bool,
) -> &'static str {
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
        (Some("inactive"), Some("dead" | "exited"), Some("active" | "activating"))
            if !has_adhoc =>
        {
            "standby"
        }
        (Some("inactive"), Some("dead" | "exited"), Some("inactive")) if !has_adhoc => "stopped",
        _ if has_adhoc => "adhoc",
        _ => "unreadable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;

    #[test]
    fn state_truth_table() {
        assert_eq!(
            derive_rex_state(Some("active"), Some("running"), Some("active"), 0, false),
            "running"
        );
        assert_eq!(
            derive_rex_state(Some("active"), None, Some("active"), 0, false),
            "running"
        );
        assert_eq!(
            derive_rex_state(Some("inactive"), Some("dead"), Some("active"), 0, false),
            "standby"
        );
        assert_eq!(
            derive_rex_state(Some("inactive"), Some("dead"), Some("inactive"), 0, false),
            "stopped"
        );
        assert_eq!(
            derive_rex_state(Some("inactive"), Some("dead"), Some("inactive"), 0, true),
            "adhoc"
        );
        assert_eq!(
            derive_rex_state(None, None, Some("active"), 0, true),
            "adhoc"
        );
        assert_eq!(
            derive_rex_state(None, None, Some("active"), 0, false),
            "unreadable"
        );
        assert_eq!(
            derive_rex_state(Some("inactive"), None, Some("active"), 0, false),
            "unreadable"
        );
        assert_eq!(
            derive_rex_state(Some("activating"), Some("start"), Some("active"), 0, false),
            "starting"
        );
        assert_eq!(
            derive_rex_state(
                Some("activating"),
                Some("auto-restart"),
                Some("active"),
                2,
                false
            ),
            "restarting"
        );
        assert_eq!(
            derive_rex_state(
                Some("deactivating"),
                Some("stop-sigterm"),
                Some("active"),
                0,
                false
            ),
            "stopping"
        );
        assert_eq!(
            derive_rex_state(Some("failed"), Some("failed"), Some("active"), 1, false),
            "failed"
        );
        assert_eq!(
            derive_rex_state(Some("inactive"), Some("dead"), Some("failed"), 0, false),
            "failed"
        );
    }

    #[test]
    fn exec_start_args_and_listen_parsing() {
        let raw = "{ path=/home/u/.local/bin/rex ; argv[]=/home/u/.local/bin/rex server run --log-format text --tailscale --tailscale-hostname rex-fedora --extra-listen unix://%t/rex/ro.sock ; ignore_errors=no }";
        let argv = parse_exec_start_argv(raw);
        let (ts, host, extra) = parse_rex_args(&argv, Path::new("/run/user/1000"));
        assert!(ts);
        assert_eq!(host.as_deref(), Some("rex-fedora"));
        assert_eq!(extra, Some(PathBuf::from("/run/user/1000/rex/ro.sock")));
        assert_eq!(
            parse_listen_paths_strict(
                "/run/user/1000/rex/server.sock (Stream)\n/tmp/my rex/custom.sock (Stream)"
            ),
            Some(vec![
                PathBuf::from("/run/user/1000/rex/server.sock"),
                PathBuf::from("/tmp/my rex/custom.sock"),
            ])
        );
        // R3-08: malformed / partial / non-path Listen= values MUST fail closed (None)!
        for bad in [
            "",
            "   ",
            "malformed-garbage",
            "relative/path.sock (Stream)",
            "/run/user/1000/rex/server.sock (UnknownType)",
            "/run/user/1000/rex/server.sock (Stream)\nmalformed-second-line",
            "/run/../etc/passwd (Stream)",
        ] {
            assert_eq!(
                parse_listen_paths_strict(bad),
                None,
                "must reject malformed Listen={bad:?}"
            );
        }
    }

    #[test]
    fn cgroup_terminal_extraction_and_unreadable_dir() {
        assert_eq!(
            rex_terminal_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/terminal-01a24009"
            ),
            Some("terminal-01a24009".into())
        );
        assert_eq!(
            rex_terminal_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/server"
            ),
            None
        );
        assert!(is_rex_service_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/server"
        ));
        assert!(!is_rex_service_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/rex.service/terminal-01a24009"
        ));

        let root = unique_test_dir("au-rex-cg");
        let cg = root.join("app.slice/rex.service");
        fs::create_dir_all(cg.join("terminal-1")).unwrap();
        fs::create_dir_all(cg.join("terminal-2")).unwrap();
        fs::create_dir_all(cg.join("server")).unwrap();
        assert_eq!(
            count_cgroup_terminals_at(&root, Some("/app.slice/rex.service")),
            Some(2)
        );
        assert_eq!(count_cgroup_terminals_at(&root, Some("/missing")), None);
        assert_eq!(count_cgroup_terminals_at(&root, Some("/../escape")), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tailscale_normalization_and_url_validation() {
        assert_eq!(
            normalize_tailscale_state(Some("running"), Some("available"), true),
            "ready"
        );
        assert_eq!(
            normalize_tailscale_state(Some("running"), Some("pending"), true),
            "pending"
        );
        assert_eq!(
            normalize_tailscale_state(Some("NeedsLogin"), None, true),
            "needs_login"
        );
        assert_eq!(
            normalize_tailscale_state(Some("needs_machine_approval"), None, true),
            "needs_approval"
        );
        assert_eq!(
            normalize_tailscale_state(Some("disabled"), None, false),
            "off"
        );

        assert_eq!(
            valid_ts_https_url("https://rex-fedora.tail624f02.ts.net"),
            Some("https://rex-fedora.tail624f02.ts.net".into())
        );
        assert_eq!(
            valid_ts_https_url("http://rex-fedora.tail624f02.ts.net"),
            None
        );
        assert_eq!(valid_ts_https_url("https://evil.example.com"), None);
        assert_eq!(valid_ts_https_url("https://user@rex.tail.ts.net"), None);
        assert_eq!(valid_ts_https_url("https://rex.tail.ts.net/path"), None);
        assert_eq!(valid_ts_https_url("https://rex.tail.ts.net\\evil"), None);

        assert_eq!(
            valid_ts_login_url("https://login.tailscale.com/a/abc123"),
            Some("https://login.tailscale.com/a/abc123".into())
        );
        for bad in [
            "https://evil.com/a/abc",
            "https://login.tailscale.com:8443/a/abc123",
            "https://user@login.tailscale.com/a/abc123",
            "https://login.tailscale.com/a/abc\\evil",
            "https://login.tailscale.com/a/../evil",
            "https://login.tailscale.com/a/abc\u{202E}",
        ] {
            assert_eq!(valid_ts_login_url(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn symlink_to_activation_socket_is_rejected() {
        let dir = unique_test_dir("au-rex-sym");
        let real = dir.join("server.sock");
        let link = dir.join("alias.sock");
        let hard = dir.join("hard.sock");
        fs::write(&real, b"").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        fs::hard_link(&real, &hard).unwrap();
        assert!(paths_same(&link, &real));
        assert!(paths_same(&hard, &real));
        let _ = fs::remove_dir_all(&dir);
    }
}
