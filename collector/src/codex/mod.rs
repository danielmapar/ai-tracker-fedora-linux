//! Codex account, quota windows, calendar 7-day tokens, streaming watchdog events, and relay holder.

mod rpc;

use crate::cache::{
    cache_dir, load_day_cache, read_bytes_capped, save_day_cache, with_last_good,
    with_last_good_in, AccountIdentity, MAX_ACCOUNT_IDENTITY_CHARS,
};
use crate::part::{
    attach_capped_window_meta, cap_usage_windows, ObservationState, Part, UsageWindow,
};
use crate::system::{
    calendar_last_n_days, format_ymd, home, is_offline, journal_incremental_lines, journal_msg,
    journal_ts, parse_ymd, sanitize_text, trace, CODEX_UNIT, TIMEOUT,
};
use crate::text::{decode_untrusted_bytes, is_forbidden_char, sanitize_error};
use rpc::{Rpc, RpcError};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Instant, UNIX_EPOCH};

/// Results flow to `main()` as `(Part, Value)` as soon as each one is known.
pub type Tx = mpsc::Sender<(Part, Value)>;

const EVENTS_FILE: &str = "codex-events-v2.json";
const EVENTS_KEPT: usize = 40;

const ACCOUNT_READ: u64 = 1;
const LIMITS_READ: u64 = 2;
const USAGE_READ: u64 = 3;
const RELAY_READ: u64 = 4;
/// R13-07 / Neon R13-05: Unique post-RPC verification IDs (`5 + LIMITS_READ = 7`, `5 + USAGE_READ = 8`)
/// so a delayed timed-out post-check response can NEVER collide with a subsequent post-check.
const POST_ACCOUNT_READ_BASE: u64 = 5;

/// Strict allowlist for Codex `rateLimitReachedType` values (R13-05).
fn allowlisted_limit_reached(v: &Value) -> Value {
    let Some(raw) = v.as_str() else {
        return Value::Null;
    };
    let clean = sanitize_text(raw, 32).to_ascii_lowercase();
    match clean.as_str() {
        "primary" => json!("primary"),
        "secondary" => json!("secondary"),
        "five_hour" => json!("five_hour"),
        "five-hour" => json!("five-hour"),
        "weekly" => json!("weekly"),
        "monthly" => json!("monthly"),
        "daily" => json!("daily"),
        "hourly" => json!("hourly"),
        "credits" => json!("credits"),
        "usage" => json!("usage"),
        "plan" => json!("plan"),
        "rate_limit" => json!("rate_limit"),
        "limit_reached" => json!("limit_reached"),
        _ => Value::Null,
    }
}

/// Validate Codex `credits.balance` as a finite numeric value or finite numeric string (R13-05).
fn sanitize_credits_balance(v: &Value) -> Value {
    if let Some(n) = v.as_f64().filter(|x| x.is_finite()) {
        return json!(n);
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if !t.is_empty() && t.len() <= 32 && t.parse::<f64>().is_ok_and(f64::is_finite) {
            return json!(t);
        }
    }
    Value::Null
}

/// Strict allowlist for Codex relay `status` values (R12-04). Any unrecognized string collapses to
/// `"unknown"` with `ObservationState::Unverified` so untrusted relay status can never leak secrets.
fn allowlisted_relay_status(raw: &str) -> Option<&'static str> {
    let clean = sanitize_text(raw, 32).to_ascii_lowercase();
    match clean.as_str() {
        "connected" => Some("connected"),
        "connecting" => Some("connecting"),
        "reconnecting" => Some("reconnecting"),
        "disconnected" => Some("disconnected"),
        "errored" => Some("errored"),
        "error" => Some("error"),
        "failed" => Some("failed"),
        "stopped" => Some("stopped"),
        "degraded" => Some("degraded"),
        "offline" => Some("offline"),
        "inactive" => Some("inactive"),
        "idle" => Some("idle"),
        "starting" => Some("starting"),
        "service not running" => Some("service not running"),
        _ => None,
    }
}

/// Non-truncating validator for Codex account identifiers (`email`, `accountId`, R12-09, R15-05).
/// - `Null` / absent -> `Ok(None)`
/// - Valid non-empty string `<= 256` chars without control/BiDi/whitespace -> `Ok(Some(trimmed))`
/// - Present empty/whitespace-only, oversized (`> 256` chars), non-string, or containing
///   control/BiDi/whitespace -> `Err(())` (malformed — NEVER silently falls back to email!).
fn parse_account_ident_field(v: &Value) -> Result<Option<String>, ()> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(());
            }
            if trimmed.chars().count() > MAX_ACCOUNT_IDENTITY_CHARS
                || trimmed
                    .chars()
                    .any(|c| is_forbidden_char(c) || c.is_whitespace())
            {
                return Err(());
            }
            Ok(Some(trimmed.to_string()))
        }
        _ => Err(()),
    }
}

/// Strict static allowlist for Codex relay holder descriptions (R2-04).
/// Maps recognized Codex application names to canonical static labels and collapses ANY
/// unrecognized or free-form text (including synthetic canaries) to `"another Codex app"`.
pub fn allowlisted_holder(raw: &str) -> &'static str {
    let clean = sanitize_text(raw, 64);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return "another Codex app";
    }
    let mut desktop = false;
    let mut cli = false;
    let mut ide = false;
    let mut app = false;
    for part in trimmed.split(" or ") {
        match part.trim().to_ascii_lowercase().as_str() {
            "codex desktop" => desktop = true,
            "codex cli" => cli = true,
            "codex ide" => ide = true,
            "codex app" | "codex" => app = true,
            _ => return "another Codex app",
        }
    }
    match (desktop, cli, ide, app) {
        (true, true, false, false) => "Codex Desktop or Codex CLI",
        (true, false, false, false) => "Codex Desktop",
        (false, true, false, false) => "Codex CLI",
        (false, false, true, false) => "Codex IDE",
        (false, false, false, true) => "Codex app",
        _ => "another Codex app",
    }
}

/// Which other Codex app on this computer holds the relay link, as the watchdog last found it.
pub fn relay_held_by(runtime_dir: &Path, now_secs: i64) -> Option<String> {
    let p = runtime_dir.join("codex-remote-control-watchdog.held");
    let md = fs::symlink_metadata(&p)
        .ok()
        .filter(|m| m.is_file() && !m.file_type().is_symlink() && m.len() <= 256)?;
    let at = md
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    if now_secs - at > 180 {
        return None;
    }
    let bytes = read_bytes_capped(&p, 256)?;
    let text = decode_untrusted_bytes(&bytes);
    let first = text.lines().next()?.trim();
    if first.is_empty() {
        return None;
    }
    Some(allowlisted_holder(first).to_string())
}

