//! Gemini live quota HTTP client (pinned origin, zero redirects, synthetic-only loopback gate).

use super::credentials::{oauth_key, GeminiCreds};
use super::refresh::{renew, Renewal};
use super::windows::{
    gemini_credits, gemini_plan, gemini_project_id, gemini_summary_windows, gemini_windows,
};
use crate::cache::{with_last_good, AccountIdentity};
use crate::part::{attach_capped_window_meta, cap_usage_windows, ObservationState};
use crate::system::{http_agent, is_offline, now, trace, TIMEOUT};
use serde_json::{json, Value};
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Canonical trusted Google Cloud Code endpoint for production Gemini OAuth tokens.
pub const GEMINI_PROD_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";

const GEMINI_USER_AGENT: &str =
    "antigravity/hub/2.24.0 (aidev_client; os_type=linux; arch=x64; cl=963137146)";

/// Returns true ONLY for synthetic test/fixture credentials so real OAuth tokens (`ya29.*`, etc.)
/// can NEVER be routed to a loopback test server even if `AGENT_USAGE_GEMINI_URL` is set.
pub fn is_synthetic_fixture_token(token: &str) -> bool {
    let t = token.trim();
    !t.is_empty()
        && !t.starts_with("ya29.")
        && !t.starts_with("1//")
        && (t.starts_with("fake-") || t.starts_with("test-") || t.starts_with("fixture-"))
}

fn has_unsafe_url_chars(u: &str) -> bool {
    u.is_empty()
        || u.len() > 256
        || u.bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'\\' | b'?' | b'#'))
        || u.contains("..")
}

/// Strict loopback URL validator (`http://127.0.0.1:<1..=65535>[/<clean-path>]`).
pub fn is_valid_gemini_loopback_url(u: &str) -> bool {
    let u = u.trim_end_matches('/');
    if has_unsafe_url_chars(u) {
        return false;
    }
    let Some(rest) = u.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let (port_str, path) = match rest.split_once('/') {
        Some((p, tail)) => (p, Some(tail)),
        None => (rest, None),
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    if port == 0 {
        return false;
    }
    if let Some(p) = path {
        if p.contains("//") || p.contains(':') {
            return false;
        }
    }
    true
}

/// Security invariant (AT-SEC-1): allow ONLY the pinned production host
/// `https://daily-cloudcode-pa.googleapis.com` OR a strictly validated loopback fixture URL.
pub fn is_valid_gemini_base_url(u: &str) -> bool {
    let u = u.trim_end_matches('/');
    if has_unsafe_url_chars(u) {
        return false;
    }
    u == GEMINI_PROD_BASE_URL || is_valid_gemini_loopback_url(u)
}

/// Internal resolver parameterized by compile-time `allow_loopback` so unit tests can verify
/// BOTH production-build refusal AND `test-endpoints` synthetic loopback gating.
fn resolve_gemini_base_url_inner(
    override_url: Option<&str>,
    token: &str,
    allow_loopback: bool,
) -> Result<(String, bool), &'static str> {
    let Some(raw) = override_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((GEMINI_PROD_BASE_URL.to_string(), false));
    };
    let trimmed = raw.trim_end_matches('/');
    if trimmed == GEMINI_PROD_BASE_URL {
        return Ok((GEMINI_PROD_BASE_URL.to_string(), false));
    }
    if !allow_loopback {
        return Err("Custom Gemini endpoint disabled in production build");
    }
    if !is_valid_gemini_base_url(trimmed) {
        return Err("Invalid Gemini endpoint configuration");
    }
    if is_synthetic_fixture_token(token) {
        return Ok((trimmed.to_string(), true));
    }
    Err("Refused to send production credential to loopback endpoint")
}

/// Resolve the endpoint URL and whether it is a loopback fixture transport.
/// In production builds (`not(feature = "test-endpoints")`), refuses ALL non-production / loopback
/// overrides unconditionally (R2-09 / R2-SEC-1). With `feature = "test-endpoints"`, loopback is
/// still allowed ONLY for synthetic fixture tokens.
pub fn resolve_gemini_base_url(
    override_url: Option<&str>,
    token: &str,
) -> Result<(String, bool), &'static str> {
    let allow_loopback = cfg!(feature = "test-endpoints");
    resolve_gemini_base_url_inner(override_url, token, allow_loopback)
}

