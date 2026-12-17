#!/usr/bin/env bash
# Build and install AI Tracker for the current user:
#   collector  -> ~/.local/bin/agent-usage                                   (Rust, via cargo)
#   extension  -> ~/.local/share/gnome-shell/extensions/ai-tracker@danielmapar
#   app        -> "AI Tracker" in Activities (opens the widget; Quit in its right-click menu)
#                 and the `ai-tracker [--quit]` command in ~/.local/bin
# Usage: ./install.sh
# The UI is installed under a new build name each time, so once the loader is live (after the first
# login with this extension.js) a running shell picks up a new build with a disable/enable.
set -euo pipefail

REPO=$(cd "$(dirname "$0")" && pwd)
UUID=ai-tracker@danielmapar
SRC="$REPO/extension/$UUID"
DEST="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions/$UUID"
BIN="$HOME/.local/bin"
CARGO=${CARGO:-$(command -v cargo || echo "$HOME/.cargo/bin/cargo")}
for a in "$@"; do
    case "$a" in
        -h | --help) sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $a (try --help)" >&2; exit 2 ;;
    esac
done

echo "==> collector"
[ -x "$CARGO" ] || { echo "cargo not found: install Rust from https://rustup.rs" >&2; exit 1; }
"$CARGO" build --release --quiet --manifest-path "$REPO/collector/Cargo.toml"
mkdir -p "$BIN"
install -m 755 "$REPO/collector/target/release/agent-usage" "$BIN/agent-usage"
echo "    $BIN/agent-usage"
echo "==> extension"
mkdir -p "$DEST/icons" "$DEST/lib" "$DEST/builds"
# extension.js is the loader. Replace it only when it changed: a new loader needs a re-login.
loader_changed=0
if ! cmp -s "$SRC/extension.js" "$DEST/extension.js"; then
    install -m 644 "$SRC/extension.js" "$DEST/extension.js"
    loader_changed=1
fi
install -m 644 "$SRC/metadata.json" "$SRC/stylesheet.css" "$SRC/ui.js" "$DEST/"
# Reconcile only our JS modules so retired views cannot linger after upgrades.
for module in "$DEST"/lib/*.js; do
    if [ -f "$module" ] && [ ! -f "$SRC/lib/${module##*/}" ]; then
        rm -- "$module"
    fi
done
install -m 644 "$SRC"/lib/*.js "$DEST/lib/"
install -m 644 "$SRC"/icons/*.svg "$DEST/icons/"
stamp="$(date +%Y%m%d%H%M%S)"
build="builds/$stamp/ui.js"
mkdir -p "$DEST/builds/$stamp/lib"
install -m 644 "$SRC/ui.js" "$DEST/builds/$stamp/ui.js"
install -m 644 "$SRC"/lib/*.js "$DEST/builds/$stamp/lib/"
printf '%s\n' "$build" > "$DEST/ui-current.tmp"
mv "$DEST/ui-current.tmp" "$DEST/ui-current"
# Older builds are no longer referenced (root ui.js + lib/ stay as the loader's fallback).
find "$DEST" -maxdepth 1 -name 'ui-*.js' -delete
find "$DEST/builds" -mindepth 1 -maxdepth 1 -type d ! -name "$stamp" -exec rm -rf -- {} +
echo "    $DEST ($build)"

# Enabled at the next login even if this shell has never seen the extension. Installing turns a
# quit widget back on: Quit puts it on GNOME's disabled list, which wins over the enabled one.
python3 -I - "$UUID" <<'EOF' || echo "    could not update GNOME settings here; enable it later with: gnome-extensions enable $UUID"
import ast, subprocess, sys
uuid = sys.argv[1]
def get(key):
    raw = subprocess.check_output(["gsettings", "get", "org.gnome.shell", key], text=True)
    return ast.literal_eval(raw.replace("@as ", "").strip())
def put(key, value):
    subprocess.check_call(["gsettings", "set", "org.gnome.shell", key, str(value)])
off = get("disabled-extensions")
if uuid in off:
    put("disabled-extensions", [u for u in off if u != uuid])
    print(f"    turned {uuid} back on (it had been quit)")
on = get("enabled-extensions")
if uuid not in on:
    put("enabled-extensions", on + [uuid])
    print(f"    enabled {uuid}")
EOF

echo "==> app"
APP_ID=io.github.danielmapar.AiTracker
SHARE="${XDG_DATA_HOME:-$HOME/.local/share}"
mkdir -p "$SHARE/applications" "$SHARE/icons/hicolor/scalable/apps"
install -m 755 "$REPO/app/ai-tracker" "$BIN/ai-tracker"
install -m 644 "$REPO/app/$APP_ID.svg" "$SHARE/icons/hicolor/scalable/apps/$APP_ID.svg"
python3 -I - "$REPO/app/$APP_ID.desktop.in" "$SHARE/applications/.$APP_ID.desktop.tmp" "$BIN" <<'EOF'
import pathlib, sys
src, dst, bin_dir = sys.argv[1], sys.argv[2], sys.argv[3]
# Desktop Entry Exec double-quoted argument escaping: \, ", `, $, and % -> %%.
escaped = (bin_dir
    .replace("\\", "\\\\")
    .replace('"', '\\"')
    .replace("`", "\\`")
    .replace("$", "\\$")
    .replace("%", "%%"))
text = pathlib.Path(src).read_text(encoding="utf-8").replace("@BIN@", escaped)
pathlib.Path(dst).write_text(text, encoding="utf-8")
EOF
chmod 644 "$SHARE/applications/.$APP_ID.desktop.tmp"
mv "$SHARE/applications/.$APP_ID.desktop.tmp" "$SHARE/applications/$APP_ID.desktop"
if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$SHARE/applications" || true; fi
echo "    \"AI Tracker\" in Activities, and the command: ai-tracker [--quit]"

echo "==> reload"
shell_pid=$(pgrep -u "$(id -u)" -x gnome-shell | head -n1 || true)
if [ -z "$shell_pid" ]; then
    echo "    GNOME Shell is not running; the widget loads at your next login."
    exit 0
fi
shell_etimes=$(ps -o etimes= -p "$shell_pid" 2>/dev/null | tr -d ' ' || true)
if [ -z "$shell_etimes" ]; then
    echo "    GNOME Shell is not running; the widget loads at your next login."
    exit 0
fi
shell_started=$(( $(date +%s) - shell_etimes ))
loader_mtime=$(stat -c %Y "$DEST/extension.js")
if [ "$loader_changed" = 0 ] && [ "$shell_started" -gt "$loader_mtime" ] && gnome-extensions info "$UUID" >/dev/null 2>&1; then
    # This shell runs the current loader: a disable/enable imports the new build.
    gnome-extensions disable "$UUID" || true
    gnome-extensions enable "$UUID"
    echo "    reloaded in place"
else
    echo "    This GNOME session started before the current loader was installed."
    echo "    Log out and back in once; after that, ./install.sh reloads the widget in place."
fi
