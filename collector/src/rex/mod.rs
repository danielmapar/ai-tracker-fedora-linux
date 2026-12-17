//! Rex Server status: zero-activation passive collection and `SO_PEERCRED`-verified live RPC.

mod parse;

use crate::part::ObservationState;
use crate::system::{
    journal_lines_timeout, parse_iso, runtime_dir, trace, ProcScan, RexProc, UnitsSnapshot,
    REX_SOCKET, REX_UNIT,
};
use crate::unix_socket::{connect_unix_nonblocking, ws_config, DeadlineStream};
use parse::{
    count_cgroup_terminals, derive_rex_state, normalize_tailscale_state, parse_exec_start_argv,
    parse_listen_paths_strict, valid_ts_https_url, valid_ts_login_url,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;

pub use parse::{is_rex_service_cgroup, parse_rex_args, paths_same, rex_terminal_from_cgroup};

/// Hard monotonic deadline covering connect, WebSocket upgrade, hello, and `server.status`.
const REX_RPC_BUDGET: Duration = Duration::from_millis(50);
/// Tight deadline for the rare `needs_login` journal fallback so Frame 1 never stalls.
const REX_JOURNAL_BUDGET: Duration = Duration::from_millis(120);
/// Cap incoming control messages so a misbehaving peer cannot exhaust memory.
const MAX_REX_MSG: usize = 128 * 1024;

/// Query `server.status` directly over a Rex-owned, `SO_PEERCRED`-verified Unix socket via `rex.control.v1`.
pub fn probe_rex_socket(path: &Path, budget: Duration) -> Option<Value> {
    let deadline = Instant::now() + budget;
    let inner = connect_unix_nonblocking(path, deadline).ok()?;
    let stream = DeadlineStream::new(inner, deadline);

    let mut req = "ws://localhost/api/control".into_client_request().ok()?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("rex.control.v1"),
    );

    let (mut ws, _) =
        tungstenite::client::client_with_config(req, stream, Some(ws_config(MAX_REX_MSG))).ok()?;

    let hello = json!({
        "type": "hello",
        "api_revision": 31,
        "api_min_revision": 0,
        "client": {
            "kind": "cli",
            "platform": "linux",
            "name": "agent-usage",
            "version": env!("CARGO_PKG_VERSION"),
        }
    });
    ws.send(tungstenite::Message::Text(hello.to_string()))
        .ok()?;

    let welcome = read_ws_json(&mut ws, deadline)?;
    if welcome["type"].as_str() != Some("welcome") {
        return None;
    }

    let status_req = json!({
        "type": "request",
        "id": "1",
        "method": "server.status",
        "payload": {}
    });
    ws.send(tungstenite::Message::Text(status_req.to_string()))
        .ok()?;

    for _ in 0..8 {
        if Instant::now() >= deadline {
            return None;
        }
        let msg = read_ws_json(&mut ws, deadline)?;
        if msg["type"].as_str() == Some("response") && msg["id"].as_str() == Some("1") {
            let _ = ws.close(None);
            if msg.get("error").is_some_and(|e| !e.is_null()) {
                return None;
            }
            return msg.get("payload").cloned().filter(|v| v.is_object());
        }
    }
    None
}

fn read_ws_json(
    ws: &mut tungstenite::WebSocket<DeadlineStream>,
    deadline: Instant,
) -> Option<Value> {
    for _ in 0..16 {
        if Instant::now() >= deadline {
            return None;
        }
        match ws.read().ok()? {
            tungstenite::Message::Text(t) => return serde_json::from_str(&t).ok(),
            tungstenite::Message::Close(_) => return None,
            _ => continue,
        }
    }
    None
}

fn login_url_from_journal() -> Option<String> {
    for line in journal_lines_timeout(REX_UNIT, "30", REX_JOURNAL_BUDGET)
        .into_iter()
        .rev()
    {
        if let Some(i) = line.find("https://login.tailscale.com/") {
            let cand = line[i..].split_whitespace().next().unwrap_or("");
            if let Some(valid) = valid_ts_login_url(cand) {
                return Some(valid);
            }
        }
    }
    None
}

pub struct RexLiveTask {
    sock_path: PathBuf,
    state: &'static str,
    svc_since: Option<i64>,
    proc_since: Option<i64>,
    ts_cfg: bool,
    ts_host: Option<String>,
}

