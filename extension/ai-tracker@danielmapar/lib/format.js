// Pure formatting, sanitization, error redaction, and canonical URL validation.
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import GLib from 'gi://GLib';

import {decodeUntrustedBytes, redactError, redactText, sanitizeLabel} from './redact.js';

export {decodeUntrustedBytes, redactError, redactText, sanitizeLabel};

export const HOME = GLib.get_home_dir();
export const MAX_FRAME_BYTES = 1 << 20; // 1 MiB shared limit across snapshot & NDJSON lines
export const MAX_ACTION_STDERR_BYTES = 16 * 1024; // 16 KiB cap for fix-command stderr

export const nowS = () => Date.now() / 1000;
export const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
export const num = v => (v === null || v === undefined || v === '' ? NaN : Number(v));

const RAW_URL_BAD_RE = /[\s\x00-\x1f\x7f-\x9f\\\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/;
const ENCODED_TRICK_RE = /%(?:2f|5c|00|0a|0d|40)/i;
const ENCODED_DOT_RE = /%2e/i;
const SAFE_QUERY_RE = /^[A-Za-z0-9._~?&=/%+-]*$/;
const AUTHORITY_RE = /^https:\/\/([A-Za-z0-9.-]+(?::443)?)(?:[/?]|$)/i;

// Text that comes from outside (API/RPC error messages, journal lines) is sanitized and clipped.
export function clip(v, n = 240) {
    return sanitizeLabel(v, n);
}

export function fmtTokens(n) {
    n = num(n);
    if (!Number.isFinite(n))
        return '–';
    const a = Math.abs(n);
    if (a >= 1e12)
        return `${(n / 1e12).toFixed(2)}T`;
    if (a >= 1e9)
        return `${(n / 1e9).toFixed(2)}B`;
    if (a >= 1e6)
        return `${(n / 1e6).toFixed(1)}M`;
    if (a >= 1e3)
        return `${(n / 1e3).toFixed(1)}k`;
    return `${Math.round(n)}`;
}

export function fmtCount(n) {
    try {
        return Math.round(n).toLocaleString();
    } catch {
        return `${Math.round(n)}`;
    }
}

export function fmtDuration(secs) {
    const s = Math.max(0, Math.round(secs));
    if (s < 60)
        return '<1m';
    const m = Math.floor(s / 60);
    const h = Math.floor(m / 60);
    const d = Math.floor(h / 24);
    if (d >= 1)
        return h % 24 ? `${d}d ${h % 24}h` : `${d}d`;
    if (h >= 1)
        return m % 60 ? `${h}h ${m % 60}m` : `${h}h`;
    return `${m}m`;
}

export function fmtClock(epoch) {
    if (!epoch)
        return '';
    const t = GLib.DateTime.new_from_unix_local(Math.floor(epoch));
    const now = GLib.DateTime.new_now_local();
    if (!t || !now)
        return '';
    if (t.format('%F') === now.format('%F'))
        return t.format('%H:%M');
    if (Math.abs(epoch - nowS()) < 6 * 86400)
        return t.format('%a %H:%M');
    return t.format('%b %-d, %H:%M');
}

// Short outage lengths: "3s", "14s", "2m", "1h 5m".
export const fmtSecs = s => (s < 60 ? `${Math.max(0, Math.round(s))}s` : fmtDuration(s));

export function localMidnight(epochS = null) {
    const n = Number.isFinite(epochS)
        ? GLib.DateTime.new_from_unix_local(Math.floor(epochS))
        : GLib.DateTime.new_now_local();
    return GLib.DateTime.new_local(n.get_year(), n.get_month(), n.get_day_of_month(), 0, 0, 0).to_unix();
}

// Parse either a civil-date string ("YYYY-MM-DD") into local midnight epoch seconds
// or a finite numeric epoch timestamp. Rejects invalid calendar dates (R5-09).
export function parseCollectionDay(v) {
    if (typeof v === 'string') {
        const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(v.trim());
        if (m) {
            const y = Number(m[1]);
            const mo = Number(m[2]);
            const d = Number(m[3]);
            const dt = GLib.DateTime.new_local(y, mo, d, 0, 0, 0);
            if (dt && dt.get_year() === y && dt.get_month() === mo && dt.get_day_of_month() === d)
                return dt.to_unix();
            return NaN;
        }
    }
    return num(v);
}

// Shared strict HTTPS parser and canonicalizer: rejects userinfo, non-443 ports, fragments,
// backslashes, control chars, whitespace, dot-segments, parser-normalization mismatches,
// and provider-disallowed query parameters (R10-04).
// Preserves raw percent-encoded path bytes verbatim so %26, %3D, %23 never decode.
function parseStrictHttps(v, {host, maxLen = 512, allowQuery = false, queryCheck = null, pathCheck, stripBareSlash = false}) {
    if (typeof v !== 'string' || !v || v.length > maxLen)
        return null;
    if (RAW_URL_BAD_RE.test(v) || ENCODED_TRICK_RE.test(v) || v.includes('#'))
        return null;
    const authMatch = AUTHORITY_RE.exec(v);
    if (!authMatch)
        return null;
    const rawHost = authMatch[1].replace(/:443$/, '').toLowerCase();
    if (rawHost !== host)
        return null;
    const rawRest = v.slice(`https://${authMatch[1]}`.length);
    const qIdx = rawRest.indexOf('?');
    const rawPath = qIdx === -1 ? rawRest : rawRest.slice(0, qIdx);
    const rawQuery = qIdx === -1 ? null : rawRest.slice(qIdx + 1);
    if (rawPath.includes('..') || rawPath.includes('//') || ENCODED_DOT_RE.test(rawPath))
        return null;
    if (!allowQuery && rawQuery !== null)
        return null;
    let u;
    try {
        u = GLib.Uri.parse(v, GLib.UriFlags.ENCODED_PATH | GLib.UriFlags.ENCODED_QUERY);
    } catch {
        return null;
    }
    if (u.get_scheme() !== 'https')
        return null;
    if (u.get_userinfo() !== null)
        return null;
    const port = u.get_port();
    if (port !== -1 && port !== 443)
        return null;
    if ((u.get_host() ?? '').toLowerCase() !== host)
        return null;
    if (u.get_fragment() !== null)
        return null;
    const path = u.get_path() ?? '';
    if (path !== rawPath || path.includes('..') || path.includes('//') || !pathCheck(path))
        return null;
    const query = u.get_query();
    if (!allowQuery && query !== null)
        return null;
    if (query !== rawQuery)
        return null;
    if (query !== null && (!SAFE_QUERY_RE.test(query) || (queryCheck && !queryCheck(query))))
        return null;
    const canonPath = stripBareSlash && path === '/' && query === null ? '' : path;
    return `https://${host}${canonPath}${query !== null ? `?${query}` : ''}`;
}

export function safeClaudeLink(v) {
    return parseStrictHttps(v, {
        host: 'claude.ai',
        allowQuery: true,
        queryCheck: q => /^environment=[A-Za-z0-9._-]+$/.test(q),
        pathCheck: p => p === '/code' || /^\/code\/(?:[A-Za-z0-9._~/-]|%[0-9A-Fa-f]{2})*$/.test(p),
    });
}

export function safeAntigravityLink(v) {
    return parseStrictHttps(v, {
        host: 'antigravity.google.com',
        allowQuery: false,
        stripBareSlash: true,
        pathCheck: p => p === '' || p === '/' || /^\/(?:[A-Za-z0-9._~/-]|%[0-9A-Fa-f]{2})*$/.test(p),
    });
}

// Separate canonical policies per trusted provider host.
export function safeLink(v, expectedHost = null) {
    if (expectedHost === 'claude.ai')
        return safeClaudeLink(v);
    if (expectedHost === 'antigravity.google.com')
        return safeAntigravityLink(v);
    if (expectedHost === null)
        return safeClaudeLink(v) ?? safeAntigravityLink(v);
    return null;
}

// Strict validator for Rex's Tailscale HTTPS address (`https://<host>.ts.net`).
export function safeTailscaleUrl(v) {
    if (typeof v !== 'string' || !v || v.length > 256 || RAW_URL_BAD_RE.test(v))
        return null;
    const m = /^https:\/\/([a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*\.ts\.net)(?::443)?\/?$/.exec(v);
    if (!m)
        return null;
    return `https://${m[1]}`;
}

// Strict canonical validator for Tailscale login URLs (`https://login.tailscale.com/a/...`).
export function safeTailscaleLoginUrl(v) {
    return parseStrictHttps(v, {
        host: 'login.tailscale.com',
        maxLen: 256,
        allowQuery: false,
        pathCheck: p => /^\/(?:a|c|f|u|login)\/[A-Za-z0-9._~-]+$/.test(p),
    });
}

export const titleCase = s => `${s ?? ''}`.replace(/_/g, ' ').replace(/(^|\s|-)\w/g, m => m.toUpperCase());

const PLAN_NAMES = {
    ultra: 'Ultra', max: 'Max', pro: 'Pro', prolite: 'Pro Lite', plus: 'Plus', team: 'Team', enterprise: 'Enterprise',
    standard: 'Standard', free: 'Free', business: 'Business', edu: 'Edu', go: 'Go',
};

const SAFE_PLAN_RE = /^[A-Za-z0-9][A-Za-z0-9 _.-]{0,31}$/;

// R14-05: Redact & validate plan strings BEFORE display so embedded secrets (e.g. `token=CANARYPLAN`) never surface.
export function planName(plan) {
    if (typeof plan !== 'string')
        return null;
    const redacted = sanitizeLabel(redactText(plan), 64);
    if (!redacted || redacted.includes('[redacted'))
        return null;
    const k = redacted.toLowerCase().replace(/[\s_-]/g, '').replace(/^(claude|googleai|google|gemini)/, '');
    if (PLAN_NAMES[k])
        return PLAN_NAMES[k];
    return SAFE_PLAN_RE.test(redacted) ? titleCase(redacted) : null;
}

const AUTH_LABELS = {
    'claude.ai': 'claude.ai login', chatgpt: 'ChatGPT login', google: 'Google login',
    enterprise: 'Enterprise SSO', adc: 'Google Cloud ADC', apikey: 'API key',
};

export function authLabel(method) {
    if (typeof method !== 'string')
        return null;
    const clean = sanitizeLabel(redactText(method), 64);
    if (!clean)
        return null;
    const k = clean.toLowerCase().replace(/[\s_-]/g, '');
    return AUTH_LABELS[k] ?? clean;
}

export const tildify = p => (p.startsWith(HOME) ? `~${p.slice(HOME.length)}` : p);
export const plural = (n, one, many = `${one}s`) => (n === 1 ? one : many);

const SHORT_ERROR_TITLES = {
    'Could not read usage data': 'Refresh failed',
    'Collector timed out': 'Timed out',
    'Collector stopped early': 'Stopped early',
    'Collector not found': 'Collector missing',
    'Could not start the collector': 'Collector failed',
};

export function shortErrorTitle(err) {
    if (!err?.title)
        return 'Refresh failed';
    return SHORT_ERROR_TITLES[err.title] ?? err.title;
}

// Pure footer status formatter (R5-11, R6-09): evaluates `_lastError && _data` BEFORE `_fromDisk`
// so a first refresh failure/timeout after loading a disk snapshot surfaces warning copy and full
// accessible description instead of being masked by "Saved HH:MM · opens update it".
export function footerState({
    actionMsg = null, streaming = false, rexUnverified = false,
    lastError = null, fromDisk = false, hasData = false, fetchedAt = 0, fetchSecs = 0,
}, now = nowS()) {
    let text = '';
    let accDesc = '';
    let tone = null;
    if (actionMsg?.level === 'busy') {
        text = actionMsg.text;
        tone = 'busy';
    } else if (streaming) {
        text = hasData ? 'Updating…' : 'Loading…';
        tone = 'busy';
    } else if (rexUnverified) {
        text = actionMsg?.level === 'bad'
            ? `${actionMsg.text} · Rex unverified`
            : lastError
                ? `${shortErrorTitle(lastError)} · Rex unverified`
                : 'Rex status unverified';
        if (lastError)
            accDesc = `${lastError.title}${lastError.detail ? `: ${lastError.detail}` : ''} · Rex unverified`;
        tone = 'warn';
    } else if (actionMsg) {
        text = actionMsg.text;
        tone = {ok: 'ok', bad: 'warn'}[actionMsg.level] ?? null;
    } else if (lastError && hasData) {
        const savedClock = fmtClock(fetchedAt);
        const shortTitle = shortErrorTitle(lastError);
        text = savedClock ? `${shortTitle} · saved ${savedClock}` : shortTitle;
        accDesc = `${lastError.title}${lastError.detail ? `: ${lastError.detail}` : ''}${savedClock ? ` (showing saved data from ${savedClock})` : ''}`;
        tone = 'warn';
    } else if (fromDisk && hasData) {
        text = `Saved ${fmtClock(fetchedAt)} · opens update it`;
    } else if (lastError) {
        text = `Last attempt ${fmtClock(lastError.at)}`;
        accDesc = `${lastError.title}${lastError.detail ? `: ${lastError.detail}` : ''}`;
        tone = 'warn';
    } else if (hasData) {
        const age = now - fetchedAt;
        const when = age < 45 ? `Updated ${fmtClock(fetchedAt)}` : `Updated ${fmtDuration(age)} ago`;
        text = fetchSecs ? `${when} · ${fetchSecs.toFixed(1)} s` : when;
    }
    return {text, accDesc, tone};
}
