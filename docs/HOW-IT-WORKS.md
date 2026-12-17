# How it works

<p>
  <img src="claude.png" width="300" alt="Claude tab">
  <img src="codex.png" width="300" alt="Codex tab">
  <img src="fixes.png" width="300" alt="Codex tab with problems and fix buttons">
</p>

## What each tab shows

- **Health line.** For example "Remote access healthy" or "5-hour at 92% · 3 remote issues".
- **Account and plan.** A Max 20x login shows as Ultra, the plan's name since 30 October 2026; the
  login files still say `max`. Google AI Ultra / Pro and Gemini Enterprise tiers come from Code Assist.
  - Signed out: **Log in…** opens a terminal with `claude auth login`, `codex login` or `agy login`.
  - Signed in: **Switch…** asks once, since signing out ends that tool's sessions on this computer.
    Then it opens a terminal that signs out (`claude auth logout`, `codex logout` or `agy logout`)
    and signs in again, so the browser can offer another account. A plain `login` would just
    approve the account the browser is already signed in to.
  - The widget never handles a login itself: it only reads what Claude Code, Codex and Antigravity
    saved, and the official tools do the signing in.
- **Plan limits.** A ring per limit window shows:
  - the percentage used;
  - a reset countdown;
  - a pace marker, a dot showing how much of the window has passed;
  - a projection such as "full in ~19m" when you are using it up faster than the window resets.

  Claude shows every window the account has, including model-scoped weekly limits such as Ultra's
  separate Fable limit. Gemini groups Antigravity's model quota buckets (such as Gemini and Claude &
  GPT) and shows AI Premium credits when present.
- **Tokens.**
  - Claude & Gemini: today's tokens on this computer, counted incrementally from local transcripts.
  - Codex: today, the last 7 days and lifetime, for the whole account.
- **Remote access.** A status chip per service, plus a midnight-to-now timeline with up-time and a dot
  for each drop or watchdog restart.
- **Fix buttons.** They appear only when something is wrong:
  - start or restart a service or daemon;
  - replace a stray Codex server;
  - turn the watchdog back on.

  A fix that would end running sessions asks for a second click and says what it ends. Closing
  the menu cancels a pending second click.
- **Top-bar dot.** Amber or red when the last check found a problem. At login it comes from the saved
  snapshot, without a fetch.
- **Shared Rex server dock** *(shown only when `rex.service` / `rex.socket` or a running `rex server run`
  is present)*. A single collapsible strip below the active provider tab showing Rex's live state,
  session/pane counts, per-provider AI tool badges, validated Tailscale `*.ts.net` address (with copy),
  and **Start / Restart / Stop** controls. Restart and Stop require a second click whenever active
  sessions or AI tools are running; closing the drawer or menu cancels an armed click.

## Layout

```
collector/                     Rust CLI `agent-usage`: gathers everything, prints JSON
extension/ai-tracker@danielmapar/
  extension.js                 loader: imports the UI build named in `ui-current`
  ui.js                        the widget (GJS, St/Clutter, cairo drawing)
  stylesheet.css, icons/
remote-workers/                optional systemd user units for phone access (see REMOTE-ACCESS.md)
verify/                        headless GNOME Shell tests and the demo recorder, made-up data only
install.sh                     build + install (+ hot reload once the loader is live)
```

`install.sh` gives every UI build its own versioned directory (`builds/<timestamp>/ui.js` plus nested `lib/*.js`,
named in `ui-current`). GNOME caches ES modules by URL for the whole session, so this lets a running shell load a
new build with a disable/enable instead of a logout. Only a change to `extension.js` itself needs a re-login.

## Streaming

Saved snapshot data is preloaded asynchronously on startup so it is immediately available from memory
when you open the popover, then the widget runs `agent-usage --stream`. Each line the collector prints
is a complete JSON snapshot:

1. The first live frame arrives once local checks complete or the collector's `40 ms` soft-wait window
   elapses (enforced regression budgets: `<= 50 ms` p95 warm / `<= 100 ms` p95 cold across 100-run
   benchmarks; typical quiet-host Frame 1 p95 `~6–8 ms`). Visible-paint tab switches enforce a `< 40 ms`
   p95 budget at both 1× and 2× HiDPI (typical quiet-host `~17 ms` median / `~19–22 ms` p95). The first
   frame lists slower remote parts still loading under `"pending"`, filled in with their last saved values.
2. Then one line arrives as each part lands: Claude limits after about 0.25 s, Codex after about 0.4 s.
3. The last line has `"pending": []`.

The widget draws each line. Parts still loading are dimmed and marked "updating…", so a slow server
delays only its own part. A redraw rebuilds only the sections whose data changed. Without `--stream`,
the collector prints one JSON object once everything is in.

<img src="streaming.png" width="300" alt="First frame: saved limits dimmed while they update">

## When it fetches

The collector runs only at these moments:

- when you open the menu (a click, or opening the **AI Tracker** app);
- when you click **Refresh**;
- once, 2.5 s after a fix button's command finishes.

