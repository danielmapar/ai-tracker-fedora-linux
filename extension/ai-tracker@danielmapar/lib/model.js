// Pure provider view models: account, pace, usage, tokens, pool grouping, and buildModel.
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import GLib from 'gi://GLib';

import {
    accountIdentity, accountMatches, accountModel, apiKeyLimitsDetail, isVerifiedPostSwitchAccount,
} from './accountModel.js';
import {pctLevel} from './constants.js';
import {
    clamp, clip, fmtCount, fmtDuration, fmtTokens, localMidnight, nowS, num,
    parseCollectionDay, planName, redactText, sanitizeLabel,
} from './format.js';

export * from './constants.js';
export {
    accountIdentity, accountMatches, accountModel, apiKeyLimitsDetail, isVerifiedPostSwitchAccount,
};

// R13-10 & R14-07: Deterministic rendered quota-window cap per provider (independent of frame byte size).
// Reserves ONLY genuine base primary labels (max 1 per exact label), fills remaining slots by highest
// utilization (pct desc, original idx asc), and presents primary windows first followed by high-usage windows.
export const MAX_WINDOWS_PER_PROVIDER = 32;
const PRIMARY_WINDOW_SET = new Set(['5-hour', 'weekly', 'monthly', 'session', 'daily']);

function capQuotaWindows(allWindows, collectorOmitted = 0) {
    const baseOmitted = Number.isFinite(collectorOmitted) && collectorOmitted > 0
        ? Math.floor(collectorOmitted) : 0;
    if (allWindows.length <= MAX_WINDOWS_PER_PROVIDER)
        return {windows: allWindows, omittedWindows: baseOmitted};
    const primaryByKey = new Map();
    const rest = [];
    for (let idx = 0; idx < allWindows.length; idx++) {
        const w = allWindows[idx];
        const key = w.label.trim().toLowerCase();
        if (PRIMARY_WINDOW_SET.has(key)) {
            const prev = primaryByKey.get(key);
            if (!prev) {
                primaryByKey.set(key, {w, idx});
            } else if (w.pct > prev.w.pct) {
                rest.push(prev);
                primaryByKey.set(key, {w, idx});
            } else {
                rest.push({w, idx});
            }
        } else {
            rest.push({w, idx});
        }
    }
    const keptPrimary = [...primaryByKey.values()].sort((a, b) => a.idx - b.idx);
    const remaining = Math.max(0, MAX_WINDOWS_PER_PROVIDER - keptPrimary.length);
    rest.sort((a, b) => (b.w.pct - a.w.pct) || (a.idx - b.idx));
    const kept = [...keptPrimary, ...rest.slice(0, remaining)].map(x => x.w);
    return {windows: kept, omittedWindows: baseOmitted + (allWindows.length - kept.length)};
}

// Split Gemini tab windows into Gemini vs. Claude & GPT pools when partner models are present.
export function geminiPoolGroups(windows) {
    const gemini = [];
    const partner = [];
    for (const w of windows) {
        const m = /^(.+?)\s*·\s*(.+)$/.exec(w.label ?? '');
        const span = m ? m[1] : w.label;
        const scope = m ? m[2] : '';
        if (/claude|gpt/i.test(scope)) {
            partner.push({w, displayLabel: span});
        } else {
            const sub = scope.replace(/^gemini\b\s*/i, '').trim();
            gemini.push({w, displayLabel: sub ? `${span} · ${sub}` : span});
        }
    }
    if (!partner.length)
        return null;
    const groups = [];
    if (gemini.length) {
        groups.push({
            key: 'gemini',
            title: 'Gemini',
            subtitle: 'Google',
            icons: [{key: 'gemini', cls: 'au-pool-icon-gemini'}],
            items: gemini,
        });
    }
    groups.push({
        key: 'partner',
        title: 'Claude & GPT',
        subtitle: 'Anthropic · OpenAI',
        icons: [
            {key: 'claude', cls: 'au-pool-icon-claude'},
            {key: 'codex', cls: 'au-pool-icon-codex'},
        ],
        items: partner,
    });
    return groups;
}