enum GeminiHttpErr {
    Status(u16),
    Redirect(u16),
    Network,
    BadJson,
}

fn gemini_post(
    agent: &ureq::Agent,
    url: &str,
    auth: &str,
    account_track: Option<&str>,
    body: Value,
    deadline: Instant,
) -> Result<Value, GeminiHttpErr> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(GeminiHttpErr::Network);
    }
    let mut req = agent
        .post(url)
        .set("Authorization", auth)
        .set("Content-Type", "application/json")
        .set("User-Agent", GEMINI_USER_AGENT)
        .timeout(rem.min(Duration::from_secs(8)));
    if let Some(track) = account_track {
        req = req.set("X-Aicode-Account-Track", track);
    }
    match req.send_json(body) {
        Ok(r) => {
            let status = r.status();
            if (300..400).contains(&status) {
                return Err(GeminiHttpErr::Redirect(status));
            }
            if !(200..300).contains(&status) {
                return Err(GeminiHttpErr::Status(status));
            }
            r.into_json().map_err(|_| GeminiHttpErr::BadJson)
        }
        Err(ureq::Error::Status(code, _)) => Err(GeminiHttpErr::Status(code)),
        Err(_) => Err(GeminiHttpErr::Network),
    }
}

fn gemini_http_error(err: GeminiHttpErr) -> Value {
    let msg = match err {
        GeminiHttpErr::Status(401) => "Could not renew Google access. Retry in a minute. If this continues, check `agy usage` in a terminal.".into(),
        GeminiHttpErr::Status(403) => "Google rejected quota access for this account (HTTP 403).".into(),
        GeminiHttpErr::Status(429) => {
            "Google is rate-limiting quota checks. Try Refresh again in a minute.".into()
        }
        GeminiHttpErr::Redirect(code) => {
            format!("Quota endpoint attempted unexpected redirect (HTTP {code})")
        }
        GeminiHttpErr::Status(code) => format!("Quota endpoint returned HTTP {code}"),
        GeminiHttpErr::BadJson => "Unreadable quota response".into(),
        GeminiHttpErr::Network => "Could not reach Google Cloud Code (offline?)".into(),
    };
    json!({ "error": msg })
}

pub fn gemini_usage(
    creds: &GeminiCreds,
    live: bool,
    on_change: impl FnOnce(&GeminiCreds),
) -> Value {
    match creds {
        GeminiCreds::ApiKey => json!({ "windows": [], "credits": Value::Null }),
        GeminiCreds::SignedOut => {
            if !live {
                json!({ "off": true })
            } else {
                json!({ "error": "Not signed in to Gemini (Antigravity)" })
            }
        }
        GeminiCreds::Unavailable { reason } => {
            if !live {
                json!({ "off": true })
            } else {
                json!({ "error": reason, "observation": ObservationState::Unavailable })
            }
        }
        GeminiCreds::OAuth { .. } => {
            if !live {
                return json!({ "off": true });
            }
            // Keep the entire renewal + retry within the widget's refresh budget.
            let deadline = Instant::now() + Duration::from_secs(18);
            let result = if is_offline() {
                Ok(super::gemini_unreachable())
            } else {
                match gemini_usage_live(creds, deadline) {
                    Err(GeminiHttpErr::Status(401)) => match renew(creds, deadline) {
                        Renewal::Retry(fresh) => gemini_usage_live(&fresh, deadline),
                        Renewal::Changed(current) => {
                            on_change(&current);
                            // Never include the previous account's cached plan or limits.
                            return match current {
                                GeminiCreds::SignedOut => {
                                    json!({"error": "Not signed in to Gemini (Antigravity)"})
                                }
                                GeminiCreds::ApiKey => {
                                    json!({"windows": [], "credits": Value::Null})
                                }
                                _ => {
                                    json!({"error": "Google account changed. Refresh to check its limits."})
                                }
                            };
                        }
                        Renewal::Unverified => Ok(
                            json!({"error": "Could not verify the Google session. Try Refresh again."}),
                        ),
                        Renewal::Unavailable => Err(GeminiHttpErr::Status(401)),
                    },
                    other => other,
                }
            };
            let v = result.unwrap_or_else(gemini_http_error);
            let ok = v.get("windows").is_some();
            let acct = oauth_key(creds).map(AccountIdentity::Id);
            with_last_good("gemini-usage-last.json", v, ok, acct.as_ref())
        }
    }
}

