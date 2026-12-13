// Pure worker view models (Claude, Codex, Gemini), timelines, and click-time Claude confirmation policy.
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import {
    AGY_BIN, CLAUDE_UNIT, CODEX_BIN, CODEX_STOP_STRAY_BIN, CODEX_TIMER, GEMINI_UNIT,
} from './constants.js';
import {
    clip, fmtClock, num, plural, redactText, safeAntigravityLink, safeClaudeLink, sanitizeLabel,
} from './format.js';
import {codexHistory, serverHistory} from './historyModel.js';

export {codexHistory, serverHistory};

// R15-09 & R16-06: Anchored parser for Claude capacity ("0/32") requiring string & 0 <= used <= max <= 64.
export function parseCapacity(capacity) {
    if (typeof capacity !== 'string')
        return null;
    const m = /^(\d+)\/(\d+)$/.exec(capacity.trim());
    if (!m)
        return null;
    const used = Number(m[1]);
    const max = Number(m[2]);
    return Number.isSafeInteger(used) && Number.isSafeInteger(max) &&
        used >= 0 && used <= max && max >= 1 && max <= 64 ? {used, max} : null;
}

// Click-time confirmation policy for Claude restarts: 1-click ONLY with fresh status, capacity_verified === true,
// occupancy_observation === 'verified' (R5-04), valid empty sessions array, and parsed used === 0.
export function claudeRestartConfirmFor(srv, stale) {
    if (!srv || typeof srv !== 'object')
        return 'Ends its sessions · click again';
    if (stale)
        return 'Status may be outdated · click again';
    const hasSessions = Array.isArray(srv.sessions);
    const listed = hasSessions ? srv.sessions.length : 0;
    const occVerified = srv.occupancy_observation === 'verified';
    if (srv.capacity_verified !== true || !occVerified || !hasSessions) {
        return listed > 0
            ? `Ends ${listed} ${plural(listed, 'session')} · click again`
            : 'Capacity unverified · click again';
    }
    const cap = parseCapacity(srv.capacity);
    if (!cap)
        return listed > 0 ? `Ends ${listed} ${plural(listed, 'session')} · click again` : 'Ends its sessions · click again';
    const n = Math.max(cap.used, listed);
    if (n > 0)
        return `Ends ${n} ${plural(n, 'session')} · click again`;
    return null;
}

const REPAIRABLE_DAEMON_STATES = new Set(['Reconnecting', 'Disconnected', 'Error', 'Failed', 'Degraded', 'Stopped']);
const REPAIRABLE_RELAY_STATES = new Set(['errored', 'disconnected', 'failed', 'stopped', 'degraded']);
const CONCLUSIVELY_DOWN_RELAY_STATES = new Set([
    'service not running', 'disconnected', 'stopped', 'inactive', 'offline', 'errored',
]);
const TRANSITIONAL_RELAY_STATES = new Set(['connecting', 'reconnecting']);
const TRANSITIONAL_STATES = {
    activating: {chip: 'Starting…', detail: 'Service is starting…'},
    deactivating: {chip: 'Stopping…', detail: 'Service is stopping…'},
    reloading: {chip: 'Reloading…', detail: 'Service is reloading…'},
};

function isVerifiedObs(obs) {
    return obs === 'verified';
}

function isPending(obj, part, pending) {
    return obj?.observation === 'pending' || obj?.connectivity_observation === 'pending' ||
        Boolean(part && pending.has(part));
}

function transitionalState(obj) {
    const raw = `${obj?.service_state ?? obj?.timer_state ?? obj?.unit_state ?? ''}`.trim().toLowerCase();
    return TRANSITIONAL_STATES[raw] ?? null;
}

