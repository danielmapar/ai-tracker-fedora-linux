//! Typed streaming snapshot parts, shared quota `UsageWindow`, and account/day-safe placeholders.

use crate::codex::codex_unreachable;
use crate::gemini::gemini_unreachable;
use serde::Serialize;
use serde_json::{json, Value};

/// Typed observation contract separating verified state, pending probes, unverified/unknown
/// observations, unreadable/unavailable probes, and disabled/off features (R3-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ObservationState {
    Verified,
    Ok,
    Pending,
    Unknown,
    Unverified,
    Unavailable,
    Off,
}

impl ObservationState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ObservationState::Verified => "verified",
            ObservationState::Ok => "ok",
            ObservationState::Pending => "pending",
            ObservationState::Unknown => "unknown",
            ObservationState::Unverified => "unverified",
            ObservationState::Unavailable => "unavailable",
            ObservationState::Off => "off",
        }
    }
}

/// Maximum quota windows emitted per provider regardless of frame byte budget (R13-10).
pub const MAX_WINDOWS_PER_PROVIDER: usize = 32;

/// Normalized quota usage window shared across Claude, Codex, and Gemini.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UsageWindow {
    pub label: String,
    pub pct: f64,
    pub resets_at: Option<i64>,
}

/// Canonical lowercase key for genuine primary base quota windows (`R14-07`, `R16-07`,
/// `Neon R16-03`): trims whitespace and folds ASCII case so `"Weekly"`, `" Weekly"`, `"Weekly "`,
/// and `"weekly"` share ONE reserved primary slot! Never matches sub-model windows like `"Weekly · Opus"`.
pub fn primary_base_window_key(label: &str) -> Option<&'static str> {
    let t = label.trim();
    if t.eq_ignore_ascii_case("5-hour") {
        Some("5-hour")
    } else if t.eq_ignore_ascii_case("weekly") {
        Some("weekly")
    } else if t.eq_ignore_ascii_case("monthly") {
        Some("monthly")
    } else if t.eq_ignore_ascii_case("session") {
        Some("session")
    } else if t.eq_ignore_ascii_case("daily") {
        Some("daily")
    } else {
        None
    }
}

/// Result of deterministic utilization-aware window capping (`R13-10`, `R14-07`, `R15-07`, `R16-08`).
pub struct CappedWindows {
    pub windows: Vec<UsageWindow>,
    pub omitted: u32,
    pub highest_pct: Option<f64>,
    pub omitted_max_pct: Option<f64>,
}

/// Attach `omitted_windows`, `highest_pct`, and `omitted_max_pct` metadata onto a provider usage JSON
/// object whenever any windows were dropped (`R16-08`).
pub fn attach_capped_window_meta(out: &mut Value, capped: &CappedWindows) {
    if capped.omitted > 0 {
        out["omitted_windows"] = json!(capped.omitted);
        if let Some(hp) = capped.highest_pct {
            out["highest_pct"] = json!(hp);
        }
        if let Some(om) = capped.omitted_max_pct {
            out["omitted_max_pct"] = json!(om);
        }
    }
}

