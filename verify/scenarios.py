import copy, json, sys, time, pathlib
sample = json.load(open(sys.argv[1]))
out = pathlib.Path(sys.argv[2])
now = int(time.time())
H, D = 3600, 86400

def base():
    s = copy.deepcopy(sample)
    s["generated_at"] = now
    s["claude"]["account"]["observation"] = "verified"
    s["codex"]["account"]["observation"] = "verified"
    s["gemini"]["account"]["observation"] = "verified"
    s["claude"]["workers"]["server"]["observation"] = "verified"
    s["claude"]["workers"]["server"]["connectivity_observation"] = "verified"
    s["claude"]["workers"]["server"]["occupancy_observation"] = "verified"
    s["claude"]["workers"]["server"]["capacity_verified"] = True
    s["claude"]["workers"]["sessions"]["observation"] = "verified"
    s["codex"]["workers"]["service"]["observation"] = "verified"
    s["codex"]["workers"]["service"]["relay"]["observation"] = "verified"
    s["codex"]["workers"]["watchdog"]["observation"] = "verified"
    s["codex"]["workers"]["ssh"]["observation"] = "verified"
    s["gemini"]["workers"]["daemon"]["observation"] = "verified"
    s["gemini"]["workers"]["sessions"]["observation"] = "verified"
    s["claude"]["usage"]["windows"] = [{"label": "Weekly", "pct": 24.0, "resets_at": now + 3*D + 22*H}]
    s["codex"]["usage"]["windows"] = [{"label": "Weekly", "pct": 11.0, "resets_at": now + 3*D + 5*H}]
    s["codex"]["workers"]["watchdog"]["last_run"] = now - 17*60
    s["gemini"]["usage"]["windows"] = [{"label": "5-hour · Gemini", "pct": 22.0, "resets_at": now + 3*H + 15*60}]
    return s

sc = {}
sc["healthy"] = base()

s = base()  # two windows each, still healthy
s["claude"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 38.0, "resets_at": now + 2*H + 10*60},
    {"label": "Weekly", "pct": 24.0, "resets_at": now + 3*D + 22*H}]
s["codex"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 7.0, "resets_at": now + 4*H + 2*60},
    {"label": "Weekly", "pct": 11.0, "resets_at": now + 3*D + 5*H}]
s["gemini"]["usage"]["windows"] = [
    {"label": "5-hour · Gemini", "pct": 22.0, "resets_at": now + 3*H + 15*60},
    {"label": "5-hour · Claude & GPT", "pct": 5.0, "resets_at": now + 4*H + 40*60}]
sc["two"] = s

s = base()  # heavy: near limits and remote-access trouble
s["claude"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 92.0, "resets_at": now + 1*H + 12*60},
    {"label": "Weekly", "pct": 74.0, "resets_at": now + 2*D + 4*H},
    {"label": "Weekly · Opus", "pct": 31.0, "resets_at": now + 2*D + 4*H}]
s["claude"]["usage"]["extra_usage"] = {"pct": 45.0, "used": 2250, "limit": 5000, "currency": "USD"}
s["claude"]["workers"]["server"]["state"] = "Reconnecting"
s["claude"]["workers"]["server"]["capacity_verified"] = False
s["claude"]["workers"]["server"]["occupancy_observation"] = "unverified"
s["claude"]["workers"]["sessions"] = {"connected": 2, "not_connected": ["api-refactor"], "total": 3, "observation": "verified"}
s["claude"]["workers"]["auto_connect"] = False
s["codex"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 100.0, "resets_at": now + 38*60},
    {"label": "Weekly", "pct": 81.0, "resets_at": now + 1*D + 3*H}]
s["codex"]["usage"]["limit_reached"] = "primary"
s["codex"]["workers"]["stray_servers"] = 1
s["codex"]["workers"]["watchdog"]["last_ok"] = False
s["codex"]["workers"]["watchdog"]["last_message"] = "stray app-server found; restarting service"
s["codex"]["workers"]["service"]["relay"]["status"] = "disconnected"
s["codex"]["workers"]["ssh"]["active"] = False
s["gemini"]["usage"]["windows"] = [
    {"label": "5-hour · Gemini", "pct": 94.0, "resets_at": now + 1*H + 45*60},
    {"label": "5-hour · Claude & GPT", "pct": 72.0, "resets_at": now + 2*H + 10*60}]
