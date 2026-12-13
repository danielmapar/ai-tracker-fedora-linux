// Pure daily uptime/incident timeline models for Claude, Codex, and Gemini workers.
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import {fmtClock, fmtDuration, fmtSecs, num, plural, sanitizeLabel} from './format.js';

export function serverHistory(srv, loading = false, part = 'claude.drops') {
    const since = num(srv.since);
    const drops = Array.isArray(srv.drops_today)
        ? srv.drops_today.filter(d => d && Number.isFinite(num(d.at))).map(d => ({at: num(d.at), secs: num(d.secs) || 0}))
        : null;
    const countRaw = num(srv.drops_count_today);
    const count = Number.isFinite(countRaw) ? Math.max(0, Math.round(countRaw)) : (drops ? drops.length : null);
    const longestRaw = num(srv.longest_drop_sec_today);
    const longestFromDrops = drops?.length ? Math.max(...drops.map(d => d.secs)) : 0;
    const longest = Number.isFinite(longestRaw) ? Math.max(0, Math.round(longestRaw)) : longestFromDrops;
    if (!srv.service_active && !(count > 0))
        return null;
    if (count === null && !loading && !Number.isFinite(since))
        return null;
    const marks = (drops ?? []).map(d => ({at: d.at, level: d.secs >= 60 ? 'bad' : 'warn'}));
    const text = now => {
        const parts = [];
        if (srv.service_active && Number.isFinite(since))
            parts.push(`Up ${fmtDuration(now - since)}`);
        if (count === null) {
            if (loading)
                parts.push('checking drops…');
        } else if (!count) {
            parts.push('no drops today');
        } else {
            parts.push(`${count} ${plural(count, 'drop')} today, longest ${fmtSecs(longest)}`);
        }
        return parts.join(' · ');
    };
    return {
        up: srv.service_active && Number.isFinite(since) ? since : null,
        marks,
        text,
        parts: [part],
        count: count ?? 0,
        sig: [drops, count, longest, Number.isFinite(since) ? since : null, Boolean(srv.service_active)],
    };
}

export function codexHistory(svc, wd, loading = false) {
    const ev = wd.events_today && typeof wd.events_today === 'object' ? wd.events_today : null;
    const since = num(svc.since);
    const recent = Array.isArray(ev?.recent) ? ev.recent.filter(e => e && Number.isFinite(num(e.at))) : [];
    const isRestart = m => /^restarting|starting it|replacing it/.test(m);
    const marks = recent
        .map(e => ({at: num(e.at), msg: sanitizeLabel(e.msg ?? '', 120)}))
        .filter(e => isRestart(e.msg) || e.msg.includes('(miss '))
        .map(e => ({at: e.at, level: isRestart(e.msg) ? 'bad' : 'warn'}));
    if (!ev && !loading && !(svc.running && Number.isFinite(since)))
        return null;
    const restarts = num(ev?.restarts) || 0;
    const misses = num(ev?.relay_misses) || 0;
    const lastFix = [...recent].reverse().find(e => isRestart(`${e.msg ?? ''}`));
    const text = now => {
        const parts = [];
        if (svc.running && Number.isFinite(since))
            parts.push(`Up ${fmtDuration(now - since)}`);
        if (!ev) {
            if (loading)
                parts.push('checking today…');
        } else if (restarts) {
            parts.push(`${restarts} ${plural(restarts, 'restart')} today${lastFix ? `, last ${fmtClock(num(lastFix.at))}` : ''}`);
        } else if (misses) {
            parts.push(`${misses} phone-link ${plural(misses, 'drop')} today`);
        } else {
            parts.push('no incidents today');
        }
        return parts.join(' · ');
    };
    return {
        up: svc.running && Number.isFinite(since) ? since : null,
        marks,
        text,
        parts: ['codex.events'],
        count: restarts,
        sig: [ev, Number.isFinite(since) ? since : null, Boolean(svc.running)],
    };
}
