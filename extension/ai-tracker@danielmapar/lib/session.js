// Streaming collector orchestration, cross-account isolation, action execution, and animation sync.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import St from 'gi://St';

import {syncStatusMarks, updateFooter} from './chrome.js';
import {COLLECTOR, COLLECTOR_TIMEOUT_S, startCollectorStream} from './collector.js';
import {CODEX_STOP_STRAY_BIN, DIM, RECHECK_MS, TABS} from './constants.js';
import {nowS, num, parseCollectionDay, tildify} from './format.js';
import {accountIdentity, buildModel, isVerifiedPostSwitchAccount} from './model.js';
import {schedulePrewarm} from './pages.js';
import {rexModel} from './rexModel.js';

export function syncAnimations(host) {
    const open = host.menu.isOpen && !host._destroyed;
    const busy = host._streamHandle !== null;
    const animations = St.Settings.get().enable_animations;

    if (open && busy)
        host._progress.start();
    else
        host._progress.stop();

    const icon = host._refreshIcon;
    if (open && busy && animations) {
        if (!icon.get_transition('rotation-angle-z')) {
            icon.rotation_angle_z = 0;
            icon.ease({rotation_angle_z: 360, duration: 900, mode: Clutter.AnimationMode.LINEAR, repeatCount: -1});
        }
    } else {
        icon.remove_all_transitions();
        icon.rotation_angle_z = 0;
    }
    host._refreshButton.reactive = !busy;
    if (busy)
        host._refreshButton.add_style_pseudo_class('insensitive');
    else
        host._refreshButton.remove_style_pseudo_class('insensitive');

    const sk = host._skeleton;
    if (sk) {
        if (open && animations) {
            if (!sk.get_transition('opacity')) {
                sk.opacity = 255;
                sk.ease({
                    opacity: 110, duration: 850, mode: Clutter.AnimationMode.EASE_IN_OUT_SINE,
                    repeatCount: -1, autoReverse: true,
                });
            }
        } else {
            sk.remove_all_transitions();
            sk.opacity = 255;
        }
    }
    updateFooter(host);
}

// Protect against cross-account leakage when pending frames carry another account's cached parts.
export function sanitizePendingAccounts(prevData, data, pending) {
    if (!pending.size || !prevData)
        return data;
    let out = data;
    for (const t of TABS) {
        const curD = data[t.key];
        const prevD = prevData[t.key];
        if (!curD || typeof curD !== 'object' || !prevD || typeof prevD !== 'object')
            continue;
        const curId = accountIdentity(curD.account);
        const prevId = accountIdentity(prevD.account);
        const switched = Boolean(prevD.account?.logged_in) !== Boolean(curD.account?.logged_in) ||
            (curId && prevId && curId !== prevId);
        if (!switched)
            continue;
        const copy = {...curD};
        if (pending.has(`${t.key}.usage`))
            copy.usage = null;
        if (t.key === 'codex' && pending.has('codex.tokens'))
            copy.tokens = null;
        if (out === data)
            out = {...data};
        out[t.key] = copy;
    }
    return out;
}

export function rebuildModels(host) {
    if (!host._data)
        return;
    // R4-10 & R5-09: Parse civil-date ("YYYY-MM-DD") and numeric collection-day metadata BEFORE
    // falling back to collected_at or generated_at so streams spanning midnight never resurface yesterday.
    const collDay = parseCollectionDay(
        host._data._meta?.collection_day ?? host._data._meta?.day ?? host._data.collection_day,
    );
    const collAt = num(host._data._meta?.collected_at ?? host._data.collected_at);
    const genTs = num(host._data.generated_at);
    const snapshotDay = Number.isFinite(collDay) ? collDay
        : (Number.isFinite(collAt) ? collAt : (Number.isFinite(genTs) ? genTs : null));
    const midnight = host._localMidnight();
    const hasStopStrayHelper = typeof host._hasStopStrayHelper === 'function'
        ? host._hasStopStrayHelper()
        : GLib.file_test(CODEX_STOP_STRAY_BIN, GLib.FileTest.IS_EXECUTABLE);
    const opts = {snapshotDay, midnight, hasStopStrayHelper};
    host._renderedDay = midnight;
    host._models = {};
    for (const t of TABS) {
        const d = host._data[t.key];
        host._models[t.key] = d && typeof d === 'object'
            ? buildModel(t.key, d, host._pending, host._unfinished, opts) : null;
    }
}

