// Menu chrome, panel button, keyboard navigation, viewport fitting, status marks, launchers.

import Atk from 'gi://Atk';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import St from 'gi://St';

import {ExtensionState} from 'resource:///org/gnome/shell/misc/extensionUtils.js';
import * as BoxPointer from 'resource:///org/gnome/shell/ui/boxpointer.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const APP_DBUS_PATH = '/io/github/danielmapar/AiTracker';
const APP_DBUS_XML = `<node>
  <interface name="io.github.danielmapar.AiTracker">
    <method name="Open"/>
  </interface>
</node>`;

export function exportAppLink(host) {
    try {
        const link = Gio.DBusExportedObject.wrapJSObject(APP_DBUS_XML, {Open: () => openFromApp(host)});
        link.export(Gio.DBus.session, APP_DBUS_PATH);
        host._appLink = link;
    } catch (e) {
        logError(e, 'agent-usage: could not export the app link');
    }
}

export function openFromApp(host) {
    if (host._destroyed || host.menu.isOpen)
        return;
    if (Main.overview.visible) {
        if (!host._overviewId) {
            host._overviewId = Main.overview.connect('hidden', () => {
                Main.overview.disconnect(host._overviewId);
                host._overviewId = 0;
                if (!host._destroyed && !host.menu.isOpen)
                    host.menu.open(BoxPointer.PopupAnimation.FULL);
            });
        }
        return;
    }
    host.menu.open(BoxPointer.PopupAnimation.FULL);
}

export function quitIndicator(host) {
    if (host._destroyed || host._quitting || !host._uuid)
        return;
    host._quitting = true;
    const uuid = host._uuid;
    host.menu.close(BoxPointer.PopupAnimation.NONE);
    Main.notify('AI Tracker quit', 'Open it again from Activities: search for AI Tracker.');
    GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
        Main.extensionManager.disableExtension(uuid);
        return GLib.SOURCE_REMOVE;
    });
}

import {TABS, worst} from './constants.js';
import {HOME, footerState, nowS} from './format.js';
import {ALIGN, AuProgress, add, blank, hbox, homogeneous, label, setClass, setLevel, setText, vbox} from './widgets.js';

export function buildPanelButton(host) {
    const icon = new St.Icon({
        gicon: host._icons.panel, style_class: 'au-panel-icon',
        fallback_icon_name: 'power-profile-performance-symbolic',
    });
    host._badge = blank('au-panel-badge', {x_align: ALIGN.END, y_align: ALIGN.START, visible: false});
    const stack = new St.Widget({
        layout_manager: new Clutter.BinLayout(), x_align: ALIGN.CENTER, y_align: ALIGN.CENTER,
    });
    add(stack, icon, host._badge);
    host.add_child(new St.Bin({child: stack, style_class: 'au-panel-box', y_align: ALIGN.CENTER}));
    const nudge = () => {
        const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor;
        host._badge.translation_x = 4 * scale;
        host._badge.translation_y = -3 * scale;
    };
    nudge();
    host._badge.connect('style-changed', nudge);
}

