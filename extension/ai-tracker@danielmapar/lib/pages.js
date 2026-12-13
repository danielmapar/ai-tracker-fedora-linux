// Provider tab page reconciliation, section diffing, focus restoration, animations, and idle pre-warming.

import GLib from 'gi://GLib';

import {DIM, REMOTE_PARTS, SECTIONS, TABS} from './constants.js';
import {clamp} from './format.js';
import {
    buildAccount, buildBanner, buildFatal, buildLimits, buildNotice, buildRemote, buildSkeleton, buildTokens,
} from './sections.js';
import {EASE_OUT, vbox} from './widgets.js';

function findFocusId(actor, root) {
    for (let cur = actor; cur && cur !== root; cur = cur.get_parent?.()) {
        if (cur._auFocusId)
            return cur._auFocusId;
    }
    return null;
}

function findByFocusId(root, id) {
    if (!root || !id)
        return null;
    if (root._auFocusId === id)
        return root;
    for (const c of root.get_children?.() ?? []) {
        const hit = findByFocusId(c, id);
        if (hit)
            return hit;
    }
    return null;
}

export function showStatePage(host) {
    for (const p of Object.values(host._pages))
        p.box.destroy();
    host._pages = {};
    host._rexModel = null;
    host._rexExpanded = false;
    host._renderRex();
    clearStatePage(host);
    const box = vbox(`au-content au-${host._tab}`, {x_expand: true});
    if (host._lastError)
        buildFatal(host, box, host._lastError);
    else
        buildSkeleton(host, box);
    host._content.add_child(box);
    host._stateBox = box;
}

export function clearStatePage(host) {
    host._stateBox?.destroy();
    host._stateBox = null;
    host._skeleton = null;
}

function dropSections(page) {
    for (const rec of Object.values(page.sections)) {
        for (const r of rec.rings)
            r.ring.finish();
    }
    page.box.destroy_all_children();
    page.sections = {};
}

function sectionKey(host, name, tab, m) {
    const loading = parts => parts.filter(p => host._pending.has(p));
    switch (name) {
    case 'banner':
        return JSON.stringify([m.level, m.summary, m.remote.rows.map(r => r.level)]);
    case 'account':
        return JSON.stringify([m.account, loading([`${tab.key}.account`])]);
    case 'limits':
        return JSON.stringify([
            m.usage, m.account.loggedIn, m.account.loading, m.account.unavailable, m.account.meta,
            loading([`${tab.key}.usage`]),
        ]);
    case 'tokens':
        return JSON.stringify([m.tokens, host._renderedDay, loading([`${tab.key}.tokens`])]);
    default: {
        const hasAction = m.remote.rows.some(r => Boolean(r.action));
        const relevantErr = hasAction && host._actionErr &&
            m.remote.rows.some(r => r.action?.id === host._actionErr.id) ? host._actionErr : null;
        return JSON.stringify([
            m.remote, loading(REMOTE_PARTS[tab.key] ?? []),
            hasAction ? host._actionBusy : null, relevantErr,
        ]);
    }
    }
}

function buildSectionActor(host, name, tab, m, reason) {
    switch (name) {
    case 'banner':
        return buildBanner(m);
    case 'account':
        return buildAccount(host, m, tab);
    case 'limits': {
        const actor = buildLimits(host, m, tab, reason);
        host._prevPct[tab.key] = new Map(m.usage.windows.map(w => [w.label, clamp(w.pct, 0, 100)]));
        return actor;
    }
    case 'tokens':
        return buildTokens(host, m);
    default:
        return buildRemote(host, m);
    }
}

function pageStateSig(host) {
    return `${host._dataGen}|${host._pending.size}|${host._actionBusy ?? ''}|${host._actionErr?.id ?? ''}:${host._actionErr?.text ?? ''}`;
}