// Live midnight rollover guard (R3-11): invalidate already-rendered daily totals when local day
// rolls over on tick or menu reopen, even if the collector refresh fails or has not finished.
export function checkDayRollover(host) {
    if (!host._data || host._destroyed)
        return false;
    const todayMidnight = host._localMidnight();
    if (host._renderedDay && host._renderedDay === todayMidnight)
        return false;
    host._dataGen++;
    rebuildModels(host);
    host._render('patch');
    return true;
}

// Purge account-scoped fields immediately when confirming Switch… (R3-03) while keeping
// machine-local transcript totals (Claude/Gemini) and local worker rows intact.
function purgeProviderAccount(data, key, unavailMsg = null) {
    if (!data || typeof data !== 'object')
        return data;
    const cur = data[key];
    if (!cur || typeof cur !== 'object')
        return data;
    const copy = {...cur};
    copy.account = unavailMsg
        ? {logged_in: false, observation: 'unavailable', error: unavailMsg}
        : null;
    copy.usage = unavailMsg
        ? {error: 'Refresh to verify limits for the active account.'}
        : null;
    if (key === 'codex')
        copy.tokens = null;
    return {...data, [key]: copy};
}

function hasStaleSwitchRun(host) {
    if (!host._switchPending?.size)
        return false;
    for (const afterRun of host._switchPending.values()) {
        if (host._runSeq <= afterRun)
            return true;
    }
    return false;
}

export function beginAccountSwitch(host, tab) {
    const key = tab.key;
    // R4-02: Record the active collector generation watermark AND cancel any in-flight pre-switch
    // stream immediately so an older run can never overwrite the switched provider with Account A.
    host._switchPending.set(key, host._runSeq);
    if (host._streamHandle) {
        host._streamHandle.cancel();
        host._streamHandle = null;
    }
    host._prevPct[key] = new Map();
    if (host._data) {
        host._data = purgeProviderAccount(host._data, key, null);
        host._pending.add(`${key}.account`);
        host._pending.add(`${key}.usage`);
        if (key === 'codex')
            host._pending.add('codex.tokens');
        host._dataGen++;
        rebuildModels(host);
        host._render('patch');
    }
    host._openTerminal(['sh', '-c', tab.switchScript, host._tool(tab.tool)]);
}

// Re-enter calm checking state for any provider awaiting post-switch identity verification on reopen.
export function prepareSwitchPendingOnOpen(host) {
    if (!host._switchPending.size || !host._data)
        return;
    let changed = false;
    for (const key of host._switchPending.keys()) {
        host._data = purgeProviderAccount(host._data, key, null);
        host._pending.add(`${key}.account`);
        host._pending.add(`${key}.usage`);
        if (key === 'codex')
            host._pending.add('codex.tokens');
        changed = true;
    }
    if (changed) {
        host._dataGen++;
        rebuildModels(host);
        host._render('patch');
    }
}

