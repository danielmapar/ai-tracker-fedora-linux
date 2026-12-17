//! Gemini (Google Antigravity CLI) credentials, zeroized token handling, and account state.

use crate::cache::AccountIdentity;
use crate::part::{account_identity_key, ObservationState};
use crate::system::{env_on, parse_iso, run_timeout, sanitize_text, trace, TIMEOUT};
use serde::de::{self, Deserializer, Visitor};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt;
use std::path::Path;
use std::time::Instant;
use zeroize::Zeroizing;

const GEMINI_KEYRING_SERVICE: &str = "gemini";
const GEMINI_KEYRING_USER_LEGACY: &str = "antigravity";
const GEMINI_KEYRING_USER_UNIFIED: &str = "antigravity-unified";
const GEMINI_UNIFIED_SESSION_FLAG: &str = ".gemini/antigravity-unified-session";

pub enum GeminiCreds {
    ApiKey,
    SignedOut,
    Unavailable {
        reason: &'static str,
    },
    OAuth {
        email: Option<String>,
        auth_method: String,
        /// Account track (`X-Aicode-Account-Track`: `"consumer"` or `"business"`) required by
        /// Cloud Code for unified Antigravity OAuth sessions; `None` for legacy logins.
        account_track: Option<&'static str>,
        expiry: Option<i64>,
        // Presence only. AGY owns the refresh credential and rotates it itself.
        can_refresh: bool,
        /// Kept in zeroizing memory ONLY when live quota checks are enabled; never logged or written.
        access_token: Option<Zeroizing<String>>,
    },
}

impl fmt::Debug for GeminiCreds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GeminiCreds::ApiKey => f.write_str("GeminiCreds::ApiKey"),
            GeminiCreds::SignedOut => f.write_str("GeminiCreds::SignedOut"),
            GeminiCreds::Unavailable { reason } => f
                .debug_struct("GeminiCreds::Unavailable")
                .field("reason", reason)
                .finish(),
            GeminiCreds::OAuth {
                email,
                auth_method,
                account_track,
                expiry,
                access_token,
                ..
            } => f
                .debug_struct("GeminiCreds::OAuth")
                .field("email", email)
                .field("auth_method", auth_method)
                .field("account_track", account_track)
                .field("expiry", expiry)
                .field("access_token", &access_token.as_ref().map(|_| "<redacted>"))
                .finish(),
        }
    }
}

/// Deserialize an optional string directly into `Option<Zeroizing<String>>` so the secret buffer
/// is zeroized on drop and never retained in an untyped `serde_json::Value`.
fn de_opt_zeroizing_string<'de, D>(de: D) -> Result<Option<Zeroizing<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptZeroizingVisitor;
    impl<'de> Visitor<'de> for OptZeroizingVisitor {
        type Value = Option<Zeroizing<String>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional string")
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Zeroizing::new(v.to_string())))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Zeroizing::new(v)))
        }
        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }
    }
    de.deserialize_option(OptZeroizingVisitor)
}

/// Inspect whether a secret string field (such as `refresh_token`) is non-empty WITHOUT retaining
/// the secret in heap memory (any owned string from escape decoding is immediately zeroized).
fn de_nonempty_secret_present<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct PresentVisitor;
    impl<'de> Visitor<'de> for PresentVisitor {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional secret string")
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(!v.is_empty())
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            let z = Zeroizing::new(v);
            Ok(!z.is_empty())
        }
        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }
    }
    de.deserialize_option(PresentVisitor)
}

#[derive(Deserialize)]
struct RawGeminiToken {
    #[serde(default, deserialize_with = "de_opt_zeroizing_string")]
    access_token: Option<Zeroizing<String>>,
    #[serde(default, deserialize_with = "de_nonempty_secret_present")]
    refresh_token: bool,
    #[serde(default)]
    expiry: Option<String>,
}