export function windowSeconds(label) {
    const l = `${label ?? ''}`.toLowerCase();
    if (l.startsWith('weekly'))
        return 7 * 86400;
    const m = /^(\d+)-(minute|hour|day)/.exec(l);
    if (!m)
        return null;
    return Number(m[1]) * {minute: 60, hour: 3600, day: 86400}[m[2]];
}

export function paceInfo(w, now) {
    const span = windowSeconds(w.label);
    if (!span || !w.resets_at)
        return null;
    const left = w.resets_at - now;
    if (left <= 0 || left > span * 1.05)
        return null;
    const elapsed = clamp(1 - left / span, 0, 1);
    const info = {elapsed, left, projected: null, fullIn: null};
    if (elapsed >= 0.08 && w.pct > 0 && w.pct < 100) {
        info.projected = w.pct / elapsed;
        if (info.projected >= 100) {
            const perSecond = w.pct / (elapsed * span);
            info.fullIn = (100 - w.pct) / perSecond;
        }
    }
    return info;
}

// R11-10: Cap unexhausted fractional quotas (e.g. 99.5%, 99.9%) at 99% so the UI never displays
// contradictory "100%" alongside a non-exhausted "used" / "full in <1m" projection.
export function displayPct(pct) {
    if (!Number.isFinite(pct) || pct <= 0)
        return 0;
    if (pct < 1)
        return '<1';
    if (pct >= 100)
        return 100;
    return Math.min(99, Math.round(pct));
}

export function paceText(w, p) {
    if (w.pct >= 100 || !p || p.projected === null)
        return null;
    if (p.fullIn !== null) {
        const dur = fmtDuration(p.fullIn);
        const approx = dur.startsWith('<') ? dur : `~${dur}`;
        return {
            level: 'warn',
            text: `At this pace: full in ${dur}`,
            short: `full in ${approx}`,
        };
    }
    return {level: 'ok', text: `On pace for ~${Math.round(p.projected)}% by reset`, short: null};
}

export function resetText(w, now = nowS()) {
    if (!w.resets_at)
        return w.pct > 0 ? 'Reset time unknown' : 'Window not started';
    const left = w.resets_at - now;
    if (left <= 0)
        return 'Reset due · refresh';
    return `Resets in ${fmtDuration(left)}`;
}

// Only the server can say whether included usage is allowed. A low
// percentage or a reset time in the past does not establish that.
function limitNotice(u) {
    const reason = u.limit_reached ? sanitizeLabel(redactText(u.limit_reached), 48) : null;
    let title = 'Rate limit reached';
    let detail = 'Codex reports that a usage limit has been reached.';
    switch (reason) {
    case 'workspace_owner_credits_depleted':
    case 'workspace_member_credits_depleted':
        title = 'Workspace credits depleted';
        detail = 'Codex reports no remaining workspace credits.';
        break;
    case 'workspace_owner_usage_limit_reached':
    case 'workspace_member_usage_limit_reached':
        title = 'Workspace limit reached';
        detail = 'Codex reports that the workspace usage limit has been reached.';
        break;
    default:
        if (u.spend_control_reached === true) {
            title = 'Spending limit reached';
            detail = 'Codex reports that the spending cap has been reached.';
        } else if (!reason && u.ordinary_usage_allowed === false) {
            title = 'Included usage unavailable';
            detail = 'Codex reports that included usage is currently blocked.';
        } else if (!reason) {
            return {limitReached: null};
        }
    }
    return {limitReached: reason ?? title, limitTitle: title, limitDetail: detail};
}