/// Classify a Codex watchdog journal line into a structured kind and an allowlisted display message.
pub fn classify_watchdog_message(raw: &str) -> (&'static str, String) {
    let clean = sanitize_text(raw, 200);
    if clean.starts_with("restarting") {
        return ("restart", "restarting background service".into());
    }
    if clean.contains("replacing it") {
        return (
            "replace",
            "unmanaged app-server blocking service; replacing it".into(),
        );
    }
    if clean.contains("starting it") {
        return (
            "start",
            "background service not running; starting it".into(),
        );
    }
    if clean == "background service is back" {
        return ("recovered", "background service is back".into());
    }
    if clean == "connected again" {
        return ("connected", "connected again".into());
    }
    if clean == "background service still not running" {
        return ("still_down", "background service still not running".into());
    }
    if clean.contains("bootstrap failed") {
        return ("failed", "bootstrap failed".into());
    }
    if clean.contains("start failed") {
        return ("failed", "start failed".into());
    }
    if clean.contains("restart failed") {
        return ("failed", "restart failed".into());
    }
    if let Some(after) = clean.strip_prefix("phone link held by ") {
        let holder_raw = after.split(" on this computer").next().unwrap_or("");
        let holder = allowlisted_holder(holder_raw);
        return (
            "held",
            format!("phone link held by {holder} on this computer; not restarting"),
        );
    }
    if let Some(miss_idx) = clean.find("(miss ") {
        let status = clean
            .strip_prefix("relay status=")
            .and_then(|s| s.split_whitespace().next())
            .filter(|s| {
                matches!(
                    *s,
                    "connected" | "errored" | "disconnected" | "connecting" | "unknown"
                )
            })
            .unwrap_or("unknown");
        let miss_tail = &clean[miss_idx + 6..];
        let n = miss_tail
            .split_whitespace()
            .next()
            .and_then(|d| d.parse::<u8>().ok())
            .filter(|&d| (1..=9).contains(&d))
            .unwrap_or(1);
        return ("miss", format!("relay status={status} (miss {n} of 3)"));
    }
    (
        "diagnostic",
        "watchdog check logged a diagnostic event".into(),
    )
}

/// Re-classify and sanitize cached recent events on read so stale/tampered cache files can never
/// surface raw or unallowlisted strings into NDJSON or snapshots (R2-04).
fn sanitize_cached_recent(state: &Value) -> (VecDeque<Value>, bool) {
    let mut dirty = false;
    let mut recent = VecDeque::new();
    for item in state["recent"].as_array().into_iter().flatten() {
        let Some(at) = item["at"].as_i64() else {
            dirty = true;
            continue;
        };
        let raw_msg = item["msg"].as_str().unwrap_or("");
        let (kind, safe_msg) = classify_watchdog_message(raw_msg);
        if item["kind"].as_str() != Some(kind) || item["msg"].as_str() != Some(safe_msg.as_str()) {
            dirty = true;
        }
        if recent.len() == EVENTS_KEPT {
            recent.pop_front();
            dirty = true;
        }
        recent.push_back(json!({ "at": at, "kind": kind, "msg": safe_msg }));
    }
    (recent, dirty)
}

/// Today's actions of the Codex watchdog, folded in O(1) memory via streaming journal cursor.
pub fn codex_events(midnight: i64) -> Value {
    let (cached, mut cursor, state) = load_day_cache(EVENTS_FILE, midnight);
    let prev_cursor = cursor.clone();
    let mut restarts = state["restarts"].as_u64().unwrap_or(0);
    let mut misses = state["relay_misses"].as_u64().unwrap_or(0);
    let (mut recent, mut rewrote_cache) = sanitize_cached_recent(&state);
    let (prev_restarts, prev_misses, prev_len) = (restarts, misses, recent.len());
    let mut added = false;

    let Some(rescanned) =
        journal_incremental_lines(CODEX_UNIT, midnight, &mut cursor, false, |ev| {
            let Some(line) = ev else {
                restarts = 0;
                misses = 0;
                recent.clear();
                rewrote_cache = true;
                return;
            };
            let Some((ident, msg)) = journal_msg(line) else {
                return;
            };
            if ident != "codex-remote-control-watchdog" {
                return;
            }
            let Some(at) = journal_ts(line) else { return };
            if at < midnight {
                return;
            }
            let (kind, safe_msg) = classify_watchdog_message(msg);
            if kind == "miss" {
                misses = misses.saturating_add(1);
            }
            if matches!(kind, "restart" | "start" | "replace") {
                restarts = restarts.saturating_add(1);
            }
            if recent.len() == EVENTS_KEPT {
                recent.pop_front();
            }
            recent.push_back(json!({ "at": at, "kind": kind, "msg": safe_msg }));
            added = true;
        })
    else {
        return Value::Null;
    };
    trace(format!(
        "codex events: {} read",
        if rescanned { "full-day" } else { "incremental" }
    ));
    let changed = added
        || rewrote_cache
        || restarts != prev_restarts
        || misses != prev_misses
        || recent.len() != prev_len;
    let recent_vec: Vec<Value> = recent.into_iter().collect();
    let v = json!({ "restarts": restarts, "relay_misses": misses, "recent": recent_vec });
    if !cached || rescanned || cursor != prev_cursor || changed {
        save_day_cache(EVENTS_FILE, midnight, &cursor, v.clone());
    }
    v
}

fn window_label(mins: i64) -> String {
    match mins {
        300 => "5-hour".into(),
        10_080 => "Weekly".into(),
        m if m > 0 && m % 1440 == 0 => format!("{}-day", m / 1440),
        m if m > 0 && m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-minute"),
    }
}