#[derive(Deserialize)]
struct RawGeminiCreds {
    #[serde(default)]
    token: Option<RawGeminiToken>,
    #[serde(default)]
    id_token_email: Option<String>,
    #[serde(default)]
    auth_method: Option<String>,
    #[serde(default)]
    unified: Option<bool>,
}

fn resolve_account_track(raw_auth_method: Option<&str>, is_unified: bool) -> Option<&'static str> {
    if !is_unified {
        return None;
    }
    match raw_auth_method.unwrap_or("").trim() {
        "business" | "enterprise" => Some("business"),
        _ => Some("consumer"),
    }
}

/// Parse raw keyring JSON directly into minimal typed zeroizing structures (never `serde_json::Value`).
#[cfg(test)]
pub(crate) fn parse_gemini_creds_json(raw: &str, with_token: bool) -> GeminiCreds {
    parse_gemini_creds_json_with_slot(raw, with_token, false)
}

fn parse_gemini_creds_json_with_slot(
    raw: &str,
    with_token: bool,
    unified_slot: bool,
) -> GeminiCreds {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return GeminiCreds::SignedOut;
    }
    let Ok(d) = serde_json::from_str::<RawGeminiCreds>(trimmed) else {
        return GeminiCreds::Unavailable {
            reason: "Keyring credential entry is unreadable",
        };
    };
    let Some(tok) = d.token else {
        return GeminiCreds::SignedOut;
    };
    let has_access = tok.access_token.as_deref().is_some_and(|s| !s.is_empty());
    let has_refresh = tok.refresh_token;
    if !has_access && !has_refresh {
        return GeminiCreds::SignedOut;
    }
    let access_token = if with_token && has_access {
        tok.access_token
    } else {
        None
    };
    let expiry = tok.expiry.as_deref().and_then(parse_iso);
    let email = d
        .id_token_email
        .as_deref()
        .map(|s| sanitize_text(s, 256))
        .filter(|s| !s.is_empty());
    let is_unified = unified_slot || d.unified == Some(true);
    let account_track = resolve_account_track(d.auth_method.as_deref(), is_unified);
    let auth_method = match d.auth_method.as_deref().unwrap_or("") {
        "consumer" | "" => "google".into(),
        "business" | "enterprise" => "enterprise".into(),
        "adc" => "adc".into(),
        other => {
            let cleaned = sanitize_text(other, 64);
            if cleaned.is_empty() {
                "google".into()
            } else {
                cleaned
            }
        }
    };
    GeminiCreds::OAuth {
        email,
        auth_method,
        account_track,
        expiry,
        can_refresh: has_refresh,
        access_token,
    }
}

fn has_unified_session_flag(home: &Path) -> bool {
    std::fs::symlink_metadata(home.join(GEMINI_UNIFIED_SESSION_FLAG))
        .is_ok_and(|md| md.file_type().is_file())
}

fn lookup_gemini_keyring_user(username: &str, with_token: bool, deadline: Instant) -> GeminiCreds {
    let res = run_timeout(
        &[
            "secret-tool",
            "lookup",
            "service",
            GEMINI_KEYRING_SERVICE,
            "username",
            username,
        ],
        deadline.saturating_duration_since(Instant::now()),
    );
    let Some((code, raw_out)) = res else {
        return GeminiCreds::Unavailable {
            reason: "Keyring lookup timed out or unavailable",
        };
    };
    let out = Zeroizing::new(raw_out);
    if code == 1 && out.trim().is_empty() {
        return GeminiCreds::SignedOut;
    }
    if code != 0 {
        return GeminiCreds::Unavailable {
            reason: "Keyring lookup failed",
        };
    }
    parse_gemini_creds_json_with_slot(
        out.as_str(),
        with_token,
        username == GEMINI_KEYRING_USER_UNIFIED,
    )
}

