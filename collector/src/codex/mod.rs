//! Codex account, quota windows and calendar 7-day totals.

mod rpc;

use crate::cache::{
    cache_dir, with_last_good, with_last_good_in, AccountIdentity, MAX_ACCOUNT_IDENTITY_CHARS,
};
use crate::part::{
    attach_capped_window_meta, cap_usage_windows, ObservationState, Part, UsageWindow,
};
use crate::system::{
    calendar_last_n_days, format_ymd, home, is_offline, parse_ymd, sanitize_text, trace, TIMEOUT,
};
use crate::text::{is_forbidden_char, sanitize_error};
use rpc::{Rpc, RpcError};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::time::Instant;

/// Results flow to `main()` as `(Part, Value)` as soon as each one is known.
pub type Tx = mpsc::Sender<(Part, Value)>;

const ACCOUNT_READ: u64 = 1;
const LIMITS_READ: u64 = 2;
const USAGE_READ: u64 = 3;
/// R13-07 / Neon R13-05: Unique post-RPC verification IDs (`5 + LIMITS_READ = 7`, `5 + USAGE_READ = 8`)
/// so a delayed timed-out post-check response can NEVER collide with a subsequent post-check.
const POST_ACCOUNT_READ_BASE: u64 = 5;

/// Strict allowlist for Codex `rateLimitReachedType` values (R13-05).
fn allowlisted_limit_reached(v: &Value) -> Value {
    let Some(raw) = v.as_str() else {
        return Value::Null;
    };
    // Compare the entire enum, including workspace reasons longer than 32 chars.
    let clean = raw.trim().to_ascii_lowercase();
    match clean.as_str() {
        "rate_limit_reached"
        | "workspace_owner_credits_depleted"
        | "workspace_member_credits_depleted"
        | "workspace_owner_usage_limit_reached"
        | "workspace_member_usage_limit_reached" => json!(clean),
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

// Use the same pool for quota metadata and windows. Older servers include
// the main pool only in rateLimits, with auxiliary pools in the map.
fn main_pool(rl: &Value) -> &Value {
    rl["rateLimitsByLimitId"]
        .get("codex")
        .filter(|pool| pool.is_object())
        .unwrap_or(&rl["rateLimits"])
}

fn codex_quota(rl: &Value) -> Value {
    let main = main_pool(rl);
    let credits = &main["credits"];
    let capped = cap_usage_windows(codex_windows(rl));
    let mut out = json!({
        "windows": capped.windows,
        "credits": if credits["unlimited"].as_bool() == Some(true) { json!("unlimited") }
                   else if credits["hasCredits"].as_bool() == Some(true) { sanitize_credits_balance(&credits["balance"]) }
                   else { Value::Null },
        "reset_credits": rl["rateLimitResetCredits"]["availableCount"].as_u64(),
        "limit_reached": allowlisted_limit_reached(&main["rateLimitReachedType"]),
        "ordinary_usage_allowed": rl["ordinaryUsageAllowed"].as_bool(),
        "spend_control_reached": main["spendControlReached"].as_bool(),
    });
    attach_capped_window_meta(&mut out, &capped);
    out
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

fn window_label(mins: i64) -> String {
    match mins {
        300 => "5-hour".into(),
        10_080 => "Weekly".into(),
        m if m > 0 && m % 1440 == 0 => format!("{}-day", m / 1440),
        m if m > 0 && m % 60 == 0 => format!("{}-hour", m / 60),
        m if m > 0 => format!("{m}-minute"),
        _ => "Usage".into(),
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
            } else if let Some(root) = rl.get("rateLimits").filter(|r| r.is_object()) {
                // Some servers only list additional model pools in the map.
                let id = root["limitId"].as_str().unwrap_or("codex");
                if !m.contains_key(id) && !m.values().any(|r| r == root || r["limitId"] == id) {
                    ordered.push(root);
                }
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
    // Unlimited spend caps also report a percentage. That placeholder is
    // not a usage window and must never trigger a warning.
    let spend = &main_pool(rl)["individualLimit"];
    if spend["limit"]
        .as_str()
        .is_some_and(|s| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0))
    {
        if let Some(remaining) = spend["remainingPercent"].as_u64().filter(|r| *r <= 100) {
            out.push(UsageWindow {
                label: "Spending limit".into(),
                pct: (100 - remaining) as f64,
                resets_at: spend["resetsAt"].as_i64(),
            });
        }
    }
    out
}

#[derive(Debug, Default, PartialEq)]
struct TokenWindow {
    today: Option<u64>,
    last_7_days: Option<u64>,
    reported_days: usize,
}

/// A missing daily bucket means the provider has not reported a value.
/// Only an explicit zero is evidence of zero usage.
/// Duplicate-bucket policy: deduplicate by normalized `"YYYY-MM-DD"`, keeping the maximum token
/// count per day so duplicate records never double-count.
fn codex_token_window(buckets: &[Value], today_date: &str) -> TokenWindow {
    let window_dates: HashSet<String> = calendar_last_n_days(today_date, 7).into_iter().collect();
    if window_dates.is_empty() {
        return TokenWindow::default();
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
    TokenWindow {
        today: by_day.get(today_date).copied(),
        last_7_days: by_day.values().copied().reduce(u64::saturating_add),
        reported_days: by_day.len(),
    }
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

/// Current Codex returns the workspace on the response, older versions on the account.
/// Reject contradictory identifiers even when the email looks usable.
fn codex_workspace(response: &Value) -> Result<Option<String>, ()> {
    let legacy = parse_account_ident_field(&response["account"]["accountId"])?;
    let routing = &response["workspaceRouting"];
    if routing.is_null() {
        return Ok(legacy);
    }
    let workspace = parse_account_ident_field(&routing["chatgptAccountId"])?.ok_or(())?;
    if legacy.as_ref().is_some_and(|id| id != &workspace) {
        return Err(());
    }
    Ok(Some(workspace))
}

/// A user can belong to several workspaces, and a workspace can have many users.
/// Keep the raw routing fields out of the snapshot and cache.
fn codex_identity_id(response: &Value, email: Option<&str>) -> Result<Option<String>, ()> {
    let workspace = codex_workspace(response)?;
    let user = parse_account_ident_field(&response["userId"])?;
    if response["workspaceRouting"].is_null() && user.is_none() {
        return Ok(workspace);
    }
    let principal = user.as_deref().or(email).ok_or(())?;
    let fields = (workspace, user.is_some(), principal);
    AccountIdentity::fingerprint("codex", &fields).map(Some)
}

/// Single validated parser for Codex `account/read` responses (R6-04, R7-03), driving BOTH
/// wire emission and account identity gating so the two can never diverge:
/// - Missing `"account"` key or non-object/non-null type -> `Unavailable`.
/// - `"account": null` -> verified `SignedOut`.
/// - `"account": { ... }` -> requires a recognized auth `type` (`chatgpt`/`oauth` with non-empty
///   email, user or account ID, or a recognized non-subscription login). Missing fields become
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
            let Ok(id_str) = codex_identity_id(a, email_str.as_deref()) else {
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
                Some("amazonBedrock" | "gcp") => true,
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
                        Some(Ok(rl)) => codex_quota(&rl),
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
                        Some(Ok(u))
                            if (!u["dailyUsageBuckets"].is_null()
                                && !u["dailyUsageBuckets"].is_array())
                                || (u["dailyUsageBuckets"].is_null()
                                    && !u["summary"]["lifetimeTokens"].is_u64()) =>
                        {
                            json!({"error": "Unreadable Codex usage response", "error_code": "invalid_response"})
                        }
                        Some(Ok(u)) => {
                            let buckets = u["dailyUsageBuckets"]
                                .as_array()
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let window = codex_token_window(buckets, date);
                            let lifetime = u["summary"]["lifetimeTokens"]
                                .as_u64()
                                .map(|n| json!(n))
                                .unwrap_or(Value::Null);
                            json!({
                                "today": window.today,
                                "last_7_days": window.last_7_days,
                                "reported_days": window.reported_days,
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

/// Codex account, limits, and token totals under one absolute deadline.
///
/// Security invariant (R12-06): Establish authoritative `pre_state` via `account/read` BEFORE
/// issuing account-scoped `rateLimits`/`usage` RPCs, and re-verify `post_state` via `account/read`
/// AFTER each account-scoped RPC completes; any mid-collection identity change discards the
/// mismatched payload cleanly without emitting or caching cross-account data.
pub fn codex_api(date: &str, midnight: i64, collected_at: i64, tx: &Tx) {
    let deadline = Instant::now() + TIMEOUT;
    let mut rpc = if is_offline() {
        None
    } else {
        Rpc::private(deadline).ok()
    };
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
    };
    let Some(r) = rpc.as_mut() else {
        return fail_all();
    };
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
    let workspace = pre_acct_res
        .as_ref()
        .ok()
        .and_then(|a| codex_workspace(a).ok().flatten());
    codex_emit(
        tx,
        ACCOUNT_READ,
        Some(pre_acct_res),
        date,
        midnight,
        collected_at,
        &pre_state,
    );

    // External credentials have no ChatGPT subscription data.
    if matches!(pre_state, AccountState::SignedIn(None)) {
        let _ = tx.send((Part::CodexUsage, json!({"windows":[]})));
        let _ = tx.send((Part::CodexTokens, Value::Null));
        return;
    }
    // Signed-out or unavailable accounts do not need account-scoped RPCs.
    if !matches!(pre_state, AccountState::SignedIn(_)) {
        for (id, ..) in slow {
            codex_emit(tx, id, None, date, midnight, collected_at, &pre_state);
        }
        return;
    }

    // Pipeline independent requests over one CLI process. A result is not
    // publishable until its own later account read has confirmed the identity.
    let mut waiting = HashMap::new();
    for (id, method, params) in slow {
        let request = json!({"id":id, "method":method, "params":params});
        match r.send(&request, deadline) {
            Ok(()) => {
                waiting.insert(id, None);
            }
            Err(err) => codex_emit(
                tx,
                id,
                Some(Err(err)),
                date,
                midnight,
                collected_at,
                &pre_state,
            ),
        }
    }
    let mut transport_failure = RpcError::Unavailable;
    while !waiting.is_empty() {
        let (id, reply) = match r.response(deadline) {
            Ok(response) => response,
            Err(err) => {
                transport_failure = err;
                break;
            }
        };
        if let Some(slot) = waiting.get_mut(&id) {
            if slot.is_some() {
                continue;
            }
            *slot = Some(reply);
            let verify = json!({"id":POST_ACCOUNT_READ_BASE+id, "method":"account/read", "params":account_params()});
            if let Err(err) = r.send(&verify, deadline) {
                transport_failure = err;
                break;
            }
        } else if let Some(original) = id.checked_sub(POST_ACCOUNT_READ_BASE) {
            // Ignore duplicate, unsolicited and premature verification replies.
            if let Some(result) = waiting.get_mut(&original).and_then(Option::take) {
                waiting.remove(&original);
                if original == LIMITS_READ {
                    if let (Some(expected), Ok(limits)) = (&workspace, &result) {
                        let reported = parse_account_ident_field(&limits["accountId"]);
                        match reported {
                            Ok(None) => {}
                            Ok(Some(id)) if id == *expected => {}
                            Ok(Some(_)) => {
                                let _ = tx.send((Part::CodexUsage, codex_account_changed()));
                                continue;
                            }
                            Err(()) => {
                                let _ = tx.send((
                                    Part::CodexUsage,
                                    codex_account_verification_unavailable(),
                                ));
                                continue;
                            }
                        }
                    }
                }
                emit_verified_account_part(
                    tx,
                    original,
                    result,
                    &pre_state,
                    &account_identity(Some(&reply)),
                    date,
                    midnight,
                    collected_at,
                );
            }
        }
    }
    for (id, response) in waiting {
        // Only unanswered requests may fall back to the verified account's
        // saved reading. Discard replies missing their identity check.
        if response.is_none() {
            codex_emit(
                tx,
                id,
                Some(Err(transport_failure)),
                date,
                midnight,
                collected_at,
                &pre_state,
            );
            continue;
        }
        let part = if id == LIMITS_READ {
            Part::CodexUsage
        } else {
            Part::CodexTokens
        };
        let _ = tx.send((part, codex_account_verification_unavailable()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_server_limits_and_reset_credits_are_separate() {
        for reason in [
            "rate_limit_reached",
            "workspace_owner_credits_depleted",
            "workspace_member_credits_depleted",
            "workspace_owner_usage_limit_reached",
            "workspace_member_usage_limit_reached",
        ] {
            assert_eq!(allowlisted_limit_reached(&json!(reason)), reason);
            assert_eq!(
                allowlisted_limit_reached(&json!(format!("{reason} extra"))),
                Value::Null
            );
        }
        let limits = json!({
            "ordinaryUsageAllowed": false,
            "rateLimitResetCredits": {"availableCount": 3, "credits": [{"id":"private"}]},
            "rateLimits": {"credits": {"unlimited": true}},
            "rateLimitsByLimitId": {"codex": {
                "credits": {"hasCredits": true, "balance":"42"},
                "rateLimitReachedType": "workspace_member_usage_limit_reached",
                "individualLimit": {"limit":"20.00", "remainingPercent": 25, "resetsAt": 128},
                "spendControlReached": true
            }}
        });
        let q = codex_quota(&limits);
        assert_eq!(q["credits"], "42");
        assert_eq!(q["reset_credits"], 3);
        assert_eq!(q["ordinary_usage_allowed"], false);
        assert_eq!(q["spend_control_reached"], true);
        assert_eq!(q["limit_reached"], "workspace_member_usage_limit_reached");
        assert_eq!(
            q["windows"],
            json!([{"label":"Spending limit","pct":75.0,"resets_at":128}])
        );
        assert!(!q.to_string().contains("private"));
        let legacy = codex_quota(&json!({
            "rateLimits": {"individualLimit":{"limit":"unlimited","remainingPercent":100}},
            "rateLimitResetCredits":{"availableCount":0}
        }));
        assert_eq!(legacy["windows"], json!([]));
        assert_eq!(legacy["reset_credits"], 0);
        assert!(legacy["ordinary_usage_allowed"].is_null());
        assert!(codex_quota(&json!({}))["reset_credits"].is_null());
    }
    use crate::cache::unique_test_dir;

    #[test]
    fn workspace_and_user_together_identify_a_codex_subscription() {
        let account = |user: &str, workspace: &str| {
            json!({
                "account":{"type":"chatgpt","email":"same@example.com","planType":"promax"},
                "workspaceRouting":{"chatgptAccountId":workspace}, "userId":user,
            })
        };
        let a = account("user_a", "ws_a");
        let (state, wire) = parse_codex_account_result(Some(&Ok(a.clone())));
        assert_eq!(wire["plan"], "promax");
        assert!(wire["account_id"].as_str().unwrap().starts_with("codex-"));
        assert!(!wire.to_string().contains("user_a"));
        assert_ne!(
            state,
            account_identity(Some(&Ok(account("user_a", "ws_b"))))
        );
        assert_ne!(
            state,
            account_identity(Some(&Ok(account("user_b", "ws_a"))))
        );
        let mut bad = a;
        bad["account"]["accountId"] = json!("ws_b");
        assert_eq!(account_identity(Some(&Ok(bad))), AccountState::Unavailable);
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
        let window = codex_token_window(&buckets, "2026-11-04");
        assert_eq!(window.today, Some(150));
        assert_eq!(window.last_7_days, Some(150 + 50 + 200));
        assert_eq!(window.reported_days, 3);
    }

    #[test]
    fn absent_days_are_distinct_from_reported_zero() {
        let day = "2026-11-04";
        let mut buckets = vec![json!({"startDate": "2026-11-03","tokens": 20})];
        assert_eq!(codex_token_window(&[], day), TokenWindow::default());
        assert_eq!(
            codex_token_window(&buckets, day),
            TokenWindow {
                today: None,
                last_7_days: Some(20),
                reported_days: 1,
            }
        );
        buckets.push(json!({"startDate":day,"tokens":0}));
        assert_eq!(
            codex_token_window(&buckets, day),
            TokenWindow {
                today: Some(0),
                last_7_days: Some(20),
                reported_days: 2,
            }
        );
    }

    #[test]
    fn codex_keeps_main_quota_when_only_additional_pools_are_indexed() {
        let limits = json!({
            "rateLimits":{"primary":{"usedPercent":83,"windowDurationMins":10080}},
            "rateLimitsByLimitId":{"other":{"limitId":"other","primary":{"usedPercent":19}}}
        });
        let windows = codex_windows(&limits);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label, "Weekly");
        assert_eq!(windows[1].label, "Usage · other");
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
