// Provider sections (banner, account, tokens, remote rows), action buttons, skeleton, fatal error.

import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';

import {CHIP_TEXT} from './constants.js';
import {buildLimits, buildNotice, buildSection, buildSkeletonGauges} from './gauges.js';
import {rexConfirmFor} from './rexModel.js';
import {
    ALIGN, AuTimeline, add, blank, hbox, homogeneous, label, setText, vbox, wrapped,
} from './widgets.js';
import {claudeRestartConfirmFor} from './workersModel.js';

export {buildLimits, buildNotice, buildSection};

export const CONFIRM_MS = 4000;

export function buildBanner(m) {
    const b = hbox(`au-banner au-level-${m.level}`, {x_expand: true});
    const text = wrapped(m.summary, 'au-banner-text');
    add(b, blank('au-banner-dot', {y_align: ALIGN.CENTER}), text);
    if (m.remote.rows.length) {
        const pips = hbox('au-pips', {y_align: ALIGN.CENTER});
        for (const r of m.remote.rows)
            pips.add_child(blank(`au-pip au-level-${r.level}`, {y_align: ALIGN.CENTER}));
        b.add_child(pips);
    }
    return b;
}

export function buildAccount(host, m, tab) {
    const a = m.account;
    const row = hbox('au-account', {x_expand: true});
    host._pendingFx(row, [`${tab.key}.account`]);
    const avatar = new St.Bin({
        style_class: a.loggedIn ? 'au-avatar' : 'au-avatar au-avatar-off', y_align: ALIGN.CENTER,
        child: new St.Icon({
            gicon: host._icons[tab.key], style_class: 'au-avatar-icon',
            fallback_icon_name: tab.fallbackIcons[0],
        }),
    });
    const text = vbox('au-account-text', {x_expand: true, y_align: ALIGN.CENTER});
    const name = label(a.title, 'au-account-name');
    name.clutter_text.ellipsize = Pango.EllipsizeMode.MIDDLE;
    const meta = hbox('au-account-meta');
    if (a.plan)
        meta.add_child(label(a.plan, 'au-plan'));
    if (a.meta) {
        meta.add_child(a.unavailable
            ? wrapped(a.meta, 'au-account-sub')
            : label(a.meta, 'au-account-sub', {x_expand: true}));
    }
    add(text, name, meta.get_n_children() ? meta : null);

    // Explicit observation state: never show Switch or Log in while account lookup is pending/failed,
    // or when API-key configuration controls authentication instead of OAuth (R6-05).
    if (a.loading || a.unavailable || a.canSwitch === false)
        return add(row, avatar, text);

    const baseAccName = a.loggedIn ? `Switch ${tab.name} account` : `Log in to ${tab.name}`;
    const button = new St.Button({
        label: a.loggedIn ? 'Switch…' : 'Log in…',
        style_class: a.loggedIn ? 'au-button' : 'au-button au-button-accent',
        can_focus: true, y_align: ALIGN.CENTER,
        accessible_name: baseAccName,
    });
    button._auFocusId = 'account-action';
    if (!a.loggedIn) {
        button.connect('clicked', () => host._openTerminal([host._tool(tab.tool), ...tab.login]));
        return add(row, avatar, text, button);
    }

    const warning = wrapped(`${tab.switchWarning} Click Confirm to go ahead.`, 'au-account-warning');
    warning.visible = false;
    let armedId = 0;
    const disarm = () => {
        host._armed.delete(disarm);
        if (armedId)
            GLib.source_remove(armedId);
        armedId = 0;
        button.label = 'Switch…';
        button.accessible_name = baseAccName;
        button.remove_style_class_name('au-button-armed');
        warning.visible = false;
    };
    button.connect('clicked', () => {
        if (!armedId) {
            host._disarmGroup('account');
            host._armed.set(disarm, 'account');
            button.label = 'Confirm';
            button.accessible_name = `Confirm switching ${tab.name} account: ${tab.switchWarning}`;
            button.add_style_class_name('au-button-armed');
            warning.visible = true;
            armedId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, CONFIRM_MS, () => {
                armedId = 0;
                disarm();
                return GLib.SOURCE_REMOVE;
            });
            return;
        }
        disarm();
        host._switchAccount(tab);
    });
    button.connect('destroy', () => {
        host._armed.delete(disarm);
        if (armedId)
            GLib.source_remove(armedId);
        armedId = 0;
    });
    return add(vbox('au-account-box', {x_expand: true}), add(row, avatar, text, button), warning);
}

