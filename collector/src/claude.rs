//! Claude Code account, zeroized credentials, live usage limits, invocation-bound anchored
//! remote server parser, streaming drops, and live `/proc`-matched sessions.

use crate::cache::{
    load_day_cache, read_bytes_capped, read_json, save_day_cache, with_last_good, AccountIdentity,
    MAX_CACHE_FILE_BYTES,
};
use crate::part::{attach_capped_window_meta, cap_usage_windows, ObservationState, UsageWindow};
use crate::system::{
    http_agent, is_forbidden_char, is_offline, journal_incremental_lines, journal_ts, now,
    parse_dur, parse_iso, run, sanitize_text, strip_ansi, tool, trace, JournalEntry, CLAUDE_UNIT,
};
use crate::text::claude_status_from_line;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use zeroize::Zeroizing;

#[derive(Deserialize)]
struct GlobalConfig {
    #[serde(rename = "oauthAccount")]
    oauth_account: Option<Value>,
}

#[derive(Deserialize)]
struct RawCredsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<RawClaudeOAuth>,
}

#[derive(Deserialize)]
struct RawClaudeOAuth {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
    scopes: Option<Vec<String>>,
    #[serde(rename = "subscriptionType")]
    subscription_type: Option<String>,
    #[serde(rename = "rateLimitTier")]
    rate_limit_tier: Option<String>,
}

/// Non-`Serialize` Claude credentials with zeroized token storage and redacted `Debug` output.
pub struct ClaudeCreds {
    access_token: Option<Zeroizing<String>>,
    pub has_access_token: bool,
    pub expires_at: Option<i64>,
    pub scopes: Vec<String>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

impl ClaudeCreds {
    pub fn access_token(&self) -> Option<&str> {
        self.access_token
            .as_deref()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }
}

impl fmt::Debug for ClaudeCreds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeCreds")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("has_access_token", &self.has_access_token)
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("subscription_type", &self.subscription_type)
            .field("rate_limit_tier", &self.rate_limit_tier)
            .finish()
    }
}

/// Settings that can make the CLI pick another login than the claude.ai one in `.credentials.json`.
const AUTH_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_REMOTE",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
];

fn auth_env_name(k: &str) -> bool {
    AUTH_ENV.contains(&k) || k.starts_with("CLAUDE_CODE_USE_")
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

/// Redact credentials and sanitize Claude organization metadata BEFORE clipping, NDJSON
/// serialization, or disk persistence (`R15-06`).
/// - Omits `org` (`Value::Null`) when empty or equal to the account's `email` (case-insensitively).
/// - Runs full `sanitize_error()` credential redaction (preserving personal org names like
///   `"user@example.com's Organization"` without masking email addresses) BEFORE clipping!
fn sanitize_org_name(v: &Value, email: Option<&str>, max_chars: usize) -> Value {
    let Some(raw) = v.as_str() else {
        return Value::Null;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::Null;
    }
    if email.is_some_and(|e| trimmed.eq_ignore_ascii_case(e.trim())) {
        return Value::Null;
    }
    let scrubbed = crate::text::sanitize_error(trimmed);
    let cleaned = sanitize_text(&scrubbed, max_chars);
    if cleaned.is_empty() {
        Value::Null
    } else {
        json!(cleaned)
    }
}

/// Live Claude plan limits are opt-in (`{"claude_live_limits": true}`).
pub fn claude_live_enabled(cfg: Option<&Value>) -> bool {
    cfg.is_some_and(|c| c["claude_live_limits"].as_bool() == Some(true))
}

/// Read Claude Code credentials into a non-`Serialize`, zeroizing `ClaudeCreds`.
/// Raw `.credentials.json` bytes (including refresh tokens) are zeroized immediately on drop.
pub fn read_creds(p: &Path, with_token: bool) -> Option<ClaudeCreds> {
    let raw = Zeroizing::new(read_bytes_capped(p, MAX_CACHE_FILE_BYTES)?);
    let parsed: RawCredsFile = serde_json::from_slice(&raw).ok()?;
    let o = parsed.claude_ai_oauth?;
    let tok = o.access_token.map(Zeroizing::new);
    let has_access_token = tok.as_deref().is_some_and(|t| !t.is_empty());
    let access_token = if with_token && has_access_token {
        tok
    } else {
        None
    };
    Some(ClaudeCreds {
        access_token,
        has_access_token,
        expires_at: o.expires_at,
        scopes: o.scopes.unwrap_or_default(),
        subscription_type: o.subscription_type,
        rate_limit_tier: o.rate_limit_tier,
    })
}

/// Read `oauthAccount` from `~/.claude.json`.
/// Returns `None` immediately on `NotFound`/`PermissionDenied` (zero retry sleep on missing file);
/// retries only on JSON parse failure caused by a torn write from an active Claude session.
pub fn read_oauth_account(h: &Path) -> Option<Value> {
    let path = h.join(".claude.json");
    for i in 0..4 {
        let mut f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
                return None
            }
            Err(_) => return None,
        };
        let Ok(md) = f.metadata() else { return None };
        if !md.is_file() || md.len() > MAX_CACHE_FILE_BYTES {
            return None;
        }
        let mut buf = Vec::with_capacity((md.len() as usize).min(64 * 1024));
        if f.by_ref()
            .take(MAX_CACHE_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .is_err()
            || buf.len() as u64 > MAX_CACHE_FILE_BYTES
        {
            return None;
        }
        if let Ok(c) = serde_json::from_slice::<GlobalConfig>(&buf) {
            return Some(c.oauth_account.unwrap_or(Value::Null));
        }
        // Torn write: brief exponential backoff before retrying parse.
        if i < 3 {
            thread::sleep(Duration::from_millis(5 << i));
        }
    }
    None
}

/// Direct file detection for standard claude.ai logins (sub-millisecond).
pub fn claude_account_direct(
    h: &Path,
    creds: Option<&ClaudeCreds>,
    settings: Option<&Value>,
    oauth_account: Option<&Value>,
) -> Option<Value> {
    if std::env::vars_os().any(|(k, v)| !v.is_empty() && k.to_str().is_some_and(auth_env_name)) {
        return None;
    }
    if let Some(s) = settings {
        if !s["apiKeyHelper"].is_null() {
            return None;
        }
        if s["env"]
            .as_object()
            .is_some_and(|e| e.keys().any(|k| auth_env_name(k)))
        {
            return None;
        }
    }
    for p in [
        h.join(".claude/.config.json"),
        h.join(".config/anthropic"),
        PathBuf::from("/etc/claude-code"),
    ] {
        if p.exists() {
            return None;
        }
    }
    let oauth = creds?;
    if !oauth.has_access_token {
        return None;
    }
    if !oauth.scopes.iter().any(|s| s == "user:inference") {
        return None;
    }
    let plan = oauth.subscription_type.as_deref()?;
    let acct = oauth_account?;
    let tier = oauth
        .rate_limit_tier
        .as_deref()
        .or_else(|| acct["organizationRateLimitTier"].as_str());
    let email_val = clean_opt_str(&acct["emailAddress"], 256);
    let org_val = sanitize_org_name(&acct["organizationName"], email_val.as_str(), 128);
    Some(json!({
        "logged_in": true,
        "email": email_val,
        "plan": crate::text::sanitize_plan_name(&claude_plan(plan, tier))
            .map(|p| json!(p))
            .unwrap_or(Value::Null),
        "org": org_val,
        "auth_method": "claude.ai",
        "observation": ObservationState::Verified,
    }))
}

fn claude_plan(sub: &str, tier: Option<&str>) -> String {
    match (sub, tier) {
        ("max", Some("default_claude_max_20x")) => "ultra".into(),
        _ => sub.into(),
    }
}

