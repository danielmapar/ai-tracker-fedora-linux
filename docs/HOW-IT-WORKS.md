# How AI Tracker works

The GNOME extension owns the menu. The Rust collector runs on demand, prints snapshots and exits. The app launcher asks the extension to open over D-Bus. Launching it again reuses the same menu.

<p>
  <img src="claude.png" width="300" alt="Claude account usage and reset times">
  <img src="codex.png" width="300" alt="Codex limits with daily, seven-day and lifetime tokens">
</p>

## Usage and accounts

| Tab | Account and quota sources | Token totals |
| --- | --- | --- |
| Claude | Local Claude Code account metadata, with [CLI](https://code.claude.com/docs/en/cli-reference) fallback via `claude auth status --json`. A CLI plan tier takes precedence. A local tier can fill a missing value only for the same account and subscription. Live limits require explicit opt-in. | The quota response omits daily totals. [Claude Code analytics](https://support.claude.com/en/articles/12157520-claude-code-usage-analytics) is unavailable on individual plans. |
| Codex | A short-lived [app-server](https://learn.chatgpt.com/docs/app-server) subprocess using private standard input and output. It requests `account/read` and `account/rateLimits/read`. | `account/usage/read` supplies daily buckets and a lifetime total. |
| Gemini | Antigravity CLI login from the session keyring or API-key mode. Google Code Assist supplies plan, credits and quota windows through `loadCodeAssist`, `retrieveUserQuotaSummary` and a `retrieveUserQuota` fallback. Compare quota windows with [agy usage --json](https://antigravity.google/docs/cli/commands/usage/). | AGY reports quota by model group and time window. It omits daily token totals. |

The Codex client checks the account first, sends the two independent requests together and checks the account again after each response. It discards a result if the account changed or cannot be verified. The collector fingerprints the current user and workspace together and rejects quota responses for another workspace. It skips ChatGPT subscription requests for API key, Amazon Bedrock and Google Cloud logins. The child process exits after collection.

Codex uses the named Codex pool when available. A finite individual spending cap has its own gauge. The provider can block included usage even when a window shows low utilization. **Available resets** appears when the provider reports earned resets. The count is separate from the credit balance. AI Tracker never spends a reset.

Codex totals use the provider's dated records for the last seven local calendar dates, including today. A missing report shows **No report** and an explicit zero shows **0**. The average appears only for a complete week. The tracker keeps lifetime totals when daily records are missing and never fills gaps with this computer's logs.

The widget displays usage for the signed-in account across devices. For example, a 2% weekly reading still appears when this computer has no saved sessions. Quota percentages can cover multiple days and overlapping model limits. The tracker never adds these percentages or converts them to token counts.

For local diagnostics, running `agent-usage` without `--account-only` also counts saved Claude and Gemini transcripts on this machine since local midnight. Those counts can include other accounts and miss unsaved sessions. The widget skips both scans and ignores these counts in older snapshots.

Claude's account and organization determine which saved quotas can appear. A model such as Fable can reach its own limit while the overall weekly quota still has room. Each Gemini gauge shows the reset time of the bucket that supplied its percentage. An absent credit balance stays hidden.

### Claude session renewal

Claude access tokens are short-lived, and Claude Code renews them only while it runs. The login itself also has an end date, after which you must sign in again. When live limits are on and the token has expired or the server returns HTTP 401, the collector runs `claude -p /usage` once in the background. `/usage` is a local command that makes no model request. The run saves no session and skips your hooks, plugins, tools and MCP servers. Claude Code manages the refresh token and saves the new login. The collector discards the output, checks that the account and organization still match, and requests the limits again.

The collector waits up to eight seconds. It never kills the CLI, even if you close the menu, because interrupting a token rotation could lose the login. A separate 45-second limit stops a stuck run. Collectors share a lock. With caching enabled they also share a one-minute cooldown. A failed renewal keeps the last matching reading with its original time. Offline mode, disabled live limits, HTTP 403 and rate limits do not trigger renewal.

### Google session renewal

The collector uses a valid Google access token directly. If the token expires, is missing from a renewable session, or Google returns HTTP 401, it can run `agy usage --json` once in the background. It checks for AGY in `~/.local/bin`, `/usr/local/bin` and `/usr/bin`. AGY manages its own refresh token. The tracker never runs login or logout during collection.

The CLI has seven seconds to finish. Its output is discarded because the quota response does not identify the account. The collector checks the keyring again and requests fresh limits, plan and credits from Google only for the same identity and account type. With caching enabled, collectors share a lock and a one-minute cooldown keyed by an account fingerprint. A failed renewal keeps the last matching reading marked with its original time. Offline mode, disabled live limits, API keys, HTTP 403 and rate limits do not trigger renewal.

## Streaming and performance

The extension preloads the last snapshot asynchronously. Opening the menu or clicking **Refresh** runs `agent-usage --stream --account-only`. After an explicit action the extension can request a follow-up reading. Countdown updates do not fetch data.

1. Each line is a full JSON snapshot. The first frame waits at most 2 ms for pending local checks after initial setup. Process startup, file reads and scheduling also contribute to elapsed time.
2. The `pending` list identifies unfinished parts. Account-specific saved values require a matching identity. Unavailable account status is distinct from a verified sign-out.
3. Parts arrive independently. The UI redraws sections as their data changes. The last frame has an empty `pending` list. Without `--stream`, the collector emits just the final snapshot.

<img src="streaming.png" width="300" alt="Saved usage while current limits load">

Use `AGENT_USAGE_TRACE=1 agent-usage --offline --stream >/dev/null` to see local timings on stderr. Omit `--offline` to measure live provider latency separately. The offline mode skips live quota calls and the Codex subprocess.

## Rex sessions

<img src="rex.png" width="320" alt="Expanded Rex server controls with named pane counts for each tool">

The collector reads the two Rex user units and scans same-user processes in parallel. It counts distinct Rex terminal cgroups for each interactive tool. Multiple processes for a tool in the same pane count once. A pane is different from a session, which can contain several panes.

The first reading, `rex.passive`, uses local state. A separate `rex.live` reading can add a session count and Tailscale status. The collector avoids systemd activation listeners. With socket activation it uses only a separate Rex status socket. It may use the main server socket when the activation unit is known to be absent or masked and inactive.

Only a user action runs a fixed Rex service command. The widget checks freshness before disruptive actions and displays the affected programs when asking for confirmation. A transient Tailscale sign-in link is removed before the snapshot is saved.

## Privacy

The collector does not write login settings. It sends live Claude and Gemini quota requests to fixed HTTPS origins. The Claude access token is retained for requests only when live limits are enabled. Login and account-switch buttons open the appropriate provider CLI in a terminal.

Treat collector output and the cache as private. They can contain account addresses and usage data. The default cache is `$XDG_CACHE_HOME/agent-usage` or `~/.cache/agent-usage` with directory mode 0700 and file mode 0600. It holds the last snapshot, account-scoped last successful readings, and binary transcript indexes. Set `AGENT_USAGE_NO_CACHE=1` to disable the collector cache.

## Verification

Run `sh verify/test-all.sh` from the checkout. It builds the release collector, runs Rust and GJS checks, exercises fake CLI and API responses, checks the launcher and installer, and renders synthetic accounts in headless GNOME Shell. The widget also reads actual collector output from the isolated test home.

The collector benchmark runs 100 warm and 100 cold iterations. First-frame p95 budgets are 50 ms warm and 100 ms cold. The visible tab-switch budget is below 40 ms at p95 on both standard and 2× displays. These measure local responsiveness. Live completion time depends on provider APIs.

The visual walkthrough checks the exact screenshot set in `verify/out/`. Widget results and screenshots go to `verify/out-e2e/`. The optional demo recording needs Pillow and ffmpeg.

### Optional local checks

These checks use your current logins and local files. They are separate from the sandboxed suite. Build the release collector first.

- Run `python3 -I verify/bench-local.py` to measure 30 warm offline runs using a temporary cache. Add `--baseline /path/to/previous/agent-usage` to alternate with a trusted older build. The comparison checks transcript file counts and daily token totals without printing them. Pause active CLI work for a consistent comparison.
- Run `python3 -I verify/live-cli.py` with all three CLIs signed in. Pause active work so the readings stay comparable. This checks timestamps, account ownership, absence of device-local counts in every frame, Codex pools, spending caps, credits, earned resets and dated totals. It passes the snapshot through a private pipe to the widget's view models.
- When live limits are enabled the check compares Claude's [local usage command](https://code.claude.com/docs/en/commands) and Google's [CLI quotas](https://antigravity.google/docs/cli/commands/usage/) against the collector. It expects Claude Code's English time format. Changes in wording or locale can fail the check. The widget never parses that prose. AGY comparisons allow 0.1 percentage point for rounding and distinguish zero from tiny usage. The [credits command](https://antigravity.google/docs/cli/reference/) cannot identify the account. A missing account balance stays unknown. Both AGY commands run after collection so they cannot mask a failed renewal.

Claude's [status line](https://code.claude.com/docs/en/statusline) requires an active session with an API response and omits model-specific weekly limits. The optional Claude quota endpoint and Google's direct Cloud Code endpoints are internal interfaces that can change. The CLI comparisons help detect those changes.