export function refreshCollector(host) {
    if (host._destroyed)
        return;
    if (host._streamHandle) {
        if ((host._rexSettling && host._runSeq <= host._rexSettling.afterRun) || hasStaleSwitchRun(host))
            host._queuedRecheck = true;
        host._syncAnimations();
        return;
    }
    const runSeq = ++host._runSeq;
    if (host._recheckId) {
        GLib.source_remove(host._recheckId);
        host._recheckId = 0;
    }
    if (host._data && !host._stale) {
        host._stale = true;
        host._setContentOpacity(DIM, true);
    }
    if (!GLib.file_test(COLLECTOR, GLib.FileTest.IS_EXECUTABLE)) {
        host._fail('Collector not found', `Expected an executable at ${tildify(COLLECTOR)}.`);
        return;
    }
    let frames = 0;
    let complete = false;
    let junk = false;
    host._runFrames = 0;

    let handle;
    try {
        handle = startCollectorStream({
            collectorPath: COLLECTOR,
            timeoutS: COLLECTOR_TIMEOUT_S,
            onLine: (line, secs) => {
                if (host._destroyed || host._streamHandle !== handle)
                    return;
                let data;
                try {
                    data = JSON.parse(line);
                } catch {
                    data = null;
                }
                if (data && typeof data === 'object' && TABS.some(t => data[t.key])) {
                    const pending = Array.isArray(data.pending) ? data.pending.map(p => `${p}`) : [];
                    try {
                        host._fromDisk = false;
                        host._accept(data, secs, pending, null, runSeq);
                        frames++;
                        complete = pending.length === 0;
                    } catch (e) {
                        logError(e, 'agent-usage: could not show a frame');
                        junk = true;
                    }
                } else if (line.trim()) {
                    junk = true;
                }
            },
            onFinish: ({error, timedOut, sawOversized, elapsed}) => {
                if (host._destroyed || host._streamHandle !== handle)
                    return;
                const proc = handle.proc;
                host._streamHandle = null;
                if (error instanceof GLib.Error && error.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED))
                    return;
                if (host._actionMsg?.level === 'ok' && !host._rexSettling)
                    host._actionMsg = null;
                if (complete) {
                    if (host._stale) {
                        host._stale = false;
                        host._content.translation_x = 0;
                        host._content.translation_y = 0;
                        host._setContentOpacity(255);
                    }
                    host._fetchSecs = elapsed;
                    if (host._rexSettling)
                        host._renderRex();
                    host._syncAnimations();
                    if (host._queuedRecheck && host.menu.isOpen) {
                        host._queuedRecheck = false;
                        host._refresh();
                    }
                    return;
                }
                const requeue = host._queuedRecheck && host.menu.isOpen;
                host._queuedRecheck = false;
                if (frames && host._pending.size) {
                    host._unfinished = new Set(host._pending);
                    host._pending = new Set();
                    rebuildModels(host);
                    host._render('patch');
                }
                if (timedOut)
                    host._fail('Collector timed out', `No complete answer within ${COLLECTOR_TIMEOUT_S} s.`);
                else if (error)
                    host._fail('Could not read usage data', error.message ?? `${error}`);
                else if (frames)
                    host._fail('Collector stopped early', 'Some parts did not finish loading.');
                else if (sawOversized)
                    host._fail('Could not read usage data', 'The collector output exceeded the 1 MiB safety limit.');
                else if (junk)
                    host._fail('Could not read usage data', 'The collector printed something that is not JSON.');
                else {
                    const status = proc.get_identifier() === null && proc.get_if_exited() ? proc.get_exit_status() : null;
                    host._fail('Could not read usage data', status
                        ? `The collector exited with status ${status}.` : 'The collector printed nothing.');
                }
                if (requeue && !host._destroyed && host.menu.isOpen)
                    host._refresh();
            },
        });
    } catch (e) {
        host._fail('Could not start the collector', e.message ?? `${e}`);
        return;
    }
    host._streamHandle = handle;
    host._syncAnimations();
    if (host._rexSettling)
        host._renderRex();
}

