//! Gemini Cloud Code quota plan, credit, and window normalization (`retrieveUserQuotaSummary` & `retrieveUserQuota`).

use crate::part::UsageWindow;
use crate::system::parse_iso;
use serde_json::{json, Value};

fn has_token(s: &str, needles: &[&str]) -> bool {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| !tok.is_empty() && needles.iter().any(|n| tok.eq_ignore_ascii_case(n)))
}

fn gemini_tier_plan(tier: &Value) -> Option<&'static str> {
    let obj = tier.as_object()?;
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
    ["ultra", "enterprise", "standard", "free", "pro"]
        .into_iter()
        .find(|&plan| has_token(id, &[plan]) || has_token(name, &[plan]))
}

pub(crate) fn gemini_plan(lca: &Value) -> Option<String> {
    gemini_tier_plan(&lca["paidTier"])
        .or_else(|| gemini_tier_plan(&lca["currentTier"]))
        .map(String::from)
}

pub(crate) fn gemini_credits(lca: &Value) -> Value {
    let Some(arr) = lca["paidTier"]["availableCredits"].as_array() else {
        return Value::Null;
    };
    let parse_amt = |v: &Value| -> Option<Value> {
        if let Some(n) = v.as_i64() {
            return Some(json!(n));
        }
        if let Some(n) = v.as_u64() {
            return Some(json!(n));
        }
        if let Some(f) = v.as_f64() {
            return if f.is_finite()
                && f.fract() == 0.0
                && f >= i64::MIN as f64
                && f <= i64::MAX as f64
            {
                Some(json!(f as i64))
            } else if f.is_finite() {
                Some(json!(f))
            } else {
                None
            };
        }
        if let Some(s) = v.as_str() {
            let s = s.trim();
            if let Ok(n) = s.parse::<i64>() {
                return Some(json!(n));
            }
            if let Ok(f) = s.parse::<f64>() {
                if f.is_finite() {
                    return Some(json!(f));
                }
            }
        }
        None
    };
    // A minimum charge is not a balance. Never substitute an unrelated
    // pool when the Google One entry omits its amount.
    arr.iter()
        .find(|c| c["creditType"].as_str() == Some("GOOGLE_ONE_AI"))
        .or_else(|| {
            arr.iter()
                .find(|c| c["creditType"].is_null() && !c["creditAmount"].is_null())
        })
        .and_then(|c| parse_amt(&c["creditAmount"]))
        .unwrap_or(Value::Null)
}