export function buildTokens(host, m) {
    const t = m.tokens;
    const parts = [`${m.key}.tokens`];
    const loading = parts.some(p => host._pending.has(p));
    const sec = buildSection(t?.title ?? 'Tokens', t?.aside, loading, Boolean(t?.staleAt));
    const tiles = homogeneous(hbox('au-tiles', {x_expand: true}));
    if (!t && loading) {
        for (let i = 0; i < 3; i++)
            tiles.add_child(blank('au-skel au-skel-tile', {x_expand: true}));
        sec.add_child(tiles);
        return sec;
    }
    if (!t) {
        sec.add_child(label('Token stats are not available right now.', 'au-muted'));
        return sec;
    }
    host._pendingFx(tiles, parts);
    for (const tile of t.tiles) {
        tiles.add_child(add(vbox('au-tile', {x_expand: true}),
            label(tile.value, 'au-tile-value'),
            label(tile.caption, 'au-tile-caption')));
    }
    sec.add_child(tiles);
    return sec;
}

export function buildCopyButton(text, accessibleName = 'Copy link') {
    const icon = new St.Icon({icon_name: 'edit-copy-symbolic', style_class: 'au-link-icon'});
    const b = new St.Button({
        child: icon, style_class: 'au-link au-link-copy', can_focus: true, accessible_name: accessibleName,
    });
    b._auFocusId = 'link-copy';
    let resetId = 0;
    b.connect('clicked', () => {
        St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, text);
        icon.icon_name = 'object-select-symbolic';
        b.add_style_class_name('au-link-copied');
        if (resetId)
            GLib.source_remove(resetId);
        resetId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 1400, () => {
            resetId = 0;
            icon.icon_name = 'edit-copy-symbolic';
            b.remove_style_class_name('au-link-copied');
            return GLib.SOURCE_REMOVE;
        });
    });
    b.connect('destroy', () => {
        if (resetId)
            GLib.source_remove(resetId);
        resetId = 0;
    });
    return b;
}

function buildHistory(host, h) {
    const box = vbox('au-history', {x_expand: true});
    const text = wrapped('', 'au-history-text');
    const strip = new AuTimeline({
        style_class: 'au-timeline', x_expand: true, start: host._localMidnight(), up: h.up, marks: h.marks,
    });
    const axis = add(hbox('au-timeline-axis', {x_expand: true}),
        label('00:00', 'au-timeline-tick', {x_expand: true}), label('now', 'au-timeline-tick'));
    add(box, text, strip, axis);
    host._live(now => {
        setText(text, h.text(now));
        strip.tick(now);
    });
    host._pendingFx(box, h.parts);
    return box;
}