The only timers are UI timers:

- a countdown-text tick while the menu is open;
- a watchdog that ends a collector run that hangs;
- short timers for button feedback.

## Quit and open

The widget is a GNOME Shell extension, and GNOME runs at most one copy of an extension.

- **Quit** (the power button next to Refresh) turns the extension off, as the Extensions app would.
  GNOME remembers that, so it stays off after the next login. A notification says how to open it
  again.
- **Open** is the **AI Tracker** app in Activities (`~/.local/bin/ai-tracker`). It turns the
  extension back on if it was quit, then opens the menu. If the widget is already running, it only
  opens the menu, so it never starts a second copy. Opening counts as a click: it fetches once.
  Launched from Activities, the menu opens as soon as the overview has closed.
- Right-click **AI Tracker** in Activities for **Quit**, or run `ai-tracker --quit`.
- The app talks to GNOME Shell's own extensions interface over D-Bus. To open the menu it calls
  `io.github.danielmapar.AiTracker.Open` at `/io/github/danielmapar/AiTracker`, on GNOME Shell's
  connection. That method only opens the menu, and does nothing if it is already open.
- A new widget removes any copy an earlier build left in the top bar, such as the old
  "Agent Usage" extension's, unless another running extension owns it.
- `./install.sh` turns a quit widget back on.

## Data sources