/// Select up to `max` window indices deterministically (`R13-10`, `R14-07`, `R15-07`, `R16-07`,
/// `Neon R16-03`):
/// 1. Reserves AT MOST ONE entry per canonical trimmed/lowercased base primary label (`"5-hour"`,
///    `"weekly"`, `"monthly"`, `"session"`, `"daily"` — max 5 reserved primary slots!), choosing the
///    single highest-`pct` entry per canonical key (tie-breaking by lowest original index ascending).
///    If `max < primary_idxs.len()` (e.g. emergency 4-window byte-budget stage), keeps the top-`max`
///    highest-`pct` primary entries before restoring original index order.
/// 2. Places ALL remaining entries (including whitespace/case duplicate primary labels and secondary
///    windows) into the secondary pool, sorted by `pct` descending (tie-breaking by original index
///    ascending), and fills remaining slots up to `max`.
///
/// Guarantees 32 duplicate `"5-hour"` or `"Weekly"` / `" Weekly"` / `"Weekly "` entries at 2% can
/// NEVER evict a saturated 100% secondary window!
pub fn select_capped_window_indices(items: &[(&str, f64)], max: usize) -> Vec<usize> {
    if items.len() <= max {
        return (0..items.len()).collect();
    }
    let mut best_primary: std::collections::HashMap<&'static str, usize> =
        std::collections::HashMap::with_capacity(5);
    for (idx, &(label, pct)) in items.iter().enumerate() {
        if let Some(canon_key) = primary_base_window_key(label) {
            let p = if pct.is_finite() {
                pct
            } else {
                f64::NEG_INFINITY
            };
            best_primary
                .entry(canon_key)
                .and_modify(|prev_idx| {
                    let prev_p = if items[*prev_idx].1.is_finite() {
                        items[*prev_idx].1
                    } else {
                        f64::NEG_INFINITY
                    };
                    if p > prev_p {
                        *prev_idx = idx;
                    }
                })
                .or_insert(idx);
        }
    }
    let mut primary_idxs: Vec<usize> = best_primary.into_values().collect();
    if primary_idxs.len() > max {
        primary_idxs.sort_by(|&a, &b| {
            let pa = if items[a].1.is_finite() {
                items[a].1
            } else {
                f64::NEG_INFINITY
            };
            let pb = if items[b].1.is_finite() {
                items[b].1
            } else {
                f64::NEG_INFINITY
            };
            pb.total_cmp(&pa).then_with(|| a.cmp(&b))
        });
        primary_idxs.truncate(max);
    }
    primary_idxs.sort_unstable();

    let mut secondary_idxs: Vec<usize> = (0..items.len())
        .filter(|idx| !primary_idxs.contains(idx))
        .collect();
    let rem = max.saturating_sub(primary_idxs.len());
    secondary_idxs.sort_by(|&a, &b| {
        let pa = if items[a].1.is_finite() {
            items[a].1
        } else {
            f64::NEG_INFINITY
        };
        let pb = if items[b].1.is_finite() {
            items[b].1
        } else {
            f64::NEG_INFINITY
        };
        pb.total_cmp(&pa).then_with(|| a.cmp(&b))
    });
    secondary_idxs.truncate(rem);
    primary_idxs.extend(secondary_idxs);
    primary_idxs
}

/// Deterministically cap a provider's quota windows to `MAX_WINDOWS_PER_PROVIDER` (`R13-10`,
/// `R14-07`, `R15-07`, `R16-07`, `R16-08`):
/// 1. Computes `highest_pct` from the FULL list BEFORE truncation.
/// 2. Reserves at most 1 highest-`pct` entry per canonical primary base label (max 5 slots).
/// 3. Fills remaining slots ordered by highest utilization (`pct` descending, tie-breaking by
///    original index ascending) and computes `omitted_max_pct` over all dropped windows!
pub fn cap_usage_windows(windows: Vec<UsageWindow>) -> CappedWindows {
    let highest_pct = windows
        .iter()
        .filter(|w| w.pct.is_finite())
        .map(|w| w.pct)
        .reduce(f64::max);
    if windows.len() <= MAX_WINDOWS_PER_PROVIDER {
        return CappedWindows {
            windows,
            omitted: 0,
            highest_pct,
            omitted_max_pct: None,
        };
    }
    let omitted = (windows.len() - MAX_WINDOWS_PER_PROVIDER).min(u32::MAX as usize) as u32;
    let pairs: Vec<(&str, f64)> = windows.iter().map(|w| (w.label.as_str(), w.pct)).collect();
    let keep_idxs = select_capped_window_indices(&pairs, MAX_WINDOWS_PER_PROVIDER);

    let mut slots: Vec<Option<UsageWindow>> = windows.into_iter().map(Some).collect();
    let mut kept = Vec::with_capacity(MAX_WINDOWS_PER_PROVIDER);
    for idx in keep_idxs {
        if let Some(w) = slots[idx].take() {
            kept.push(w);
        }
    }
    let omitted_max_pct = slots
        .into_iter()
        .flatten()
        .filter(|w| w.pct.is_finite())
        .map(|w| w.pct)
        .reduce(f64::max);
    CappedWindows {
        windows: kept,
        omitted,
        highest_pct,
        omitted_max_pct,
    }
}

/// Every independently streamable part of the collector snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    ClaudeAccount,
    ClaudeServer,
    ClaudeSessions,
    ClaudeTokens,
    ClaudeDrops,
    ClaudeUsage,
    CodexAccount,
    CodexService,
    CodexRelay,
    CodexWatchdog,
    CodexEvents,
    CodexSsh,
    CodexUsage,
    CodexTokens,
    GeminiAccount,
    GeminiDaemon,
    GeminiSessions,
    GeminiTokens,
    GeminiDrops,
    GeminiUsage,
    RexPassive,
    RexLive,
}

