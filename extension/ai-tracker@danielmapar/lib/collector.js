// Bounded snapshot loader and bounded NDJSON collector stream runner.
// Enforces ownership/mode checks and 1 MiB byte caps BEFORE decoding inputs.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

import {HOME, MAX_FRAME_BYTES} from './format.js';

export {ACTION_TIMEOUT_MS, ActionRunner} from './actionRunner.js';

export const COLLECTOR = GLib.build_filenamev([HOME, '.local', 'bin', 'agent-usage']);
export const COLLECTOR_TIMEOUT_S = 25;

const CHUNK_BYTES = 65536;

function envTruthy(name) {
    const v = (GLib.getenv(name) ?? '').trim().toLowerCase();
    return v === '1' || v === 'true' || v === 'yes' || v === 'on';
}

// Match Rust collector's cache directory resolution: honors AGENT_USAGE_NO_CACHE,
// AGENT_USAGE_CACHE_DIR (empty string disables disk caching cleanly), and absolute XDG_CACHE_HOME.
export function resolveSnapshotPath() {
    if (envTruthy('AGENT_USAGE_NO_CACHE'))
        return null;
    const rawOverride = GLib.getenv('AGENT_USAGE_CACHE_DIR');
    if (rawOverride !== null) {
        const trimmed = rawOverride.trim();
        if (!trimmed || !GLib.path_is_absolute(trimmed))
            return null;
        return GLib.build_filenamev([trimmed, 'last-snapshot.json']);
    }
    const xdg = GLib.getenv('XDG_CACHE_HOME');
    if (xdg && GLib.path_is_absolute(xdg))
        return GLib.build_filenamev([xdg, 'agent-usage', 'last-snapshot.json']);
    return GLib.build_filenamev([HOME, '.cache', 'agent-usage', 'last-snapshot.json']);
}

export const SNAPSHOT = resolveSnapshotPath();

function concatBytes(chunks, total) {
    const out = new Uint8Array(total);
    let offset = 0;
    for (const c of chunks) {
        out.set(c, offset);
        offset += c.length;
    }
    return out;
}

// Validate parent directory + file ownership, non-symlink type, private write bits, and <= 1 MiB size
// BEFORE reading bytes into GNOME Shell memory.
export function loadSnapshot(path, cancellable, onResult) {
    if (!path) {
        onResult(null);
        return;
    }
    const file = Gio.File.new_for_path(path);
    const parent = file.get_parent();
    if (!parent) {
        onResult(null);
        return;
    }
    let currentUid;
    try {
        currentUid = Gio.Credentials.new().get_unix_user();
    } catch {
        onResult(null);
        return;
    }
    const dirAttrs = 'standard::type,standard::is-symlink,unix::uid,unix::mode';
    const fileAttrs = 'standard::size,standard::type,standard::is-symlink,unix::uid,unix::mode';

    parent.query_info_async(dirAttrs, Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, GLib.PRIORITY_DEFAULT, cancellable, (d, dres) => {
        let dirInfo;
        try {
            dirInfo = d.query_info_finish(dres);
        } catch {
            onResult(null);
            return;
        }
        if (cancellable.is_cancelled()) {
            onResult(null);
            return;
        }
        const dirUid = dirInfo.get_attribute_uint32('unix::uid');
        const dirMode = dirInfo.get_attribute_uint32('unix::mode');
        if (dirInfo.get_is_symlink() || dirInfo.get_file_type() !== Gio.FileType.DIRECTORY ||
            dirUid !== currentUid || (dirMode & 0o022) !== 0) {
            onResult(null);
            return;
        }
        file.query_info_async(fileAttrs, Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, GLib.PRIORITY_DEFAULT, cancellable, (f, res) => {
            let info;
            try {
                info = f.query_info_finish(res);
            } catch {
                onResult(null);
                return;
            }
            if (cancellable.is_cancelled()) {
                onResult(null);
                return;
            }
            const size = info.get_size();
            const fileUid = info.get_attribute_uint32('unix::uid');
            const fileMode = info.get_attribute_uint32('unix::mode');
            if (info.get_is_symlink() || info.get_file_type() !== Gio.FileType.REGULAR ||
                fileUid !== currentUid || (fileMode & 0o022) !== 0 ||
                size <= 0 || size > MAX_FRAME_BYTES) {
                onResult(null);
                return;
            }
            f.read_async(GLib.PRIORITY_DEFAULT, cancellable, (f2, rres) => {
                let stream;
                try {
                    stream = f2.read_finish(rres);
                } catch {
                    onResult(null);
                    return;
                }
                const chunks = [];
                let total = 0;
                const finish = data => {
                    try {
                        stream.close(null);
                    } catch {}
                    onResult(data);
                };
                const pump = () => stream.read_bytes_async(CHUNK_BYTES, GLib.PRIORITY_DEFAULT, cancellable, (s, bres) => {
                    let gbytes;
                    try {
                        gbytes = s.read_bytes_finish(bres);
                    } catch {
                        finish(null);
                        return;
                    }
                    const arr = gbytes.get_data();
                    if (!arr || arr.length === 0) {
                        try {
                            const text = new TextDecoder().decode(concatBytes(chunks, total));
                            finish(JSON.parse(text));
                        } catch {
                            finish(null);
                        }
                        return;
                    }
                    total += arr.length;
                    if (total > MAX_FRAME_BYTES) {
                        finish(null);
                        return;
                    }
                    chunks.push(new Uint8Array(arr));
                    pump();
                });
                pump();
            });
        });
    });
}