s["gemini"]["workers"]["daemon"]["state"] = "Reconnecting"
s["gemini"]["workers"]["sessions"] = {"connected": 1, "total": 3, "observation": "verified"}
sc["heavy"] = s

s = base()  # logged out everywhere
s["claude"]["account"] = {"logged_in": False, "observation": "verified"}
s["claude"]["usage"] = {"error": "Not signed in to Claude Code"}
s["claude"]["tokens"]["today_total"] = 0; s["claude"]["tokens"]["today_output"] = 0; s["claude"]["tokens"]["today_uncached_input"] = 0
s["claude"]["workers"]["server"] = {"service_active": False, "state": None, "capacity": None, "link": None, "sessions": [], "observation": "verified"}
s["claude"]["workers"]["sessions"] = {"connected": 0, "not_connected": [], "total": 0, "observation": "verified"}
s["codex"]["account"] = {"logged_in": False, "observation": "verified"}
s["codex"]["usage"] = {"error": "Codex is not reachable"}
s["codex"]["tokens"] = None
s["codex"]["workers"]["service"] = {"running": False, "observation": "verified", "relay": {"status": "service not running", "observation": "verified"}}
s["gemini"]["account"] = {"logged_in": False, "observation": "verified"}
s["gemini"]["usage"] = {"error": "Not signed in to Gemini (Antigravity)"}
s["gemini"]["tokens"]["today_total"] = 0; s["gemini"]["tokens"]["today_output"] = 0; s["gemini"]["tokens"]["today_uncached_input"] = 0
s["gemini"]["workers"]["daemon"] = {"service_active": False, "state": None, "instance_name": None, "link": None, "observation": "verified"}
s["gemini"]["workers"]["sessions"] = {"connected": 0, "total": 0, "observation": "verified"}
sc["loggedout"] = s

s = base()  # API error + empty windows + service down
s["claude"]["usage"] = {"error": "claude.ai is rate-limiting usage checks. Try Refresh again in a minute.", "stale": {"account_email": "user@example.com", "windows": [{"label": "Weekly", "pct": 25.0, "resets_at": now + 3*D + 21*H}], "extra_usage": None, "fetched_at": now - 7*60}}
s["claude"]["workers"]["server"]["service_active"] = False
s["claude"]["workers"]["server"]["state"] = None
s["codex"]["usage"]["windows"] = []
s["codex"]["usage"]["credits"] = "unlimited"
s["gemini"]["usage"] = {"error": "Google is rate-limiting quota checks. Try Refresh again in a minute.", "stale": {"account_email": "user@example.com", "plan": "ultra", "credits": 500, "windows": [{"label": "5-hour · Gemini", "pct": 18.0, "resets_at": now + 3*H + 10*60}], "fetched_at": now - 9*60}}
s["gemini"]["workers"]["daemon"]["service_active"] = False
s["gemini"]["workers"]["daemon"]["state"] = None
sc["apierror"] = s

s = base()  # many windows (layout stress)
s["claude"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 12.0, "resets_at": now + 4*H},
    {"label": "Weekly", "pct": 55.0, "resets_at": now + 1*D + 1*H},
    {"label": "Weekly · Opus", "pct": 71.0, "resets_at": now + 1*D + 1*H},
    {"label": "Weekly · Sonnet", "pct": 18.0, "resets_at": now + 1*D + 1*H},
    {"label": "Weekly · apps", "pct": 0.0, "resets_at": None},
    {"label": "Weekly · Cowork", "pct": 3.0, "resets_at": now + 6*D}]
s["codex"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 20.0, "resets_at": now + 3*H},
    {"label": "Weekly", "pct": 40.0, "resets_at": now + 4*D},
    {"label": "5-hour · gpt-5-codex-mini", "pct": 2.0, "resets_at": now + 3*H},
    {"label": "Weekly · gpt-5-codex-mini", "pct": 9.0, "resets_at": now + 4*D}]
s["gemini"]["usage"]["windows"] = [
    {"label": "5-hour · Gemini Pro", "pct": 42.0, "resets_at": now + 2*H + 30*60},
    {"label": "5-hour · Gemini Flash", "pct": 14.0, "resets_at": now + 3*H},
    {"label": "5-hour · Claude & GPT", "pct": 6.0, "resets_at": now + 4*H},
    {"label": "Weekly · Gemini Pro", "pct": 29.0, "resets_at": now + 5*D}]