export function renderPage(host, tab, reason, built, show = true) {
    let page = host._pages[tab.key];
    if (!page) {
        page = {box: vbox(`au-content au-${tab.key}`, {x_expand: true}), sections: {}, missing: false, gen: 0, stateSig: ''};
        host._content.add_child(page.box);
        host._pages[tab.key] = page;
    }
    const stateSig = pageStateSig(host);
    if (show)
        page.box.visible = true;
    // Fast path: when switching to a pre-warmed page whose data/action state did not change,
    // skip per-section JSON serialization completely (zero allocations on the click frame).
    if (reason === 'tab' && !page.missing && page.stateSig === stateSig && Object.keys(page.sections).length === SECTIONS.length)
        return;
    page.gen = host._dataGen;
    page.stateSig = stateSig;
    const m = host._models?.[tab.key];
    if (!m) {
        if (!page.missing) {
            dropSections(page);
            page.box.add_child(buildNotice('dialog-warning-symbolic', `No ${tab.name} data`,
                `The last snapshot has no "${tab.key}" section.`, 'warn'));
            page.missing = true;
        }
        return;
    }
    if (page.missing) {
        dropSections(page);
        page.missing = false;
    }
    let above = null;
    const stageFocus = show && host.menu.isOpen ? (global.stage?.get_key_focus?.() ?? null) : null;
    for (const name of SECTIONS) {
        const key = sectionKey(host, name, tab, m);
        const old = page.sections[name];
        if (old && old.key === key) {
            above = old.actor;
            continue;
        }
        const focusId = old && stageFocus && old.actor.contains(stageFocus)
            ? findFocusId(stageFocus, old.actor) : null;
        const rec = {key, actor: null, live: [], rings: []};
        host._liveFns = rec.live;
        host._rings = rec.rings;
        try {
            rec.actor = buildSectionActor(host, name, tab, m, reason);
        } finally {
            host._liveFns = null;
            host._rings = null;
        }
        if (old) {
            for (const r of old.rings)
                r.ring.finish();
            page.box.replace_child(old.actor, rec.actor);
            old.actor.destroy();
        } else if (above) {
            page.box.insert_child_above(rec.actor, above);
        } else {
            page.box.insert_child_at_index(rec.actor, 0);
        }
        page.sections[name] = rec;
        built.push(...rec.rings);
        above = rec.actor;
        if (focusId && host.menu.isOpen)
            findByFocusId(rec.actor, focusId)?.grab_key_focus?.();
    }
}

export function animatePageIn(host, reason, dir, built = []) {
    const c = host._content;
    const open = host.menu.isOpen;
    const target = host._stale ? DIM : 255;
    c.remove_all_transitions();
    c.translation_x = 0;
    c.translation_y = 0;
    host._setRexOpacity(target, open && (reason === 'data' || reason === 'patch' || reason === 'error'));
    if (open && reason === 'tab') {
        c.opacity = Math.max(1, Math.round(target * 0.85));
        c.translation_x = 0;
        c.ease({opacity: target, duration: 160, mode: EASE_OUT});
    } else if (open && (reason === 'data' || reason === 'error')) {
        c.opacity = Math.min(c.opacity, DIM);
        c.translation_y = 6;
        c.ease({opacity: target, translation_y: 0, duration: 300, mode: EASE_OUT});
    } else if (open && reason === 'patch') {
        c.ease({opacity: target, duration: 160, mode: EASE_OUT});
    } else {
        c.opacity = target;
    }
    // Preserve ring state on cached tab revisits; animate only newly changed/built arcs.
    for (const {ring, from} of built) {
        if (open)
            ring.animateFrom(from);
        else
            ring.finish();
    }
}

function warmStyles(actor) {
    actor.ensure_style?.();
    for (const c of actor.get_children?.() ?? [])
        warmStyles(c);
}

// Pre-build or refresh stale inactive tab pages one per idle tick and pre-resolve their CSS styles
// so tab switches stay strictly under one 16 ms frame even on the very first click.
export function schedulePrewarm(host) {
    if (host._prewarmId || host._destroyed || !host._data)
        return;
    const needsWarm = t => t.key !== host._tab && (!host._pages[t.key] || host._pages[t.key].gen !== host._dataGen);
    if (!TABS.some(needsWarm))
        return;
    host._prewarmId = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
        host._prewarmId = 0;
        if (host._destroyed || !host._data)
            return GLib.SOURCE_REMOVE;
        const nextTab = TABS.find(needsWarm);
        if (!nextTab)
            return GLib.SOURCE_REMOVE;
        const built = [];
        renderPage(host, nextTab, 'init', built, false);
        const page = host._pages[nextTab.key];
        if (page) {
            page.box.visible = false;
            try {
                warmStyles(page.box);
            } catch {}
        }
        for (const {ring} of built)
            ring.finish();
        if (TABS.some(needsWarm))
            schedulePrewarm(host);
        return GLib.SOURCE_REMOVE;
    });
}