impl Part {
    /// Wire key emitted in `"pending": [...]`.
    pub const fn key(self) -> &'static str {
        match self {
            Part::ClaudeAccount => "claude.account",
            Part::ClaudeServer => "claude.server",
            Part::ClaudeSessions => "claude.sessions",
            Part::ClaudeTokens => "claude.tokens",
            Part::ClaudeDrops => "claude.drops",
            Part::ClaudeUsage => "claude.usage",
            Part::CodexAccount => "codex.account",
            Part::CodexService => "codex.service",
            Part::CodexRelay => "codex.relay",
            Part::CodexWatchdog => "codex.watchdog",
            Part::CodexEvents => "codex.events",
            Part::CodexSsh => "codex.ssh",
            Part::CodexUsage => "codex.usage",
            Part::CodexTokens => "codex.tokens",
            Part::GeminiAccount => "gemini.account",
            Part::GeminiDaemon => "gemini.daemon",
            Part::GeminiSessions => "gemini.sessions",
            Part::GeminiTokens => "gemini.tokens",
            Part::GeminiDrops => "gemini.drops",
            Part::GeminiUsage => "gemini.usage",
            Part::RexPassive => "rex.passive",
            Part::RexLive => "rex.live",
        }
    }

    /// Soft parts are local checks/sockets/journals expected to complete within `SOFT_WAIT` (40 ms).
    pub const fn is_soft(self) -> bool {
        !matches!(
            self,
            Part::ClaudeUsage
                | Part::CodexUsage
                | Part::CodexTokens
                | Part::GeminiUsage
                | Part::RexLive
        )
    }

    /// Provider key if this part holds account-scoped cloud data that must never cross account boundaries.
    pub const fn account_scope(self) -> Option<&'static str> {
        match self {
            Part::ClaudeUsage => Some("claude"),
            Part::CodexUsage | Part::CodexTokens => Some("codex"),
            Part::GeminiUsage => Some("gemini"),
            _ => None,
        }
    }

    /// Corresponding account part for an account-scoped part.
    pub const fn account_part(self) -> Option<Part> {
        match self {
            Part::ClaudeUsage => Some(Part::ClaudeAccount),
            Part::CodexUsage | Part::CodexTokens => Some(Part::CodexAccount),
            Part::GeminiUsage => Some(Part::GeminiAccount),
            _ => None,
        }
    }

    /// JSON path inside the top-level snapshot object.
    pub const fn path(self) -> &'static [&'static str] {
        match self {
            Part::ClaudeAccount => &["claude", "account"],
            Part::ClaudeServer => &["claude", "workers", "server"],
            Part::ClaudeSessions => &["claude", "workers", "sessions"],
            Part::ClaudeTokens => &["claude", "tokens"],
            Part::ClaudeDrops => &["claude", "workers", "server", "drops_today"],
            Part::ClaudeUsage => &["claude", "usage"],
            Part::CodexAccount => &["codex", "account"],
            Part::CodexService => &["codex", "workers"],
            Part::CodexRelay => &["codex", "workers", "service", "relay"],
            Part::CodexWatchdog => &["codex", "workers", "watchdog"],
            Part::CodexEvents => &["codex", "workers", "watchdog", "events_today"],
            Part::CodexSsh => &["codex", "workers", "ssh"],
            Part::CodexUsage => &["codex", "usage"],
            Part::CodexTokens => &["codex", "tokens"],
            Part::GeminiAccount => &["gemini", "account"],
            Part::GeminiDaemon => &["gemini", "workers", "daemon"],
            Part::GeminiSessions => &["gemini", "workers", "sessions"],
            Part::GeminiTokens => &["gemini", "tokens"],
            Part::GeminiDrops => &["gemini", "workers", "daemon", "drops_today"],
            Part::GeminiUsage => &["gemini", "usage"],
            Part::RexPassive | Part::RexLive => &["rex"],
        }
    }

    /// Fallback value if a producer thread exited without delivering this part.
    pub fn default_value(self) -> Value {
        match self {
            Part::ClaudeAccount | Part::CodexAccount | Part::GeminiAccount => {
                json!({ "logged_in": false, "observation": ObservationState::Unavailable, "error": "Account status unavailable" })
            }
            Part::CodexUsage | Part::CodexTokens => codex_unreachable(),
            Part::CodexRelay => {
                json!({ "status": "unknown", "observation": ObservationState::Unavailable })
            }
            Part::GeminiUsage => gemini_unreachable(),
            Part::RexPassive => {
                json!({ "installed": null, "state": "unreadable", "observation": ObservationState::Unavailable })
            }
            Part::ClaudeSessions => {
                json!({ "total": 0, "connected": 0, "not_connected": [], "observation": ObservationState::Unavailable })
            }
            Part::GeminiSessions => {
                json!({ "total": 0, "connected": 0, "observation": ObservationState::Unavailable })
            }
            Part::CodexService => {
                json!({ "running": null, "service_state": "unavailable", "since": null, "stray_servers": 0, "observation": ObservationState::Unavailable })
            }
            _ => Value::Null,
        }
    }

    /// Apply a completed part into `out`, preserving sibling subfields on partial worker objects.
    pub fn apply(self, out: &mut Value, val: Value) {
        match self {
            Part::ClaudeServer => merge_object_preserving(
                &mut out["claude"]["workers"]["server"],
                val,
                &["drops_today", "drops_count_today", "longest_drop_sec_today"],
            ),
            Part::ClaudeDrops => apply_drops_bundle(&mut out["claude"]["workers"]["server"], val),
            Part::CodexService => {
                if let Some(obj) = val.as_object() {
                    if let Some(svc) = out["codex"]["workers"]["service"].as_object_mut() {
                        if let Some(r) = obj.get("running") {
                            svc.insert("running".into(), r.clone());
                            let state_label = match r.as_bool() {
                                Some(true) => "running",
                                Some(false) => "stopped",
                                None => "unavailable",
                            };
                            svc.insert("service_state".into(), json!(state_label));
                        }
                        if let Some(s) = obj.get("since") {
                            svc.insert("since".into(), s.clone());
                        }
                        if let Some(obs) = obj.get("observation") {
                            svc.insert("observation".into(), obs.clone());
                        }
                        // R3-04: Never let a failed daemon RPC misclassify a running or unknown service as stopped!
                        if svc.get("running").and_then(Value::as_bool) != Some(false)
                            && svc
                                .get("relay")
                                .and_then(|r| r.get("status"))
                                .and_then(Value::as_str)
                                == Some("service not running")
                        {
                            svc.insert(
                                "relay".into(),
                                json!({ "status": "unknown", "observation": ObservationState::Unavailable }),
                            );
                        }
                    }
                    if let Some(strays) = obj.get("stray_servers") {
                        out["codex"]["workers"]["stray_servers"] = strays.clone();
                    }
                }
            }
            Part::CodexRelay => {
                let mut relay_val = val;
                let svc = &out["codex"]["workers"]["service"];
                let svc_running = svc["running"].as_bool();
                let svc_pending = svc["service_state"].as_str() == Some("pending");
                if !svc_pending
                    && svc_running != Some(false)
                    && relay_val.get("status").and_then(Value::as_str)
                        == Some("service not running")
                {
                    relay_val = json!({ "status": "unknown", "observation": ObservationState::Unavailable });
                }
                set_path(out, self.path(), relay_val);
            }
            Part::CodexWatchdog => merge_object_preserving(
                &mut out["codex"]["workers"]["watchdog"],
                val,
                &["events_today", "relay_held_by"],
            ),
            Part::GeminiDaemon => merge_object_preserving(
                &mut out["gemini"]["workers"]["daemon"],
                val,
                &["drops_today", "drops_count_today", "longest_drop_sec_today"],
            ),
            Part::GeminiDrops => apply_drops_bundle(&mut out["gemini"]["workers"]["daemon"], val),
            Part::GeminiUsage | Part::GeminiAccount => {
                set_path(out, self.path(), val);
                sync_gemini_plan(out);
            }
            _ => set_path(out, self.path(), val),
        }
    }

    /// Safe Frame 1 placeholder from `last-snapshot.json` while this part is still pending.
    ///
    /// Security & correctness invariants:
    /// - Account-scoped parts (`claude.usage`, `codex.usage`, `codex.tokens`, `gemini.usage`) are
    ///   reused ONLY when current account identity is ALREADY resolved (not pending) and strictly
    ///   matches `prev`'s verified account identity, and `prev` has no error.
    /// - `Part::CodexTokens` clears `"today"` to `null` across midnight rollover (R2-CODE-3).
    /// - Machine-local daily parts (`claude.tokens`, `gemini.tokens`, `*.drops`, `codex.events`)
    ///   are independent of account identity and reused ONLY when `prev` is from the same local day.
    /// - Accounts, live service/occupancy states, process discovery, and Rex NEVER reuse disk state.
    pub fn placeholder_from_prev(
        self,
        out: &Value,
        prev: &Value,
        pending: &[Part],
        midnight: i64,
    ) -> Option<Value> {
        if let Some(provider) = self.account_scope() {
            if let Some(acct_part) = self.account_part() {
                if pending.contains(&acct_part) {
                    return None;
                }
            }
            let cur_id = account_identity_key(&out[provider]["account"])?;
            let prev_id = account_identity_key(&prev[provider]["account"])?;
            if cur_id != prev_id {
                return None;
            }
            if let Some(meta_acct) = prev
                .get("_meta")
                .and_then(|m| m.get("accounts"))
                .and_then(|a| a.get(provider))
                .and_then(Value::as_str)
            {
                if !meta_acct.eq_ignore_ascii_case(&cur_id) {
                    return None;
                }
            }
            let val = get_path(prev, self.path())?;
            if !val.is_object() || val.get("error").is_some() {
                return None;
            }
            // R13-06 & R14-06: Require an explicit matching typed account tag (`account_id` or
            // `account_email`) on the saved placeholder payload itself, failing closed on any
            // present invalid/non-string/empty `account_id` BEFORE considering `account_email`!
            let val_id = crate::cache::AccountIdentity::from_tagged_payload(val);
            if val_id.map(|id| id.canonical_key()).as_deref() != Some(cur_id.as_str()) {
                return None;
            }
            let mut cloned = val.clone();
            if self == Part::CodexTokens {
                let val_same_day = cloned
                    .get("day")
                    .and_then(Value::as_i64)
                    .map_or_else(|| prev_is_same_day(prev, midnight), |d| d == midnight);
                if !val_same_day {
                    if let Some(obj) = cloned.as_object_mut() {
                        obj.insert("today".into(), Value::Null);
                    }
                }
            }
            return Some(cloned);
        }

        if matches!(self, Part::ClaudeDrops | Part::GeminiDrops) {
            if !prev_is_same_day(prev, midnight) {
                return None;
            }
            let parent = if self == Part::ClaudeDrops {
                &prev["claude"]["workers"]["server"]
            } else {
                &prev["gemini"]["workers"]["daemon"]
            };
            let drops = parent.get("drops_today")?;
            if drops.is_null() {
                return None;
            }
            return Some(json!({
                "drops_today": drops,
                "drops_count_today": parent.get("drops_count_today").cloned().unwrap_or(Value::Null),
                "longest_drop_sec_today": parent.get("longest_drop_sec_today").cloned().unwrap_or(Value::Null),
            }));
        }

        if matches!(
            self,
            Part::ClaudeTokens | Part::GeminiTokens | Part::CodexEvents
        ) {
            if !prev_is_same_day(prev, midnight) {
                return None;
            }
            let val = get_path(prev, self.path())?;
            if val.is_null() {
                return None;
            }
            return Some(val.clone());
        }

        None
    }
}

