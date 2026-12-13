// Timeout-bounded, cancellable, multi-step subprocess runner with <= 16 KiB stderr capture
// and process-group descendant cleanup (R3-09) via setsid + SIGTERM/SIGKILL on -pgid.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

import {MAX_ACTION_STDERR_BYTES, decodeUntrustedBytes, redactError} from './format.js';

export const ACTION_TIMEOUT_MS = 30_000;

const STDERR_CHUNK_BYTES = 4096;
const STDERR_GRACE_MS = 150;
const KILL_GRACE_MS = 150;
const TRUSTED_SETSID_PATHS = ['/usr/bin/setsid', '/bin/setsid'];
const TRUSTED_KILL_PATHS = ['/usr/bin/kill', '/bin/kill'];

// Strict trusted-path resolution ONLY (R5-08): never fall back to untrusted PATH lookups
// for process-group isolation or group signalling utilities.
export function resolveSetsidBin(trustedPaths = TRUSTED_SETSID_PATHS) {
    if (typeof trustedPaths === 'string')
        return GLib.file_test(trustedPaths, GLib.FileTest.IS_EXECUTABLE) ? trustedPaths : null;
    if (!Array.isArray(trustedPaths))
        return null;
    for (const p of trustedPaths) {
        if (typeof p === 'string' && p.startsWith('/') && GLib.file_test(p, GLib.FileTest.IS_EXECUTABLE))
            return p;
    }
    return null;
}

export function resolveKillBin(trustedPaths = TRUSTED_KILL_PATHS) {
    if (typeof trustedPaths === 'string')
        return GLib.file_test(trustedPaths, GLib.FileTest.IS_EXECUTABLE) ? trustedPaths : null;
    if (!Array.isArray(trustedPaths))
        return null;
    for (const p of trustedPaths) {
        if (typeof p === 'string' && p.startsWith('/') && GLib.file_test(p, GLib.FileTest.IS_EXECUTABLE))
            return p;
    }
    return null;
}

let _selfPgid = null;
function getSelfPgid() {
    if (_selfPgid !== null)
        return _selfPgid;
    try {
        const [ok, bytes] = Gio.File.new_for_path('/proc/self/stat').load_contents(null);
        if (ok && bytes) {
            const text = new TextDecoder().decode(bytes);
            const rp = text.lastIndexOf(')');
            if (rp > 0) {
                const fields = text.slice(rp + 2).trim().split(/\s+/);
                const pgid = Number.parseInt(fields[2] ?? '', 10);
                if (Number.isSafeInteger(pgid) && pgid > 0)
                    _selfPgid = pgid;
            }
        }
    } catch {}
    return _selfPgid ?? -1;
}

function signalProcessGroup(pgid, sig, killBin) {
    if (!Number.isSafeInteger(pgid) || pgid <= 1 || pgid === getSelfPgid() || !killBin)
        return;
    try {
        Gio.Subprocess.new(
            [killBin, `-${sig}`, '--', `-${pgid}`],
            Gio.SubprocessFlags.STDOUT_SILENCE | Gio.SubprocessFlags.STDERR_SILENCE,
        );
    } catch {}
}

function concatBytes(chunks, total) {
    const out = new Uint8Array(total);
    let offset = 0;
    for (const c of chunks) {
        out.set(c, offset);
        offset += c.length;
    }
    return out;
}

export class ActionRunner {
    constructor({resolveSetsid, resolveKill, redactError: redactFn} = {}) {
        this.proc = null;
        this._pgid = null;
        this._cancellable = null;
        this._timerId = 0;
        this._graceId = 0;
        this._killId = 0;
        this._killPgid = null;
        this._killBin = null;
        this._seq = 0;
        this._resolveSetsid = resolveSetsid ?? (() => resolveSetsidBin());
        this._resolveKill = resolveKill ?? (() => resolveKillBin());
        this._redactError = redactFn ?? redactError;
    }

    get active() {
        return this.proc !== null;
    }

    cancel() {
        this._seq++;
        this._clearStepTimers();
        if (this._killId) {
            GLib.source_remove(this._killId);
            this._killId = 0;
        }
        const cancel = this._cancellable;
        const proc = this.proc;
        const pgid = this._pgid;
        const pendingKillPgid = this._killPgid;
        const killBin = this._killBin ?? this._resolveKill();
        this._cancellable = null;
        this.proc = null;
        this._pgid = null;
        this._killPgid = null;
        try {
            cancel?.cancel();
        } catch {}
        if (pendingKillPgid)
            signalProcessGroup(pendingKillPgid, 'KILL', killBin);
        if (pgid)
            signalProcessGroup(pgid, 'KILL', killBin);
        try {
            proc?.force_exit();
        } catch {}
    }