// Require BOTH an affirmative boolean AND verified observation before classifying a service
// as stopped (offering Start/Turn on) or healthy (R4-04, R5-03). For services with a separate
// connectivity check (Claude/Codex/Gemini daemons), an active service with unverified connectivity
// passes to isConnectivityUncertain() so it renders "Status unknown · <instance>" (never healthy).
function isServiceUnavailable(obj, boolField, requireVerifiedOnTrue = false) {
    if (!obj || typeof obj[boolField] !== 'boolean')
        return true;
    const svcState = `${obj.service_state ?? obj.timer_state ?? ''}`.trim().toLowerCase();
    if (obj.state === 'unreadable' || svcState === 'unavailable' || svcState === 'unknown' || svcState === 'unreadable')
        return true;
    const obs = obj.service_observation ?? obj.observation;
    if (obs === 'unavailable' || obs === 'unknown')
        return true;
    if (obj[boolField] === false || requireVerifiedOnTrue)
        return !isVerifiedObs(obs);
    return false;
}

function isConnectivityUncertain(obj) {
    const connObs = obj?.connectivity_observation ?? obj?.observation;
    return !isVerifiedObs(connObs);
}

// R7-04: Unavailable/unverified session scans render Unknown + warning (never false None / healthy).
function isSessionsUnavailable(ses) {
    if (!ses || typeof ses !== 'object')
        return true;
    if (ses.observation !== undefined && ses.observation !== null && !isVerifiedObs(ses.observation))
        return true;
    return !Number.isFinite(num(ses.total));
}