// Fix/control button with click-time confirmation policy for both Rex and Claude restarts.
export function buildActionButton(host, a, opts = {}) {
    const busyId = opts.busyId ?? host._actionBusy;
    const disabled = opts.disabled ?? Boolean(host._actionBusy);
    const running = busyId === a.id;
    const group = opts.group ?? 'provider';
    let lbl = null;
    let b;
    if (opts.icon) {
        const icon = new St.Icon({icon_name: opts.icon, style_class: 'au-rex-btn-icon', y_align: ALIGN.CENTER});
        lbl = label(running ? 'Working…' : a.label, 'au-rex-btn-label', {y_align: ALIGN.CENTER});
        b = new St.Button({
            child: add(hbox('au-rex-btn-inner', {x_align: ALIGN.CENTER}), icon, lbl),
            style_class: opts.styleClass ?? 'au-rex-btn',
            can_focus: true, reactive: !disabled, accessible_name: a.label,
        });
    } else {
        b = new St.Button({
            label: running ? 'Working…' : a.label,
            style_class: opts.styleClass ?? 'au-row-action',
            can_focus: true, x_align: ALIGN.START, reactive: !disabled, accessible_name: a.label,
        });
    }
    b._auFocusId = `action:${a.id}`;
    if (disabled)
        b.add_style_pseudo_class('insensitive');
    const setBtnText = s => (lbl ? setText(lbl, s) : (b.label = s));
    let armedId = 0;
    const disarm = () => {
        host._armed.delete(disarm);
        if (armedId)
            GLib.source_remove(armedId);
        armedId = 0;
        setBtnText(a.label);
        b.accessible_name = a.label;
        b.remove_style_class_name('au-row-action-armed');
        if (opts.armNote) {
            opts.armNote.visible = false;
            if (group === 'rex')
                host._scheduleFitViewport();
        }
    };
    b.connect('clicked', () => {
        if (host._actionBusy || (group === 'rex' && host._rexSettling))
            return;
        if (a.refreshOnly) {
            disarm();
            host._refresh();
            return;
        }
        let confirmText = a.confirm ?? null;
        let confirmNote = a.confirmNote ?? null;
        if (group === 'rex') {
            const rexConfirm = rexConfirmFor(host._rexModel, a, host._isRexStale());
            confirmText = rexConfirm?.label ?? null;
            confirmNote = rexConfirm?.note ?? null;
        } else if (a.confirmKind === 'claude-restart') {
            confirmText = claudeRestartConfirmFor(a.serverSnapshot, host._isProviderStale());
        }
        if (confirmText && !armedId) {
            host._disarmGroup(group);
            host._armed.set(disarm, group);
            setBtnText(confirmText);
            b.accessible_name = confirmNote ? `${a.label}: ${confirmText}. ${confirmNote}` : `${a.label}: ${confirmText}`;
            b.add_style_class_name('au-row-action-armed');
            if (opts.armNote && confirmNote) {
                setText(opts.armNote, confirmNote);
                opts.armNote.visible = true;
                if (group === 'rex')
                    host._scheduleFitViewport();
            }
            armedId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, CONFIRM_MS, () => {
                armedId = 0;
                disarm();
                return GLib.SOURCE_REMOVE;
            });
            return;
        }
        disarm();
        host._runAction(a);
    });
    b.connect('destroy', () => {
        host._armed.delete(disarm);
        if (armedId)
            GLib.source_remove(armedId);
        armedId = 0;
    });
    return b;
}

function buildRowAction(host, a) {
    const button = buildActionButton(host, a);
    const err = host._actionErr?.id === a.id ? host._actionErr.text : null;
    if (!err)
        return button;
    return add(vbox('au-action-box', {x_expand: true}), button, wrapped(err, 'au-action-error'));
}

function buildWorkerRow(host, r) {
    const items = r.items ?? [];
    const tall = items.length || r.hint || r.history || r.action;
    const align = tall ? ALIGN.START : ALIGN.CENTER;
    const row = hbox(`au-row au-level-${r.level}`, {x_expand: true});
    host._pendingFx(row, r.parts);
    const text = vbox('au-row-text', {x_expand: true, y_align: ALIGN.CENTER});
    add(text,
        label(r.name, 'au-row-name'),
        r.detail ? wrapped(r.detail, 'au-row-detail') : null,
        r.hint ? wrapped(r.hint, 'au-row-hint') : null);
    for (const it of items.slice(0, 4))
        text.add_child(wrapped(`• ${it}`, 'au-row-item'));
    if (items.length > 4)
        text.add_child(label(`+ ${items.length - 4} more`, 'au-row-item'));
    if (r.history)
        text.add_child(buildHistory(host, r.history));
    if (r.action)
        text.add_child(buildRowAction(host, r.action));

    // Horizontally centered chip contents inside the uniform min-width pill.
    const chipInner = add(hbox('au-chip-inner', {x_align: ALIGN.CENTER, x_expand: true}),
        blank('au-chip-dot', {y_align: ALIGN.CENTER}),
        label(r.chip ?? CHIP_TEXT[r.level], 'au-chip-label'));
    const chip = add(hbox(`au-chip au-level-${r.level}`, {y_align: align}), chipInner);
    return add(row,
        new St.Icon({icon_name: r.icon, style_class: 'au-row-icon', y_align: align}),
        text, chip);
}

