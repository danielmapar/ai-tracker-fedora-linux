//! Gemini (Google Antigravity CLI) credentials, zeroized token handling, and account state.

use crate::part::{account_identity_key, ObservationState};
use crate::system::{env_on, parse_iso, run, sanitize_text, trace};
use serde::de::{self, Deserializer, Visitor};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt;
use zeroize::Zeroizing;

pub enum GeminiCreds {
    ApiKey,
    SignedOut,
    Unavailable {
        reason: &'static str,
    },
    OAuth {
        email: Option<String>,
        auth_method: String,
        expiry: Option<i64>,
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
                expiry,
                access_token,
            } => f
                .debug_struct("GeminiCreds::OAuth")
                .field("email", email)
                .field("auth_method", auth_method)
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
}

/// Parse raw keyring JSON directly into minimal typed zeroizing structures (never `serde_json::Value`).
pub(crate) fn parse_gemini_creds_json(raw: &str, with_token: bool) -> GeminiCreds {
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
        expiry,
        access_token,
    }
}

/// Load Gemini credentials from API key env or keyring, distinguishing verified sign-out
/// (item not present) from keyring/lookup unavailability.
pub fn load_gemini_creds(settings: Option<&Value>, with_token: bool) -> GeminiCreds {
    if settings.and_then(|s| s["modelProvider"].as_str()) == Some("gemini")
        && env_on("GEMINI_API_KEY")
    {
        return GeminiCreds::ApiKey;
    }
    let res = run(&[
        "secret-tool",
        "lookup",
        "service",
        "gemini",
        "username",
        "antigravity",
    ]);
    trace("gemini keyring: done");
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
    parse_gemini_creds_json(out.as_str(), with_token)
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
            let plan = email
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .and_then(|em| {
                    let want_key = format!("email:{}", em.to_ascii_lowercase());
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
        let prev = json!({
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
            expiry: None,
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
            expiry: None,
            access_token: None,
        };
        let alice_acct = gemini_account(&alice, Some(&prev));
        assert_eq!(alice_acct["plan"], "ultra");
    }
}