export function buildMenu(host) {
    host.menu.actor.add_style_class_name('au-menu');
    const item = new PopupMenu.PopupBaseMenuItem({reactive: false, can_focus: false, style_class: 'au-menu-item'});
    host._root = vbox('au-root', {x_expand: true});
    host._accent = null;
    item.add_child(host._root);
    host.menu.addMenuItem(item);

    // Intercept keyboard shortcuts before PopupMenuManager's own key controller so Escape disarms
    // active confirmations first, arrow keys switch tabs, and F5/Ctrl+R refreshes.
    if (typeof Clutter.KeyController === 'function' && typeof host.menu.actor.add_action_full === 'function') {
        const keyCtrl = new Clutter.KeyController();
        keyCtrl.connect('key-press', () => {
            const [, sym] = keyCtrl.get_key();
            const state = keyCtrl.get_current_event?.()?.get_state?.() ?? 0;
            return handleMenuKey(host, sym, state);
        });
        host.menu.actor.add_action_full('au-key-controller', Clutter.EventPhase.CAPTURE, keyCtrl);
    } else {
        host.menu.actor.connect('captured-event', (_actor, event) => {
            if (event.type() !== Clutter.EventType.KEY_PRESS)
                return Clutter.EVENT_PROPAGATE;
            return handleMenuKey(host, event.get_key_symbol(), event.get_state());
        });
    }

    const tabs = homogeneous(hbox('au-tabs', {
        x_expand: true, accessible_role: Atk.Role.PAGE_TAB_LIST, accessible_name: 'AI Providers',
    }));
    host._tabs = tabs;
    host._tabButtons = {};
    host._tabDots = {};
    for (const t of TABS) {
        const inner = hbox('au-tab-inner', {x_align: ALIGN.CENTER});
        const dot = blank('au-tab-dot', {y_align: ALIGN.CENTER, visible: false});
        add(inner,
            new St.Icon({gicon: host._icons[t.key], style_class: 'au-tab-icon', fallback_icon_name: t.fallbackIcons[0]}),
            label(t.name, 'au-tab-label'),
            dot);
        const b = new St.Button({
            child: inner, style_class: `au-tab au-tab-${t.key}`, x_expand: true, can_focus: true,
            accessible_name: t.name, accessible_role: Atk.Role.PAGE_TAB,
        });
        b.connect('clicked', () => host._selectTab(t.key));
        host._tabButtons[t.key] = b;
        host._tabDots[t.key] = dot;
        tabs.add_child(b);
    }
    host._root.add_child(tabs);

    host._progress = new AuProgress({style_class: 'au-progress', x_expand: true});
    host._root.add_child(host._progress);

    host._viewport = new St.ScrollView({
        hscrollbar_policy: St.PolicyType.NEVER,
        vscrollbar_policy: St.PolicyType.AUTOMATIC,
        overlay_scrollbars: true,
        x_expand: true,
        clip_to_allocation: true,
        style_class: 'au-viewport',
    });
    host._content = vbox('au-content-host', {x_expand: true});
    host._viewport.set_child(host._content);
    host._root.add_child(host._viewport);
    const vadj = host._viewport.vadjustment ?? host._viewport.get_vscroll_bar?.()?.adjustment ?? null;
    if (vadj) {
        const onScrollGeometry = () => {
            if (!host._destroyed && host.menu.isOpen)
                host._scheduleFitViewport();
        };
        vadj.connect('notify::upper', onScrollGeometry);
        vadj.connect('notify::page-size', onScrollGeometry);
    }

    host._rexHost = vbox('au-rex-host', {x_expand: true, visible: false});
    host._root.add_child(host._rexHost);

    const footer = hbox('au-footer', {x_expand: true});
    host._footer = footer;
    host._status = label('', 'au-footer-status', {x_expand: true});
    host._quitButton = new St.Button({
        child: new St.Icon({icon_name: 'system-shutdown-symbolic', style_class: 'au-quit-icon'}),
        style_class: 'au-quit', can_focus: true, accessible_name: 'Quit AI Tracker', y_align: ALIGN.CENTER,
        visible: host._uuid !== null,
    });
    host._quitButton.connect('clicked', () => host._quit());
    host._refreshIcon = new St.Icon({icon_name: 'view-refresh-symbolic', style_class: 'au-refresh-icon'});
    host._refreshIcon.set_pivot_point(0.5, 0.5);
    const refreshInner = add(hbox('au-refresh-inner'), host._refreshIcon, label('Refresh', 'au-refresh-label'));
    host._refreshButton = new St.Button({
        child: refreshInner, style_class: 'au-refresh', can_focus: true, accessible_name: 'Refresh usage',
    });
    host._refreshButton.connect('clicked', () => host._refresh());
    add(footer, host._status, host._quitButton, host._refreshButton);
    host._root.add_child(footer);
}

