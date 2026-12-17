//! Gemini (Antigravity CLI) daemon status, strict URL validation, streaming drops, and `agy` session classifier.

use crate::cache::{load_day_cache, save_day_cache};
use crate::part::ObservationState;
use crate::system::{
    gemini_status_from_line, is_forbidden_char, journal_incremental_lines, journal_ts, parse_dur,
    strip_ansi, trace, JournalEntry, GEMINI_UNIT,
};
use crate::text::sanitize_error;
use serde_json::{json, Value};
use std::collections::VecDeque;

const GEMINI_DROPS_FILE: &str = "gemini-drops-v2.json";
const MAX_DROPS_KEPT: usize = 200;

/// Strict URL validator for Antigravity dashboard links: exact host `antigravity.google.com`,
/// HTTPS only, default port 443 only, clean path segments `^[A-Za-z0-9/._-]+$` with ZERO query
/// parameters (`?`/`&`/`=`, R10-04), no userinfo (`@`), no backslashes, no control/BiDi/whitespace.
pub fn validate_antigravity_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 512
        || raw.chars().any(|c| {
            is_forbidden_char(c)
                || c.is_whitespace()
                || matches!(
                    c,
                    '@' | '\\' | '#' | '<' | '>' | '"' | '\'' | '?' | '&' | '='
                )
        })
        || raw.contains("..")
    {
        return None;
    }
    if raw == "https://antigravity.google.com" {
        return Some(raw.to_string());
    }
    let rest = raw.strip_prefix("https://antigravity.google.com/")?;
    if rest.is_empty()
        || rest.contains("//")
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(raw.to_string())
}

/// Anchored parser for Gemini daemon metadata lines (`[RemoteControl] Instance name: ...` or
/// `Hostname: ...`, R11-05): rejects substring occurrences embedded inside prose and runs full
/// credential redaction (`sanitize_error`) before returning the bounded display string.
fn parse_gemini_instance_name(line: &str) -> Option<String> {
    let mut s = line.trim();
    for _ in 0..2 {
        if let Some(rest) = s.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                if end <= 32 {
                    s = rest[end + 1..].trim_start();
                    continue;
                }
            }
        }
        break;
    }
    let raw = s
        .strip_prefix("Instance name: ")
        .or_else(|| s.strip_prefix("Hostname: "))?
        .trim();
    if raw.is_empty() || raw.to_ascii_lowercase().contains("not assigned yet") {
        return None;
    }
    let cleaned: String = sanitize_error(raw).chars().take(60).collect();
    let cleaned = cleaned.trim_end().to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn is_gemini_start_boundary(msg: &str) -> bool {
    msg.contains("Starting Antigravity daemon")
        || ((msg.starts_with("Started ") || msg.starts_with("Starting "))
            && (msg.contains(GEMINI_UNIT) || msg.contains("Antigravity")))
}