sc["many"] = s

s = base()  # codex section missing, claude workers missing
s["codex"] = None
s["claude"]["workers"] = None
sc["partial"] = s

for k, v in sc.items():
    (out / f"{k}.json").write_text(json.dumps(v))
(out / "garbage.json").write_text("this is not json {")
print("wrote", len(sc) + 1, "scenarios")

# ---------- v3 ----------
def line(delay, obj):
    return f"{delay} {json.dumps(obj)}"

H6 = 6*H + 40*60
def with_history(s):
    srv = s["claude"]["workers"]["server"]
    srv["since"] = now - H6
    srv["drops_today"] = [{"at": now - 3*H, "secs": 3}, {"at": now - 2*H - 30*60, "secs": 14}, {"at": now - 40*60, "secs": 6}]
    svc = s["codex"]["workers"]["service"]
    svc["since"] = now - 7*H
    s["codex"]["workers"]["watchdog"]["events_today"] = {"restarts": 2, "relay_misses": 3, "recent": [
        {"at": now - 5*H, "msg": "relay status=unknown (miss 2 of 3)"},
        {"at": now - 5*H + 60, "msg": "relay status=unknown (miss 3 of 3)"},
        {"at": now - 5*H + 61, "msg": "restarting background service"},
        {"at": now - 4*H - 20*60, "msg": "background service not running; starting it"},
        {"at": now - 4*H - 20*60 + 3, "msg": "background service is back"}]}
    gd = s["gemini"]["workers"]["daemon"]
    gd["since"] = now - 5*H - 20*60
    gd["drops_today"] = [{"at": now - 2*H, "secs": 8}, {"at": now - 50*60, "secs": 4}]
    return s

hist = with_history(copy.deepcopy(sc["two"]))
(out / "history.json").write_text(json.dumps(hist))

# streamed: saved numbers first (dimmed, "updating…"), then Claude + Gemini limits, then Codex
old = copy.deepcopy(hist)
old["claude"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 21.0, "resets_at": now + 2*H + 10*60},
    {"label": "Weekly", "pct": 22.0, "resets_at": now + 3*D + 22*H}]
old["codex"]["usage"]["windows"] = [{"label": "5-hour", "pct": 3.0, "resets_at": now + 4*H}, {"label": "Weekly", "pct": 9.0, "resets_at": now + 3*D + 5*H}]
old["codex"]["tokens"]["today"] = 1000000
old["gemini"]["usage"]["windows"] = [
    {"label": "5-hour · Gemini", "pct": 14.0, "resets_at": now + 3*H + 15*60},
    {"label": "5-hour · Claude & GPT", "pct": 2.0, "resets_at": now + 4*H + 40*60}]
f1 = copy.deepcopy(old); f1["pending"] = ["claude.usage", "gemini.usage", "codex.usage", "codex.tokens"]
f2 = copy.deepcopy(old); f2["claude"]["usage"] = hist["claude"]["usage"]; f2["gemini"]["usage"] = hist["gemini"]["usage"]; f2["pending"] = ["codex.usage", "codex.tokens"]
f3 = copy.deepcopy(hist); f3["pending"] = []
(out / "stream.stream").write_text("\n".join([line(0.05, f1), line(1.2, f2), line(1.2, f3)]) + "\n")

# first ever run: nothing saved yet, so loading parts show skeletons
g1 = copy.deepcopy(hist); g1["claude"]["usage"] = None; g1["codex"]["usage"] = None; g1["codex"]["tokens"] = None; g1["gemini"]["usage"] = None
g1["claude"]["workers"]["server"]["drops_today"] = None
g1["gemini"]["workers"]["daemon"]["drops_today"] = None
g1["pending"] = ["claude.usage", "gemini.usage", "codex.usage", "codex.tokens", "claude.drops", "gemini.drops"]
(out / "firstever.stream").write_text("\n".join([line(0.05, g1), line(1.6, f3)]) + "\n")

# collector dies after the first frame
(out / "dies.stream").write_text(line(0.05, f1) + "\n")

# heavy + history: every fix button
hv = with_history(copy.deepcopy(sc["heavy"]))
hv["codex"]["workers"]["service"]["since"] = now - 25*60
(out / "fixes.json").write_text(json.dumps(hv))
(out / "snapshot-heavy.json").write_text(json.dumps(hv))

