"""Time local snapshots, optionally alternating with a trusted comparison build."""
import argparse
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile
import time

BINARY = Path(__file__).resolve().parents[1] / "collector/target/release/agent-usage"
METRICS = ("first frame", "complete", "AGY discovery")


def sample(binary, cache):
    env = {**os.environ, "AGENT_USAGE_TRACE": "1", "AGENT_USAGE_CACHE_DIR": str(cache)}
    start = time.perf_counter()
    with subprocess.Popen([binary, "--offline", "--stream"], stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, env=env) as proc:
        first_line = proc.stdout.readline()
        first_ms = 1000 * (time.perf_counter() - start)
        rest, trace = proc.communicate()
    total_ms = 1000 * (time.perf_counter() - start)
    if proc.returncode or not first_line:
        raise SystemExit("Collector failed to emit a stream")
    data = json.loads((rest or first_line).splitlines()[-1])
    walk = re.search(rb"gemini tokens: (\d+) files walked.*?walk ([\d.]+) ms", trace)
    if not walk or data["pending"]:
        raise SystemExit("Incomplete output or incompatible timing trace")
    counts = (int(walk[1]), data["claude"]["tokens"]["today_total"],
              data["gemini"]["tokens"]["today_total"])
    return (first_ms, total_ms, float(walk[2])), counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, help="trusted older agent-usage binary")
    parser.add_argument("--runs", type=int, default=30)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    builds = {"current": BINARY}
    if args.baseline:
        builds["baseline"] = args.baseline.resolve()
    measurements = {name: [] for name in builds}
    mismatches = 0
    with tempfile.TemporaryDirectory(prefix="ai-tracker-bench-") as scratch:
        for i in range(args.runs + 1):
            counts = set()
            for name in (builds if i % 2 else reversed(builds)):
                times, totals = sample(builds[name], Path(scratch) / name)
                counts.add(totals)
                if i:  # One untimed warm-up per build.
                    measurements[name].append(times)
            mismatches += len(counts) != 1
    print(f"{args.runs} warm runs per build, milliseconds")
    for name, rows in measurements.items():
        for label, values in zip(METRICS, zip(*rows)):
            p95 = sorted(values)[math.ceil(0.95 * len(values)) - 1]
            print(f"{name:8} {label:14} median {statistics.median(values):8.2f}   p95 {p95:8.2f}")
    if mismatches:
        raise SystemExit(f"File counts or daily totals differed in {mismatches} pairs. "
                         "Check for concurrent transcript changes and retry.")


if __name__ == "__main__":
    main()