/// Collect passive Rex status from already-fetched systemd properties, `/proc`, and cgroups.
pub fn collect_rex_passive(units: &UnitsSnapshot, ps: &ProcScan) -> (Value, Option<RexLiveTask>) {
    let prop = |u: &str, k: &str| units.prop(u, k).filter(|s| !s.is_empty());
    let svc_load_opt = prop(REX_UNIT, "LoadState");
    let sock_load_opt = prop(REX_SOCKET, "LoadState");
    let sock_load = sock_load_opt.unwrap_or("unknown");
    let svc_loaded = matches!(svc_load_opt, Some(s) if s != "not-found");
    let sock_loaded = matches!(sock_load_opt, Some(s) if s != "not-found");

    let svc_active_opt = svc_load_opt.and(prop(REX_UNIT, "ActiveState"));
    let svc_sub_opt = prop(REX_UNIT, "SubState");
    let sock_active_opt = prop(REX_SOCKET, "ActiveState");
    let sock_sub = prop(REX_SOCKET, "SubState");
    let sock_unit_file = prop(REX_SOCKET, "UnitFileState").unwrap_or("");
    let svc_unit_file = prop(REX_UNIT, "UnitFileState").unwrap_or("");
    let sock_usable = sock_loaded
        && sock_load != "masked"
        && sock_unit_file != "masked"
        && sock_unit_file != "masked-runtime";
    let sock_activating = matches!(sock_active_opt, Some("active" | "activating"))
        || matches!(sock_sub, Some("listening" | "running"));
    let sock_listen_raw = prop(REX_SOCKET, "Listen");
    let parsed_listen = sock_listen_raw.and_then(parse_listen_paths_strict);
    // R4-07: Contradictory or malformed Listen= evidence ALWAYS vetoes probing.
    let listen_malformed = sock_listen_raw.is_some() && parsed_listen.is_none();
    // R6-08: Inactive socket units are complete ONLY for `"dead" | "failed"` (never `"condition"`).
    let sock_sub_recognized = match sock_active_opt {
        Some("inactive") => matches!(sock_sub, Some("dead" | "failed")),
        _ => matches!(
            sock_sub,
            Some(
                "dead"
                    | "start-pre"
                    | "start-chown"
                    | "start-post"
                    | "listening"
                    | "running"
                    | "stop-pre"
                    | "stop-pre-sigterm"
                    | "stop-pre-sigkill"
                    | "stop-post"
                    | "final-sigterm"
                    | "final-sigkill"
                    | "failed"
                    | "cleaning"
            )
        ),
    };
    let sock_state_complete = sock_load_opt.is_some()
        && matches!(
            sock_active_opt,
            Some("active" | "inactive" | "activating" | "deactivating" | "failed" | "reloading")
        )
        && sock_sub_recognized;
    // R5-07: Require an EXPLICITLY recognized inactive substate ("dead" or "failed" ONLY —
    // reject None, "", "condition", or any other value) AND zero contradictory Listen= lines
    // before treating rex.socket as confirmed unactivatable.
    let sock_inactive_sub_ok = matches!(
        (sock_load_opt, sock_sub),
        (Some("not-found" | "masked"), Some("dead" | "failed"))
    );
    let sock_confirmed_unactivatable = !listen_malformed
        && sock_listen_raw.is_none()
        && matches!(sock_load_opt, Some("not-found" | "masked"))
        && sock_active_opt == Some("inactive")
        && sock_inactive_sub_ok;

    let main_pid: u32 = prop(REX_UNIT, "MainPID")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let restarts: u64 = prop(REX_UNIT, "NRestarts")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let result = prop(REX_UNIT, "Result").map(String::from);
    let svc_since = units.stamp(REX_UNIT, "ActiveEnterTimestamp");

    let matched_proc: Option<&RexProc> = if main_pid > 0 {
        ps.rex_servers.iter().find(|p| p.pid == main_pid)
    } else {
        None
    };
    let adhoc_proc: Option<&RexProc> = if !svc_loaded || svc_active_opt != Some("active") {
        ps.rex_servers
            .iter()
            .find(|p| p.pid != main_pid && !p.in_service_cgroup)
    } else {
        None
    };

    if adhoc_proc.is_none()
        && svc_load_opt == Some("not-found")
        && sock_load_opt == Some("not-found")
    {
        return (
            json!({ "installed": false, "observation": ObservationState::Off }),
            None,
        );
    }

    let state = derive_rex_state(
        svc_active_opt,
        svc_sub_opt,
        sock_active_opt,
        restarts,
        adhoc_proc.is_some(),
    );
    if state == "unreadable" || !ps.scan_ok {
        return (
            json!({
                "installed": null,
                "state": "unreadable",
                "observation": ObservationState::Unavailable,
            }),
            None,
        );
    }

    let rt = runtime_dir();
    let exec_argv = prop(REX_UNIT, "ExecStart")
        .map(parse_exec_start_argv)
        .unwrap_or_default();
    let (exec_ts_cfg, exec_ts_host, exec_extra_sock) = parse_rex_args(&exec_argv, &rt);
    let active_proc = matched_proc.or(adhoc_proc);
    let ts_cfg = exec_ts_cfg || active_proc.is_some_and(|p| p.cmdline_tailscale);
    let ts_host = active_proc
        .and_then(|p| p.cmdline_hostname.clone())
        .or(exec_ts_host);
    let extra_sock = active_proc
        .and_then(|p| p.extra_unix_sock.clone())
        .or(exec_extra_sock);

    let enabled = if sock_usable && matches!(sock_unit_file, "enabled" | "enabled-runtime") {
        "socket"
    } else if matches!(svc_unit_file, "enabled" | "enabled-runtime") {
        "service"
    } else {
        "none"
    };
    let persists = (sock_usable && sock_unit_file == "enabled") || svc_unit_file == "enabled";

    let update_pending = active_proc.is_some_and(|p| p.deleted);
    let terminals = if state == "running" {
        count_cgroup_terminals(prop(REX_UNIT, "ControlGroup"))
    } else {
        None
    };

    let default_sock_path = rt.join("rex/server.sock");
    let mut activation_paths = vec![default_sock_path.clone()];
    if let Some(ref paths) = parsed_listen {
        activation_paths.extend(paths.iter().cloned());
    }
    let declared_extra = extra_sock.is_some();
    // R6-08: Compute `sock_verified` BEFORE any probe gating and require `sock_verified == true`
    // for EVERY probe path (including distinct `--extra-listen` sockets!).
    let sock_verified = sock_state_complete
        && !listen_malformed
        && !(matches!(sock_load_opt, Some("not-found" | "masked"))
            && sock_active_opt == Some("inactive")
            && !sock_confirmed_unactivatable);

    // R3-08, R4-07, R6-08: Require verified systemd socket state AND successfully parsed listener
    // paths (or confirmed unactivatable socket with zero contradictory Listen= lines) before probing.
    let sock_listen_known = sock_verified
        && (sock_confirmed_unactivatable
            || (sock_state_complete && parsed_listen.as_ref().is_some_and(|v| !v.is_empty())));
    let safe_extra = if sock_listen_known {
        extra_sock.filter(|p| p.exists() && !activation_paths.iter().any(|ap| paths_same(p, ap)))
    } else {
        None
    };
    let default_sock = || {
        default_sock_path
            .exists()
            .then(|| default_sock_path.clone())
    };

    let can_probe = sock_verified
        && ((state == "running" && main_pid > 0 && matched_proc.is_some())
            || (state == "adhoc" && !sock_activating));
    let probe_sock = if !can_probe {
        None
    } else if sock_confirmed_unactivatable {
        safe_extra.or_else(default_sock)
    } else {
        safe_extra
    };

    let proc_since = active_proc.and_then(|p| p.since);
    let since = match state {
        "running" => svc_since.or(proc_since),
        "adhoc" => proc_since,
        _ => None,
    };
    let ts_state = if !matches!(state, "running" | "adhoc") || !ts_cfg {
        "off"
    } else if probe_sock.is_some() {
        "checking"
    } else if declared_extra {
        "unavailable"
    } else {
        "unprobed"
    };

    let by_tool = if state == "running" {
        json!({
            "claude": ps.rex_claude_terms.len(),
            "codex": ps.rex_codex_terms.len(),
            "gemini": ps.rex_gemini_terms.len(),
        })
    } else {
        json!({ "claude": 0, "codex": 0, "gemini": 0 })
    };

    let base = json!({
        "installed": true,
        "state": state,
        "observation": if sock_verified {
            ObservationState::Verified
        } else {
            ObservationState::Unverified
        },
        "since": since,
        "result": result,
        "restarts": restarts,
        "has_socket": sock_loaded,
        "socket_usable": sock_usable,
        "socket_active": sock_activating,
        "socket": if sock_loaded { json!(sock_sub) } else { Value::Null },
        "enabled": enabled,
        "persists": persists,
        "update_pending": update_pending,
        "sessions": Value::Null,
        "terminals": terminals,
        "by_tool": by_tool,
        "tailscale": {
            "configured": ts_cfg,
            "state": ts_state,
            "hostname": ts_host,
            "https_url": Value::Null,
            "login_url": Value::Null,
        },
    });

    let task = probe_sock.map(|sock_path| RexLiveTask {
        sock_path,
        state,
        svc_since,
        proc_since,
        ts_cfg,
        ts_host,
    });
    (base, task)
}