export function claudeWorkers(w, pending = new Set()) {
    const rows = [];
    const srv = w.server && typeof w.server === 'object' ? w.server : {};
    const state = srv.state ? sanitizeLabel(srv.state, 48) : null;
    const cap = parseCapacity(srv.capacity);
    // R12-05, R14-04 & R15-09: Require valid parsed capacity (0 <= used <= max <= 64) ALONGSIDE
    // affirmative capacity_verified === true && occupancy_observation === 'verified' before presenting
    // live session counts or clickable claude.ai/code links.
    const capVerified = Boolean(cap) && srv.capacity_verified === true && isVerifiedObs(srv.occupancy_observation);
    const capacity = capVerified ? `${cap.used}/${cap.max} sessions` : 'Capacity unverified';
    const history = serverHistory(srv, pending.has('claude.drops'), 'claude.drops');
    const server = {icon: 'network-server-symbolic', name: 'Phone & web sessions', history};
    const trans = transitionalState(srv);

    if (isPending(srv, 'claude.server', pending)) {
        rows.push({
            ...server, level: 'idle', chip: 'Checking…', pending: true,
            detail: 'Checking status…', parts: ['claude.server'],
        });
    } else if (trans) {
        rows.push({...server, level: 'idle', chip: trans.chip, pending: true, detail: trans.detail});
    } else if (isServiceUnavailable(srv, 'service_active')) {
        rows.push({
            ...server, level: 'warn', chip: 'Unknown',
            detail: 'Service status unavailable', issue: 'Remote server status unavailable',
        });
    } else if (!srv.service_active) {
        const liveContra = state === 'Connected' || state === 'Ready' || srv.connected === true;
        rows.push(liveContra
            ? {...server, level: 'warn', chip: 'Unknown', detail: 'Service status inconsistent', issue: 'Remote server status inconsistent'}
            : {
                ...server, level: 'bad', detail: 'Remote Control server not running', issue: 'Remote server down',
                action: {
                    id: 'claude-start', label: 'Start server', busy: 'Starting Claude server…',
                    argv: ['systemctl', '--user', 'start', CLAUDE_UNIT], done: 'Remote server started',
                },
            });
    } else if (isConnectivityUncertain(srv)) {
        // Active service with unverified connectivity NEVER renders "Remote access healthy" or offers Restart.
        rows.push({
            ...server, level: 'warn', chip: 'Unknown',
            detail: [state && state !== 'Unknown' ? `${state} (unverified)` : 'Status unknown', capacity].filter(Boolean).join(' · '),
            issue: 'Remote server status unknown',
        });
    } else if (state === 'Connected' || state === 'Ready') {
        const unstable = (history?.count ?? 0) >= 10;
        rows.push({
            ...server, level: unstable ? 'warn' : 'ok', chip: unstable ? 'Unstable' : undefined,
            detail: [state, capacity].filter(Boolean).join(' · '),
            items: (Array.isArray(srv.sessions) ? srv.sessions : []).map(s => sanitizeLabel(s, 80)).filter(Boolean),
            issue: unstable ? `Remote server dropped ${history.count}× today` : undefined,
        });
    } else if (!state || state === 'Unknown' || !REPAIRABLE_DAEMON_STATES.has(state)) {
        rows.push({
            ...server, level: 'warn', chip: 'Unknown',
            detail: [state && state !== 'Unknown' ? `${state} (unverified)` : 'Status unknown', capacity].filter(Boolean).join(' · '),
            issue: 'Remote server status unknown',
        });
    } else {
        const bad = state === 'Error' || state === 'Disconnected' || state === 'Failed' || state === 'Stopped';
        rows.push({
            ...server, level: bad ? 'bad' : 'warn',
            detail: [`${state}${bad ? '' : '…'}`, capacity].filter(Boolean).join(' · '),
            issue: `Remote server ${state.toLowerCase()}`,
            action: {
                id: 'claude-restart',
                label: bad ? 'Restart server' : 'Restart anyway',
                busy: 'Restarting Claude server…',
                argv: ['systemctl', '--user', 'restart', CLAUDE_UNIT],
                confirmKind: 'claude-restart',
                serverSnapshot: {
                    capacity: srv.capacity ?? null,
                    capacity_verified: srv.capacity_verified ?? null,
                    observation: srv.observation ?? null,
                    occupancy_observation: srv.occupancy_observation,
                    sessions: Array.isArray(srv.sessions) ? srv.sessions : null,
                },
                done: 'Remote server restarted',
            },
        });
    }

    const ses = w.sessions && typeof w.sessions === 'object' ? w.sessions : {};
    const total = num(ses.total) || 0;
    const connected = num(ses.connected) || 0;
    const term = {icon: 'utilities-terminal-symbolic', name: 'Terminal sessions'};
    if (isPending(ses, 'claude.sessions', pending))
        rows.push({...term, level: 'idle', chip: 'Checking…', pending: true, detail: 'Checking sessions…', parts: ['claude.sessions']});
    else if (isSessionsUnavailable(ses))
        rows.push({...term, level: 'warn', chip: 'Unknown', detail: 'Session status unavailable', issue: 'Session status unavailable'});
    else if (!total)
        rows.push({...term, level: 'idle', chip: 'None', detail: 'No interactive sessions open'});
    else if (connected >= total)
        rows.push({...term, level: 'ok', detail: total === 1 ? 'On Remote Control' : `All ${total} on Remote Control`});
    else {
        const missing = total - connected;
        const names = (Array.isArray(ses.not_connected) ? ses.not_connected : [])
            .map(s => sanitizeLabel(s, 64))
            .filter(Boolean);
        rows.push({
            ...term, level: 'warn',
            detail: `${connected} of ${total} on Remote Control`,
            hint: missing === 1 ? 'Type /rc in the remaining terminal.' : 'Type /rc in the remaining terminals.',
            items: names.length ? [`Not connected: ${names.join(', ')}`] : [],
            issue: `${missing} ${plural(missing, 'session')} not on Remote Control`,
        });
    }

    rows.push(w.auto_connect
        ? {icon: 'mail-send-receive-symbolic', name: 'Auto-connect', level: 'ok', chip: 'On', detail: 'New sessions join Remote Control'}
        : {
            icon: 'mail-send-receive-symbolic', name: 'Auto-connect', level: 'warn', chip: 'Off',
            detail: 'New sessions stay local', issue: 'Auto-connect off',
        });

    // R13-04 & R14-04: Suppress clickable claude.ai/code session link unless occupancy/capacity is affirmatively verified.
    const link = capVerified ? safeClaudeLink(srv.link) : null;
    return {rows, link, linkLabel: 'Open environment in browser'};
}