    _clearStepTimers() {
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = 0;
        }
        if (this._graceId) {
            GLib.source_remove(this._graceId);
            this._graceId = 0;
        }
    }

    _terminateGroup(pgid, proc, killBin) {
        if (pgid) {
            signalProcessGroup(pgid, 'TERM', killBin);
            this._killPgid = pgid;
            this._killBin = killBin;
            if (this._killId)
                GLib.source_remove(this._killId);
            this._killId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, KILL_GRACE_MS, () => {
                this._killId = 0;
                const target = this._killPgid;
                this._killPgid = null;
                if (target)
                    signalProcessGroup(target, 'KILL', killBin);
                return GLib.SOURCE_REMOVE;
            });
        }
        try {
            proc?.force_exit();
        } catch {}
    }

    runSteps(steps, {timeoutMs = ACTION_TIMEOUT_MS, setsidBin: setsidOverride, killBin: killOverride, onComplete}) {
        this.cancel();
        const seq = ++this._seq;
        const setsidBin = setsidOverride !== undefined ? setsidOverride : this._resolveSetsid();
        const killBin = killOverride !== undefined ? killOverride : this._resolveKill();
        let completed = false;

        // R16-02 / Neon R16-01: Guarantee single-invocation onComplete & clean state teardown even if
        // stderr decoding or redaction throws unexpectedly so _actionBusy can never get stuck.
        const finishAll = (ok, err, timedOut = false, truncated = false) => {
            if (completed || seq !== this._seq)
                return;
            completed = true;
            this._clearStepTimers();
            this._cancellable = null;
            this.proc = null;
            this._pgid = null;
            let safeErr = '';
            if (!ok) {
                try {
                    safeErr = this._redactError(err, 160, {truncated});
                } catch {
                    safeErr = 'Command failed (output unavailable).';
                }
            }
            onComplete({ok, err: safeErr, timedOut});
        };

        // Fail closed when trusted process-group isolation or signalling utilities are absent (R4-08, R5-08).
        if (!setsidBin || !GLib.file_test(setsidBin, GLib.FileTest.IS_EXECUTABLE)) {
            finishAll(false, 'Cannot run action safely: setsid process-group launcher unavailable.', false);
            return;
        }
        if (!killBin || !GLib.file_test(killBin, GLib.FileTest.IS_EXECUTABLE)) {
            finishAll(false, 'Cannot run action safely: trusted kill utility unavailable.', false);
            return;
        }
        this._killBin = killBin;

        const deadline = GLib.get_monotonic_time() + timeoutMs * 1000;

        const runStep = idx => {
            if (completed || seq !== this._seq)
                return;
            const remainMs = Math.max(50, Math.ceil((deadline - GLib.get_monotonic_time()) / 1000));
            const argv = [setsidBin, '--', ...steps[idx]];
            let proc;
            try {
                proc = Gio.Subprocess.new(
                    argv,
                    Gio.SubprocessFlags.STDOUT_SILENCE | Gio.SubprocessFlags.STDERR_PIPE,
                );
            } catch (e) {
                finishAll(false, e.message ?? `${e}`, false);
                return;
            }
            const cancellable = new Gio.Cancellable();
            const stderr = proc.get_stderr_pipe();
            const pid = Number.parseInt(proc.get_identifier() ?? '', 10);
            const pgid = Number.isSafeInteger(pid) && pid > 1 ? pid : null;
            this.proc = proc;
            this._pgid = pgid;
            this._cancellable = cancellable;

            const errChunks = [];
            let errBytes = 0;
            let errTruncated = false;
            let exited = false;
            let exitOk = false;
            let stderrDone = false;
            let stepSettled = false;

            const settleStep = (timedOut = false, waitErr = null) => {
                if (stepSettled || completed || seq !== this._seq)
                    return;
                stepSettled = true;
                this._clearStepTimers();
                cancellable.cancel();
                try {
                    stderr.close(null);
                } catch {}
                if (timedOut) {
                    this._terminateGroup(pgid, proc, killBin);
                    finishAll(false, 'Timed out; click Refresh to verify current status.', true);
                    return;
                }
                let rawErr = waitErr ?? '';
                if (errBytes > 0) {
                    try {
                        rawErr = decodeUntrustedBytes(concatBytes(errChunks, errBytes));
                    } catch {
                        rawErr = 'Command failed (output unavailable).';
                    }
                }
                if (exitOk && idx + 1 < steps.length) {
                    runStep(idx + 1);
                    return;
                }
                finishAll(exitOk, rawErr, false, errTruncated);
            };

            this._clearStepTimers();
            this._timerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, remainMs, () => {
                this._timerId = 0;
                settleStep(true);
                return GLib.SOURCE_REMOVE;
            });

            const pumpStderr = () => stderr.read_bytes_async(
                STDERR_CHUNK_BYTES, GLib.PRIORITY_DEFAULT, cancellable, (s, res) => {
                    let gbytes;
                    try {
                        gbytes = s.read_bytes_finish(res);
                    } catch {
                        stderrDone = true;
                        if (exited)
                            settleStep(false);
                        return;
                    }
                    if (stepSettled || seq !== this._seq)
                        return;
                    const arr = gbytes.get_data();
                    if (!arr || arr.length === 0) {
                        stderrDone = true;
                        if (exited)
                            settleStep(false);
                        return;
                    }
                    if (errBytes < MAX_ACTION_STDERR_BYTES) {
                        const take = Math.min(arr.length, MAX_ACTION_STDERR_BYTES - errBytes);
                        errChunks.push(arr.slice(0, take));
                        errBytes += take;
                        if (take < arr.length)
                            errTruncated = true;
                    } else {
                        errTruncated = true;
                    }
                    pumpStderr();
                });
            pumpStderr();

            proc.wait_async(cancellable, (p, res) => {
                let waitErr = null;
                try {
                    p.wait_finish(res);
                    exitOk = p.get_successful();
                } catch (e) {
                    exitOk = false;
                    waitErr = e.message ?? `${e}`;
                }
                if (stepSettled || seq !== this._seq)
                    return;
                exited = true;
                if (stderrDone) {
                    settleStep(false, waitErr);
                    return;
                }
                this._graceId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, STDERR_GRACE_MS, () => {
                    this._graceId = 0;
                    settleStep(false, waitErr);
                    return GLib.SOURCE_REMOVE;
                });
            });
        };

        runStep(0);
    }
}
