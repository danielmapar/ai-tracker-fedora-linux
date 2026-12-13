// AI Tracker: thin GNOME Shell PanelMenu.Button orchestrator (ES module).
// Loader contract: extension.js imports this file and calls `createIndicator(extension)`.

import Atk from 'gi://Atk';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gio from 'gi://Gio';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';

import {
    buildMenu, buildPanelButton, exportAppLink, fitViewport, openTerminal, openUri, quitIndicator,
    removeLeftovers, resolveTool, syncStatusMarks, updateFooter,
} from './lib/chrome.js';
import {ACTION_TIMEOUT_MS, ActionRunner, loadSnapshot, resolveSnapshotPath} from './lib/collector.js';
import {
    CLOCK_TICK_S, CODEX_STOP_STRAY_BIN, DIM, PANEL_ICON, PROVIDER_STALE_US, RECHECK_MS, REX_DIM, REX_ICON, TABS,
    TAB_BY_KEY,
} from './lib/constants.js';
import {localMidnight, nowS} from './lib/format.js';
import {animatePageIn, clearStatePage, renderPage, showStatePage} from './lib/pages.js';
import {renderRexDock, syncRexTabPill} from './lib/rexDock.js';
import {REX_STALE_US} from './lib/rexModel.js';
import {
    acceptFrame, beginAccountSwitch, checkDayRollover, failCollector, prepareSwitchPendingOnOpen,
    refreshCollector, runAction, syncAnimations,
} from './lib/session.js';
import {EASE_OUT, loadIcon} from './lib/widgets.js';

// Generated per ui.js module instance so both ?v=... re-imports and builds/<ts>/ hot-reloads get a unique GType.
const UI_UID = GLib.uuid_string_random().replaceAll('-', '').slice(0, 12);

