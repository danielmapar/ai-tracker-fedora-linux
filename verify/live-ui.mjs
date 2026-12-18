// Read the live check's final frame over a private pipe. Keep account and usage data out of logs.
import GLib from 'gi://GLib';
import {fmtCount, fmtTokens, planName} from '../extension/ai-tracker@danielmapar/lib/format.js';
import {buildModel, geminiPoolGroups} from '../extension/ai-tracker@danielmapar/lib/model.js';
import {rexModel} from '../extension/ai-tracker@danielmapar/lib/rexModel.js';

const frame = JSON.parse(new TextDecoder().decode(GLib.file_get_contents('/dev/stdin')[1]));
function check(ok, field) {
    if (!ok)
        throw new Error('Live view mismatch in ' + field);
}

for (const key of ['claude', 'codex', 'gemini']) {
    const source = frame[key];
    const {account, usage, tokens} = buildModel(key, source);
    check(account.loggedIn && !account.identityInvalid && account.title === source.account.email, key + ' login');
    check(account.plan === planName(source.account.plan ?? source.usage.plan), key + ' plan');
    if (key === 'claude' && source.usage.error?.includes('rate-limit')) {
        check(usage.error && !usage.windows.length && !usage.staleAt, 'Claude throttling without cache');
    } else if (!source.usage.off) {
        check(!usage.error && !usage.staleAt && !usage.incomplete, key + ' freshness');
        check(usage.windows.length === source.usage.windows.length &&
            usage.omittedWindows === (source.usage.omitted_windows ?? 0), key + ' quota count');
        for (const [i, w] of source.usage.windows.entries()) {
            const x = usage.windows[i];
            check(x.label === w.label && x.pct === w.pct && x.resets_at === w.resets_at, key + ' quota and reset');
        }
        const groups = key === 'gemini' && geminiPoolGroups(usage.windows);
        if (groups)
            check(groups.flatMap(g => g.items).length === usage.windows.length, 'AGY pool grouping');
        const credit = usage.extras.find(x => x.label === 'Credits');
        const balance = source.usage.credits;
        const expected = balance === 'unlimited' ? 'Unlimited' : balance == null ? undefined : fmtCount(Number(balance));
        check(credit?.value === expected, key + ' credit balance');
        const resets = usage.extras.find(x => x.label === 'Available resets');
        const count = source.usage.reset_credits;
        check(resets?.value === (count > 0 ? fmtCount(count) : undefined), key + ' available resets');
        const blocked = source.usage.limit_reached || source.usage.ordinary_usage_allowed === false ||
            source.usage.spend_control_reached === true;
        check(Boolean(usage.limitReached) === Boolean(blocked), key + ' blocked state');
        const extra = source.usage.extra_usage?.pct;
        check(usage.extras.find(x => x.kind === 'bar')?.pct === (extra ?? undefined), key + ' extra usage');
    }
    const t = source.tokens;
    const tiles = tokens?.tiles;
    if (key === 'codex') {
        if (t.today === null && t.last_7_days === null && t.lifetime === null) {
            check(!tiles, 'Codex missing totals');
            continue;
        }
        check(tiles?.[0].value === (t.today === null ? 'No report' : fmtTokens(t.today)), 'Codex today');
        check(tiles[1].value === fmtTokens(t.last_7_days) && tiles[2].value === fmtTokens(t.lifetime),
            'Codex week and lifetime');
        if (t.reported_days < 7) {
            check(tiles[1].caption === t.reported_days + ' of 7 days', 'Codex partial week');
            check(!tiles[0].caption.includes('avg'), 'Codex partial average');
        }
    } else {
        check(tiles?.[0].value === fmtTokens(t.today_total) && tiles[1].value === fmtTokens(t.today_output),
            key + ' local totals');
        if (t.today_total) {
            const value = Number.parseFloat(tiles[2].value.replace(/^[<>]/, ''));
            check(Math.abs(value - 100 * t.today_cache_read / t.today_total) <= 0.1, key + ' cache share');
        } else {
            check(tiles[2].value === '–', key + ' empty day');
        }
    }
}
if (frame.rex?.installed) {
    const rex = rexModel(frame.rex);
    check(rex.state === frame.rex.state && rex.sessions === frame.rex.sessions &&
        rex.terminals === frame.rex.terminals, 'Rex status and counts');
    for (const [tool, count] of Object.entries(frame.rex.by_tool ?? {}))
        check(rex.byTool[tool] === count, 'Rex tool count');
}
