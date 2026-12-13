// Pure shared Rex terminal server view model and click-time confirmation policy.
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import {num, plural, safeTailscaleLoginUrl, safeTailscaleUrl, sanitizeLabel, titleCase} from './format.js';
import {REX_SOCKET, REX_UNIT} from './constants.js';

export const REX_STALE_US = 30 * 1e6; // monotonic age after which Rex occupancy counts as stale
export const REX_RECHECK_MS = 500; // rex.service is Type=notify: systemctl returns after the state changed

export const REX_RESULT_TEXT = {
    'exit-code': 'Exited with an error',
    signal: 'Crashed',
    'core-dump': 'Crashed',
    'oom-kill': 'Out of memory',
    'start-limit-hit': 'Restarted too often',
    timeout: 'Timed out',
};

export function rexModel(raw) {
    if (!raw || typeof raw !== 'object' || !raw.installed)
        return null;
    const state = sanitizeLabel(raw.state ?? 'stopped', 32) || 'stopped';
    const observation = typeof raw.observation === 'string' ? raw.observation : null;
    const verified = observation === 'verified';
    const sessions = Number.isFinite(num(raw.sessions)) ? num(raw.sessions) : null;
    const terminals = Number.isFinite(num(raw.terminals)) ? num(raw.terminals) : null;
    const since = Number.isFinite(num(raw.since)) ? num(raw.since) : null;
    const socketUsable = Boolean(raw.socket_usable);
    const socketActive = Boolean(raw.socket_active);
    const enabled = `${raw.enabled ?? 'none'}`;
    const persists = raw.persists !== undefined ? Boolean(raw.persists) : enabled !== 'none';
    const updatePending = Boolean(raw.update_pending);
    const restarts = num(raw.restarts) || 0;
    const result = raw.result ? `${raw.result}` : null;
    const bt = raw.by_tool && typeof raw.by_tool === 'object' ? raw.by_tool : {};
    const byTool = {
        claude: Math.max(0, num(bt.claude) || 0),
        codex: Math.max(0, num(bt.codex) || 0),
        gemini: Math.max(0, num(bt.gemini) || 0),
    };
    const ts = raw.tailscale && typeof raw.tailscale === 'object' ? raw.tailscale : {};
    const tsConfigured = Boolean(ts.configured);
    const tsState = `${ts.state ?? 'off'}`;
    const httpsUrl = tsState === 'ready' ? safeTailscaleUrl(ts.https_url) : null;
    const loginUrl = tsState === 'needs_login' ? safeTailscaleLoginUrl(ts.login_url) : null;
    const httpsHost = httpsUrl ? httpsUrl.replace(/^https:\/\//, '') : null;

    let level = 'idle';
    let panelLevel = 'ok';
    if (state === 'failed') {
        level = 'bad';
        panelLevel = 'bad';
    } else if (state === 'restarting') {
        level = 'warn';
        panelLevel = 'warn';
    } else if (state === 'starting' || state === 'stopping') {
        level = 'warn';
    } else if (state === 'running' || state === 'adhoc') {
        if (tsState === 'needs_login' || tsState === 'needs_approval') {
            level = 'warn';
            panelLevel = 'warn';
        } else {
            level = 'ok';
        }
    }

    const sesPhrase = sessions !== null
        ? (sessions === 0 ? 'No sessions' : `${sessions} ${plural(sessions, 'session')}`)
        : (terminals !== null && terminals > 0 ? `${terminals} ${plural(terminals, 'pane')}` : null);
    let summary;
    if (state === 'running') {
        if (tsState === 'needs_login')
            summary = [sesPhrase, 'Sign-in needed'].filter(Boolean).join(' · ');
        else if (tsState === 'needs_approval')
            summary = [sesPhrase, 'Approval needed'].filter(Boolean).join(' · ');
        else if (tsState === 'ready')
            summary = [sesPhrase ?? 'Running', 'Tailscale'].join(' · ');
        else if (tsState === 'pending')
            summary = [sesPhrase ?? 'Running', 'Tailscale starting'].join(' · ');
        else if (tsState === 'off')
            summary = sesPhrase ? `${sesPhrase} · local` : 'Running · local';
        else
            summary = sesPhrase ?? 'Running';
    } else if (state === 'adhoc') {
        summary = [sesPhrase ?? 'Running', 'manual'].join(' · ');
    } else if (state === 'standby') {
        summary = 'Standby · starts on use';
    } else if (state === 'stopped') {
        summary = 'Stopped';
    } else if (state === 'starting') {
        summary = 'Starting…';
    } else if (state === 'stopping') {
        summary = 'Stopping…';
    } else if (state === 'restarting') {
        summary = restarts > 0 ? `Restarting · ${restarts}×` : 'Restarting…';
    } else if (state === 'failed') {
        summary = 'Service failed';
    } else {
        summary = titleCase(state);
    }

    const toolEntries = [
        {key: 'claude', name: 'Claude', count: byTool.claude},
        {key: 'codex', name: 'Codex', count: byTool.codex},
        {key: 'gemini', name: 'Gemini', count: byTool.gemini},
    ].filter(x => x.count > 0);
    const toolTotal = toolEntries.reduce((a, b) => a + b.count, 0);

    const startArgv = enabled === 'socket' && socketUsable
        ? ['systemctl', '--user', 'start', REX_SOCKET, REX_UNIT]
        : ['systemctl', '--user', 'start', REX_UNIT];
    const stopArgv = socketActive
        ? ['systemctl', '--user', 'stop', REX_SOCKET, REX_UNIT]
        : ['systemctl', '--user', 'stop', REX_UNIT];

    const actions = [];
    if (state === 'running') {
        actions.push({
            id: 'rex-restart',
            label: updatePending ? 'Restart to update' : 'Restart',
            busy: 'Restarting Rex…',
            icon: 'view-refresh-symbolic',
            argv: ['systemctl', '--user', 'restart', REX_UNIT],
            destructive: true,
            confirmVerb: 'restart',
            done: 'Rex restarted',
            recheckMs: REX_RECHECK_MS,
        });
        actions.push({
            id: 'rex-stop',
            label: 'Stop',
            busy: 'Stopping Rex…',
            icon: 'media-playback-stop-symbolic',
            tone: 'danger',
            argv: stopArgv,
            destructive: true,
            confirmVerb: 'stop',
            done: 'Rex stopped',
            recheckMs: REX_RECHECK_MS,
        });
    } else if (state === 'standby') {
        actions.push({
            id: 'rex-start',
            label: 'Start now',
            busy: 'Starting Rex…',
            icon: 'media-playback-start-symbolic',
            tone: 'primary',
            argv: ['systemctl', '--user', 'start', REX_UNIT],
            done: 'Rex started',
            recheckMs: REX_RECHECK_MS,
        });
        actions.push({
            id: 'rex-stop',
            label: 'Stop',
            busy: 'Stopping Rex…',
            icon: 'media-playback-stop-symbolic',
            argv: stopArgv,
            destructive: true,
            confirmVerb: 'stop',
            done: 'Rex stopped',
            recheckMs: REX_RECHECK_MS,
        });
    } else if (state === 'stopped') {
        actions.push({
            id: 'rex-start',
            label: 'Start',
            busy: 'Starting Rex…',
            icon: 'media-playback-start-symbolic',
            tone: 'primary',
            argv: startArgv,
            done: 'Rex started',
            recheckMs: REX_RECHECK_MS,
        });
    } else if (state === 'failed') {
        const resetArgv = socketUsable
            ? ['systemctl', '--user', 'reset-failed', REX_UNIT, REX_SOCKET]
            : ['systemctl', '--user', 'reset-failed', REX_UNIT];
        actions.push({
            id: 'rex-start',
            label: 'Start',
            busy: 'Starting Rex…',
            icon: 'media-playback-start-symbolic',
            tone: 'primary',
            steps: [resetArgv, startArgv],
            done: 'Rex started',
            recheckMs: REX_RECHECK_MS,
        });
    } else if (state === 'starting' || state === 'restarting') {
        actions.push({
            id: 'rex-stop',
            label: 'Stop',
            busy: 'Stopping Rex…',
            icon: 'media-playback-stop-symbolic',
            tone: 'danger',
            argv: stopArgv,
            destructive: true,
            confirmVerb: 'stop',
            done: 'Rex stopped',
            recheckMs: REX_RECHECK_MS,
        });
    }

    const reasonText = result && result !== 'success'
        ? (REX_RESULT_TEXT[result] ?? 'Service stopped unexpectedly')
        : null;
    let note = null;
    let statusHint = null;
    if (state === 'running' && tsConfigured && tsState === 'unprobed') {
        note = 'Tailscale on · add Rex’s status socket for live address & sign-in:';
        statusHint = '--extra-listen unix://%t/rex/status.sock';
    } else if (state === 'running' && tsConfigured && (tsState === 'unavailable' || tsState === 'unknown')) {
        note = 'Tailscale status unavailable';
    } else if (state === 'standby') {
        note = tsConfigured ? 'Socket listening · phone access starts with server' : 'Socket listening · starts on next local use';
    } else if (state === 'stopped') {
        note = persists ? 'Returns at next login · phone access offline' : 'Stopped · phone access offline';
    } else if (state === 'failed') {
        note = [reasonText, restarts ? `${restarts} ${plural(restarts, 'restart')}` : null].filter(Boolean).join(' · ') || 'Service stopped unexpectedly';
    } else if (state === 'restarting') {
        note = [reasonText, restarts ? `${restarts} ${plural(restarts, 'restart')}` : null].filter(Boolean).join(' · ') || 'Restarting after error';
    } else if (state === 'adhoc') {
        note = 'Started outside systemd · exits when empty';
    }

    const accessibleName = `Rex server: ${summary}`;
    return {
        state, observation, verified, level, panelLevel, summary, accessibleName, since, sessions, terminals,
        byTool, toolEntries, toolTotal, updatePending, tsConfigured, tsState, httpsUrl, httpsHost, loginUrl,
        note, statusHint, actions,
    };
}

// Single click-time confirmation policy for every destructive Rex control.
export function rexConfirmFor(m, a, stale) {
    if (!m || !a.destructive)
        return null;
    const confirmLabel = a.confirmVerb === 'restart' ? 'Confirm restart' : 'Confirm stop';
    if (stale)
        return {label: confirmLabel, note: 'Status may be outdated. Saved layouts stay; running programs stop.'};
    if (!m.verified)
        return {label: confirmLabel, note: 'Status is unverified. Saved layouts stay; running programs stop.'};
    if (m.state === 'standby')
        return null;
    if (m.state === 'running' && m.sessions === 0 && m.terminals === 0 && m.toolTotal === 0)
        return null;
    if (m.toolTotal > 0) {
        const tools = m.toolEntries.map(t => `${t.count} ${t.name}`).join(' + ');
        const scope = m.terminals !== null && m.terminals > m.toolTotal
            ? `${m.terminals} ${plural(m.terminals, 'pane')} (${tools})`
            : tools;
        return {label: confirmLabel, note: `Ends ${scope}. Saved layouts stay; running programs stop.`};
    }
    if (m.sessions !== null && m.sessions > 0)
        return {label: confirmLabel, note: `Ends ${m.sessions} ${plural(m.sessions, 'session')}. Saved layouts stay; running programs stop.`};
    if (m.terminals !== null && m.terminals > 0)
        return {label: confirmLabel, note: `Ends ${m.terminals} ${plural(m.terminals, 'pane')}. Saved layouts stay; running programs stop.`};
    return {label: confirmLabel, note: 'Active sessions may be running. Saved layouts stay; running programs stop.'};
}
