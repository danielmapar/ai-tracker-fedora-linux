#!/bin/sh
# Every test, in order, then a summary. Sandboxed and made-up data only: nothing signs in or out,
# opens a browser, changes a service or calls a network API.
#   1. collector rustfmt               (cargo fmt --check)
#   2. collector clippy                (cargo clippy --all-targets -- -D warnings)
#   3. collector clippy (features)     (cargo clippy --all-targets --features test-endpoints -- -D warnings)
#   4. collector unit tests            (cargo test --release)
#   5. collector build                 (cargo build --release)
#   6. UI WCAG AA contrast             (verify/contrast-check.py — normal, nested & dimmed surfaces)
#   7. UI JS lint                      (verify/lint-js.mjs — SpiderMonkey AST, size cap, CSS shadow)
#   8. UI GJS unit tests               (verify/unit/ui_unit.mjs)
#   9. shellcheck (when installed)     (install.sh, app, watchdog, verify scripts)
#  10. collector end-to-end            (real binary, fake HOME / systemd / journal / Codex & Rex)
#  11. Codex watchdog                  (fake Codex, fake databases, stand-in service)
#  12. AI Tracker app                  (open / quit script, installer upgrade check, fake GNOME Shell D-Bus)
#  13. widget end-to-end               (real GNOME Shell, headless; AU_REQUIRE_CONTRACT=1 + manifest)
#  14. Short display (768p)            (1366x768 verifying Rex, Layout, Keyboard & scrollbar clearance)
#  15. 2x HiDPI (2560x1536 @ 2x)       (2x scale verifying Rex, Layout, Keyboard & visible-paint p95)
#  16. widget visual walk-through      (screenshots of every state, verify/out/, zero St-WARNING)
set -u
V=$(cd "$(dirname "$0")" && pwd)
R=$(dirname "$V")
CARGO=${CARGO:-$(command -v cargo || echo "$HOME/.cargo/bin/cargo")}
EXTRA=$(mktemp -d "${TMPDIR:-/tmp}/au-test-all.XXXXXX")
trap 'rm -rf "$EXTRA"' EXIT
summary=""
step() { # name, command...
    name=$1; shift
    printf '\n=== %s\n' "$name"
    start=$(date +%s)
    if "$@"; then s=PASS; else s=FAIL; fi
    summary="$summary$(printf '%-34s %s  (%ss)' "$name" "$s" $(( $(date +%s) - start )))\n"
}
step "collector rustfmt" "$CARGO" fmt --manifest-path "$R/collector/Cargo.toml" -- --check
step "collector clippy" "$CARGO" clippy --all-targets --quiet --manifest-path "$R/collector/Cargo.toml" -- -D warnings
step "collector clippy (test-endpoints)" "$CARGO" clippy --all-targets --features test-endpoints --quiet --manifest-path "$R/collector/Cargo.toml" -- -D warnings
step "collector unit tests" "$CARGO" test --release --quiet --manifest-path "$R/collector/Cargo.toml"
step "collector build" "$CARGO" build --release --quiet --manifest-path "$R/collector/Cargo.toml"
step "UI WCAG AA contrast" python3 -I "$V/contrast-check.py"
step "UI JS lint" gjs -m "$V/lint-js.mjs" --self-test
step "UI GJS unit tests" gjs -m "$V/unit/ui_unit.mjs"
if command -v shellcheck >/dev/null 2>&1; then
    step "shellcheck" shellcheck "$R/install.sh" "$R/app/ai-tracker" "$R/remote-workers/codex-remote-control-watchdog" "$R/remote-workers/codex-remote-stop-stray" "$V/run.sh" "$V/e2e.sh" "$V/test-all.sh" "$V/app-test.sh"