const AgentUsageIndicator = GObject.registerClass({
    GTypeName: `AgentUsageIndicator_${UI_UID}`,
}, class AgentUsageIndicator extends PanelMenu.Button {
    _init(extension) {
        super._init(0.5, 'AI Tracker', false);

        this._extPath = extension?.path ?? null;
        this._uuid = extension?.uuid ?? null;
        this._overviewId = 0;
        this._appLink = null;
        this._icons = {panel: loadIcon(this._extPath, PANEL_ICON), rex: loadIcon(this._extPath, REX_ICON)};
        for (const t of TABS)
            this._icons[t.key] = loadIcon(this._extPath, t);

        this._tab = 'claude';
        this._data = null;
        this._models = null;
        this._rexModel = null;
        this._rexExpanded = false;
        this._rexKey = null;
        this._rexLive = [];
        this._rexSettling = null;
        this._rexErr = null;
        this._fitId = 0;
        this._prewarmId = 0;
        this._rexFetchedMono = 0;
        this._providerFetchedMono = 0;
        this._rexButtons = new Map();
        this._rexToggle = null;
        this._rexTabPill = null;
        this._rexTabPillIcon = null;
        this._rexTabPillCount = null;
        this._runSeq = 0;
        this._dataGen = 0;
        this._fetchedAt = 0;
        this._fetchSecs = 0;
        this._lastError = null;
        this._streamHandle = null;
        this._actionRunner = new ActionRunner();
        this._actionTimeoutMs = ACTION_TIMEOUT_MS;
        this._tickId = 0;
        this._stale = false;
        this._destroyed = false;
        this._quitting = false;
        this._liveFns = null;
        this._rings = null;
        this._pages = {};
        this._stateBox = null;
        this._skeleton = null;
        this._prevPct = Object.fromEntries(TABS.map(t => [t.key, new Map()]));
        this._pending = new Set();
        this._unfinished = new Set();
        this._freshened = new Set();
        this._switchPending = new Map();
        this._nowS = () => nowS();
        this._renderedDay = 0;
        this._runFrames = 0;
        this._fromDisk = false;
        this._actionBusy = null;
        this._actionMsg = null;
        this._actionErr = null;
        this._recheckId = 0;
        this._queuedRecheck = false;
        this._snapCancel = null;
        this._armed = new Map();

        buildPanelButton(this);
        buildMenu(this);

        this.menu.connect('open-state-changed', (_menu, open) => this._onMenuOpenChanged(open));
        this.connect('destroy', () => this._onDestroyed());
        this._render('init');
        this._loadSnapshot();
        this._exportAppLink();
    }

    get _proc() {
        return this._streamHandle?.proc ?? null;
    }

    get _watchdogId() {
        return this._streamHandle?.watchdogId ?? 0;
    }

    get _actionProc() {
        return this._actionRunner?.proc ?? null;
    }

    _exportAppLink() {
        exportAppLink(this);
    }

    _quit() {
        quitIndicator(this);
    }

    _loadSnapshot() {
        const path = resolveSnapshotPath();
        if (!path)
            return;
        const cancellable = new Gio.Cancellable();
        this._snapCancel = cancellable;
        loadSnapshot(path, cancellable, data => {
            if (this._snapCancel === cancellable)
                this._snapCancel = null;
            if (this._destroyed || this._data || this._streamHandle || !data || typeof data !== 'object' ||
                !TABS.some(t => data[t.key]))
                return;
            this._fromDisk = true;
            try {
                this._accept(data, 0, [], 'init');
            } catch (e) {
                this._fromDisk = false;
                logError(e, 'agent-usage: saved snapshot');
            }
        });
    }

    _selectTab(key) {
        if (key === this._tab || !TAB_BY_KEY[key])
            return;
        this._disarmGroup('account');
        this._disarmGroup('provider');
        const dir = TABS.findIndex(t => t.key === key) > TABS.findIndex(t => t.key === this._tab) ? 1 : -1;
        this._tab = key;
        this._render('tab', dir);
        syncRexTabPill(this);
        this._scheduleFitViewport();
    }

    _scheduleFitViewport() {
        if (this._fitId || this._destroyed)
            return;
        this._fitId = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
            this._fitId = 0;
            if (!this._destroyed)
                fitViewport(this);
            return GLib.SOURCE_REMOVE;
        });
    }

    _fitViewport() {
        fitViewport(this);
    }

    _resolveRexSettling(runSeq, ok = true) {
        if (!this._rexSettling || runSeq <= this._rexSettling.afterRun)
            return;
        this._rexSettling = ok ? null : {...this._rexSettling, unverified: true};
    }

    _rexUncertain() {
        const s = this._rexSettling;
        if (!s || this._actionBusy?.startsWith('rex-'))
            return null;
        if (s.unverified && !this._streamHandle)
            return 'unverified';
        if (s.failed || s.unverified)
            return 'checking';
        return null;
    }

    _isRexStale() {
        return this._stale || this._fromDisk || Boolean(this._lastError)
            || !this._rexFetchedMono
            || (GLib.get_monotonic_time() - this._rexFetchedMono) > REX_STALE_US;
    }

    _isProviderStale() {
        return this._stale || this._fromDisk || Boolean(this._lastError) || this._pending.size > 0
            || !this._providerFetchedMono
            || (GLib.get_monotonic_time() - this._providerFetchedMono) > PROVIDER_STALE_US;
    }

    _setRexOpacity(opacity, animate = false) {
        if (!this._rexHost)
            return;
        const val = opacity === DIM ? REX_DIM : opacity;
        this._rexHost.remove_all_transitions();
        if (animate && this.menu.isOpen)
            this._rexHost.ease({opacity: val, duration: 160, mode: EASE_OUT});
        else
            this._rexHost.opacity = val;
    }

    _setContentOpacity(opacity, animate = false) {
        this._content.remove_all_transitions();
        if (animate && this.menu.isOpen)
            this._content.ease({opacity, duration: 160, mode: Clutter.AnimationMode.EASE_OUT_QUAD});
        else
            this._content.opacity = opacity;
        this._setRexOpacity(opacity, animate);
    }

    _disarmAll() {
        for (const disarm of [...this._armed.keys()])
            disarm();
        this._armed.clear();
    }

    _disarmGroup(group) {
        for (const [disarm, g] of [...this._armed.entries()]) {
            if (g === group)
                disarm();
        }
    }

    _onMenuOpenChanged(open) {
        if (this._destroyed)
            return;
        if (open) {
            fitViewport(this);
            if (this._data) {
                prepareSwitchPendingOnOpen(this);
                checkDayRollover(this);
                this._updateLive();
                if (!this._streamHandle || this._runFrames === 0) {
                    this._stale = true;
                    this._setContentOpacity(DIM);
                }
            }
            this._startTick();
            this._refresh();
        } else {
            this._stopTick();
            this._disarmAll();
            if (this._rexExpanded) {
                this._rexExpanded = false;
                this._renderRex();
            }
            this._queuedRecheck = false;
            if (this._actionMsg && this._actionMsg.level !== 'busy') {
                this._actionErr = null;
                if (!this._rexSettling)
                    this._actionMsg = null;
            }
            if (!this._rexSettling && !this._actionBusy?.startsWith('rex-'))
                this._rexErr = null;
            for (const r of this._allRings())
                r.ring.finish();
            this._content.translation_x = 0;
            this._content.translation_y = 0;
            this._setContentOpacity(this._stale ? DIM : 255);
        }
        this._syncAnimations();
    }

    _startTick() {
        if (this._tickId)
            return;
        this._tickId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, CLOCK_TICK_S, () => {
            this._updateLive();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _stopTick() {
        if (this._tickId)
            GLib.source_remove(this._tickId);
        this._tickId = 0;
    }

    _syncAnimations() {
        syncAnimations(this);
    }

    _refresh() {
        refreshCollector(this);
    }

    _accept(data, secs, pending = [], reason = null, runSeq = 0) {
        acceptFrame(this, data, secs, pending, reason, runSeq);
    }

    _fail(title, detail) {
        failCollector(this, title, detail);
    }

    _render(reason, dir = 0) {
        if (this._destroyed)
            return;
        for (const t of TABS) {
            const b = this._tabButtons[t.key];
            const selected = t.key === this._tab;
            b.checked = selected;
            if (selected)
                b.add_accessible_state(Atk.StateType.SELECTED);
            else
                b.remove_accessible_state(Atk.StateType.SELECTED);
        }
        this._setAccent(this._tab);
        if (reason !== 'tab')
            syncStatusMarks(this);

        const tab = TAB_BY_KEY[this._tab];
        const built = [];
        if (!this._data) {
            showStatePage(this);
        } else {
            clearStatePage(this);
            for (const t of TABS) {
                if (this._pages[t.key])
                    this._pages[t.key].box.visible = t.key === tab.key;
            }
            renderPage(this, tab, reason, built);
            if (reason !== 'tab')
                this._renderRex();
        }
        this._updateLive();
        animatePageIn(this, reason, dir, built);
        this._freshened = new Set();
        if (reason !== 'tab')
            this._syncAnimations();
    }

    _setAccent(key) {
        if (this._accent === key)
            return;
        for (const a of [this._progress, this._footer]) {
            if (this._accent)
                a.remove_style_class_name(`au-${this._accent}`);
            a.add_style_class_name(`au-${key}`);
        }
        this._accent = key;
    }

    _pageSections() {
        return this._data ? Object.values(this._pages[this._tab]?.sections ?? {}) : [];
    }

    _allRings() {
        return Object.values(this._pages).flatMap(p => Object.values(p.sections).flatMap(s => s.rings));
    }

    _updateLive() {
        checkDayRollover(this);
        const now = this._nowS();
        for (const rec of this._pageSections()) {
            for (const fn of rec.live) {
                try {
                    fn(now);
                } catch (e) {
                    logError(e, 'agent-usage: live update');
                }
            }
        }
        for (const fn of this._rexLive) {
            try {
                fn(now);
            } catch (e) {
                logError(e, 'agent-usage: rex live update');
            }
        }
        updateFooter(this, now);
    }

    _live(fn) {
        this._liveFns?.push(fn);
    }

    _pendingFx(actor, parts = []) {
        if (parts.some(p => this._pending.has(p))) {
            actor.opacity = DIM;
            return true;
        }
        if (this.menu.isOpen && parts.some(p => this._freshened.has(p))) {
            actor.opacity = DIM;
            actor.ease({opacity: 255, duration: 280, mode: EASE_OUT});
        }
        return false;
    }

    _toggleRex() {
        if (this._destroyed || !this._rexModel)
            return;
        if (this._rexExpanded)
            this._disarmGroup('rex');
        this._rexExpanded = !this._rexExpanded;
        this._renderRex(true);
        this._updateLive();
    }

    _renderRex(animateDrawer = false) {
        renderRexDock(this, animateDrawer);
    }

    _runAction(a) {
        runAction(this, a);
    }

    _recheckLater(ms = RECHECK_MS) {
        if (this._recheckId)
            GLib.source_remove(this._recheckId);
        this._recheckId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
            this._recheckId = 0;
            if (this._destroyed)
                return GLib.SOURCE_REMOVE;
            if (this.menu.isOpen) {
                if (this._streamHandle)
                    this._queuedRecheck = true;
                else
                    this._refresh();
            } else if (!this._rexSettling) {
                this._actionMsg = null;
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    _localMidnight() {
        return localMidnight(this._nowS());
    }

    _hasStopStrayHelper() {
        return GLib.file_test(CODEX_STOP_STRAY_BIN, GLib.FileTest.IS_EXECUTABLE);
    }

    _switchAccount(tab) {
        beginAccountSwitch(this, tab);
    }

    _tool(name) {
        return resolveTool(name);
    }

    _openTerminal(cmd) {
        openTerminal(this, cmd);
    }

    _openUri(uri) {
        openUri(this, uri);
    }

    _onDestroyed() {
        this._destroyed = true;
        this._armed.clear();
        this._rexLive = [];
        this._rexModel = null;
        this._rexKey = null;
        this._rexSettling = null;
        this._rexErr = null;
        this._rexButtons.clear();
        this._rexToggle = null;
        this._rexTabPill = null;
        this._rexTabPillIcon = null;
        this._rexTabPillCount = null;
        this._queuedRecheck = false;
        try {
            this._appLink?.unexport();
        } catch {}
        this._appLink = null;
        if (this._overviewId)
            Main.overview.disconnect(this._overviewId);
        this._overviewId = 0;
        this._stopTick();
        for (const key of ['_fitId', '_prewarmId', '_recheckId']) {
            if (this[key])
                GLib.source_remove(this[key]);
            this[key] = 0;
        }
        this._snapCancel?.cancel();
        this._snapCancel = null;
        this._streamHandle?.cancel();
        this._streamHandle = null;
        this._actionRunner?.cancel();
        this._liveFns = null;
        this._rings = null;
        this._pages = {};
        this._skeleton = null;
    }
});

export function createIndicator(extension) {
    try {
        removeLeftovers(extension?.uuid ?? null);
    } catch (e) {
        logError(e, 'agent-usage: could not check for a leftover copy');
    }
    return new AgentUsageIndicator(extension);
}