fn gemini_usage_live(creds: &GeminiCreds, deadline: Instant) -> Result<Value, GeminiHttpErr> {
    let GeminiCreds::OAuth {
        expiry,
        access_token: Some(token),
        account_track,
        ..
    } = creds
    else {
        return Err(GeminiHttpErr::Status(401));
    };
    if expiry.is_some_and(|exp| exp <= now()) {
        return Err(GeminiHttpErr::Status(401));
    }
    let account_track = *account_track;
    let token = token.as_str();
    let override_url = std::env::var("AGENT_USAGE_GEMINI_URL").ok();
    let (base, is_loopback) = match resolve_gemini_base_url(override_url.as_deref(), token) {
        Ok(pair) => pair,
        Err(msg) => return Ok(json!({ "error": msg })),
    };
    let agent = http_agent(!is_loopback);
    let auth = Zeroizing::new(format!("Bearer {token}"));
    let summary_url = format!("{base}/v1internal:retrieveUserQuotaSummary");
    let deadline = deadline.min(Instant::now() + TIMEOUT);
    let mut requested_at = now();
    let (lca_res, sum_res) = thread::scope(|s| {
        let lca = s.spawn(|| {
            gemini_post(
                &agent,
                &format!("{base}/v1internal:loadCodeAssist"),
                auth.as_str(),
                account_track,
                json!({
                    "metadata": {
                        "ideType": "ANTIGRAVITY",
                    }
                }),
                deadline,
            )
        });
        let sum = gemini_post(
            &agent,
            &summary_url,
            auth.as_str(),
            account_track,
            json!({}),
            deadline,
        );
        (lca.join().ok(), sum)
    });
    trace("gemini usage: responses");

    let lca = lca_res.as_ref().and_then(|r| r.as_ref().ok());
    let lca_auth_rejected = matches!(lca_res, Some(Err(GeminiHttpErr::Status(401 | 403))));
    let project = lca.and_then(gemini_project_id);

    let sum_res = match (sum_res, project) {
        (Err(GeminiHttpErr::Status(400)), Some(p)) => {
            trace("gemini usage: summary 400 retry with project");
            requested_at = now();
            gemini_post(
                &agent,
                &summary_url,
                auth.as_str(),
                account_track,
                json!({ "project": p }),
                deadline,
            )
        }
        (other, _) => other,
    };

    let fetch_fallback = || {
        trace("gemini usage: fallback retrieveUserQuota");
        let body = project
            .map(|p| json!({ "project": p }))
            .unwrap_or_else(|| json!({}));
        gemini_post(
            &agent,
            &format!("{base}/v1internal:retrieveUserQuota"),
            auth.as_str(),
            account_track,
            body,
            deadline,
        )
        .map(|ruq| gemini_windows(&ruq, now()))
    };

    let windows = match sum_res {
        Ok(sum) => {
            let w = gemini_summary_windows(&sum, requested_at);
            if !w.is_empty() {
                w
            } else {
                match fetch_fallback() {
                    Ok(fb) => fb,
                    Err(
                        err @ (GeminiHttpErr::Status(401 | 429 | 500..=599)
                        | GeminiHttpErr::Redirect(_)
                        | GeminiHttpErr::Network),
                    ) => {
                        return Err(err);
                    }
                    Err(_) => w,
                }
            }
        }
        Err(
            err @ (GeminiHttpErr::Status(401 | 429)
            | GeminiHttpErr::Redirect(_)
            | GeminiHttpErr::Network),
        ) => {
            return Err(err);
        }
        Err(GeminiHttpErr::Status(403)) if lca_auth_rejected => {
            return Err(GeminiHttpErr::Status(403));
        }
        Err(_) => fetch_fallback()?,
    };

    let capped = cap_usage_windows(windows);
    let plan = lca.and_then(gemini_plan);
    let credits = lca.map(gemini_credits).unwrap_or(Value::Null);
    let mut out = json!({
        "windows": capped.windows,
        "credits": credits,
        "plan": plan,
    });
    attach_capped_window_meta(&mut out, &capped);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_base_url_allowlist_and_production_token_pinning() {
        assert!(is_valid_gemini_base_url(
            "https://daily-cloudcode-pa.googleapis.com"
        ));
        assert!(is_valid_gemini_base_url(
            "https://daily-cloudcode-pa.googleapis.com/"
        ));
        assert!(is_valid_gemini_base_url("http://127.0.0.1:41234"));
        assert!(is_valid_gemini_base_url("http://127.0.0.1:41234/api"));

        for bad in [
            "https://evil.com",
            "https://daily-cloudcode-pa.googleapis.com@evil.com",
            "https://user@daily-cloudcode-pa.googleapis.com",
            "https://daily-cloudcode-pa.googleapis.com:8443",
            "https://daily-cloudcode-pa.googleapis.com.evil.com",
            "https://daily-cloudcode-pa.googleapis.com/extra",
            "https://evil.com\r\n",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:",
            "http://127.0.0.1:80@evil.com",
            "http://127.0.0.1:8080/..",
            "http://127.0.0.1:8080\\evil",
            "http://localhost:8080",
            "http://evil.com",
        ] {
            assert!(!is_valid_gemini_base_url(bad), "must reject {bad:?}");
        }

        // Production mode (allow_loopback = false): rejects loopback even for synthetic tokens!
        assert!(resolve_gemini_base_url_inner(None, "ya29.real_token", false).is_ok());
        assert!(resolve_gemini_base_url_inner(
            Some("https://daily-cloudcode-pa.googleapis.com"),
            "ya29.real_token",
            false
        )
        .is_ok());
        assert!(resolve_gemini_base_url_inner(
            Some("http://127.0.0.1:41234"),
            "fake-gemini-token",
            false
        )
        .is_err());
        assert!(resolve_gemini_base_url_inner(
            Some("http://127.0.0.1:41234"),
            "ya29.real_token",
            false
        )
        .is_err());
        assert!(
            resolve_gemini_base_url_inner(Some("https://evil.com"), "ya29.real_token", false)
                .is_err()
        );

        // Test-endpoints mode (allow_loopback = true): still refuses real OAuth tokens & foreign hosts!
        assert!(resolve_gemini_base_url_inner(
            Some("http://127.0.0.1:41234"),
            "ya29.real_token",
            true
        )
        .is_err());
        assert!(
            resolve_gemini_base_url_inner(Some("https://evil.com"), "fake-gemini-token", true)
                .is_err()
        );
        let (u, is_lb) = resolve_gemini_base_url_inner(
            Some("http://127.0.0.1:41234"),
            "fake-gemini-token",
            true,
        )
        .unwrap();
        assert_eq!(u, "http://127.0.0.1:41234");
        assert!(is_lb);

        // Compile-time feature gate check on the public entry point
        if cfg!(feature = "test-endpoints") {
            assert!(
                resolve_gemini_base_url(Some("http://127.0.0.1:41234"), "fake-gemini-token")
                    .is_ok()
            );
        } else {
            assert!(
                resolve_gemini_base_url(Some("http://127.0.0.1:41234"), "fake-gemini-token")
                    .is_err()
            );
        }
    }

    #[test]
    fn gemini_post_refuses_302_redirect_without_following() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let sink = TcpListener::bind("127.0.0.1:0").unwrap();
        let sink_port = sink.local_addr().unwrap().port();
        let sink_hits = Arc::new(AtomicUsize::new(0));
        let sink_hits_bg = Arc::clone(&sink_hits);
        sink.set_nonblocking(true).unwrap();

        let redir = TcpListener::bind("127.0.0.1:0").unwrap();
        let redir_port = redir.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (mut c, _) = redir.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = c.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{sink_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = c.write_all(resp.as_bytes());
        });
        let sink_thr = thread::spawn(move || {
            let end = Instant::now() + Duration::from_millis(300);
            while Instant::now() < end {
                if sink.accept().is_ok() {
                    sink_hits_bg.fetch_add(1, Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(10));
            }
        });

        let agent = http_agent(false);
        let res = gemini_post(
            &agent,
            &format!("http://127.0.0.1:{redir_port}/v1internal:loadCodeAssist"),
            "Bearer fake-token",
            None,
            json!({}),
            Instant::now() + Duration::from_secs(2),
        );
        srv.join().unwrap();
        sink_thr.join().unwrap();
        assert!(matches!(res, Err(GeminiHttpErr::Redirect(302))));
        assert_eq!(
            sink_hits.load(Ordering::SeqCst),
            0,
            "redirect target must receive ZERO requests"
        );
    }
}
