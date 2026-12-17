// Shared Rex terminal server dock renderer and active-tab pill synchronizer.

import Atk from 'gi://Atk';
import Pango from 'gi://Pango';
import St from 'gi://St';

import {fmtDuration, nowS, plural} from './format.js';
import {REX_ICON, TAB_BY_KEY} from './model.js';
import {buildActionButton, buildCopyButton} from './sections.js';
import {ALIGN, EASE_OUT, add, blank, hbox, label, setText, vbox, wrapped} from './widgets.js';

export function syncRexTabPill(host) {
    if (!host._rexTabPill || !host._rexModel)
        return;
    const tab = TAB_BY_KEY[host._tab];
    const count = host._rexModel.byTool?.[host._tab] ?? 0;
    const uncertain = host._rexUncertain();
    const show = !uncertain && !host._rexExpanded && count > 0 && Boolean(tab);
    host._rexTabPill.visible = show;
    if (host._rexToggle) {
        host._rexToggle.accessible_name = uncertain === 'unverified' ? 'Rex: Status unverified'
            : uncertain === 'checking' ? 'Rex: Checking'
            : show ? `${host._rexModel.accessibleName}, ${count} ${tab.name} ${plural(count, 'pane')}`
            : host._rexModel.accessibleName;
    }
    if (!show)
        return;
    const cls = 'au-rex-tool au-rex-tab-pill au-rex-tool-' + host._tab;
    if (host._rexTabPill.style_class !== cls)
        host._rexTabPill.style_class = cls;
    host._rexTabPillIcon.gicon = host._icons[host._tab];
    host._rexTabPillIcon.fallback_icon_name = tab.fallbackIcons[0];
    setText(host._rexTabPillCount, `${count}`);
}

