//! Let Antigravity renew its own OAuth session. Only trust a subsequent
//! authenticated API response, never CLI output (which has no account ID).
use super::credentials::{load_until, oauth_key, GeminiCreds};
use crate::cache::{cache_dir, private_dir, read_cache_json, read_json, write_private};
use crate::system::{home, now, runtime_dir, trace};
use serde_json::json;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const LAST_ATTEMPT: &str = "gemini-renewal.json";
const COOLDOWN_SECS: i64 = 60;
const CLI_LIMIT: Duration = Duration::from_secs(7);

fn reload(deadline: Instant) -> GeminiCreds {
    let h = home();
    let settings = read_json(&h.join(".gemini/antigravity-cli/settings.json"));
    load_until(
        &h,
        settings.as_ref(),
        true,
        deadline.min(Instant::now() + Duration::from_secs(2)),
    )
}

// Serialize concurrent collectors, then re-read the keyring. A waiting
// collector normally finds the token that the lock holder just renewed.
fn lock(dir: &Path, deadline: Instant) -> Option<File> {
    if !private_dir(dir) {
        return None;
    }
    let file = File::open(dir).ok()?;
    loop {
        // SAFETY: the directory fd stays open for the lifetime of the guard.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(file);
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
            || Instant::now() >= deadline
        {
            return None;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn run_usage(deadline: Instant) -> std::io::Result<()> {
    let bin = [
        home().join(".local/bin/agy"),
        PathBuf::from("/usr/local/bin/agy"),
        PathBuf::from("/usr/bin/agy"),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or(std::io::ErrorKind::NotFound)?;
    let mut cmd = Command::new(bin);
    cmd.args(["usage", "--json"])
        .current_dir(home())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("BROWSER", "/usr/bin/false");
    // Detach from terminals, bound the process group and stop AGY if the
    // widget cancels this collector. Check for parent death before prctl too.
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: pre_exec performs only Linux syscalls with scalar arguments.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1
                || libc::setsid() == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                // SAFETY: the unreaped child is the leader of the new session.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                return Err(std::io::ErrorKind::TimedOut.into());
            }
        }
    }
}

pub(super) enum Renewal {
    Retry(GeminiCreds),
    Changed(GeminiCreds),
    Unverified,
    Unavailable,
}

// An unavailable keyring is not evidence of a logout or account switch.
fn checked_reload(key: &str, deadline: Instant) -> Result<GeminiCreds, Renewal> {
    if Instant::now() >= deadline {
        return Err(Renewal::Unverified);
    }
    let current = reload(deadline);
    match &current {
        GeminiCreds::SignedOut | GeminiCreds::ApiKey => Err(Renewal::Changed(current)),
        _ => match oauth_key(&current) {
            Some(id) if id == key => Ok(current),
            Some(_) => Err(Renewal::Changed(current)),
            None => Err(Renewal::Unverified),
        },
    }
}

pub(super) fn renew(original: &GeminiCreds, deadline: Instant) -> Renewal {
    let Some(key) = oauth_key(original) else {
        return Renewal::Unavailable;
    };
    let GeminiCreds::OAuth {
        access_token: previous,
        can_refresh: true,
        ..
    } = original
    else {
        return Renewal::Unavailable;
    };
    let cache = cache_dir(&home());
    let dir = cache
        .clone()
        .unwrap_or_else(|| runtime_dir().join("ai-tracker"));
    let Some(_guard) = lock(&dir, deadline.min(Instant::now() + CLI_LIMIT)) else {
        return Renewal::Unavailable;
    };
    let current = match checked_reload(&key, deadline) {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    let GeminiCreds::OAuth {
        access_token,
        can_refresh,
        ..
    } = &current
    else {
        unreachable!()
    };
    if access_token.is_some() && access_token != previous {
        return Renewal::Retry(current);
    }
    if !can_refresh || Instant::now() >= deadline {
        return Renewal::Unavailable;
    }
    if let Some(cache) = cache.as_deref() {
        let at = now();
        if let Some(last) = read_cache_json(cache, LAST_ATTEMPT) {
            if last["account"] == key
                && last["at"]
                    .as_i64()
                    .is_some_and(|t| (0..COOLDOWN_SECS).contains(&at.saturating_sub(t)))
            {
                return Renewal::Unavailable;
            }
        }
        write_private(
            cache,
            LAST_ATTEMPT,
            json!({"at": at, "account": key}).to_string().as_bytes(),
        );
    }
    trace("gemini usage: requesting session renewal via agy");
    // Even an unsuccessful quota lookup may have rotated the token.
    let _ = run_usage(deadline.min(Instant::now() + CLI_LIMIT));
    match checked_reload(&key, deadline) {
        Ok(fresh) => match &fresh {
            GeminiCreds::OAuth { access_token, .. }
                if access_token.is_some() && access_token != previous =>
            {
                Renewal::Retry(fresh)
            }
            _ => Renewal::Unavailable,
        },
        Err(outcome) => outcome,
    }
}
