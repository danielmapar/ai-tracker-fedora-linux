# AI Tracker for Fedora Linux

See account usage across devices for Claude Code, Codex and Gemini (Antigravity CLI) in the GNOME top bar. **Rex is the only integration for remote tabs and sessions.** Its dock stays in place as you switch between accounts and tools.

<p align="center">
  <img src="docs/demo.gif" width="408" alt="AI Tracker loading usage, switching to Codex and expanding the shared Rex dock">
</p>

- Each limit ring shows usage, reset time and pace. When a window is filling quickly, the tracker estimates when it will run out.
- Claude and Gemini show the quota windows reported for the signed-in account. These reports omit daily token totals. A weekly percentage cannot tell you how many tokens you used today.
- Codex shows whole-account tokens for today, the last seven days and the account's lifetime. **No report** means Codex hasn't supplied today's figure. A partial week shows how many days Codex reported.
- Open the menu for a fresh reading or click **Refresh**. Saved readings appear while new results stream in. There is no periodic polling.
- With live limits on, an expired Claude login renews through Claude Code when you refresh. You don't need to open a session. The command makes no model request and uses none of your plan.
- Gemini renews an expired Google session through `agy usage --json` when you refresh. Keep AGY installed and signed in. A revoked Google login may still require you to sign in again.
- Expand **Rex** for uptime, panes per tool, available session and Tailscale details, and server controls. AI Tracker stays usable without Rex.

This independent project is unaffiliated with Anthropic, OpenAI or Google. Live Claude limits are optional and off by default.

## Install

Use GNOME Shell 50 or 51 on Wayland, Rust with Cargo, and Python 3. Sign in with the tools you use. The collector checks `~/.local/bin` first, then the shell's command search path. Gemini OAuth requires `secret-tool` and an unlocked session keyring.

```sh
git clone https://github.com/danielmapar/ai-tracker-fedora-linux.git
cd ai-tracker-fedora-linux
./install.sh
```

Log out and back in once after the first installation. Run `./install.sh` again to update the collector, widget and app launcher. It enables the extension without installing any services.

Open **AI Tracker** from Activities or run `ai-tracker`. The power button, **Quit** in the app menu and `ai-tracker --quit` turn the widget off until you open it again.

## Rex

The dock appears when Rex is installed. Opening the menu leaves a standby server asleep. The collapsed row highlights the current tool's pane count. Expand it to see all active tools together. Stop and restart can end programs in every pane. The widget asks for confirmation when panes are active or their state is uncertain.

If Rex uses socket activation, live session counts and a copyable Tailscale address require a separate listener. To enable those details, append `--extra-listen unix://%t/rex/status.sock` to your existing Rex server command in the user unit. Keep your other flags. Reload the unit definition and let the change take effect the next time you start Rex. Passive status and tool counts work without this change.

## Usage settings

Merge the keys you want into `~/.config/ai-tracker/config.json`. The defaults are

```json
{
  "claude_live_limits": false,
  "gemini_live_limits": true
}
```

The Claude limit rings use an undocumented endpoint with your Claude Code login. Review [Anthropic's usage terms](https://code.claude.com/docs/en/legal-and-compliance) before opting in. The diagnostic CLI can still count local transcripts with live limits off.

## Development

See [How it works](docs/HOW-IT-WORKS.md) for data sources, privacy, latency budgets and verification.

```sh
agent-usage --stream --account-only  # Same readings as the widget. Output is private.
agent-usage --offline --stream       # Diagnostics including local transcript counts
sh verify/test-all.sh             # Sandboxed collector, launcher and GNOME tests
sh verify/demo.sh                 # Record the demo using synthetic accounts
```

[MIT license](LICENSE)
