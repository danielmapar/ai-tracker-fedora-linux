//! Let Claude Code renew its own OAuth session. The tracker never sees the refresh token:
//! it runs a local CLI command, then re-reads the access token Claude Code saved.

use crate::cache::{cache_dir, lock_dir, read_cache_json, write_private};
use crate::claude::{read_creds, read_oauth_account, same_claude_account, ClaudeCreds};
use crate::system::{home, now, runtime_dir, tool, trace};
use serde_json::{json, Value};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const LAST_ATTEMPT: &str = "claude-renewal.json";
const COOLDOWN_SECS: i64 = 60;
/// How long this collector waits. The CLI normally takes about two seconds.
const WAIT_LIMIT: Duration = Duration::from_secs(8);
/// How long the CLI itself may run, enforced by `timeout` even if the collector is gone.
const CLI_LIMIT_SECS: &str = "45";

pub enum Renewal {
    Retry(ClaudeCreds),
    Changed,
    Unavailable,
}

/// `/usage` is a local command: it renews an expired login without a model request.
/// Safe mode and an empty tool list skip the user's hooks, plugins and MCP servers.
fn run_usage(deadline: Instant) {
    let bin = tool("claude");
    let mut cmd = Command::new("timeout");
    cmd.args(["-k", "5", CLI_LIMIT_SECS, &bin])
        .args(["-p", "/usage", "--no-session-persistence", "--safe-mode"])
        .args(["--strict-mcp-config", "--tools", ""])
        .current_dir(home())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("BROWSER", "/usr/bin/false");
    // SAFETY: pre_exec performs one async-signal-safe syscall.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    // Never kill the CLI from here, and do not tie it to this process: closing the menu kills
    // the collector, and interrupting a token rotation before it is saved can lose the login.
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
}

/// Renew once for `account`, sharing one attempt between concurrent collectors.
pub fn renew(previous: &str, account: &Value, deadline: Instant) -> Renewal {
    let h = home();
    let deadline = deadline.min(Instant::now() + WAIT_LIMIT);
    let reload = || {
        let creds = read_creds(&h.join(".claude/.credentials.json"), true);
        if !same_claude_account(read_oauth_account(&h).as_ref(), account) {
            return Renewal::Changed;
        }
        match creds {
            Some(c) if c.access_token().is_some_and(|t| t != previous) => Renewal::Retry(c),
            _ => Renewal::Unavailable,
        }
    };
    let cache = cache_dir(&h);
    let dir = cache
        .clone()
        .unwrap_or_else(|| runtime_dir().join("ai-tracker"));
    let Some(_guard) = lock_dir(&dir, deadline) else {
        return Renewal::Unavailable;
    };
    // Another collector or a Claude Code session may have renewed it already.
    match reload() {
        Renewal::Unavailable => {}
        done => return done,
    }
    if let Some(cache) = cache.as_deref() {
        let (at, key) = (now(), &account["account_id"]);
        if let Some(last) = read_cache_json(cache, LAST_ATTEMPT) {
            let recent = last["at"]
                .as_i64()
                .is_some_and(|t| (0..COOLDOWN_SECS).contains(&at.saturating_sub(t)));
            if recent && last["account"] == *key {
                return Renewal::Unavailable;
            }
        }
        write_private(
            cache,
            LAST_ATTEMPT,
            json!({"at": at, "account": key}).to_string().as_bytes(),
        );
    }
    trace("claude usage: requesting session renewal via claude");
    run_usage(deadline);
    reload()
}