# live Claude limits turned off (the default for new installs)
off = copy.deepcopy(sc["two"]); off["claude"]["usage"] = {"off": True}
(out / "claudeoff.json").write_text(json.dumps(off))

# ---------- demo.gif (verify/demo.sh) ----------
before = copy.deepcopy(hist)
before["claude"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 31.0, "resets_at": now + 2*H + 10*60},
    {"label": "Weekly", "pct": 22.0, "resets_at": now + 3*D + 22*H}]
before["codex"]["usage"]["windows"] = [
    {"label": "5-hour", "pct": 4.0, "resets_at": now + 4*H + 2*60},
    {"label": "Weekly", "pct": 10.0, "resets_at": now + 3*D + 5*H}]
before["codex"]["tokens"]["today"] = 21800000
(out / "demo-before.json").write_text(json.dumps(before))
d1 = copy.deepcopy(before); d1["pending"] = ["claude.usage", "codex.usage", "codex.tokens"]
d2 = copy.deepcopy(before); d2["claude"]["usage"] = hist["claude"]["usage"]; d2["pending"] = ["codex.usage", "codex.tokens"]
d3 = copy.deepcopy(hist); d3["pending"] = []
(out / "demo-stream.stream").write_text("\n".join([line(0.05, d1), line(1.1, d2), line(0.6, d3)]) + "\n")
problem = copy.deepcopy(hist)
problem["codex"]["workers"]["service"]["relay"]["status"] = "disconnected"
problem["codex"]["workers"]["stray_servers"] = 1
(out / "demo-problem.json").write_text(json.dumps(problem))
fixed = copy.deepcopy(hist)
fixed["codex"]["workers"]["service"]["since"] = now + 8
ev = fixed["codex"]["workers"]["watchdog"]["events_today"]
ev["restarts"] += 1
ev["recent"] += [{"at": now + 6, "msg": "unmanaged app-server (4242) is blocking the background service; replacing it"},
                 {"at": now + 9, "msg": "background service is back"}]
fixed["codex"]["workers"]["watchdog"]["last_message"] = "background service is back"
(out / "demo-healthy.json").write_text(json.dumps(fixed))

# Codex slow or unreachable: limits and token totals fall back to the last good values
cs = copy.deepcopy(sc["two"])
cs["codex"]["usage"] = {"error": "Could not read limits: timeout",
                        "stale": {**sc["two"]["codex"]["usage"], "account_email": "user@example.com", "fetched_at": now - 25*60}}
cs["codex"]["tokens"] = {"error": "Codex token totals did not load: timeout",
                         "stale": {**sc["two"]["codex"]["tokens"], "account_email": "user@example.com", "fetched_at": now - 25*60}}
(out / "codexstale.json").write_text(json.dumps(cs))

# Ultra (the renamed Max 20x): the login says "max" and the collector reports "ultra"; no 5-hour
# window, and a separate weekly Fable limit
ul = copy.deepcopy(sc["healthy"])
ul["claude"]["account"]["plan"] = "ultra"
ul["claude"]["usage"]["windows"] = [
    {"label": "Weekly", "pct": 32.0, "resets_at": now + 3*D + 4*H},
    {"label": "Weekly · Fable", "pct": 0.0, "resets_at": now + 3*D + 4*H}]
(out / "ultra.json").write_text(json.dumps(ul))

# Codex Desktop holds the relay under the background service's identity: the service is refused
# (relay "errored") but the phone reaches this computer through the desktop app
cd = copy.deepcopy(sc["two"])
cd["codex"]["workers"]["service"]["relay"] = {"name": "my-laptop", "status": "errored", "observation": "verified"}
cd["codex"]["workers"]["watchdog"]["relay_held_by"] = "Codex Desktop"
cd["codex"]["workers"]["watchdog"]["last_message"] = "phone link held by Codex Desktop on this computer; not restarting"
(out / "codexdesktop.json").write_text(json.dumps(cd))

# ---------- shared Rex terminal server dock ----------
def with_rex(base_sc, rex_obj):
    s = copy.deepcopy(sc[base_sc])
    obj = copy.deepcopy(rex_obj)
    if "observation" not in obj:
        obj["observation"] = "unavailable" if obj.get("state") == "unreadable" else "verified"
    s["rex"] = obj
    return s

