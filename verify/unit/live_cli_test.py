"""Private live-check reference parsers, exercised offline with synthetic responses."""
from copy import deepcopy
from pathlib import Path
import runpy
import unittest

checks = runpy.run_path(str(Path(__file__).resolve().parents[1] / 'live-cli.py'))


class LiveReferenceTest(unittest.TestCase):
    def test_local_claude_scopes_reset_and_optional_day(self):
        check = checks["check_claude_quota"]
        usage = {"windows": [{"label": name, "pct": pct, "resets_at": 1798149600}
                             for name, pct in (("Weekly", 7), ("Weekly · Fable", 0))]}
        for day in ("", " · day 1 of 7"):
            reply = {"local_command": "usage", "num_turns": 0, "result":
                     f"Current week (all models): 7% used{day} · resets Dec 24, 2pm (America/Los_Angeles)\n"
                     "Current week (Fable): 0% used · resets Dec 24, 2pm (America/Los_Angeles)\n"
                     "  33%  Approximate session stats"}
            check(usage, reply)
        for old, new in (("Fable", "Opus"), ("2pm", "3pm"), ("7%", "0%"), ("Current week", "Woche")):
            with self.assertRaises(SystemExit):
                check(usage, dict(reply, result=reply["result"].replace(old, new)))
        with self.assertRaises(SystemExit):
            check(usage, dict(reply, num_turns=1))

    def test_codex_matches_windows_once_per_pool(self):
        check = checks["check_codex_quota"]
        bucket = {"primary": {"windowDurationMins": 300, "usedPercent": 15, "resetsAt": 55}}
        limits = {"rateLimits": bucket, "rateLimitsByLimitId": {
            "codex": bucket, "model": dict(bucket, limitName="Model")},
            "rateLimitResetCredits": {"availableCount": 3}}
        usage = {"windows": [{"label": label, "pct": 15, "resets_at": 55}
                             for label in ("5-hour", "5-hour · Model")], "credits": None, "reset_credits": 3}
        check(usage, limits)
        for field, value in (("pct", 16), ("resets_at", 56), ("label", "5-hour")):
            altered = deepcopy(usage)
            altered["windows"][1][field] = value
            with self.assertRaises(SystemExit):
                check(altered, limits)
        for override in ({"windows": []}, {"reset_credits": None}, {"ordinary_usage_allowed": False}):
            with self.assertRaises(SystemExit):
                check(dict(usage, **override), limits)

    def test_agy_fraction_and_zero_boundary(self):
        check = checks["check_agy_quota"]
        bucket = {"id": "gemini-weekly", "remaining_fraction": 0.9999}
        window = {"label": "Weekly", "pct": 0.01, "resets_at": None}
        check({"windows": [window]}, [{"buckets": [bucket]}])
        for value in (0, 0.2, 1, 100):
            with self.assertRaises(SystemExit):
                check({"windows": [dict(window, pct=value)]}, [{"buckets": [bucket]}])
        with self.assertRaises(SystemExit):
            check({"windows": [window, dict(window, label="5-hour")]}, [{"buckets": [bucket, bucket]}])


if __name__ == "__main__":
    unittest.main()
