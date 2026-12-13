#!/bin/sh
# Widget end-to-end tests: verify/e2e/widget-e2e.js in a sandboxed headless GNOME Shell (see
# verify/run.sh). Clicks real buttons and checks what is on screen and which commands ran; fake
# terminals, systemctl and systemd-run only record. Never signs in or out, never opens a browser.
#   sh verify/e2e.sh [folder with extra scenarios, e.g. the real collector's output]
#   AU_ALLOW_PARTIAL=1 AU_E2E_ONLY='Account|Limits' sh verify/e2e.sh  # diagnostic subset run
# Output: verify/out-e2e/ (one screenshot per test, e2e-results.json, checks.txt, shell.log).
set -u
V=$(cd "$(dirname "$0")" && pwd)
OUT=${AU_OUT_DIR:-$V/out-e2e}
mkdir -p "$OUT"
rm -f "$OUT"/*.png "$OUT/e2e-results.json" "$OUT/checks.txt" "$OUT/DONE" "$OUT/screenshots.json"
run_rc=0
AU_HARNESS="$V/e2e/widget-e2e.js" AU_OUT_DIR="$OUT" AU_TIMEOUT=600 AU_EXTRA_SCENARIOS="${1:-}" \
  sh "$V/run.sh" > "$OUT/run.txt" 2>&1 || run_rc=$?
python3 -I - "$OUT" "${AU_REQUIRE_CONTRACT:-}" "${AU_E2E_ONLY:-}" "$run_rc" "${AU_PROFILE:-}" "${AU_MONITOR:-}" "${AU_SCALE:-}" "${AU_ALLOW_PARTIAL:-0}" "$V/e2e/widget-e2e.js" <<'PY'
import json, math, os, struct, sys, re, collections, zlib
from PIL import Image
out = sys.argv[1]
req_contract_raw = sys.argv[2].strip()
only_filter = sys.argv[3]
run_rc = int(sys.argv[4])
profile = sys.argv[5].strip().lower()
monitor = sys.argv[6].strip()
scale = sys.argv[7].strip()
allow_partial = sys.argv[8] == "1"
e2e_source = sys.argv[9]
if not profile:
    if scale == "2" or "hidpi2x" in out:
        profile = "hidpi2x"
    elif monitor == "1366x768" or "768p" in out:
        profile = "768p"
    elif only_filter and allow_partial:
        profile = "partial"
    else:
        profile = "full"
# R9-07: Standalone official full profile requires PASS on ALL 106 expected tests INCLUDING Contract
# by default; only an explicit diagnostic partial run (AU_ALLOW_PARTIAL=1) may skip Contract.
if profile == "full" and not allow_partial:
    require_contract = True
elif req_contract_raw != "":
    require_contract = req_contract_raw == "1"
else:
    require_contract = False
try:
    res = json.load(open(f"{out}/e2e-results.json"))
except (OSError, ValueError):
    print("widget e2e: no results (see verify/out-e2e/run.txt and shell.log)")
    sys.exit(1)
log = open(f"{out}/shell.log", errors="replace").read()
js = [l for l in log.splitlines() if re.search(r"JS ERROR|JS WARNING|CRITICAL|St-WARNING", l) and "NM.Object" not in l]
group = None
for r in res:
    if r["group"] != group:
        group = r["group"]
        print(f"\n{group}")
    mark = {"PASS": "✓", "FAIL": "✗", "SKIP": "–"}[r["status"]]
    print(f"  {mark} {r['name']}  ({r['ms'] / 1000:.1f} s)")
    if r["error"]:
        print("      " + r["error"].splitlines()[0])
n = collections.Counter(r["status"] for r in res)

# R4-12: Propagate harness exit status & require exact DONE === "ok".
harness_errors = []
if run_rc != 0:
    harness_errors.append(f"verify/run.sh exited with status {run_rc}")
done_path = f"{out}/DONE"
try:
    done_val = open(done_path, encoding="utf-8", errors="replace").read().strip()
except OSError:
    done_val = ""
if done_val != "ok":
    harness_errors.append(f"DONE marker is {done_val!r}, expected 'ok'")

def verify_full_png(path, rel):
    """Parse every PNG chunk through IEND with CRC-32 checks and fully decompress IDAT."""
    try:
        raw = open(path, "rb").read()
    except OSError:
        return f"missing required screenshot: {rel}"
    if len(raw) < 33 or raw[:8] != b"\x89PNG\r\n\x1a\n":
        return f"invalid PNG signature: {rel}"
    pos = 8
    w = h = bit_depth = ctype = interlace = 0
    saw_ihdr = saw_iend = False
    idat = bytearray()
    while pos < len(raw):
        if pos + 12 > len(raw):
            return f"truncated PNG chunk header: {rel}"
        ln, typ = struct.unpack(">I4s", raw[pos:pos + 8])
        end = pos + 8 + ln
        if end + 4 > len(raw):
            return f"truncated PNG chunk body ({typ!r}): {rel}"
        data = raw[pos + 8:end]
        (crc,) = struct.unpack(">I", raw[end:end + 4])
        if (zlib.crc32(typ + data) & 0xffffffff) != crc:
            return f"PNG CRC mismatch in {typ!r}: {rel}"
        pos = end + 4
        if typ == b"IHDR":
            if ln != 13:
                return f"invalid IHDR length ({ln}): {rel}"
            w, h, bit_depth, ctype, _comp, _flt, interlace = struct.unpack(">IIBBBBB", data)
            saw_ihdr = True
        elif typ == b"IDAT":
            idat.extend(data)
        elif typ == b"IEND":
            saw_iend = True
            break
    if not saw_ihdr or w <= 0 or h <= 0:
        return f"missing/empty IHDR ({w}x{h}): {rel}"
    if not saw_iend:
        return f"missing IEND chunk (truncated PNG): {rel}"
    if not idat:
        return f"missing IDAT image data: {rel}"
    try:
        raw_pixels = zlib.decompress(bytes(idat))
    except zlib.error as e:
        return f"corrupt IDAT zlib stream ({e}): {rel}"
    channels = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}.get(ctype)
    if channels and interlace == 0:
        expected_len = h * (1 + math.ceil(w * channels * bit_depth / 8))
        if len(raw_pixels) != expected_len:
            return f"truncated IDAT payload ({len(raw_pixels)} != {expected_len}): {rel}"
    # R5-10: Perform actual pixel decoding via Pillow so invalid scanline filter bytes fail closed.
    try:
        with Image.open(path) as im:
            im.load()
            w2, h2 = im.size
            if w2 != w or h2 != h or w2 <= 0 or h2 <= 0:
                return f"Pillow decoded unexpected size ({w2}x{h2} != {w}x{h}): {rel}"
            rgba = im.convert("RGBA").tobytes()
            if len(rgba) != w2 * h2 * 4:
                return f"Pillow RGBA buffer size mismatch ({len(rgba)} != {w2 * h2 * 4}): {rel}"
    except Exception as e:
        return f"Pillow pixel decode failed ({e}): {rel}"
    return None

# Verify required screenshot manifest & full PNG integrity (R3-14, R4-12, R5-10).
manifest_errors = []
manifest_path = f"{out}/screenshots.json"
manifest = []
if os.path.exists(manifest_path):
    try:
        manifest = json.load(open(manifest_path))
    except (OSError, ValueError) as e:
        manifest_errors.append(f"unreadable screenshots.json: {e}")
    if not isinstance(manifest, list) or len(manifest) == 0:
        manifest_errors.append("screenshots.json is empty (0 screenshots captured)")
else:
    manifest_errors.append("missing screenshots.json manifest")

# R5-10: Enforce exact expected groups, anchor tests, and minimum screenshots per display profile.
PROFILE_SPECS = {
    "full": {
        "groups": ("Performance", "Keyboard", "Layout", "Security", "Rex", "Account", "Limits", "Tokens", "App", "Lifecycle"),
        "anchors": [
            ("Layout", "no ellipsized actionable labels"),
            ("Keyboard", "arrow-key tabs"),
            ("Performance", "visible-paint tab switches"),
            ("Security", "R3-03/R4-02:"),
            ("Limits", "six windows fit"),
            ("Remote · Claude", "a terminal session not on Remote Control"),
            ("Remote · Codex", "a stray server"),
            ("Rex", "running: compact dock expands"),
        ],
        "min_shots": 75,
    },
    "768p": {
        "groups": ("Rex", "Layout", "Keyboard"),
        "anchors": [
            ("Rex", "running: compact dock expands"),
            ("Layout", "no ellipsized actionable labels"),
            ("Keyboard", "arrow-key tabs"),
        ],
        "min_shots": 12,
    },
    "hidpi2x": {
        "groups": ("Rex", "Layout", "Keyboard", "Performance"),
        "anchors": [
            ("Rex", "running: compact dock expands"),
            ("Layout", "no ellipsized actionable labels"),
            ("Keyboard", "arrow-key tabs"),
            ("Performance", "visible-paint tab switches"),
        ],
        "min_shots": 13,
    },
}

spec = PROFILE_SPECS.get(profile)
required_anchors = spec["anchors"] if spec else PROFILE_SPECS["full"]["anchors"]
expected_required = []
for idx, r in enumerate(res, start=1):
    if r["status"] != "PASS":
        continue
    for grp, prefix in required_anchors:
        if r["group"] == grp and r["name"].startswith(prefix):
            slug = f"{idx:02d}-{re.sub(r'[^a-z0-9]+', '-', r['name'].lower())[:60]}.png"
            expected_required.append(slug)
            break

manifest_set = set(manifest) if isinstance(manifest, list) else set()
for req in expected_required:
    if req not in manifest_set:
        manifest_errors.append(f"required screenshot absent from manifest: {req}")

if spec and len(manifest_set) < spec["min_shots"]:
    manifest_errors.append(f"profile {profile!r} captured too few screenshots ({len(manifest_set)} < {spec['min_shots']})")

for rel in sorted(manifest_set | set(expected_required)):
    err = verify_full_png(os.path.join(out, rel), rel)
    if err:
        manifest_errors.append(err)

# R4-12, R5-10, R6-11 & R7-09: Enforce exact complete test-name membership per official profile
# (parsed directly from widget-e2e.js for zero drift) and reject unauthorized AU_E2E_ONLY filters
# unless AU_ALLOW_PARTIAL=1 is explicitly passed for diagnostic runs.
AUTHORIZED_FILTERS = {
    "full": {""},
    "768p": {"", "^Rex|^Layout|^Keyboard"},
    "hidpi2x": {"", "^Rex|^Layout|^Keyboard|visible-paint"},
}
PROFILE_TEST_REGEX = {
    "full": None,
    "768p": r"^Rex|^Layout|^Keyboard",
    "hidpi2x": r"^Rex|^Layout|^Keyboard|visible-paint",
}

def load_expected_tests(js_path, regex_pat):
    src = open(js_path, encoding="utf-8").read()
    pat = re.compile(r"^\s*test\(\s*'((?:\\.|[^'])*)'\s*,\s*'((?:\\.|[^'])*)'\s*,", re.M)
    unesc = lambda s: s.replace("\\'", "'").replace("\\\\", "\\")
    pairs = [(unesc(g), unesc(nm)) for g, nm in pat.findall(src)]
    if regex_pat:
        pairs = [t for t in pairs if re.search(regex_pat, f"{t[0]} › {t[1]}", re.I)]
    return pairs

contract_errors = []
if spec:
    if only_filter not in AUTHORIZED_FILTERS[profile] and not allow_partial:
        contract_errors.append(
            f"profile {profile!r}: unauthorized AU_E2E_ONLY={only_filter!r} (pass AU_ALLOW_PARTIAL=1 for diagnostic runs)"
        )
    try:
        expected_pairs = load_expected_tests(e2e_source, PROFILE_TEST_REGEX[profile])
    except OSError as e:
        expected_pairs = []
        contract_errors.append(f"could not read test manifest source {e2e_source}: {e}")
    if expected_pairs:
        actual_pairs = [(r["group"], r["name"]) for r in res]
        status_by_pair = {(r["group"], r["name"]): r["status"] for r in res}
        exp_set = set(expected_pairs)
        act_set = set(actual_pairs)
        missing_tests = [f"{g} › {nm}" for g, nm in expected_pairs if (g, nm) not in act_set]
        extra_tests = [f"{g} › {nm}" for g, nm in actual_pairs if (g, nm) not in exp_set]
        if missing_tests:
            contract_errors.append(
                f"profile {profile!r}: missing {len(missing_tests)} expected tests ({missing_tests[0]})"
            )
        if extra_tests:
            contract_errors.append(
                f"profile {profile!r}: unexpected {len(extra_tests)} tests ({extra_tests[0]})"
            )
        if len(actual_pairs) != len(expected_pairs):
            contract_errors.append(
                f"profile {profile!r}: expected {len(expected_pairs)} tests, got {len(actual_pairs)}"
            )
        # R8-09 & R9-07: Require EVERY expected official-profile test to have status == "PASS".
        # Only Contract may be SKIP when explicitly authorized by AU_ALLOW_PARTIAL=1 (require_contract=False).
        non_pass_tests = [
            f"{g} › {nm} ({status_by_pair[(g, nm)]})"
            for g, nm in expected_pairs
            if (g, nm) in status_by_pair
            and status_by_pair[(g, nm)] != "PASS"
            and not (g == "Contract" and allow_partial and not require_contract and status_by_pair[(g, nm)] == "SKIP")
        ]
        if non_pass_tests:
            contract_errors.append(
                f"profile {profile!r}: {len(non_pass_tests)} expected test(s) did not pass ({non_pass_tests[0]})"
            )
    passed_by_group = collections.defaultdict(list)
    for r in res:
        if r["status"] == "PASS":
            passed_by_group[r["group"]].append(r["name"])
    for req_group in spec["groups"]:
        if not passed_by_group[req_group]:
            contract_errors.append(f"profile {profile!r}: required anchor group missing or unpassed: {req_group}")
    for req_group, req_prefix in spec["anchors"]:
        if not any(nm.startswith(req_prefix) for nm in passed_by_group[req_group]):
            contract_errors.append(f"profile {profile!r}: required anchor test missing: {req_group} › {req_prefix}")
elif profile in ("partial", "custom", "none"):
    if not allow_partial:
        contract_errors.append(f"partial profile {profile!r} requires explicit AU_ALLOW_PARTIAL=1")
else:
    contract_errors.append(f"unknown AU_PROFILE {profile!r}")

if require_contract:
    contract_rows = [r for r in res if r["group"] == "Contract"]
    if not contract_rows:
        contract_errors.append("AU_REQUIRE_CONTRACT=1 set, but no Contract test ran")
    else:
        for r in contract_rows:
            if r["status"] != "PASS":
                contract_errors.append(f"Contract test did not pass ({r['status']}): {r['name']}")

print(f"\nShell errors/warnings (JS/CRITICAL/St-WARNING): {len(js)}")
for l in js[:10]:
    print("  " + l[:200])
for e in harness_errors[:10]:
    print("  HARNESS FAIL: " + e)
for e in manifest_errors[:10]:
    print("  MANIFEST FAIL: " + e)
for e in contract_errors[:10]:
    print("  CONTRACT FAIL: " + e)
if len(res) == 0:
    print("widget e2e: FAIL — 0 tests matched (check AU_E2E_ONLY filter)")
    sys.exit(1)
print(f"widget e2e: {n['PASS']} passed, {n['FAIL']} failed, {n['SKIP']} skipped")
sys.exit(1 if n["FAIL"] or js or harness_errors or manifest_errors or contract_errors else 0)
PY