export function usageModel(u, allowStale = true, accountId = null, unfinished = false) {
    if (!u || typeof u !== 'object') {
        return {
            error: unfinished ? 'Limits did not finish loading.' : 'This snapshot has no usage data',
            windows: [], omittedWindows: 0, worstWindow: null, extras: [], limitReached: null, missing: true, incomplete: unfinished,
        };
    }
    if (u.off)
        return {error: null, windows: [], omittedWindows: 0, worstWindow: null, extras: [], limitReached: null, off: true, incomplete: false};
    if (!accountMatches(u, accountId)) {
        return {
            error: 'Limits did not match the signed-in account.',
            windows: [], omittedWindows: 0, worstWindow: null, extras: [], limitReached: null, missing: true, incomplete: unfinished,
        };
    }
    if (u.error) {
        const s = allowStale ? u.stale : null;
        if (s && typeof s === 'object' && accountMatches(s, accountId, {requireTag: true}) &&
            Array.isArray(s.windows) && s.windows.length) {
            const m = usageModel({...s, error: undefined, stale: undefined}, false, accountId, false);
            const at = num(s.fetched_at);
            const when = (Number.isFinite(at) && GLib.DateTime.new_from_unix_local(at)?.format('%H:%M')) || 'earlier';
            return {...m, staleAt: when, staleNote: clip(redactText(u.error)), incomplete: unfinished};
        }
        return {error: clip(redactText(u.error)), windows: [], omittedWindows: 0, worstWindow: null, extras: [], limitReached: null, incomplete: unfinished};
    }
    // R13-05: Redact external quota labels & limit_reached BEFORE clipping so embedded secrets never surface.
    const allWindows = (Array.isArray(u.windows) ? u.windows : [])
        .filter(w => w && Number.isFinite(num(w.pct)))
        .map(w => ({
            label: sanitizeLabel(redactText(w.label ?? 'Limit'), 64) || 'Limit',
            pct: Math.max(0, num(w.pct)),
            resets_at: Number.isFinite(num(w.resets_at)) ? num(w.resets_at) : null,
        }));
    // R14-07 & R15-07: Compute worstWindow from the FULL incoming window set BEFORE capping to MAX_WINDOWS_PER_PROVIDER,
    // and honor collector `highest_pct` as a warning floor whenever omitted windows exceed the visible maximum.
    const {windows, omittedWindows} = capQuotaWindows(allWindows, num(u.omitted_windows));
    let worstWindow = allWindows.length
        ? allWindows.reduce((a, b) => (b.pct > a.pct ? b : a))
        : null;
    const collectorMax = num(u.highest_pct);
    if (omittedWindows > 0 && Number.isFinite(collectorMax) && collectorMax > (worstWindow?.pct ?? -1))
        worstWindow = {label: 'Additional limit', pct: Math.max(0, collectorMax), omitted: true};
    const extras = [];
    if (u.extra_usage && Number.isFinite(num(u.extra_usage.pct))) {
        const pct = Math.max(0, num(u.extra_usage.pct));
        // R12-11: Cap unexhausted fractional extra-usage (e.g. 99.5%) at 99% while preserving >= 100% overages.
        const shown = pct >= 100 ? Math.round(pct) : displayPct(pct);
        extras.push({kind: 'bar', label: 'Extra usage', pct, value: `${shown}% of monthly`});
    }
    if (u.credits === 'unlimited')
        extras.push({kind: 'value', label: 'Credits', value: 'Unlimited'});
    else if (Number.isFinite(num(u.credits)))
        extras.push({kind: 'value', label: 'Credits', value: fmtCount(num(u.credits))});
    if (Number.isSafeInteger(u.reset_credits) && u.reset_credits > 0)
        extras.push({kind: 'value', label: 'Available resets', value: fmtCount(u.reset_credits)});
    return {
        error: null,
        windows,
        omittedWindows,
        worstWindow,
        extras,
        ...limitNotice(u),
        incomplete: unfinished,
    };
}