pub(crate) fn gemini_project_id(lca: &Value) -> Option<&str> {
    let p = &lca["cloudaicompanionProject"];
    p.as_str()
        .or_else(|| p["id"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Copy)]
struct WinAgg {
    pct: f64,
    resets_at: Option<i64>,
}

impl WinAgg {
    fn add(slot: &mut Option<WinAgg>, pct: f64, resets_at: Option<i64>) {
        match slot {
            None => *slot = Some(WinAgg { pct, resets_at }),
            Some(w) => {
                if pct > w.pct {
                    // Keep the reset paired with the most constrained bucket.
                    *w = WinAgg { pct, resets_at };
                    return;
                }
                if pct < w.pct {
                    return;
                }
                w.resets_at = match (w.resets_at, resets_at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
        }
    }
}

fn gemini_bucket_used_pct(b: &Value, resets_at: Option<i64>) -> Option<f64> {
    if let Some(rem) = b["remainingFraction"].as_f64().filter(|x| x.is_finite()) {
        let clamped = rem.clamp(0.0, 1.0);
        let mut used = ((1.0 - clamped) * 1000.0).round() / 10.0;
        // R12-11: Never round a strictly positive remaining fraction (e.g. 0.0004) up to 100.0%.
        if clamped > 0.0 && used >= 100.0 {
            used = 99.9;
        } else if clamped < 1.0 && used == 0.0 {
            // Preserve small but real usage for the widget's "<1%" indicator.
            used = (1.0 - clamped) * 100.0;
        }
        return Some(used);
    }
    let positive_remaining = b["remainingAmount"]
        .as_str()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .or_else(|| b["remainingAmount"].as_f64())
        .is_some_and(|n| n.is_finite() && n > 0.0);
    if resets_at.is_some() && !positive_remaining {
        return Some(100.0);
    }
    None
}

pub(crate) fn gemini_windows(ruq: &Value, now_secs: i64) -> Vec<UsageWindow> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        GemPro,
        GemFlash,
        GemOther,
        ClaudeGpt,
    }
    struct Item {
        weekly: bool,
        kind: Kind,
        pct: f64,
        resets_at: Option<i64>,
    }

    let mut items = Vec::new();
    let mut has_non_gemini = false;
    for b in ruq["buckets"].as_array().into_iter().flatten() {
        let Some(model_id) = b["modelId"].as_str() else {
            continue;
        };
        let mid = model_id.to_ascii_lowercase();
        if mid.starts_with("tab_") {
            continue;
        }
        let resets_at = b["resetTime"].as_str().and_then(parse_iso);
        let Some(used_pct) = gemini_bucket_used_pct(b, resets_at) else {
            continue;
        };
        if resets_at.is_none() && used_pct == 0.0 {
            continue;
        }
        let kind = if mid.starts_with("gemini") {
            if ["pro", "carbon", "neon", "argon", "ultra"]
                .iter()
                .any(|k| mid.contains(k))
            {
                Kind::GemPro
            } else if ["flash", "hydrogen"].iter().any(|k| mid.contains(k)) {
                Kind::GemFlash
            } else {
                Kind::GemOther
            }
        } else if mid.starts_with("claude") || mid.starts_with("gpt") {
            has_non_gemini = true;
            Kind::ClaudeGpt
        } else {
            continue;
        };
        let weekly = resets_at.is_some_and(|r| r - now_secs > 6 * 3600);
        items.push(Item {
            weekly,
            kind,
            pct: used_pct,
            resets_at,
        });
    }

    let mut out = Vec::new();
    for (weekly, span) in [(false, "5-hour"), (true, "Weekly")] {
        let gem: Vec<&Item> = items
            .iter()
            .filter(|it| it.weekly == weekly && it.kind != Kind::ClaudeGpt)
            .collect();
        if !gem.is_empty() {
            let key0 = ((gem[0].pct * 10.0).round() as i64, gem[0].resets_at);
            let same = gem
                .iter()
                .all(|it| ((it.pct * 10.0).round() as i64, it.resets_at) == key0);
            if same {
                let mut agg = None;
                for it in &gem {
                    WinAgg::add(&mut agg, it.pct, it.resets_at);
                }
                if let Some(w) = agg {
                    let label = if has_non_gemini {
                        format!("{span} · Gemini")
                    } else {
                        span.to_string()
                    };
                    out.push(UsageWindow {
                        label,
                        pct: w.pct,
                        resets_at: w.resets_at,
                    });
                }
            } else {
                let (mut pro, mut flash, mut other) = (None, None, None);
                for it in &gem {
                    match it.kind {
                        Kind::GemPro => WinAgg::add(&mut pro, it.pct, it.resets_at),
                        Kind::GemFlash => WinAgg::add(&mut flash, it.pct, it.resets_at),
                        Kind::GemOther => WinAgg::add(&mut other, it.pct, it.resets_at),
                        Kind::ClaudeGpt => {}
                    }
                }
                for (sub, agg) in [
                    ("Gemini Pro", pro),
                    ("Gemini Flash", flash),
                    ("Gemini", other),
                ] {
                    if let Some(w) = agg {
                        out.push(UsageWindow {
                            label: format!("{span} · {sub}"),
                            pct: w.pct,
                            resets_at: w.resets_at,
                        });
                    }
                }
            }
        }
        let mut cg = None;
        for it in items
            .iter()
            .filter(|it| it.weekly == weekly && it.kind == Kind::ClaudeGpt)
        {
            WinAgg::add(&mut cg, it.pct, it.resets_at);
        }
        if let Some(w) = cg {
            out.push(UsageWindow {
                label: format!("{span} · Claude & GPT"),
                pct: w.pct,
                resets_at: w.resets_at,
            });
        }
    }
    out
}

fn match_window_cadence(s: &str) -> Option<bool> {
    let mut prev: Option<&str> = None;
    for tok in s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        if tok.eq_ignore_ascii_case("5h")
            || (tok.eq_ignore_ascii_case("hour")
                && prev.is_some_and(|p| p.eq_ignore_ascii_case("five") || p == "5"))
        {
            return Some(false);
        }
        if tok.eq_ignore_ascii_case("weekly")
            || tok.eq_ignore_ascii_case("168h")
            || tok.eq_ignore_ascii_case("7d")
            || (tok.eq_ignore_ascii_case("day")
                && prev.is_some_and(|p| p.eq_ignore_ascii_case("seven") || p == "7"))
        {
            return Some(true);
        }
        prev = Some(tok);
    }
    None
}

