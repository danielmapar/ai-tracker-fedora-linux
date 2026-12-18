// Plan-limits card, quota rings, pool groups, notices, and section headers.

import Clutter from 'gi://Clutter';
import Pango from 'gi://Pango';
import St from 'gi://St';

import {TAB_BY_KEY, pctLevel} from './constants.js';
import {clamp, fmtClock, fmtCount, nowS} from './format.js';
import {
    MAX_WINDOWS_PER_PROVIDER, apiKeyLimitsDetail, displayPct, geminiPoolGroups, paceInfo, paceText, resetText,
} from './model.js';
import {
    ALIGN, AuBar, AuRing, add, blank, hbox, homogeneous, label, setLevel, setText, vbox, wrapped,
} from './widgets.js';

export function buildNotice(iconName, title, text, level) {
    const n = hbox(`au-notice au-level-${level}`, {x_expand: true});
    const body = vbox('au-notice-body', {x_expand: true, y_align: ALIGN.CENTER});
    add(body, label(title, 'au-notice-title'), text ? wrapped(text, 'au-notice-text') : null);
    return add(n, new St.Icon({icon_name: iconName, style_class: 'au-notice-icon', y_align: ALIGN.START}), body);
}

export function buildSection(title, aside, loading = false, stale = false) {
    const sec = vbox('au-section', {x_expand: true});
    const head = hbox('au-section-head', {x_expand: true});
    const asideClass = stale ? 'au-section-aside au-section-stale' : 'au-section-aside';
    add(head, label(title, 'au-section-title', {x_expand: true}),
        loading ? label('updating…', 'au-section-aside au-section-busy') : aside ? label(aside, asideClass) : null);
    sec.add_child(head);
    return sec;
}

export function buildSkeletonGauges(card) {
    const rings = homogeneous(hbox('au-gauge-row', {x_expand: true}));
    for (let i = 0; i < 2; i++) {
        rings.add_child(add(vbox('au-gauge-col', {x_expand: true}),
            new AuRing({style_class: 'au-ring au-ring-lg au-skel-ring', x_align: ALIGN.CENTER}),
            blank('au-skel au-skel-line-xs', {x_align: ALIGN.CENTER})));
    }
    card.add_child(rings);
}

function buildRing(host, w, sizeClass, from, displayLabel) {
    const lv = w.pct >= 100 ? 'bad' : pctLevel(w.pct);
    const target = clamp(w.pct, 0, 100);
    const ring = new AuRing({
        style_class: `au-ring ${sizeClass} au-level-${lv}`, target,
        pace: paceInfo(w, nowS())?.elapsed ?? null,
    });
    const rounded = displayPct(w.pct);
    const wide = rounded >= 100 ? ' au-ring-pct-wide' : '';
    // Authoritative numeric percentage is shown immediately; only the decorative arc animates.
    const pct = label(`${rounded}%`, `au-ring-pct${wide}`, {x_align: ALIGN.CENTER});
    const unit = label(w.pct >= 100 ? 'limit' : 'used', 'au-ring-unit', {x_align: ALIGN.CENTER});
    const center = add(vbox('au-ring-center', {x_align: ALIGN.CENTER, y_align: ALIGN.CENTER}), pct, unit);
    const stack = new St.Widget({
        layout_manager: new Clutter.BinLayout(),
        style_class: `au-ring-stack ${sizeClass}-stack au-level-${lv}`,
        x_align: ALIGN.CENTER, y_align: ALIGN.CENTER,
        accessible_name: `${displayLabel}: ${rounded}% ${w.pct >= 100 ? 'limit reached' : 'used'}`,
    });
    add(stack, ring, center);
    host._rings?.push({ring, from});
    host._live(now => {
        ring.pace = paceInfo(w, now)?.elapsed ?? null;
    });
    return stack;
}

function buildLevelTag(w) {
    if (w.pct >= 100)
        return label('Limit reached', 'au-tag au-level-bad');
    const lv = pctLevel(w.pct);
    if (lv === 'ok')
        return null;
    return label(lv === 'bad' ? 'Near limit' : 'Running high', `au-tag au-level-${lv}`);
}