/// Build invocation-scoped Gemini daemon worker status with explicit observation states (R7-07, R8-07).
/// - When `invocation_scoped` (`_SYSTEMD_INVOCATION_ID` matched), entries are already scoped to the
///   current invocation and still sliced from any startup boundary.
/// - On the unscoped fallback path (`!invocation_scoped`), drops any `-5s` grace window and strictly
///   rejects pre-activation (`ts < since`) records, requiring affirmative current-invocation
///   evidence (a strictly post-activation timestamp `ts >= since` OR a post-activation startup
///   boundary) before reporting `observation: "verified"` connectivity.
pub fn gemini_daemon_from_entries(
    service_active: Option<bool>,
    service_state: &'static str,
    since: Option<i64>,
    invocation_scoped: bool,
    entries: Option<&[JournalEntry]>,
) -> Value {
    let Some(active) = service_active else {
        let obs = if matches!(service_state, "activating" | "deactivating" | "reloading") {
            ObservationState::Unverified
        } else {
            ObservationState::Unavailable
        };
        return json!({
            "service_active": Value::Null,
            "service_state": service_state,
            "since": Value::Null,
            "state": Value::Null,
            "instance_name": Value::Null,
            "link": Value::Null,
            "drops_today": Value::Null,
            "observation": obs,
        });
    };
    if !active {
        return json!({
            "service_active": false,
            "service_state": service_state,
            "since": Value::Null,
            "state": Value::Null,
            "instance_name": Value::Null,
            "link": Value::Null,
            "drops_today": Value::Null,
            "observation": ObservationState::Verified,
        });
    }

    let Some(entries) = entries else {
        return json!({
            "service_active": true,
            "service_state": service_state,
            "since": since,
            "state": "Unknown",
            "instance_name": Value::Null,
            "link": "https://antigravity.google.com",
            "drops_today": Value::Null,
            "observation": ObservationState::Unavailable,
            "journal_ok": false,
        });
    };

    // Scope to current activation:
    // - Invocation-scoped path: slice from latest startup boundary if present; trust journald scope.
    // - Unscoped fallback path (R8-07): STRICTLY reject any pre-activation timestamp (`t < since`,
    //   ZERO negative grace!), and require affirmative current-invocation evidence before verifying.
    let latest_start_idx = entries
        .iter()
        .rposition(|e| is_gemini_start_boundary(&e.msg));
    let trusted_start_boundary = if let Some(idx) = latest_start_idx {
        match (entries[idx].ts, since) {
            (Some(start_ts), Some(s)) => start_ts >= s,
            _ => false,
        }
    } else {
        false
    };
    let slice_start = latest_start_idx.unwrap_or(0);
    let mut cur: Vec<(usize, &JournalEntry)> =
        entries.iter().enumerate().skip(slice_start).collect();
    if let Some(s) = since {
        if invocation_scoped {
            cur.retain(|(_, e)| e.ts.is_none_or(|t| t >= s - 5));
        } else {
            cur.retain(|(_, e)| e.ts.is_none_or(|t| t >= s));
        }
    }

    let mut state = None;
    let mut state_proven = false;
    let mut instance_name = None;
    let mut link = None;
    for &(idx, e) in cur.iter().rev() {
        let l = e.msg.as_str();
        if state.is_none() {
            if let Some(st) = gemini_status_from_line(l) {
                let proven = invocation_scoped
                    || e.ts.is_some_and(|t| since.is_some_and(|s| t >= s))
                    || (trusted_start_boundary && latest_start_idx.is_some_and(|si| idx > si));
                if proven {
                    state = Some(st.to_string());
                    state_proven = true;
                }
            }
        }
        if instance_name.is_none() {
            let proven = invocation_scoped
                || e.ts.is_some_and(|t| since.is_some_and(|s| t >= s))
                || (trusted_start_boundary && latest_start_idx.is_some_and(|si| idx > si));
            if proven {
                instance_name = parse_gemini_instance_name(l);
            }
        }
        if link.is_none() && gemini_status_from_line(l).is_some() {
            let proven = invocation_scoped
                || e.ts.is_some_and(|t| since.is_some_and(|s| t >= s))
                || (trusted_start_boundary && latest_start_idx.is_some_and(|si| idx > si));
            if proven {
                if let Some(i) = l.find("https://antigravity.google.com") {
                    if let Some(cand) = l[i..].split_whitespace().next() {
                        link = validate_antigravity_url(cand);
                    }
                }
            }
        }
    }
    let observation = if state.is_some() && state_proven {
        ObservationState::Verified
    } else {
        ObservationState::Unverified
    };
    if state.is_none() {
        state = Some("Unknown".to_string());
    }
    if link.is_none() {
        link = Some("https://antigravity.google.com".to_string());
    }
    json!({
        "service_active": true,
        "service_state": service_state,
        "since": since,
        "state": state,
        "instance_name": instance_name,
        "link": link,
        "drops_today": Value::Null,
        "observation": observation,
        "journal_ok": true,
    })
}

#[derive(Default)]
struct GeminiDropsAcc {
    events: VecDeque<(i64, i64)>,
    total_count: u64,
    longest_secs: i64,
    disc_at: Option<i64>,
    changed: bool,
}

