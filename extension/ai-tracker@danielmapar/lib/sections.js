// Provider sections (banner, account, tokens), action buttons, skeleton, fatal error.

import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';

import {buildLimits, buildNotice, buildSection, buildSkeletonGauges} from './gauges.js';
import {rexConfirmFor} from './rexModel.js';
import {
    ALIGN, add, blank, hbox, homogeneous, label, setText, vbox, wrapped,
} from './widgets.js';

export {buildLimits, buildNotice, buildSection};

export const CONFIRM_MS = 4000;

export function buildBanner(m) {
    const b = hbox(`au-banner au-level-${m.level}`, {x_expand: true});
    const text = wrapped(m.summary, 'au-banner-text');
    add(b, blank('au-banner-dot', {y_align: ALIGN.CENTER}), text);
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
    if (m.key !== 'codex') {
        if (!m.accountUsage)
            return vbox('au-section', {visible: false});
        return wrapped('This usage report doesn’t include daily token totals.', 'au-muted');
    }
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

export function buildActionButton(host, a, opts = {}) {
    const busyId = opts.busyId ?? host._actionBusy;
    const disabled = opts.disabled ?? Boolean(host._actionBusy);
    const running = busyId === a.id;
    const icon = new St.Icon({icon_name: opts.icon, style_class: 'au-rex-btn-icon', y_align: ALIGN.CENTER});
    const lbl = label(running ? 'Working…' : a.label, 'au-rex-btn-label', {y_align: ALIGN.CENTER});
    const b = new St.Button({
        child: add(hbox('au-rex-btn-inner', {x_align: ALIGN.CENTER}), icon, lbl),
        style_class: opts.styleClass ?? 'au-rex-btn',
        can_focus: true, reactive: !disabled, accessible_name: a.label,
    });
    b._auFocusId = `action:${a.id}`;
    if (disabled)
        b.add_style_pseudo_class('insensitive');
    const setBtnText = s => setText(lbl, s);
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
            host._scheduleFitViewport();
        }
    };
    b.connect('clicked', () => {
        if (host._actionBusy || host._rexSettling)
            return;
        const rexConfirm = rexConfirmFor(host._rexModel, a, host._isRexStale());
        const confirmText = rexConfirm?.label ?? null;
        const confirmNote = rexConfirm?.note ?? null;
        if (confirmText && !armedId) {
            host._disarmGroup('rex');
            host._armed.set(disarm, 'rex');
            setBtnText(confirmText);
            b.accessible_name = confirmNote ? `${a.label}: ${confirmText}. ${confirmNote}` : `${a.label}: ${confirmText}`;
            b.add_style_class_name('au-row-action-armed');
            if (opts.armNote && confirmNote) {
                setText(opts.armNote, confirmNote);
                opts.armNote.visible = true;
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