export function tokensModel(
    key,
    t,
    allowStale = true,
    accountId = null,
    unfinished = false,
    snapshotDay = null,
    midnight = localMidnight(),
) {
    if (!t || typeof t !== 'object')
        return null;
    // Codex tokens are whole-account totals: never display them when signed out or mismatched.
    if (key === 'codex' && (!allowStale || !accountMatches(t, accountId)))
        return null;

    let staleAt = null;
    if (t.error) {
        if (!allowStale)
            return null;
        const s = t.stale;
        if (!s || typeof s !== 'object' || (key === 'codex' && !accountMatches(s, accountId, {requireTag: true})))
            return null;
        const at = num(s.fetched_at);
        const staleDay = parseCollectionDay(s.collection_day ?? s.day);
        staleAt = (Number.isFinite(at) && GLib.DateTime.new_from_unix_local(at)?.format('%H:%M')) || 'earlier';
        const stalePrevDay = (Number.isFinite(staleDay) && staleDay < midnight) ||
            (Number.isFinite(at) && at < midnight);
        t = stalePrevDay ? {...s, today: null} : s;
    }
    // Midnight rollover protection (R3-11, R4-10, R5-09): parse both civil-date strings ("YYYY-MM-DD")
    // and numeric timestamps for collection_day / day / collected_at / fetched_at / snapshotDay.
    const partDay = parseCollectionDay(t.collection_day ?? t.day);
    const partCollectedAt = num(t.collected_at);
    const itemAt = num(t.fetched_at);
    const snapAt = parseCollectionDay(snapshotDay);
    const prevDay = (Number.isFinite(partDay) && partDay < midnight) ||
        (Number.isFinite(partCollectedAt) && partCollectedAt < midnight) ||
        (Number.isFinite(itemAt) && itemAt < midnight) ||
        (Number.isFinite(snapAt) && snapAt < midnight);

    if (key === 'claude' || key === 'gemini') {
        if (prevDay)
            return null;
        const total = num(t.today_total);
        if (!Number.isFinite(total))
            return null;
        const out = num(t.today_output);
        // Cache creation is billed input, not a cache hit. Older snapshots
        // combine writes and reads and cannot establish the hit share.
        const reads = num(t.today_cache_read);
        const cached = total > 0 && reads >= 0 && reads <= total ? reads / total * 100 : NaN;
        const share = !Number.isFinite(cached) ? '–'
            : cached === 100 ? '100%'
            : cached > 99.9 ? '>99.9%'
            : cached > 0 && cached < 0.1 ? '<0.1%'
            : `${cached.toFixed(1)}%`;
        return {
            title: 'Tokens today',
            aside: unfinished ? 'saved · incomplete' : 'this computer',
            staleAt: unfinished ? 'incomplete' : null,
            incomplete: unfinished,
            tiles: [
                {value: fmtTokens(total), caption: 'total'},
                {value: fmtTokens(out), caption: 'output'},
                {value: share, caption: 'from cache'},
            ],
        };
    }
    const today = prevDay ? NaN : num(t.today);
    const week = num(t.last_7_days);
    const lifetime = num(t.lifetime);
    if (![today, week, lifetime].some(Number.isFinite))
        return null;
    const days = num(t.reported_days);
    const partial = Number.isInteger(days) && days >= 0 && days < 7;
    const noReport = !prevDay && !Number.isFinite(today) && partial && !staleAt && !unfinished;
    const avg = !partial && week > 0 ? week / 7 : NaN;
    const ratio = today > 0 && avg > 0 ? today / avg : NaN;
    return {
        title: 'Tokens',
        aside: staleAt ? `saved ${staleAt}` : unfinished ? 'saved · incomplete' : 'whole account',
        staleAt: staleAt ?? (unfinished ? 'incomplete' : null),
        incomplete: unfinished,
        tiles: [
            {value: noReport ? 'No report' : fmtTokens(today), caption: Number.isFinite(ratio) ? `today · ${ratio.toFixed(1)}× avg` : 'today'},
            {value: fmtTokens(week), caption: partial ? `${days} of 7 days` : 'last 7 days'},
            {value: fmtTokens(lifetime), caption: 'lifetime'},
        ],
    };
}