/// Pure parser for `claude auth status --json`.
/// Consults local `.credentials.json` `rate_limit_tier` ONLY when `oauth_account.emailAddress`
/// matches the CLI-reported `email` case-insensitively so account A's tier never labels account B.
pub(crate) fn parse_claude_account_cli_json(
    out: &str,
    creds: Option<&ClaudeCreds>,
    oauth_account: Option<&Value>,
) -> Value {
    let invalid = || {
        json!({
            "logged_in": false,
            "observation": ObservationState::Unavailable,
            "error": "unreadable `claude auth status` output",
        })
    };
    let Ok(d) = serde_json::from_str::<Value>(out) else {
        return invalid();
    };
    // R6-04: Require an explicit JSON object with a boolean `"loggedIn"` field; missing or
    // non-boolean values MUST emit `observation: "unavailable"`, NEVER verified sign-out!
    let Some(obj) = d.as_object() else {
        return invalid();
    };
    let Some(logged_in) = obj.get("loggedIn").and_then(Value::as_bool) else {
        return invalid();
    };
    let cli_email = d["email"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let oauth_email = oauth_account
        .and_then(|a| a["emailAddress"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let same_oauth_acct = matches!(
        (cli_email, oauth_email),
        (Some(ce), Some(oe)) if ce.eq_ignore_ascii_case(oe)
    );
    let email_val = clean_opt_str(&d["email"], 256);
    let org_val = sanitize_org_name(&d["orgName"], email_val.as_str(), 128);
    json!({
        "logged_in": logged_in,
        "email": email_val,
        "plan": match d["subscriptionType"].as_str() {
            Some(sub) => {
                let tier = if same_oauth_acct {
                    creds
                        .filter(|c| c.subscription_type.as_deref() == Some(sub))
                        .and_then(|c| c.rate_limit_tier.as_deref())
                } else {
                    None
                };
                crate::text::sanitize_plan_name(&claude_plan(sub, tier))
                    .map(|p| json!(p))
                    .unwrap_or(Value::Null)
            }
            None => Value::Null,
        },
        "org": org_val,
        "auth_method": clean_opt_str(&d["authMethod"], 64),
        "observation": ObservationState::Verified,
    })
}

/// Fallback when direct file detection does not apply: ask the CLI (streamed as a soft part).
pub fn claude_account_cli(creds: Option<&ClaudeCreds>, oauth_account: Option<&Value>) -> Value {
    let bin = tool("claude");
    match run(&[&bin, "auth", "status", "--json"]) {
        Some((_, out)) => parse_claude_account_cli_json(&out, creds, oauth_account),
        None => json!({
            "logged_in": false,
            "observation": ObservationState::Unavailable,
            "error": "`claude auth status` did not answer",
        }),
    }
}

/// Claude plan usage strictly gated on matching verified active account identity (R2-01).
/// Never fetches or attaches `.credentials.json` OAuth usage or cached stale limits when the
/// active session belongs to a different account, uses a non-`claude.ai` auth method, is signed
/// out, or failed auth detection.
pub fn claude_usage_for_account(
    creds: Option<&ClaudeCreds>,
    oauth_account: Option<&Value>,
    active_account: &Value,
    live: bool,
) -> Value {
    if !live {
        return json!({ "off": true });
    }
    if active_account["logged_in"].as_bool() != Some(true) {
        if active_account["observation"].as_str() == Some(ObservationState::Unavailable.as_str()) {
            return json!({
                "error": "Claude account status unavailable",
                "observation": ObservationState::Unavailable,
            });
        }
        return json!({ "error": "Not signed in to Claude Code" });
    }
    if active_account["auth_method"].as_str() != Some("claude.ai") {
        return json!({ "error": "Usage limits only apply to claude.ai logins" });
    }
    let active_email = active_account["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let oauth_email = oauth_account
        .and_then(|a| a["emailAddress"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(active_email), Some(oauth_email)) = (active_email, oauth_email) else {
        return json!({ "error": "Active Claude account identity could not be matched to local OAuth credentials" });
    };
    if !active_email.eq_ignore_ascii_case(oauth_email) {
        return json!({ "error": "Active Claude account does not match local OAuth credentials" });
    }

    let Some(creds) = creds else {
        return json!({ "error": "Not signed in to Claude Code" });
    };
    let Some(token) = creds.access_token() else {
        return json!({ "error": "Not signed in to Claude Code" });
    };
    let v = claude_usage_live(creds, token);
    let ok = v.get("windows").is_some();
    let acct = AccountIdentity::email(active_email);
    with_last_good("claude-usage-last.json", v, ok, acct.as_ref())
}

fn claude_usage_live(creds: &ClaudeCreds, token: &str) -> Value {
    let expired = creds
        .expires_at
        .map(|ms| ms / 1000 < now())
        .unwrap_or(false);
    if expired {
        return json!({ "error": "Login token expired. Use any Claude Code session and it renews." });
    }
    if is_offline() {
        return json!({ "error": "offline (AGENT_USAGE_OFFLINE)" });
    }
    let agent = http_agent(true);
    let auth = Zeroizing::new(format!("Bearer {token}"));
    let resp = agent
        .get("https://api.anthropic.com/api/oauth/usage")
        .set("Authorization", auth.as_str())
        .set("anthropic-beta", "oauth-2025-04-20")
        .set("User-Agent", "agent-usage/0.1")
        .timeout(Duration::from_secs(8))
        .call();
    trace("claude usage: response");
    let d: Value = match resp {
        Ok(r) => {
            let status = r.status();
            if (300..400).contains(&status) {
                return json!({ "error": format!("Usage endpoint attempted unexpected redirect (HTTP {status})") });
            }
            if !(200..300).contains(&status) {
                return json!({ "error": format!("Usage endpoint returned HTTP {status}") });
            }
            match r.into_json() {
                Ok(v) => v,
                Err(_) => return json!({ "error": "Unreadable usage response" }),
            }
        }
        Err(ureq::Error::Status(401, _)) | Err(ureq::Error::Status(403, _)) => {
            return json!({ "error": "Login token rejected. Use any Claude Code session and it renews." })
        }
        Err(ureq::Error::Status(429, _)) => {
            return json!({ "error": "claude.ai is rate-limiting usage checks. Try Refresh again in a minute." })
        }
        Err(ureq::Error::Status(code, _)) => {
            return json!({ "error": format!("Usage endpoint returned HTTP {code}") })
        }
        Err(_) => return json!({ "error": "Could not reach claude.ai (offline?)" }),
    };
    let capped = cap_usage_windows(claude_windows(&d));
    let extra = &d["extra_usage"];
    let mut out = json!({
        "windows": capped.windows,
        "extra_usage": if extra["is_enabled"].as_bool() == Some(true) {
            let finite_num = |v: &Value| v.as_f64().filter(|x| x.is_finite()).map(|x| json!(x)).unwrap_or(Value::Null);
            let currency = extra["currency"]
                .as_str()
                .and_then(allowlisted_iso_currency)
                .map(|c| json!(c))
                .unwrap_or(Value::Null);
            json!({
                "pct": finite_num(&extra["utilization"]),
                "used": finite_num(&extra["used_credits"]),
                "limit": finite_num(&extra["monthly_limit"]),
                "currency": currency,
            })
        } else { Value::Null },
    });
    attach_capped_window_meta(&mut out, &capped);
    out
}

/// Strictly constrain `extra_usage.currency` to recognized 3-letter uppercase ISO-4217 codes (R14-05).
fn allowlisted_iso_currency(raw: &str) -> Option<&'static str> {
    const ISO_CURRENCIES: &[&str] = &[
        "USD", "EUR", "GBP", "CAD", "AUD", "JPY", "CHF", "INR", "BRL", "MXN", "SEK", "NOK", "DKK",
        "PLN", "SGD", "HKD", "NZD", "KRW", "CNY", "TWD", "ZAR", "ILS",
    ];
    let t = raw.trim();
    if t.len() != 3 || !t.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    ISO_CURRENCIES
        .iter()
        .copied()
        .find(|code| code.eq_ignore_ascii_case(t))
}

fn claude_windows(d: &Value) -> Vec<UsageWindow> {
    let named = [
        ("five_hour", "5-hour"),
        ("seven_day", "Weekly"),
        ("seven_day_opus", "Weekly · Opus"),
        ("seven_day_sonnet", "Weekly · Sonnet"),
        ("seven_day_oauth_apps", "Weekly · apps"),
        ("seven_day_cowork", "Weekly · Cowork"),
    ];
    let mut windows = Vec::new();
    let mut seen_labels: HashSet<String> = HashSet::new();
    for (key, label) in named {
        let w = &d[key];
        if let Some(pct) = w["utilization"].as_f64().filter(|p| p.is_finite()) {
            let lbl = label.to_string();
            seen_labels.insert(lbl.clone());
            windows.push(UsageWindow {
                label: lbl,
                pct,
                resets_at: w["resets_at"].as_str().and_then(parse_iso),
            });
        }
    }
    for l in d["limits"].as_array().into_iter().flatten() {
        if l["kind"] != "weekly_scoped" {
            continue;
        }
        let (scope, pct) = (&l["scope"], l["percent"].as_f64().filter(|p| p.is_finite()));
        // R13-05: Redact credentials BEFORE clipping external quota window names!
        let name = [
            &scope["model"]["display_name"],
            &scope["surface"]["display_name"],
            &scope["surface"],
        ]
        .into_iter()
        .find_map(|v| v.as_str())
        .map(|n| {
            let scrubbed = crate::text::sanitize_error(n);
            let clipped: String = scrubbed.chars().take(24).collect();
            clipped.trim_end().to_string()
        });
        let (Some(name), Some(pct)) = (name.filter(|n| !n.is_empty()), pct) else {
            continue;
        };
        let label = format!("Weekly · {name}");
        // R14-07: O(1) HashSet deduplication (replaces O(N^2) linear scan).
        if !seen_labels.insert(label.clone()) {
            continue;
        }
        windows.push(UsageWindow {
            label,
            pct,
            resets_at: l["resets_at"].as_str().and_then(parse_iso),
        });
    }
    windows
}

const DROPS_FILE: &str = "claude-drops-v3.json";
const MAX_DROPS_KEPT: usize = 200;
const MAX_CLAUDE_SESSIONS: usize = 64;
/// Bounded journal tail fetched for Claude Remote Control status (`> 3 * MAX_VERIFIED_CAPACITY`, R14-04).
pub const CLAUDE_JOURNAL_TAIL_LIMIT: usize = 200;
pub const CLAUDE_JOURNAL_TAIL_LIMIT_STR: &str = "200";
/// Maximum declared capacity accepted as `capacity_verified = true` (Claude's actual cap is 32, R14-04).
const MAX_VERIFIED_CAPACITY: u32 = 64;
const MAX_DECLARED_CAPACITY: u32 = 1024;
/// Leading lines of a tail-truncated journal (`entries.len() >= CLAUDE_JOURNAL_TAIL_LIMIT`) that
/// could be orphaned titles of a clipped `Capacity:` block whose header fell off index `-1` (R14-04).
const TRUNCATION_DANGER_ZONE: usize = 128;

#[derive(Default)]
struct ClaudeDropsAcc {
    events: VecDeque<(i64, i64)>,
    total_count: u64,
    longest_secs: i64,
    changed: bool,
}

impl ClaudeDropsAcc {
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
        Self {
            events,
            total_count,
            longest_secs,
            changed: false,
        }
    }

    fn reset(&mut self) {
        self.events.clear();
        self.total_count = 0;
        self.longest_secs = 0;
        self.changed = true;
    }

    fn fold_line(&mut self, line: &str, midnight: i64) {
        if !line.contains("Reconnected after ") {
            return;
        }
        let clean = strip_ansi(line);
        let Some(i) = clean.find("Reconnected after ") else {
            return;
        };
        if let (Some(at), Some(secs)) = (journal_ts(&clean), parse_dur(&clean[i + 18..])) {
            if at >= midnight {
                let secs = secs.max(0);
                if self.events.len() == MAX_DROPS_KEPT {
                    self.events.pop_front();
                }
                self.events.push_back((at, secs));
                self.total_count = self.total_count.saturating_add(1);
                self.longest_secs = self.longest_secs.max(secs);
                self.changed = true;
            }
        }
    }

    fn to_cache_state(&self) -> Value {
        let vec_events: Vec<(i64, i64)> = self.events.iter().copied().collect();
        json!({
            "events": vec_events,
            "total_count": self.total_count,
            "longest_secs": self.longest_secs,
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

/// Today's brief disconnects of the Claude Remote Control server, folded in O(1) memory via streaming journal.
/// Tracks `drops_count_today` and `longest_drop_sec_today` independently of the 200-entry timeline cap (R2-08).
pub fn claude_drops(midnight: i64) -> Value {
    let (cached, mut cursor, state) = load_day_cache(DROPS_FILE, midnight);
    let prev_cursor = cursor.clone();
    let mut acc = ClaudeDropsAcc::from_state(&state);

    let Some(rescanned) =
        journal_incremental_lines(CLAUDE_UNIT, midnight, &mut cursor, true, |ev| {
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
        "claude drops: {} read",
        if rescanned { "full-day" } else { "incremental" }
    ));
    if !cached || rescanned || cursor != prev_cursor || acc.changed {
        save_day_cache(DROPS_FILE, midnight, &cursor, acc.to_cache_state());
    }
    acc.to_output()
}

/// Strict validator for Claude Remote Control environment links: exact host `claude.ai`,
/// HTTPS only, default port 443, single `environment` parameter matching `^[A-Za-z0-9._-]+$`
/// (ZERO extra query params like `&token=...`, R10-04), no userinfo/backslashes/control/BiDi/whitespace.
pub fn validate_claude_env_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 512
        || raw.chars().any(|c| {
            is_forbidden_char(c)
                || c.is_whitespace()
                || matches!(c, '@' | '\\' | '#' | '<' | '>' | '"' | '\'')
        })
        || raw.contains("..")
    {
        return None;
    }
    let rest = raw.strip_prefix("https://claude.ai/code?environment=")?;
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(raw.to_string())
}

fn parse_anchored_capacity_parts(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("Capacity: ")?;
    let (used_s, max_s) = rest.split_once('/')?;
    if used_s.is_empty()
        || max_s.is_empty()
        || !used_s.bytes().all(|b| b.is_ascii_digit())
        || !max_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let used: u32 = used_s.parse().ok()?;
    let max: u32 = max_s.parse().ok()?;
    if max == 0 || used > max {
        return None;
    }
    Some((used, max))
}

/// Anchored parser for complete `"Capacity: <used>/<max>"` status records.
/// Rejects substrings embedded inside session titles or malformed values (`used > max`, `max == 0`).
#[cfg(test)]
pub fn parse_anchored_capacity(line: &str) -> Option<String> {
    let (used, max) = parse_anchored_capacity_parts(line)?;
    Some(format!("{used}/{max}"))
}

/// Genuine Claude Remote Control daemon / systemd lifecycle start boundary (R8-06).
/// Never matches arbitrary session title prose such as `"Starting migration"`.
fn is_start_boundary(msg: &str) -> bool {
    msg.starts_with("Remote Control server for ")
        || ((msg.starts_with("Started ") || msg.starts_with("Starting "))
            && (msg.contains(CLAUDE_UNIT) || msg.contains("Claude Remote Control")))
}

/// Invocation-bound Claude Remote Control server status parser (R2-02, R4-04, R4-05).
/// Separates `connectivity_observation` (verified whenever journal is readable and a status line
/// was observed) from `occupancy_observation` / `capacity_verified` (true ONLY when capacity
/// belongs to the current invocation AND follows a Connected/Ready status without intervening
/// transitions), and preserves transitional systemd states (`activating`/`deactivating`/`reloading`).
pub fn claude_server_from_entries(
    service_active: Option<bool>,
    service_state: &'static str,
    since: Option<i64>,
    invocation_scoped: bool,
    entries: Option<&[JournalEntry]>,
) -> Value {
    let tail_truncated = entries.is_some_and(|e| e.len() >= CLAUDE_JOURNAL_TAIL_LIMIT);
    claude_server_from_entries_with_truncation(
        service_active,
        service_state,
        since,
        invocation_scoped,
        entries,
        tail_truncated,
    )
}

/// Tail-truncation-aware Claude Remote Control journal parser (R14-04):
/// - Rejects declared capacity headers above `MAX_VERIFIED_CAPACITY` (64) as ambiguous/unverified
///   with zero link extraction (while still skipping up to `MAX_DECLARED_CAPACITY` declared slots so
///   subsequent records stay isolated).
/// - When `tail_truncated == true`, treats the leading `TRUNCATION_DANGER_ZONE` (128) records as
///   untrusted/ambiguous so orphaned titles from a clipped `Capacity:` block can NEVER spoof
///   `Connected`, `Capacity: 0/32`, or a dashboard `link`!
pub fn claude_server_from_entries_with_truncation(
    service_active: Option<bool>,
    service_state: &'static str,
    since: Option<i64>,
    invocation_scoped: bool,
    entries: Option<&[JournalEntry]>,
    tail_truncated: bool,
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
            "capacity": Value::Null,
            "capacity_verified": false,
            "link": Value::Null,
            "sessions": [],
            "observation": obs,
            "connectivity_observation": obs,
            "occupancy_observation": obs,
        });
    };
    if !active {
        return json!({
            "service_active": false,
            "service_state": service_state,
            "since": Value::Null,
            "state": Value::Null,
            "capacity": Value::Null,
            "capacity_verified": false,
            "link": Value::Null,
            "sessions": [],
            "observation": ObservationState::Verified,
            "connectivity_observation": ObservationState::Verified,
            "occupancy_observation": ObservationState::Verified,
            "journal_ok": entries.is_some(),
        });
    }
    let Some(entries) = entries else {
        return json!({
            "service_active": true,
            "service_state": service_state,
            "since": since,
            "state": Value::Null,
            "capacity": Value::Null,
            "capacity_verified": false,
            "link": Value::Null,
            "sessions": [],
            "observation": ObservationState::Unavailable,
            "connectivity_observation": ObservationState::Unavailable,
            "occupancy_observation": ObservationState::Unavailable,
            "journal_ok": false,
        });
    };

    // R13-04: Apply timestamp filter FIRST, then resolve all declared `Capacity:` title intervals
    // forward BEFORE choosing an unscoped `latest_start_idx`, so a declared session title starting
    // with `"Remote Control server for "` inside a capacity block can NEVER forge a new start
    // boundary and discard its own capacity header!
    let mut cur: Vec<&JournalEntry> = entries.iter().collect();
    if let Some(s) = since {
        if invocation_scoped {
            cur.retain(|e| e.ts.is_none_or(|t| t >= s - 5));
        } else {
            cur.retain(|e| e.ts.is_none_or(|t| t >= s));
        }
    }

    // R9-06: Strict daemon footer matching — NEVER accept generic title prose like
    // `"Continue coding the migration"` or `"Code anywhere else"`!
    let is_session_footer = |l: &str| {
        if let Some(rest) = l.strip_prefix("Continue coding in ") {
            return rest.starts_with("https://") || rest.starts_with("the Claude app");
        }
        if let Some(rest) = l.strip_prefix("Code anywhere ") {
            return rest.contains("https://") || rest.contains("Claude app");
        }
        if let Some(rest) = l.strip_prefix("Or ask ") {
            return rest.starts_with("Claude ") || rest.contains("https://claude.ai/");
        }
        if let Some(rest) = l.strip_prefix("space to ") {
            return rest.starts_with("toggle ")
                || rest.starts_with("show ")
                || rest.starts_with("hide ");
        }
        false
    };

    // R5-05..R13-04: Resolve complete declared-occupancy blocks FORWARD in order BEFORE collecting
    // start boundaries or capacity headers:
    // - Use the FULL declared active count `used` (`exact_fi = i + 1 + used as usize`) even when
    //   `used > MAX_CLAUDE_SESSIONS (64)`, applying the 64-item cap ONLY to displayed session titles!
    // - Reject absurd declared counts (`used > MAX_DECLARED_CAPACITY`) safely as unverified and
    //   exclude following lines from status/link extraction.
    #[derive(Clone, Copy)]
    struct CapBlock {
        ci: usize,
        used: u32,
        max: u32,
        ts: Option<i64>,
        fi: Option<usize>,
        ambiguous: bool,
    }
    let mut bounded_title_indices: HashSet<usize> = HashSet::new();
    let mut ambiguous_indices: HashSet<usize> = HashSet::new();
    let mut blocks: Vec<CapBlock> = Vec::new();
    let mut open_unclosed_until: usize = 0;
    let mut i = 0usize;
    while i < cur.len() {
        let Some((used, max)) = parse_anchored_capacity_parts(&cur[i].msg) else {
            i += 1;
            continue;
        };
        let cap_ts = cur[i].ts;
        let inside_unclosed = i < open_unclosed_until;
        let over_verified_cap = used > MAX_VERIFIED_CAPACITY || max > MAX_VERIFIED_CAPACITY;
        if used == 0 {
            let fi = (i + 1 < cur.len() && is_session_footer(&cur[i + 1].msg)).then_some(i + 1);
            if over_verified_cap {
                if let Some(f) = fi {
                    ambiguous_indices.insert(f);
                }
            }
            blocks.push(CapBlock {
                ci: i,
                used,
                max,
                ts: cap_ts,
                fi: if over_verified_cap { None } else { fi },
                ambiguous: inside_unclosed || over_verified_cap,
            });
            i = fi.map_or(i + 1, |f| f + 1);
            continue;
        }
        if used > MAX_DECLARED_CAPACITY {
            open_unclosed_until = cur.len();
            for idx in (i + 1)..cur.len() {
                ambiguous_indices.insert(idx);
            }
            blocks.push(CapBlock {
                ci: i,
                used,
                max,
                ts: cap_ts,
                fi: None,
                ambiguous: true,
            });
            i += 1;
            continue;
        }
        let exact_fi = i.saturating_add(1).saturating_add(used as usize);
        // Priority 1: Exact declared-occupancy slot `exact_fi` is a genuine daemon footer.
        // R14-04: If `used > MAX_VERIFIED_CAPACITY || max > MAX_VERIFIED_CAPACITY` (> 64), NEVER
        // certify as verified and NEVER extract links from its footer (`exact_fi` is marked ambiguous),
        // while still advancing past `exact_fi` to protect subsequent clean records from its titles!
        if exact_fi < cur.len() && is_session_footer(&cur[exact_fi].msg) {
            if over_verified_cap {
                for idx in (i + 1)..=exact_fi {
                    ambiguous_indices.insert(idx);
                }
            } else {
                for idx in (i + 1)..exact_fi {
                    bounded_title_indices.insert(idx);
                }
            }
            blocks.push(CapBlock {
                ci: i,
                used,
                max,
                ts: cap_ts,
                fi: if over_verified_cap {
                    None
                } else {
                    Some(exact_fi)
                },
                ambiguous: inside_unclosed || over_verified_cap,
            });
            i = exact_fi + 1;
            continue;
        }
        // R12-05, R13-04 & R14-04: NEVER accept a short footer inside declared title slots on
        // truncated/ambiguous blocks! Mark ALL declared slots `(i + 1)..exact_fi.min(cur.len())`
        // as ambiguous, excluding them from start-boundary matching, status, and dashboard link
        // extraction, and keeping `capacity_verified = false`.
        open_unclosed_until = open_unclosed_until.max(exact_fi);
        for idx in (i + 1)..exact_fi.min(cur.len()) {
            ambiguous_indices.insert(idx);
        }
        blocks.push(CapBlock {
            ci: i,
            used,
            max,
            ts: cap_ts,
            fi: None,
            ambiguous: true,
        });
        i += 1;
    }

    // R14-04: When journal tail was truncated (`entries.len() >= CLAUDE_JOURNAL_TAIL_LIMIT`),
    // leading records in `0..TRUNCATION_DANGER_ZONE` could be orphaned titles of a clipped block
    // whose `Capacity:` header fell off index -1 -> exclude them from start/state/link/verification!
    let min_trusted_idx = if tail_truncated {
        TRUNCATION_DANGER_ZONE
    } else {
        0
    };

    // Scope to latest genuine start boundary strictly OUTSIDE protected/ambiguous/truncated intervals!
    let latest_start_idx =
        cur.iter()
            .enumerate()
            .skip(min_trusted_idx)
            .rev()
            .find_map(|(idx, e)| {
                if bounded_title_indices.contains(&idx) || ambiguous_indices.contains(&idx) {
                    return None;
                }
                is_start_boundary(&e.msg).then_some(idx)
            });
    let scope_start = if invocation_scoped {
        min_trusted_idx
    } else {
        latest_start_idx.unwrap_or(min_trusted_idx)
    };
    let latest_cap = blocks.iter().rev().copied().find(|b| b.ci >= scope_start);

    let mut sessions: Vec<String> = Vec::new();
    if let Some(blk) = latest_cap {
        if let Some(fi) = blk.fi {
            for e in cur.iter().take(fi).skip(blk.ci + 1) {
                if sessions.len() >= MAX_CLAUDE_SESSIONS {
                    break;
                }
                let title: String = crate::text::sanitize_error(&e.msg)
                    .chars()
                    .take(120)
                    .collect();
                if !title.is_empty() {
                    sessions.push(title);
                }
            }
        } else {
            for e in &cur[blk.ci + 1..] {
                let l = e.msg.as_str();
                if is_session_footer(l)
                    || is_start_boundary(l)
                    || claude_status_from_line(l).is_some()
                {
                    break;
                }
                if sessions.len() >= MAX_CLAUDE_SESSIONS {
                    break;
                }
                let title: String = crate::text::sanitize_error(l).chars().take(120).collect();
                if !title.is_empty() {
                    sessions.push(title);
                }
            }
        }
    }

    let latest_state = cur
        .iter()
        .enumerate()
        .skip(scope_start)
        .rev()
        .find_map(|(i, e)| {
            if bounded_title_indices.contains(&i) || ambiguous_indices.contains(&i) {
                return None;
            }
            claude_status_from_line(&e.msg).map(|st| (i, st))
        });
    let state = latest_state.map(|(_, s)| s.to_string());

    // R10-04, R11-06 & R13-04: Extract dashboard links ONLY from genuine daemon footer/status
    // records at or after `scope_start`, outside BOTH bounded title and ambiguous intervals!
    let link = cur
        .iter()
        .enumerate()
        .skip(scope_start)
        .rev()
        .find_map(|(idx, e)| {
            if bounded_title_indices.contains(&idx) || ambiguous_indices.contains(&idx) {
                return None;
            }
            let l = e.msg.as_str();
            if !is_session_footer(l) && claude_status_from_line(l).is_none() {
                return None;
            }
            let pos = l.find("https://claude.ai/code?environment=")?;
            let cand = l[pos..].split_whitespace().next()?;
            validate_claude_env_url(cand)
        });

    let (capacity, capacity_at, capacity_verified) = match latest_cap {
        Some(blk) => {
            let invocation_proven = invocation_scoped
                || latest_start_idx.is_some()
                || (since.is_some() && blk.ts.is_some_and(|t| t >= since.unwrap()));
            let follows_connected = matches!(
                latest_state,
                Some((si, st)) if blk.ci > si && matches!(st, "Connected" | "Ready")
            );
            let consistent = !blk.ambiguous && !(blk.used == 0 && !sessions.is_empty());
            let verified = invocation_proven && follows_connected && consistent;
            (Some(format!("{}/{}", blk.used, blk.max)), blk.ts, verified)
        }
        None => (None, None, false),
    };

    // R4-05 / Neon R4-01: Keep connectivity observation independent from occupancy verification so
    // verified failure states (Reconnecting/Disconnected/Error) remain actionable with 2-step confirm.
    let connectivity_observation = if state.is_some() {
        ObservationState::Verified
    } else {
        ObservationState::Unverified
    };
    let occupancy_observation = if capacity_verified {
        ObservationState::Verified
    } else {
        ObservationState::Unverified
    };

    let mut out = json!({
        "service_active": true,
        "service_state": service_state,
        "since": since,
        "state": state,
        "capacity": capacity,
        "capacity_verified": capacity_verified,
        "link": link,
        "sessions": sessions,
        "observation": connectivity_observation,
        "connectivity_observation": connectivity_observation,
        "occupancy_observation": occupancy_observation,
        "journal_ok": true,
    });
    if let Some(ts) = capacity_at {
        out["capacity_at"] = json!(ts);
    }
    out
}

/// Interactive terminal sessions matched against already-scanned user-owned live Claude CLI PIDs
/// (zero redundant `/proc/{pid}/cmdline` reads and zero cross-UID PID reuse).
///
/// Explicit observation states (R8-04):
/// - Missing `.claude/sessions` (`ErrorKind::NotFound`): legitimate 0 sessions (`verified`).
/// - Unreadable/non-directory `.claude/sessions` (`PermissionDenied`, `NotADirectory`, etc.):
///   `observation: "unavailable"` (never silent verified 0!).
/// - Entry read error or unreadable/corrupt `.json` session file: `observation: "unverified"`.
pub fn claude_sessions(h: &Path, live_claude_pids: &HashSet<u32>) -> Value {
    #[cfg(any(test, feature = "test-endpoints"))]
    if let Ok(ms_s) = std::env::var("AGENT_USAGE_TEST_DELAY_SESSIONS_MS") {
        if let Ok(ms) = ms_s.trim().parse::<u64>() {
            if ms > 0 {
                thread::sleep(Duration::from_millis(ms.min(5_000)));
            }
        }
    }
    let sessions_dir = h.join(".claude/sessions");
    let rd = match fs::read_dir(&sessions_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return json!({
                "total": 0,
                "connected": 0,
                "not_connected": [],
                "observation": ObservationState::Verified,
            });
        }
        Err(_) => {
            return json!({
                "total": 0,
                "connected": 0,
                "not_connected": [],
                "observation": ObservationState::Unavailable,
            });
        }
    };
    let (mut total, mut connected, mut offline) = (0, 0, Vec::new());
    let mut incomplete = false;
    for entry_res in rd {
        let Ok(e) = entry_res else {
            incomplete = true;
            continue;
        };
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(v) = read_json(&p) else {
            incomplete = true;
            continue;
        };
        if v["kind"] != "interactive" || v["entrypoint"] != "cli" {
            continue;
        }
        let Some(pid) = v["pid"].as_u64().and_then(|n| u32::try_from(n).ok()) else {
            continue;
        };
        if !live_claude_pids.contains(&pid) {
            continue;
        }
        total += 1;
        if v["bridgeSessionId"].is_string() {
            connected += 1;
        } else if offline.len() < MAX_CLAUDE_SESSIONS {
            let name = v["name"]
                .as_str()
                .map(|s| {
                    crate::text::sanitize_error(s)
                        .chars()
                        .take(80)
                        .collect::<String>()
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "?".into());
            offline.push(name);
        }
    }
    let obs = if incomplete {
        ObservationState::Unverified
    } else {
        ObservationState::Verified
    };
    json!({
        "total": total,
        "connected": connected,
        "not_connected": offline,
        "observation": obs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;
    use std::time::Instant;

    fn ent(ts: Option<i64>, msg: &str) -> JournalEntry {
        JournalEntry {
            ts,
            msg: msg.to_string(),
        }
    }

    #[test]
    fn max_20x_is_ultra() {
        assert_eq!(claude_plan("max", Some("default_claude_max_20x")), "ultra");
        assert_eq!(claude_plan("max", Some("default_claude_max_5x")), "max");
        assert_eq!(claude_plan("max", None), "max");
        assert_eq!(claude_plan("pro", Some("default_claude_max_20x")), "pro");
        assert_eq!(claude_plan("ultra", None), "ultra");
    }

    #[test]
    fn claude_creds_debug_redacts_token_and_read_oauth_missing_is_instant() {
        let dir = unique_test_dir("au-claude-creds");
        let p = dir.join("creds.json");
        fs::write(
            &p,
            json!({
                "claudeAiOauth": {
                    "accessToken": "sk-ant-oat01-super-secret",
                    "refreshToken": "sk-ant-ort01-refresh",
                    "expiresAt": 1_800_000_000_000i64,
                    "scopes": ["user:inference"],
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_20x",
                }
            })
            .to_string(),
        )
        .unwrap();

        let creds = read_creds(&p, true).unwrap();
        let dbg = format!("{creds:?}");
        assert!(
            !dbg.contains("sk-ant-oat01-super-secret"),
            "token leaked in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("sk-ant-ort01-refresh"),
            "refresh leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("<redacted>"));

        let no_tok = read_creds(&p, false).unwrap();
        assert!(no_tok.has_access_token);
        assert!(no_tok.access_token().is_none());

        // Missing ~/.claude.json must return immediately (< 5 ms), never sleeping 35 ms!
        let t0 = Instant::now();
        assert!(read_oauth_account(&dir).is_none());
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(5),
            "read_oauth_account slept {elapsed:?} on missing file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_usage_for_account_blocks_foreign_non_oauth_and_unavailable_accounts() {
        let creds = ClaudeCreds {
            access_token: Some(Zeroizing::new("sk-ant-fake".into())),
            has_access_token: true,
            expires_at: Some((now() + 3600) * 1000),
            scopes: vec!["user:inference".into()],
            subscription_type: Some("max".into()),
            rate_limit_tier: None,
        };
        let oauth_a = json!({ "emailAddress": "alice@example.com" });

        // CLI fallback resolved account B while local OAuth creds belong to account A -> refused!
        let acct_b =
            json!({ "logged_in": true, "email": "bob@example.com", "auth_method": "claude.ai" });
        let res_b = claude_usage_for_account(Some(&creds), Some(&oauth_a), &acct_b, true);
        assert!(res_b.get("windows").is_none());
        assert!(res_b.get("stale").is_none());
        assert!(res_b["error"].as_str().unwrap().contains("does not match"));

        // Non-claude.ai auth method (e.g. API key) -> refused!
        let api_key =
            json!({ "logged_in": true, "email": "alice@example.com", "auth_method": "api_key" });
        let res_api = claude_usage_for_account(Some(&creds), Some(&oauth_a), &api_key, true);
        assert!(res_api.get("windows").is_none());
        assert!(res_api.get("stale").is_none());

        // Failed / unavailable auth detection -> refused!
        let unavail = json!({ "logged_in": false, "observation": "unavailable" });
        let res_unavail = claude_usage_for_account(Some(&creds), Some(&oauth_a), &unavail, true);
        assert_eq!(res_unavail["observation"], "unavailable");
        assert!(res_unavail.get("windows").is_none());
        assert!(res_unavail.get("stale").is_none());

        // Signed out -> refused!
        let out = json!({ "logged_in": false, "observation": "verified" });
        let res_out = claude_usage_for_account(Some(&creds), Some(&oauth_a), &out, true);
        assert!(res_out.get("windows").is_none());
        assert!(res_out.get("stale").is_none());
    }

    #[test]
    fn claude_org_metadata_redacts_secrets_and_omits_matching_email() {
        let dir =
            std::env::temp_dir().join(format!("ai-tracker-claude-org-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let creds = ClaudeCreds {
            access_token: Some(Zeroizing::new("sk-ant-fake".into())),
            has_access_token: true,
            expires_at: Some((now() + 3600) * 1000),
            scopes: vec!["user:inference".into()],
            subscription_type: Some("max".into()),
            rate_limit_tier: None,
        };

        // Direct path: credential in organizationName is scrubbed BEFORE clipping/emission!
        let oauth_secret = json!({
            "emailAddress": "alice@example.com",
            "organizationName": "Acme token=CANARYORG"
        });
        let acct_secret =
            claude_account_direct(&dir, Some(&creds), None, Some(&oauth_secret)).unwrap();
        let org_secret = acct_secret["org"].as_str().unwrap_or("");
        assert!(
            org_secret.contains("Acme") && !org_secret.contains("CANARYORG"),
            "R15-06 direct org leaked secret: {acct_secret}"
        );

        // Direct path: organizationName matching email is omitted cleanly (null).
        let oauth_same = json!({
            "emailAddress": "alice@example.com",
            "organizationName": "  ALICE@Example.com "
        });
        let acct_same = claude_account_direct(&dir, Some(&creds), None, Some(&oauth_same)).unwrap();
        assert!(
            acct_same["org"].is_null(),
            "R15-06 org equal to email should be omitted: {acct_same}"
        );

        // Direct path: personal org name containing email is preserved without email masking.
        let oauth_personal = json!({
            "emailAddress": "alice@example.com",
            "organizationName": "alice@example.com's Organization"
        });
        let acct_personal =
            claude_account_direct(&dir, Some(&creds), None, Some(&oauth_personal)).unwrap();
        assert_eq!(acct_personal["org"], "alice@example.com's Organization");

        // Direct path: prefixed unquoted credential keys (`--api-key=`, `_service_token=`, R16-03)
        // MUST be scrubbed BEFORE clipping/emission!
        for (raw_org, forbidden) in [
            ("Acme --api-key=CANARY_ORG_FLAG", "CANARY_ORG_FLAG"),
            ("Acme _service_token=CANARY_ORG_UND", "CANARY_ORG_UND"),
        ] {
            let oauth_pref = json!({
                "emailAddress": "alice@example.com",
                "organizationName": raw_org
            });
            let acct_pref =
                claude_account_direct(&dir, Some(&creds), None, Some(&oauth_pref)).unwrap();
            let org_pref = acct_pref["org"].as_str().unwrap_or("");
            assert!(
                org_pref.contains("Acme") && !org_pref.contains(forbidden),
                "R16-03 direct org leaked prefixed secret {forbidden}: {acct_pref}"
            );
        }

        // CLI path: redacts orgName credentials (including prefixed keys, R16-03) & omits email match!
        for (raw_org, forbidden) in [
            ("Beta password=CANARYCLIORG", "CANARYCLIORG"),
            ("Beta --api-key=CANARY_CLI_FLAG", "CANARY_CLI_FLAG"),
            ("Beta _service_token=CANARY_CLI_UND", "CANARY_CLI_UND"),
        ] {
            let cli_json = json!({
                "loggedIn": true,
                "email": "bob@example.com",
                "orgName": raw_org,
                "subscriptionType": "pro",
                "authMethod": "claude.ai"
            })
            .to_string();
            let cli_secret = parse_claude_account_cli_json(&cli_json, None, None);
            let cli_org = cli_secret["org"].as_str().unwrap_or("");
            assert!(
                cli_org.contains("Beta") && !cli_org.contains(forbidden),
                "R15-06/R16-03 CLI org leaked secret {forbidden}: {cli_secret}"
            );
        }
        let cli_same = parse_claude_account_cli_json(
            r#"{"loggedIn":true,"email":"bob@example.com","orgName":"bob@example.com","subscriptionType":"pro","authMethod":"claude.ai"}"#,
            None,
            None,
        );
        assert!(cli_same["org"].is_null());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_server_anchored_capacity_invocation_scoping_and_freshness() {
        // Fresh verified-empty 0/32 in current invocation -> capacity_verified == true!
        let fresh_empty = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 0/32"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK123",
            ),
        ];
        let s_empty =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&fresh_empty));
        assert_eq!(s_empty["capacity"], "0/32");
        assert_eq!(s_empty["capacity_verified"], true);
        assert_eq!(s_empty["observation"], "verified");
        assert_eq!(s_empty["connectivity_observation"], "verified");
        assert_eq!(s_empty["occupancy_observation"], "verified");

        // R4-05 / Neon R4-01: Old 0/32 followed by Reconnecting -> connectivity is VERIFIED
        // (so real Reconnecting stays actionable with 2-step confirm), while occupancy is UNVERIFIED!
        let stale_reconn = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 0/32"),
            ent(Some(200), "Reconnecting..."),
        ];
        let s_reconn =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&stale_reconn));
        assert_eq!(s_reconn["state"], "Reconnecting");
        assert_eq!(s_reconn["capacity_verified"], false);
        assert_eq!(s_reconn["observation"], "verified");
        assert_eq!(s_reconn["connectivity_observation"], "verified");
        assert_eq!(s_reconn["occupancy_observation"], "unverified");

        // Old 0/32 followed by Reconnected without a new Capacity line -> connectivity verified, occupancy unverified!
        let after_reconn = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 0/32"),
            ent(Some(210), "Reconnected after 10s"),
        ];
        let s_after =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&after_reconn));
        assert_eq!(s_after["state"], "Connected");
        assert_eq!(s_after["capacity_verified"], false);
        assert_eq!(s_after["observation"], "verified");
        assert_eq!(s_after["connectivity_observation"], "verified");
        assert_eq!(s_after["occupancy_observation"], "unverified");

        // Active service with NO status line -> connectivity & occupancy BOTH unverified!
        let no_status = vec![ent(Some(100), "Remote Control server for my-laptop")];
        let s_nostat =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&no_status));
        assert_eq!(s_nostat["state"], Value::Null);
        assert_eq!(s_nostat["observation"], "unverified");
        assert_eq!(s_nostat["connectivity_observation"], "unverified");
        assert_eq!(s_nostat["occupancy_observation"], "unverified");

        // R4-04: Transitional systemd state ("activating") preserved with service_active: null
        let s_act = claude_server_from_entries(None, "activating", None, false, Some(&[]));
        assert_eq!(s_act["service_active"], Value::Null);
        assert_eq!(s_act["service_state"], "activating");
        assert_eq!(s_act["observation"], "unverified");

        // Old 0/32 from a prior invocation before a new server start -> dropped & capacity_verified == false!
        let new_inv = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 0/32"),
            ent(Some(500), "Started claude-remote-control.service."),
            ent(Some(501), "✔ Connected · my-laptop · Ready"),
        ];
        let s_new =
            claude_server_from_entries(Some(true), "running", Some(500), false, Some(&new_inv));
        assert_eq!(s_new["capacity"], Value::Null);
        assert_eq!(s_new["capacity_verified"], false);

        // Anchored capacity & session title spoof rejection
        let lines = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2/32"),
            ent(Some(102), "Investigate Capacity: 0/32 bug\u{202E}"),
            ent(Some(102), "Fix tests"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK123",
            ),
        ];
        let s = claude_server_from_entries(Some(true), "running", Some(100), true, Some(&lines));
        assert_eq!(
            s["capacity"], "2/32",
            "session title must not spoof capacity"
        );
        assert_eq!(s["capacity_verified"], true);
        assert_eq!(
            s["sessions"],
            json!(["Investigate Capacity: 0/32 bug", "Fix tests"])
        );
        assert_eq!(s["link"], "https://claude.ai/code?environment=env_OK123");

        // R5-05: Session titles containing status keywords after Connected + Capacity MUST NOT
        // spoof connectivity state or get dropped from the session list!
        let status_word_titles = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 4/32"),
            ent(Some(102), "Investigate Error handling"),
            ent(Some(102), "Fix Reconnecting loop"),
            ent(Some(102), "Disconnected client retry"),
            ent(Some(102), "Ready for release"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK456",
            ),
        ];
        let s_titles = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            true,
            Some(&status_word_titles),
        );
        assert_eq!(s_titles["state"], "Connected");
        assert_eq!(s_titles["observation"], "verified");
        assert_eq!(s_titles["connectivity_observation"], "verified");
        assert_eq!(s_titles["occupancy_observation"], "verified");
        assert_eq!(s_titles["capacity"], "4/32");
        assert_eq!(s_titles["capacity_verified"], true);
        assert_eq!(
            s_titles["sessions"],
            json!([
                "Investigate Error handling",
                "Fix Reconnecting loop",
                "Disconnected client retry",
                "Ready for release"
            ])
        );

        // R6-07 / Neon R6-N3: Status-shaped session title (`Error: ...`) INSIDE a bounded
        // `Capacity: 1/32 ... Continue coding in ...` block stays Connected & preserves title;
        // genuine `Error: ...` OUTSIDE the block still classifies as Error!
        let bounded_err_title = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 1/32"),
            ent(Some(102), "Error: investigate failed deployment"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK7",
            ),
        ];
        let s_berr = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            true,
            Some(&bounded_err_title),
        );
        assert_eq!(s_berr["state"], "Connected");
        assert_eq!(s_berr["observation"], "verified");
        assert_eq!(s_berr["capacity"], "1/32");
        assert_eq!(s_berr["capacity_verified"], true);
        assert_eq!(
            s_berr["sessions"],
            json!(["Error: investigate failed deployment"])
        );

        let mut err_outside = bounded_err_title.clone();
        err_outside.push(ent(Some(120), "Error: websocket disconnected"));
        let s_oerr =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&err_outside));
        assert_eq!(s_oerr["state"], "Error");
        assert_eq!(s_oerr["observation"], "verified");
        assert_eq!(s_oerr["connectivity_observation"], "verified");
        assert_eq!(s_oerr["capacity_verified"], false);
        assert_eq!(s_oerr["occupancy_observation"], "unverified");

        // R7-06: Two consecutive Capacity blocks in the same invocation where the FIRST block had
        // an `"Error: ..."` title and the SECOND block dropped to `Capacity: 0/32` -> MUST stay
        // Connected with capacity 0/32 & empty sessions!
        let mut two_blocks = bounded_err_title.clone();
        two_blocks.push(ent(Some(110), "Capacity: 0/32"));
        two_blocks.push(ent(
            Some(110),
            "Continue coding in https://claude.ai/code?environment=env_OK7",
        ));
        let s_two =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&two_blocks));
        assert_eq!(s_two["state"], "Connected");
        assert_eq!(s_two["observation"], "verified");
        assert_eq!(s_two["capacity"], "0/32");
        assert_eq!(s_two["capacity_verified"], true);
        assert_eq!(s_two["sessions"], json!([]));

        // R8-06: Session title `"Starting migration"` inside a bounded `Capacity: 2/32` block MUST
        // NOT abandon the block or let `"Error: investigate deployment"` leak as a false Error!
        let migration_blocks = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2/32"),
            ent(Some(102), "Starting migration"),
            ent(Some(102), "Error: investigate deployment"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK8",
            ),
            ent(Some(110), "Capacity: 0/32"),
            ent(
                Some(110),
                "Continue coding in https://claude.ai/code?environment=env_OK8",
            ),
        ];
        let s_mig = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            false,
            Some(&migration_blocks),
        );
        assert_eq!(s_mig["state"], "Connected");
        assert_eq!(s_mig["observation"], "verified");
        assert_eq!(s_mig["capacity"], "0/32");
        assert_eq!(s_mig["capacity_verified"], true);
        assert_eq!(s_mig["sessions"], json!([]));

        // R9-06: Session title `"Continue coding the migration"` inside `Capacity: 2/32` MUST NOT
        // terminate footer discovery early or let `"Error: investigate deployment"` leak as Error!
        let cont_blocks = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2/32"),
            ent(Some(102), "Continue coding the migration"),
            ent(Some(102), "Error: investigate deployment"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK9",
            ),
            ent(Some(110), "Capacity: 0/32"),
            ent(
                Some(110),
                "Continue coding in https://claude.ai/code?environment=env_OK9",
            ),
        ];
        let s_cont =
            claude_server_from_entries(Some(true), "running", Some(100), false, Some(&cont_blocks));
        assert_eq!(s_cont["state"], "Connected");
        assert_eq!(s_cont["observation"], "verified");
        assert_eq!(s_cont["capacity"], "0/32");
        assert_eq!(s_cont["capacity_verified"], true);
        assert_eq!(s_cont["sessions"], json!([]));

        // R9-06 active titles: `"Continue coding the migration"` + `"Error: investigate deployment"` preserved!
        let s_cont_active = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            false,
            Some(&cont_blocks[..6]),
        );
        assert_eq!(s_cont_active["state"], "Connected");
        assert_eq!(s_cont_active["capacity"], "2/32");
        assert_eq!(
            s_cont_active["sessions"],
            json!([
                "Continue coding the migration",
                "Error: investigate deployment"
            ])
        );

        // R10-07: Literal session title `"Capacity: 0/32"` inside a footer-bounded `Capacity: 1/32`
        // block MUST remain protected as a title slot (used == 1, NOT verified 0/32!).
        let cap_in_title = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 1/32"),
            ent(Some(102), "Capacity: 0/32"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK",
            ),
        ];
        let s_cap_title = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            false,
            Some(&cap_in_title),
        );
        assert_eq!(s_cap_title["state"], "Connected");
        assert_eq!(s_cap_title["capacity"], "1/32");
        assert_eq!(s_cap_title["capacity_verified"], true);
        assert_eq!(s_cap_title["sessions"], json!(["Capacity: 0/32"]));
        assert_eq!(
            s_cap_title["link"],
            "https://claude.ai/code?environment=env_OK"
        );

        // R10-07 ambiguous unclosed conflict: unclosed `Capacity: 1/32` followed by `Capacity: 0/32`
        // with NO closing footer -> MUST stay unverified (never verified 0/32)!
        let cap_ambig = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 1/32"),
            ent(Some(102), "Capacity: 0/32"),
        ];
        let s_ambig =
            claude_server_from_entries(Some(true), "running", Some(100), false, Some(&cap_ambig));
        assert_eq!(s_ambig["capacity_verified"], false);
        assert_eq!(s_ambig["occupancy_observation"], "unverified");

        // R11-06: Truncated `Capacity: 2/32` with footer-shaped title + `Capacity: 0/32` title MUST
        // stay ambiguous/unverified (NEVER verified 0/32!) AND MUST NOT emit `env_TITLE` as link!
        let r11_06 = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2/32"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_TITLE",
            ),
            ent(Some(102), "Capacity: 0/32"),
        ];
        let s_r11_06 =
            claude_server_from_entries(Some(true), "running", Some(100), false, Some(&r11_06));
        assert_eq!(s_r11_06["capacity_verified"], false);
        assert_eq!(s_r11_06["occupancy_observation"], "unverified");
        assert!(
            s_r11_06["link"].is_null(),
            "R11-06 footer-shaped title link MUST NOT be emitted: {s_r11_06}"
        );

        // R12-05: Truncated `Capacity: 2/32` with 1 normal title + footer-shaped 2nd title at EOF
        // MUST stay ambiguous/unverified and NEVER extract `env_TITLE` as dashboard link!
        let r12_05 = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2/32"),
            ent(Some(102), "Notes"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_TITLE",
            ),
        ];
        let s_r12_05 =
            claude_server_from_entries(Some(true), "running", Some(100), false, Some(&r12_05));
        assert_eq!(s_r12_05["state"], "Connected");
        assert_eq!(s_r12_05["capacity_verified"], false);
        assert_eq!(s_r12_05["occupancy_observation"], "unverified");
        assert!(
            s_r12_05["link"].is_null(),
            "R12-05 footer-shaped 2nd title at EOF MUST NOT emit link: {s_r12_05}"
        );

        // R13-04 (a): Without invocation filtering, a declared session title starting with
        // `"Remote Control server for "` MUST NOT forge a start boundary that discards `Capacity:`
        // and exposes a footer-shaped title to link extraction (both complete AND truncated)!
        let r13_04_a_full = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2/32"),
            ent(Some(102), "Remote Control server for my-laptop (debug)"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_SPOOF",
            ),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_REAL",
            ),
        ];
        let s_r13_a = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            false,
            Some(&r13_04_a_full),
        );
        assert_eq!(s_r13_a["state"], "Connected");
        assert_eq!(s_r13_a["capacity"], "2/32");
        assert_eq!(s_r13_a["capacity_verified"], true);
        assert_eq!(
            s_r13_a["link"], "https://claude.ai/code?environment=env_REAL",
            "R13-04(a) spoofed start title must not leak env_SPOOF: {s_r13_a}"
        );
        let r13_04_a_trunc = r13_04_a_full[..5].to_vec();
        let s_r13_a_trunc = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            false,
            Some(&r13_04_a_trunc),
        );
        assert_eq!(s_r13_a_trunc["capacity_verified"], false);
        assert!(
            s_r13_a_trunc["link"].is_null(),
            "R13-04(a) truncated spoofed start title must not leak env_SPOOF: {s_r13_a_trunc}"
        );

        // R13-04 & R14-04: `Capacity: 65/65` (> MAX_VERIFIED_CAPACITY=64) MUST NEVER certify as
        // verified and MUST NEVER extract a link (even with a 66th-slot footer!), while a valid
        // `Capacity: 64/64` with a real 65th-slot footer verifies cleanly!
        let mut r13_04_65 = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 65/65"),
        ];
        for n in 1..=64 {
            r13_04_65.push(ent(Some(102), &format!("Session {n}")));
        }
        r13_04_65.push(ent(
            Some(102),
            "Continue coding in https://claude.ai/code?environment=env_TITLE_65",
        ));
        let s_65_trunc =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&r13_04_65));
        assert_eq!(s_65_trunc["capacity_verified"], false);
        assert_eq!(s_65_trunc["occupancy_observation"], "unverified");
        assert!(
            s_65_trunc["link"].is_null(),
            "R13-04(b) 65th footer-shaped title must NOT be treated as daemon footer: {s_65_trunc}"
        );
        r13_04_65.push(ent(
            Some(102),
            "Continue coding in https://claude.ai/code?environment=env_REAL_65",
        ));
        let s_65_full =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&r13_04_65));
        assert_eq!(s_65_full["capacity_verified"], false);
        assert_eq!(s_65_full["occupancy_observation"], "unverified");
        assert!(
            s_65_full["link"].is_null(),
            "R14-04 Capacity > 64 must never extract link: {s_65_full}"
        );

        // Positive control: `Capacity: 64/64` (<= MAX_VERIFIED_CAPACITY) with real 65th-slot footer verifies cleanly!
        let mut r14_04_64 = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 64/64"),
        ];
        for n in 1..=64 {
            r14_04_64.push(ent(Some(102), &format!("Session {n}")));
        }
        r14_04_64.push(ent(
            Some(102),
            "Continue coding in https://claude.ai/code?environment=env_REAL_64",
        ));
        let s_64_ok =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&r14_04_64));
        assert_eq!(s_64_ok["capacity"], "64/64");
        assert_eq!(s_64_ok["capacity_verified"], true);
        assert_eq!(
            s_64_ok["link"],
            "https://claude.ai/code?environment=env_REAL_64"
        );
        assert_eq!(s_64_ok["sessions"].as_array().unwrap().len(), 64);

        // R14-04: Truncated 80-session tail attack (real `Capacity:` header clipped off index -1,
        // leaving orphaned title lines mimicking `Connected` + `Capacity: 0/32` + dashboard footer)
        // MUST fail closed (`capacity_verified = false`, `link = null`)!
        let mut r14_trunc_80: Vec<JournalEntry> = (1..=76)
            .map(|n| ent(Some(102), &format!("Orphaned title {n}")))
            .collect();
        r14_trunc_80.push(ent(Some(102), "✔ Connected · my-laptop · Ready"));
        r14_trunc_80.push(ent(Some(102), "Capacity: 0/32"));
        r14_trunc_80.push(ent(
            Some(102),
            "Continue coding in https://claude.ai/code?environment=env_SPOOF_80",
        ));
        r14_trunc_80.push(ent(
            Some(102),
            "Continue coding in https://claude.ai/code?environment=env_REAL_80",
        ));
        let s_trunc_80 = claude_server_from_entries_with_truncation(
            Some(true),
            "running",
            Some(100),
            true,
            Some(&r14_trunc_80),
            true,
        );
        assert_eq!(s_trunc_80["capacity_verified"], false);
        assert_eq!(s_trunc_80["occupancy_observation"], "unverified");
        assert!(
            s_trunc_80["link"].is_null(),
            "R14-04 truncated tail danger zone MUST NOT emit spoofed link: {s_trunc_80}"
        );

        // R15-04: 200 raw timestamped `journalctl` records including an empty timestamped record
        // yield 199 filtered entries (`entries.len() < 200`), yet `raw_record_count == 200` MUST
        // still activate `TRUNCATION_DANGER_ZONE` and block spoofed leading records!
        let mut raw_200 = String::new();
        raw_200.push_str("102.000001 h claude[1]: ✔ Connected · my-laptop · Ready\n");
        raw_200.push_str("102.000002 h claude[1]: Capacity: 0/32\n");
        raw_200.push_str(
            "102.000003 h claude[1]: Continue coding in https://claude.ai/code?environment=env_EMPTY_TRUNC\n",
        );
        raw_200.push_str("102.000004 h claude[1]: \n"); // empty timestamped record discarded by filter!
        for n in 5..=CLAUDE_JOURNAL_TAIL_LIMIT {
            raw_200.push_str(&format!("102.{n:06} h claude[1]: Heartbeat ok {n}\n"));
        }
        let (parsed_199, raw_count_200) =
            crate::system::parse_journal_records_with_raw_count(&raw_200);
        assert_eq!(parsed_199.len(), CLAUDE_JOURNAL_TAIL_LIMIT - 1);
        assert_eq!(raw_count_200, CLAUDE_JOURNAL_TAIL_LIMIT);
        let s_r15_04 = claude_server_from_entries_with_truncation(
            Some(true),
            "running",
            Some(100),
            true,
            Some(&parsed_199),
            raw_count_200 >= CLAUDE_JOURNAL_TAIL_LIMIT,
        );
        assert_eq!(s_r15_04["capacity_verified"], false);
        assert_eq!(s_r15_04["occupancy_observation"], "unverified");
        assert!(
            s_r15_04["link"].is_null(),
            "R15-04 pre-filter raw_record_count == 200 MUST block spoofed leading link: {s_r15_04}"
        );

        // R13-04 (c): Absurd declared count > MAX_DECLARED_CAPACITY (1024) stays unverified and drops following links.
        let r13_04_huge = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 2000/2000"),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_HUGE_SPOOF",
            ),
        ];
        let s_huge =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&r13_04_huge));
        assert_eq!(s_huge["capacity_verified"], false);
        assert!(s_huge["link"].is_null());

        // R11-04: Multiline journal records parsed by `parse_journal_records` preserve indentation
        // and redact YAML/folded multiline secrets intact before flattening to titles!
        let raw_journal = concat!(
            "100.000001 h claude[1]: Remote Control server for my-laptop\n",
            "101.000001 h claude[1]: ✔ Connected · my-laptop · Ready\n",
            "102.000001 h claude[1]: Capacity: 4/32\n",
            "102.000002 h claude[1]: c51 password: # note\n  CANARY_YAML_COMMENT\n",
            "102.000003 h claude[1]: c64 password: first\n  CANARY_TAIL\n",
            "102.000004 h claude[1]: c65 password: # note\n# another note\n  CANARY_BODY\n",
            "102.000005 h claude[1]: c66 Authorization: Bearer\r\n CANARY_FOLD\n",
            "102.000006 h claude[1]: Continue coding in https://claude.ai/code?environment=env_ML\n",
        );
        let parsed_ml = crate::system::parse_journal_records(raw_journal);
        let s_ml =
            claude_server_from_entries(Some(true), "running", Some(100), true, Some(&parsed_ml));
        assert_eq!(s_ml["state"], "Connected");
        assert_eq!(s_ml["capacity"], "4/32");
        let titles_str = s_ml["sessions"].to_string();
        for tag in ["c51", "c64", "c65", "c66"] {
            assert!(
                titles_str.contains(tag),
                "R11-04 benign tag {tag} missing from {titles_str}"
            );
        }
        for secret in [
            "CANARY_YAML_COMMENT",
            "CANARY_TAIL",
            "CANARY_BODY",
            "CANARY_FOLD",
        ] {
            assert!(
                !titles_str.contains(secret),
                "R11-04 multiline journal secret {secret} leaked into {titles_str}"
            );
        }

        // R10-04: Link inside a session title is NEVER extracted as dashboard link, and extra query
        // params (`&token=CANARY_QUERY`) on footer links are strictly rejected!
        let title_link_entries = vec![
            ent(Some(100), "Remote Control server for my-laptop"),
            ent(Some(101), "✔ Connected · my-laptop · Ready"),
            ent(Some(102), "Capacity: 1/32"),
            ent(
                Some(102),
                "Review https://claude.ai/code?environment=env_TITLE_SPOOF",
            ),
            ent(
                Some(102),
                "Continue coding in https://claude.ai/code?environment=env_OK&token=CANARY_QUERY",
            ),
        ];
        let s_link = claude_server_from_entries(
            Some(true),
            "running",
            Some(100),
            false,
            Some(&title_link_entries),
        );
        assert!(
            s_link["link"].is_null(),
            "title link and query-param link must both be rejected: {s_link}"
        );

        // Malformed / spoofed / extra-query-param links rejected (R10-04)
        for bad in [
            "https://attacker.com@claude.ai/code?environment=env_1",
            "https://claude.ai:8443/code?environment=env_1",
            "https://claude.ai/code?environment=env_1@evil.com",
            "https://claude.ai/code?environment=env_1\\evil",
            "https://claude.ai/code?environment=",
            "https://claude.ai.evil.com/code?environment=env_1",
            "https://claude.ai/code?environment=env_OK&token=CANARY_QUERY",
            "https://claude.ai/code?environment=env_OK&code=secret",
        ] {
            assert_eq!(validate_claude_env_url(bad), None, "must reject {bad:?}");
        }

        // Malformed capacities rejected
        for bad in [
            "Capacity: 0/32 extra",
            "foo Capacity: 0/32",
            "Capacity: 5/2",
            "Capacity: 0/0",
            "Capacity: x/32",
        ] {
            assert_eq!(parse_anchored_capacity(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn claude_drops_preserves_total_count_and_longest_outage_past_200_cap() {
        let midnight = 1_763_596_800i64;
        let mut acc = ClaudeDropsAcc::default();
        acc.fold_line(
            &format!(
                "{}.000 host claude[1]: Reconnected after 10m",
                midnight + 60
            ),
            midnight,
        );
        for i in 1..=200i64 {
            acc.fold_line(
                &format!(
                    "{}.000 host claude[1]: Reconnected after 4s",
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

        let mut acc2 = ClaudeDropsAcc::from_state(&saved);
        acc2.fold_line(
            &format!(
                "{}.000 host claude[1]: Reconnected after 2s",
                midnight + 999
            ),
            midnight,
        );
        let out2 = acc2.to_output();
        assert_eq!(out2["drops_today"].as_array().unwrap().len(), 200);
        assert_eq!(out2["drops_count_today"], 202);
        assert_eq!(out2["longest_drop_sec_today"], 600);
    }

    #[test]
    fn claude_account_cli_only_applies_local_tier_to_matching_email() {
        let creds_a = ClaudeCreds {
            access_token: None,
            has_access_token: true,
            expires_at: None,
            scopes: vec!["user:inference".into()],
            subscription_type: Some("max".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
        };
        let oauth_a = json!({ "emailAddress": "alice@example.com" });

        // Account B via CLI fallback must NOT inherit Account A's 20x tier ("ultra")!
        let cli_b = json!({
            "loggedIn": true,
            "email": "bob@example.com",
            "subscriptionType": "max",
            "authMethod": "claude.ai"
        })
        .to_string();
        let parsed_b = parse_claude_account_cli_json(&cli_b, Some(&creds_a), Some(&oauth_a));
        assert_eq!(parsed_b["email"], "bob@example.com");
        assert_eq!(
            parsed_b["plan"], "max",
            "must not upgrade Bob using Alice's 20x tier"
        );

        // Matching email (case-insensitive) DOES inherit the tier
        let cli_a = json!({
            "loggedIn": true,
            "email": "Alice@Example.com",
            "subscriptionType": "max",
            "authMethod": "claude.ai"
        })
        .to_string();
        let parsed_a = parse_claude_account_cli_json(&cli_a, Some(&creds_a), Some(&oauth_a));
        assert_eq!(parsed_a["plan"], "ultra");

        // R6-04: Malformed CLI JSON (missing or non-boolean loggedIn, or non-object) MUST be
        // `observation: "unavailable"`, NEVER verified sign-out!
        for bad in [
            "{}",
            r#"{"loggedIn":"true"}"#,
            r#"{"loggedIn":null}"#,
            "[]",
            "null",
        ] {
            let parsed_bad = parse_claude_account_cli_json(bad, Some(&creds_a), Some(&oauth_a));
            assert_eq!(parsed_bad["logged_in"], false);
            assert_eq!(
                parsed_bad["observation"], "unavailable",
                "malformed {bad} must NOT produce verified sign-out: {parsed_bad}"
            );
            assert!(parsed_bad.get("error").is_some());
        }
        let explicit_out = parse_claude_account_cli_json(r#"{"loggedIn":false}"#, None, None);
        assert_eq!(explicit_out["logged_in"], false);
        assert_eq!(explicit_out["observation"], "verified");
        assert!(explicit_out.get("error").is_none());
    }

    #[test]
    fn claude_sessions_reports_verified_unavailable_and_unverified_states() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_test_dir("au-claude-sess-obs");
        let pids = HashSet::new();

        // 1) Missing `.claude/sessions` -> legitimate 0 verified sessions
        let s_missing = claude_sessions(&dir, &pids);
        assert_eq!(s_missing["total"], 0);
        assert_eq!(s_missing["observation"], "verified");

        // 2) `.claude/sessions` is a regular file (NotADirectory) -> unavailable!
        fs::create_dir_all(dir.join(".claude")).unwrap();
        let sess_path = dir.join(".claude/sessions");
        fs::write(&sess_path, "not a dir").unwrap();
        let s_notdir = claude_sessions(&dir, &pids);
        assert_eq!(s_notdir["observation"], "unavailable");
        fs::remove_file(&sess_path).unwrap();

        // 3) Unreadable directory (chmod 0o000, non-root) -> unavailable!
        fs::create_dir_all(&sess_path).unwrap();
        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } != 0 {
            fs::set_permissions(&sess_path, fs::Permissions::from_mode(0o000)).unwrap();
            let s_denied = claude_sessions(&dir, &pids);
            fs::set_permissions(&sess_path, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(s_denied["observation"], "unavailable");
        }

        // 4) Unreadable/corrupt `.json` file inside sessions dir -> unverified!
        fs::write(sess_path.join("broken.json"), "{not-valid-json").unwrap();
        let s_corrupt = claude_sessions(&dir, &pids);
        assert_eq!(s_corrupt["observation"], "unverified");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_weekly_limits() {
        let r = json!({
            "five_hour": null,
            "seven_day": { "utilization": 32.0, "resets_at": "2026-11-05T14:00:00Z" },
            "seven_day_sonnet": { "utilization": 0.0, "resets_at": null },
            "limits": [
                { "kind": "weekly_scoped", "percent": 0.0, "resets_at": "2026-11-05T14:00:00Z",
                  "scope": { "model": { "display_name": "Fable" } } },
                { "kind": "weekly_scoped", "percent": 5.0, "resets_at": null,
                  "scope": { "model": { "display_name": "Sonnet" } } },
                { "kind": "other", "percent": 9.0, "scope": { "model": { "display_name": "Ignored" } } },
            ],
        });
        let w = claude_windows(&r);
        let labels: Vec<_> = w.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels, ["Weekly", "Weekly · Sonnet", "Weekly · Fable"]);
        assert_eq!(w[2].pct, 0.0);
        assert!(w[2].resets_at.is_some());

        // R13-05: Credentials inside scoped quota window names MUST be redacted BEFORE clipping!
        let r_sec = json!({
            "limits": [
                { "kind": "weekly_scoped", "percent": 15.0, "resets_at": null,
                  "scope": { "model": { "display_name": "Pro token=TEST_OTHER" } } },
            ],
        });
        let w_sec = claude_windows(&r_sec);
        assert_eq!(w_sec.len(), 1);
        assert!(
            !w_sec[0].label.contains("TEST_OTHER") && w_sec[0].label.contains("Pro"),
            "R13-05 credential leaked in Claude window label: {:?}",
            w_sec[0].label
        );
        // R14-05: Strict 3-letter uppercase ISO-4217 currency allowlist (rejects arbitrary 8-char tokens!).
        assert_eq!(allowlisted_iso_currency("usd"), Some("USD"));
        assert_eq!(allowlisted_iso_currency("EUR"), Some("EUR"));
        assert_eq!(allowlisted_iso_currency("CANARYXX"), None);
        assert_eq!(allowlisted_iso_currency("US"), None);
        assert_eq!(allowlisted_iso_currency("USD1"), None);
    }
}
