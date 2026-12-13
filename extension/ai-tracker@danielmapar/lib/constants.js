// Shared constants for provider tabs, systemd units, health ranks, and account switch scripts.
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import GLib from 'gi://GLib';

import {HOME} from './format.js';

export const CODEX_BIN = GLib.build_filenamev([HOME, '.local', 'bin', 'codex']);
export const CODEX_STOP_STRAY_BIN = GLib.build_filenamev([HOME, '.local', 'bin', 'codex-remote-stop-stray']);
export const AGY_BIN = GLib.build_filenamev([HOME, '.local', 'bin', 'agy']);

export const CLAUDE_UNIT = 'claude-remote-control.service';
export const CODEX_UNIT = 'codex-remote-control.service';
export const CODEX_TIMER = 'codex-remote-control.timer';
export const GEMINI_UNIT = 'antigravity-cli-daemon.service';
export const REX_UNIT = 'rex.service';
export const REX_SOCKET = 'rex.socket';

export const PROVIDER_STALE_US = 30 * 1e6; // monotonic age after which provider occupancy counts as stale
export const CLOCK_TICK_S = 30; // countdown text refresh while the menu is open (no fetching)
export const DIM = 218; // dimmed refresh opacity keeping every surface >= WCAG AA 4.5:1
export const REX_DIM = 218;
export const RECHECK_MS = 2500;

// Switching accounts signs out first: `login` alone re-approves whatever account the browser is
// signed in to. The scripts are fixed text; the tool's path is their only argument ("$0").
const switchScript = (logout, login, site) => [
    `"$0" ${logout} || { printf '\\nSign-out failed. Press Enter to close.'; read -r _; exit 1; }`,
    `printf '\\nSigned out. Opening the sign-in page: choose the account you want there.\\n'`,
    `printf 'If it goes straight to the old account, sign out of ${site} in your browser and run: %s ${login}\\n\\n' "$0"`,
    `"$0" ${login}`,
    `printf '\\nPress Enter to close.'; read -r _`,
].join('\n');

const geminiSwitchScript = [
    `secret-tool clear service gemini username antigravity || { printf '\\nSign-out failed. Press Enter to close.'; read -r _; exit 1; }`,
    `printf '\\nSigned out. Opening the sign-in page: choose the account you want there.\\n'`,
    `printf 'If it goes straight to the old account, sign out of accounts.google.com in your browser and run: %s\\n\\n' "$0"`,
    `"$0"`,
    `printf '\\nPress Enter to close.'; read -r _`,
].join('\n');

export const TABS = [
    {
        key: 'claude', name: 'Claude', iconFile: 'claude-symbolic.svg',
        fallbackIcons: ['starred-symbolic'], tool: 'claude', login: ['auth', 'login'],
        switchScript: switchScript('auth logout', 'auth login', 'claude.ai'),
        switchWarning: 'Signs out every Claude Code session on this computer, then opens sign-in.',
    },
    {
        key: 'codex', name: 'Codex', iconFile: 'codex-symbolic.svg',
        fallbackIcons: ['utilities-terminal-symbolic'], tool: 'codex', login: ['login'],
        switchScript: switchScript('logout', 'login', 'chatgpt.com'),
        switchWarning: 'Signs out Codex on this computer (phone access too), then opens sign-in.',
    },
    {
        key: 'gemini', name: 'Gemini', iconFile: 'gemini-symbolic.svg',
        fallbackIcons: ['weather-clear-night-symbolic', 'starred-symbolic'], tool: 'agy', login: [],
        switchScript: geminiSwitchScript,
        switchWarning: 'Signs out Gemini (Antigravity) on this computer, then opens sign-in.',
    },
];

export const TAB_BY_KEY = Object.fromEntries(TABS.map(t => [t.key, t]));

export const PANEL_ICON = {
    iconFile: 'agent-usage-symbolic.svg',
    fallbackIcons: ['org.gnome.SystemMonitor-symbolic', 'power-profile-performance-symbolic'],
};

export const REX_ICON = {
    iconFile: 'rex-symbolic.svg',
    fallbackIcons: ['view-dual-symbolic', 'utilities-terminal-symbolic'],
};

export const SECTIONS = ['banner', 'account', 'limits', 'tokens', 'remote'];

export const REMOTE_PARTS = {
    claude: ['claude.server', 'claude.sessions', 'claude.drops'],
    codex: ['codex.service', 'codex.relay', 'codex.watchdog', 'codex.ssh', 'codex.events'],
    gemini: ['gemini.daemon', 'gemini.sessions', 'gemini.drops'],
};

export const RANK = {ok: 0, idle: 0, warn: 1, bad: 2};
export const LEVELS = ['ok', 'warn', 'bad', 'idle'];
export const CHIP_TEXT = {ok: 'Healthy', warn: 'Attention', bad: 'Down', idle: 'Idle'};
export const worst = levels => levels.reduce((a, b) => (RANK[b] > RANK[a] ? b : a), 'ok');
export const pctLevel = pct => (pct >= 90 ? 'bad' : pct >= 70 ? 'warn' : 'ok');