function buildHeroGauge(host, w, from, displayLabel = w.label, sizeClass = 'au-ring-xl') {
    const compact = sizeClass !== 'au-ring-xl';
    const row = hbox(compact ? 'au-gauge-hero au-gauge-hero-sm' : 'au-gauge-hero', {x_expand: true});
    const info = vbox('au-gauge-info', {x_expand: true, y_align: ALIGN.CENTER});
    const title = add(hbox('au-gauge-title'), label(displayLabel, 'au-gauge-label'), buildLevelTag(w));
    const reset = label('', 'au-gauge-reset');
    const when = label('', 'au-gauge-when');
    const pace = label('', 'au-gauge-pace');
    host._live(now => {
        const p = paceInfo(w, now);
        setText(reset, resetText(w, now));
        const whenStr = [
            w.resets_at ? fmtClock(w.resets_at) : null,
            p ? `${Math.round(p.elapsed * 100)}% of window elapsed` : null,
        ].filter(Boolean).join(' · ');
        setText(when, whenStr);
        when.visible = whenStr !== '';
        const pt = paceText(w, p);
        pace.visible = pt !== null;
        if (pt) {
            setText(pace, pt.text);
            setLevel(pace, pt.level);
        }
    });
    add(info, title, reset, when, pace);
    return add(row, buildRing(host, w, sizeClass, from, displayLabel), info);
}

function centeredCaption(text, cls) {
    const l = label(text, cls, {x_align: ALIGN.CENTER});
    l.clutter_text.line_wrap = true;
    l.clutter_text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
    l.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
    l.clutter_text.line_alignment = Pango.Alignment.CENTER;
    return l;
}

function buildColumnGauge(host, w, size, from, displayLabel = w.label) {
    const col = vbox('au-gauge-col', {x_expand: true});
    // R6-10: Split long compound captions (e.g. "Weekly · gpt-5-codex-mini") into two tidy centered
    // lines (cadence + model) with zero ellipsis so 2x HiDPI with scrollbar inset never truncates.
    const dotIdx = displayLabel.indexOf(' · ');
    let name;
    let modelSub = null;
    if (dotIdx > 0 && displayLabel.length > 18) {
        name = centeredCaption(displayLabel.slice(0, dotIdx), 'au-gauge-label au-gauge-label-sm');
        modelSub = centeredCaption(displayLabel.slice(dotIdx + 3), 'au-gauge-model-sm');
    } else {
        name = centeredCaption(displayLabel, 'au-gauge-label au-gauge-label-sm');
    }
    const reset = label('', 'au-gauge-reset-sm', {x_align: ALIGN.CENTER});
    const extra = label('', 'au-gauge-pace-sm', {x_align: ALIGN.CENTER});
    host._live(now => {
        const text = resetText(w, now)
            .replace(/^Resets in /, 'resets in ')
            .replace(/^Window not started$/, 'not started');
        setText(reset, text);
        const tag = w.pct >= 100 ? {level: 'bad', short: 'limit reached'} : paceText(w, paceInfo(w, now));
        const show = tag !== null && tag.level !== 'ok';
        extra.visible = show;
        if (show) {
            setText(extra, tag.short);
            setLevel(extra, tag.level);
        }
    });
    return add(col, buildRing(host, w, size, from, displayLabel), name, modelSub, reset, extra);
}

function buildGaugeGrid(host, items, size, fromOf) {
    const perRow = items.length === 4 ? 2 : Math.min(3, items.length);
    const grid = vbox('au-gauge-grid', {x_expand: true});
    for (let i = 0; i < items.length; i += perRow) {
        const row = homogeneous(hbox('au-gauge-row', {x_expand: true}));
        const slice = items.slice(i, i + perRow);
        for (const {w, displayLabel} of slice)
            row.add_child(buildColumnGauge(host, w, size, fromOf(w), displayLabel));
        for (let k = slice.length; k < perRow; k++)
            row.add_child(blank('', {x_expand: true}));
        grid.add_child(row);
    }
    return grid;
}

function buildPoolGroup(host, g, fromOf) {
    const box = vbox(`au-pool-group au-pool-${g.key}`, {x_expand: true});
    const icons = hbox('au-pool-icons', {y_align: ALIGN.CENTER});
    for (const ic of g.icons) {
        icons.add_child(new St.Icon({
            gicon: host._icons[ic.key],
            style_class: `au-pool-icon ${ic.cls}`,
            fallback_icon_name: TAB_BY_KEY[ic.key].fallbackIcons[0],
        }));
    }
    const head = add(hbox('au-pool-head', {x_expand: true, y_align: ALIGN.CENTER}),
        icons,
        label(g.title, 'au-pool-title', {x_expand: true, y_align: ALIGN.CENTER}),
        label(g.subtitle, 'au-pool-sub', {y_align: ALIGN.CENTER}));
    box.add_child(head);
    if (g.items.length === 1) {
        const {w, displayLabel} = g.items[0];
        box.add_child(buildHeroGauge(host, w, fromOf(w), displayLabel, 'au-ring-md'));
    } else {
        box.add_child(buildGaugeGrid(host, g.items, 'au-ring-md', fromOf));
    }
    return box;
}