fn load_gemini_creds_with<F>(
    home: &Path,
    settings: Option<&Value>,
    with_token: bool,
    mut lookup: F,
) -> GeminiCreds
where
    F: FnMut(&str, bool) -> GeminiCreds,
{
    if settings.and_then(|s| s["modelProvider"].as_str()) == Some("gemini")
        && env_on("GEMINI_API_KEY")
    {
        return GeminiCreds::ApiKey;
    }
    if has_unified_session_flag(home) {
        let creds = lookup(GEMINI_KEYRING_USER_UNIFIED, with_token);
        trace("gemini keyring (unified): done");
        return creds;
    }
    let legacy = lookup(GEMINI_KEYRING_USER_LEGACY, with_token);
    if matches!(legacy, GeminiCreds::SignedOut) {
        let unified = lookup(GEMINI_KEYRING_USER_UNIFIED, with_token);
        trace("gemini keyring (unified fallback): done");
        return unified;
    }
    trace("gemini keyring: done");
    legacy
}

/// Load Gemini credentials from API key env or keyring, distinguishing verified sign-out
/// (item not present) from keyring/lookup unavailability.
///
/// Mirrors Antigravity CLI's slotted keyring storage: when `~/.gemini/antigravity-unified-session`
/// is present, queries only the unified slot (`username=antigravity-unified`); otherwise queries
/// the legacy slot (`username=antigravity`) and falls back to `antigravity-unified` if absent.
pub fn load_gemini_creds(home: &Path, settings: Option<&Value>, with_token: bool) -> GeminiCreds {
    load_until(home, settings, with_token, Instant::now() + TIMEOUT)
}

pub(super) fn load_until(
    home: &Path,
    settings: Option<&Value>,
    with_token: bool,
    deadline: Instant,
) -> GeminiCreds {
    load_gemini_creds_with(home, settings, with_token, |user, keep| {
        lookup_gemini_keyring_user(user, keep, deadline)
    })
}

// The same Google email can have different personal and managed quotas.
// Use one identity for renewal, cached plans, placeholders and live limits.
pub(super) fn oauth_key(creds: &GeminiCreds) -> Option<String> {
    let GeminiCreds::OAuth {
        email: Some(email),
        auth_method,
        account_track,
        ..
    } = creds
    else {
        return None;
    };
    AccountIdentity::email(email)?;
    AccountIdentity::fingerprint(
        "agy",
        &(
            email.trim().to_ascii_lowercase(),
            auth_method,
            account_track,
        ),
    )
    .ok()
}