/// Enrich a passive Rex snapshot via one strictly-bounded local `server.status` RPC.
pub fn enrich_rex_live(mut base: Value, task: RexLiveTask) -> Value {
    let live = probe_rex_socket(&task.sock_path, REX_RPC_BUDGET);
    trace(format!(
        "rex rpc: {}",
        if live.is_some() {
            "done"
        } else {
            "unavailable"
        }
    ));
    let Some(live) = live else {
        if task.ts_cfg {
            base["tailscale"]["state"] = json!("unavailable");
        }
        return base;
    };
    if let Some(n) = live["session_count"].as_u64() {
        base["sessions"] = json!(n);
    }
    let started = live["started_at"].as_str().and_then(parse_iso);
    let since = match task.state {
        "running" => task.svc_since.or(started).or(task.proc_since),
        "adhoc" => started.or(task.proc_since),
        _ => None,
    };
    if let Some(s) = since {
        base["since"] = json!(s);
    }

    if let Some(ts) = live.get("tailscale").filter(|v| v.is_object()) {
        let ts_state = normalize_tailscale_state(
            ts["state"].as_str(),
            ts["https"]["state"].as_str(),
            task.ts_cfg,
        );
        let https_url = if ts_state == "ready" {
            ts["https"]["url"].as_str().and_then(valid_ts_https_url)
        } else {
            None
        };
        let login_url = if ts_state == "needs_login" {
            ts["auth_url"]
                .as_str()
                .and_then(valid_ts_login_url)
                .or_else(|| {
                    if task.state == "running" {
                        login_url_from_journal()
                    } else {
                        None
                    }
                })
        } else {
            None
        };
        let ts_host = task.ts_host.or_else(|| {
            ts["dns_name"]
                .as_str()
                .and_then(|d| d.split('.').next())
                .filter(|h| !h.is_empty())
                .map(String::from)
        });
        base["tailscale"] = json!({
            "configured": task.ts_cfg,
            "state": ts_state,
            "hostname": ts_host,
            "https_url": https_url,
            "login_url": login_url,
        });
    } else {
        base["tailscale"]["state"] = json!(if task.ts_cfg { "unknown" } else { "off" });
    }
    base
}