impl GeminiDropsAcc {
    fn from_state(state: &Value) -> Self {
        let mut events: VecDeque<(i64, i64)> = state["events"]
            .as_array()
            .or_else(|| state.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|e| Some((e[0].as_i64()?, e[1].as_i64()?)))
                    .collect()
            })
            .unwrap_or_default();
        while events.len() > MAX_DROPS_KEPT {
            events.pop_front();
        }
        let derived_max = events.iter().map(|&(_, s)| s).max().unwrap_or(0);
        let total_count = state["total_count"]
            .as_u64()
            .unwrap_or(events.len() as u64)
            .max(events.len() as u64);
        let longest_secs = state["longest_secs"]
            .as_i64()
            .unwrap_or(derived_max)
            .max(derived_max);
        let disc_at = state["disc_at"].as_i64();
        Self {
            events,
            total_count,
            longest_secs,
            disc_at,
            changed: false,
        }
    }

    fn reset(&mut self) {
        self.events.clear();
        self.total_count = 0;
        self.longest_secs = 0;
        self.disc_at = None;
        self.changed = true;
    }

    fn record(&mut self, at: i64, secs: i64) {
        let secs = secs.max(0);
        if self.events.len() == MAX_DROPS_KEPT {
            self.events.pop_front();
        }
        self.events.push_back((at, secs));
        self.total_count = self.total_count.saturating_add(1);
        self.longest_secs = self.longest_secs.max(secs);
        self.changed = true;
    }

    fn fold_line(&mut self, line: &str, midnight: i64) {
        let Some(at) = journal_ts(line) else { return };
        if at < midnight {
            return;
        }
        let clean = strip_ansi(line);
        if let Some(i) = clean.find("Reconnected after ") {
            if let Some(secs) = parse_dur(&clean[i + 18..]) {
                self.record(at, secs);
                self.disc_at = None;
                return;
            }
        }
        if clean.contains("Started ") || clean.contains("Starting ") {
            if self.disc_at.take().is_some() {
                self.changed = true;
            }
            return;
        }
        if clean.contains("Reconnecting")
            || clean.contains("disconnected")
            || clean.contains("Disconnected")
        {
            if self.disc_at.is_none() {
                self.disc_at = Some(at);
                self.changed = true;
            }
        } else if clean.contains("Connected") {
            if let Some(d0) = self.disc_at.take() {
                self.record(at, (at - d0).max(1));
            }
        }
    }

    fn to_cache_state(&self) -> Value {
        let vec_events: Vec<(i64, i64)> = self.events.iter().copied().collect();
        json!({
            "events": vec_events,
            "total_count": self.total_count,
            "longest_secs": self.longest_secs,
            "disc_at": self.disc_at,
        })
    }

    fn to_output(&self) -> Value {
        let list: Vec<Value> = self
            .events
            .iter()
            .map(|(at, secs)| json!({ "at": at, "secs": secs }))
            .collect();
        json!({
            "drops_today": list,
            "drops_count_today": self.total_count,
            "longest_drop_sec_today": self.longest_secs,
        })
    }
}

/// Today's brief disconnects of `antigravity-cli-daemon.service`, folded in O(1) memory via streaming journal.
/// Persists independent `drops_count_today` and `longest_drop_sec_today` alongside the 200-entry timeline cap (R2-08).
pub fn gemini_drops(midnight: i64) -> Value {
    let (cached, mut cursor, state) = load_day_cache(GEMINI_DROPS_FILE, midnight);
    let prev_cursor = cursor.clone();
    let mut acc = GeminiDropsAcc::from_state(&state);

    let Some(rescanned) =
        journal_incremental_lines(GEMINI_UNIT, midnight, &mut cursor, true, |ev| {
            let Some(line) = ev else {
                acc.reset();
                return;
            };
            acc.fold_line(line, midnight);
        })
    else {
        return Value::Null;
    };
    trace(format!(
        "gemini drops: {} read",
        if rescanned { "full-day" } else { "incremental" }
    ));
    if !cached || rescanned || cursor != prev_cursor || acc.changed {
        save_day_cache(GEMINI_DROPS_FILE, midnight, &cursor, acc.to_cache_state());
    }
    acc.to_output()
}