| What | Where it comes from |
| --- | --- |
| Claude account, plan | `~/.claude.json`, `~/.claude/.credentials.json` (plan, rate-limit tier, scopes, expiry) |
| Claude limits (opt-in) | `GET https://api.anthropic.com/api/oauth/usage` with the Claude Code login: undocumented and rate-limited to a few calls a minute, so the last good values are shown when it refuses |
| Claude tokens today | transcripts under `~/.claude/projects`, scanned incrementally |
| Claude remote server | `claude-remote-control.service` and its journal |
| Claude terminal sessions | `~/.claude/sessions/*.json` |
| Codex account, limits, tokens, relay | the Codex background service's control socket, `~/.codex/app-server-control/app-server-control.sock` (JSON-RPC `account/read`, `account/rateLimits/read`, `account/usage/read`, `remoteControl/status/read`) |
| Codex watchdog | `codex-remote-control.service` / `.timer`, its journal, and its note of which other Codex app holds the phone link (`$XDG_RUNTIME_DIR/codex-remote-control-watchdog.held`) |
| SSH (for the Codex desktop app) | `sshd.service` |
| Gemini account, plan, limits, credits | Antigravity login in the session keyring (`secret-tool lookup service gemini username antigravity-unified` when `~/.gemini/antigravity-unified-session` is present, otherwise `username antigravity` with `antigravity-unified` fallback; or `~/.gemini/antigravity-cli/settings.json` API-key mode) + Code Assist `loadCodeAssist` and `retrieveUserQuotaSummary` (with `X-Aicode-Account-Track` for unified OAuth logins and `retrieveUserQuota` fallback — same endpoints `agy`'s `/usage` calls for both 5-hour and weekly Gemini and Claude & GPT windows; can be turned off with `"gemini_live_limits": false` in `~/.config/ai-tracker/config.json`) |
| Gemini tokens today | transcripts under `~/.gemini/antigravity-cli/brain/**/.system_generated/logs/transcript.jsonl`, scanned incrementally |
| Gemini remote daemon & sessions | `antigravity-cli-daemon.service` and its journal (`agy remote-control`), plus running interactive `agy` terminal sessions in `/proc` |
| Rex terminal server *(optional)* | `rex.service` and `rex.socket` (batched in the same `systemctl --user show`), its delegated cgroup `terminal-*` subdirs, running AI CLIs inside Rex panes from the `/proc` scan, and (strictly over a non-activating Rex-owned socket: `--extra-listen unix://…`, or `server.sock` only when `rex.socket` is confirmed absent or masked-and-inactive) an asynchronous read-only `server.status` WebSocket call (`rex.control.v1`) bounded by a single 50 ms monotonic deadline |

## Privacy and safety

- **Read-only.** The collector itself never refreshes or rewrites a login token and never starts, stops
  or changes a service. Its external reads are:
  - for unusual Claude login setups it asks `claude auth status`;
  - for Gemini (Antigravity) it reads the session keyring via `secret-tool lookup`;
  - when the Codex background service is not running, it asks a private, short-lived
    `codex app-server` and stops it right after;
  - for Rex, it **never** connects to any systemd socket-activation listener (`rex/server.sock` or
    any `rex.socket` `Listen=` path) whenever `rex.socket` is installed and usable, eliminating any
    activation race. Live RPC (`session_count`, Tailscale HTTPS address) streams asynchronously as
    `rex.live` (so Frame 1 never blocks) using only a separate Rex-owned
    `--extra-listen unix://%t/rex/status.sock` listener, or `server.sock` only when `rex.socket` is
    confirmed absent or masked-and-inactive. Otherwise passive unit state, cgroup pane count, and
    AI-tool badges are shown with zero socket connects. Any transient Tailscale `login_url` is
    redacted in place before writing `last-snapshot.json`.
- **Claude & Gemini tokens.** With live Claude limits off (the default), the collector never keeps the
  Claude token: it only checks that a login exists. With live limits on (opt-in for Claude; on by
  default for Gemini unless `"gemini_live_limits": false`), each access token goes only in the
  `Authorization` header over TLS (`api.anthropic.com` for Claude; `daily-cloudcode-pa.googleapis.com`
  for Gemini), refresh tokens are dropped immediately after parsing, and no token is ever written
  anywhere. The process is not dumpable either, so it leaves no core dumps and other processes can't
  read its memory.
- **Network.** Those TLS quota requests are the only network calls (`--offline` skips them). Everything
  Codex-related goes through your local Codex service.
- **Files written.** Only in `~/.cache/agent-usage/`, with the folder at mode 0700 and the files at
  0600:
  - `last-snapshot.json`: the last output, including your account emails and session titles;
  - `claude-tokens-v1.bin`, `gemini-tokens-v1.bin` (plus optional digest-bound overflow shards `*.s0`,
    `*.s1`, … if daily deduplication entries exceed the 3 MiB per-file budget): transcript token counts;
  - `claude-usage-last.json`, `codex-usage-last.json`, `codex-tokens-last.json`, `gemini-usage-last.json`:
    the last good limits and token totals, shown with their time when a live call fails (for example a
    slow backend response or a stopped service);
  - `claude-drops-v3.json`, `codex-events-v2.json`, `gemini-drops-v2.json`: journal cursors and today's
    events.
- **Commands.** The widget runs only fixed commands: the collector, `systemctl --user …`,
  `systemd-run --user --scope …` (`codex app-server daemon restart` / `agy remote-control start`), and
  a terminal for login. No value from the data ever reaches a command line, and it opens only
  `https://claude.ai/…`, `https://antigravity.google.com/…`, and `https://login.tailscale.com/…` links.

## Testing

`sh verify/test-all.sh` runs every suite, then prints a summary. All of them are sandboxed, with
made-up data. Nothing signs in or out, opens a browser, changes a service or calls a network API.

| Suite | What it runs | What it checks |
| --- | --- | --- |
| collector unit tests | `cargo test` | plan names, limit windows, the relay-holder note |
| collector end-to-end | `verify/e2e/collector_e2e.py`: the real binary in a throwaway HOME with fake `systemctl` / `journalctl`, a fake Codex service on the real socket path, and stand-in processes | every field it reports, streaming order, incremental journal reads, saved-value fallbacks, the private Codex fallback, and that it is read-only, never leaks the login token and keeps its cache private |
| Codex watchdog | `verify/watchdog-test.sh`: fake Codex, fake Codex databases, a stand-in service | misses and the restart, recovery, and a relay held by another Codex app |
| app | `verify/app-test.sh`: `app/ai-tracker` against a fake `gdbus` (GNOME Shell's extensions interface) and a fake `notify-send` | open when running, quit, open after quit, never a second copy, every failure message, the desktop entry |
| widget end-to-end | `verify/e2e.sh`: `verify/e2e/widget-e2e.js` in a real headless GNOME Shell | below |
| widget visual walk-through | `verify/run.sh` | a screenshot of every state, in `verify/out/` |

The widget end-to-end suite clicks real buttons and checks what is on screen and which commands
run. Fake terminals, `systemctl` and `systemd-run` only record what they were asked to run. It
covers:

- **Fetching:** only on open and Refresh; nothing while closed.
- **Streaming and errors:** dead, garbage, hung or missing collector.
- **Tabs and account:** including Log in… and Switch…. The switch script also runs against a fake
  `claude`, to check it signs out, then in, and stops if sign-out fails.
- **Data:** every limit, token and remote-access state, every fix button with its two-step confirm,
  and the summary and panel dot.
- **The real collector's output:** the end-to-end run's stream.
- **Speed:** redraw and tab-switch times.
- **Quit and the app:** Quit turns the extension off after the click and says how to come back;
  opening over D-Bus (and with the real `ai-tracker` script) opens the menu with one fetch, waits
  for the overview, and never makes a second copy.
- **Lifecycle:** reloading in place, destroying mid-run (the app link goes too), no saved snapshot,
  and leftover copies removed while other extensions' buttons stay.

`AU_ALLOW_PARTIAL=1 AU_E2E_ONLY='Account|Limits' sh verify/e2e.sh` runs a diagnostic subset (or
`AU_ALLOW_PARTIAL=1 sh verify/e2e.sh` without extra collector scenarios). It writes one screenshot
per test and `e2e-results.json` to `verify/out-e2e/`.

`verify/demo.sh` records `docs/demo.gif` in the same sandbox, driving the widget with a virtual mouse.

Collector flags and variables:

- `--pretty`: indented output;
- `--offline`: skip the live calls;
- `AGENT_USAGE_TRACE=1`: per-source timings on stderr, never values;
- `AGENT_USAGE_CACHE_DIR`: use another cache folder.