fn apply_drops_bundle(dst: &mut Value, val: Value) {
    if let Some(obj) = val.as_object() {
        if obj.contains_key("drops_today") {
            if let Some(d) = dst.as_object_mut() {
                d.insert("drops_today".into(), obj["drops_today"].clone());
                if let Some(c) = obj.get("drops_count_today").filter(|v| !v.is_null()) {
                    d.insert("drops_count_today".into(), c.clone());
                }
                if let Some(l) = obj.get("longest_drop_sec_today").filter(|v| !v.is_null()) {
                    d.insert("longest_drop_sec_today".into(), l.clone());
                }
            }
            return;
        }
    }
    if let Some(d) = dst.as_object_mut() {
        d.insert("drops_today".into(), val);
    }
}

/// Stable, normalized non-empty account identity key from a provider `account` object (R8-03, R9-05).
pub fn account_identity_key(acc: &Value) -> Option<String> {
    crate::cache::AccountIdentity::from_account_value(acc).map(|id| id.canonical_key())
}

fn prev_is_same_day(prev: &Value, midnight: i64) -> bool {
    if let Some(day) = prev
        .get("_meta")
        .and_then(|m| m.get("day"))
        .and_then(Value::as_i64)
    {
        return day == midnight;
    }
    prev.get("generated_at")
        .and_then(Value::as_i64)
        .is_some_and(|t| t >= midnight)
}

