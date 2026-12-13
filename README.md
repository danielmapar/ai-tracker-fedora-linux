# ai-tracker-fedora-linux

A GNOME top-bar widget for Claude Code, Codex and Gemini (Google Antigravity CLI). It shows:

- plan limits;
- token usage;
- whether this computer's remote-access services, the ones that let you work from your phone, are
  healthy.

It fetches only when you open it, never in the background.

<p align="center">
  <img src="docs/demo.gif" width="408" alt="Demo: open the widget, saved numbers update live, switch to Codex, refresh into a problem, one click on Fix now, healthy again">
</p>

> Unofficial: not affiliated with Anthropic, OpenAI or Google. Live Claude limits are
> [off by default](#live-claude-limits-optional).

## Features

- **Plan limits**: a ring per limit window with a reset countdown and a pace marker. When you are using
  it up too fast, it also projects when it will run out ("full in ~19m").
- **Tokens**:
  - Claude & Gemini: today, on this computer;
  - Codex: today, the last 7 days and lifetime.
- **Remote access**: health of the Claude Remote Control server, the Codex background service and the
  Antigravity Remote Control daemon, with today's up-time and drops on a timeline.
- **Rex server dock** *(when installed)*: a compact shared strip beneath the provider card showing
  whether the local Rex terminal server is running, on standby, or stopped, active panes and
  per-provider AI tool badges, optional live session count and Tailscale HTTPS address, and
  **Start / Restart / Stop** controls (asking twice whenever active sessions or panes would be ended).
- **One-click fixes**: start or restart a service or daemon, or replace a stray Codex server. Anything
  that would end running sessions asks twice.
- **Fast**: saved snapshot data is preloaded asynchronously on startup so it is immediately available
  from memory when you open the popover, then fresh data streams in. Regression budgets enforce
  collector Frame 1 `<= 50 ms` p95 warm / `<= 100 ms` p95 cold (up to a `40 ms` local-check soft-wait
  window) and visible-paint tab switches `< 40 ms` p95 at both 1× and 2× HiDPI (typical quiet-host
  measurements: `~6–8 ms` Frame 1 p95, `~17 ms` median / `~19–22 ms` p95 tab switches); remote API
  parts arrive within about half a second.
- **Quit and open like an app**: the power button in the menu takes it off the top bar, and it stays
  off after you log in again. Open **AI Tracker** from Activities to bring it back. There is only
  ever one copy.

## Install

You need:

- GNOME Shell 50 or 51 on Wayland (tested on Fedora 44 and 45);
- Rust;
- Claude Code (`claude`), Codex (`codex`) and/or Antigravity (`agy`) in `~/.local/bin`, logged in.

```sh
git clone https://github.com/danielmapar/ai-tracker-fedora-linux.git
cd ai-tracker-fedora-linux
./install.sh
```

Log out and back in once. After that, `./install.sh` updates the collector, widget, app launcher, and the dedicated `codex-remote-stop-stray` helper in place (background systemd worker units are only installed with `--workers`).

To quit it, click the power button next to **Refresh**, or right-click **AI Tracker** in Activities
and choose **Quit**. To open it again, open **AI Tracker** from Activities. From a terminal:
`ai-tracker` opens it, and `ai-tracker --quit` quits it.

### Live Claude limits (optional)

Claude's limit rings come from an undocumented endpoint that needs your Claude Code login token.
Anthropic's [terms](https://code.claude.com/docs/en/legal-and-compliance) reserve subscription logins
for "ordinary use of Claude Code and other native Anthropic applications". So the widget leaves this off,
and the Claude tab shows everything else. To turn it on at your own risk:

```sh
mkdir -p ~/.config/ai-tracker
echo '{"claude_live_limits": true}' > ~/.config/ai-tracker/config.json
```

## Remote access from your phone

[docs/REMOTE-ACCESS.md](docs/REMOTE-ACCESS.md) explains how to run Claude Code, Codex and Gemini
(Antigravity CLI) on Linux so you can start and continue sessions from your phone or the web. It also
covers keeping them up through crashes and reboots. `./install.sh --workers` installs the Claude and
Codex systemd units it describes, without switching them on (`agy remote-control start` registers
Antigravity's own unit).

### Live Rex status (optional)

When Rex runs under `rex.socket`, the collector stays strictly passive (never touching the activation
socket) and shows unit state, uptime, pane count, and per-provider AI tool badges. To also show live
session count, Tailscale HTTPS address (with one-click copy), and Tailscale sign-in prompts with zero
socket-activation risk, append `--extra-listen unix://%t/rex/status.sock` to your existing `ExecStart`
line via `systemctl --user edit rex.service` (keeping any flags you already pass, such as `--tailscale`):

```ini
[Service]
ExecStart=
ExecStart=%h/.local/bin/rex server run --log-format text --extra-listen unix://%t/rex/status.sock
```

Include any flags you already pass (for example `--tailscale`), then reload and restart Rex (`systemctl --user daemon-reload && systemctl --user restart rex.service`) for the change to take effect on the next start.

> While they run, anyone signed in to your Claude, ChatGPT or Google account can start work on this
> computer.

## How it works

A small Rust program (`collector/`) gathers everything and prints JSON. The GNOME extension
(`extension/`) runs it when you open the menu and draws each result as it arrives.
[docs/HOW-IT-WORKS.md](docs/HOW-IT-WORKS.md) covers:

- the data sources;
- what is read and written;
- the streaming format;
- privacy.

## Development

```sh
agent-usage --pretty    # one snapshot (contains your account emails: don't share it)
sh verify/test-all.sh   # every test: collector, watchdog, app and widget end-to-end, all sandboxed
sh verify/e2e.sh        # just the widget end-to-end suite (headless GNOME Shell, made-up data)
sh verify/demo.sh       # re-record docs/demo.gif (needs ffmpeg and Pillow)
```

## License

[MIT](LICENSE)