fn summary_bucket_is_cg(bid: &str, group_hint: &str) -> Option<bool> {
    const CG: &[&str] = &["3p", "claude", "gpt", "third", "thirdparty"];
    if has_token(bid, CG) {
        Some(true)
    } else if has_token(bid, &["gemini"]) {
        Some(false)
    } else if has_token(group_hint, CG) {
        Some(true)
    } else if has_token(group_hint, &["gemini"]) {
        Some(false)
    } else {
        None
    }
}

fn summary_bucket_is_weekly(
    b: &Value,
    bid: &str,
    resets_at: Option<i64>,
    now_secs: i64,
) -> Option<bool> {
    if let Some(w) = b["window"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(is_wk) = match_window_cadence(w) {
            return Some(is_wk);
        }
        if !has_token(w, &["unspecified", "unknown"]) {
            return None;
        }
    }
    match_window_cadence(bid)
        .or_else(|| b["displayName"].as_str().and_then(match_window_cadence))
        .or_else(|| resets_at.map(|r| r - now_secs > 6 * 3600))
}

fn summary_reset_time(
    b: &Value,
    weekly: bool,
    resets_at: Option<i64>,
    requested_at: i64,
) -> Option<i64> {
    let r = resets_at?;
    let no_description = b["description"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty());
    let span = if weekly { 7 * 86_400 } else { 5 * 3600 };
    let untouched = b["remainingFraction"].as_f64() == Some(1.0)
        && no_description
        && (r - requested_at - span).abs() <= 60;
    if untouched {
        None
    } else {
        Some(r)
    }
}

