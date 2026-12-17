"""Optional integration check for a machine signed in to all three provider CLIs.

Uses the same live quota settings as AI Tracker. No account identifiers, CLI
output, usage figures, or error bodies are printed. Separate from test-all.sh.
"""
import json
import os
from pathlib import Path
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


def check():
    require(COLLECTOR.is_file(), "build the release collector first")
    claude = json.loads(run("claude", "auth", "status", "--json"))
    run("codex", "login", "status")
    groups = json.loads(run("agy", "usage", "--json"))["command"]["data"]["groups"]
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
        require(isinstance(data[name]["tokens"]["today" if name == "codex" else "today_total"], int),
                f"{name} token totals")
    require(claude["loggedIn"] and claude.get("email")
            and claude["email"].casefold() == data["claude"]["account"]["email"].casefold(),
            "Claude CLI and collector identities differ")
    if claude.get("planTier") == "max_20x":
        require(data["claude"]["account"]["plan"] == "ultra", "Claude Max 20x tier")
    print("PASS Claude account and token totals")
    codex = data["codex"]
    require(isinstance(codex["tokens"]["lifetime"], int)
            and isinstance(codex["tokens"]["last_7_days"], int), "Codex usage schema")
    account_id = codex["account"].get("account_id")
    if account_id:
        require(all(part.get("account_id") == account_id for part in (codex["usage"], codex["tokens"])),
                "Codex workspace mismatch")
    print("PASS Codex quota and token identity")
    if not data["gemini"]["usage"].get("off"):
        live = {w["label"]: w["pct"] for w in data["gemini"]["usage"]["windows"]}
        buckets = [b for group in groups for b in group["buckets"]]
        require(buckets, "AGY returned no quota buckets")
        for b in buckets:
            label = AGY_WINDOWS.get(b["id"])
            require(label in live, "unrecognized or missing AGY window")
            # CLI and collector calls are separate observations. Allow a small
            # change for rounding and concurrent usage during the comparison.
            require(abs(live[label] - 100 * (1 - b["remaining_fraction"])) <= 1.0,
                    "AGY quota differs by over one percentage point")
        print(f"PASS {len(buckets)} AGY quota windows match the CLI")
    print(f"PASS complete live stream in {elapsed:.2f} s")


if __name__ == "__main__":
    try:
        check()
    except (TypeError, ValueError, KeyError, AttributeError) as exc:
        sys.exit(f"FAIL unexpected CLI or collector response ({type(exc).__name__})")