fi
step "collector end-to-end" python3 -I "$V/e2e/collector_e2e.py" --out "$EXTRA"
step "Codex watchdog" bash "$V/watchdog-test.sh"
step "AI Tracker app" bash "$V/app-test.sh"
step "widget end-to-end" env AU_PROFILE=full AU_REQUIRE_CONTRACT=1 sh "$V/e2e.sh" "$EXTRA"
step "Short display (768p)" env AU_PROFILE=768p AU_MONITOR=1366x768 AU_E2E_ONLY='^Rex|^Layout|^Keyboard' AU_OUT_DIR="$V/out-e2e/768p" sh "$V/e2e.sh" "$EXTRA"
step "2x HiDPI (2560x1536 @ 2x)" env AU_PROFILE=hidpi2x AU_MONITOR=2560x1536 AU_SCALE=2 AU_E2E_ONLY='^Rex|^Layout|^Keyboard|visible-paint' AU_OUT_DIR="$V/out-e2e/hidpi2x" sh "$V/e2e.sh" "$EXTRA"
visual() {
    # R5-10: Capture verify/run.sh's real exit status independently of tee, verify DONE === 'ok',
    # and perform full Pillow pixel decoding on every walkthrough screenshot.
    vis_rc=0
    sh "$V/run.sh" > "$EXTRA/visual.txt" 2>&1 || vis_rc=$?
    cat "$EXTRA/visual.txt"
    if [ "$vis_rc" -ne 0 ]; then
        echo "visual walk-through FAIL: verify/run.sh exited with status $vis_rc"
        return 1
    fi
    if [ "$(cat "$V/out/DONE" 2>/dev/null || true)" != "ok" ]; then
        echo "visual walk-through FAIL: verify/out/DONE is not 'ok'"
        return 1
    fi
    grep -q '^result: ok' "$EXTRA/visual.txt" &&
        ! grep -q '^FAIL' "$V/out/checks.txt" &&
        ! grep -E 'JS ERROR|JS WARNING|CRITICAL|St-WARNING' "$V/out/shell.log" | grep -qv 'NM.Object' &&
        python3 -I - "$V/out" <<'PY'
import glob, os, sys
from PIL import Image
out = sys.argv[1]
# R6-11: Exact required 68-file walkthrough manifest (matches verify/harness-extension.js).
REQUIRED_WALKTHROUGH_PNGS = (
    "00-panel-from-disk.png", "01-open-instant.png",
    "02-stream-frame1-claude.png", "03-stream-frame2-claude.png",
    "04-stream-frame2-codex.png", "05-stream-done-codex.png",
    "06-history-claude.png",
    "07-healthy-claude.png", "07-healthy-codex.png", "07-healthy-gemini.png",
    "08-stale-updating.png", "09-two-claude.png",
    "10-heavy-claude.png", "10-heavy-codex.png", "10-heavy-gemini.png", "10-panel-badge.png",
    "11-loggedout-claude.png", "11-loggedout-codex.png", "11-loggedout-gemini.png",
    "12-apierror-claude.png", "12-apierror-codex.png", "12-apierror-gemini.png",
    "13-many-claude.png", "13-many-codex.png", "13-many-gemini.png",
    "14-partial-claude.png", "14-partial-codex.png", "14-partial-gemini.png",
    "15-history-claude.png", "15-history-codex.png", "15-history-gemini.png",
    "15b-claude-limits-off.png", "15c-codex-saved-values.png",
    "15d-claude-ultra.png", "15e-codex-desktop-holds-link.png",
    "16-fixes-claude.png", "17-armed.png", "18-working.png",
    "19-done-checking.png", "20-rechecked.png", "21-fixes-codex.png",
    "22-fix-failed.png", "23-copied.png", "24-died-midway.png", "25-refresh-failed.png",
    "26-firstever-claude.png", "27-firstever-codex.png", "27b-firstever-gemini.png",
    "28-firstever-done-gemini.png", "29-skeleton.png",
    "30-fatal-garbage.png", "31-fatal-missing.png", "32-recovered.png",
    "33-refresh-click.png", "34-refresh-done.png",
    "35-heavy-icons-claude.png", "35-heavy-icons-codex.png", "35-heavy-icons-gemini.png",
    "35-panel-badge-icons.png",
    "36-rex-collapsed-claude.png", "36b-rex-collapsed-codex.png",
    "37-rex-expanded.png", "37b-rex-passive.png", "38-rex-armed.png",
    "39-rex-standby.png", "40-rex-stopped.png", "41-rex-login.png", "42-rex-failed.png",
)
expected = set(REQUIRED_WALKTHROUGH_PNGS)
present = {os.path.basename(p) for p in glob.glob(os.path.join(out, "*.png"))}
missing = sorted(expected - present)
extra = sorted(present - expected)
if missing or extra:
    if missing:
        print(f"visual walk-through FAIL: missing {len(missing)} required screenshots: {', '.join(missing[:10])}")
    if extra:
        print(f"visual walk-through FAIL: unexpected {len(extra)} extra screenshots: {', '.join(extra[:10])}")
    sys.exit(1)
for nm in sorted(expected):
    p = os.path.join(out, nm)
    try:
        with Image.open(p) as im:
            im.load()
            w, h = im.size
            if w <= 0 or h <= 0 or len(im.convert("RGBA").tobytes()) != w * h * 4:
                raise ValueError(f"invalid decoded pixel buffer ({w}x{h})")
    except Exception as e:
        print(f"visual walk-through FAIL: Pillow decode failed for {nm}: {e}")
        sys.exit(1)
print(f"visual walk-through: verified exact {len(expected)}/{len(expected)} manifest PNGs cleanly")
PY
}
step "widget visual walk-through" visual
printf '\n=== summary\n%b' "$summary"
case $summary in *FAIL*) exit 1 ;; esac