pub(crate) fn gemini_summary_windows(summary: &Value, requested_at: i64) -> Vec<UsageWindow> {
    let mut gem_5h: Option<WinAgg> = None;
    let mut gem_wk: Option<WinAgg> = None;
    let mut cg_5h: Option<WinAgg> = None;
    let mut cg_wk: Option<WinAgg> = None;

    let mut visit = |group_hint: &str, b: &Value| {
        if b["disabled"].as_bool() == Some(true) {
            return;
        }
        let bid = b["bucketId"].as_str().unwrap_or("");
        if bid
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"tab_"))
        {
            return;
        }
        let Some(is_cg) = summary_bucket_is_cg(bid, group_hint) else {
            return;
        };
        let raw_reset = b["resetTime"].as_str().and_then(parse_iso);
        let Some(pct) = gemini_bucket_used_pct(b, raw_reset) else {
            return;
        };
        let Some(weekly) = summary_bucket_is_weekly(b, bid, raw_reset, requested_at) else {
            return;
        };
        let resets_at = summary_reset_time(b, weekly, raw_reset, requested_at);
        let slot = match (is_cg, weekly) {
            (false, false) => &mut gem_5h,
            (false, true) => &mut gem_wk,
            (true, false) => &mut cg_5h,
            (true, true) => &mut cg_wk,
        };
        WinAgg::add(slot, pct, resets_at);
    };

    if let Some(groups) = summary["groups"]
        .as_array()
        .filter(|a| !a.is_empty())
        .or_else(|| summary["quotaGroups"].as_array().filter(|a| !a.is_empty()))
    {
        for g in groups {
            let hint = format!(
                "{} {}",
                g["modelGroup"].as_str().unwrap_or(""),
                g["displayName"].as_str().unwrap_or(""),
            );
            for b in g["buckets"].as_array().into_iter().flatten() {
                visit(&hint, b);
            }
        }
    } else if let Some(buckets) = summary["buckets"].as_array() {
        for b in buckets {
            visit("", b);
        }
    }

    let has_cg = cg_5h.is_some() || cg_wk.is_some();
    let mut out = Vec::new();
    for (span, slot) in [("5-hour", gem_5h), ("Weekly", gem_wk)] {
        if let Some(w) = slot {
            let label = if has_cg {
                format!("{span} · Gemini")
            } else {
                span.to_string()
            };
            out.push(UsageWindow {
                label,
                pct: w.pct,
                resets_at: w.resets_at,
            });
        }
    }
    for (span, slot) in [("5-hour", cg_5h), ("Weekly", cg_wk)] {
        if let Some(w) = slot {
            out.push(UsageWindow {
                label: format!("{span} · Claude & GPT"),
                pct: w.pct,
                resets_at: w.resets_at,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_plan_tiers_and_credits() {
        let mut sparse = json!({"paidTier":{"availableCredits":[
            {"creditType":"OTHER","creditAmount":50},
            {"creditType":"GOOGLE_ONE_AI","minimumCreditAmountForUsage":1}
        ]}});
        assert!(gemini_credits(&sparse).is_null());
        sparse["paidTier"]["availableCredits"][1]["creditAmount"] = json!("0");
        assert_eq!(gemini_credits(&sparse), json!(0));
        let ultra = json!({
            "currentTier": { "id": "standard-tier", "name": "Gemini Code Assist" },
            "paidTier": {
                "id": "g1-ultra-tier",
                "name": "Google AI Ultra",
                "availableCredits": [{ "creditType": "GOOGLE_ONE_AI", "creditAmount": "500" }]
            }
        });
        assert_eq!(gemini_plan(&ultra).as_deref(), Some("ultra"));
        assert_eq!(gemini_credits(&ultra), json!(500));

        let pro = json!({
            "currentTier": { "id": "free-tier", "name": "Free" },
            "paidTier": {
                "id": "g1-pro-tier",
                "name": "Google AI Pro",
                "availableCredits": [{ "creditAmount": 250 }]
            }
        });
        assert_eq!(gemini_plan(&pro).as_deref(), Some("pro"));
        assert_eq!(gemini_credits(&pro), json!(250));

        let free = json!({ "currentTier": { "id": "free-tier", "name": "Free Tier" } });
        assert_eq!(gemini_plan(&free).as_deref(), Some("free"));
        assert_eq!(gemini_credits(&free), Value::Null);

        let standard = json!({ "currentTier": { "id": "standard-tier", "name": "Standard" } });
        assert_eq!(gemini_plan(&standard).as_deref(), Some("standard"));

        let ent = json!({ "paidTier": { "id": "enterprise-tier", "name": "Enterprise" } });
        assert_eq!(gemini_plan(&ent).as_deref(), Some("enterprise"));
    }

    #[test]
    fn gemini_windows_grouping_and_ordering() {
        let base = parse_iso("2026-11-20T12:00:00Z").unwrap();
        let t_3h = "2026-11-20T15:00:00Z";
        let t_2h = "2026-11-20T14:00:00Z";
        let t_5d = "2026-11-25T12:00:00Z";

        let unified = json!({
            "buckets": [
                { "modelId": "tab_flash_lite_preview", "remainingFraction": 0.1, "resetTime": t_3h },
                { "modelId": "gemini-4-carbon-high", "remainingFraction": 0.75, "resetTime": t_3h },
                { "modelId": "gemini-3-flash", "remainingFraction": 0.75, "resetTime": t_3h },
                { "modelId": "claude-sonnet-4-5", "remainingFraction": 0.60, "resetTime": t_2h },
                { "modelId": "gpt-oss-120b", "remainingFraction": 0.90, "resetTime": t_3h },
            ]
        });
        let w = gemini_windows(&unified, base);
        let labels: Vec<_> = w.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels, ["5-hour · Gemini", "5-hour · Claude & GPT"]);
        assert_eq!(w[0].pct, 25.0);
        assert_eq!(w[1].pct, 40.0);
        assert_eq!(w[1].resets_at, parse_iso(t_2h));

        let split = json!({
            "buckets": [
                { "modelId": "gemini-3-pro", "remainingFraction": 0.55, "resetTime": t_3h },
                { "modelId": "gemini-4-argon", "remainingFraction": 0.70, "resetTime": t_2h },
                { "modelId": "gemini-3-flash", "remainingFraction": 0.90, "resetTime": t_3h },
                { "modelId": "gemini-4-ultra", "remainingFraction": 0.80, "resetTime": t_5d },
                { "modelId": "gemini-3-hydrogen", "remainingFraction": 0.80, "resetTime": t_5d },
            ]
        });
        let w2 = gemini_windows(&split, base);
        let labels2: Vec<_> = w2.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(
            labels2,
            ["5-hour · Gemini Pro", "5-hour · Gemini Flash", "Weekly"]
        );
        assert_eq!(w2[0].pct, 45.0);
        assert_eq!(w2[0].resets_at, parse_iso(t_3h));
        assert_eq!(w2[1].pct, 10.0);
        assert_eq!(w2[2].pct, 20.0);
    }

    #[test]
    fn gemini_summary_windows_both_groups_and_edge_cases() {
        let base = parse_iso("2026-11-22T12:00:00Z").unwrap();
        let t_2h = "2026-11-22T14:00:00Z";
        let t_3h = "2026-11-22T15:00:00Z";
        let t_5h = "2026-11-22T17:00:02Z";
        let t_1d = "2026-11-23T12:00:00Z";
        let t_5d = "2026-11-27T12:00:00Z";
        let t_7d = "2026-11-29T11:59:58Z";

        let full = json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "buckets": [
                        { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.541, "resetTime": t_5d },
                        { "bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.903, "resetTime": t_3h },
                        { "bucketId": "gemini-disabled", "window": "5h", "remainingFraction": 0.0, "disabled": true, "resetTime": t_3h }
                    ]
                },
                {
                    "displayName": "Claude and GPT models",
                    "buckets": [
                        { "bucketId": "3p-weekly", "window": "weekly", "resetTime": t_5d },
                        { "bucketId": "3p-5h", "window": "5h", "remainingFraction": 1.0, "description": "", "resetTime": t_5h }
                    ]
                }
            ]
        });
        let w = gemini_summary_windows(&full, base);
        let labels: Vec<_> = w.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "5-hour · Gemini",
                "Weekly · Gemini",
                "5-hour · Claude & GPT",
                "Weekly · Claude & GPT"
            ]
        );
        assert_eq!(w[0].pct, 9.7);
        assert_eq!(w[0].resets_at, parse_iso(t_3h));
        assert_eq!(w[1].pct, 45.9);
        assert_eq!(w[1].resets_at, parse_iso(t_5d));
        assert_eq!(w[2].pct, 0.0);
        assert_eq!(w[2].resets_at, None);
        assert_eq!(w[3].pct, 100.0);
        assert_eq!(w[3].resets_at, parse_iso(t_5d));

        let quota_groups = json!({
            "groups": [],
            "quotaGroups": [
                {
                    "modelGroup": "MODEL_GROUP_GEMINI_3PRO",
                    "displayName": "Gemini 3Pro",
                    "buckets": [
                        { "bucketId": "b1", "window": "QUOTA_WINDOW_FIVE_HOUR", "remainingFraction": 0.80, "resetTime": t_3h },
                        { "bucketId": "b2", "window": "5-hour", "remainingFraction": 0.60, "resetTime": t_2h },
                        { "bucketId": "b3", "window": "daily", "remainingFraction": 0.10, "resetTime": t_1d }
                    ]
                },
                {
                    "displayName": "Claude and GPT",
                    "buckets": [
                        { "bucketId": "3p-weekly", "window": "weekly", "remainingAmount": "50", "resetTime": t_5d },
                        { "bucketId": "3p-5h", "window": "5h", "remainingFraction": 1.0, "description": "Active window", "resetTime": t_5h }
                    ]
                }
            ]
        });
        let wq = gemini_summary_windows(&quota_groups, base);
        let labelsq: Vec<_> = wq.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labelsq, ["5-hour · Gemini", "5-hour · Claude & GPT"]);
        assert_eq!(wq[0].pct, 40.0);
        assert_eq!(wq[0].resets_at, parse_iso(t_2h));
        assert_eq!(wq[1].pct, 0.0);
        assert_eq!(wq[1].resets_at, parse_iso(t_5h));

        let gem_only = json!({
            "buckets": [
                { "bucketId": "antigravity_gemini_weekly", "window": "WEEKLY", "remainingFraction": 1.0, "description": null, "resetTime": t_7d },
                { "bucketId": "antigravity_gemini_5h", "window": "QUOTA_WINDOW_UNSPECIFIED", "remainingFraction": 1.0, "resetTime": t_3h },
                { "bucketId": "tab_autocomplete", "window": "5h", "remainingFraction": 0.1, "resetTime": t_3h }
            ]
        });
        let w2 = gemini_summary_windows(&gem_only, base);
        let labels2: Vec<_> = w2.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels2, ["5-hour", "Weekly"]);
        assert_eq!(w2[0].pct, 0.0);
        assert_eq!(w2[0].resets_at, parse_iso(t_3h));
        assert_eq!(w2[1].pct, 0.0);
        assert_eq!(w2[1].resets_at, None);

        assert_eq!(
            gemini_project_id(&json!({ "cloudaicompanionProject": "proj-a" })),
            Some("proj-a")
        );
        assert_eq!(
            gemini_project_id(&json!({ "cloudaicompanionProject": { "id": "proj-b" } })),
            Some("proj-b")
        );
        assert_eq!(
            gemini_project_id(&json!({ "cloudaicompanionProject": "  " })),
            None
        );

        // R12-11: Strictly positive remainingFraction (e.g. 0.0004) MUST NOT round up to 100.0%;
        // only remainingFraction <= 0.0 reports 100.0%.
        assert_eq!(
            gemini_bucket_used_pct(&json!({ "remainingFraction": 0.0004 }), Some(base + 3600)),
            Some(99.9)
        );
        assert_eq!(
            gemini_bucket_used_pct(&json!({ "remainingFraction": 0.0 }), Some(base + 3600)),
            Some(100.0)
        );
        let tiny = gemini_bucket_used_pct(&json!({"remainingFraction": 0.9999}), None).unwrap();
        assert!(tiny > 0.0 && tiny < 0.05);
    }
}
