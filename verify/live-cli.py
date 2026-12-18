"""Optional integration check for a machine signed in to all three provider CLIs.

Uses the same live quota settings as AI Tracker. No account identifiers, CLI
output, usage figures, or error bodies are printed. Separate from test-all.sh.
"""
from collections import Counter
from zoneinfo import ZoneInfo
from datetime import date, datetime, timedelta
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
COLLECTOR = ROOT / "collector/target/release/agent-usage"
AGY_WINDOWS = {
    "gemini-5h": "5-hour · Gemini",
    "gemini-weekly": "Weekly · Gemini",
    "3p-5h": "5-hour · Claude & GPT",
    "3p-weekly": "Weekly · Claude & GPT",
}


def require(ok, message):
    if not ok:
        raise SystemExit(f"FAIL {message}")


def run(tool, *args):
    exe = Path.home() / ".local/bin" / tool
    name = Path(tool).name
    try:
        result = subprocess.run(
            [str(exe) if exe.is_file() else tool, *args], timeout=30,
            env={**os.environ, "AGENT_USAGE_NO_CACHE": "1"},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
    except (OSError, subprocess.TimeoutExpired):
        raise SystemExit(f"FAIL {name} could not run or timed out") from None
    require(result.returncode == 0, f"{name} command failed. Check the CLI login.")
    return result.stdout


def codex_readings():
    """Independently read the provider's daily buckets and quota over private stdio."""
    binary = Path.home() / ".local/bin/codex"

    def deadline(*_):
        raise SystemExit("FAIL Codex reference reading timed out")

    previous = signal.signal(signal.SIGALRM, deadline)
    with subprocess.Popen([binary if binary.is_file() else "codex", "app-server", "--stdio"],
                          text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as proc:
        def call(seq, method, params):
            print(json.dumps({"id": seq, "method": method, "params": params}),
                  file=proc.stdin, flush=True)
            for line in proc.stdout:
                reply = json.loads(line)
                if reply.get("id") == seq:
                    require("result" in reply, f"Codex reference call failed for {method}")
                    return reply["result"]
            raise SystemExit("FAIL Codex closed the reference stream")

        signal.alarm(30)
        try:
            call(0, "initialize", {"clientInfo": {"name": "ai-tracker-check", "version": "1"},
                                   "capabilities": {"experimentalApi": True}})
            print('{"method":"initialized"}', file=proc.stdin, flush=True)
            account = call(1, "account/read", {"refreshToken": False})
            limits = call(2, "account/rateLimits/read", None)
            usage = call(3, "account/usage/read", {})
            require(account == call(4, "account/read", {"refreshToken": False}),
                    "Codex account changed during reference check")
            return account, limits, usage
        finally:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, previous)
            proc.kill()


def check_codex_quota(actual, limits):
    root = limits["rateLimits"]
    pools = dict(limits.get("rateLimitsByLimitId") or {})
    main = pools.get("codex", root)
    if "codex" not in pools and root and root not in pools.values():
        pools.setdefault(root.get("limitId") or "codex", root)
    credits = main.get("credits") or {}
    balance = "unlimited" if credits.get("unlimited") else (
        credits.get("balance") if credits.get("hasCredits") else None)
    require(actual["credits"] == balance, "Codex credit balance mismatch")
    require(actual.get("reset_credits") == (limits.get("rateLimitResetCredits") or {}).get("availableCount"),
            "Codex available reset count mismatch")
    require(actual.get("ordinary_usage_allowed") == limits.get("ordinaryUsageAllowed")
            and actual.get("spend_control_reached") == main.get("spendControlReached")
            and actual.get("limit_reached") == main.get("rateLimitReachedType"),
            "Codex permission or limit reason mismatch")
    expected = []
    for pool in pools.values():
        scope = (pool.get("limitName") or pool.get("limitId") or "").strip()
        suffix = " · " + scope[:24].rstrip() if len(pools) > 1 and scope and scope != "codex" else ""
        for slot in ("primary", "secondary"):
            w = pool.get(slot)
            if w:
                mins = w.get("windowDurationMins") or 0
                label = "Usage"
                if mins == 10080:
                    label = "Weekly"
                elif mins > 0:
                    for length, unit in ((1440, "day"), (60, "hour"), (1, "minute")):
                        if mins % length == 0:
                            label = f"{mins // length}-{unit}"
                            break
                expected.append((label + suffix, w["usedPercent"], w.get("resetsAt")))
    spend = main.get("individualLimit")
    if spend and spend.get("limit") != "unlimited":
        expected.append(("Spending limit", 100 - spend["remainingPercent"], spend["resetsAt"]))
    observed = [(w["label"], w["pct"], w["resets_at"]) for w in actual["windows"]]
    require(Counter(observed) == Counter(expected), "Codex pool, percentage or reset mismatch")


def check_claude_quota(usage, reply):
    # The installed CLI marks local commands explicitly. Never treat a model's
    # answer or the unrelated session statistics below the quotas as a reading.
    require(reply.get("local_command") == "usage" and reply.get("num_turns") == 0
            and not reply.get("is_error"), "Claude /usage did not return a local command")
    windows = {w["label"]: w for w in usage["windows"]}
    require(len(windows) == len(usage["windows"]), "duplicate Claude windows")
    seen = set()
    for line in reply["result"].splitlines():
        match = re.fullmatch(r"Current (week|session)(?: \(([^)]+)\))?: (\d+(?:\.\d+)?)% used"
                             r"(?: · day [1-7] of 7)?(?: · resets (.+) \(([^)]+)\))?", line.strip())
        if not match:
            require(not line.startswith(("Current week", "Current session")), "unsupported Claude window")
            continue
        cadence, scope, pct, when, zone = match.groups()
        label = "Weekly" if cadence == "week" else "5-hour"
        if scope and scope != "all models":
            label += " · " + scope
        require(label in windows and label not in seen, "unrecognized or duplicate Claude quota")
        seen.add(label)
        w = windows[label]
        require(abs(float(pct) - w["pct"]) <= 0.5, "Claude percentage mismatch")
        if when:
            require(w["resets_at"], "missing Claude reset")
            reset = datetime.fromtimestamp(w["resets_at"], ZoneInfo(zone))
            clock = reset.strftime("%-I:%M%p").lower().replace(":00", "")
            require(when == (reset.strftime("%b %-d, ") if cadence == "week" else "") + clock,
                    "Claude reset differs from CLI or uses an unsupported format")
        else:
            require(w["resets_at"] is None, "Claude reset missing from CLI")
    require(seen and seen == set(windows), "missing Claude windows or unsupported /usage format")


def check_agy_quota(usage, groups):
    live = {w["label"]: w for w in usage["windows"]}
    buckets = [b for group in groups for b in group["buckets"]]
    require(buckets and len(live) == len(buckets) == len(usage["windows"])
            and len({b["id"] for b in buckets}) == len(buckets), "missing or duplicate AGY windows")
    for b in buckets:
        label = AGY_WINDOWS.get(b["id"])
        if label not in live and label and label.endswith(" · Gemini"):
            label = label.split(" · ")[0]
        require(label in live, "unrecognized or missing AGY window")
        frac = b["remaining_fraction"]
        pct = live[label]["pct"]
        require(0 <= frac <= 1 and (pct == 0) == (frac == 1) and (pct == 100) == (frac == 0)
                and abs(pct - 100 * (1 - frac)) <= 0.1, "AGY percentage mismatch")
        reset = b.get("reset_time")
        expected = int(datetime.fromisoformat(reset).timestamp()) if reset else None
        require(live[label]["resets_at"] == expected, "AGY reset time differs")


def check_codex(codex):
    account, limits, usage = codex_readings()
    require(account["account"]["email"] == codex["account"]["email"], "Codex login mismatch")
    require(account["account"]["planType"] == codex["account"]["plan"], "Codex plan mismatch")
    workspace = (account.get("workspaceRouting") or {}).get("chatgptAccountId")
    if workspace and limits.get("accountId"):
        require(workspace == limits["accountId"], "Codex quota workspace differs")
    tokens = codex["tokens"]
    user = account.get("userId")
    key = account["account"].get("accountId")
    if account.get("workspaceRouting") or user:
        fields = json.dumps([workspace or key, bool(user), user or account["account"]["email"]],
                            ensure_ascii=False, separators=(",", ":")).encode()
        key = "codex-" + hashlib.sha256(fields).hexdigest()
    require(key and key == codex["account"].get("account_id")
            and all(p.get("account_id") == key for p in (tokens, codex["usage"])),
            "Codex workspace tag mismatch")
    today = date.fromisoformat(tokens["collection_day"])
    require(today == date.today(), "Codex collection day differs from this computer's date")
    days = {}
    for row in usage.get("dailyUsageBuckets") or []:
        day = date.fromisoformat(row["startDate"][:10])
        if today - timedelta(days=6) <= day <= today:
            days[day] = max(row["tokens"], days.get(day, 0))
    require(tokens["today"] == days.get(today) and tokens["reported_days"] == len(days)
            and tokens["last_7_days"] == (sum(days.values()) if days else None)
            and tokens["lifetime"] == (usage.get("summary") or {}).get("lifetimeTokens"),
            "Codex daily coverage or totals changed between readings")
    check_codex_quota(codex["usage"], limits)
    print("PASS Codex plan, credits, quota, reset times, daily coverage, week and lifetime totals")


def check():
    require(COLLECTOR.is_file(), "build the release collector first")
    claude = json.loads(run("claude", "auth", "status", "--json"))
    run("codex", "login", "status")
    started = int(time.time())
    start = time.monotonic()
    frames = [json.loads(line) for line in run(str(COLLECTOR), "--stream", "--account-only").splitlines()]
    elapsed = time.monotonic() - start
    finished = int(time.time())
    require(frames and frames[-1]["pending"] == [], "incomplete collector stream")
    require(all(frame[name]["tokens"] is None and f"{name}.tokens" not in frame["pending"]
                for frame in frames for name in ("claude", "gemini")), "device-local tokens in widget stream")
    data = frames[-1]
    # Do not immediately probe a throttled account a second time via /usage.
    # Check the other providers and the UI, then fail the live gate explicitly.
    claude_throttled = "rate-limit" in str(data["claude"]["usage"].get("error"))
    for name in ("claude", "codex", "gemini"):
        account = data[name]["account"]
        require(account["logged_in"] and account["observation"] == "verified", f"{name} login")
        usage = data[name]["usage"]
        if usage.get("off"):
            print(f"SKIP {name} live limits disabled in settings")
        elif name == "claude" and claude_throttled:
            require(not usage.get("windows"), "Claude error presented as live readings")
            print("SKIP Claude /usage while rate limited")
        else:
            require("rate-limit" not in str(usage.get("error")), f"{name} rate limited the quota check")
            require(not usage.get("error") and not usage.get("stale")
                    and isinstance(usage["windows"], list), f"{name} live quota")
            require(started <= usage.get("fetched_at", 0) <= finished, f"{name} old quota timestamp")
    tokens = data["codex"]["tokens"]
    require(started <= tokens["collected_at"] <= finished and not tokens.get("stale")
            and not tokens.get("error"), "Codex old or unavailable token totals")
    require(claude["loggedIn"] and claude.get("email")
            and claude["email"].casefold() == data["claude"]["account"]["email"].casefold(),
            "Claude CLI and collector identities differ")
    if claude.get("planTier") == "max_20x":
        require(data["claude"]["account"]["plan"] == "ultra", "Claude Max 20x tier")
    if claude.get("orgId"):
        fields = json.dumps([claude["email"].lower(), claude["orgId"]],
                            ensure_ascii=False, separators=(",", ":")).encode()
        key = "claude-" + hashlib.sha256(fields).hexdigest()
        require(data["claude"]["account"]["account_id"] == key, "Claude organization mismatch")
        if not claude_throttled and not data["claude"]["usage"].get("off"):
            require(data["claude"]["usage"]["account_id"] == key, "Claude quota organization mismatch")
    print("PASS Claude identity and plan, account-only stream for all providers")
    check_codex(data["codex"])
    if not claude_throttled and not data["claude"]["usage"].get("off"):
        reply = json.loads(run("claude", "--strict-mcp-config", "--no-session-persistence", "--tools", "",
                               "--output-format", "json", "-p", "/usage"))
        check_claude_quota(data["claude"]["usage"], reply)
        after = json.loads(run("claude", "auth", "status", "--json"))
        require(all(after.get(k) == claude.get(k) for k in ("email", "orgId", "loggedIn")),
                "Claude account changed during check")
        print("PASS Claude /usage percentages, scopes and reset times")
    if not data["gemini"]["usage"].get("off"):
        key = data["gemini"]["account"].get("account_id")
        require(key and data["gemini"]["usage"].get("account_id") == key, "Gemini quota ownership")
        # Run the reference CLI last. It can renew the session and mask a
        # collector that cannot recover on its own after an idle period.
        groups = json.loads(run("agy", "usage", "--json"))["command"]["data"]["groups"]
        usage = data["gemini"]["usage"]
        check_agy_quota(usage, groups)
        print("PASS AGY quota windows and resets match the CLI")
        credits = json.loads(run("agy", "--output-format", "json", "--print", "/credits"))
        require(credits["status"] == "SUCCESS" and credits["num_turns"] == 0
                and credits["command"]["name"] == "credits", "AGY /credits unavailable")
        if usage["credits"] is not None:
            require(usage["credits"] == credits["command"]["data"]["remaining_credits"],
                    "AGY credit balance mismatch")
            print("PASS AGY credit balance")
        else:
            print("SKIP AGY account response omitted balance. CLI credits have no account identifier.")
    try:
        view = subprocess.run(
            ["gjs", "-m", str(ROOT / "verify/live-ui.mjs")],
            input=json.dumps(data).encode(), timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
    except subprocess.TimeoutExpired:
        raise SystemExit("FAIL live UI check timed out") from None
    require(view.returncode == 0, "live UI mismatch. Pipe the final collector frame into gjs -m verify/live-ui.mjs")
    print("PASS account labels, quota states, credits, token tiles and Rex view models")
    print(f"PASS complete live stream in {elapsed:.2f} s")
    require(not claude_throttled, "Claude rate limited the live quota check")


if __name__ == "__main__":
    try:
        check()
    except (TypeError, ValueError, KeyError, AttributeError, OSError) as exc:
        sys.exit(f"FAIL unexpected CLI or collector response ({type(exc).__name__})")