export function codexWorkers(w, pending = new Set(), opts = null) {
    const rows = [];
    const hasStopStrayHelper = opts?.hasStopStrayHelper === true;
    const unfinished = opts?.unfinished instanceof Set ? opts.unfinished : new Set();
    const svc = w.service && typeof w.service === 'object' ? w.service : {};
    const hasRelayObj = Boolean(svc.relay && typeof svc.relay === 'object');
    const relay = hasRelayObj ? svc.relay : {};
    const wd = w.watchdog && typeof w.watchdog === 'object' ? w.watchdog : {};
    const service = {
        icon: 'system-run-symbolic',
        name: 'Background service',
        history: codexHistory(svc, wd, pending.has('codex.events')),
        parts: ['codex.relay'],
    };

    const svcTrans = transitionalState(svc);
    if (isPending(svc, 'codex.service', pending)) {
        rows.push({
            ...service, level: 'idle', chip: 'Checking…', pending: true,
            detail: 'Checking status…', parts: ['codex.service'],
        });
    } else if (svcTrans) {
        rows.push({...service, level: 'idle', chip: svcTrans.chip, pending: true, detail: svcTrans.detail});
    } else if (isServiceUnavailable(svc, 'running')) {
        rows.push({...service, level: 'warn', chip: 'Unknown', detail: 'Service status unavailable', issue: 'Codex service status unavailable'});
    } else if (isPending(relay, 'codex.relay', pending)) {
        // R7-05: Wait for pending relay resolution BEFORE offering Start on a stopped process.
        rows.push({...service, level: 'idle', chip: 'Checking…', pending: true, detail: 'Checking phone link…'});
    } else if (!svc.running) {
        const relayStatusLow = `${relay.status ?? ''}`.trim().toLowerCase();
        const relayContra = relayStatusLow === 'connected' || relay.connected === true ||
            svc.connected === true || `${svc.relay_state ?? ''}`.trim().toLowerCase() === 'connected';
        const relayConnecting = hasRelayObj && !unfinished.has('codex.relay') &&
            TRANSITIONAL_RELAY_STATES.has(relayStatusLow);
        const relayHeld = Boolean(wd.relay_held_by && !isConnectivityUncertain(wd));
        // R9-04: Explicit allowlist of conclusively down/disconnected relay statuses (never blocklist).
        const relayStatusDown = CONCLUSIVELY_DOWN_RELAY_STATES.has(relayStatusLow) &&
            !(relayStatusLow === 'errored' && relayHeld);
        const relayConclusiveDown = hasRelayObj && !unfinished.has('codex.relay') && isVerifiedObs(relay.observation) &&
            !relayContra && !relayConnecting && (
                (relay.connected === false && (relayStatusLow === '' || relayStatusDown)) ||
                (relay.connected !== true && relay.connected !== null && relayStatusDown)
            );
        if (relayContra) {
            rows.push({
                ...service, level: 'warn', chip: 'Unknown',
                detail: 'Service status inconsistent · phone link connected',
                issue: 'Codex service status inconsistent',
            });
        } else if (relayConnecting) {
            rows.push({
                ...service, level: 'idle', chip: 'Connecting…', pending: true,
                detail: 'Phone link connecting…',
            });
        } else if (!relayConclusiveDown) {
            // R8-05 & R9-04: Unfinished, missing, unavailable, unverified, or unrecognized relay status
            // MUST NOT offer Start service — surface Unknown until relay state is conclusively down.
            rows.push({
                ...service, level: 'warn', chip: 'Unknown',
                detail: 'Relay status unavailable',
                issue: 'Phone link status unavailable',
            });
        } else {
            rows.push({
                ...service, level: 'bad', detail: 'Not running · phone access unavailable', issue: 'Codex service down',
                action: {
                    id: 'codex-start', label: 'Start service', busy: 'Starting Codex service…',
                    argv: ['systemd-run', '--user', '--scope', '--quiet', '--collect', '--', CODEX_BIN, 'remote-control', 'start', '--json'],
                    done: 'Codex service started',
                },
            });
        }
    } else if (isConnectivityUncertain(svc)) {
        rows.push({
            ...service, level: 'warn', chip: 'Unknown',
            detail: 'Phone link status unknown', issue: 'Phone link status unknown',
        });
    } else if (wd.relay_held_by && !isConnectivityUncertain(wd)) {
        rows.push({...service, level: 'ok', detail: `Phone link via ${clip(redactText(wd.relay_held_by), 40)}`});
    } else if (isConnectivityUncertain(relay)) {
        rows.push({
            ...service, level: 'warn', chip: 'Unknown',
            detail: 'Phone link status unknown', issue: 'Phone link status unknown',
        });
    } else if (relay.status === 'connected') {
        // R12-04: Defense-in-depth redaction on Codex relay serverName before clipping/display.
        const serverName = relay.name ? clip(redactText(relay.name), 64) : null;
        rows.push({
            ...service, level: 'ok',
            detail: ['Phone link connected', serverName].filter(Boolean).join(' · '),
        });
    } else {
        const relayStatus = relay.status ? sanitizeLabel(relay.status, 32).toLowerCase() : '';
        if (TRANSITIONAL_RELAY_STATES.has(relayStatus)) {
            rows.push({
                ...service, level: 'idle', chip: 'Connecting…', pending: true,
                detail: 'Phone link connecting…',
            });
        } else if (!REPAIRABLE_RELAY_STATES.has(relayStatus)) {
            rows.push({
                ...service, level: 'warn', chip: 'Unknown',
                detail: 'Phone link status unknown', issue: 'Phone link status unknown',
            });
        } else {
            rows.push({
                ...service, level: 'warn', detail: `Phone link ${relayStatus}`, issue: `Phone link ${relayStatus}`,
                action: {
                    id: 'codex-restart', label: 'Restart service', busy: 'Restarting Codex service…',
                    confirm: 'Stops running Codex tasks · click again',
                    argv: ['systemd-run', '--user', '--scope', '--quiet', '--collect', '--', CODEX_BIN, 'app-server', 'daemon', 'restart'],
                    done: 'Codex service restarted',
                },
            });
        }
    }

    const stray = num(w.stray_servers) || 0;
    if (stray > 0) {
        rows.push({
            icon: 'dialog-warning-symbolic',
            name: stray === 1 ? 'Stray Codex server' : `${stray} stray Codex servers`,
            level: 'bad', chip: 'Blocking', detail: 'Blocks phone access',
            issue: `${stray} stray ${plural(stray, 'server')}`,
            // Dedicated versioned targeted-stop helper only (R3-01): fail closed when helper is absent
            // so ordinary upgrades can NEVER invoke an incompatible legacy watchdog.
            hint: hasStopStrayHelper ? undefined : 'Run ./install.sh to enable safe stray cleanup.',
            action: hasStopStrayHelper
                ? {
                    id: 'codex-fix', label: 'Fix now', busy: 'Stopping stray Codex server…',
                    confirm: 'Stops unmanaged Codex server · click again',
                    argv: ['systemd-run', '--user', '--scope', '--quiet', '--collect', '--', CODEX_STOP_STRAY_BIN],
                    done: 'Stray Codex server stopped',
                }
                : undefined,
        });
    }

    const message = wd.last_message ? clip(wd.last_message, 160) : null;
    const watchdog = {icon: 'alarm-symbolic', name: 'Watchdog'};
    const wdTrans = transitionalState(wd);
    if (isPending(wd, 'codex.watchdog', pending)) {
        rows.push({
            ...watchdog, level: 'idle', chip: 'Checking…', pending: true,
            detail: 'Checking status…', parts: ['codex.watchdog'],
        });
    } else if (wdTrans) {
        rows.push({...watchdog, level: 'idle', chip: wdTrans.chip, pending: true, detail: wdTrans.detail});
    } else if (isServiceUnavailable(wd, 'timer_active', true)) {
        rows.push({
            ...watchdog, level: 'warn', chip: 'Unknown',
            detail: 'Watchdog status unavailable', issue: 'Watchdog status unavailable',
        });
    } else if (!wd.timer_active) {
        rows.push({
            ...watchdog, level: 'warn', chip: 'Off', detail: 'Timer is off', issue: 'Watchdog off',
            action: {
                id: 'codex-timer', label: 'Turn on', busy: 'Turning on Codex watchdog…',
                argv: ['systemctl', '--user', 'enable', '--now', CODEX_TIMER], done: 'Watchdog turned on',
            },
        });
    } else if (wd.last_ok === false) {
        rows.push({
            ...watchdog, level: 'warn',
            detail: ['Last check failed', wd.last_run ? fmtClock(wd.last_run) : null].filter(Boolean).join(' · '),
            items: message ? [message] : [], issue: 'Watchdog check failed',
            // Pure read-only observation: refreshes state without invoking mutating watchdog restarts.
            action: {id: 'codex-check', label: 'Check again', busy: 'Checking Codex status…', refreshOnly: true},
        });
    } else {
        rows.push({
            ...watchdog, level: 'ok',
            detail: [wd.last_run ? `Checked ${fmtClock(wd.last_run)}` : 'Waiting for first check', message]
                .filter(Boolean).join(' · '),
        });
    }

    const sshTrans = transitionalState(w.ssh);
    if (isPending(w.ssh, 'codex.ssh', pending)) {
        rows.push({
            icon: 'network-wired-symbolic', name: 'SSH for the Codex app', level: 'idle', chip: 'Checking…', pending: true,
            detail: 'Checking status…', parts: ['codex.ssh'],
        });
    } else if (sshTrans) {
        rows.push({
            icon: 'network-wired-symbolic', name: 'SSH for the Codex app', level: 'idle',
            chip: sshTrans.chip, pending: true, detail: sshTrans.detail,
        });
    } else if (isServiceUnavailable(w.ssh, 'active', true)) {
        rows.push({
            icon: 'network-wired-symbolic', name: 'SSH for the Codex app', level: 'warn', chip: 'Unknown',
            detail: 'SSH status unavailable', issue: 'SSH status unavailable',
        });
    } else {
        rows.push(w.ssh?.active
            ? {icon: 'network-wired-symbolic', name: 'SSH for the Codex app', level: 'ok', detail: 'SSH server running'}
            : {
                icon: 'network-wired-symbolic', name: 'SSH for the Codex app', level: 'bad',
                detail: 'sshd is stopped', items: ['Fix: sudo systemctl start sshd'], issue: 'SSH down',
            });
    }
    return {rows, link: null, linkLabel: null};
}