/// Classify an `agy` process's arguments (after argv[0]).
pub fn agy_interactive_session(args: &[&[u8]]) -> Option<bool> {
    const SUBCOMMANDS: &[&[u8]] = &[
        b"acp",
        b"agent",
        b"agents",
        b"changelog",
        b"conversations",
        b"help",
        b"install",
        b"login",
        b"logout",
        b"mcp",
        b"mic-serve",
        b"models",
        b"plugin",
        b"plugins",
        b"remote-control",
        b"update",
        b"usage",
    ];
    const VALUE_FLAGS: &[&[u8]] = &[
        b"--conversation",
        b"-r",
        b"--resume",
        b"-m",
        b"--model",
        b"-i",
        b"--prompt-interactive",
        b"--input-format",
        b"--output-format",
        b"--json-schema",
        b"--print-timeout",
        b"--effort",
        b"--mode",
        b"--agent",
        b"--project",
        b"--log-file",
        b"--settings",
        b"--add-dir",
        b"-C",
        b"--cwd",
        b"-w",
        b"--worktree",
    ];
    let mut connected = false;
    let mut saw_positional = false;
    let mut after_ddash = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if !after_ddash {
            if a == b"--" {
                after_ddash = true;
                i += 1;
                continue;
            }
            if matches!(
                a,
                b"-p" | b"--print" | b"--prompt" | b"-h" | b"--help" | b"-v" | b"--version"
            ) || a.starts_with(b"--prompt=")
                || a.starts_with(b"--print=")
            {
                return None;
            }
            if a == b"--remote-control" {
                connected = true;
                i += 1;
                continue;
            }
            if VALUE_FLAGS.contains(&a) {
                i += 2;
                continue;
            }
            if a.starts_with(b"-") {
                i += 1;
                continue;
            }
        }
        if !saw_positional {
            saw_positional = true;
            if SUBCOMMANDS.contains(&a) {
                return None;
            }
        }
        i += 1;
    }
    Some(connected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_url_validator_rejects_spoofs_userinfo_ports_and_backslashes() {
        assert_eq!(
            validate_antigravity_url("https://antigravity.google.com"),
            Some("https://antigravity.google.com".into())
        );
        assert_eq!(
            validate_antigravity_url("https://antigravity.google.com/remote/env_1"),
            Some("https://antigravity.google.com/remote/env_1".into())
        );
        for bad in [
            "https://antigravity.google.com.evil.com/remote/1",
            "https://antigravity.google.com:8443/remote/1",
            "https://user@antigravity.google.com/remote/1",
            "https://antigravity.google.com/remote/1\\evil",
            "https://antigravity.google.com/remote/../secret",
            "https://antigravity.google.com/remote/1\u{202E}",
            "http://antigravity.google.com/remote/1",
            "https://antigravity.google.com/remote/env_OK?token=CANARY_QUERY",
            "https://antigravity.google.com/remote/env_OK?foo=bar",
        ] {
            assert_eq!(validate_antigravity_url(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn gemini_daemon_never_reports_connected_on_missing_or_unreadable_journal() {
        let ent = |ts: Option<i64>, msg: &str| JournalEntry {
            ts,
            msg: msg.to_string(),
        };

        // Active service with empty journal -> Unknown + unverified (NEVER Connected!)
        let empty = gemini_daemon_from_entries(Some(true), "running", Some(100), true, Some(&[]));
        assert_eq!(empty["state"], "Unknown");
        assert_eq!(empty["observation"], "unverified");

        // Active service with unreadable journal -> Unknown + unavailable
        let unreadable = gemini_daemon_from_entries(Some(true), "running", Some(100), false, None);
        assert_eq!(unreadable["state"], "Unknown");
        assert_eq!(unreadable["observation"], "unavailable");
        assert_eq!(unreadable["journal_ok"], false);

        // Unreadable systemd -> service_active: null + unavailable
        let no_systemd = gemini_daemon_from_entries(None, "unavailable", None, false, None);
        assert_eq!(no_systemd["service_active"], Value::Null);
        assert_eq!(no_systemd["observation"], "unavailable");

        // Transitional systemd state ("activating") preserved cleanly (R4-04)
        let trans = gemini_daemon_from_entries(None, "activating", None, false, None);
        assert_eq!(trans["service_active"], Value::Null);
        assert_eq!(trans["service_state"], "activating");
        assert_eq!(trans["observation"], "unverified");

        // Active service with only "Language server listening" (no remote-control status)
        // must remain Unknown + unverified (R2-13), NEVER Connected!
        let ls_only = vec![ent(Some(101), "Language server listening on port 41234")];
        let ls = gemini_daemon_from_entries(Some(true), "running", Some(100), true, Some(&ls_only));
        assert_eq!(ls["state"], "Unknown");
        assert_eq!(ls["observation"], "unverified");

        // R7-07: Stale prior-invocation Connected followed by fresh startup without new status
        // MUST stay Unknown + unverified (NEVER Connected)!
        let stale_prev = vec![
            ent(Some(50), "[RemoteControl] Starting Antigravity daemon"),
            ent(
                Some(51),
                "✔ Connected · https://antigravity.google.com/remote/env_OLD",
            ),
            ent(Some(200), "[RemoteControl] Starting Antigravity daemon"),
            ent(
                Some(201),
                "[RemoteControl] Instance name: Ready-Workstation",
            ),
        ];
        let fresh =
            gemini_daemon_from_entries(Some(true), "running", Some(200), false, Some(&stale_prev));
        assert_eq!(fresh["state"], "Unknown");
        assert_eq!(fresh["observation"], "unverified");
        assert_eq!(fresh["instance_name"], "Ready-Workstation");

        // R7-07 & R8-07: On unscoped fallback, drop the -5s grace completely: activation at t=200
        // with stale Connected at t=198 MUST remain Unknown + unverified!
        let stale_198 = vec![ent(
            Some(198),
            "✔ Connected · https://antigravity.google.com/remote/env_STALE",
        )];
        let res_198 =
            gemini_daemon_from_entries(Some(true), "running", Some(200), false, Some(&stale_198));
        assert_eq!(res_198["state"], "Unknown");
        assert_eq!(res_198["observation"], "unverified");

        // R8-07: Unscoped untimestamped Connected (even after untimestamped startup line) -> ambiguous -> unverified!
        let ambig = vec![
            ent(None, "[RemoteControl] Starting Antigravity daemon"),
            ent(
                None,
                "✔ Connected · https://antigravity.google.com/remote/env_AMBIG",
            ),
        ];
        let res_ambig =
            gemini_daemon_from_entries(Some(true), "running", Some(200), false, Some(&ambig));
        assert_eq!(res_ambig["state"], "Unknown");
        assert_eq!(res_ambig["observation"], "unverified");

        // R8-07 positive control: Unscoped strictly post-activation record (t=200 >= since=200) IS verified!
        let post_act = vec![ent(
            Some(200),
            "✔ Connected · https://antigravity.google.com/remote/env_FRESH",
        )];
        let res_post =
            gemini_daemon_from_entries(Some(true), "running", Some(200), false, Some(&post_act));
        assert_eq!(res_post["state"], "Connected");
        assert_eq!(res_post["observation"], "verified");

        // Spoofed subdomain link and query-parameter credential link in journal are never emitted;
        // arbitrary non-status prose carrying an antigravity link is also ignored (R10-04).
        let lines = vec![
            ent(
                Some(100),
                "Session title https://antigravity.google.com/remote/env_TITLE_SPOOF",
            ),
            ent(
                Some(101),
                "✔ Connected · https://antigravity.google.com/remote/env_OK?token=CANARY_QUERY",
            ),
            ent(
                Some(102),
                "✔ Connected · https://antigravity.google.com.evil.com/pwn",
            ),
        ];
        let d = gemini_daemon_from_entries(Some(true), "running", Some(100), true, Some(&lines));
        assert_eq!(d["state"], "Connected");
        assert_eq!(d["observation"], "verified");
        assert_eq!(d["link"], "https://antigravity.google.com");

        // R11-05: Instance metadata MUST be anchored (rejecting substring prose) AND pass through
        // full credential redaction (`sanitize_error`) so secrets in instance names never leak!
        let meta_lines = vec![
            ent(Some(100), "[RemoteControl] Starting Antigravity daemon"),
            ent(
                Some(101),
                "[RemoteControl] Instance name: lab token=CANARY_HOST",
            ),
            ent(
                Some(102),
                "Unrelated prose mentioning Instance name: spoofed-host",
            ),
            ent(Some(103), "[RemoteControl] Connected"),
        ];
        let d_meta =
            gemini_daemon_from_entries(Some(true), "running", Some(100), true, Some(&meta_lines));
        let inst = d_meta["instance_name"].as_str().unwrap_or("");
        assert!(
            inst.contains("lab") && !inst.contains("CANARY_HOST") && !inst.contains("spoofed-host"),
            "R11-05 instance_name must anchor and redact secrets: {d_meta}"
        );
    }

    #[test]
    fn gemini_drops_preserves_total_count_and_longest_outage_past_200_cap() {
        let midnight = 1_763_596_800i64;
        let mut acc = GeminiDropsAcc::default();
        // Event #1 is the longest outage (600s = 10m), followed by 200 short drops (5s each)
        acc.fold_line(
            &format!("{}.000 host agy[1]: Reconnected after 10m", midnight + 60),
            midnight,
        );
        for i in 1..=200i64 {
            acc.fold_line(
                &format!(
                    "{}.000 host agy[1]: Reconnected after 5s",
                    midnight + 100 + i
                ),
                midnight,
            );
        }
        let saved = acc.to_cache_state();
        let out1 = acc.to_output();
        assert_eq!(out1["drops_today"].as_array().unwrap().len(), 200);
        assert_eq!(out1["drops_count_today"], 201);
        assert_eq!(out1["longest_drop_sec_today"], 600);

        // Incremental reload from cache + 1 more short drop must preserve count=202 and max=600
        let mut acc2 = GeminiDropsAcc::from_state(&saved);
        acc2.fold_line(
            &format!("{}.000 host agy[1]: Reconnected after 3s", midnight + 999),
            midnight,
        );
        let out2 = acc2.to_output();
        assert_eq!(out2["drops_today"].as_array().unwrap().len(), 200);
        assert_eq!(out2["drops_count_today"], 202);
        assert_eq!(out2["longest_drop_sec_today"], 600);
    }

    #[test]
    fn agy_cli_session_classification() {
        let s = |v: &[&[u8]]| agy_interactive_session(v);
        assert_eq!(s(&[]), Some(false));
        assert_eq!(s(&[b"--remote-control"]), Some(true));
        assert_eq!(
            s(&[b"-m", b"gemini-4-carbon", b"--remote-control"]),
            Some(true)
        );
        assert_eq!(s(&[b"--model", b"models"]), Some(false));
        assert_eq!(s(&[b"fix the tests"]), Some(false));
        assert_eq!(s(&[b"--", b"models"]), None);
        assert_eq!(s(&[b"models"]), None);
        assert_eq!(s(&[b"conversations"]), None);
        assert_eq!(s(&[b"login"]), None);
        assert_eq!(s(&[b"logout"]), None);
        assert_eq!(s(&[b"usage"]), None);
        assert_eq!(s(&[b"remote-control", b"start"]), None);
        assert_eq!(s(&[b"mcp", b"list"]), None);
        assert_eq!(s(&[b"-p", b"hello"]), None);
        assert_eq!(s(&[b"--prompt=hello"]), None);
        assert_eq!(s(&[b"--help"]), None);
        assert_eq!(s(&[b"-v"]), None);
    }
}
