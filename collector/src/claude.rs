//! Claude Code account, zeroized credentials and live usage limits.

use crate::cache::{read_bytes_capped, with_last_good, AccountIdentity, MAX_CACHE_FILE_BYTES};
use crate::claude_renewal::{renew, Renewal};
use crate::part::{attach_capped_window_meta, cap_usage_windows, ObservationState, UsageWindow};
use crate::system::{http_agent, is_offline, now, parse_iso, run, sanitize_text, tool, trace};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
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

// Older logins may lack an organization ID. Never silently downgrade a malformed
// ID to an email-only cache key, or reuse an email's limits across organizations.
fn claude_org_key(email: &Value, org: &Value) -> Result<Option<String>, ()> {
    if org.is_null() {
        return Ok(None);
    }
    let email = email.as_str().ok_or(())?.trim().to_ascii_lowercase();
    let org = org.as_str().ok_or(())?.trim();
    AccountIdentity::email(&email).ok_or(())?;
    AccountIdentity::id(org).ok_or(())?;
    AccountIdentity::fingerprint("claude", &(email, org)).map(Some)
}

/// Whether the local OAuth login still belongs to the account a reading was requested for.
pub fn same_claude_account(oauth_account: Option<&Value>, active: &Value) -> bool {
    let Some(a) = oauth_account else {
        return false;
    };
    let same_email = matches!(
        (a["emailAddress"].as_str(), active["email"].as_str()),
        (Some(x), Some(y)) if x.trim().eq_ignore_ascii_case(y.trim())
    );
    same_email
        && claude_org_key(&a["emailAddress"], &a["organizationUuid"])
            .is_ok_and(|id| id.as_deref() == active["account_id"].as_str())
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
    let org_key = claude_org_key(&email_val, &acct["organizationUuid"]).ok()?;
    Some(json!({
        "logged_in": true,
        "account_id": org_key,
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
        ("max", Some("default_claude_max_20x" | "max_20x")) => "ultra".into(),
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
    let org_key = if logged_in && d["authMethod"] == "claude.ai" {
        let Ok(key) = claude_org_key(&d["email"], &d["orgId"]) else {
            return invalid();
        };
        key
    } else {
        None
    };
    let same_oauth_acct = matches!(
        (cli_email, oauth_email),
        (Some(ce), Some(oe)) if ce.eq_ignore_ascii_case(oe)
    ) && oauth_account.is_some_and(|a| {
        claude_org_key(&a["emailAddress"], &a["organizationUuid"]).as_ref() == Ok(&org_key)
    });
    let email_val = clean_opt_str(&d["email"], 256);
    let org_val = sanitize_org_name(&d["orgName"], email_val.as_str(), 128);
    json!({
        "logged_in": logged_in,
        "account_id": org_key,
        "email": email_val,
        "plan": match d["subscriptionType"].as_str() {
            Some(sub) => {
                let tier = if let Some(tier) = d["planTier"].as_str() {
                    Some(tier)
                } else if same_oauth_acct {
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
    let key =
        oauth_account.and_then(|a| claude_org_key(&a["emailAddress"], &a["organizationUuid"]).ok());
    if key.as_ref().map(|id| id.as_deref()) != Some(active_account["account_id"].as_str()) {
        return json!({ "error": "Active Claude organization does not match local OAuth credentials" });
    }

    let Some(creds) = creds else {
        return json!({ "error": "Not signed in to Claude Code" });
    };
    let Some(token) = creds.access_token() else {
        return json!({ "error": "Not signed in to Claude Code" });
    };
    // Keep the renewal and retry within the widget's refresh budget.
    let deadline = Instant::now() + Duration::from_secs(20);
    let v = match claude_usage_live(creds, token, deadline) {
        Err(LoginExpired) => match renew(token, active_account, deadline) {
            Renewal::Retry(fresh) => fresh
                .access_token()
                .ok_or(LoginExpired)
                .and_then(|t| claude_usage_live(&fresh, t, deadline)),
            // Never include the previous account's cached limits.
            Renewal::Changed => {
                return json!({ "error": "Claude account changed. Refresh to check its limits." })
            }
            Renewal::Unavailable => Err(LoginExpired),
        },
        other => other,
    }
    .unwrap_or_else(|LoginExpired| {
        json!({ "error": "Could not renew the Claude login. Retry in a minute. If this continues, run `claude` in a terminal." })
    });
    let ok = v.get("windows").is_some();
    let acct = AccountIdentity::from_account_value(active_account);
    with_last_good("claude-usage-last.json", v, ok, acct.as_ref())
}

/// The access token has expired or the server rejected it (HTTP 401).
struct LoginExpired;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// Test builds may send made-up fixture tokens to a loopback server. Release builds cannot.
fn usage_endpoint(_token: &str) -> (String, bool) {
    #[cfg(feature = "test-endpoints")]
    if let Ok(url) = std::env::var("AGENT_USAGE_CLAUDE_URL") {
        if url.starts_with("http://127.0.0.1:") && _token.starts_with("fake-claude-") {
            return (url, false);
        }
    }
    (USAGE_URL.to_string(), true)
}

fn claude_usage_live(
    creds: &ClaudeCreds,
    token: &str,
    deadline: Instant,
) -> Result<Value, LoginExpired> {
    if is_offline() {
        return Ok(json!({ "error": "offline (AGENT_USAGE_OFFLINE)" }));
    }
    if creds.expires_at.is_some_and(|ms| ms / 1000 <= now()) {
        return Err(LoginExpired);
    }
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .clamp(Duration::from_millis(1), Duration::from_secs(8));
    let (url, https_only) = usage_endpoint(token);
    let auth = Zeroizing::new(format!("Bearer {token}"));
    let resp = http_agent(https_only)
        .get(&url)
        .set("Authorization", auth.as_str())
        .set("anthropic-beta", "oauth-2025-04-20")
        .set("User-Agent", "agent-usage/0.1")
        .timeout(timeout)
        .call();
    trace("claude usage: response");
    if matches!(resp, Err(ureq::Error::Status(401, _))) {
        return Err(LoginExpired);
    }
    Ok(parse_usage_response(resp))
}

fn parse_usage_response(resp: Result<ureq::Response, ureq::Error>) -> Value {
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
        Err(ureq::Error::Status(403, _)) => {
            return json!({ "error": "Claude rejected usage access for this account (HTTP 403)." })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;
    use std::fs;
    use std::time::Instant;

    #[test]
    fn cli_plan_tier_is_authoritative() {
        let account = parse_claude_account_cli_json(
            r#"{"loggedIn":true,"subscriptionType":"max","planTier":"max_20x"}"#,
            None,
            None,
        );
        assert_eq!(account["plan"], "ultra");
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
    fn same_email_different_claude_organizations_never_share_limits() {
        let oauth = json!({"emailAddress":"alice@example.com","organizationUuid":"private-org-a"});
        let parse = |org: &str| {
            parse_claude_account_cli_json(&json!({
            "loggedIn": true, "authMethod": "claude.ai", "email": "Alice@example.com", "orgId":org
        }).to_string(), None, Some(&oauth))
        };
        let a = parse("private-org-a");
        let b = parse("private-org-b");
        assert_eq!(
            a["account_id"],
            claude_org_key(&oauth["emailAddress"], &oauth["organizationUuid"])
                .unwrap()
                .unwrap()
        );
        assert_ne!(a["account_id"], b["account_id"]);
        assert!(!a.to_string().contains("private-org"));
        assert_eq!(parse("bad id")["observation"], "unavailable");
        let usage = claude_usage_for_account(None, Some(&oauth), &b, true);
        assert!(usage["error"].as_str().unwrap().contains("organization"));
        assert!(usage.get("stale").is_none());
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