pub fn gemini_account(creds: &GeminiCreds, last_snap: Option<&Value>) -> Value {
    match creds {
        GeminiCreds::ApiKey => json!({
            "logged_in": true,
            "email": Value::Null,
            "plan": Value::Null,
            "auth_method": "apikey",
            "observation": ObservationState::Verified,
        }),
        GeminiCreds::SignedOut => json!({
            "logged_in": false,
            "observation": ObservationState::Verified,
        }),
        GeminiCreds::Unavailable { reason } => json!({
            "logged_in": false,
            "observation": ObservationState::Unavailable,
            "error": reason,
        }),
        GeminiCreds::OAuth {
            email, auth_method, ..
        } => {
            let account_id = oauth_key(creds);
            let plan = account_id.as_ref().and_then(|id| {
                let want_key = format!("id:{id}");
                last_snap
                    .filter(|p| {
                        account_identity_key(&p["gemini"]["account"]).as_deref()
                            == Some(want_key.as_str())
                    })
                    .and_then(|p| p["gemini"]["account"]["plan"].as_str())
                    .map(|s| sanitize_text(s, 64))
                    .filter(|s| !s.is_empty())
            });
            json!({
                "logged_in": true,
                "email": email,
                "account_id": account_id,
                "plan": plan,
                "auth_method": auth_method,
                "observation": ObservationState::Verified,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_creds_debug_redacts_access_token_and_drops_refresh_token() {
        let raw = json!({
            "id_token_email": "g@example.com",
            "auth_method": "consumer",
            "token": {
                "access_token": "ya29.super-secret-oauth-token",
                "refresh_token": "1//super-secret-refresh-token",
                "expiry": "2027-01-01T00:00:00Z"
            }
        })
        .to_string();

        let creds = parse_gemini_creds_json(&raw, true);
        let dbg = format!("{creds:?}");
        assert!(
            !dbg.contains("ya29.super-secret-oauth-token"),
            "access token leaked in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("1//super-secret-refresh-token"),
            "refresh token leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("<redacted>"), "{dbg}");

        // Refresh-only entry still counts as signed in without retaining token
        let refresh_only = json!({
            "id_token_email": "r@example.com",
            "token": { "refresh_token": "1//only-refresh" }
        })
        .to_string();
        match parse_gemini_creds_json(&refresh_only, true) {
            GeminiCreds::OAuth {
                email,
                access_token,
                ..
            } => {
                assert_eq!(email.as_deref(), Some("r@example.com"));
                assert!(access_token.is_none());
            }
            other => panic!("expected OAuth, got {other:?}"),
        }

        // Empty tokens -> SignedOut
        let empty = json!({ "token": { "access_token": "", "refresh_token": "" } }).to_string();
        assert!(matches!(
            parse_gemini_creds_json(&empty, true),
            GeminiCreds::SignedOut
        ));

        // Corrupt JSON -> Unavailable
        assert!(matches!(
            parse_gemini_creds_json("{broken", true),
            GeminiCreds::Unavailable { .. }
        ));
    }

    #[test]
    fn gemini_account_distinguishes_signed_out_vs_unavailable_and_isolates_plan() {
        let mut prev = json!({
            "gemini": {
                "account": { "logged_in": true, "email": "alice@example.com", "plan": "ultra", "auth_method": "google" }
            }
        });
        let unavail = gemini_account(
            &GeminiCreds::Unavailable {
                reason: "Keyring lookup failed",
            },
            Some(&prev),
        );
        assert_eq!(unavail["logged_in"], false);
        assert_eq!(unavail["observation"], "unavailable");
        assert!(unavail["error"].as_str().unwrap().contains("Keyring"));

        let signed_out = gemini_account(&GeminiCreds::SignedOut, Some(&prev));
        assert_eq!(signed_out["logged_in"], false);
        assert_eq!(signed_out["observation"], "verified");
        assert!(signed_out.get("error").is_none());

        let bob = GeminiCreds::OAuth {
            email: Some("bob@example.com".into()),
            auth_method: "google".into(),
            account_track: None,
            expiry: None,
            can_refresh: false,
            access_token: None,
        };
        let bob_acct = gemini_account(&bob, Some(&prev));
        assert_eq!(
            bob_acct["plan"],
            Value::Null,
            "must not copy Alice's plan to Bob"
        );

        let alice = GeminiCreds::OAuth {
            email: Some("alice@example.com".into()),
            auth_method: "google".into(),
            account_track: None,
            expiry: None,
            can_refresh: false,
            access_token: None,
        };
        assert!(gemini_account(&alice, Some(&prev))["plan"].is_null());
        prev["gemini"]["account"]["account_id"] = json!(oauth_key(&alice));
        let alice_acct = gemini_account(&alice, Some(&prev));
        assert_eq!(alice_acct["plan"], "ultra");
    }

    #[test]
    fn gemini_unified_slot_and_account_track_resolution() {
        use crate::cache::unique_test_dir;
        use std::fs;
        use std::os::unix::fs::symlink;

        let consumer_unified = json!({
            "id_token_email": "uni@example.com",
            "auth_method": "consumer",
            "unified": true,
            "token": { "access_token": "fake-uni", "refresh_token": "fake-ref" }
        })
        .to_string();
        match parse_gemini_creds_json(&consumer_unified, true) {
            GeminiCreds::OAuth {
                email,
                auth_method,
                account_track,
                ..
            } => {
                assert_eq!(email.as_deref(), Some("uni@example.com"));
                assert_eq!(auth_method, "google");
                assert_eq!(account_track, Some("consumer"));
            }
            other => panic!("expected consumer unified OAuth, got {other:?}"),
        }

        let business_unified = json!({
            "id_token_email": "biz@example.com",
            "auth_method": "business",
            "unified": true,
            "token": { "access_token": "fake-biz" }
        })
        .to_string();
        match parse_gemini_creds_json(&business_unified, true) {
            GeminiCreds::OAuth {
                auth_method,
                account_track,
                ..
            } => {
                assert_eq!(auth_method, "enterprise");
                assert_eq!(account_track, Some("business"));
            }
            other => panic!("expected business unified OAuth, got {other:?}"),
        }

        // Legacy entry without unified flag/slot has account_track == None; unified_slot forces Some("consumer").
        let no_flag = json!({
            "id_token_email": "plain@example.com",
            "auth_method": "consumer",
            "token": { "access_token": "fake-plain" }
        })
        .to_string();
        match parse_gemini_creds_json_with_slot(&no_flag, true, false) {
            GeminiCreds::OAuth { account_track, .. } => assert_eq!(account_track, None),
            other => panic!("expected legacy OAuth, got {other:?}"),
        }
        match parse_gemini_creds_json_with_slot(&no_flag, true, true) {
            GeminiCreds::OAuth { account_track, .. } => {
                assert_eq!(account_track, Some("consumer"))
            }
            other => panic!("expected unified-slot OAuth, got {other:?}"),
        }

        // Slotted lookup order with and without ~/.gemini/antigravity-unified-session
        let dir = unique_test_dir("au-gemini-slot");
        fs::create_dir_all(dir.join(".gemini")).unwrap();

        // 1) No flag + legacy present -> queries ONLY legacy slot
        let mut calls = Vec::new();
        let res = load_gemini_creds_with(&dir, None, true, |user, _| {
            calls.push(user.to_string());
            if user == GEMINI_KEYRING_USER_LEGACY {
                parse_gemini_creds_json_with_slot(&no_flag, true, false)
            } else {
                GeminiCreds::SignedOut
            }
        });
        assert_eq!(calls, vec![GEMINI_KEYRING_USER_LEGACY]);
        assert!(matches!(
            res,
            GeminiCreds::OAuth {
                account_track: None,
                ..
            }
        ));

        // 2) No flag + legacy absent + unified present -> falls back to unified slot
        let mut calls = Vec::new();
        let res = load_gemini_creds_with(&dir, None, true, |user, _| {
            calls.push(user.to_string());
            if user == GEMINI_KEYRING_USER_UNIFIED {
                parse_gemini_creds_json_with_slot(&consumer_unified, true, true)
            } else {
                GeminiCreds::SignedOut
            }
        });
        assert_eq!(
            calls,
            vec![GEMINI_KEYRING_USER_LEGACY, GEMINI_KEYRING_USER_UNIFIED]
        );
        assert!(matches!(
            res,
            GeminiCreds::OAuth {
                account_track: Some("consumer"),
                ..
            }
        ));

        // 3) Regular unified session flag present -> queries ONLY unified slot; never resurrects legacy!
        let flag_path = dir.join(GEMINI_UNIFIED_SESSION_FLAG);
        fs::write(&flag_path, b"").unwrap();
        let mut calls = Vec::new();
        let res = load_gemini_creds_with(&dir, None, true, |user, _| {
            calls.push(user.to_string());
            if user == GEMINI_KEYRING_USER_LEGACY {
                parse_gemini_creds_json_with_slot(&no_flag, true, false)
            } else {
                GeminiCreds::SignedOut
            }
        });
        assert_eq!(calls, vec![GEMINI_KEYRING_USER_UNIFIED]);
        assert!(matches!(res, GeminiCreds::SignedOut));

        // 4) Symlink at flag path is rejected by symlink_metadata().is_file()
        fs::remove_file(&flag_path).unwrap();
        let target = dir.join(".gemini/real-file");
        fs::write(&target, b"").unwrap();
        symlink(&target, &flag_path).unwrap();
        assert!(!has_unified_session_flag(&dir));

        fs::remove_dir_all(&dir).unwrap();
    }
}