/// Strip transient auth URLs before persisting `last-snapshot.json` to disk.
pub fn redact_rex_for_cache(snapshot: &mut Value) {
    if let Some(ts) = snapshot
        .get_mut("rex")
        .and_then(|r| r.get_mut("tailscale"))
        .and_then(Value::as_object_mut)
    {
        ts.insert("login_url".into(), Value::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;
    use std::fs;
    use std::os::unix::net::UnixListener;

    #[test]
    fn stalled_listener_honors_single_monotonic_deadline() {
        let dir = unique_test_dir("au-rex-stall");
        let sock = dir.join("stall.sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        let t0 = Instant::now();
        let res = probe_rex_socket(&sock, Duration::from_millis(40));
        let elapsed = t0.elapsed();
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_none());
        assert!(
            elapsed < Duration::from_millis(120),
            "stalled probe took {elapsed:?}"
        );
    }

    #[test]
    fn incomplete_socket_state_or_malformed_listen_refuses_probing() {
        use crate::system::parse_user_units_output;
        let dir = unique_test_dir("au-rex-incomplete");
        let extra = dir.join("extra.sock");
        let _listener = UnixListener::bind(&extra).unwrap();

        let make_ps = || ProcScan {
            scan_ok: true,
            rex_servers: vec![RexProc {
                pid: 4242,
                deleted: false,
                since: Some(100),
                in_service_cgroup: true,
                cmdline_tailscale: true,
                cmdline_hostname: Some("h".into()),
                extra_unix_sock: Some(extra.clone()),
            }],
            ..Default::default()
        };

        // 1) Non-empty malformed Listen= with complete socket state -> MUST NOT probe!
        let malformed_units = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(
                "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n\
                 Id=rex.socket\nLoadState=loaded\nActiveState=active\nSubState=listening\nListen=malformed-garbage\n",
            ),
        };
        let (val1, task1) = collect_rex_passive(&malformed_units, &make_ps());
        assert!(
            task1.is_none(),
            "malformed Listen= must NOT permit probing extra socket"
        );
        assert_eq!(val1["tailscale"]["state"], "unavailable");

        // 2) Valid Listen= but missing ActiveState/SubState -> MUST NOT probe!
        let incomplete_units = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(&format!(
                "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n\
                 Id=rex.socket\nLoadState=loaded\nListen={}/server.sock (Stream)\n",
                dir.display()
            )),
        };
        let (val2, task2) = collect_rex_passive(&incomplete_units, &make_ps());
        assert!(
            task2.is_none(),
            "missing socket ActiveState/SubState must NOT permit probing"
        );
        assert_eq!(val2["observation"], "unverified");

        // 3) Complete socket state AND valid Listen= -> safely probes distinct extra socket!
        let valid_units = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(&format!(
                "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n\
                 Id=rex.socket\nLoadState=loaded\nActiveState=active\nSubState=listening\nListen={}/server.sock (Stream)\n",
                dir.display()
            )),
        };
        let (unreadable, no_probe) = collect_rex_passive(&valid_units, &ProcScan::default());
        assert_eq!(unreadable["state"], "unreadable");
        assert!(unreadable["by_tool"].is_null());
        assert!(no_probe.is_none());
        let (_, task3) = collect_rex_passive(&valid_units, &make_ps());
        assert!(
            task3.is_some(),
            "complete state + valid distinct Listen= should probe extra socket"
        );

        // 4) R4-07: Masked/not-found inactive socket with unrecognized arbitrary SubState -> MUST NOT probe!
        let bogus_sub_units = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(
                "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n\
                 Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=arbitrary-unknown-sub\n",
            ),
        };
        let (_, task4) = collect_rex_passive(&bogus_sub_units, &make_ps());
        assert!(
            task4.is_none(),
            "unrecognized SubState on masked/inactive socket must NOT permit probing"
        );

        // 5) R4-07: Masked/not-found inactive dead socket with contradictory malformed Listen= -> MUST NOT probe!
        let contra_listen_units = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(
                "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n\
                 Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=dead\nListen=malformed-garbage\n",
            ),
        };
        let (val5, task5) = collect_rex_passive(&contra_listen_units, &make_ps());
        assert!(
            task5.is_none(),
            "contradictory malformed Listen= on masked socket must NOT permit probing"
        );
        assert_eq!(val5["observation"], "unverified");

        // 5b) R5-07: Masked/not-found inactive socket with absent (None), empty (""), or "condition"
        //     SubState MUST NOT permit probing and stays unverified!
        for (label, sock_block) in [
            (
                "missing SubState",
                "Id=rex.socket\nLoadState=masked\nActiveState=inactive\n",
            ),
            (
                "empty SubState",
                "Id=rex.socket\nLoadState=not-found\nActiveState=inactive\nSubState=\n",
            ),
            (
                "condition SubState",
                "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=condition\n",
            ),
            (
                "R6-08 masked inactive condition + valid Listen=",
                &format!(
                    "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=condition\nListen={}/server.sock (Stream)\n",
                    dir.display()
                ),
            ),
            (
                "R6-08 masked inactive dead + contradictory valid Listen=",
                &format!(
                    "Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=dead\nListen={}/server.sock (Stream)\n",
                    dir.display()
                ),
            ),
        ] {
            let strict_units = UnitsSnapshot {
                ok: true,
                units: parse_user_units_output(&format!(
                    "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n{sock_block}"
                )),
            };
            let (val_s, task_s) = collect_rex_passive(&strict_units, &make_ps());
            assert!(task_s.is_none(), "R5-07 {label} must NOT permit probing");
            assert_eq!(
                val_s["observation"], "unverified",
                "R5-07 {label} must stay unverified"
            );
        }

        // 6) R4-07: Masked inactive socket with explicitly recognized SubState=dead and NO Listen= -> probes safely!
        let clean_masked = UnitsSnapshot {
            ok: true,
            units: parse_user_units_output(
                "Id=rex.service\nLoadState=loaded\nActiveState=active\nSubState=running\nMainPID=4242\n\n\
                 Id=rex.socket\nLoadState=masked\nActiveState=inactive\nSubState=dead\n",
            ),
        };
        let (_, task6) = collect_rex_passive(&clean_masked, &make_ps());
        assert!(
            task6.is_some(),
            "masked inactive/dead socket without contradictory Listen= should probe"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