export function buildRemote(host, m) {
    const r = m.remote;
    const healthy = r.rows.filter(x => x.level === 'ok').length;
    const counted = r.rows.filter(x => x.level !== 'idle').length;
    const sec = buildSection('Remote access', counted ? `${healthy} of ${counted} healthy` : null);
    const card = vbox('au-card au-remote', {x_expand: true});
    if (r.unavailable) {
        card.add_child(buildNotice('dialog-warning-symbolic', 'Worker status unavailable',
            'The collector did not report the remote-access workers.', 'warn'));
    }
    for (const row of r.rows)
        card.add_child(buildWorkerRow(host, row));
    if (r.link) {
        const linkLabel = r.linkLabel ?? 'Open environment in browser';
        const inner = add(hbox('au-link-inner', {x_align: ALIGN.CENTER}),
            new St.Icon({icon_name: 'send-to-symbolic', style_class: 'au-link-icon'}),
            label(linkLabel, 'au-link-label'));
        const open = new St.Button({
            child: inner, style_class: 'au-link', can_focus: true, x_expand: true, accessible_name: linkLabel,
        });
        open._auFocusId = 'link-open';
        open.connect('clicked', () => host._openUri(r.link));
        card.add_child(add(hbox('au-link-row', {x_expand: true}), open, buildCopyButton(r.link)));
    }
    sec.add_child(card);
    return sec;
}

export function buildSkeleton(host, box) {
    const sk = vbox('au-skeleton', {x_expand: true});
    const line = cls => blank(`au-skel ${cls}`);
    sk.add_child(blank('au-skel au-skel-banner', {x_expand: true}));

    const acc = hbox('au-account', {x_expand: true});
    add(acc, blank('au-skel au-skel-avatar', {y_align: ALIGN.CENTER}),
        add(vbox('au-skel-lines', {x_expand: true, y_align: ALIGN.CENTER}),
            line('au-skel-line-lg'), line('au-skel-line-sm')),
        blank('au-skel au-skel-button', {y_align: ALIGN.CENTER}));
    sk.add_child(acc);

    const card = vbox('au-card au-limits', {x_expand: true});
    buildSkeletonGauges(card);
    sk.add_child(add(vbox('au-section', {x_expand: true}), line('au-skel-title'), card));

    const tiles = homogeneous(hbox('au-tiles', {x_expand: true}));
    for (let i = 0; i < 3; i++)
        tiles.add_child(blank('au-skel au-skel-tile', {x_expand: true}));
    sk.add_child(add(vbox('au-section', {x_expand: true}), line('au-skel-title'), tiles));

    const remote = vbox('au-card au-remote', {x_expand: true});
    for (let i = 0; i < 3; i++) {
        remote.add_child(add(hbox('au-row', {x_expand: true}),
            blank('au-skel au-skel-dot', {y_align: ALIGN.CENTER}),
            add(vbox('au-skel-lines', {x_expand: true, y_align: ALIGN.CENTER}),
                line('au-skel-line-md'), line('au-skel-line-sm')),
            blank('au-skel au-skel-chip', {y_align: ALIGN.CENTER})));
    }
    sk.add_child(add(vbox('au-section', {x_expand: true}), line('au-skel-title'), remote));
    box.add_child(sk);
    host._skeleton = sk;
}

export function buildFatal(host, box, err) {
    const card = vbox('au-empty', {x_expand: true});
    const retry = new St.Button({
        label: 'Try again', style_class: 'au-button au-button-accent',
        can_focus: true, x_align: ALIGN.CENTER, accessible_name: 'Try again',
    });
    retry.connect('clicked', () => host._refresh());
    add(card,
        new St.Icon({icon_name: 'dialog-warning-symbolic', style_class: 'au-empty-icon', x_align: ALIGN.CENTER}),
        label(err.title, 'au-empty-title', {x_align: ALIGN.CENTER}),
        err.detail ? wrapped(err.detail, 'au-empty-text') : null,
        retry);
    box.add_child(card);
}
