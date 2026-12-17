//! agent-usage: print one JSON snapshot of Claude, Codex and Gemini (Antigravity) account usage
//! plus the health of the remote-access workers on this machine, then exit. Run on demand by the
//! GNOME top-bar widget; it never runs in the background.
//!
//! Read-only: the collector never refreshes or rewrites login tokens and never starts, stops,
//! or changes a service. It writes only to `$XDG_CACHE_HOME/agent-usage/` (or `~/.cache/agent-usage/`,
//! directory `0700`, files `0600`).

mod cache;
mod claude;
mod codex;
mod gemini;
mod part;
mod proc_scan;
mod rex;
mod system;
mod text;
mod tokens;
mod unix_socket;

use cache::{cache_dir, read_cache_json, read_json, write_private};
use claude::{
    claude_account_cli, claude_account_direct, claude_drops, claude_live_enabled,
    claude_server_from_entries, claude_server_from_entries_with_truncation, claude_sessions,
    claude_usage_for_account, read_creds, read_oauth_account,
};
use codex::{classify_watchdog_message, codex_api, codex_events, relay_held_by};
use gemini::{
    gemini_account, gemini_daemon_from_entries, gemini_drops, gemini_live_enabled, gemini_usage,
    load_gemini_creds,
};
use part::{account_identity_key, ObservationState, Part};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use system::{
    env_on, flush_trace, home, init_trace, is_offline, journal_lines_checked, journal_unit_records,
    now, runtime_dir, scan_processes, sshd_active, today, trace, user_units, ProcScan, CLAUDE_UNIT,
    CODEX_TIMER, CODEX_UNIT, GEMINI_UNIT, TIMEOUT,
};

/// Single collector-start first-frame deadline for soft local probes.
const SOFT_WAIT: Duration = Duration::from_millis(40);
/// The last complete snapshot, for instant menu open and verified same-account Frame 1 placeholders.
const LAST_FILE: &str = "last-snapshot.json";
/// Shared 1 MiB serialization cap matching the GNOME extension's reader & cache limit (R2-07).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
struct CliOpts {
    help: bool,
    version: bool,
    stream: bool,
    pretty: bool,
}

fn parse_cli(args: &[String]) -> CliOpts {
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    let version = args.iter().any(|a| a == "--version" || a == "-V");
    let stream = args.iter().any(|a| a == "--stream");
    // Guarantee compact single-line NDJSON framing whenever --stream is enabled (AT-CODE-4).
    let pretty = !stream && args.iter().any(|a| a == "--pretty");
    CliOpts {
        help,
        version,
        stream,
        pretty,
    }
}

fn trim_array_tail(v: &mut Value, keep: usize) {
    if let Some(a) = v.as_array_mut() {
        if a.len() > keep {
            let drain = a.len() - keep;
            a.drain(0..drain);
        }
    }
}

fn trim_array_head(v: &mut Value, keep: usize) {
    if let Some(a) = v.as_array_mut() {
        if a.len() > keep {
            a.truncate(keep);
        }
    }
}

fn clamp_strings_and_arrays(v: &mut Value, max_str: usize, max_arr: usize) {
    match v {
        Value::String(s) => {
            if s.len() > max_str {
                let mut end = max_str;
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
            }
        }
        Value::Array(arr) => {
            if arr.len() > max_arr {
                arr.truncate(max_arr);
            }
            for item in arr {
                clamp_strings_and_arrays(item, max_str, max_arr);
            }
        }
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if k == "pending" || k == "_meta" {
                    continue;
                }
                clamp_strings_and_arrays(val, max_str, max_arr);
            }
        }
        _ => {}
    }
}

fn serialize_json(v: &Value, pretty: bool) -> String {
    if pretty {
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
    } else {
        serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
    }
}

/// Deterministically enforce a per-provider quota window `limit` across all providers (both live
/// and stale usage objects) at EVERY reduction stage (32, 16, 4 — `R13-10`, `R14-07`, `R15-07`,
/// `R16-07`, `R16-08`):
/// - Uses `part::select_capped_window_indices(&pairs, limit)` (at most 1 canonical primary slot per
///   trimmed/lowercased base label, remaining slots filled by `pct` descending, index ascending).
/// - Accumulates `omitted_windows` (`+= newly_omitted`), `highest_pct` (`max(prev, full_max)`), and
///   `omitted_max_pct` (`max(prev, newly_omitted_max)`) across every stage so quota warnings are NEVER lost!
fn cap_provider_windows_to_limit(v: &mut Value, limit: usize) {
    let cap_obj = |obj: &mut serde_json::Map<String, Value>| {
        if let Some(arr) = obj.get_mut("windows").and_then(Value::as_array_mut) {
            if arr.len() > limit {
                let full_max = arr
                    .iter()
                    .filter_map(|w| {
                        w.get("pct")
                            .and_then(Value::as_f64)
                            .filter(|p| p.is_finite())
                    })
                    .reduce(f64::max);
                let dropped = (arr.len() - limit) as u64;
                let pairs: Vec<(&str, f64)> = arr
                    .iter()
                    .map(|item| {
                        let lbl = item.get("label").and_then(Value::as_str).unwrap_or("");
                        let pct = item
                            .get("pct")
                            .and_then(Value::as_f64)
                            .filter(|p| p.is_finite())
                            .unwrap_or(f64::NEG_INFINITY);
                        (lbl, pct)
                    })
                    .collect();
                let keep_idxs = part::select_capped_window_indices(&pairs, limit);
                let mut slots: Vec<Option<Value>> =
                    std::mem::take(arr).into_iter().map(Some).collect();
                let mut kept = Vec::with_capacity(limit);
                for idx in keep_idxs {
                    if let Some(item) = slots[idx].take() {
                        kept.push(item);
                    }
                }
                let newly_omitted_max = slots
                    .into_iter()
                    .flatten()
                    .filter_map(|w| {
                        w.get("pct")
                            .and_then(Value::as_f64)
                            .filter(|p| p.is_finite())
                    })
                    .reduce(f64::max);
                *arr = kept;
                let prev = obj
                    .get("omitted_windows")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                obj.insert(
                    "omitted_windows".into(),
                    json!(prev.saturating_add(dropped)),
                );
                if let Some(hp) = full_max {
                    let prev_hp = obj
                        .get("highest_pct")
                        .and_then(Value::as_f64)
                        .filter(|p| p.is_finite());
                    let merged = prev_hp.map_or(hp, |p| p.max(hp));
                    obj.insert("highest_pct".into(), json!(merged));
                }
                if let Some(om) = newly_omitted_max {
                    let prev_om = obj
                        .get("omitted_max_pct")
                        .and_then(Value::as_f64)
                        .filter(|p| p.is_finite());
                    let merged = prev_om.map_or(om, |p| p.max(om));
                    obj.insert("omitted_max_pct".into(), json!(merged));
                }
            }
        }
    };
    for provider in ["claude", "codex", "gemini"] {
        if let Some(usage) = v.get_mut(provider).and_then(|p| p.get_mut("usage")) {
            if let Some(obj) = usage.as_object_mut() {
                cap_obj(obj);
                if let Some(stale) = obj.get_mut("stale").and_then(Value::as_object_mut) {
                    cap_obj(stale);
                }
            }
        }
    }
}