export function handleMenuKey(host, sym, state = 0) {
    if (sym === Clutter.KEY_Escape && host._armed.size > 0) {
        host._disarmAll();
        return Clutter.EVENT_STOP;
    }
    if (sym === Clutter.KEY_F5 ||
        ((state & Clutter.ModifierType.CONTROL_MASK) !== 0 && (sym === Clutter.KEY_r || sym === Clutter.KEY_R))) {
        host._refresh();
        return Clutter.EVENT_STOP;
    }
    const focus = global.stage?.get_key_focus?.() ?? null;
    if (focus && host._tabs?.contains(focus)) {
        const idx = TABS.findIndex(t => t.key === host._tab);
        let next = -1;
        if (sym === Clutter.KEY_Right || sym === Clutter.KEY_KP_Right)
            next = (idx + 1) % TABS.length;
        else if (sym === Clutter.KEY_Left || sym === Clutter.KEY_KP_Left)
            next = (idx - 1 + TABS.length) % TABS.length;
        else if (sym === Clutter.KEY_Home)
            next = 0;
        else if (sym === Clutter.KEY_End)
            next = TABS.length - 1;
        if (next >= 0) {
            const key = TABS[next].key;
            host._selectTab(key);
            host._tabButtons[key]?.grab_key_focus?.();
            return Clutter.EVENT_STOP;
        }
    }
    return Clutter.EVENT_PROPAGATE;
}

export function fitViewport(host) {
    if (host._fitId) {
        GLib.source_remove(host._fitId);
        host._fitId = 0;
    }
    try {
        const idx = Main.layoutManager?.primaryIndex ?? 0;
        const wa = Main.layoutManager?.getWorkAreaForMonitor?.(idx);
        if (!wa || wa.height <= 0)
            return;
        const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor || 1;
        const prefH = a => (a?.visible ? Math.ceil(a.get_preferred_height(-1)[1] ?? 0) : 0);
        const chromeH = prefH(host._tabs) + prefH(host._progress) + prefH(host._rexHost) + prefH(host._footer);
        const capPx = Math.max(Math.round(200 * scale), Math.floor(wa.height - chromeH - Math.round(54 * scale)));
        const capCss = Math.floor(capPx / scale);
        const next = `max-height: ${capCss}px;`;
        if (host._viewport.style !== next)
            host._viewport.style = next;
        const forWidth = host._content?.width > 0 ? host._content.width
            : (host._viewport?.width > 0 ? host._viewport.width : (host._root?.get_preferred_width(-1)[1] || -1));
        const contentH = Math.ceil(host._content?.get_preferred_height(forWidth)[1] ?? 0);
        const vadj = host._viewport?.vadjustment ?? host._viewport?.get_vscroll_bar?.()?.adjustment ?? null;
        const scrolling = contentH > capPx || Boolean(vadj && vadj.page_size > 0 && vadj.upper > vadj.page_size + 1);
        setClass(host._viewport, 'au-viewport-scroll', scrolling);
    } catch {}
}

export function syncStatusMarks(host) {
    const levels = {};
    for (const t of TABS) {
        const m = host._models?.[t.key];
        levels[t.key] = m ? m.level : null;
        const dot = host._tabDots[t.key];
        const lv = levels[t.key];
        dot.visible = lv === 'warn' || lv === 'bad';
        if (dot.visible)
            setLevel(dot, lv);
        const btn = host._tabButtons[t.key];
        btn.accessible_name = lv === 'bad' ? `${t.name}, issue`
            : lv === 'warn' ? `${t.name}, attention`
            : lv === 'ok' ? `${t.name}, healthy` : t.name;
    }
    const rexLv = host._rexSettling?.unverified ? 'warn' : (host._rexModel?.panelLevel ?? 'ok');
    const lv = worst([...Object.values(levels).filter(Boolean), rexLv]);
    host._badge.visible = lv === 'warn' || lv === 'bad';
    if (host._badge.visible)
        setLevel(host._badge, lv);
    host.accessible_name = lv === 'bad' ? 'AI Tracker: issue needs attention'
        : lv === 'warn' ? 'AI Tracker: attention needed' : 'AI Tracker';
}