function buildGauges(host, card, windows, tab, reason) {
    // R13-10: Defense-in-depth cap at MAX_WINDOWS_PER_PROVIDER even if caller bypasses usageModel.
    const capped = windows.slice(0, MAX_WINDOWS_PER_PROVIDER);
    const prev = host._prevPct[tab.key];
    const fromOf = w => {
        if (reason === 'data' || reason === 'patch')
            return prev.get(w.label) ?? clamp(w.pct, 0, 100);
        return clamp(w.pct, 0, 100);
    };
    const pools = tab.key === 'gemini' ? geminiPoolGroups(capped) : null;
    if (pools) {
        card.add_style_class_name('au-limits-grouped');
        for (const g of pools)
            card.add_child(buildPoolGroup(host, g, fromOf));
        return;
    }
    if (capped.length === 1) {
        card.add_child(buildHeroGauge(host, capped[0], fromOf(capped[0])));
        return;
    }
    const size = capped.length <= 2 || capped.length === 4 ? 'au-ring-lg' : 'au-ring-md';
    card.add_child(buildGaugeGrid(host, capped.map(w => ({w, displayLabel: w.label})), size, fromOf));
}

function buildExtraRow(x) {
    const row = hbox('au-extra', {x_expand: true});
    row.add_child(label(x.label, 'au-extra-label', {x_expand: x.kind !== 'bar'}));
    if (x.kind === 'bar') {
        row.add_child(new AuBar({
            style_class: `au-bar au-level-${pctLevel(x.pct)}`, pct: x.pct, x_expand: true, y_align: ALIGN.CENTER,
        }));
    }
    row.add_child(label(x.value, 'au-extra-value'));
    return row;
}

export function buildLimits(host, m, tab, reason) {
    const parts = [`${tab.key}.usage`];
    const loading = parts.some(p => host._pending.has(p));
    const u = m.usage;
    const incomplete = Boolean(u.incomplete && !loading);
    const scope = m.accountUsage ? 'all devices' : null;
    const sec = buildSection('Plan limits', incomplete ? 'saved · incomplete' : scope, loading, incomplete);
    const card = vbox('au-card au-limits', {x_expand: true});
    host._pendingFx(card, parts);

    if (m.account.loading || (loading && u.missing)) {
        buildSkeletonGauges(card);
    } else if (u.off) {
        const offNote = tab.key === 'gemini'
            ? 'Live quota checks are turned off in ~/.config/ai-tracker/config.json ("gemini_live_limits": false).'
            : 'They need your Claude Code login, which Anthropic reserves for its own apps. To turn ' +
              'them on anyway, add "claude_live_limits": true to ~/.config/ai-tracker/config.json.';
        card.add_child(buildNotice('dialog-information-symbolic', 'Live limits are off', offNote, 'idle'));
    } else if (m.account.unavailable) {
        card.add_child(buildNotice('dialog-warning-symbolic', 'Account status unavailable', m.account.meta, 'warn'));
    } else if (!m.account.loggedIn) {
        // Always show account sign-in guidance when signed out — never unrelated quota errors.
        card.add_child(buildNotice('system-lock-screen-symbolic', 'Signed out', m.account.meta, 'bad'));
    } else if (u.error) {
        card.add_child(buildNotice('dialog-warning-symbolic', 'Limits unavailable', u.error, 'warn'));
    } else if (m.account.state === 'external') {
        card.add_child(buildNotice('dialog-information-symbolic', 'No ChatGPT subscription data',
            apiKeyLimitsDetail(tab.key), 'idle'));
    } else if (m.account.isApiKey && !u.windows.length) {
        // R7-08 & R8-08: Collector makes no quota request for API-key auth; render provider-specific notice.
        card.add_child(buildNotice('dialog-information-symbolic', 'Limits unavailable for API keys',
            apiKeyLimitsDetail(tab.key), 'idle'));
    } else if (!u.windows.length && !u.limitReached) {
        card.add_child(buildNotice('object-select-symbolic', 'No active limit windows',
            'Nothing is counting toward a limit right now.', 'idle'));
    } else {
        if (u.staleAt) {
            card.add_child(buildNotice('dialog-warning-symbolic', `Saved numbers from ${u.staleAt}`,
                u.staleNote, 'warn'));
        }
        if (u.windows.length)
            buildGauges(host, card, u.windows, tab, reason);
        if (u.omittedWindows > 0) {
            card.add_child(label(
                `+${fmtCount(u.omittedWindows)} more`,
                'au-muted au-omitted-windows',
                {x_align: ALIGN.CENTER},
            ));
        }
    }

    if (m.account.loggedIn && !u.off && !(loading && u.missing)) {
        if (u.limitReached) {
            card.add_child(buildNotice('dialog-error-symbolic', u.limitTitle, u.limitDetail, 'bad'));
        }
        for (const x of u.extras)
            card.add_child(buildExtraRow(x));
    }
    sec.add_child(card);
    return sec;
}