rex_running = with_rex("two", {
    "installed": True,
    "state": "running",
    "since": now - (4 * H + 18 * 60),
    "result": "success",
    "restarts": 0,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": True,
    "socket": "running",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": 1,
    "terminals": 4,
    "by_tool": {"claude": 2, "codex": 1, "gemini": 1},
    "tailscale": {
        "configured": True,
        "state": "ready",
        "hostname": "rex-fedora",
        "https_url": "https://rex-fedora.tail624f02.ts.net",
        "login_url": None,
    },
})
(out / "rex-running.json").write_text(json.dumps(rex_running))

rex_zero = with_rex("healthy", {
    "installed": True,
    "state": "running",
    "since": now - 15 * 60,
    "result": "success",
    "restarts": 0,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": True,
    "socket": "running",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": 0,
    "terminals": 0,
    "by_tool": {"claude": 0, "codex": 0, "gemini": 0},
    "tailscale": {"configured": False, "state": "off", "hostname": None, "https_url": None, "login_url": None},
})
(out / "rex-zero.json").write_text(json.dumps(rex_zero))

rex_standby = with_rex("healthy", {
    "installed": True,
    "state": "standby",
    "since": None,
    "result": "success",
    "restarts": 0,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": True,
    "socket": "listening",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": None,
    "terminals": None,
    "by_tool": {"claude": 0, "codex": 0, "gemini": 0},
    "tailscale": {"configured": True, "state": "off", "hostname": "rex-fedora", "https_url": None, "login_url": None},
})
(out / "rex-standby.json").write_text(json.dumps(rex_standby))

rex_stopped = with_rex("healthy", {
    "installed": True,
    "state": "stopped",
    "since": None,
    "result": "success",
    "restarts": 0,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": False,
    "socket": "dead",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": None,
    "terminals": None,
    "by_tool": {"claude": 0, "codex": 0, "gemini": 0},
    "tailscale": {"configured": True, "state": "off", "hostname": "rex-fedora", "https_url": None, "login_url": None},
})
(out / "rex-stopped.json").write_text(json.dumps(rex_stopped))

rex_login = with_rex("healthy", {
    "installed": True,
    "state": "running",
    "since": now - 25 * 60,
    "result": "success",
    "restarts": 0,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": True,
    "socket": "running",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": 1,
    "terminals": 1,
    "by_tool": {"claude": 1, "codex": 0, "gemini": 0},
    "tailscale": {
        "configured": True,
        "state": "needs_login",
        "hostname": "rex-fedora",
        "https_url": None,
        "login_url": "https://login.tailscale.com/a/fake123",
    },
})
(out / "rex-login.json").write_text(json.dumps(rex_login))

rex_failed = with_rex("healthy", {
    "installed": True,
    "state": "failed",
    "since": None,
    "result": "exit-code",
    "restarts": 2,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": True,
    "socket": "listening",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": None,
    "terminals": None,
    "by_tool": {"claude": 0, "codex": 0, "gemini": 0},
    "tailscale": {"configured": True, "state": "off", "hostname": "rex-fedora", "https_url": None, "login_url": None},
})
(out / "rex-failed.json").write_text(json.dumps(rex_failed))

rex_update = copy.deepcopy(rex_running)
rex_update["rex"]["update_pending"] = True
(out / "rex-update.json").write_text(json.dumps(rex_update))

# Passive socket-activated Rex with --tailscale and no --extra-listen status socket:
# never claims verified Tailscale readiness in the header; shows honest passive note in drawer.
rex_passive = with_rex("two", {
    "installed": True,
    "state": "running",
    "since": now - (4 * H + 18 * 60),
    "result": "success",
    "restarts": 0,
    "has_socket": True,
    "socket_usable": True,
    "socket_active": True,
    "socket": "running",
    "enabled": "socket",
    "persists": True,
    "update_pending": False,
    "sessions": None,
    "terminals": 4,
    "by_tool": {"claude": 2, "codex": 1, "gemini": 1},
    "tailscale": {
        "configured": True,
        "state": "unprobed",
        "hostname": "rex-fedora",
        "https_url": None,
        "login_url": None,
    },
})
(out / "rex-running-passive.json").write_text(json.dumps(rex_passive))

# Unreadable systemd query (e.g. unreachable user bus) with no ad-hoc Rex process:
# never mistaken for confirmed absence when Rex was previously observed.
rex_unreadable = with_rex("two", {"installed": None, "state": "unreadable"})
(out / "rex-unreadable.json").write_text(json.dumps(rex_unreadable))