// Only request account usage. Apply the 1 MiB per-line byte bound BEFORE decoding.
export function startCollectorStream({collectorPath = COLLECTOR, timeoutS = COLLECTOR_TIMEOUT_S, onLine, onFinish}) {
    const proc = Gio.Subprocess.new([collectorPath, '--stream', '--account-only'],
        Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
    const cancellable = new Gio.Cancellable();
    const stdout = proc.get_stdout_pipe();
    const decoder = new TextDecoder();
    const started = GLib.get_monotonic_time();
    const elapsed = () => (GLib.get_monotonic_time() - started) / 1e6;

    let done = false;
    let timedOut = false;
    let lineChunks = [];
    let lineLen = 0;
    let oversized = false;
    let sawOversized = false;

    const handle = {
        proc,
        cancellable,
        watchdogId: 0,
        cancel() {
            if (done)
                return;
            done = true;
            if (handle.watchdogId) {
                GLib.source_remove(handle.watchdogId);
                handle.watchdogId = 0;
            }
            cancellable.cancel();
            try {
                stdout.close(null);
            } catch {}
            try {
                proc.force_exit();
            } catch {}
        },
    };

    const finish = error => {
        if (done)
            return;
        done = true;
        if (handle.watchdogId) {
            GLib.source_remove(handle.watchdogId);
            handle.watchdogId = 0;
        }
        try {
            stdout.close(null);
        } catch {}
        onFinish({error, timedOut, sawOversized, elapsed: elapsed()});
    };

    handle.watchdogId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, timeoutS, () => {
        handle.watchdogId = 0;
        timedOut = true;
        try {
            proc.force_exit();
        } catch {}
        cancellable.cancel();
        finish(null);
        return GLib.SOURCE_REMOVE;
    });

    const flushLine = () => {
        if (oversized) {
            oversized = false;
            sawOversized = true;
            lineChunks = [];
            lineLen = 0;
            return;
        }
        if (lineLen === 0)
            return;
        const text = decoder.decode(concatBytes(lineChunks, lineLen));
        lineChunks = [];
        lineLen = 0;
        onLine(text, elapsed());
    };

    const pump = () => stdout.read_bytes_async(CHUNK_BYTES, GLib.PRIORITY_DEFAULT, cancellable, (s, res) => {
        let gbytes;
        try {
            gbytes = s.read_bytes_finish(res);
        } catch (e) {
            finish(e);
            return;
        }
        if (done)
            return;
        const arr = gbytes.get_data();
        if (!arr || arr.length === 0) {
            flushLine();
            if (!timedOut && proc.get_identifier() !== null) {
                proc.wait_async(cancellable, (p, wres) => {
                    try {
                        p.wait_finish(wres);
                    } catch {}
                    finish(null);
                });
                return;
            }
            finish(null);
            return;
        }
        let start = 0;
        for (let i = 0; i < arr.length; i++) {
            if (arr[i] !== 0x0a)
                continue;
            const segLen = i - start;
            if (!oversized && segLen > 0) {
                if (lineLen + segLen > MAX_FRAME_BYTES) {
                    oversized = true;
                    lineChunks = [];
                    lineLen = 0;
                } else {
                    lineChunks.push(arr.slice(start, i));
                    lineLen += segLen;
                }
            }
            flushLine();
            start = i + 1;
        }
        if (start < arr.length && !oversized) {
            const tailLen = arr.length - start;
            if (lineLen + tailLen > MAX_FRAME_BYTES) {
                oversized = true;
                sawOversized = true;
                lineChunks = [];
                lineLen = 0;
            } else {
                lineChunks.push(arr.slice(start));
                lineLen += tailLen;
            }
        }
        pump();
    });
    pump();

    return handle;
}