export function acceptFrame(host, data, secs, pending = [], reason = null, runSeq = 0) {
    const before = host._pending;
    const nextPending = new Set(pending);
    let safeData = sanitizePendingAccounts(host._data, data, nextPending);
    const liveRun = reason !== 'init';
    // R4-02 & R5-02: Only a strictly newer live run (runSeq > afterRun) with an affirmative
    // verified signed-in identity or verified signed-out state may clear _switchPending.
    // Pre-switch runs and unavailable/unverified identity responses keep protection active.
    if (host._switchPending.size) {
        for (const [key, afterRun] of [...host._switchPending.entries()]) {
            const freshRun = liveRun && Number.isFinite(runSeq) && runSeq > afterRun;
            const acc = safeData[key]?.account;
            const verified = freshRun && !nextPending.has(`${key}.account`) && isVerifiedPostSwitchAccount(acc);
            if (!verified) {
                const unavail = freshRun && !nextPending.has(`${key}.account`) &&
                    (acc?.observation === 'unavailable' || acc?.observation === 'unverified' || Boolean(acc?.error));
                safeData = purgeProviderAccount(
                    safeData,
                    key,
                    unavail ? (acc?.error ?? 'Account status unavailable — refresh to verify') : null,
                );
                if (!unavail) {
                    nextPending.add(`${key}.account`);
                    nextPending.add(`${key}.usage`);
                    if (key === 'codex')
                        nextPending.add('codex.tokens');
                }
            } else {
                const cur = safeData[key];
                if (cur && typeof cur === 'object') {
                    let copy = null;
                    if (nextPending.has(`${key}.usage`))
                        copy = {...cur, usage: null};
                    if (key === 'codex' && nextPending.has('codex.tokens'))
                        copy = {...(copy ?? cur), tokens: null};
                    if (copy)
                        safeData = {...safeData, [key]: copy};
                }
                if (!nextPending.has(`${key}.usage`) && (key !== 'codex' || !nextPending.has('codex.tokens')))
                    host._switchPending.delete(key);
            }
        }
    }
    host._pending = nextPending;
    host._unfinished = new Set();
    host._freshened = new Set([...before].filter(p => !host._pending.has(p)));
    const firstFrame = host._runFrames === 0;
    host._data = safeData;
    host._dataGen++;
    host._fetchedAt = num(safeData.generated_at) || nowS();
    host._fetchSecs = secs;
    host._lastError = null;
    rebuildModels(host);

    const rexUnreadable = safeData.rex?.state === 'unreadable';
    if (liveRun) {
        host._providerFetchedMono = GLib.get_monotonic_time();
        if (rexUnreadable) {
            if (host._rexSettling)
                host._resolveRexSettling(runSeq, false);
            else if (host._rexModel)
                host._rexSettling = {id: null, afterRun: 0, failed: false, unverified: true};
            if (host._actionMsg?.level === 'ok' && host._rexSettling?.unverified)
                host._actionMsg = null;
        } else {
            host._resolveRexSettling(runSeq, true);
            if (!host._rexSettling && (firstFrame || host._freshened.has('rex.live')))
                host._rexFetchedMono = GLib.get_monotonic_time();
        }
    }
    if (!rexUnreadable)
        host._rexModel = rexModel(safeData.rex);
    host._stale = false;
    host._render(reason ?? (host._runFrames++ === 0 ? 'data' : 'patch'));
    if (host.menu.isOpen)
        host._scheduleFitViewport();
    schedulePrewarm(host);
}

export function failCollector(host, title, detail) {
    host._lastError = {title, detail, at: nowS()};
    host._resolveRexSettling(host._runSeq, false);
    if (host._actionMsg?.level === 'ok' && (!host._rexSettling || host._rexSettling.unverified))
        host._actionMsg = null;
    if (host._data) {
        let changed = false;
        if (host._switchPending.size) {
            for (const key of host._switchPending.keys()) {
                host._data = purgeProviderAccount(host._data, key, 'Refresh failed — account unverified');
                host._pending.delete(`${key}.account`);
                host._pending.delete(`${key}.usage`);
                if (key === 'codex')
                    host._pending.delete('codex.tokens');
            }
            changed = true;
        }
        if (host._renderedDay && host._renderedDay !== host._localMidnight())
            changed = true;
        if (changed) {
            host._dataGen++;
            rebuildModels(host);
            host._render('patch');
        }
        host._stale = false;
        host._setContentOpacity(255, true);
        syncStatusMarks(host);
        host._renderRex();
        host._syncAnimations();
    } else {
        host._render('error');
    }
}

export function runAction(host, a) {
    const steps = Array.isArray(a.steps) && a.steps.length ? a.steps : [a.argv];
    const isRex = a.id.startsWith('rex-');
    host._actionBusy = a.id;
    if (isRex)
        host._rexErr = null;
    else
        host._actionErr = null;
    host._actionMsg = {text: a.busy ?? `${a.label}…`, level: 'busy'};
    host._render('patch');

    host._actionRunner.runSteps(steps, {
        timeoutMs: host._actionTimeoutMs,
        onComplete: ({ok, err, timedOut}) => {
            if (host._destroyed)
                return;
            host._actionBusy = null;
            const errObj = ok ? null : {id: a.id, text: err || 'The command failed.'};
            if (isRex) {
                host._rexErr = errObj;
                host._rexSettling = {
                    id: a.id, afterRun: host._runSeq, failed: !ok, unverified: Boolean(timedOut),
                };
            } else {
                host._actionErr = errObj;
            }
            host._actionMsg = ok
                ? {text: `${a.done} · checking…`, level: 'ok'}
                : timedOut
                    ? {text: `${a.label} timed out · unverified`, level: 'bad'}
                    : {text: `${a.label} failed`, level: 'bad'};
            host._render('patch');
            if (ok || isRex || timedOut)
                host._recheckLater(a.recheckMs ?? RECHECK_MS);
        },
    });
}