fn merge_object_preserving(dst: &mut Value, src: Value, keep: &[&str]) {
    let Some(src_obj) = src.as_object() else {
        *dst = src;
        return;
    };
    if !dst.is_object() {
        *dst = Value::Object(serde_json::Map::new());
    }
    if let Some(dst_obj) = dst.as_object_mut() {
        for (k, v) in src_obj {
            if keep.contains(&k.as_str()) && dst_obj.get(k).is_some_and(|cur| !cur.is_null()) {
                continue;
            }
            dst_obj.insert(k.clone(), v.clone());
        }
    }
}

/// Mirror verified Gemini plan from `gemini.usage` (live or same-account stale) onto `gemini.account.plan`.
pub fn sync_gemini_plan(out: &mut Value) {
    if out["gemini"]["account"]["logged_in"] != json!(true)
        || out["gemini"]["account"]["auth_method"] == json!("apikey")
    {
        return;
    }
    let Some(cur_id) = account_identity_key(&out["gemini"]["account"]) else {
        return;
    };
    let usage = &out["gemini"]["usage"];
    let matches_cur = |obj: &Value| {
        crate::cache::AccountIdentity::from_tagged_payload(obj)
            .is_some_and(|id| id.canonical_key() == cur_id)
    };
    let plan = usage
        .get("plan")
        .filter(|_| matches_cur(usage))
        .or_else(|| {
            usage
                .get("stale")
                .filter(|s| matches_cur(s))
                .and_then(|s| s.get("plan"))
        })
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if let Some(p) = plan {
        out["gemini"]["account"]["plan"] = json!(p);
    }
}