fn effective_max_frame_bytes() -> usize {
    #[cfg(feature = "test-endpoints")]
    if let Ok(raw) = std::env::var("AGENT_USAGE_TEST_MAX_FRAME_BYTES") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            return n.clamp(512, MAX_FRAME_BYTES);
        }
    }
    MAX_FRAME_BYTES
}

/// Serialize `v` strictly within `max_bytes` (R2-07) after enforcing per-provider quota window
/// cardinality caps (`MAX_WINDOWS_PER_PROVIDER = 32`, R13-10). On the fast path (all normal
/// snapshots), returns immediately. If serialized output exceeds `max_bytes`, progressively trims
/// optional detail lists, strips stale caches, bounds strings, and sets `"truncated": true` so
/// every emitted NDJSON line and saved snapshot stays valid and <= 1 MiB.
pub fn serialize_bounded(v: &mut Value, pretty: bool, max_bytes: usize) -> String {
    cap_provider_windows_to_limit(v, part::MAX_WINDOWS_PER_PROVIDER);
    let s = serialize_json(v, pretty);
    if s.len() <= max_bytes {
        return s;
    }

    // Switch to compact encoding first and mark truncated.
    v["truncated"] = json!(true);
    let s = serialize_json(v, false);
    if s.len() <= max_bytes {
        return s;
    }

    // Stage 1: trim optional detail lists while preserving aggregate counts & summaries.
    for (sessions_cap, drops_cap, events_cap) in [(16usize, 20usize, 10usize), (0, 0, 0)] {
        trim_array_head(
            &mut v["claude"]["workers"]["server"]["sessions"],
            sessions_cap,
        );
        trim_array_head(
            &mut v["claude"]["workers"]["sessions"]["not_connected"],
            sessions_cap,
        );
        trim_array_tail(
            &mut v["claude"]["workers"]["server"]["drops_today"],
            drops_cap,
        );
        trim_array_tail(
            &mut v["gemini"]["workers"]["daemon"]["drops_today"],
            drops_cap,
        );
        trim_array_tail(
            &mut v["codex"]["workers"]["watchdog"]["events_today"]["recent"],
            events_cap,
        );
        let s = serialize_json(v, false);
        if s.len() <= max_bytes {
            return s;
        }
    }

    // Stage 2: drop nested stale payloads and apply utilization-aware 16-window cap (R16-08).
    for path in [
        ("claude", "usage"),
        ("codex", "usage"),
        ("codex", "tokens"),
        ("gemini", "usage"),
    ] {
        if let Some(obj) = v[path.0][path.1].as_object_mut() {
            obj.remove("stale");
        }
    }
    cap_provider_windows_to_limit(v, 16);
    let s = serialize_json(v, false);
    if s.len() <= max_bytes {
        return s;
    }

    // Stage 3: apply utilization-aware window capping BEFORE clamping arbitrary strings/arrays so
    // quota warning metadata (`omitted_windows`, `omitted_max_pct`, `highest_pct`) is accumulated (R16-08).
    for (max_str, max_arr) in [(256usize, 16usize), (64, 4)] {
        cap_provider_windows_to_limit(v, max_arr);
        clamp_strings_and_arrays(v, max_str, max_arr);
        let s = serialize_json(v, false);
        if s.len() <= max_bytes {
            return s;
        }
    }

    // Final safety net: emit minimal valid bounded frame preserving generated_at, pending, and _meta.
    let mut minimal = json!({
        "generated_at": v["generated_at"],
        "truncated": true,
    });
    if let Some(p) = v.get("pending") {
        minimal["pending"] = p.clone();
    }
    if let Some(m) = v.get("_meta") {
        minimal["_meta"] = m.clone();
    }
    let s = serialize_json(&minimal, false);
    if s.len() <= max_bytes {
        s
    } else {
        r#"{"truncated":true}"#.into()
    }
}