export function updateFooter(host, now = nowS()) {
    const s = host._status;
    const {text, accDesc, tone} = footerState({
        actionMsg: host._actionMsg,
        streaming: Boolean(host._streamHandle),
        rexUnverified: Boolean(host._rexSettling?.unverified),
        lastError: host._lastError,
        fromDisk: Boolean(host._fromDisk),
        hasData: Boolean(host._data),
        fetchedAt: host._fetchedAt,
        fetchSecs: host._fetchSecs,
    }, now);
    setText(s, text);
    s.accessible_name = accDesc || text;
    try {
        s.get_accessible?.()?.set_description?.(accDesc || '');
    } catch {}
    // Only the busy label depends on the selected tool. Restyling its
    // ancestors invalidates every button in the footer on each tab switch.
    const cls = tone === 'busy' ? 'au-footer-status au-footer-busy au-' + host._tab
        : tone === 'warn' || tone === 'ok' ? 'au-footer-status au-footer-' + tone : 'au-footer-status';
    if (s.style_class !== cls)
        s.style_class = cls;
}

export function resolveTool(name) {
    const exe = GLib.build_filenamev([HOME, '.local', 'bin', name]);
    return GLib.file_test(exe, GLib.FileTest.IS_EXECUTABLE) ? exe : name;
}

export function openTerminal(host, cmd) {
    let full = null;
    if (GLib.find_program_in_path('ghostty'))
        full = ['ghostty', '-e', ...cmd];
    else if (GLib.find_program_in_path('ptyxis'))
        full = ['ptyxis', '--', ...cmd];
    else if (GLib.find_program_in_path('kgx'))
        full = ['kgx', '--', ...cmd];
    else if (GLib.find_program_in_path('gnome-terminal'))
        full = ['gnome-terminal', '--', ...cmd];

    if (!full) {
        Main.notify('AI Tracker', 'No supported terminal found (ghostty, ptyxis, kgx, or gnome-terminal).');
        host.menu.close();
        return;
    }
    try {
        Gio.Subprocess.new(full, Gio.SubprocessFlags.NONE);
    } catch (e) {
        logError(e, 'agent-usage: could not open a terminal');
        Main.notify('AI Tracker', 'Could not open a terminal for sign-in.');
    }
    host.menu.close();
}

export function openUri(host, uri) {
    if (typeof uri !== 'string' || !uri.startsWith('https://'))
        return;
    try {
        Gio.AppInfo.launch_default_for_uri(uri, global.create_app_launch_context(0, -1));
    } catch (e) {
        logError(e, 'agent-usage: could not open link');
        Main.notify('AI Tracker', 'Could not open link in your browser.');
    }
    host.menu.close();
}

export function removeLeftovers(uuid) {
    const roles = new Map(Object.entries(Main.panel.statusArea).map(([role, actor]) => [actor, role]));
    const found = new Set(roles.keys());
    for (const box of [Main.panel._leftBox, Main.panel._centerBox, Main.panel._rightBox]) {
        for (const container of box?.get_children?.() ?? [])
            found.add(container.child ?? container);
    }
    for (const actor of found) {
        if (!(actor instanceof PanelMenu.Button))
            continue;
        const name = actor.accessible_name ?? '';
        if (actor.constructor.name !== 'AgentUsageIndicator' && name !== 'Agent Usage' && !name.startsWith('AI Tracker'))
            continue;
        const role = roles.get(actor);
        if (role && role !== uuid && Main.extensionManager.lookup(role)?.state === ExtensionState.ACTIVE)
            continue;
        actor.destroy();
    }
}