pub fn get_path<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, k| v.get(*k))
}

pub fn set_path(v: &mut Value, path: &[&str], x: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = v;
    for k in parents {
        cur = &mut cur[*k];
    }
    cur[*last] = x;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(email: &str, plan: &str, credits: i64, day: i64) -> Value {
        json!({
            "generated_at": day + 3600,
            "_meta": {
                "day": day,
                "accounts": {
                    "gemini": format!("email:{}", email.to_ascii_lowercase()),
                    "codex": format!("email:{}", email.to_ascii_lowercase()),
                }
            },
            "gemini": {
                "account": { "logged_in": true, "email": email, "plan": plan, "auth_method": "google" },
                "usage": { "windows": [{"label": "5-hour", "pct": 12.0}], "credits": credits, "plan": plan, "fetched_at": day + 3500, "account_email": email },
                "tokens": { "today_total": 500, "today_output": 100, "today_uncached_input": 50 },
            },
            "codex": {
                "account": { "logged_in": true, "email": email, "plan": "plus", "type": "chatgpt" },
                "usage": { "windows": [{"label": "5-hour", "pct": 7.0}], "fetched_at": day + 3500, "account_email": email },
                "tokens": { "today": 1000, "last_7_days": 7000, "lifetime": 99000, "fetched_at": day + 3500, "account_email": email },
            }
        })
    }

    #[test]
    fn placeholder_blocks_cross_account_unknown_identity_and_clears_codex_today_after_midnight() {
        let day = 1_767_225_600i64;
        let prev = sample_snapshot("alice@example.com", "ultra", 500, day);
        let out_alice = sample_snapshot("alice@example.com", "ultra", 0, day);

        // Same account & same day -> allowed with today intact
        let ph =
            Part::GeminiUsage.placeholder_from_prev(&out_alice, &prev, &[Part::GeminiUsage], day);
        assert_eq!(ph.unwrap()["credits"], 500);
        let ph_codex_same = Part::CodexTokens
            .placeholder_from_prev(&out_alice, &prev, &[Part::CodexTokens], day)
            .unwrap();
        assert_eq!(ph_codex_same["today"], 1000);
        assert_eq!(ph_codex_same["lifetime"], 99000);

        // Same account AFTER MIDNIGHT rollover (R2-CODE-3) -> today MUST be cleared to null!
        let next_day = day + 86_400;
        let ph_codex_roll = Part::CodexTokens
            .placeholder_from_prev(&out_alice, &prev, &[Part::CodexTokens], next_day)
            .unwrap();
        assert_eq!(
            ph_codex_roll["today"],
            Value::Null,
            "yesterday's Codex today count must not show after midnight"
        );
        assert_eq!(ph_codex_roll["lifetime"], 99000);

        // Switched to Bob -> blocked!
        let out_bob = sample_snapshot("bob@example.com", "", 0, day);
        assert!(Part::GeminiUsage
            .placeholder_from_prev(&out_bob, &prev, &[Part::GeminiUsage], day)
            .is_none());
        assert!(Part::CodexTokens
            .placeholder_from_prev(&out_bob, &prev, &[Part::CodexTokens], day)
            .is_none());

        // Account still pending (identity unknown) -> blocked!
        assert!(Part::GeminiUsage
            .placeholder_from_prev(
                &out_alice,
                &prev,
                &[Part::GeminiAccount, Part::GeminiUsage],
                day
            )
            .is_none());

        // R13-06: Untagged account-scoped placeholders MUST be rejected even when outer accounts match!
        let mut untagged_prev = prev.clone();
        untagged_prev["gemini"]["usage"]
            .as_object_mut()
            .unwrap()
            .remove("account_email");
        untagged_prev["codex"]["usage"]
            .as_object_mut()
            .unwrap()
            .remove("account_email");
        assert!(
            Part::GeminiUsage
                .placeholder_from_prev(&out_alice, &untagged_prev, &[Part::GeminiUsage], day)
                .is_none(),
            "R13-06 untagged gemini usage placeholder must be rejected"
        );
        assert!(
            Part::CodexUsage
                .placeholder_from_prev(&out_alice, &untagged_prev, &[Part::CodexUsage], day)
                .is_none(),
            "R13-06 untagged codex usage placeholder must be rejected"
        );

        // R14-06: Present invalid `account_id` (123, {}, "") in a saved placeholder MUST be
        // rejected fail-closed even when `account_email` matches!
        for bad_id in [json!(123), json!({}), json!("")] {
            let mut bad_prev = prev.clone();
            bad_prev["codex"]["usage"]["account_id"] = bad_id.clone();
            assert!(
                Part::CodexUsage
                    .placeholder_from_prev(&out_alice, &bad_prev, &[Part::CodexUsage], day)
                    .is_none(),
                "R14-06 invalid account_id {bad_id} must not fall back to account_email"
            );
        }

        // R13-10 & R14-07: cap_usage_windows reserves genuine primary base windows and retains
        // the highest-utilization secondary windows (33rd window at 100% MUST be kept!).
        let mut w33: Vec<UsageWindow> = vec![
            UsageWindow {
                label: "5-hour".into(),
                pct: 10.0,
                resets_at: None,
            },
            UsageWindow {
                label: "Weekly".into(),
                pct: 20.0,
                resets_at: None,
            },
        ];
        for i in 0..30 {
            w33.push(UsageWindow {
                label: format!("Weekly · Model {i}"),
                pct: 15.0,
                resets_at: None,
            });
        }
        w33.push(UsageWindow {
            label: "Weekly · Saturated".into(),
            pct: 100.0,
            resets_at: None,
        });
        let cap33 = cap_usage_windows(w33);
        assert_eq!(cap33.windows.len(), MAX_WINDOWS_PER_PROVIDER);
        assert_eq!(cap33.omitted, 1);
        assert_eq!(cap33.highest_pct, Some(100.0));
        assert_eq!(cap33.omitted_max_pct, Some(15.0));
        assert_eq!(cap33.windows[0].label, "5-hour");
        assert_eq!(cap33.windows[1].label, "Weekly");
        assert_eq!(
            cap33.windows[2].label, "Weekly · Saturated",
            "R14-07 33rd window at 100% MUST be retained!"
        );
        assert_eq!(cap33.windows[2].pct, 100.0);

        // R15-07 / Neon R15-05: 32 duplicate `"5-hour"` windows at 2% + 1 window at 100% MUST
        // reserve AT MOST 1 `"5-hour"` slot (highest pct) and retain the 100% window!
        let mut dup33: Vec<UsageWindow> = (0..32)
            .map(|i| UsageWindow {
                label: "5-hour".into(),
                pct: if i == 15 { 8.0 } else { 2.0 },
                resets_at: None,
            })
            .collect();
        dup33.push(UsageWindow {
            label: "Weekly · Saturated".into(),
            pct: 100.0,
            resets_at: None,
        });
        let cap_dup = cap_usage_windows(dup33);
        assert_eq!(cap_dup.windows.len(), MAX_WINDOWS_PER_PROVIDER);
        assert_eq!(cap_dup.omitted, 1);
        assert_eq!(cap_dup.highest_pct, Some(100.0));
        assert_eq!(cap_dup.omitted_max_pct, Some(2.0));
        assert_eq!(cap_dup.windows[0].label, "5-hour");
        assert_eq!(
            cap_dup.windows[0].pct, 8.0,
            "highest-pct duplicate primary should win the reserved slot"
        );
        assert_eq!(
            cap_dup.windows[1].label, "Weekly · Saturated",
            "R15-07 duplicate primary labels MUST NOT evict the 100% window!"
        );
        assert_eq!(cap_dup.windows[1].pct, 100.0);

        // R16-07 / Neon R16-03: Whitespace & case variants (`"Weekly"`, `" Weekly"`, `"Weekly "`,
        // `"  Weekly"`, `"weekly"`) MUST share ONE canonical reserved primary slot!
        let ws_variants = [
            "Weekly", " Weekly", "Weekly ", "  Weekly", "Weekly  ", " weekly ", "\tWeekly",
            "Weekly\t",
        ];
        let mut ws33: Vec<UsageWindow> = (0..32)
            .map(|i| UsageWindow {
                label: ws_variants[i % ws_variants.len()].into(),
                pct: if i == 3 { 12.0 } else { 2.0 },
                resets_at: None,
            })
            .collect();
        ws33.push(UsageWindow {
            label: "Weekly · Saturated".into(),
            pct: 100.0,
            resets_at: None,
        });
        let cap_ws = cap_usage_windows(ws33);
        assert_eq!(cap_ws.windows.len(), MAX_WINDOWS_PER_PROVIDER);
        assert_eq!(cap_ws.omitted, 1);
        assert_eq!(cap_ws.highest_pct, Some(100.0));
        assert_eq!(cap_ws.windows[0].label, "  Weekly");
        assert_eq!(cap_ws.windows[0].pct, 12.0);
        assert_eq!(
            cap_ws.windows[1].label, "Weekly · Saturated",
            "R16-07 whitespace/case primary variants MUST share 1 slot and preserve the 100% window!"
        );
        assert_eq!(cap_ws.windows[1].pct, 100.0);
        // Also verify small limit (e.g. max=2) with 4 whitespace variants + 100% secondary keeps ONLY 1 Weekly + 100%!
        let ws_small: Vec<(&str, f64)> = vec![
            ("Weekly", 2.0),
            (" Weekly", 5.0),
            ("Weekly ", 3.0),
            ("  Weekly", 1.0),
            ("Weekly · Saturated", 100.0),
        ];
        let small_idxs = select_capped_window_indices(&ws_small, 2);
        assert_eq!(
            small_idxs,
            vec![1, 4],
            "R16-07 max=2 must reserve only 1 canonical Weekly slot (highest pct) and keep 100% secondary"
        );

        // Machine-local transcripts stay independent of account switch on same day, blocked after midnight
        assert_eq!(
            Part::GeminiTokens
                .placeholder_from_prev(&out_bob, &prev, &[Part::GeminiTokens], day)
                .unwrap()["today_total"],
            500
        );
        assert!(Part::GeminiTokens
            .placeholder_from_prev(&out_bob, &prev, &[Part::GeminiTokens], next_day)
            .is_none());
    }

    #[test]
    fn partial_worker_merge_preserves_drops_and_relay() {
        let mut out = json!({
            "claude": { "workers": { "server": {} } },
            "codex": { "workers": { "service": { "relay": { "status": "connected" } }, "stray_servers": 0 } }
        });
        Part::ClaudeDrops.apply(
            &mut out,
            json!({ "drops_today": [{ "at": 100, "secs": 5 }], "drops_count_today": 201, "longest_drop_sec_today": 600 }),
        );
        Part::ClaudeServer.apply(
            &mut out,
            json!({ "service_active": true, "state": "Connected", "drops_today": null }),
        );
        assert_eq!(out["claude"]["workers"]["server"]["service_active"], true);
        assert_eq!(
            out["claude"]["workers"]["server"]["drops_today"][0]["secs"],
            5
        );
        assert_eq!(out["claude"]["workers"]["server"]["drops_count_today"], 201);
        assert_eq!(
            out["claude"]["workers"]["server"]["longest_drop_sec_today"],
            600
        );

        Part::CodexService.apply(
            &mut out,
            json!({ "running": true, "since": 123, "stray_servers": 1, "observation": "verified" }),
        );
        assert_eq!(out["codex"]["workers"]["service"]["running"], true);
        assert_eq!(
            out["codex"]["workers"]["service"]["relay"]["status"],
            "connected"
        );
        assert_eq!(out["codex"]["workers"]["stray_servers"], 1);
    }
}