fn write_line(v: &mut Value, pretty: bool) {
    // Reserve 1 byte for the trailing newline so the entire NDJSON line is strictly <= max frame budget.
    let text = serialize_bounded(v, pretty, effective_max_frame_bytes() - 1);
    // Not println!: a reader that went away must not turn into a panic (abort).
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
}

fn tracker_config() -> Option<Value> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".config"));
    read_json(&dir.join("ai-tracker/config.json"))
}

fn build_cache_meta(out: &Value, collection_day: &str, midnight: i64, collected_at: i64) -> Value {
    let mut accounts = serde_json::Map::new();
    for provider in ["claude", "codex", "gemini"] {
        if let Some(id) = account_identity_key(&out[provider]["account"]) {
            accounts.insert(provider.to_string(), json!(id));
        }
    }
    json!({
        "day": midnight,
        "collection_day": collection_day,
        "collected_at": collected_at,
        "accounts": accounts,
    })
}

/// Stamp run-start collection day/timestamp onto every emitted frame and its daily token parts
/// so a stream started before midnight never mislabels yesterday's totals after midnight (R4-10).
fn stamp_frame_collection_meta(
    v: &mut Value,
    collection_day: &str,
    midnight: i64,
    collected_at: i64,
) {
    v["collected_at"] = json!(collected_at);
    v["collection_day"] = json!(collection_day);
    v["_meta"] = build_cache_meta(v, collection_day, midnight, collected_at);
    for provider in ["claude", "codex", "gemini"] {
        if let Some(tok) = v[provider]["tokens"].as_object_mut() {
            if !tok.contains_key("error") {
                tok.entry("collection_day".to_string())
                    .or_insert_with(|| json!(collection_day));
                tok.entry("collected_at".to_string())
                    .or_insert_with(|| json!(collected_at));
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = parse_cli(&args);
    if opts.help {
        println!(
            "Usage: agent-usage [--stream] [--pretty] [--offline] [--help] [--version]\n\n\
             Options:\n  \
             --stream    Emit newline-delimited JSON snapshots as each probe finishes\n  \
             --pretty    Pretty-print JSON output (ignored when --stream is set)\n  \
             --offline   Skip live cloud usage APIs\n  \
             -h, --help  Show this help message and exit\n  \
             -V, --version  Show version and exit"
        );
        return;
    }
    if opts.version {
        println!("agent-usage {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // The process holds login tokens: no core dumps (and no ptrace by other processes).
    // SAFETY: prctl with integer arguments has no memory-safety preconditions.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    let t0 = Instant::now();
    if env_on("AGENT_USAGE_TRACE") {
        init_trace(t0);
    }
    let stream = opts.stream;
    let pretty = opts.pretty;
    let offline = is_offline();
    let h = home();
    let cache = cache_dir(&h);
    let (date, midnight) = today();
    let collected_at = now();
    trace(format!("today: {date} {midnight}"));
    let cfg = tracker_config();
    let live_claude = claude_live_enabled(cfg.as_ref());
    let live_gemini = gemini_live_enabled(cfg.as_ref());

    // Fast local files (< 1 ms, O_NOFOLLOW | O_NONBLOCK, capped 4 MiB).
    let creds = read_creds(&h.join(".claude/.credentials.json"), live_claude);
    let settings = read_json(&h.join(".claude/settings.json"));
    let gemini_settings = read_json(&h.join(".gemini/antigravity-cli/settings.json"));
    let last_snap = cache.as_ref().and_then(|d| read_cache_json(d, LAST_FILE));
    let prev = if stream { last_snap.as_ref() } else { None };
    let claude_oauth_acct = read_oauth_account(&h);
    let claude_acct_direct = claude_account_direct(
        &h,
        creds.as_ref(),
        settings.as_ref(),
        claude_oauth_acct.as_ref(),
    );
    let need_claude_cli = claude_acct_direct.is_none();
    let auto = settings
        .as_ref()
        .and_then(|v| v["remoteControlAtStartup"].as_bool())
        .unwrap_or(false);
    let relay_held = relay_held_by(&runtime_dir(), now());

    let (h_ref, creds_ref, date_ref, gset_ref, oauth_ref, last_snap_ref) = (
        h.as_path(),
        creds.as_ref(),
        date.as_str(),
        gemini_settings.as_ref(),
        claude_oauth_acct.as_ref(),
        last_snap.as_ref(),
    );

    let (tx, rx) = mpsc::channel::<(Part, Value)>();
    let procs_gate: Arc<(Mutex<Option<Arc<ProcScan>>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));

    let mut out = thread::scope(|s| {
        // 1) Spawn EVERY blocking or slow probe immediately from t0 so nothing stalls Frame 1 (R2-06).
        // Process scan + Claude session discovery run completely off the main thread!
        {
            let tx = tx.clone();
            let gate = Arc::clone(&procs_gate);
            s.spawn(move || {
                let ps = Arc::new(scan_processes());
                trace("proc scan: done");
                {
                    let (lock, cv) = &*gate;
                    if let Ok(mut g) = lock.lock() {
                        *g = Some(Arc::clone(&ps));
                    }
                    cv.notify_all();
                }
                let _ = tx.send((Part::CodexService, proc_scan::codex_service_from_scan(&ps)));
                let _ = tx.send((
                    Part::GeminiSessions,
                    if ps.scan_ok {
                        json!({
                            "total": ps.agy_total,
                            "connected": ps.agy_connected,
                        })
                    } else {
                        json!({
                            "total": 0,
                            "connected": 0,
                            "observation": ObservationState::Unavailable,
                        })
                    },
                ));
                let sessions = if ps.scan_ok {
                    claude_sessions(h_ref, &ps.claude_cli_pids)
                } else {
                    json!({
                        "total": 0,
                        "connected": 0,
                        "not_connected": [],
                        "observation": ObservationState::Unavailable,
                    })
                };
                trace("claude sessions: done");
                let _ = tx.send((Part::ClaudeSessions, sessions));
            });
        }

        // Claude account + identity-gated live usage (R2-01):
        // When CLI fallback is required, resolve active account FIRST before any usage/stale lookup.
        if need_claude_cli {
            if !live_claude {
                let _ = tx.send((Part::ClaudeUsage, json!({ "off": true })));
            }
            let tx = tx.clone();
            s.spawn(move || {
                trace("claude account: falling back to `claude auth status`");
                let acct = claude_account_cli(creds_ref, oauth_ref);
                trace("claude account cli: done");
                let _ = tx.send((Part::ClaudeAccount, acct.clone()));
                if live_claude {
                    let v = claude_usage_for_account(creds_ref, oauth_ref, &acct, true);
                    trace("claude usage: done");
                    let _ = tx.send((Part::ClaudeUsage, v));
                }
            });
        } else if let Some(ref direct_acct) = claude_acct_direct {
            let tx = tx.clone();
            let acct = direct_acct.clone();
            s.spawn(move || {
                let v = claude_usage_for_account(creds_ref, oauth_ref, &acct, live_claude);
                trace("claude usage: done");
                let _ = tx.send((Part::ClaudeUsage, v));
            });
        }

        {
            let tx = tx.clone();
            s.spawn(move || {
                let gcreds = load_gemini_creds(h_ref, gset_ref, live_gemini);
                let acct = gemini_account(&gcreds, last_snap_ref);
                trace("gemini account: done");
                let _ = tx.send((Part::GeminiAccount, acct));
                let usage = gemini_usage(&gcreds, live_gemini);
                trace("gemini usage: done");
                let _ = tx.send((Part::GeminiUsage, usage));
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                codex_api(date_ref, midnight, collected_at, &tx);
                trace("codex rpc: done");
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                let r = tokens::claude_tokens_today(h_ref, midnight);
                trace(&r.trace);
                let _ = tx.send((Part::ClaudeTokens, r.value));
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                let r = tokens::gemini_tokens_today(h_ref, midnight);
                trace(&r.trace);
                let _ = tx.send((Part::GeminiTokens, r.value));
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                let v = claude_drops(midnight);
                trace("claude drops: done");
                let _ = tx.send((Part::ClaudeDrops, v));
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                let v = codex_events(midnight);
                trace("codex events: done");
                let _ = tx.send((Part::CodexEvents, v));
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                let v = gemini_drops(midnight);
                trace("gemini drops: done");
                let _ = tx.send((Part::GeminiDrops, v));
            });
        }
        {
            let tx = tx.clone();
            s.spawn(move || {
                let active = sshd_active();
                let obs = if active.is_some() {
                    ObservationState::Verified
                } else {
                    ObservationState::Unavailable
                };
                let _ = tx.send((
                    Part::CodexSsh,
                    json!({ "active": active, "observation": obs }),
                ));
            });
        }

        // Start systemd & codex journal immediately alongside background /proc scan.
        let units_h = s.spawn(|| {
            let u = user_units();
            trace("systemctl --user show: done");
            u
        });
        let jcodex_h = s.spawn(|| {
            let l = journal_lines_checked(CODEX_UNIT, "30", TIMEOUT);
            trace("journalctl codex: done");
            l
        });

        // Coordinator for systemd-dependent workers: joins `units` promptly, spawns invocation-scoped
        // Claude journal, Gemini journal, Codex watchdog, and (once procs arrive) Rex passive+live!
        {
            let tx = tx.clone();
            let gate = Arc::clone(&procs_gate);
            s.spawn(move || {
                let units = units_h.join().unwrap_or_default();
                let (gem_active, gem_svc_state) = units.unit_state(GEMINI_UNIT);
                let gem_since = if gem_active == Some(true) {
                    units.stamp(GEMINI_UNIT, "ActiveEnterTimestamp")
                } else {
                    None
                };
                let gem_inv = if gem_active == Some(true) {
                    units.prop(GEMINI_UNIT, "InvocationID").map(str::to_string)
                } else {
                    None
                };
                let (claude_active, claude_svc_state) = units.unit_state(CLAUDE_UNIT);
                let claude_since = if claude_active == Some(true) {
                    units.stamp(CLAUDE_UNIT, "ActiveEnterTimestamp")
                } else {
                    None
                };
                let claude_inv = if claude_active == Some(true) {
                    units.prop(CLAUDE_UNIT, "InvocationID").map(str::to_string)
                } else {
                    None
                };
                let (timer_active, timer_state) = units.unit_state(CODEX_TIMER);
                let wd_last_run = units.stamp(CODEX_UNIT, "ExecMainExitTimestamp");
                let wd_last_ok = units
                    .prop(CODEX_UNIT, "Result")
                    .filter(|s| !s.is_empty())
                    .map(|v| v == "success");
                let wd_obs = if timer_active.is_some() {
                    ObservationState::Verified
                } else if matches!(timer_state, "activating" | "deactivating" | "reloading") {
                    ObservationState::Unverified
                } else {
                    ObservationState::Unavailable
                };

                thread::scope(|inner| {
                    // Rex passive + live (waits for `procs_gate`, never blocking Claude/Gemini/Codex)
                    {
                        let tx_rex = tx.clone();
                        let units_ref = &units;
                        let gate_ref = &gate;
                        inner.spawn(move || {
                            let ps = {
                                let (lock, cv) = &**gate_ref;
                                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                while g.is_none() {
                                    g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                                }
                                g.clone().unwrap()
                            };
                            let (rex_val, rex_live_task) = rex::collect_rex_passive(units_ref, &ps);
                            let has_live = rex_live_task.is_some();
                            let _ = tx_rex.send((
                                Part::RexPassive,
                                json!({ "rex": rex_val, "has_live": has_live }),
                            ));
                            trace("rex passive: done");
                            if let Some(task) = rex_live_task {
                                let v = rex::enrich_rex_live(rex_val, task);
                                trace("rex live: done");
                                let _ = tx_rex.send((Part::RexLive, v));
                            }
                        });
                    }
                    {
                        let tx_g = tx.clone();
                        inner.spawn(move || {
                            let daemon = if gem_active == Some(true) {
                                let rec = journal_unit_records(
                                    GEMINI_UNIT,
                                    "60",
                                    gem_inv.as_deref(),
                                    TIMEOUT,
                                );
                                trace("journalctl gemini: done");
                                match rec {
                                    Some(out) => gemini_daemon_from_entries(
                                        gem_active,
                                        gem_svc_state,
                                        gem_since,
                                        out.invocation_scoped,
                                        Some(&out.entries),
                                    ),
                                    None => gemini_daemon_from_entries(
                                        gem_active,
                                        gem_svc_state,
                                        gem_since,
                                        false,
                                        None,
                                    ),
                                }
                            } else {
                                gemini_daemon_from_entries(
                                    gem_active,
                                    gem_svc_state,
                                    None,
                                    false,
                                    Some(&[]),
                                )
                            };
                            let _ = tx_g.send((Part::GeminiDaemon, daemon));
                        });
                    }
                    {
                        let tx_c = tx.clone();
                        inner.spawn(move || {
                            let server = if claude_active == Some(true) {
                                let rec = journal_unit_records(
                                    CLAUDE_UNIT,
                                    claude::CLAUDE_JOURNAL_TAIL_LIMIT_STR,
                                    claude_inv.as_deref(),
                                    TIMEOUT,
                                );
                                trace("journalctl claude: done");
                                match rec {
                                    Some(out) => claude_server_from_entries_with_truncation(
                                        claude_active,
                                        claude_svc_state,
                                        claude_since,
                                        out.invocation_scoped,
                                        Some(&out.entries),
                                        out.raw_record_count >= claude::CLAUDE_JOURNAL_TAIL_LIMIT,
                                    ),
                                    None => claude_server_from_entries(
                                        claude_active,
                                        claude_svc_state,
                                        claude_since,
                                        false,
                                        None,
                                    ),
                                }
                            } else {
                                claude_server_from_entries(
                                    claude_active,
                                    claude_svc_state,
                                    None,
                                    false,
                                    Some(&[]),
                                )
                            };
                            let _ = tx_c.send((Part::ClaudeServer, server));
                        });
                    }
                    {
                        let tx_w = tx.clone();
                        inner.spawn(move || {
                            let codex_lines = jcodex_h.join().ok().flatten();
                            let last = codex_lines.and_then(|ls| {
                                ls.into_iter()
                                    .rev()
                                    .find(|l| {
                                        !(l.starts_with("Starting ")
                                            || l.starts_with("Finished ")
                                            || l.contains("Consumed ")
                                            || l.starts_with("Stopped "))
                                    })
                                    .map(|l| classify_watchdog_message(&l).1)
                            });
                            let _ = tx_w.send((
                                Part::CodexWatchdog,
                                json!({
                                    "timer_active": timer_active,
                                    "timer_state": timer_state,
                                    "last_run": wd_last_run,
                                    "last_ok": wd_last_ok,
                                    "last_message": last,
                                    "observation": wd_obs,
                                }),
                            ));
                        });
                    }
                });
            });
        }
        drop(tx);

        let mut out = json!({
            "generated_at": now(),
            "claude": {
                "account": claude_acct_direct.clone().unwrap_or(Value::Null),
                "usage": null,
                "tokens": null,
                "workers": {
                    "server": {
                        "service_active": null,
                        "service_state": "pending",
                        "since": null,
                        "state": null,
                        "capacity": null,
                        "capacity_verified": false,
                        "link": null,
                        "sessions": [],
                        "drops_today": null,
                        "observation": ObservationState::Pending,
                    },
                    "sessions": { "total": 0, "connected": 0, "not_connected": [], "observation": ObservationState::Pending },
                    "auto_connect": auto,
                },
            },
            "codex": {
                "account": null,
                "usage": null,
                "tokens": null,
                "workers": {
                    "service": { "running": null, "service_state": "pending", "since": null, "relay": null, "observation": ObservationState::Pending },
                    "stray_servers": 0,
                    "watchdog": {
                        "timer_active": null,
                        "last_run": null,
                        "last_ok": null,
                        "last_message": null,
                        "relay_held_by": relay_held,
                        "events_today": null,
                        "observation": ObservationState::Pending,
                    },
                    "ssh": { "active": null, "observation": ObservationState::Pending },
                },
            },
            "gemini": {
                "account": null,
                "usage": null,
                "tokens": null,
                "workers": {
                    "daemon": {
                        "service_active": null,
                        "service_state": "pending",
                        "since": null,
                        "state": null,
                        "instance_name": null,
                        "link": null,
                        "drops_today": null,
                        "observation": ObservationState::Pending,
                    },
                    "sessions": { "total": 0, "connected": 0, "observation": ObservationState::Pending },
                },
            },
            "rex": { "installed": null, "state": "unreadable", "observation": ObservationState::Pending },
        });

        let mut pending: Vec<Part> = vec![
            Part::ClaudeSessions,
            Part::CodexService,
            Part::GeminiSessions,
            Part::ClaudeServer,
            Part::ClaudeTokens,
            Part::ClaudeDrops,
            Part::CodexAccount,
            Part::CodexRelay,
            Part::CodexWatchdog,
            Part::CodexEvents,
            Part::CodexSsh,
            Part::GeminiAccount,
            Part::GeminiDaemon,
            Part::GeminiTokens,
            Part::GeminiDrops,
            Part::RexPassive,
            Part::RexLive,
            Part::ClaudeUsage,
            Part::CodexUsage,
            Part::CodexTokens,
            Part::GeminiUsage,
        ];
        if need_claude_cli {
            pending.insert(0, Part::ClaudeAccount);
        }

        let apply = |out: &mut Value, pending: &mut Vec<Part>, (p, v): (Part, Value)| {
            if p == Part::RexPassive {
                let has_live = v["has_live"].as_bool().unwrap_or(false);
                if let Some(rex_v) = v.get("rex").cloned() {
                    Part::RexPassive.apply(out, rex_v);
                }
                pending.retain(|x| *x != Part::RexPassive);
                if !has_live {
                    pending.retain(|x| *x != Part::RexLive);
                }
                return;
            }
            p.apply(out, v);
            pending.retain(|x| *x != p);
        };

        let frame = |out: &Value, pending: &[Part]| {
            let mut f = out.clone();
            for &p in pending {
                if let Some(ph) =
                    prev.and_then(|pr| p.placeholder_from_prev(out, pr, pending, midnight))
                {
                    p.apply(&mut f, ph);
                }
            }
            f["generated_at"] = json!(now());
            let keys: Vec<&'static str> = pending.iter().map(|p| p.key()).collect();
            f["pending"] = json!(keys);
            stamp_frame_collection_meta(&mut f, date_ref, midnight, collected_at);
            write_line(&mut f, pretty);
        };

        if stream {
            let soft_left = |pending: &[Part]| pending.iter().any(|p| p.is_soft());
            while soft_left(&pending) {
                let rem = (t0 + SOFT_WAIT).saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                match rx.recv_timeout(rem) {
                    Ok(m) => apply(&mut out, &mut pending, m),
                    Err(_) => break,
                }
            }
            // Drain anything already ready without ever waiting past SOFT_WAIT.
            while let Ok(m) = rx.try_recv() {
                apply(&mut out, &mut pending, m);
            }
            if !pending.is_empty() {
                frame(&out, &pending);
                trace(format!("frame: first, {} pending", pending.len()));
            }
        }

        while !pending.is_empty() {
            let Ok(m) = rx.recv() else { break };
            apply(&mut out, &mut pending, m);
            while let Ok(m) = rx.try_recv() {
                apply(&mut out, &mut pending, m);
            }
            if stream && !pending.is_empty() {
                frame(&out, &pending);
                trace(format!("frame: {} pending", pending.len()));
            }
        }

        for p in std::mem::take(&mut pending) {
            if p != Part::RexLive {
                p.apply(&mut out, p.default_value());
            }
        }
        out["generated_at"] = json!(now());
        out
    });

    stamp_frame_collection_meta(&mut out, &date, midnight, collected_at);
    if stream {
        out["pending"] = json!([]);
        write_line(&mut out, pretty);
        if let Some(obj) = out.as_object_mut() {
            obj.remove("pending");
        }
    } else {
        write_line(&mut out, pretty);
    }
    if !offline {
        if let Some(d) = &cache {
            let mut to_cache = out;
            rex::redact_rex_for_cache(&mut to_cache);
            stamp_frame_collection_meta(&mut to_cache, &date, midnight, collected_at);
            let bounded = serialize_bounded(&mut to_cache, false, effective_max_frame_bytes());
            write_private(d, LAST_FILE, bounded.as_bytes());
        }
    }
    flush_trace();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_flags_force_compact_ndjson_with_stream_and_support_help_version() {
        let s = |v: &[&str]| parse_cli(&v.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(
            s(&["--stream", "--pretty"]),
            CliOpts {
                help: false,
                version: false,
                stream: true,
                pretty: false
            }
        );
        assert_eq!(
            s(&["--pretty", "--stream"]),
            CliOpts {
                help: false,
                version: false,
                stream: true,
                pretty: false
            }
        );
        assert_eq!(
            s(&["--pretty"]),
            CliOpts {
                help: false,
                version: false,
                stream: false,
                pretty: true
            }
        );
        assert!(s(&["--help"]).help);
        assert!(s(&["-h"]).help);
        assert!(s(&["--version"]).version);
        assert!(s(&["-V"]).version);
    }

    #[test]
    fn serialize_bounded_enforces_1mib_cap_and_marks_truncated() {
        let big_sessions: Vec<String> = (0..12_000)
            .map(|i| format!("session-{i:05}-{}", "x".repeat(120)))
            .collect();
        let mut snap = json!({
            "generated_at": 1_763_600_000,
            "pending": [],
            "claude": {
                "workers": {
                    "server": {
                        "sessions": big_sessions,
                        "drops_today": [],
                        "drops_count_today": 5,
                        "longest_drop_sec_today": 42,
                    },
                    "sessions": { "total": 12_000, "connected": 0, "not_connected": [] }
                }
            },
            "codex": { "workers": { "watchdog": { "events_today": { "restarts": 1, "relay_misses": 2, "recent": [] } } } },
            "gemini": { "workers": { "daemon": { "drops_today": [] } } }
        });
        let raw_len = serde_json::to_string(&snap).unwrap().len();
        assert!(
            raw_len > MAX_FRAME_BYTES,
            "fixture must exceed 1 MiB (was {raw_len})"
        );

        let bounded = serialize_bounded(&mut snap, false, MAX_FRAME_BYTES - 1);
        assert!(
            bounded.len() < MAX_FRAME_BYTES,
            "bounded frame exceeded 1 MiB: {}",
            bounded.len()
        );
        let parsed: Value = serde_json::from_str(&bounded).expect("must remain valid JSON");
        assert_eq!(parsed["truncated"], true);
        assert_eq!(
            parsed["claude"]["workers"]["server"]["drops_count_today"], 5,
            "aggregate drop counts must survive detail trimming"
        );
    }

    #[test]
    fn serialize_bounded_caps_windows_at_32_independently_of_1mib_budget() {
        let mut windows_500: Vec<Value> = vec![
            json!({ "label": "5-hour", "pct": 7.0, "resets_at": 1_763_610_000 }),
            json!({ "label": "Weekly", "pct": 11.0, "resets_at": 1_763_610_000 }),
        ];
        for i in 0..497 {
            windows_500.push(json!({ "label": format!("Weekly · Model {i:03}"), "pct": (i % 90) as f64, "resets_at": 1_763_610_000 }));
        }
        windows_500.push(
            json!({ "label": "Weekly · Saturated", "pct": 100.0, "resets_at": 1_763_610_000 }),
        );
        let mut snap = json!({
            "generated_at": 1_763_600_000,
            "pending": [],
            "codex": { "usage": { "windows": windows_500 } },
        });
        let raw_len = serde_json::to_string(&snap).unwrap().len();
        assert!(
            raw_len < MAX_FRAME_BYTES,
            "500-window fixture should be well under 1 MiB (was {raw_len})"
        );

        let bounded = serialize_bounded(&mut snap, false, MAX_FRAME_BYTES - 1);
        let parsed: Value = serde_json::from_str(&bounded).expect("valid JSON");
        let kept = parsed["codex"]["usage"]["windows"].as_array().unwrap();
        assert_eq!(kept.len(), part::MAX_WINDOWS_PER_PROVIDER);
        assert_eq!(kept[0]["label"], "5-hour");
        assert_eq!(kept[1]["label"], "Weekly");
        assert_eq!(kept[2]["label"], "Weekly · Saturated");
        assert_eq!(kept[2]["pct"], 100.0);
        assert_eq!(
            parsed["codex"]["usage"]["omitted_windows"],
            500 - part::MAX_WINDOWS_PER_PROVIDER
        );
        assert_eq!(parsed["codex"]["usage"]["highest_pct"], 100.0);
        assert!(
            parsed.get("truncated").is_none(),
            "per-provider window cap should operate cleanly without tripping byte truncation"
        );

        // R15-07 / Neon R15-05: 32 duplicate `"5-hour"` windows at 2% + 1 window at 100% MUST
        // reserve AT MOST 1 `"5-hour"` slot and retain the 100% window in BOTH live and stale!
        let mut dup_windows: Vec<Value> = (0..32)
            .map(|_| json!({ "label": "5-hour", "pct": 2.0, "resets_at": 1_763_610_000 }))
            .collect();
        dup_windows.push(
            json!({ "label": "Weekly · Saturated", "pct": 100.0, "resets_at": 1_763_610_000 }),
        );
        let mut dup_snap = json!({
            "generated_at": 1_763_600_000,
            "pending": [],
            "codex": { "usage": { "windows": dup_windows.clone(), "stale": { "windows": dup_windows } } },
        });
        let dup_bounded = serialize_bounded(&mut dup_snap, false, MAX_FRAME_BYTES - 1);
        let dup_parsed: Value = serde_json::from_str(&dup_bounded).expect("valid JSON");
        for path in [
            &dup_parsed["codex"]["usage"],
            &dup_parsed["codex"]["usage"]["stale"],
        ] {
            let kept_d = path["windows"].as_array().unwrap();
            assert_eq!(kept_d.len(), part::MAX_WINDOWS_PER_PROVIDER);
            assert_eq!(kept_d[0]["label"], "5-hour");
            assert_eq!(kept_d[1]["label"], "Weekly · Saturated");
            assert_eq!(kept_d[1]["pct"], 100.0);
            assert_eq!(path["highest_pct"], 100.0);
            assert_eq!(path["omitted_windows"], 1);
            assert_eq!(path["omitted_max_pct"], 2.0);
        }

        // R16-07: Whitespace/case primary label variants (`"Weekly"`, `" Weekly"`, `"Weekly "`,
        // `"  Weekly"`) share 1 canonical primary slot and retain the 100% secondary window.
        let ws_labels = ["Weekly", " Weekly", "Weekly ", "  Weekly"];
        let mut ws_windows: Vec<Value> = (0..32)
            .map(|i| json!({ "label": ws_labels[i % ws_labels.len()], "pct": 2.0, "resets_at": 1_763_610_000 }))
            .collect();
        ws_windows.push(
            json!({ "label": "Weekly · Saturated", "pct": 100.0, "resets_at": 1_763_610_000 }),
        );
        let mut ws_snap = json!({
            "generated_at": 1_763_600_000,
            "pending": [],
            "codex": { "usage": { "windows": ws_windows } },
        });
        let ws_bounded = serialize_bounded(&mut ws_snap, false, MAX_FRAME_BYTES - 1);
        let ws_parsed: Value = serde_json::from_str(&ws_bounded).expect("valid JSON");
        let kept_ws = ws_parsed["codex"]["usage"]["windows"].as_array().unwrap();
        assert_eq!(kept_ws.len(), part::MAX_WINDOWS_PER_PROVIDER);
        assert_eq!(kept_ws[0]["label"], "Weekly");
        assert_eq!(kept_ws[1]["label"], "Weekly · Saturated");
        assert_eq!(kept_ws[1]["pct"], 100.0);
        assert_eq!(ws_parsed["codex"]["usage"]["highest_pct"], 100.0);
        assert_eq!(ws_parsed["codex"]["usage"]["omitted_windows"], 1);

        // R16-08: Emergency byte-budget trimming (Stage 2 -> 16 windows, Stage 3 -> 4 windows) MUST
        // reuse utilization-aware capping AND accumulate `omitted_windows`, `omitted_max_pct`, and
        // `highest_pct` — 16 low-usage (2%) windows + a 17th saturated (100%) window MUST NEVER lose
        // the 100% saturation signal!
        let mut w17: Vec<Value> = (0..16)
            .map(|i| json!({ "label": format!("Weekly · Model {i:02}"), "pct": 2.0, "resets_at": 1_763_610_000 }))
            .collect();
        w17.push(
            json!({ "label": "Weekly · Saturated", "pct": 100.0, "resets_at": 1_763_610_000 }),
        );
        // Stage 2 (16-window emergency trim triggered by large stale payload + tight budget):
        let mut s2_snap = json!({
            "generated_at": 1_763_600_000,
            "pending": [],
            "codex": {
                "usage": {
                    "windows": w17.clone(),
                    "stale": { "note": "x".repeat(4000) }
                }
            },
        });
        let s2_bounded = serialize_bounded(&mut s2_snap, false, 1800);
        let s2_parsed: Value = serde_json::from_str(&s2_bounded).expect("valid JSON");
        assert_eq!(s2_parsed["truncated"], true);
        let s2_u = &s2_parsed["codex"]["usage"];
        let s2_w = s2_u["windows"].as_array().unwrap();
        assert_eq!(s2_w.len(), 16);
        assert_eq!(
            s2_w[0]["label"], "Weekly · Saturated",
            "R16-08 Stage 2 emergency trim MUST keep the 17th saturated 100% window!"
        );
        assert_eq!(s2_w[0]["pct"], 100.0);
        assert_eq!(s2_u["omitted_windows"], 1);
        assert_eq!(s2_u["omitted_max_pct"], 2.0);
        assert_eq!(s2_u["highest_pct"], 100.0);

        // Stage 3 (4-window emergency trim triggered by tighter budget + bloat field):
        let mut s3_snap = json!({
            "generated_at": 1_763_600_000,
            "pending": [],
            "codex": {
                "usage": {
                    "windows": w17,
                    "extra_bloat": "b".repeat(800)
                }
            },
        });
        let s3_bounded = serialize_bounded(&mut s3_snap, false, 900);
        let s3_parsed: Value = serde_json::from_str(&s3_bounded).expect("valid JSON");
        assert_eq!(s3_parsed["truncated"], true);
        let s3_u = &s3_parsed["codex"]["usage"];
        let s3_w = s3_u["windows"].as_array().unwrap();
        assert_eq!(s3_w.len(), 4);
        assert_eq!(
            s3_w[0]["label"], "Weekly · Saturated",
            "R16-08 Stage 3 emergency trim MUST keep the 100% window and accumulate omissions!"
        );
        assert_eq!(s3_w[0]["pct"], 100.0);
        assert_eq!(s3_u["omitted_windows"], 13);
        assert_eq!(s3_u["omitted_max_pct"], 2.0);
        assert_eq!(s3_u["highest_pct"], 100.0);
    }

    #[test]
    fn frame_collection_meta_anchors_to_run_start_across_midnight() {
        let midnight = 1_762_214_400i64; // 2025-11-04 00:00:00
        let run_start = midnight + 86_399; // 23:59:59
        let post_midnight_emit = midnight + 86_402; // 00:00:02 next day
        let mut frame = json!({
            "generated_at": post_midnight_emit,
            "pending": [],
            "claude": {
                "account": { "logged_in": true, "email": "a@example.com" },
                "tokens": { "today_total": 12300, "today_output": 2000, "today_uncached_input": 500 },
            },
            "codex": {
                "account": { "logged_in": true, "email": "a@example.com" },
                "tokens": { "today": 9000, "last_7_days": 50000, "lifetime": 900000 },
            },
            "gemini": {
                "account": { "logged_in": true, "email": "a@example.com" },
                "tokens": { "today_total": 4500, "today_output": 500, "today_uncached_input": 200 },
            },
        });
        stamp_frame_collection_meta(&mut frame, "2025-11-04", midnight, run_start);
        assert_eq!(frame["generated_at"], post_midnight_emit);
        assert_eq!(frame["collected_at"], run_start);
        assert_eq!(frame["collection_day"], "2025-11-04");
        assert_eq!(frame["_meta"]["day"], midnight);
        assert_eq!(frame["_meta"]["collection_day"], "2025-11-04");
        assert_eq!(frame["_meta"]["collected_at"], run_start);
        assert_eq!(frame["claude"]["tokens"]["collection_day"], "2025-11-04");
        assert_eq!(frame["claude"]["tokens"]["collected_at"], run_start);
        assert_eq!(frame["codex"]["tokens"]["collection_day"], "2025-11-04");
        assert_eq!(frame["gemini"]["tokens"]["collection_day"], "2025-11-04");
    }
}