export function buildModel(key, d, pending = new Set(), unfinished = new Set(), opts = null) {
    const accountPending = pending.has(`${key}.account`);
    const usagePending = pending.has(`${key}.usage`);
    const tokensPending = pending.has(`${key}.tokens`);
    const usageUnfinished = unfinished.has(`${key}.usage`);
    const tokensUnfinished = unfinished.has(`${key}.tokens`);

    const account = accountModel(key, d.account, accountPending);
    // R13-06: Invalid identity (oversized/BiDi/control/whitespace account_id) fails closed with `{invalid: true}`
    // so buildModel NEVER falls back to email-only stale plan, limits, or tokens!
    const matchTarget = account.isApiKey
        ? '__apikey__'
        : account.identityInvalid
            ? {invalid: true}
            : (account.loggedIn ? {accountId: account.accountId ?? null, email: account.accountEmail ?? null} : null);
    const allowStale = account.state === 'signed_in' && !account.identityInvalid;
    // Never derive plan from pending, API-key, invalid-identity, or mismatched-account usage data.
    if (allowStale && !account.plan && !accountPending && !usagePending) {
        const u = d.usage;
        const uPlan = u && accountMatches(u, matchTarget)
            ? (u.plan ?? (u.stale && accountMatches(u.stale, matchTarget, {requireTag: true}) ? u.stale.plan : null))
            : null;
        if (uPlan)
            account.plan = planName(uPlan);
    }

    const usage = usageModel(d.usage, allowStale, matchTarget, usageUnfinished);
    const tokens = tokensModel(
        key,
        d.tokens,
        allowStale,
        matchTarget,
        tokensUnfinished,
        opts?.snapshotDay ?? null,
        opts?.midnight ?? localMidnight(),
    );
    let usageIssue = null;
    if (account.loading) {
        usageIssue = null;
    } else if (account.unavailable) {
        usageIssue = {level: 'warn', text: 'Account unavailable'};
    } else if (!account.loggedIn) {
        usageIssue = {level: 'bad', text: 'Signed out'};
    } else if (usage.missing && usagePending) {
        usageIssue = null;
    } else if (usage.off) {
        usageIssue = null;
    } else if (usage.error) {
        usageIssue = {level: 'warn', text: 'Limits unavailable'};
    } else if (usage.staleAt) {
        usageIssue = {level: 'warn', text: `Limits from ${usage.staleAt}`};
    } else if (usage.incomplete) {
        usageIssue = {level: 'warn', text: 'Limits incomplete'};
    } else if (usage.limitReached) {
        usageIssue = {level: 'bad', text: usage.limitTitle};
    } else if (usage.worstWindow || usage.windows.length) {
        const top = usage.worstWindow ?? usage.windows.reduce((a, b) => (b.pct > a.pct ? b : a));
        const lv = pctLevel(top.pct);
        // A scoped cap can block one Claude model while the rest still work.
        // Keep account-wide warnings (including any omitted limits) intact.
        const general = key === 'claude' && top.label.startsWith('Weekly · ') && !usage.omittedWindows
            ? usage.windows.filter(w => w.label === 'Weekly' || w.label === '5-hour')
                .reduce((a, b) => !a || b.pct > a.pct ? b : a, null)
            : null;
        if (general && general.pct < 100 && top.pct >= 100) {
            usageIssue = {
                level: pctLevel(general.pct) === 'bad' ? 'bad' : 'warn',
                text: `${general.label} at ${displayPct(general.pct)}% · ${top.label.slice('Weekly · '.length)} at 100%`,
            };
        } else if (lv !== 'ok') {
            usageIssue = {
                level: lv,
                text: top.omitted
                    ? (top.pct >= 100 ? 'Limit reached' : `Near limit (${displayPct(top.pct)}%)`)
                    : (top.pct >= 100 ? `${top.label} limit reached` : `${top.label} at ${displayPct(top.pct)}%`),
            };
        }
    }

    const checking = account.loading || usagePending;
    const level = usageIssue?.level ?? (checking ? 'idle' : 'ok');
    const top = usage.worstWindow;
    const summary = usageIssue?.text ?? (checking ? 'Checking usage…'
        : usage.off ? 'Live limits off'
        : top ? [top.label, 'at', displayPct(top.pct) + '%'].join(' ')
        : 'No active limits reported');
    return {key, account, usage, tokens, level, summary, tokensPending};
}