pub(crate) fn codex_windows(rl: &Value) -> Vec<UsageWindow> {
    let mut out = Vec::new();
    let limits: Vec<&Value> = match rl["rateLimitsByLimitId"].as_object() {
        Some(m) if !m.is_empty() => {
            // R13-10: Place primary `"codex"` limit first so per-provider window capping always
            // preserves core 5-hour / Weekly Codex windows ahead of auxiliary model limits!
            let mut ordered = Vec::with_capacity(m.len());
            if let Some(primary) = m.get("codex") {
                ordered.push(primary);
            }
            for (k, v) in m {
                if k != "codex" {
                    ordered.push(v);
                }
            }
            ordered
        }
        _ => vec![&rl["rateLimits"]],
    };
    let multi = limits.len() > 1;
    for l in limits {
        for slot in ["primary", "secondary"] {
            let w = &l[slot];
            let Some(pct) = w["usedPercent"].as_f64().filter(|p| p.is_finite()) else {
                continue;
            };
            let mut label = window_label(w["windowDurationMins"].as_i64().unwrap_or(0));
            if multi {
                if let Some(name) = l["limitName"]
                    .as_str()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .or_else(|| {
                        l["limitId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|n| !n.is_empty())
                    })
                    .filter(|n| *n != "codex")
                {
                    // R13-05: Run full credential redaction BEFORE clipping external window names!
                    let scrubbed = sanitize_error(name);
                    let clipped: String = scrubbed.chars().take(24).collect();
                    let clipped = clipped.trim_end();
                    if !clipped.is_empty() {
                        label = format!("{label} · {clipped}");
                    }
                }
            }
            out.push(UsageWindow {
                label,
                pct,
                resets_at: w["resetsAt"].as_i64(),
            });
        }
    }
    out
}

/// Compute `(today_tokens, last_7_days_tokens)` by exact civil calendar date (`[today - 6 ..= today]`).
/// Duplicate-bucket policy: deduplicate by normalized `"YYYY-MM-DD"`, keeping the maximum token
/// count per day so duplicate records never double-count.
pub fn codex_token_window(buckets: &[Value], today_date: &str) -> (u64, u64) {
    let window_dates: HashSet<String> = calendar_last_n_days(today_date, 7).into_iter().collect();
    if window_dates.is_empty() {
        return (0, 0);
    }
    let mut by_day: HashMap<String, u64> = HashMap::with_capacity(7);
    for b in buckets {
        let Some(raw_date) = b["startDate"].as_str() else {
            continue;
        };
        let Some((y, m, d)) = parse_ymd(raw_date) else {
            continue;
        };
        let norm = format_ymd(y, m, d);
        if !window_dates.contains(&norm) {
            continue;
        }
        let Some(tok) = b["tokens"].as_u64() else {
            continue;
        };
        by_day
            .entry(norm)
            .and_modify(|cur| {
                if tok > *cur {
                    *cur = tok;
                }
            })
            .or_insert(tok);
    }
    let today_tok = by_day.get(today_date).copied().unwrap_or(0);
    let last7 = by_day.values().fold(0u64, |acc, &v| acc.saturating_add(v));
    (today_tok, last7)
}

pub fn codex_unreachable() -> Value {
    json!({
        "error": if is_offline() { "offline (AGENT_USAGE_OFFLINE)" } else { "Codex is not reachable" },
        "error_code": "unavailable",
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AccountState {
    SignedIn(Option<AccountIdentity>),
    SignedOut,
    Unavailable,
}

fn clean_opt_str(v: &Value, max_chars: usize) -> Value {
    match v.as_str() {
        Some(s) => {
            let cleaned = sanitize_text(s, max_chars);
            if cleaned.is_empty() {
                Value::Null
            } else {
                json!(cleaned)
            }
        }
        None => Value::Null,
    }
}

fn last_good_part(name: &str, v: Value, account: Option<&AccountIdentity>) -> Value {
    let ok = v.get("error").is_none();
    with_last_good(name, v, ok, account)
}

/// Persist and restore Codex token totals with calculation-day awareness (R5-09):
/// - `collection_day` and `day` are persisted inside `codex-tokens-last.json` BEFORE writing so a
///   midnight-spanning run started on Day 1 that finishes on Day 2 never records Day 1's `today`
///   total as Day 2's!
/// - On a later failed refresh, the saved `collection_day` / `day` are preserved untouched; if the
///   saved calculation day differs from `(cur_date, cur_midnight)` (or is missing in a legacy file),
///   `stale.today` is cleared to `null` while `last_7_days` and `lifetime` survive.
fn last_good_codex_tokens_in(
    dir: Option<&Path>,
    v: Value,
    account: Option<&AccountIdentity>,
    cur_date: &str,
    cur_midnight: i64,
) -> Value {
    let ok = v.get("error").is_none();
    let mut res = with_last_good_in(dir, "codex-tokens-last.json", v, ok, account);
    if !ok {
        if let Some(stale) = res.get_mut("stale").and_then(Value::as_object_mut) {
            let saved_cd = stale.get("collection_day").and_then(Value::as_str);
            let saved_day = stale.get("day").and_then(Value::as_i64);
            let same_day = match (saved_cd, saved_day) {
                (Some(cd), Some(d)) => cd == cur_date && d == cur_midnight,
                (Some(cd), None) => cd == cur_date,
                (None, Some(d)) => d == cur_midnight,
                (None, None) => false,
            };
            if !same_day {
                stale.insert("today".into(), Value::Null);
            }
        }
    }
    res
}

fn last_good_codex_tokens(
    v: Value,
    account: Option<&AccountIdentity>,
    cur_date: &str,
    cur_midnight: i64,
) -> Value {
    let dir = cache_dir(&home());
    last_good_codex_tokens_in(dir.as_deref(), v, account, cur_date, cur_midnight)
}

/// Single validated parser for Codex `account/read` responses (R6-04, R7-03), driving BOTH
/// wire emission and account identity gating so the two can never diverge:
/// - Missing `"account"` key or non-object/non-null type -> `Unavailable`.
/// - `"account": null` -> verified `SignedOut`.
/// - `"account": { ... }` -> requires a recognized auth `type` (`chatgpt`/`oauth` with non-empty
///   `email` or `accountId`, OR `apiKey`/`apikey`); empty `{}` or missing required fields become
///   `Unavailable` (NEVER verified signed-in!).
fn parse_codex_account_result(res: Option<&Result<Value, RpcError>>) -> (AccountState, Value) {
    let malformed = || {
        (
            AccountState::Unavailable,
            json!({
                "logged_in": false,
                "observation": ObservationState::Unavailable,
                "error": "Malformed Codex account response",
            }),
        )
    };
    let Some(Ok(a)) = res else {
        return (
            AccountState::Unavailable,
            json!({
                "logged_in": false,
                "observation": ObservationState::Unavailable,
                "error": if is_offline() { "offline (AGENT_USAGE_OFFLINE)" } else { "Codex is not reachable" },
            }),
        );
    };
    match a.as_object().and_then(|o| o.get("account")) {
        Some(Value::Null) => (
            AccountState::SignedOut,
            json!({
                "logged_in": false,
                "email": Value::Null,
                "plan": Value::Null,
                "type": Value::Null,
                "observation": ObservationState::Verified,
            }),
        ),
        Some(acc @ Value::Object(_)) => {
            let acct_type = clean_opt_str(&acc["type"], 64);
            let Ok(email_str) = parse_account_ident_field(&acc["email"]) else {
                return malformed();
            };
            let Ok(id_str) = parse_account_ident_field(&acc["accountId"]) else {
                return malformed();
            };
            let email = email_str.as_deref().map_or(Value::Null, |s| json!(s));
            // R14-05: Run full credential redaction + strict plan allowlist on `planType`!
            let plan = acc["planType"]
                .as_str()
                .and_then(crate::text::sanitize_plan_name)
                .map(|p| json!(p))
                .unwrap_or(Value::Null);
            let type_str = acct_type.as_str();

            let valid = match type_str {
                Some(t) if t.eq_ignore_ascii_case("chatgpt") || t.eq_ignore_ascii_case("oauth") => {
                    email_str.is_some() || id_str.is_some()
                }
                Some(t)
                    if t.eq_ignore_ascii_case("apikey") || t.eq_ignore_ascii_case("api_key") =>
                {
                    true
                }
                _ => false,
            };
            if !valid {
                return malformed();
            }
            let mut out = json!({
                "logged_in": true,
                "email": email,
                "plan": plan,
                "type": acct_type,
                "observation": ObservationState::Verified,
            });
            // R8-03 / R9-05 / R11-07: ALWAYS emit `account_id` whenever present AND prefer
            // `AccountIdentity::Id` over `AccountIdentity::Email` so distinct accounts sharing
            // an email address NEVER collide in `_meta.accounts`, last-good caches, or placeholders!
            if let Some(ref id) = id_str {
                out["account_id"] = json!(id);
            }
            let identity = id_str
                .as_deref()
                .and_then(AccountIdentity::id)
                .or_else(|| email_str.as_deref().and_then(AccountIdentity::email));
            (AccountState::SignedIn(identity), out)
        }
        _ => malformed(),
    }
}

fn build_codex_part(
    id: u64,
    r: Option<Result<Value, RpcError>>,
    date: &str,
    midnight: i64,
    collected_at: i64,
    acct_state: &AccountState,
) -> Option<(Part, Value)> {
    let part = match id {
        ACCOUNT_READ => (Part::CodexAccount, parse_codex_account_result(r.as_ref()).1),
        LIMITS_READ => (
            Part::CodexUsage,
            match acct_state {
                // R2-01: Signed-out accounts NEVER inherit stale or default RPC limits!
                AccountState::SignedOut => json!({
                    "error": "Not signed in to Codex",
                    "error_code": "unauthorized",
                }),
                AccountState::Unavailable => codex_unreachable(),
                AccountState::SignedIn(acct) => last_good_part(
                    "codex-usage-last.json",
                    match r {
                        Some(Ok(rl)) => {
                            let main = &rl["rateLimits"];
                            let credits = &main["credits"];
                            let capped = cap_usage_windows(codex_windows(&rl));
                            let mut out = json!({
                                "windows": capped.windows,
                                "credits": if credits["unlimited"].as_bool() == Some(true) { json!("unlimited") }
                                           else if credits["hasCredits"].as_bool() == Some(true) { sanitize_credits_balance(&credits["balance"]) }
                                           else { Value::Null },
                                "limit_reached": allowlisted_limit_reached(&main["rateLimitReachedType"]),
                            });
                            attach_capped_window_meta(&mut out, &capped);
                            out
                        }
                        Some(Err(e)) => {
                            json!({ "error": e.limits_message(), "error_code": e.code() })
                        }
                        None => codex_unreachable(),
                    },
                    acct.as_ref(),
                ),
            },
        ),
        USAGE_READ => (
            Part::CodexTokens,
            match acct_state {
                // R2-01: Signed-out accounts NEVER inherit stale or default RPC token totals!
                AccountState::SignedOut => Value::Null,
                AccountState::Unavailable => codex_unreachable(),
                AccountState::SignedIn(acct) => last_good_codex_tokens(
                    match r {
                        Some(Ok(u)) => {
                            let buckets = u["dailyUsageBuckets"]
                                .as_array()
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let (today_tok, last7) = codex_token_window(buckets, date);
                            let lifetime = u["summary"]["lifetimeTokens"]
                                .as_u64()
                                .map(|n| json!(n))
                                .unwrap_or(Value::Null);
                            json!({
                                "today": today_tok,
                                "last_7_days": last7,
                                "lifetime": lifetime,
                                "collection_day": date,
                                "day": midnight,
                                "collected_at": collected_at,
                            })
                        }
                        Some(Err(e)) => {
                            json!({ "error": e.tokens_message(), "error_code": e.code() })
                        }
                        None => codex_unreachable(),
                    },
                    acct.as_ref(),
                    date,
                    midnight,
                ),
            },
        ),
        RELAY_READ => (
            Part::CodexRelay,
            match r {
                Some(Ok(s)) => {
                    let (status, obs) =
                        match s["status"].as_str().and_then(allowlisted_relay_status) {
                            Some(st) => (st, ObservationState::Verified),
                            None => ("unknown", ObservationState::Unverified),
                        };
                    // R12-04: Run full credential redaction (`sanitize_error`) on relay `serverName`
                    // BEFORE clipping to 64 chars so secrets in metadata never leak.
                    let name = s["serverName"].as_str().and_then(|n| {
                        let cleaned: String = sanitize_error(n).chars().take(64).collect();
                        let cleaned = cleaned.trim_end().to_string();
                        (!cleaned.is_empty()).then_some(cleaned)
                    });
                    json!({
                        "status": status,
                        "name": name,
                        "observation": obs,
                    })
                }
                _ => json!({ "status": "unknown", "observation": ObservationState::Unavailable }),
            },
        ),
        _ => return None,
    };
    Some(part)
}

fn codex_emit(
    tx: &Tx,
    id: u64,
    r: Option<Result<Value, RpcError>>,
    date: &str,
    midnight: i64,
    collected_at: i64,
    acct_state: &AccountState,
) {
    if let Some(part) = build_codex_part(id, r, date, midnight, collected_at, acct_state) {
        let _ = tx.send(part);
    }
}

fn account_identity(res: Option<&Result<Value, RpcError>>) -> AccountState {
    parse_codex_account_result(res).0
}

fn codex_account_changed() -> Value {
    json!({
        "error": "Codex account changed during refresh",
        "error_code": "account_changed",
    })
}

fn codex_account_verification_unavailable() -> Value {
    json!({
        "error": "Could not verify Codex account after refresh",
        "error_code": "account_verification_unavailable",
    })
}

/// Emit an account-scoped Codex part ONLY when `post_state == pre_state` (R12-06, R13-07):
/// - If post-RPC `account/read` failed/timed out (`AccountState::Unavailable`), discard the
///   unverifiable payload cleanly and emit `error_code: "account_verification_unavailable"`.
/// - If post-RPC `account/read` affirmatively observed a different account or sign-out, discard
///   and emit `error_code: "account_changed"`.
#[allow(clippy::too_many_arguments)]
fn emit_verified_account_part(
    tx: &Tx,
    id: u64,
    res: Result<Value, RpcError>,
    pre_state: &AccountState,
    post_state: &AccountState,
    date: &str,
    midnight: i64,
    collected_at: i64,
) {
    if pre_state != post_state {
        let part = match id {
            LIMITS_READ => Part::CodexUsage,
            USAGE_READ => Part::CodexTokens,
            _ => return,
        };
        let err_val = if matches!(post_state, AccountState::Unavailable) {
            codex_account_verification_unavailable()
        } else {
            codex_account_changed()
        };
        let _ = tx.send((part, err_val));
        return;
    }
    codex_emit(tx, id, Some(res), date, midnight, collected_at, pre_state);
}

/// Codex account, limits, token totals and relay status under one absolute deadline.
///
/// Security invariant (R12-06): Establish authoritative `pre_state` via `account/read` BEFORE
/// issuing account-scoped `rateLimits`/`usage` RPCs, and re-verify `post_state` via `account/read`
/// AFTER each account-scoped RPC completes; any mid-collection identity change discards the
/// mismatched payload cleanly without emitting or caching cross-account data.
pub fn codex_api(date: &str, midnight: i64, collected_at: i64, tx: &Tx) {
    let deadline = Instant::now() + TIMEOUT;
    let (mut rpc, via_daemon) = if is_offline() {
        (None, true)
    } else {
        match Rpc::daemon(deadline) {
            Ok(r) => (Some(r), true),
            Err(_) => (Rpc::private(deadline).ok(), false),
        }
    };
    if !via_daemon {
        // R3-04 & R8-05: Distinguish affirmatively absent control socket (`ErrorKind::NotFound`)
        // from an existing socket or unreadable control directory (`PermissionDenied`, etc.) so
        // an unreachable/unreadable daemon NEVER emits verified `"service not running"`.
        let sock_path = home().join(".codex/app-server-control/app-server-control.sock");
        let relay_val = match fs::symlink_metadata(&sock_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                json!({ "status": "service not running", "observation": ObservationState::Verified })
            }
            _ => json!({ "status": "unknown", "observation": ObservationState::Unavailable }),
        };
        let _ = tx.send((Part::CodexRelay, relay_val));
    }
    let all = [ACCOUNT_READ, LIMITS_READ, USAGE_READ];
    let fail_all = || {
        for id in all {
            codex_emit(
                tx,
                id,
                None,
                date,
                midnight,
                collected_at,
                &AccountState::Unavailable,
            );
        }
        if via_daemon {
            codex_emit(
                tx,
                RELAY_READ,
                None,
                date,
                midnight,
                collected_at,
                &AccountState::Unavailable,
            );
        }
    };
    let Some(r) = rpc.as_mut() else {
        return fail_all();
    };
    trace(format!(
        "codex rpc: connected ({})",
        if via_daemon {
            "daemon"
        } else {
            "private app-server"
        }
    ));
    if r.init(deadline).is_err() {
        return fail_all();
    }
    trace("codex rpc: initialized");

    let account_params = || json!({ "refreshToken": false });
    let slow = [
        (LIMITS_READ, "account/rateLimits/read", Value::Null),
        (USAGE_READ, "account/usage/read", json!({})),
    ];

    // Step 1: Establish authoritative pre-collection account identity BEFORE any account-scoped RPC.
    let pre_acct_res = r.call(ACCOUNT_READ, "account/read", account_params(), deadline);
    let pre_state = account_identity(Some(&pre_acct_res));
    codex_emit(
        tx,
        ACCOUNT_READ,
        Some(pre_acct_res),
        date,
        midnight,
        collected_at,
        &pre_state,
    );

    if via_daemon {
        let relay_res = r.call(
            RELAY_READ,
            "remoteControl/status/read",
            Value::Null,
            deadline,
        );
        codex_emit(
            tx,
            RELAY_READ,
            Some(relay_res),
            date,
            midnight,
            collected_at,
            &pre_state,
        );
    }

    // Signed-out or unavailable accounts do not need account-scoped RPCs (emit cleanly immediately).
    if !matches!(pre_state, AccountState::SignedIn(_)) {
        for (id, ..) in slow {
            codex_emit(tx, id, None, date, midnight, collected_at, &pre_state);
        }
        return;
    }

    if via_daemon {
        let pre_ref = &pre_state;
        thread::scope(|s| {
            let sides: Vec<_> = slow
                .into_iter()
                .map(|c| {
                    s.spawn(move || {
                        let opened = Rpc::daemon(deadline)
                            .and_then(|mut side| side.init(deadline).map(|_| side));
                        match opened {
                            Ok(mut side) => {
                                let res = side.call(c.0, c.1, c.2, deadline);
                                let post_res = side.call(
                                    POST_ACCOUNT_READ_BASE + c.0,
                                    "account/read",
                                    json!({ "refreshToken": false }),
                                    deadline,
                                );
                                let post_state = account_identity(Some(&post_res));
                                emit_verified_account_part(
                                    tx,
                                    c.0,
                                    res,
                                    pre_ref,
                                    &post_state,
                                    date,
                                    midnight,
                                    collected_at,
                                );
                                None
                            }
                            Err(_) => Some(c),
                        }
                    })
                })
                .collect();

            for h in sides {
                if let Ok(Some(c)) = h.join() {
                    let res = r.call(c.0, c.1, c.2, deadline);
                    let post_res = r.call(
                        POST_ACCOUNT_READ_BASE + c.0,
                        "account/read",
                        account_params(),
                        deadline,
                    );
                    let post_state = account_identity(Some(&post_res));
                    emit_verified_account_part(
                        tx,
                        c.0,
                        res,
                        pre_ref,
                        &post_state,
                        date,
                        midnight,
                        collected_at,
                    );
                }
            }
        });
    } else {
        for (id, method, params) in slow {
            let res = r.call(id, method, params, deadline);
            let post_res = r.call(
                POST_ACCOUNT_READ_BASE + id,
                "account/read",
                account_params(),
                deadline,
            );
            let post_state = account_identity(Some(&post_res));
            emit_verified_account_part(
                tx,
                id,
                res,
                &pre_state,
                &post_state,
                date,
                midnight,
                collected_at,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;

    #[test]
    fn relay_holder_file_and_strict_allowlist() {
        let dir = unique_test_dir("au-codex-relay");
        let p = dir.join("codex-remote-control-watchdog.held");
        fs::write(&p, "Codex Desktop\u{202E}\nignored second line\n").unwrap();
        let mtime = fs::metadata(&p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(
            relay_held_by(&dir, mtime + 30).as_deref(),
            Some("Codex Desktop")
        );
        assert_eq!(relay_held_by(&dir, mtime + 600), None);

        // Canary / arbitrary free-form holder collapses strictly to generic allowlisted label
        fs::write(&p, "CANARY_SECRET_HOLDER_999\n").unwrap();
        let mtime2 = fs::metadata(&p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let held = relay_held_by(&dir, mtime2 + 10).unwrap();
        assert_eq!(held, "another Codex app");
        assert!(!held.contains("CANARY"));

        assert_eq!(allowlisted_holder("Codex CLI"), "Codex CLI");
        assert_eq!(
            allowlisted_holder("Codex Desktop or Codex CLI"),
            "Codex Desktop or Codex CLI"
        );
        assert_eq!(
            allowlisted_holder("Codex Desktop CANARY_LEAK"),
            "another Codex app"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_signed_out_suppresses_default_rpc_usage_and_tokens() {
        let rpc_limits = json!({
            "rateLimits": {
                "primary": { "usedPercent": 42.0, "windowDurationMins": 300, "resetsAt": 1000 }
            }
        });
        let rpc_tokens = json!({
            "dailyUsageBuckets": [{ "startDate": "2026-11-04", "tokens": 500_000 }],
            "summary": { "lifetimeTokens": 1_840_000_000 }
        });

        let (_, lim) = build_codex_part(
            LIMITS_READ,
            Some(Ok(rpc_limits)),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::SignedOut,
        )
        .unwrap();
        assert!(lim.get("windows").is_none());
        assert_eq!(lim["error_code"], "unauthorized");

        let (_, tok) = build_codex_part(
            USAGE_READ,
            Some(Ok(rpc_tokens)),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::SignedOut,
        )
        .unwrap();
        assert_eq!(
            tok,
            Value::Null,
            "signed-out Codex must suppress non-empty RPC token totals"
        );
    }

    #[test]
    fn codex_malformed_account_payload_is_unavailable_not_verified_signout() {
        for bad in [
            json!({}),
            json!({ "account": {} }),
            json!({ "account": { "type": "chatgpt" } }),
            json!({ "account": { "type": "unknown", "email": "a@example.com" } }),
            json!({ "account": { "email": "a@example.com" } }),
            json!({ "account": "unexpected-string" }),
            json!({ "account": 123 }),
            json!(null),
        ] {
            let res: Result<Value, RpcError> = Ok(bad.clone());
            assert!(
                matches!(account_identity(Some(&res)), AccountState::Unavailable),
                "malformed {bad} must produce AccountState::Unavailable"
            );
            let (_, acct) = build_codex_part(
                ACCOUNT_READ,
                Some(Ok(bad.clone())),
                "2026-11-04",
                1_793_750_400,
                1_793_754_000,
                &AccountState::Unavailable,
            )
            .unwrap();
            assert_eq!(acct["logged_in"], false);
            assert_eq!(
                acct["observation"], "unavailable",
                "malformed {bad} must NEVER be verified sign-out: {acct}"
            );
            assert!(acct.get("error").is_some());
        }

        // Positive control: explicit `"account": null` IS verified signed-out!
        let so: Result<Value, RpcError> = Ok(json!({ "account": null }));
        assert!(matches!(
            account_identity(Some(&so)),
            AccountState::SignedOut
        ));
        let (_, acct_so) = build_codex_part(
            ACCOUNT_READ,
            Some(Ok(json!({ "account": null }))),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::SignedOut,
        )
        .unwrap();
        assert_eq!(acct_so["logged_in"], false);
        assert_eq!(acct_so["observation"], "verified");
        assert!(acct_so.get("error").is_none());

        // Positive controls: valid ChatGPT account & valid apiKey account
        let cg: Result<Value, RpcError> = Ok(json!({
            "account": { "type": "chatgpt", "email": "alice@example.com", "planType": "plus" }
        }));
        let (st_cg, val_cg) = parse_codex_account_result(Some(&cg));
        assert_eq!(
            st_cg,
            AccountState::SignedIn(AccountIdentity::email("alice@example.com"))
        );
        assert_eq!(val_cg["logged_in"], true);
        assert_eq!(val_cg["observation"], "verified");

        let ak: Result<Value, RpcError> = Ok(json!({ "account": { "type": "apiKey" } }));
        let (st_ak, val_ak) = parse_codex_account_result(Some(&ak));
        assert!(matches!(st_ak, AccountState::SignedIn(None)));
        assert_eq!(val_ak["logged_in"], true);
        assert_eq!(val_ak["observation"], "verified");

        // R8-03 & R9-05: accountId-only ChatGPT/OAuth account (including `@` inside accountId!)
        // emits `account_id` on the wire & keeps typed `AccountIdentity::Id` end-to-end!
        let id_only: Result<Value, RpcError> = Ok(json!({
            "account": { "type": "chatgpt", "email": null, "accountId": "acct@example.invalid", "planType": "plus" }
        }));
        let (st_id, val_id) = parse_codex_account_result(Some(&id_only));
        assert_eq!(
            st_id,
            AccountState::SignedIn(AccountIdentity::id("acct@example.invalid"))
        );
        assert_eq!(val_id["logged_in"], true);
        assert!(val_id["email"].is_null());
        assert_eq!(val_id["account_id"], "acct@example.invalid");
        assert_eq!(val_id["observation"], "verified");
        assert_eq!(
            crate::part::account_identity_key(&val_id).as_deref(),
            Some("id:acct@example.invalid")
        );

        // R11-07: Two distinct Codex accounts sharing the SAME email MUST emit & prefer explicit
        // `accountId`, keeping separate cache identities (`id:acct_a` vs `id:acct_b`)!
        let shared_a: Result<Value, RpcError> = Ok(json!({
            "account": { "type": "chatgpt", "email": "shared@example.com", "accountId": "acct_A", "planType": "plus" }
        }));
        let shared_b: Result<Value, RpcError> = Ok(json!({
            "account": { "type": "chatgpt", "email": "shared@example.com", "accountId": "acct_B", "planType": "pro" }
        }));
        let (st_a, val_a) = parse_codex_account_result(Some(&shared_a));
        let (st_b, val_b) = parse_codex_account_result(Some(&shared_b));
        assert_eq!(st_a, AccountState::SignedIn(AccountIdentity::id("acct_A")));
        assert_eq!(st_b, AccountState::SignedIn(AccountIdentity::id("acct_B")));
        assert_eq!(val_a["account_id"], "acct_A");
        assert_eq!(val_b["account_id"], "acct_B");
        assert_eq!(
            crate::part::account_identity_key(&val_a).as_deref(),
            Some("id:acct_a")
        );
        assert_eq!(
            crate::part::account_identity_key(&val_b).as_deref(),
            Some("id:acct_b")
        );
        let iso_dir = crate::cache::unique_test_dir("au-codex-shared-email");
        let AccountState::SignedIn(ref id_a) = st_a else {
            panic!("expected SignedIn");
        };
        let AccountState::SignedIn(ref id_b) = st_b else {
            panic!("expected SignedIn");
        };
        let saved_a = with_last_good_in(
            Some(&iso_dir),
            "codex-usage-last.json",
            json!({ "windows": [{ "label": "5-hour", "pct": 42.0 }] }),
            true,
            id_a.as_ref(),
        );
        assert_eq!(saved_a["account_id"], "acct_A");
        let fail_b = with_last_good_in(
            Some(&iso_dir),
            "codex-usage-last.json",
            json!({ "error": "outage" }),
            false,
            id_b.as_ref(),
        );
        assert!(
            fail_b.get("stale").is_none(),
            "R11-07 Account B sharing email MUST NOT inherit Account A cache: {fail_b}"
        );
        let _ = fs::remove_dir_all(&iso_dir);

        // R8-05: Empty/missing relay status stays unverified, failed relay stays unavailable
        let (_, rel_empty) = build_codex_part(
            RELAY_READ,
            Some(Ok(json!({ "status": "" }))),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::Unavailable,
        )
        .unwrap();
        assert_eq!(rel_empty["status"], "unknown");
        assert_eq!(rel_empty["observation"], "unverified");
        let (_, rel_err) = build_codex_part(
            RELAY_READ,
            Some(Err(RpcError::Unavailable)),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::Unavailable,
        )
        .unwrap();
        assert_eq!(rel_err["status"], "unknown");
        assert_eq!(rel_err["observation"], "unavailable");

        // R12-04: Relay `serverName` runs full credential redaction AND unknown/injected relay
        // `status` collapses to `"unknown"` (`unverified`)!
        let (_, rel_secret) = build_codex_part(
            RELAY_READ,
            Some(Ok(json!({
                "status": "connected",
                "serverName": "lab token=TEST_HOST"
            }))),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::Unavailable,
        )
        .unwrap();
        assert_eq!(rel_secret["status"], "connected");
        assert_eq!(rel_secret["observation"], "verified");
        let rname = rel_secret["name"].as_str().unwrap_or("");
        assert!(
            rname.contains("lab") && !rname.contains("TEST_HOST"),
            "R12-04 relay serverName leaked secret: {rel_secret}"
        );
        let (_, rel_yaml) = build_codex_part(
            RELAY_READ,
            Some(Ok(json!({
                "status": "connected token=LEAK_STATUS",
                "serverName": "lab password: alpha, TEST_TAIL"
            }))),
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
            &AccountState::Unavailable,
        )
        .unwrap();
        assert_eq!(rel_yaml["status"], "unknown");
        assert_eq!(rel_yaml["observation"], "unverified");
        assert!(
            !rel_yaml.to_string().contains("TEST_TAIL")
                && !rel_yaml.to_string().contains("LEAK_STATUS"),
            "R12-04 relay leaked secret: {rel_yaml}"
        );

        // R12-09: Oversized (> 256-char) accountId MUST be rejected as Unavailable (never clipped!).
        let huge_id: Result<Value, RpcError> = Ok(json!({
            "account": { "type": "chatgpt", "accountId": "x".repeat(260), "planType": "plus" }
        }));
        let (st_huge, val_huge) = parse_codex_account_result(Some(&huge_id));
        assert_eq!(st_huge, AccountState::Unavailable);
        assert_eq!(val_huge["observation"], "unavailable");

        // R15-05: Present blank/whitespace `accountId` MUST be rejected at RPC ingestion as
        // `AccountState::Unavailable` (NEVER silently falling back to email-only identity!),
        // while absent or JSON `null` `accountId` continues to use email cleanly.
        for bad_id in ["", "   ", "\t\n"] {
            let blank_id: Result<Value, RpcError> = Ok(json!({
                "account": {
                    "type": "chatgpt",
                    "email": "alice@example.com",
                    "accountId": bad_id,
                    "planType": "plus"
                }
            }));
            let (st_blank, val_blank) = parse_codex_account_result(Some(&blank_id));
            assert_eq!(
                st_blank,
                AccountState::Unavailable,
                "R15-05 blank accountId {bad_id:?} must reject instead of falling back to email"
            );
            assert_eq!(val_blank["observation"], "unavailable");
            assert_eq!(val_blank["logged_in"], false);
        }
        let null_id: Result<Value, RpcError> = Ok(json!({
            "account": {
                "type": "chatgpt",
                "email": "alice@example.com",
                "accountId": Value::Null,
                "planType": "plus"
            }
        }));
        let (st_null, val_null) = parse_codex_account_result(Some(&null_id));
        assert_eq!(
            st_null,
            AccountState::SignedIn(AccountIdentity::email("alice@example.com"))
        );
        assert_eq!(val_null["observation"], "verified");

        // R13-05: Quota metadata redaction & allowlist validation (`limitName`, `limit_reached`, `credits.balance`).
        let sec_rl = json!({
            "rateLimits": {
                "credits": { "hasCredits": true, "unlimited": false, "balance": "token=CANARY_BAL" },
                "rateLimitReachedType": "primary token=CANARY_LIM",
            },
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "primary": { "usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1000 }
                },
                "custom_secret": {
                    "limitId": "custom_secret",
                    "limitName": "Model token=TEST_OTHER",
                    "primary": { "usedPercent": 40, "windowDurationMins": 300, "resetsAt": 1000 }
                }
            }
        });
        let w_sec = codex_windows(&sec_rl);
        assert_eq!(w_sec.len(), 2);
        assert_eq!(w_sec[0].label, "5-hour", "primary codex window comes first");
        assert!(
            !w_sec[1].label.contains("TEST_OTHER") && w_sec[1].label.contains("Model"),
            "R13-05 credential leaked in Codex window label: {:?}",
            w_sec[1].label
        );
        assert_eq!(
            allowlisted_limit_reached(&json!("primary token=CANARY_LIM")),
            Value::Null
        );
        assert_eq!(
            allowlisted_limit_reached(&json!("Primary")),
            json!("primary")
        );
        assert_eq!(
            sanitize_credits_balance(&json!("token=CANARY_BAL")),
            Value::Null
        );
        assert_eq!(sanitize_credits_balance(&json!("500")), json!("500"));

        // R13-07: Post-RPC account verification distinguishes failed/timed-out post-read
        // (`account_verification_unavailable`) from affirmative identity switch (`account_changed`)!
        let pre_a = AccountState::SignedIn(AccountIdentity::id("acct_a"));
        let post_b = AccountState::SignedIn(AccountIdentity::id("acct_b"));
        let (tx, rx) = mpsc::channel();
        emit_verified_account_part(
            &tx,
            LIMITS_READ,
            Ok(json!({ "rateLimits": {} })),
            &pre_a,
            &AccountState::Unavailable,
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
        );
        let (p1, v1) = rx.recv().unwrap();
        assert_eq!(p1, Part::CodexUsage);
        assert_eq!(v1["error_code"], "account_verification_unavailable");
        assert!(v1.get("windows").is_none());

        emit_verified_account_part(
            &tx,
            USAGE_READ,
            Ok(json!({ "dailyUsageBuckets": [] })),
            &pre_a,
            &post_b,
            "2026-11-04",
            1_793_750_400,
            1_793_754_000,
        );
        let (p2, v2) = rx.recv().unwrap();
        assert_eq!(p2, Part::CodexTokens);
        assert_eq!(v2["error_code"], "account_changed");

        // R14-05: Injected `planType` and non-integer `lifetimeTokens` MUST be redacted/rejected!
        let bad_plan: Result<Value, RpcError> = Ok(json!({
            "account": { "type": "chatgpt", "email": "p@example.com", "planType": "token=CANARYPLAN" }
        }));
        let (_, val_bp) = parse_codex_account_result(Some(&bad_plan));
        assert!(val_bp["plan"].is_null());
        assert!(!val_bp.to_string().contains("CANARYPLAN"));

        let signed_in_p = AccountState::SignedIn(AccountIdentity::email("p@example.com"));
        for bad_life in [
            json!("token=CANARYLIFE"),
            json!({"x": 1}),
            json!(-5),
            json!(true),
        ] {
            let (_, tok_v) = build_codex_part(
                USAGE_READ,
                Some(Ok(json!({
                    "dailyUsageBuckets": [],
                    "summary": { "lifetimeTokens": bad_life }
                }))),
                "2026-11-04",
                1_793_750_400,
                1_793_754_000,
                &signed_in_p,
            )
            .unwrap();
            assert!(
                tok_v["lifetime"].is_null(),
                "R14-05 non-u64 lifetimeTokens must become null: {tok_v}"
            );
            assert!(!tok_v.to_string().contains("CANARYLIFE"));
        }

        // R13-10 & R14-07: 500-limit payload preserves genuine primary "codex" windows first AND
        // retains the highest-utilization secondary windows (e.g. 99% ahead of 10%)!
        let mut big = serde_json::Map::new();
        big.insert(
            "codex".into(),
            json!({
                "limitId": "codex",
                "primary": { "usedPercent": 5, "windowDurationMins": 300, "resetsAt": 1000 },
                "secondary": { "usedPercent": 9, "windowDurationMins": 10080, "resetsAt": 2000 },
            }),
        );
        for i in 0..500 {
            big.insert(
                format!("aaa-{i:04}"),
                json!({
                    "limitId": format!("aaa-{i:04}"),
                    "limitName": format!("Limit {i:04}"),
                    "primary": { "usedPercent": (i % 100), "windowDurationMins": 300, "resetsAt": 1000 },
                }),
            );
        }
        let all_w = codex_windows(&json!({ "rateLimitsByLimitId": big }));
        let capped = cap_usage_windows(all_w);
        assert_eq!(capped.windows.len(), 32);
        assert_eq!(capped.omitted, 502 - 32);
        assert_eq!(capped.highest_pct, Some(99.0));
        assert_eq!(capped.omitted_max_pct, Some(93.0));
        assert_eq!(capped.windows[0].label, "5-hour");
        assert_eq!(capped.windows[1].label, "Weekly");
        assert_eq!(
            capped.windows[2].pct, 99.0,
            "R14-07 highest-utilization secondary window MUST be retained first"
        );
    }

    #[test]
    fn codex_last_good_tokens_persists_calculation_day_and_clears_yesterday_today_across_midnight()
    {
        let dir = unique_test_dir("au-codex-midnight");
        let day1 = "2026-12-11";
        let day1_midnight = 1_796_976_000i64;
        let day2 = "2026-12-12";
        let day2_midnight = day1_midnight + 86_400;

        // Run 1 starts on Day 1 (23:59:59) and writes codex-tokens-last.json with Day 1's calculation day.
        let run1_val = json!({
            "today": 24_500_000,
            "last_7_days": 120_000_000,
            "lifetime": 900_000_000,
            "collection_day": day1,
            "day": day1_midnight,
            "collected_at": day2_midnight - 1,
        });
        let acct = AccountIdentity::email("alice@example.com");
        let saved =
            last_good_codex_tokens_in(Some(&dir), run1_val, acct.as_ref(), day1, day1_midnight);
        assert_eq!(saved["collection_day"], day1);
        assert_eq!(saved["day"], day1_midnight);

        // Simulate fetched_at stamped AFTER midnight (Day 2 00:00:02) in the persisted cache file!
        let cache_file = dir.join("codex-tokens-last.json");
        let mut persisted: Value = serde_json::from_slice(&fs::read(&cache_file).unwrap()).unwrap();
        persisted["fetched_at"] = json!(day2_midnight + 2);
        assert_eq!(persisted["collection_day"], day1);
        assert_eq!(persisted["day"], day1_midnight);
        fs::write(&cache_file, persisted.to_string()).unwrap();

        // Run 2 on Day 2 fails -> MUST NOT restore Day 1's 24.5M as Day 2's today total,
        // MUST preserve Day 1 calculation day metadata, and MUST keep last_7_days & lifetime!
        let day2_fail = last_good_codex_tokens_in(
            Some(&dir),
            json!({ "error": "Could not load Codex token totals", "error_code": "rpc_error" }),
            acct.as_ref(),
            day2,
            day2_midnight,
        );
        let stale2 = &day2_fail["stale"];
        assert!(
            stale2["today"].is_null(),
            "yesterday's 24.5M must NEVER be restored on Day 2: {stale2}"
        );
        assert_eq!(stale2["last_7_days"], 120_000_000);
        assert_eq!(stale2["lifetime"], 900_000_000);
        assert_eq!(stale2["collection_day"], day1);
        assert_eq!(stale2["day"], day1_midnight);
        assert_eq!(stale2["fetched_at"], day2_midnight + 2);

        // Same-day failure on Day 1 DOES retain today = 24.5M!
        let day1_fail = last_good_codex_tokens_in(
            Some(&dir),
            json!({ "error": "Could not load Codex token totals", "error_code": "rpc_error" }),
            acct.as_ref(),
            day1,
            day1_midnight,
        );
        assert_eq!(day1_fail["stale"]["today"], 24_500_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_token_window_handles_sparse_unordered_duplicate_future_and_dst_dates() {
        let buckets = vec![
            json!({ "startDate": "2026-10-28", "tokens": 999_999 }),
            json!({ "startDate": "2026-11-05", "tokens": 888_888 }),
            json!({ "startDate": "2026-11-04", "tokens": 100 }),
            json!({ "startDate": "2026-11-04T00:00:00Z", "tokens": 150 }),
            json!({ "startDate": "2026-10-29", "tokens": 50 }),
            json!({ "startDate": "2026-11-01", "tokens": 200 }),
            json!({ "startDate": "not-a-date", "tokens": 777 }),
        ];
        let (today_tok, last7) = codex_token_window(&buckets, "2026-11-04");
        assert_eq!(today_tok, 150);
        assert_eq!(last7, 150 + 50 + 200);
    }

    #[test]
    fn watchdog_classifier_redacts_holder_and_reclassifies_cached_events() {
        assert_eq!(
            classify_watchdog_message("relay status=errored (miss 2 of 3)"),
            ("miss", "relay status=errored (miss 2 of 3)".into())
        );
        assert_eq!(
            classify_watchdog_message("restarting background service"),
            ("restart", "restarting background service".into())
        );
        // Canary inside "phone link held by <CANARY> on this computer" MUST be collapsed!
        let (hkind, hmsg) = classify_watchdog_message(
            "phone link held by CANARY_HOLDER_TOKEN_42 on this computer; not restarting",
        );
        assert_eq!(hkind, "held");
        assert_eq!(
            hmsg,
            "phone link held by another Codex app on this computer; not restarting"
        );
        assert!(!hmsg.contains("CANARY_HOLDER_TOKEN_42"));

        // Recognized holder preserved
        let (_, ok_msg) = classify_watchdog_message(
            "phone link held by Codex Desktop on this computer; not restarting",
        );
        assert_eq!(
            ok_msg,
            "phone link held by Codex Desktop on this computer; not restarting"
        );

        let (kind, msg) = classify_watchdog_message(
            "FATAL Bearer CANARY_TOK user@corp.internal https://bucket.s3/obj?X-Amz-Signature=SECRET",
        );
        assert_eq!(kind, "diagnostic");
        assert!(!msg.contains("CANARY_TOK"));
        assert!(!msg.contains("user@corp.internal"));
        assert!(!msg.contains("SECRET"));

        // Cached recent entries are re-classified on read so injected/legacy entries never leak
        let poisoned = json!({
            "recent": [
                { "at": 1000, "kind": "held", "msg": "phone link held by CANARY_CACHED_1 on this computer; not restarting" },
                { "at": 1001, "kind": "diagnostic", "msg": "Bearer CANARY_CACHED_2" }
            ]
        });
        let (cleaned, dirty) = sanitize_cached_recent(&poisoned);
        assert!(dirty);
        let serialized = json!(cleaned.into_iter().collect::<Vec<_>>()).to_string();
        assert!(!serialized.contains("CANARY_CACHED_1"), "{serialized}");
        assert!(!serialized.contains("CANARY_CACHED_2"), "{serialized}");
    }

    #[test]
    fn codex_windows_maps_multi_limit_labels() {
        let rl = json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "primary": { "usedPercent": 12.0, "windowDurationMins": 300, "resetsAt": 1000 },
                    "secondary": { "usedPercent": 25.0, "windowDurationMins": 10080, "resetsAt": 2000 }
                },
                "spark": {
                    "limitId": "spark",
                    "limitName": "Spark",
                    "primary": { "usedPercent": 5.0, "windowDurationMins": 1440, "resetsAt": 3000 }
                }
            }
        });
        let w = codex_windows(&rl);
        assert_eq!(w.len(), 3);
        assert!(w.iter().any(|x| x.label == "5-hour" && x.pct == 12.0));
        assert!(w.iter().any(|x| x.label == "Weekly" && x.pct == 25.0));
        assert!(w.iter().any(|x| x.label == "1-day · Spark" && x.pct == 5.0));
    }
}
