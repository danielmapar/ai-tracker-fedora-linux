"""Local Codex JSON-RPC fixture over stdio.
Behaviour comes from a JSON file named by $FAKE_CODEX_CONFIG (re-read on every call):
  {"fail": {"account/usage/read": "simulated outage"}, "slow": {"account/usage/read": 9},
   "account": {"email": "other@example.com", "planType": "pro", "type": "chatgpt"}}
Every call is appended to $FAKE_CODEX_LOG. All data is made up.
"""
import datetime, json, os, sys, threading, time


_CFG_LOCK = threading.Lock()


def _today(offset_days=0):
    return (datetime.date.today() + datetime.timedelta(days=offset_days)).isoformat()


def answer(method, request_id):
    now = int(time.time())
    cfg_path = os.environ.get("FAKE_CODEX_CONFIG", "")
    cfg = {}
    with _CFG_LOCK:
        try:
            with open(cfg_path) as f:
                cfg = json.load(f)
        except (OSError, ValueError):
            pass
    try:
        with open(os.environ["FAKE_CODEX_LOG"], "a") as f:
            f.write(method + "\n")
    except (KeyError, OSError):
        pass
    time.sleep(cfg.get("slow", {}).get(method, 0))
    if method == cfg.get("disconnect_on_method") or request_id == cfg.get("disconnect_on_id"):
        os._exit(1)
    if method in cfg.get("fail", {}):
        return None, cfg["fail"][method]
    if method == "initialize":
        return {"userAgent": "fake-codex/0.0"}, None
    if method == "account/read":
        if "raw_account_result" in cfg:
            return cfg["raw_account_result"], None
        if "account" in cfg:
            return {"account": cfg["account"]}, None
        return {"account": {"email": "codex-user@example.com", "planType": "plus", "type": "chatgpt"}}, None
    # Deterministic mid-collection account switch / post-read failure hooks (R12-06, R13-07):
    # atomically update FAKE_CODEX_CONFIG before replying so the collector's subsequent
    # POST_ACCOUNT_READ on the same session observes the exact intended transition with zero race.
    if (cfg.get("switch_on_method") == method or cfg.get("fail_account_after_method") == method) and cfg_path:
        with _CFG_LOCK:
            try:
                with open(cfg_path) as f:
                    latest = json.load(f)
                mutated = False
                if latest.get("switch_on_method") == method:
                    latest.pop("switch_on_method", None)
                    if "switch_to_raw_account" in latest:
                        latest["raw_account_result"] = latest.pop("switch_to_raw_account")
                        latest.pop("account", None)
                    elif "switch_to_account" in latest:
                        latest["account"] = latest.pop("switch_to_account")
                        latest.pop("raw_account_result", None)
                    mutated = True
                if latest.get("fail_account_after_method") == method:
                    latest.pop("fail_account_after_method", None)
                    latest.setdefault("fail", {})["account/read"] = latest.pop(
                        "fail_account_reason", "simulated post-read failure"
                    )
                    mutated = True
                if mutated:
                    tmp_path = cfg_path + f".tmp.{os.getpid()}.{threading.get_ident()}"
                    with open(tmp_path, "w") as tf:
                        json.dump(latest, tf)
                    os.replace(tmp_path, cfg_path)
            except (OSError, ValueError):
                pass
    if method == "account/rateLimits/read":
        if "raw_limits_result" in cfg:
            return cfg["raw_limits_result"], None
        if "rateLimitsByLimitId" in cfg:
            return {"rateLimits": cfg.get("rateLimits", {}), "rateLimitsByLimitId": cfg["rateLimitsByLimitId"]}, None
        if "rateLimits" in cfg:
            return {"rateLimits": cfg["rateLimits"]}, None
        return {"rateLimits": {
            "primary": {"usedPercent": 7, "windowDurationMins": 300, "resetsAt": now + 4 * 3600},
            "secondary": {"usedPercent": 11, "windowDurationMins": 10080, "resetsAt": now + 3 * 86400},
            "credits": {"hasCredits": True, "unlimited": False, "balance": "500"},
            "rateLimitReachedType": None}}, None
    if method == "account/usage/read":
        if "raw_usage_result" in cfg:
            return cfg["raw_usage_result"], None
        days = cfg.get("dailyUsageBuckets", [
            {"startDate": _today(-i), "tokens": 1_000_000 * (i + 1)} for i in range(9, -1, -1)
        ])
        lifetime = cfg.get("lifetimeTokens", 1_840_000_000)
        return {"dailyUsageBuckets": days, "summary": {"lifetimeTokens": lifetime}}, None
    return None, f"unknown method {method}"


def reply(msg):
    """The response line for one JSON-RPC message, or None for a notification."""
    if "id" not in msg:
        return None
    id_log = os.environ.get("FAKE_CODEX_ID_LOG")
    if id_log:
        try:
            with open(id_log, "a") as f:
                f.write(f"{msg['id']}:{msg.get('method', '')}\n")
        except OSError:
            pass
    result, err = answer(msg.get("method", ""), msg["id"])
    if err is not None:
        return {"id": msg["id"], "error": {"code": -32000, "message": err}}
    return {"id": msg["id"], "result": result}


if __name__ == "__main__":
    # `codex app-server` over stdio (the collector's local transport). Handles pipelined requests
    # concurrently after `initialize`, matching a real async app-server so a slow request never
    # blocks faster concurrent replies.
    if sys.argv[1:] == ["app-server", "--stdio"]:
        write_lock = threading.Lock()
        workers = []

        def emit(msg):
            out = reply(msg)
            if out is not None:
                with write_lock:
                    sys.stdout.write(json.dumps(out) + "\n")
                    sys.stdout.flush()

        for line in sys.stdin:
            if not line.strip():
                continue
            msg = json.loads(line)
            if msg.get("method") == "initialize":
                emit(msg)
            elif "id" in msg:
                t = threading.Thread(target=emit, args=(msg,), daemon=True)
                t.start()
                workers.append(t)
        for t in workers:
            t.join()
    else:
        with open(os.environ.get("FAKE_CODEX_LOG", "/dev/null"), "a") as f:
            f.write("UNEXPECTED codex " + " ".join(sys.argv[1:]) + "\n")
        sys.exit(1)