export function geminiWorkers(w, pending = new Set()) {
    const rows = [];
    const srv = w.daemon && typeof w.daemon === 'object' ? w.daemon : {};
    const state = srv.state ? sanitizeLabel(srv.state, 48) : null;
    // R11-05: Defense-in-depth redaction of Gemini daemon instance_name before clipping/display.
    const inst = srv.instance_name ? clip(redactText(srv.instance_name), 48) : null;
    const history = serverHistory(srv, pending.has('gemini.drops'), 'gemini.drops');
    const daemon = {icon: 'network-server-symbolic', name: 'Phone & web daemon', history};
    const trans = transitionalState(srv);

    if (isPending(srv, 'gemini.daemon', pending)) {
        rows.push({
            ...daemon, level: 'idle', chip: 'Checking…', pending: true,
            detail: 'Checking status…', parts: ['gemini.daemon'],
        });
    } else if (trans) {
        rows.push({...daemon, level: 'idle', chip: trans.chip, pending: true, detail: trans.detail});
    } else if (isServiceUnavailable(srv, 'service_active')) {
        rows.push({
            ...daemon, level: 'warn', chip: 'Unknown',
            detail: 'Daemon status unavailable', issue: 'Daemon status unavailable',
        });
    } else if (!srv.service_active) {
        const liveContra = state === 'Connected' || state === 'Ready' || srv.connected === true;
        rows.push(liveContra
            ? {...daemon, level: 'warn', chip: 'Unknown', detail: 'Daemon status inconsistent', issue: 'Daemon status inconsistent'}
            : {
                ...daemon, level: 'bad', detail: 'Remote Control daemon not running', issue: 'Daemon down',
                action: {
                    id: 'gemini-start', label: 'Start daemon', busy: 'Starting Gemini daemon…',
                    argv: ['systemd-run', '--user', '--scope', '--quiet', '--collect', '--', AGY_BIN, 'remote-control', 'start'],
                    done: 'Remote daemon started',
                },
            });
    } else if (isConnectivityUncertain(srv)) {
        // Active daemon with unverified observation NEVER renders "Remote access healthy" or offers Restart.
        rows.push({
            ...daemon, level: 'warn', chip: 'Unknown',
            detail: ['Status unknown', inst].filter(Boolean).join(' · '),
            issue: 'Daemon status unknown',
        });
    } else if (state === 'Connected' || state === 'Ready') {
        const unstable = (history?.count ?? 0) >= 10;
        rows.push({
            ...daemon, level: unstable ? 'warn' : 'ok', chip: unstable ? 'Unstable' : undefined,
            detail: [state, inst].filter(Boolean).join(' · '),
            issue: unstable ? `Daemon dropped ${history.count}× today` : undefined,
        });
    } else if (!state || state === 'Unknown' || !REPAIRABLE_DAEMON_STATES.has(state)) {
        rows.push({
            ...daemon, level: 'warn', chip: 'Unknown',
            detail: ['Status unknown', inst].filter(Boolean).join(' · '),
            issue: 'Daemon status unknown',
        });
    } else {
        const bad = state === 'Error' || state === 'Disconnected' || state === 'Failed' || state === 'Stopped';
        rows.push({
            ...daemon, level: bad ? 'bad' : 'warn',
            detail: [`${state}${bad ? '' : '…'}`, inst].filter(Boolean).join(' · '),
            issue: state === 'Error' ? 'Daemon error'
                : state === 'Disconnected' ? 'Daemon offline' : `${state}…`,
            action: {
                id: 'gemini-restart', label: bad ? 'Restart daemon' : 'Restart anyway',
                busy: 'Restarting Gemini daemon…',
                argv: ['systemctl', '--user', 'restart', GEMINI_UNIT],
                confirm: 'Ends remote daemon sessions · click again',
                done: 'Remote daemon restarted',
            },
        });
    }

    const ses = w.sessions && typeof w.sessions === 'object' ? w.sessions : {};
    const total = num(ses.total) || 0;
    const connected = num(ses.connected) || 0;
    const term = {icon: 'utilities-terminal-symbolic', name: 'Terminal sessions'};
    if (isPending(ses, 'gemini.sessions', pending))
        rows.push({...term, level: 'idle', chip: 'Checking…', pending: true, detail: 'Checking sessions…', parts: ['gemini.sessions']});
    else if (isSessionsUnavailable(ses))
        rows.push({...term, level: 'warn', chip: 'Unknown', detail: 'Session status unavailable', issue: 'Session status unavailable'});
    else if (!total)
        rows.push({...term, level: 'idle', chip: 'None', detail: 'No interactive sessions open'});
    else if (connected >= total)
        rows.push({...term, level: 'ok', detail: total === 1 ? 'On Remote Control' : `All ${total} on Remote Control`});
    else if (connected > 0)
        rows.push({...term, level: 'ok', chip: `${connected} of ${total}`, detail: `${connected} of ${total} shared · /remote-control`});
    else
        rows.push({...term, level: 'idle', chip: 'Local', detail: `${total} open · /remote-control to share`});

    const link = srv.service_active ? safeAntigravityLink(srv.link) : null;
    return {rows, link, linkLabel: 'Open dashboard in browser'};
}