export function renderRexDock(host, animateDrawer = false) {
    const m = host._rexModel;
    if (!m) {
        if (host._rexKey !== null) {
            host._disarmGroup('rex');
            host._rexKey = null;
            host._rexLive = [];
            host._rexButtons.clear();
            host._rexToggle = null;
            host._rexTabPill = null;
            host._rexTabPillIcon = null;
            host._rexTabPillCount = null;
            host._rexHost.destroy_all_children();
            host._rexHost.visible = false;
            host._scheduleFitViewport();
        }
        return;
    }
    const rexErr = host._rexErr;
    const rexBusy = host._actionBusy?.startsWith('rex-') ? host._actionBusy : null;
    const rexOp = rexBusy ?? host._rexSettling?.id ?? null;
    const uncertain = host._rexUncertain(); // null | 'checking' | 'unverified'
    const buttonsDisabled = Boolean(host._actionBusy || host._rexSettling || uncertain);
    const key = JSON.stringify([m, host._rexExpanded, rexBusy, rexOp, uncertain, rexErr, buttonsDisabled]);
    if (key === host._rexKey) {
        syncRexTabPill(host);
        return;
    }

    let focusKey = null;
    const curFocus = global.stage?.get_key_focus?.() ?? null;
    if (curFocus) {
        if (curFocus === host._rexToggle) {
            focusKey = 'toggle';
        } else {
            for (const [id, btn] of host._rexButtons.entries()) {
                if (curFocus === btn) {
                    focusKey = id;
                    break;
                }
            }
        }
    }

    host._disarmGroup('rex');
    host._rexKey = key;
    host._rexLive = [];
    host._rexButtons.clear();
    host._rexHost.destroy_all_children();
    host._rexHost.visible = true;

    const level = uncertain ? 'warn' : m.level;
    const dock = vbox(`au-rex-dock au-level-${level}`, {x_expand: true});
    const busyText = uncertain === 'unverified' ? 'Status unverified'
        : uncertain === 'checking' ? 'Checking…'
        : rexOp === 'rex-start' ? 'Starting…'
        : rexOp === 'rex-restart' ? 'Restarting…'
        : rexOp === 'rex-stop' ? 'Stopping…' : null;
    const summary = label(busyText ?? m.summary, 'au-rex-summary', {x_expand: true});
    summary.clutter_text.ellipsize = Pango.EllipsizeMode.END;
    const pillIcon = new St.Icon({style_class: 'au-rex-tool-icon', y_align: ALIGN.CENTER});
    const pillCount = label('', 'au-rex-tool-count', {y_align: ALIGN.CENTER});
    const tabPill = add(hbox('au-rex-tool au-rex-tab-pill', {y_align: ALIGN.CENTER, visible: false}), pillIcon, pillCount);
    host._rexTabPill = tabPill;
    host._rexTabPillIcon = pillIcon;
    host._rexTabPillCount = pillCount;
    const chev = new St.Icon({
        icon_name: host._rexExpanded ? 'pan-down-symbolic' : 'pan-end-symbolic',
        style_class: 'au-rex-chevron', y_align: ALIGN.CENTER,
    });
    const toggleInner = add(hbox('au-rex-head', {x_expand: true, y_align: ALIGN.CENTER}),
        new St.Icon({gicon: host._icons.rex, style_class: 'au-rex-icon', fallback_icon_name: REX_ICON.fallbackIcons[0], y_align: ALIGN.CENTER}),
        label('Rex', 'au-rex-title', {y_align: ALIGN.CENTER}),
        blank(`au-rex-dot au-level-${level}`, {y_align: ALIGN.CENTER}),
        summary,
        tabPill,
        chev);
    const toggle = new St.Button({
        child: toggleInner,
        style_class: host._rexExpanded ? 'au-rex-toggle au-rex-open' : 'au-rex-toggle',
        x_expand: true, can_focus: true,
        accessible_name: m.accessibleName,
    });
    toggle.add_accessible_state(Atk.StateType.EXPANDABLE);
    if (host._rexExpanded)
        toggle.add_accessible_state(Atk.StateType.EXPANDED);
    toggle.connect('clicked', () => host._toggleRex());
    host._rexToggle = toggle;
    dock.add_child(toggle);
    syncRexTabPill(host);

    if (host._rexExpanded) {
        const drawer = vbox('au-rex-drawer', {x_expand: true});

        if (uncertain) {
            drawer.add_child(wrapped(
                uncertain === 'unverified'
                    ? 'Could not verify current status. Click Refresh to check again.'
                    : 'Checking current Rex status…',
                uncertain === 'unverified' ? 'au-rex-ts-warn' : 'au-rex-note'));
            if (rexErr)
                drawer.add_child(wrapped(rexErr.text, 'au-action-error'));
        } else {
            const showDrawerPanes = m.sessions !== null && m.terminals !== null && m.terminals > m.sessions;
            const hasUp = m.since !== null || showDrawerPanes;
            if (hasUp || m.updatePending) {
                const meta = hbox('au-rex-meta', {x_expand: true, y_align: ALIGN.CENTER});
                if (hasUp) {
                    const up = label('', 'au-rex-meta-text', {x_expand: true});
                    const renderMeta = now => {
                        const parts = [];
                        if (m.since !== null)
                            parts.push(`Up ${fmtDuration(now - m.since)}`);
                        if (showDrawerPanes)
                            parts.push(`${m.terminals} ${plural(m.terminals, 'pane')}`);
                        setText(up, parts.join(' · '));
                    };
                    renderMeta(nowS());
                    host._rexLive.push(renderMeta);
                    meta.add_child(up);
                }
                if (m.updatePending)
                    meta.add_child(label('Update ready', 'au-tag au-level-warn'));
                drawer.add_child(meta);
            }

            if (m.toolEntries.length) {
                const tools = hbox('au-rex-tools', {y_align: ALIGN.CENTER, x_expand: true});
                for (const t of m.toolEntries) {
                    const pill = add(hbox(`au-rex-tool au-rex-tool-${t.key}`, {y_align: ALIGN.CENTER, x_expand: true}),
                        new St.Icon({gicon: host._icons[t.key], style_class: 'au-rex-tool-icon', fallback_icon_name: TAB_BY_KEY[t.key].fallbackIcons[0]}),
                        label(t.name, 'au-rex-tool-name', {x_expand: true}),
                        label(`${t.count}`, 'au-rex-tool-count'));
                    tools.add_child(pill);
                }
                drawer.add_child(tools);
            }
            if (m.note)
                drawer.add_child(wrapped(m.note, 'au-rex-note'));
            if (m.statusHint) {
                const hintText = label(m.statusHint, 'au-rex-hint-text', {x_expand: true});
                hintText.clutter_text.ellipsize = Pango.EllipsizeMode.END;
                const hintBox = add(hbox('au-rex-addr', {x_expand: true, y_align: ALIGN.CENTER}), hintText);
                const copyHint = buildCopyButton(m.statusHint, 'Copy Rex status-socket flag');
                copyHint.add_style_class_name('au-rex-copy');
                host._rexButtons.set('rex-hint-copy', copyHint);
                drawer.add_child(add(hbox('au-rex-addr-row', {x_expand: true}), hintBox, copyHint));
            }

            if (m.httpsUrl && m.httpsHost) {
                const addrText = label(m.httpsHost, 'au-rex-addr-text', {x_expand: true});
                addrText.clutter_text.ellipsize = Pango.EllipsizeMode.MIDDLE;
                const addrBox = add(hbox('au-rex-addr', {x_expand: true, y_align: ALIGN.CENTER}),
                    new St.Icon({icon_name: 'channel-secure-symbolic', style_class: 'au-rex-addr-icon', y_align: ALIGN.CENTER}),
                    addrText);
                const copy = buildCopyButton(m.httpsUrl, 'Copy Rex Tailscale address');
                copy.add_style_class_name('au-rex-copy');
                host._rexButtons.set('rex-copy', copy);
                drawer.add_child(add(hbox('au-rex-addr-row', {x_expand: true}), addrBox, copy));
            } else if (m.tsState === 'needs_login') {
                drawer.add_child(wrapped('Sign in to Tailscale for phone & iPad access.', 'au-rex-ts-warn'));
                if (m.loginUrl) {
                    const loginInner = add(hbox('au-rex-btn-inner', {x_align: ALIGN.CENTER}),
                        new St.Icon({icon_name: 'send-to-symbolic', style_class: 'au-rex-btn-icon', y_align: ALIGN.CENTER}),
                        label('Sign in to Tailscale…', 'au-rex-btn-label', {y_align: ALIGN.CENTER}));
                    const loginBtn = new St.Button({
                        child: loginInner, style_class: 'au-rex-btn au-rex-btn-warn',
                        can_focus: true, x_align: ALIGN.START, accessible_name: 'Sign in to Tailscale',
                    });
                    loginBtn.connect('clicked', () => host._openUri(m.loginUrl));
                    host._rexButtons.set('rex-login', loginBtn);
                    drawer.add_child(loginBtn);
                }
            } else if (m.tsState === 'needs_approval') {
                drawer.add_child(wrapped('Approve this device in Tailscale admin for remote access.', 'au-rex-ts-warn'));
            } else if (m.tsState === 'pending') {
                drawer.add_child(wrapped('Local sessions ready · Tailscale HTTPS starting…', 'au-rex-note'));
            }

            if (m.actions.length) {
                const armNote = wrapped('', 'au-rex-confirm-note');
                armNote.visible = false;
                const row = hbox('au-rex-actions', {x_expand: true});
                for (const a of m.actions) {
                    const tone = a.tone === 'primary' ? ' au-rex-btn-primary'
                        : a.tone === 'danger' ? ' au-rex-btn-danger' : '';
                    const btn = buildActionButton(host, a, {
                        icon: a.icon,
                        styleClass: `au-rex-btn${tone}`,
                        armNote,
                        busyId: rexBusy,
                        disabled: buttonsDisabled,
                    });
                    host._rexButtons.set(a.id, btn);
                    row.add_child(btn);
                }
                drawer.add_child(row);
                drawer.add_child(armNote);
            }
            if (rexErr)
                drawer.add_child(wrapped(rexErr.text, 'au-action-error'));
        }

        dock.add_child(drawer);
        if (animateDrawer && host.menu.isOpen && St.Settings.get().enable_animations) {
            drawer.opacity = 0;
            drawer.translation_y = -4;
            drawer.ease({opacity: 255, translation_y: 0, duration: 160, mode: EASE_OUT});
        }
    }

    host._rexHost.add_child(dock);
    host._scheduleFitViewport();
    if (focusKey && host.menu.isOpen) {
        const target = focusKey === 'toggle' ? toggle : (host._rexButtons.get(focusKey) ?? toggle);
        target?.grab_key_focus?.();
    }
}
