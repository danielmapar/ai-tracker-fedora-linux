"""Optional integration check for a machine signed in to all three provider CLIs.

Uses the same live quota settings as AI Tracker. No account identifiers, CLI
output, usage figures, or error bodies are printed. Separate from test-all.sh.
"""
from datetime import date, datetime, timedelta
import hashlib
import json
import os
from pathlib import Path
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


def check_codex(codex):
    account, limits, usage = codex_readings()
    require(account["account"]["email"] == codex["account"]["email"], "Codex login mismatch")
    require(account["account"]["planType"] == codex["account"]["plan"], "Codex plan mismatch")
    workspace = (account.get("workspaceRouting") or {}).get("chatgptAccountId")
    if workspace and limits.get("accountId"):
        require(workspace == limits["accountId"], "Codex quota workspace differs")
    tokens = codex["tokens"]
    require(all(p.get("account_id") == codex["account"].get("account_id")
                for p in (tokens, codex["usage"])), "Codex workspace tag mismatch")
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
    credits = limits["rateLimits"].get("credits") or {}
    balance = "unlimited" if credits.get("unlimited") else (
        credits.get("balance") if credits.get("hasCredits") else None)
    require(codex["usage"]["credits"] == balance, "Codex credit balance mismatch")
    for slot in ("primary", "secondary"):
        window = limits["rateLimits"].get(slot)
        if window:
            cadence = {300: "5-hour", 10080: "Weekly"}.get(window.get("windowDurationMins"))
            require(any((not cadence or w["label"].split(" · ")[0] == cadence)
                        and w["resets_at"] == window.get("resetsAt")
                        and abs(w["pct"] - window["usedPercent"]) <= 1
                        for w in codex["usage"]["windows"]), "Codex quota or reset mismatch")
    print("PASS Codex plan, credits, quota, reset times, daily coverage, week and lifetime totals")


def check():
    require(COLLECTOR.is_file(), "build the release collector first")
    claude = json.loads(run("claude", "auth", "status", "--json"))
    run("codex", "login", "status")
    start = time.monotonic()
    frames = [json.loads(line) for line in run(str(COLLECTOR), "--stream").splitlines()]
    elapsed = time.monotonic() - start
    require(frames and frames[-1]["pending"] == [], "incomplete collector stream")
    data = frames[-1]
    for name in ("claude", "codex", "gemini"):
        account = data[name]["account"]
        require(account["logged_in"] and account["observation"] == "verified", f"{name} login")
        usage = data[name]["usage"]
        if usage.get("off"):
            print(f"SKIP {name} live limits disabled in settings")
        else:
            require(not usage.get("error") and not usage.get("stale")
                    and isinstance(usage["windows"], list), f"{name} live quota")
        if name != "codex":
            tokens = data[name]["tokens"]
            require(tokens["today_total"] == sum(tokens["today_" + key] for key in
                    ("uncached_input", "output", "cache_read", "cache_write")), f"{name} token arithmetic")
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
        if not data["claude"]["usage"].get("off"):
            require(data["claude"]["usage"]["account_id"] == key, "Claude quota organization mismatch")
    print("PASS Claude identity, plan, quota ownership and local token arithmetic")
    check_codex(data["codex"])
    if not data["gemini"]["usage"].get("off"):
        key = data["gemini"]["account"].get("account_id")
        require(key and data["gemini"]["usage"].get("account_id") == key, "Gemini quota ownership")
        # Run the reference CLI last. It can renew the session and mask a
        # collector that cannot recover on its own after an idle period.
        groups = json.loads(run("agy", "usage", "--json"))["command"]["data"]["groups"]
        live = {w["label"]: w for w in data["gemini"]["usage"]["windows"]}
        buckets = [b for group in groups for b in group["buckets"]]
        require(buckets, "AGY returned no quota buckets")
        require(len(live) == len(buckets) == len(data["gemini"]["usage"]["windows"]),
                "Unexpected AGY quota window count")
        for b in buckets:
            label = AGY_WINDOWS.get(b["id"])
            require(label in live, "unrecognized or missing AGY window")
            # CLI and collector calls are separate observations. Allow a small
            # change for rounding and concurrent usage during the comparison.
            require(abs(live[label]["pct"] - 100 * (1 - b["remaining_fraction"])) <= 1.0,
                    "AGY quota differs by over one percentage point")
            reset = b.get("reset_time")
            expected = int(datetime.fromisoformat(reset).timestamp()) if reset else None
            require(live[label]["resets_at"] == expected, "AGY reset time differs")
        print(f"PASS {len(buckets)} AGY quota windows match the CLI")
    try:
        view = subprocess.run(
            ["gjs", "-m", str(ROOT / "verify/live-ui.mjs")],
            input=json.dumps(data).encode(), timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
    except subprocess.TimeoutExpired:
        raise SystemExit("FAIL live UI check timed out") from None
    require(view.returncode == 0, "live UI mismatch. Pipe the final collector frame into gjs -m verify/live-ui.mjs")
    print("PASS live account labels, limit windows, credits, token tiles and Rex view models")
    print(f"PASS complete live stream in {elapsed:.2f} s")


if __name__ == "__main__":
    try:
        check()
    except (TypeError, ValueError, KeyError, AttributeError, OSError) as exc:
        sys.exit(f"FAIL unexpected CLI or collector response ({type(exc).__name__})")
