// End-to-end tests of the widget (extension/ai-tracker@danielmapar/ui.js) in a real GNOME Shell 50.
// Runs only inside verify/run.sh's sandbox (started by verify/e2e.sh): headless shell, throwaway
// HOME, a fake collector serving made-up scenarios, and fake systemctl / systemd-run / terminals
// that record what they were asked to run. Nothing here signs in or out, opens a browser or
// touches a real service.
//
// Each test drives the widget like a person would (open the menu, switch tabs, click buttons) and
// checks what is on screen and which commands were run. Results: e2e-results.json, checks.txt and
// one screenshot per test in the output folder.
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';

const HOME = GLib.get_home_dir();
const SC = `${HOME}/scenarios`;
const OUT = GLib.getenv('AU_OUT');
const log = (...a) => console.log('AUE2E', ...a);
const sleep = ms => new Promise(r => GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => { r(); return GLib.SOURCE_REMOVE; }));
const write = (p, s) => GLib.file_set_contents(p, s);
const readText = p => { try { return new TextDecoder().decode(GLib.file_get_contents(p)[1]); } catch { return ''; } };
const exists = p => GLib.file_test(p, GLib.FileTest.EXISTS);

// ---------- scenarios and recorded commands ----------

const scenario = (name, delay = 0.15) => { write(`${SC}/current`, name); write(`${SC}/delay`, `${delay}`); };
// A scenario made from another one, changed by `mutate(data)`.
function custom(name, base, mutate) {
    const d = JSON.parse(readText(`${SC}/${base}.json`));
    mutate(d);
    write(`${SC}/${name}.json`, JSON.stringify(d));
    return name;
}
const runs = () => (readText(`${SC}/runs.log`).match(/^start/gm) ?? []).length;
const actions = () => readText(`${SC}/actions.log`);
const clearActions = () => { write(`${SC}/actions.log`, ''); if (exists(`${SC}/terminal-last.args`)) GLib.unlink(`${SC}/terminal-last.args`); };
const terminalArgs = () => readText(`${SC}/terminal-last.args`).split('\0').slice(0, -1);
const nowS = () => Math.floor(Date.now() / 1000);
const clock = s => GLib.DateTime.new_from_unix_local(s).format('%H:%M');

// ---------- assertions ----------

class Failure extends Error {}
const ok = (cond, what) => { if (!cond) throw new Failure(what); };
const eq = (got, want, what) => {
    if (JSON.stringify(got) !== JSON.stringify(want))
        throw new Failure(`${what}: got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
};

async function waitFor(cond, what, ms = 6000) {
    const end = Date.now() + ms;
    while (!cond()) {
        if (Date.now() > end)
            throw new Failure(`timed out waiting for: ${what}`);
        await sleep(25);
    }
}

// ---------- reading the screen ----------

function walk(actor, fn) {
    fn(actor);
    for (const c of actor.get_children())
        walk(c, fn);
}

// Every label a person can see in `root`, in order.
function visibleTexts(root) {
    const out = [];
    walk(root, a => {
        if (a instanceof St.Label && a.mapped && a.text)
            out.push(a.text);
        else if (a instanceof St.Button && a.mapped && a.label) // its label child is internal
            out.push(a.label);
    });
    return out;
}

function buttonsIn(root, re) {
    const out = [];
    walk(root, a => {
        if (a instanceof St.Button && a.mapped && [a.label ?? '', a.accessible_name ?? '', ...visibleTexts(a)].some(t => re.test(t)))
            out.push(a);
    });
    return out;
}

async function shot(name, actor) {
    const [x, y] = actor.get_transformed_position();
    const [w, h] = actor.get_transformed_size();
    if (!(w >= 2 && h >= 2))
        return;
    const file = Gio.File.new_for_path(`${OUT}/${name}.png`);
    const stream = file.replace(null, false, Gio.FileCreateFlags.REPLACE_DESTINATION, null);
    const pad = 10;
    await new Promise((resolve, reject) => new Shell.Screenshot().screenshot_area(
        Math.max(0, Math.floor(x) - pad), Math.max(0, Math.floor(y) - pad), Math.ceil(w) + 2 * pad, Math.ceil(h) + 2 * pad,
        stream, (o, r) => { try { o.screenshot_area_finish(r); resolve(); } catch (e) { reject(e); } }));
    stream.close(null);
}

function runCommand(argv) {
    const p = Gio.Subprocess.new(argv, Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_MERGE);
    return new Promise((resolve, reject) => p.communicate_utf8_async('', null, (proc, res) => {
        try {
            const [, out] = proc.communicate_utf8_finish(res);
            resolve({status: proc.get_exit_status(), out: out ?? ''});
        } catch (e) {
            reject(e);
        }
    }));
}

const clipboardText = () => new Promise(r => St.Clipboard.get_default().get_text(St.ClipboardType.CLIPBOARD, (_c, t) => r(t)));

// What the AI Tracker app does to open the menu: a real D-Bus call from another process.
const appOpen = () => runCommand(['gdbus', 'call', '--session', '--dest', 'org.gnome.Shell',
    '--object-path', '/io/github/danielmapar/AiTracker', '--method', 'io.github.danielmapar.AiTracker.Open']);
// Our widgets in the top bar (any build, or the old "Agent Usage" extension's).
const widgetsInPanel = () => Object.values(Main.panel.statusArea)
    .filter(a => a.constructor.name === 'AgentUsageIndicator' || a.accessible_name === 'Agent Usage').length;

// ---------- the suite ----------

const TESTS = [];
const test = (group, name, fn, timeout = 20000) => TESTS.push({group, name, fn, timeout});

export default class E2EExtension extends Extension {
    enable() {
        this._main().catch(e => { logError(e, 'AUE2E crashed'); write(`${OUT}/DONE`, `error ${e}`); });
    }

    disable() {}

    async _load(tag = '') {
        const mod = await import(`file://${this.path}/ui.js${tag}`);
        const ind = mod.createIndicator(this);
        Main.panel.addToStatusArea(`${this.uuid}${tag}`, ind);
        // timing of every frame the widget draws, for the performance tests
        const accept = ind._accept.bind(ind);
        ind.__frameMs = [];
        ind._accept = (...a) => {
            const t0 = GLib.get_monotonic_time();
            accept(...a);
            ind.__frameMs.push((GLib.get_monotonic_time() - t0) / 1000);
        };
        return ind;
    }

    // Helpers bound to the indicator under test.
    _ctx() {
        const self = this;
        const ind = () => self.ind;
        const menu = () => ind().menu.actor;
        const c = {
            get ind() { return ind(); },
            menu,
            text: () => visibleTexts(menu()).join('\n'),
            has: re => re.test(visibleTexts(menu()).join('\n')),
            button: re => buttonsIn(menu(), re)[0] ?? null,
            buttons: re => buttonsIn(menu(), re),
            open: () => ind().menu.open(false),
            close: () => ind().menu.close(false),
            tab: k => ind().selectTab ? ind().selectTab(k) : ind()._selectTab(k),
            model: k => ind()._models?.[k],
            row: (k, name) => ind()._models?.[k]?.remote.rows.find(r => r.name === name),
            idle: () => waitFor(() => ind()._proc === null, 'the collector run to finish', 30000),
            // Open the menu on scenario `name` and wait until its run has finished and drawn.
            async settle() {
                await sleep(300);
                for (const r of c.ind._allRings()) // rings count up when drawn: read final values
                    r.ring.finish();
                await sleep(150);
            },
            async show(name, tabKey = 'claude', delay = 0.1) {
                c.close(); // an open menu does not fetch again
                await c.idle();
                scenario(name, delay);
                c.tab(tabKey);
                c.open();
                await c.idle();
                await c.settle();
            },
            async click(re, what) {
                const b = c.button(re);
                ok(b, `no button matching ${re} (${what ?? ''})`);
                b.emit('clicked', 1);
                await sleep(60);
                return b;
            },
            expectText(re, what) { ok(c.has(re), `${what ?? 'text'}: ${re} not on screen. Visible: ${c.text().replace(/\n/g, ' | ').slice(0, 700)}`); },
            expectNoText(re, what) { ok(!c.has(re), `${what ?? 'text'}: ${re} should not be on screen`); },
        };
        return c;
    }

    async _reset(c) {
        c.close();
        await waitFor(() => c.ind._proc === null && !c.ind._actionBusy && !c.ind._recheckId, 'widget to settle', 12000);
        c.ind._rexSettling = null;
        c.ind._rexErr = null;
        c.ind._actionMsg = null;
        c.ind._actionErr = null;
        if (c.ind._rexExpanded)
            c.ind._rexExpanded = false;
        c.tab('claude');
        clearActions();
        if (exists(`${SC}/action-fail`))
            GLib.unlink(`${SC}/action-fail`);
        await sleep(150);
    }

    async _main() {
        await sleep(2500);
        const wantScale = parseFloat(GLib.getenv('AU_SCALE') || '0');
        if (wantScale > 1) {
            const dcCall = (method, params) => new Promise((resolve, reject) =>
                Gio.DBus.session.call(
                    'org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig',
                    'org.gnome.Mutter.DisplayConfig', method,
                    params, null, Gio.DBusCallFlags.NONE, -1, null,
                    (conn, r) => {
                        try { resolve(conn.call_finish(r)); } catch (e) { reject(e); }
                    }));
            const res = await dcCall('GetCurrentState', null);
            const [serial, monitors] = res.recursiveUnpack();
            const mon = monitors[0];
            const connector = mon[0][0];
            const mode = mon[1].find(m => m[6]['is-current']) ?? mon[1][0];
            await dcCall('ApplyMonitorsConfig',
                new GLib.Variant('(uua(iiduba(ssa{sv}))a{sv})', [
                    serial, 1, [[0, 0, wantScale, 0, true, [[connector, mode[0], {}]]]],
                    {'layout-mode': new GLib.Variant('u', 2)},
                ]));
            await sleep(800);
        }
        Main.overview.hide();
        await sleep(800);
        this.ind = await this._load();
        await sleep(800);
        defineTests(this);
        // AU_E2E_ONLY=<regex>: run only the tests whose "group › name" matches (sh verify/e2e.sh)
        const only = GLib.getenv('AU_E2E_ONLY');
        if (only) {
            const re = new RegExp(only, 'i');
            TESTS.splice(0, TESTS.length, ...TESTS.filter(t => re.test(`${t.group} › ${t.name}`)));
        }
        const c = this._ctx();
        const results = [];
        let i = 0;
        for (const t of TESTS) {
            i++;
            const t0 = Date.now();
            let status = 'PASS', error = null;
            try {
                await Promise.race([
                    t.fn(c),
                    sleep(t.timeout).then(() => { throw new Failure(`test took longer than ${t.timeout / 1000} s`); }),
                ]);
            } catch (e) {
                if (e?.skip) {
                    status = 'SKIP';
                    error = e.message;
                } else {
                    status = 'FAIL';
                    error = e instanceof Failure ? e.message : `${e}\n${e?.stack ?? ''}`;
                }
            }
            const slug = `${String(i).padStart(2, '0')}-${t.name.toLowerCase().replace(/[^a-z0-9]+/g, '-').slice(0, 60)}`;
            try {
                if (this.ind?.menu?.isOpen)
                    await shot(slug, this.ind.menu.actor);
            } catch {}
            results.push({group: t.group, name: t.name, status, ms: Date.now() - t0, error});
            log(status, `${t.group} › ${t.name}`, error ?? '');
            try {
                await this._reset(c);
            } catch (e) {
                log('reset failed', `${e}`);
            }
        }
        write(`${OUT}/e2e-results.json`, JSON.stringify(results, null, 1));
        write(`${OUT}/checks.txt`, results.map(r => `${r.status} ${r.group} › ${r.name}${r.error ? `\n    ${r.error.split('\n')[0]}` : ''}`).join('\n') + '\n');
        write(`${OUT}/DONE`, results.some(r => r.status === 'FAIL') ? 'checks failed' : 'ok');
        log('done');
    }
}

const skip = msg => Object.assign(new Error(msg), {skip: true});

function defineTests(ext) {
    // ---------------- startup and fetch policy ----------------
    test('Startup', 'shows the saved snapshot\'s warning dot at login, without fetching', async c => {
        ok(c.ind._fromDisk, 'snapshot loaded from disk');
        ok(c.ind._badge.visible, 'panel dot visible');
        ok(c.ind._badge.has_style_class_name('au-level-bad'), 'panel dot is red for the saved trouble');
        eq(runs(), 0, 'collector runs before any click');
    });

    test('Startup', 'the first open shows the saved numbers instantly, dimmed, while they update', async c => {
        scenario('stream');
        c.open();
        await sleep(40);
        ok(c.ind._data !== null, 'data on screen at once');
        ok(c.ind._content.opacity < 255, 'saved snapshot dimmed while refreshing');
        await waitFor(() => c.ind._pending.size > 0, 'first streamed frame');
        c.expectText(/updating…/, 'loading parts marked');
        await c.idle();
    });

    test('Fetch policy', 'opening the menu runs the collector exactly once, in streaming mode', async c => {
        const before = runs();
        await c.show('healthy');
        eq(runs() - before, 1, 'runs per open');
        ok(/start healthy --stream/.test(readText(`${SC}/runs.log`)), 'run used --stream');
    });

    test('Fetch policy', 'nothing runs while the menu stays closed: no fetch, no timers', async c => {
        await c.show('healthy');
        c.close();
        const before = runs();
        await sleep(6000);
        eq(runs(), before, 'collector runs while closed');
        eq([c.ind._tickId, c.ind._watchdogId, c.ind._recheckId], [0, 0, 0], 'timers left running (tick, watchdog, re-check)');
    }, 15000);

    test('Fetch policy', 'reopening while a run is still going does not start a second one', async c => {
        scenario('healthy', 1.2);
        const before = runs();
        c.open(); await sleep(150); c.close(); await sleep(100); c.open();
        await c.idle();
        eq(runs() - before, 1, 'runs');
    });

    test('Fetch policy', 'Refresh runs it again once, even when clicked twice quickly', async c => {
        await c.show('healthy');
        scenario('two', 0.6);
        const before = runs();
        c.ind._refreshButton.emit('clicked', 1);
        await sleep(50);
        c.ind._refreshButton.emit('clicked', 1);
        await c.idle();
        await c.settle();
        eq(runs() - before, 1, 'runs after two clicks');
        c.expectText(/38%/, 'new numbers after the refresh');
    });

    test('Fetch policy', 'the countdown text ticks only while the menu is open', async c => {
        await c.show('healthy');
        ok(c.ind._tickId !== 0, 'tick running while open');
        c.close();
        await sleep(100);
        eq(c.ind._tickId, 0, 'tick after closing');
    });

    // ---------------- streaming and errors ----------------
    test('Streaming', 'parts arrive one by one: Claude limits first, Codex after, then done', async c => {
        scenario('stream');
        c.open();
        await waitFor(() => c.ind._pending.has('claude.usage'), 'first frame');
        await waitFor(() => !c.ind._pending.has('claude.usage'), 'Claude limits');
        ok(c.ind._pending.has('codex.usage'), 'Codex still loading after Claude landed');
        await c.idle();
        eq(c.ind._pending.size, 0, 'parts still loading at the end');
        ok(!c.ind._lastError, 'no error');
        c.expectText(/^Updated \d\d:\d\d · \d+\.\d s$/m, 'footer');
    });

    test('Streaming', 'the collector dies mid-run: the data stays, nothing stays dimmed, the footer says so', async c => {
        await c.show('dies');
        eq(c.ind._pending.size, 0, 'parts left loading');
        eq(c.ind._content.opacity, 255, 'content opacity');
        c.expectText(/Collector stopped early/, 'footer warning');
    });

    test('Streaming', 'garbage output: the last good data stays, the footer warns', async c => {
        await c.show('healthy');
        await c.show('garbage');
        ok(c.ind._data !== null, 'data kept');
        ok(c.ind._lastError !== null, 'error recorded');
        c.expectText(/user@example\.com/, 'last data still shown');
        ok(c.ind._status.has_style_class_name('au-footer-warn'), 'footer in warning colour');
    });

    test('Streaming', 'a hung collector is stopped after 25 s and the footer says it timed out', async c => {
        scenario('healthy', 60);
        c.open();
        await waitFor(() => c.ind._proc === null, 'the watchdog to stop the run', 32000);
        ok(/timed out/.test(c.ind._lastError?.title ?? ''), `error title: ${c.ind._lastError?.title}`);
        c.expectText(/Collector timed out/, 'footer');
        // the fake collector's child still holds the pipe: Refresh must work anyway
        scenario('two', 0.1);
        const before = runs();
        c.ind._refreshButton.emit('clicked', 1);
        await c.idle();
        eq(runs() - before, 1, 'Refresh right after a timeout');
        ok(!c.ind._lastError, 'error cleared by the next good run');
    }, 45000);

    // ---------------- tabs ----------------
    test('Tabs', 'Claude shows first; Codex and Gemini tabs switch cleanly, and back', async c => {
        await c.show('healthy');
        ok(c.ind._tabButtons.claude.checked && !c.ind._tabButtons.codex.checked && !c.ind._tabButtons.gemini.checked, 'Claude tab selected');
        c.expectText(/claude\.ai login/, 'Claude page');
        c.tab('codex'); await sleep(500);
        ok(c.ind._tabButtons.codex.checked, 'Codex tab selected');
        c.expectText(/ChatGPT login/, 'Codex page');
        c.expectNoText(/claude\.ai login/, 'Claude page hidden');
        c.tab('gemini'); await sleep(500);
        ok(c.ind._tabButtons.gemini.checked, 'Gemini tab selected');
        c.expectText(/Google login/, 'Gemini page');
        c.expectNoText(/ChatGPT login/, 'Codex page hidden');
        c.tab('claude'); await sleep(500);
        c.expectText(/claude\.ai login/, 'back on Claude');
    });

    test('Tabs', 'a tab with trouble gets a dot; a healthy one does not', async c => {
        await c.show('fixes');
        ok(c.ind._tabDots.claude.visible && c.ind._tabDots.codex.visible && c.ind._tabDots.gemini.visible, 'dots on all troubled tabs');
        await c.show('healthy');
        ok(!c.ind._tabDots.claude.visible && !c.ind._tabDots.codex.visible && !c.ind._tabDots.gemini.visible, 'no dots when healthy');
    });

    // ---------------- account ----------------
    test('Account', 'shows the email, plan and login method on each tab', async c => {
        await c.show('healthy');
        c.expectText(/user@example\.com/); c.expectText(/^Pro$/m, 'Claude plan'); c.expectText(/claude\.ai login/);
        c.tab('codex'); await sleep(500);
        c.expectText(/^Plus$/m, 'Codex plan'); c.expectText(/ChatGPT login/);
        c.tab('gemini'); await sleep(500);
        c.expectText(/^Ultra$/m, 'Gemini plan'); c.expectText(/Google login/);
    });

    test('Account', 'plan names: Ultra (renamed Max 20x) and Max', async c => {
        await c.show('ultra');
        c.expectText(/^Ultra$/m, 'Ultra');
        await c.show(custom('plan-max', 'healthy', d => { d.claude.account.plan = 'max'; }));
        c.expectText(/^Max$/m, 'Max');
    });

    test('Account', 'signed out: "Log in…" opens the login command in a terminal at once', async c => {
        await c.show('loggedout');
        c.expectText(/Not signed in/);
        await c.click(/^Log in…/, 'Claude log in');
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        eq(terminalArgs().slice(1), ['-e', 'claude', 'auth', 'login'], 'terminal command');
        ok(!c.ind.menu.isOpen, 'menu closed after launching');
    });

    test('Account', 'signed out of Codex: "Log in…" runs codex login', async c => {
        await c.show('loggedout', 'codex');
        await c.click(/^Log in…/, 'Codex log in');
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        eq(terminalArgs().slice(1), ['-e', 'codex', 'login'], 'terminal command');
    });

    test('Account', 'signed out of Gemini: "Log in…" runs agy', async c => {
        await c.show('loggedout', 'gemini');
        c.expectText(/Log in to Antigravity to see your limits/);
        await c.click(/^Log in…/, 'Gemini log in');
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        eq(terminalArgs().slice(1), ['-e', 'agy'], 'terminal command');
    });

    test('Account', '"Switch…" asks first: the first click warns and runs nothing', async c => {
        await c.show('healthy');
        const b = await c.click(/^Switch…/, 'Switch');
        eq(b.label, 'Confirm', 'armed label');
        ok(b.has_style_class_name('au-button-armed'), 'armed style');
        c.expectText(/Signs out every Claude Code session on this computer, then opens sign-in\. Click Confirm to go ahead\./, 'warning');
        await sleep(300);
        ok(!exists(`${SC}/terminal-last.args`), 'a terminal opened on the first click');
        ok(c.ind.menu.isOpen, 'menu stays open');
    });

    test('Account', 'an armed "Switch…" goes back to normal after 4 s', async c => {
        await c.show('healthy');
        const b = await c.click(/^Switch…/, 'Switch');
        await sleep(4300);
        eq(b.label, 'Switch…', 'label after the timeout');
        c.expectNoText(/Click Confirm/, 'warning gone');
        c.expectText(/claude\.ai login/, 'account details back');
    });

    test('Account', 'closing the menu disarms an armed "Switch…"', async c => {
        await c.show('healthy');
        await c.click(/^Switch…/);
        c.close(); await sleep(100);
        c.open(); await c.idle(); await sleep(300);
        ok(c.button(/^Switch…/), '"Switch…" back after reopening');
        c.expectNoText(/Click Confirm/, 'warning gone');
        await c.click(/^Switch…/);
        await sleep(200);
        ok(!exists(`${SC}/terminal-last.args`), 'one click after reopening opened a terminal');
    });

    test('Account', 'confirming opens a terminal that signs out of Claude, then signs in', async c => {
        await c.show('healthy');
        await c.click(/^Switch…/);
        await c.click(/^Confirm$/);
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        const a = terminalArgs();
        eq(a.slice(1, 4), ['-e', 'sh', '-c'], 'terminal runs a shell script');
        ok(/"\$0" auth logout/.test(a[4]) && /"\$0" auth login/.test(a[4]), 'script signs out, then in');
        ok(a[4].indexOf('auth logout') < a[4].lastIndexOf('"$0" auth login'), 'sign-out comes first');
        eq(a[5], 'claude', 'the script\'s tool');
        ok(!c.ind.menu.isOpen, 'menu closed');
    });

    test('Account', 'the Codex switch signs out of Codex, then signs in', async c => {
        await c.show('healthy', 'codex');
        await c.click(/^Switch…/);
        c.expectText(/Signs out Codex on this computer \(phone access too\), then opens sign-in\./);
        await c.click(/^Confirm$/);
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        const a = terminalArgs();
        ok(/"\$0" logout/.test(a[4]) && /"\$0" login/.test(a[4]), 'codex logout, then login');
        eq(a[5], 'codex', 'tool');
    });

    test('Account', 'the Gemini switch clears the keyring login first, then opens agy; stops if sign-out fails', async c => {
        await c.show('healthy', 'gemini');
        await c.click(/^Switch…/);
        c.expectText(/Signs out Gemini \(Antigravity\) on this computer, then opens sign-in\./);
        await c.click(/^Confirm$/);
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        const a = terminalArgs();
        const script = a[4];
        eq(a[5], 'agy', 'tool');
        const binDir = `${HOME}/fake-gemini-switch`;
        GLib.mkdir_with_parents(binDir, 0o755);
        const calls = `${binDir}/calls`;
        write(`${binDir}/secret-tool`, `#!/bin/sh\necho "secret-tool $*" >> ${calls}\n[ -f ${binDir}/fail ] && exit 1\nexit 0\n`);
        write(`${binDir}/agy`, `#!/bin/sh\necho "agy $*" >> ${calls}\nexit 0\n`);
        GLib.chmod(`${binDir}/secret-tool`, 0o755);
        GLib.chmod(`${binDir}/agy`, 0o755);
        write(calls, '');
        let r = await runCommand(['env', `PATH=${binDir}:/usr/bin:/bin`, 'sh', '-c', script, `${binDir}/agy`]);
        eq(readText(calls).trim().split('\n'), ['secret-tool clear service gemini username antigravity', 'agy'], 'commands run');
        write(calls, '');
        write(`${binDir}/fail`, '1');
        r = await runCommand(['env', `PATH=${binDir}:/usr/bin:/bin`, 'sh', '-c', script, `${binDir}/agy`]);
        eq(readText(calls).trim().split('\n'), ['secret-tool clear service gemini username antigravity'], 'stops when sign-out fails');
        ok(/Sign-out failed/.test(r.out) && r.status !== 0, 'reports sign-out failure');
    });

    test('Account', 'the switch script, run against a fake tool: signs out then in; stops if sign-out fails', async c => {
        await c.show('healthy');
        await c.click(/^Switch…/);
        await c.click(/^Confirm$/);
        await waitFor(() => exists(`${SC}/terminal-last.args`), 'a terminal');
        const script = terminalArgs()[4];
        const tool = `${HOME}/fake-claude`;
        const calls = `${HOME}/fake-claude.calls`;
        write(tool, `#!/bin/sh\necho "$*" >> ${calls}\n[ "$*" = "auth logout" ] && [ -f ${HOME}/fake-fail ] && exit 1\nexit 0\n`);
        GLib.chmod(tool, 0o755);
        write(calls, '');
        let r = await runCommand(['sh', '-c', script, tool]);
        eq(readText(calls).trim().split('\n'), ['auth logout', 'auth login'], 'commands run');
        ok(/choose the account you want/.test(r.out), 'tells the user to pick the account');
        write(calls, '');
        write(`${HOME}/fake-fail`, '1');
        r = await runCommand(['sh', '-c', script, tool]);
        eq(readText(calls).trim().split('\n'), ['auth logout'], 'commands when sign-out fails');
        ok(/Sign-out failed/.test(r.out) && r.status !== 0, 'reports the failure');
        GLib.unlink(`${HOME}/fake-fail`);
    });

    // ---------------- plan limits ----------------
    test('Limits', 'one ring per window, with its percentage, label and reset countdown', async c => {
        await c.show('two');
        eq(c.model('claude').usage.windows.map(w => w.label), ['5-hour', 'Weekly'], 'windows');
        c.expectText(/^38%$/m); c.expectText(/^24%$/m);
        c.expectText(/^5-hour$/m); c.expectText(/^Weekly$/m);
        c.expectText(/resets in 2h \d+m/i, '5-hour countdown');
        c.expectText(/resets in 3d \d+h/i, 'weekly countdown');
    });

    test('Limits', 'heavy use: warning level, projection, and the summary names the window', async c => {
        await c.show('heavy');
        eq(c.model('claude').level, 'bad', 'Claude level');
        c.expectText(/5-hour at 92%/, 'summary');
        c.expectText(/full in ~|At this pace/, 'projection');
    });

    test('Limits', 'a reached limit is shown as reached', async c => {
        await c.show('heavy', 'codex');
        c.expectText(/Rate limit reached/, 'Codex rate limit');
        c.expectText(/limit reached/i, 'ring tag');
    });

    test('Limits', 'extra usage and credits', async c => {
        await c.show('heavy');
        c.expectText(/Extra usage/); c.expectText(/45% of monthly/);
        c.tab('codex'); await sleep(500);
        c.expectText(/^Credits$/m); c.expectText(/^500$/m);
        await c.show('apierror', 'codex');
        c.expectText(/^Unlimited$/m, 'unlimited credits');
    });

    test('Limits', 'Ultra\'s separate weekly Fable limit gets its own ring', async c => {
        await c.show('ultra');
        c.expectText(/Weekly · Fable/);
        c.expectText(/^32%$/m); c.expectText(/^0%$/m);
    });

    test('Limits', 'six windows fit in the menu without widening it', async c => {
        await c.show('healthy');
        const w0 = c.menu().width;
        await c.show('many');
        eq(c.model('claude').usage.windows.length, 6, 'windows');
        c.expectText(/Weekly · Cowork/);
        ok(c.menu().width <= w0 + 1, `menu widened from ${w0} to ${c.menu().width}`);
    });

    test('Limits', 'claude.ai refuses: the saved numbers stay, marked with their time', async c => {
        await c.show('apierror');
        c.expectText(/Saved numbers from \d\d:\d\d/);
        c.expectText(/rate-limiting/);
        c.expectText(/^25%$/m, 'saved value');
        c.expectText(/Limits from \d\d:\d\d/, 'summary');
    });

    test('Limits', 'live Claude limits off: a calm notice, no warning', async c => {
        await c.show('claudeoff');
        c.expectText(/Live limits are off/);
        eq(c.model('claude').level, 'ok', 'level');
    });

    test('Limits', 'no numbers and nothing saved: says why', async c => {
        await c.show(custom('limits-error', 'healthy', d => { d.claude.usage = {error: 'Could not reach claude.ai (offline?)'}; }));
        c.expectText(/Limits unavailable/);
        c.expectText(/Could not reach claude\.ai/);
    });

    // ---------------- tokens ----------------
    test('Tokens', 'Claude: today\'s total, output and share from cache', async c => {
        await c.show('healthy');
        c.expectText(/^182\.0M$/m); c.expectText(/^940\.0k$/m); c.expectText(/from cache/);
        c.expectText(/this computer/);
    });

    test('Tokens', 'Codex: today, last 7 days and lifetime', async c => {
        await c.show('healthy', 'codex');
        c.expectText(/^24\.5M$/m); c.expectText(/^152\.0M$/m); c.expectText(/^1\.84B$/m);
        c.expectText(/whole account/);
    });

    test('Tokens', 'Gemini: today\'s total, output and share from cache', async c => {
        await c.show('healthy', 'gemini');
        c.expectText(/^45\.2M$/m); c.expectText(/^310\.0k$/m); c.expectText(/from cache/);
        c.expectText(/this computer/);
    });

    test('Limits', 'Gemini: model group quota rings, AI credits and stale fallback', async c => {
        await c.show('two', 'gemini');
        c.expectText(/^Gemini$/m); c.expectText(/^Google$/m);
        c.expectText(/^Claude & GPT$/m); c.expectText(/^Anthropic · OpenAI$/m);
        c.expectText(/^5-hour$/m);
        c.expectText(/^22%$/m); c.expectText(/^5%$/m);
        c.expectText(/^Credits$/m); c.expectText(/^500$/m);
        const pools = [];
        walk(c.menu(), a => {
            if (a.mapped && a.has_style_class_name?.('au-pool-group'))
                pools.push(a.has_style_class_name('au-pool-partner') ? 'partner' : 'gemini');
        });
        eq(pools, ['gemini', 'partner'], 'distinct Gemini and Claude & GPT pool groups');
        await c.show('apierror', 'gemini');
        c.expectText(/Saved numbers from \d\d:\d\d/);
        c.expectText(/^18%$/m, 'saved Gemini quota');
        await c.show(custom('signedout-stale', 'apierror', d => {
            d.gemini.account = {logged_in: false};
        }), 'gemini');
        c.expectText(/Signed out/);
        ok(!c.has(/Saved numbers/), 'signed-out tab must not show stale rings');
        ok(!c.has(/^Credits$/m), 'signed-out tab must not show stale credits');
    });

    test('Tokens', 'Codex slow: saved limits and totals stay, marked with their time', async c => {
        await c.show('codexstale', 'codex');
        c.expectText(/^saved \d\d:\d\d$/m, 'tokens aside');
        c.expectText(/Saved numbers from \d\d:\d\d/, 'limits notice');
        c.expectText(/^152\.0M$/m, 'saved 7-day total');
    });

    test('Tokens', 'saved totals from an earlier day do not pass as today\'s', async c => {
        const y = nowS() - 2 * 86400;
        await c.show(custom('tokens-yesterday', 'codexstale', d => { d.codex.tokens.stale.fetched_at = y; }), 'codex');
        ok(!c.has(/^24\.5M$/m), 'yesterday\'s "today" shown as today');
        c.expectText(/^1\.84B$/m, 'lifetime still shown');
    });

    // ---------------- remote access: Claude ----------------
    test('Remote · Claude', 'a connected server shows its sessions; all terminal sessions on Remote Control', async c => {
        await c.show('healthy');
        c.expectText(/Connected · 2\/32 sessions/);
        c.expectText(/• Refactor auth flow/); c.expectText(/• Fix flaky tests/);
        c.expectText(/All 2 on Remote Control/);
        c.expectText(/Remote access healthy/);
        eq(c.row('claude', 'Phone & web sessions').level, 'ok', 'server row');
    });

    test('Remote · Claude', 'a terminal session not on Remote Control is named, with the /rc hint', async c => {
        await c.show('heavy');
        c.expectText(/2 of 3 on Remote Control · type \/rc in the others/);
        c.expectText(/Not connected: api-refactor/);
    });

    test('Remote · Claude', 'auto-connect off is flagged', async c => {
        await c.show(custom('autooff', 'healthy', d => { d.claude.workers.auto_connect = false; }));
        eq(c.row('claude', 'Auto-connect').level, 'warn', 'auto-connect row');
        c.expectText(/Auto-connect off/, 'summary names the one issue');
    });

    test('Remote · Claude', 'today\'s drops on the timeline', async c => {
        await c.show('history');
        c.expectText(/3 drops today, longest 14s/);
        let marks = null;
        walk(c.menu(), a => { if (a.mapped && Array.isArray(a._marks) && marks === null) marks = a._marks; });
        eq(marks?.length, 3, 'dots on the Claude timeline');
    });

    test('Remote · Claude', 'a reconnecting server offers a restart that names the sessions it ends', async c => {
        await c.show('fixes');
        const b = await c.click(/^Restart anyway/, 'restart');
        eq(b.label, 'Ends 2 sessions · click again', 'armed warning');
        await sleep(300);
        ok(!/restart claude/.test(actions()), 'ran on the first click');
        b.emit('clicked', 1);
        await waitFor(() => /systemctl --user restart claude-remote-control\.service/.test(actions()), 'the restart command');
    });

    test('Remote · Claude', 'a stopped server offers "Start server", one click', async c => {
        await c.show('apierror');
        await c.click(/^Start server/);
        await waitFor(() => /systemctl --user start claude-remote-control\.service/.test(actions()), 'the start command');
    });

    test('Remote · Claude', '"Open environment in browser" opens the claude.ai link (and only that)', async c => {
        await c.show('healthy');
        const orig = Gio.AppInfo.launch_default_for_uri;
        let opened = null;
        Gio.AppInfo.launch_default_for_uri = uri => { opened = uri; return true; };
        try {
            await c.click(/Open environment in browser/);
        } finally {
            Gio.AppInfo.launch_default_for_uri = orig;
        }
        eq(opened, 'https://claude.ai/code?environment=env_EXAMPLE', 'opened link');
    });

    test('Remote · Claude', 'the copy button copies the link', async c => {
        await c.show('healthy');
        St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, 'before');
        await c.click(/Copy link/);
        eq(await clipboardText(), 'https://claude.ai/code?environment=env_EXAMPLE', 'clipboard');
    });

    test('Remote · Claude', 'a link that is not https://claude.ai is never offered', async c => {
        await c.show(custom('badlink', 'healthy', d => { d.claude.workers.server.link = 'https://evil.example/code?environment=x'; }));
        ok(!c.button(/Open environment in browser/), 'open button shown');
        ok(!c.button(/Copy link/), 'copy button shown');
    });

    // ---------------- remote access: Codex ----------------
    test('Remote · Codex', 'connected service, watchdog and SSH all healthy', async c => {
        await c.show('healthy', 'codex');
        c.expectText(/Phone link connected · my-laptop/);
        c.expectText(/SSH server running/);
        eq(c.model('codex').level, 'ok', 'Codex level');
    });

    test('Remote · Codex', 'phone link held by Codex Desktop: healthy, no restart offered', async c => {
        await c.show('codexdesktop', 'codex');
        c.expectText(/Phone link via Codex Desktop/);
        ok(!c.button(/Restart service/), 'restart offered');
        eq(c.model('codex').level, 'ok', 'Codex level');
    });

    test('Remote · Codex', 'phone link down: "Restart service" asks first, then restarts it in its own scope', async c => {
        await c.show(custom('relaydown', 'healthy', d => { d.codex.workers.service.relay = {status: 'errored', name: 'my-laptop'}; }), 'codex');
        c.expectText(/Phone link errored/);
        const b = await c.click(/^Restart service/);
        eq(b.label, 'Stops running Codex tasks · click again', 'armed warning');
        b.emit('clicked', 1);
        await waitFor(() => /systemd-run --user --scope --quiet --collect -- \S*codex app-server daemon restart/.test(actions()), 'the restart command');
    });

    test('Remote · Codex', 'service not running: "Start service" runs the watchdog once', async c => {
        await c.show('loggedout', 'codex');
        c.expectText(/Not running · phone access unavailable/);
        await c.click(/^Start service/);
        await waitFor(() => /systemctl --user start codex-remote-control\.service/.test(actions()), 'the start command');
    });

    test('Remote · Codex', 'a stray server: "Fix now" runs the watchdog', async c => {
        await c.show('heavy', 'codex');
        c.expectText(/Stray Codex server/); c.expectText(/Blocks phone access/);
        await c.click(/^Fix now/);
        await waitFor(() => /systemctl --user start codex-remote-control\.service/.test(actions()), 'the watchdog run');
    });

    test('Remote · Codex', 'watchdog timer off: "Turn on" enables it', async c => {
        await c.show(custom('timeroff', 'healthy', d => { d.codex.workers.watchdog.timer_active = false; }), 'codex');
        c.expectText(/Timer is off/);
        await c.click(/^Turn on/);
        await waitFor(() => /systemctl --user enable --now codex-remote-control\.timer/.test(actions()), 'the enable command');
    });

    test('Remote · Codex', 'a failed watchdog check shows its message and offers "Check again"', async c => {
        await c.show('heavy', 'codex');
        c.expectText(/Last check failed/);
        c.expectText(/stray app-server found; restarting service/);
        ok(c.button(/^Check again/), 'Check again button');
    });

    test('Remote · Codex', 'SSH down is flagged', async c => {
        await c.show('heavy', 'codex');
        ok(RANKED(c.row('codex', 'SSH for the Codex app')?.level), 'SSH row not flagged');
    });

    test('Remote · Codex', 'restarts on the timeline, with the last one\'s time', async c => {
        await c.show('history', 'codex');
        c.expectText(/2 restarts today, last (\w{3} )?\d\d:\d\d/);
    });

    // ---------------- remote access: Gemini ----------------
    test('Remote · Gemini', 'connected daemon with instance name, sessions and dashboard link', async c => {
        await c.show('healthy', 'gemini');
        c.expectText(/Connected · devbox-swift-falcon/);
        c.expectText(/All 2 on Remote Control/);
        c.expectText(/Remote access healthy/);
        eq(c.model('gemini').level, 'ok', 'Gemini level');
        const orig = Gio.AppInfo.launch_default_for_uri;
        let opened = null;
        Gio.AppInfo.launch_default_for_uri = uri => { opened = uri; return true; };
        try {
            await c.click(/Open dashboard in browser/);
        } finally {
            Gio.AppInfo.launch_default_for_uri = orig;
        }
        eq(opened, 'https://antigravity.google.com', 'opened dashboard link');
    });

    test('Remote · Gemini', 'local terminal sessions stay calm (no warning dot) with /remote-control hint', async c => {
        await c.show(custom('gemini-local-sessions', 'healthy', d => {
            d.gemini.workers.sessions = {total: 2, connected: 0};
        }), 'gemini');
        c.expectText(/2 open · \/remote-control to share/);
        eq(c.model('gemini').level, 'ok', 'local sessions do not trigger a warning');
    });

    test('Remote · Gemini', 'daemon down offers one-click "Start daemon"; reconnecting offers two-step restart', async c => {
        await c.show('apierror', 'gemini');
        c.expectText(/Remote Control daemon not running/);
        await c.click(/^Start daemon/);
        await waitFor(() => /systemd-run --user --scope --quiet --collect -- \S*agy remote-control start/.test(actions()), 'the start daemon command');
        clearActions();
        await c.show('fixes', 'gemini');
        const b = await c.click(/^Restart anyway/);
        eq(b.label, 'Ends remote daemon sessions · click again', 'armed warning');
        b.emit('clicked', 1);
        await waitFor(() => /systemctl --user restart antigravity-cli-daemon\.service/.test(actions()), 'the restart daemon command');
    });

    test('Remote · Gemini', 'a link that is not https://antigravity.google.com is never offered on Gemini', async c => {
        await c.show(custom('badlink-gemini', 'healthy', d => {
            d.gemini.workers.daemon.link = 'https://claude.ai/code?environment=wrong';
        }), 'gemini');
        ok(!c.button(/Open dashboard in browser/), 'cross-host link shown');
    });

    // ---------------- fix buttons ----------------
    test('Fix buttons', 'a fix shows "Working…", then re-checks exactly once', async c => {
        await c.show('fixes');
        const b = c.button(/^Restart anyway/);
        b.emit('clicked', 1); await sleep(60); b.emit('clicked', 1);
        await waitFor(() => c.ind._actionBusy === 'claude-restart', 'busy state');
        c.expectText(/Working…/);
        const before = runs();
        await waitFor(() => c.ind._actionBusy === null, 'the command to finish');
        await sleep(3500);
        eq(runs() - before, 1, 're-checks after the fix');
    });

    test('Fix buttons', 'closing the menu disarms an armed fix: one click after reopening runs nothing', async c => {
        await c.show('fixes');
        await c.click(/^Restart anyway/);
        c.close(); await sleep(100);
        c.open(); await c.idle(); await sleep(300);
        const b = await c.click(/^Restart anyway/);
        eq(b.label, 'Ends 2 sessions · click again', 'arms again instead of running');
        await sleep(700);
        ok(!/restart claude/.test(actions()), 'ran after a single click');
    });

    test('Fix buttons', 'other fix buttons are disabled while one runs', async c => {
        await c.show('fixes', 'codex');
        const fix = c.button(/^Fix now/);
        fix.emit('clicked', 1);
        await waitFor(() => c.ind._actionBusy !== null, 'busy');
        const others = c.buttons(/^(Restart service|Check again)/);
        ok(others.length > 0 && others.every(b => !b.reactive), 'other buttons still clickable');
    });

    test('Fix buttons', 'a failed fix shows the error in the footer and under its button', async c => {
        await c.show('fixes', 'codex');
        write(`${SC}/action-fail`, '1');
        await c.click(/^Fix now/);
        await waitFor(() => c.ind._actionBusy === null && c.ind._actionErr, 'the failure');
        ok(/failed/.test(c.ind._status.text), `footer: ${c.ind._status.text}`);
        c.expectText(/simulated failure/, 'error under the button');
    });

    // ---------------- health summary and panel ----------------
    test('Health', 'healthy everywhere: green summary, no panel dot', async c => {
        await c.show('healthy');
        c.expectText(/Remote access healthy/);
        ok(!c.ind._badge.visible, 'panel dot visible');
    });

    test('Health', 'trouble: the summary counts the issues and the panel dot turns red', async c => {
        await c.show('fixes');
        c.expectText(/5-hour at 92% · 3 remote issues/);
        ok(c.ind._badge.visible && c.ind._badge.has_style_class_name('au-level-bad'), 'red panel dot');
    });

    test('Health', 'partial data: missing parts are said to be unavailable, not hidden', async c => {
        await c.show('partial');
        c.expectText(/Worker status unavailable/);
        c.expectText(/Remote access status unknown/);
    });

    // ---------------- shared Rex server dock ----------------
    test('Rex', 'absent or not installed: Rex dock is completely hidden with zero footprint', async c => {
        await c.show('healthy');
        ok(!c.ind._rexHost.visible, 'Rex dock hidden when rex field absent');
        c.expectNoText(/^Rex$/m, 'no Rex label');
        await c.show(custom('rex-not-installed', 'healthy', d => { d.rex = {installed: false}; }));
        ok(!c.ind._rexHost.visible, 'Rex dock hidden when installed=false');
    });

    test('Rex', 'running: compact dock expands to show uptime, panes, AI badges, Tailscale copy and controls', async c => {
        await c.show('rex-running');
        ok(c.ind._rexHost.visible, 'Rex dock visible');
        ok(!c.ind._rexExpanded, 'collapsed by default');
        c.expectText(/^Rex$/m);
        c.expectText(/1 session · Tailscale/);
        ok(!c.ind._badge.visible, 'healthy Rex adds no panel dot');

        c.ind._rexToggle.emit('clicked', 1);
        await sleep(250);
        ok(c.ind._rexExpanded, 'expanded on click');
        c.expectText(/Up 4h \d+m · 4 panes/);
        c.expectText(/rex-fedora\.tail624f02\.ts\.net/);
        ok(c.button(/^Restart$/), 'Restart button');
        ok(c.button(/^Stop$/), 'Stop button');

        St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, 'before');
        await c.click(/Copy Rex Tailscale address/, 'copy Rex Tailscale address');
        eq(await clipboardText(), 'https://rex-fedora.tail624f02.ts.net', 'copied Tailscale HTTPS URL');
    });

    test('Rex', 'shared across tabs: switching tabs keeps the same Rex dock actor, updates active-tab pill, and preserves provider tabs', async c => {
        await c.show('rex-running');
        // Collapsed header shows contextual active-tab provider count pill without expanding
        ok(c.ind._rexTabPill?.visible, 'active-tab pill visible on Claude');
        eq(c.ind._rexTabPillCount?.text, '2', 'Claude count in collapsed Rex pill');
        const toggleRef = c.ind._rexToggle;
        const times = [];
        for (const [k, wantCount] of [['codex', '1'], ['gemini', '1'], ['claude', '2']]) {
            const t0 = GLib.get_monotonic_time();
            c.tab(k);
            times.push((GLib.get_monotonic_time() - t0) / 1000);
            await sleep(250);
            ok(c.ind._rexToggle === toggleRef, `Rex toggle rebuilt on ${k} tab switch`);
            ok(c.ind._rexTabPill?.visible && c.ind._rexTabPillCount?.text === wantCount, `${k} pill count ${wantCount}`);
        }
        log('rex tab ms', times.map(x => x.toFixed(1)).join(' '));
        ok(Math.max(...times) < 40, `tab switch with Rex took ${Math.max(...times).toFixed(1)} ms (${times.map(x => x.toFixed(1)).join(', ')})`);

        // Expanding hides the header pill (all provider pills appear in the drawer) and stays open across tabs
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        ok(!c.ind._rexTabPill?.visible, 'header pill hidden while drawer expanded');
        const expandedToggleRef = c.ind._rexToggle;
        c.tab('codex'); await sleep(250);
        ok(c.ind._rexExpanded && c.ind._rexToggle === expandedToggleRef, 'Rex stayed open on Codex without rebuild');
        // Provider Remote Access sections remain completely intact
        c.expectText(/Phone link connected · my-laptop/);
        c.tab('gemini'); await sleep(250);
        c.expectText(/Connected · devbox-swift-falcon/);
        c.tab('claude'); await sleep(250);
        c.expectText(/Connected · 2\/32 sessions/);
    });

    test('Rex', 'Restart and Stop ask twice when sessions are active, keep settling state, and never widen the menu', async c => {
        await c.show('rex-running');
        const w0 = c.menu().width;
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);

        await c.click(/^Restart$/, 'arm Restart');
        c.expectText(/Confirm restart/, 'armed Restart label');
        c.expectText(/Ends 2 Claude \+ 1 Codex \+ 1 Gemini\. Saved layouts stay; running programs stop\./, 'armed impact warning');
        ok(c.menu().width <= w0 + 1, `menu widened on arm from ${w0} to ${c.menu().width}`);
        // Armed Rex controls, warning, and footer must ALL stay inside the monitor work area (incl. 768p & 2× HiDPI)
        const wa = Main.layoutManager.getWorkAreaForMonitor(Main.layoutManager.primaryIndex);
        const insideWa = (actor, label) => {
            const [, ay] = actor.get_transformed_position();
            const [, ah] = actor.get_transformed_size();
            ok(ay >= wa.y - 2 && ay + ah <= wa.y + wa.height + 4,
                `${label} overflows work area (${Math.round(ay)}..${Math.round(ay + ah)} vs ${wa.y}..${wa.y + wa.height})`);
        };
        insideWa(c.menu(), 'armed menu');
        insideWa(c.ind._rexHost, 'armed Rex dock');
        insideWa(c.button(/Confirm restart/), 'Confirm restart button');
        insideWa(c.button(/^Stop$/), 'Stop button');
        insideWa(c.ind._refreshButton, 'footer Refresh button');
        // Verify real HiDPI scale factor (when AU_SCALE is set) AND exact scale conversion math
        const themeCtx = St.ThemeContext.get_for_stage(global.stage);
        const origScale = themeCtx.scale_factor;
        const expectedScale = parseInt(GLib.getenv('AU_SCALE') || '0', 10);
        if (expectedScale > 0)
            eq(origScale, expectedScale, `real GNOME Shell scale_factor matches AU_SCALE=${expectedScale}`);
        const cap1x = parseInt((c.ind._viewport.style.match(/max-height:\s*(\d+)px/) ?? [])[1] ?? '0', 10);
        ok(cap1x >= 200, `viewport CSS cap computed at ${origScale}x: ${c.ind._viewport.style}`);
        if (origScale === 1) {
            const prefH = a => (a?.visible ? Math.ceil(a.get_preferred_height(-1)[1] ?? 0) : 0);
            const chromeH = prefH(c.ind._tabs) + prefH(c.ind._progress) + prefH(c.ind._rexHost) + prefH(c.ind._footer);
            const expected2x = Math.floor(Math.max(400, Math.floor(wa.height - chromeH - 108)) / 2);
            const origGet = St.ThemeContext.get_for_stage;
            St.ThemeContext.get_for_stage = () => ({scale_factor: 2});
            try {
                c.ind._fitViewport();
                const cap2x = parseInt((c.ind._viewport.style.match(/max-height:\s*(\d+)px/) ?? [])[1] ?? '0', 10);
                eq(cap2x, expected2x, `2x CSS cap divides physical cap exactly (${cap2x} vs ${expected2x})`);
            } finally {
                St.ThemeContext.get_for_stage = origGet;
                c.ind._fitViewport();
            }
        }
        ok(!/rex\.service/.test(actions()), 'first click ran nothing');

        // Clicking Stop disarms Restart and arms Stop instead
        await c.click(/^Stop$/, 'arm Stop');
        c.expectText(/Confirm stop/, 'armed Stop label');
        c.expectNoText(/Confirm restart/, 'Restart disarmed');

        // Collapsing the drawer disarms
        c.ind._rexToggle.emit('clicked', 1); await sleep(150);
        c.ind._rexToggle.emit('clicked', 1); await sleep(200);
        c.expectNoText(/Confirm stop/, 'collapsed drawer disarmed Stop');

        // Confirming Restart runs systemctl --user restart rex.service, stays settling until recheck arrives
        const beforeRuns = runs();
        await c.click(/^Restart$/, 'arm Restart again');
        await c.click(/Confirm restart/, 'confirm Restart');
        await waitFor(() => /systemctl --user restart rex\.service/.test(actions()), 'rex restart command');
        await waitFor(() => c.ind._actionBusy === null, 'restart command exits');
        ok(c.ind._rexSettling?.id === 'rex-restart', 'settling guard stays active during 500 ms recheck window');
        c.expectText(/Restarting…/, 'dock stays on Restarting… while settling');
        await waitFor(() => runs() > beforeRuns && c.ind._proc === null && c.ind._rexSettling === null, 'recheck clears settling', 4000);

        // Confirming Stop runs systemctl --user stop rex.socket rex.service
        clearActions();
        await c.click(/^Stop$/, 'arm Stop again');
        await c.click(/Confirm stop/, 'confirm Stop');
        await waitFor(() => /systemctl --user stop rex\.socket rex\.service/.test(actions()), 'rex stop command');
    });

    test('Rex', 'verified zero sessions & panes allows one-click Stop; positive panes or stale data force confirmation', async c => {
        // 1) Zero sessions + positive panes (no AI tools) MUST require confirmation
        await c.show(custom('rex-zero-panes', 'rex-zero', d => { d.rex.terminals = 2; }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Stop$/, 'arm Stop with 2 panes');
        c.expectText(/Confirm stop/, 'armed Stop for 2 panes');
        c.expectText(/Ends 2 panes\. Saved layouts stay; running programs stop\./, 'pane warning');
        ok(!/rex\.service/.test(actions()), 'did not run on 1 click with positive panes');

        // 2) Stale/failed refresh over zero-session snapshot MUST require confirmation (never 1-click on old data)
        await c.show('rex-zero');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        scenario('garbage', 0.1);
        c.ind._refreshButton.emit('clicked', 1);
        await c.idle();
        await sleep(200);
        await c.click(/^Stop$/, 'arm Stop on stale zero-session data');
        c.expectText(/Confirm stop/, 'stale zero-session Stop must arm');
        c.expectText(/Status may be outdated/, 'stale warning shown');
        ok(!/rex\.service/.test(actions()), 'stale Stop did not run on 1 click');

        // 2b) Aged open-menu zero-session snapshot (> 30 s) MUST require confirmation
        await c.show('rex-zero');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        c.ind._rexFetchedMono -= 40_000_000;
        await c.click(/^Stop$/, 'arm Stop on aged zero-session data');
        c.expectText(/Confirm stop/, 'aged zero-session Stop must arm');
        c.expectText(/Status may be outdated/, 'aged warning shown');
        ok(!/rex\.service/.test(actions()), 'aged Stop did not run on 1 click');

        // 2c) Starting / restarting states with unknown occupancy MUST require confirmation
        await c.show(custom('rex-starting', 'rex-zero', d => {
            d.rex.state = 'starting';
            d.rex.sessions = null;
            d.rex.terminals = null;
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Stop$/, 'arm Stop on starting server');
        c.expectText(/Confirm stop/, 'starting Stop must arm');
        c.expectText(/Active sessions may be running/, 'starting warning shown');
        ok(!/rex\.service/.test(actions()), 'starting Stop did not run on 1 click');

        // 2d) Partial AI tools in larger pane count names BOTH total panes and AI tools
        await c.show(custom('rex-partial-tools', 'rex-running', d => {
            d.rex.terminals = 4;
            d.rex.by_tool = {claude: 1, codex: 0, gemini: 0};
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Stop$/, 'arm Stop with 4 panes and 1 Claude');
        c.expectText(/Ends 4 panes \(1 Claude\)\. Saved layouts stay; running programs stop\./, 'full pane + tool scope');

        // 3) Fresh verified 0 sessions + 0 panes + 0 tools allows 1-click Stop
        clearActions();
        await c.show('rex-zero');
        c.expectText(/No sessions · local/);
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Stop$/, 'one-click Stop');
        await waitFor(() => /systemctl --user stop rex\.socket rex\.service/.test(actions()), 'one-click rex stop');
    });

    test('Rex', 'standby, stopped, service-only and masked-socket modes run exact systemctl targets', async c => {
        const settleAction = () => waitFor(() => !c.ind._actionBusy && !c.ind._rexSettling && !c.ind._recheckId && c.ind._proc === null, 'action settle', 8000);

        await c.show('rex-standby');
        c.expectText(/Standby · starts on use/);
        ok(!c.ind._badge.visible, 'standby does not light panel dot');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Start now$/, 'Start now from standby');
        await waitFor(() => /systemctl --user start rex\.service/.test(actions()), 'start rex.service');
        await settleAction();

        clearActions();
        await c.show('rex-stopped');
        c.expectText(/^Stopped$/m);
        ok(!c.ind._badge.visible, 'stopped does not light panel dot');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Start$/, 'Start from socket-enabled stopped');
        await waitFor(() => /systemctl --user start rex\.socket rex\.service/.test(actions()), 'start rex.socket rex.service');
        await settleAction();

        // Service-only (enabled: service, disabled socket): Start must NOT start rex.socket
        clearActions();
        await c.show(custom('rex-svc-only', 'rex-stopped', d => {
            d.rex.enabled = 'service';
            d.rex.socket_usable = true;
            d.rex.socket_active = false;
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Start$/, 'Start from service-only');
        await waitFor(() => /systemctl --user start rex\.service/.test(actions()), 'service-only start');
        ok(!actions().includes('rex.socket'), `service-only touched rex.socket: ${actions()}`);
        await settleAction();

        // Masked socket on failed service: reset-failed and start touch ONLY rex.service
        clearActions();
        await c.show(custom('rex-masked-failed', 'rex-failed', d => {
            d.rex.enabled = 'service';
            d.rex.socket_usable = false;
            d.rex.socket_active = false;
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Start$/, 'Start from masked-socket failed');
        await waitFor(() => /systemctl --user start rex\.service/.test(actions()), 'masked start');
        ok(actions().includes('systemctl --user reset-failed rex.service'), 'reset-failed rex.service');
        ok(!actions().includes('rex.socket'), `masked socket touched rex.socket: ${actions()}`);
        await settleAction();

        // Masked-but-still-active socket on Stop: Stop MUST stop rex.socket too so listener closes
        clearActions();
        await c.show(custom('rex-masked-active-stop', 'rex-zero', d => {
            d.rex.socket_usable = false;
            d.rex.socket_active = true;
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        await c.click(/^Stop$/, 'Stop with masked-but-active socket');
        await waitFor(() => /systemctl --user stop rex\.socket rex\.service/.test(actions()), 'stop active masked socket');
        await settleAction();

        // Runtime-enabled stopped service must NOT claim "Returns at next login"
        await c.show(custom('rex-runtime-only', 'rex-stopped', d => {
            d.rex.persists = false;
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        c.expectText(/Stopped · phone access offline/);
        c.expectNoText(/Returns at next login/, 'runtime-enabled must not promise persistence');
    });

    test('Rex', 'passive hint & unavailable states, overlapping close/reopen settling, and failed recheck recovery', async c => {
        // 1) Passive running mode: honest header, no duplicate pane count in drawer, copyable flag
        await c.show('rex-running-passive');
        c.expectText(/^4 panes$/m, 'passive header shows panes without claiming verified Tailscale');
        c.expectNoText(/4 panes · Tailscale/, 'passive header must not claim verified Tailscale');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        c.expectNoText(/Up 4h \d+m · 4 panes/, 'drawer does not duplicate pane count already in header');
        c.expectText(/Up 4h \d+m/, 'drawer shows live uptime');
        c.expectText(/Tailscale on · add Rex’s status socket for live address & sign-in:/);
        St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, 'before');
        await c.click(/Copy Rex status-socket flag/, 'copy status-socket flag');
        eq(await clipboardText(), '--extra-listen unix://%t/rex/status.sock', 'copied status-socket flag');

        // 1b) RPC checking, unknown, and unavailable never show the missing-socket hint
        await c.show(custom('rex-ts-checking', 'rex-running-passive', d => {
            d.rex.tailscale.state = 'checking';
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        ok(!c.button(/Copy Rex status-socket flag/), 'no missing-socket hint while checking');

        await c.show(custom('rex-ts-unknown', 'rex-running-passive', d => {
            d.rex.tailscale.state = 'unknown';
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        c.expectText(/Tailscale status unavailable/);
        ok(!c.button(/Copy Rex status-socket flag/), 'no missing-socket hint on successful unknown state');

        await c.show(custom('rex-ts-unavail', 'rex-running-passive', d => {
            d.rex.tailscale.state = 'unavailable';
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        c.expectText(/Tailscale status unavailable/);
        ok(!c.button(/Copy Rex status-socket flag/), 'no missing-socket hint when RPC failed');

        // 2) Overlapping slow Standby run: closing & reopening menu after Start must preserve _rexSettling
        const stBase = JSON.parse(readText(`${SC}/rex-standby.json`));
        const f1 = JSON.parse(JSON.stringify(stBase));
        f1.pending = ['codex.usage'];
        const f2 = JSON.parse(JSON.stringify(stBase));
        f2.pending = [];
        write(`${SC}/rex-slow-standby.stream`, `0.05 ${JSON.stringify(f1)}\n1.5 ${JSON.stringify(f2)}\n`);
        c.close();
        await c.idle();
        scenario('rex-slow-standby', 0.05);
        c.open();
        await waitFor(() => c.ind._rexModel && c.ind._pending.has('codex.usage'), 'first frame of slow standby run');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        const beforeRuns = runs();
        await c.click(/^Start now$/, 'Start now during slow standby run');
        await waitFor(() => c.ind._actionBusy === null && c.ind._rexSettling !== null, 'Start completes while slow run still active');
        // Close and reopen menu BEFORE f2 of the old Standby run lands: _rexSettling must survive!
        c.close();
        await sleep(100);
        scenario('rex-running', 0.35);
        c.open();
        await waitFor(() => !c.ind._pending.has('codex.usage'), 'late Standby frame from pre-action run');
        ok(c.ind._rexSettling !== null, 'close/reopen + late Standby frame must not clear _rexSettling');
        c.expectText(/Starting…/, 'dock stays on Starting… instead of flashing Standby');
        // Post-action refresh runs and lands Running cleanly
        await waitFor(() => runs() > beforeRuns && c.ind._proc === null && c.ind._rexSettling === null, 'post-action recheck clears settling', 8000);
        c.expectText(/1 session · Tailscale/, 'post-action recheck lands Running');

        // 2b) Reopen BEFORE 500 ms timer fires -> exactly ONE post-action collector run (timer cancelled)
        await c.show('rex-stopped');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        const rBeforeQuick = runs();
        await c.click(/^Start$/, 'Start before quick close/reopen');
        await waitFor(() => c.ind._actionBusy === null && c.ind._rexSettling !== null, 'Start finishes');
        c.close();
        await sleep(50);
        scenario('rex-running', 0.08);
        c.open();
        await c.idle();
        await sleep(750); // past the 500 ms recheck timer
        eq(runs() - rBeforeQuick, 1, 'quick reopen triggers exactly one post-action run, not two');
        eq(c.ind._rexSettling, null, 'settling cleared by quick reopen run');

        // 2c) Stay closed PAST 500 ms timer -> _rexSettling stays armed until the next open fetches fresh status
        await c.show('rex-stopped');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        await c.click(/^Start$/, 'Start before long close');
        await waitFor(() => c.ind._actionBusy === null && c.ind._rexSettling !== null, 'Start finishes');
        c.close();
        await sleep(750); // 500 ms recheck timer fires while menu is closed
        ok(c.ind._rexSettling !== null, 'settling preserved while closed until fresh status arrives');
        scenario('rex-running', 0.2);
        c.open();
        await c.idle();
        eq(c.ind._rexSettling, null, 'settling cleared once reopen fetch lands');

        // 3) Failed Restart & failed Stop ALWAYS require one post-command observation (and preserve the error)
        clearActions();
        await c.show('rex-running');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        write(`${SC}/action-fail`, '1');
        scenario('rex-failed', 0.1);
        const beforeRestartFail = runs();
        await c.click(/^Restart$/, 'arm failing Restart');
        await c.click(/Confirm restart/, 'confirm failing Restart');
        await waitFor(() => c.ind._actionBusy === null && c.ind._rexErr, 'Restart fails');
        ok(c.ind._rexSettling?.failed === true, 'failed Restart sets settling guard for reconciliation');
        c.expectText(/Checking…/, 'failed Restart shows Checking… instead of stale green status');
        c.expectNoText(/Working…/, 'buttons do not show contradictory Working… after command exit');
        ok(!c.button(/^Restart$/), 'stale Restart button removed while checking failed state');
        ok(!c.button(/^Stop$/), 'stale Stop button removed while checking failed state');
        await waitFor(() => runs() > beforeRestartFail && c.ind._proc === null && c.ind._rexSettling === null, 'failed Restart reconciles via recheck', 4000);
        c.expectText(/Service failed/, 'post-failure recheck updates dock to real failed state');
        c.expectText(/simulated failure/, 'Restart error preserved after reconciliation');

        // 3b) Failed Restart + FAILED recheck must NEVER fall back to stale green Running + Restart/Stop!
        await c.show('rex-running');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        GLib.rename(`${HOME}/.local/bin/agent-usage`, `${HOME}/.local/bin/agent-usage.off`);
        try {
            await c.click(/^Restart$/, 'arm failing Restart before failed recheck');
            await c.click(/Confirm restart/, 'confirm failing Restart before failed recheck');
            await waitFor(() => c.ind._rexSettling?.unverified === true && c.ind._lastError !== null, 'failed recheck marks Rex unverified', 4000);
            c.expectText(/Status unverified/, 'dock explicitly marks Rex Status unverified');
            c.expectText(/Could not verify current status/, 'drawer explains unverified state');
            c.expectText(/simulated failure/, 'drawer keeps command error while unverified');
            ok(/Restart failed · Rex unverified/.test(c.ind._status.text), `footer reports both failures: ${c.ind._status.text}`);
            ok(!c.button(/^Restart$/), 'stale Restart button removed while unverified');
            ok(!c.button(/^Stop$/), 'stale Stop button removed while unverified');
            ok(c.ind._badge.visible, 'panel badge warns while Rex status is unverified');
        } finally {
            GLib.rename(`${HOME}/.local/bin/agent-usage.off`, `${HOME}/.local/bin/agent-usage`);
        }
        // Refresh recovers cleanly from Status unverified
        scenario('rex-failed', 0.1);
        c.ind._refreshButton.emit('clicked', 1);
        await waitFor(() => c.ind._proc === null && c.ind._rexSettling === null, 'Refresh clears unverified state', 4000);
        c.expectText(/Service failed/, 'Refresh restores verified Rex state');

        // 3c) Failed Stop + close past 500 ms timer + reopen during old run reconciles AND preserves error!
        c.close();
        await c.idle();
        scenario('rex-slow-standby', 0.05);
        c.open();
        await waitFor(() => c.ind._rexModel && c.ind._pending.has('codex.usage'), 'slow run starts');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        const beforeFailClose = runs();
        await c.click(/^Stop$/, 'failing Stop during slow run');
        await waitFor(() => c.ind._actionBusy === null && c.ind._rexSettling?.failed === true, 'Stop fails with settling armed');
        c.close();
        await sleep(600); // 500 ms timer expires while closed; slow run still active
        ok(c.ind._rexErr !== null, 'Rex command error preserved while closed during reconciliation');
        scenario('rex-stopped', 0.1);
        c.open();
        await waitFor(() => runs() > beforeFailClose && c.ind._proc === null && c.ind._rexSettling === null, 'reopen after failed Stop reconciles', 8000);
        c.expectText(/Stopped/, 'reopen after failed Stop updates to real Stopped state');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        c.expectText(/simulated failure/, 'failed Stop error preserved across close/reopen reconciliation');
        GLib.unlink(`${SC}/action-fail`);

        // 3d) Successful Start followed by failed recheck marks Rex unverified (never stuck on checking…)
        await c.show('rex-stopped');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        GLib.rename(`${HOME}/.local/bin/agent-usage`, `${HOME}/.local/bin/agent-usage.off`);
        try {
            await c.click(/^Start$/, 'Start before missing-collector recheck');
            await waitFor(() => c.ind._actionBusy === null && c.ind._rexSettling !== null, 'Start succeeds');
            await waitFor(() => c.ind._rexSettling?.unverified === true && c.ind._lastError !== null, 'missing-collector recheck marks unverified', 4000);
            c.expectText(/Status unverified/, 'dock shows Status unverified after missing-collector recheck');
            ok(!c.button(/^Start$/), 'stale Start button removed while unverified');
            ok(!/checking…/.test(c.ind._status.text), `footer must not stick on checking: ${c.ind._status.text}`);
            ok(/Collector not found · Rex unverified/.test(c.ind._status.text), `footer reports unverified Rex: ${c.ind._status.text}`);
        } finally {
            GLib.rename(`${HOME}/.local/bin/agent-usage.off`, `${HOME}/.local/bin/agent-usage`);
        }
    });

    test('Rex', 'unreadable systemd keeps previously observed Rex unverified, isolates provider errors, and recovers on Refresh', async c => {
        const rexText = () => visibleTexts(c.ind._rexHost).join('\n');

        // 1) Never-seen Rex stays hidden on unreadable systemd
        await c.show('healthy');
        ok(!c.ind._rexHost.visible, 'Rex dock hidden on healthy (no Rex) snapshot');
        await c.show('rex-unreadable');
        ok(!c.ind._rexHost.visible, 'unreadable systemd keeps Rex dock hidden when Rex was never seen');

        // 2) Previously observed Rex with NO command + partial/unreadable systemd becomes Status unverified (no one-click Stop!)
        await c.show('rex-running');
        await c.show('rex-unreadable');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        ok(c.ind._rexHost.visible, 'previously observed Rex stays visible on unreadable systemd without prior command');
        ok(/Status unverified/.test(rexText()), 'dock marks Status unverified on unreadable systemd');
        ok(/Could not verify current status/.test(rexText()), 'drawer explains unverified state without prior command');
        ok(!c.button(/^Stop$/), 'no Stop button offered when systemd state is unreadable');
        ok(/Rex status unverified/.test(c.ind._status.text), `clean footer text: ${c.ind._status.text}`);

        // 3) Failed Rex Restart + unreadable systemd -> Status unverified with distinct Rex error;
        //    unrelated failing Claude action with distinct error keeps Rex's error inside Rex's drawer!
        await c.show('rex-running');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(150);
        write(`${SC}/action-fail`, 'rex-restart-distinct-error');
        scenario('rex-unreadable', 0.1);
        await c.click(/^Restart$/, 'arm Restart before unreadable systemd');
        await c.click(/Confirm restart/, 'confirm Restart before unreadable systemd');
        await waitFor(() => c.ind._rexSettling?.unverified === true && c.ind._proc === null, 'unreadable post-command frame marks Rex unverified', 4000);
        ok(c.ind._rexHost.visible, 'Rex dock stays visible when systemd is unreadable');
        ok(/Status unverified/.test(rexText()), 'dock shows Status unverified on unreadable systemd');
        ok(/Could not verify current status/.test(rexText()), 'drawer keeps recovery prompt on unreadable systemd');
        ok(/rex-restart-distinct-error/.test(rexText()), 'Rex drawer shows Rex distinct error');
        ok(!c.button(/^Restart$/) && !c.button(/^Stop$/), 'no Restart/Stop buttons while unverified');
        ok(/Restart failed · Rex unverified/.test(c.ind._status.text), `footer reports Restart + Rex unverified: ${c.ind._status.text}`);

        write(`${SC}/action-fail`, 'claude-start-distinct-error');
        c.ind._runAction({
            id: 'claude-start', label: 'Start server',
            argv: ['systemctl', '--user', 'start', 'claude-remote-control.service'], done: 'Started',
        });
        await waitFor(() => c.ind._actionBusy === null && c.ind._actionErr?.id === 'claude-start', 'provider action fails while unverified');
        ok(/rex-restart-distinct-error/.test(rexText()), 'Rex drawer keeps its own distinct error while unverified');
        ok(!/claude-start-distinct-error/.test(rexText()), 'Claude error does not leak into Rex drawer');
        ok(/Start server failed · Rex unverified/.test(c.ind._status.text), `footer explicitly names Rex unverified: ${c.ind._status.text}`);

        // 4) Readable Refresh clears unverified AND Rex's independent error STILL survives another provider failure!
        scenario('rex-failed', 0.1);
        c.ind._refreshButton.emit('clicked', 1);
        await waitFor(() => c.ind._proc === null && c.ind._rexSettling === null, 'Refresh recovers once systemd is reachable', 4000);
        ok(/Service failed/.test(rexText()), 'Refresh restores verified Rex status after systemd recovery');
        ok(/rex-restart-distinct-error/.test(rexText()), 'Rex error survives readable Refresh');

        c.ind._runAction({
            id: 'claude-start', label: 'Start server',
            argv: ['systemctl', '--user', 'start', 'claude-remote-control.service'], done: 'Started',
        });
        await waitFor(() => c.ind._actionBusy === null && c.ind._actionErr?.id === 'claude-start', 'provider action fails after readable recheck');
        ok(/rex-restart-distinct-error/.test(rexText()), 'Rex drawer STILL keeps its distinct error even after readable recheck + unrelated provider failure');
        GLib.unlink(`${SC}/action-fail`);
    });

    test('Rex', 'failed: plain-English reason, red panel dot without altering provider tabs, reset-failed then start', async c => {
        await c.show('rex-failed');
        c.expectText(/Service failed/);
        ok(c.ind._badge.visible && c.ind._badge.has_style_class_name('au-level-bad'), 'red panel dot on failed Rex');
        ok(!c.ind._tabDots.claude.visible && !c.ind._tabDots.codex.visible && !c.ind._tabDots.gemini.visible,
            'failed Rex never marks provider tabs as unhealthy');
        eq(c.model('claude').level, 'ok', 'Claude tab stays healthy');

        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        c.expectText(/Exited with an error · 2 restarts/);
        c.expectNoText(/journalctl|exit-code/, 'no raw systemd jargon in failed drawer');
        await c.click(/^Start$/, 'Start failed Rex');
        await waitFor(() => /systemctl --user start rex\.socket rex\.service/.test(actions()), 'reset-failed then start');
        const log = actions();
        ok(log.includes('systemctl --user reset-failed rex.service rex.socket'), `missing reset-failed: ${log}`);
        ok(log.indexOf('reset-failed') < log.indexOf('start rex.socket rex.service'), 'reset-failed before start');
    });

    test('Rex', 'Tailscale sign-in lights amber panel dot and opens validated URL; untrusted URLs are rejected', async c => {
        await c.show('rex-login');
        c.expectText(/Sign-in needed/);
        ok(c.ind._badge.visible && c.ind._badge.has_style_class_name('au-level-warn'), 'amber panel dot on needs_login');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        const orig = Gio.AppInfo.launch_default_for_uri;
        let opened = null;
        Gio.AppInfo.launch_default_for_uri = uri => { opened = uri; return true; };
        try {
            await c.click(/Sign in to Tailscale/);
        } finally {
            Gio.AppInfo.launch_default_for_uri = orig;
        }
        eq(opened, 'https://login.tailscale.com/a/fake123', 'opened Tailscale login URL');

        await c.show(custom('rex-badurls', 'rex-running', d => {
            d.rex.tailscale.https_url = 'https://evil.example/rex';
            d.rex.tailscale.login_url = 'https://evil.example/login';
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        ok(!c.button(/Copy Rex Tailscale address/), 'evil https_url rejected');
        await c.show(custom('rex-badlogin', 'rex-login', d => {
            d.rex.tailscale.login_url = 'https://evil.example/a/bad';
        }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        ok(!c.button(/Sign in to Tailscale/), 'evil login_url rejected');
    });

    // ---------------- quit, and the AI Tracker app ----------------
    test('App', 'the footer has a Quit button', async c => {
        await c.show('healthy');
        const b = c.button(/Quit AI Tracker/);
        ok(b && b.visible, 'no visible Quit button');
        eq(widgetsInPanel(), 1, 'widgets in the top bar');
    });

    test('App', 'Quit closes the menu, says how to open it again, and turns the extension off', async c => {
        await c.show('healthy');
        const em = Main.extensionManager;
        const disabled = [], notes = [];
        em.disableExtension = uuid => { disabled.push(uuid); return true; }; // the real one would end the tests
        const tray = MessageTray.getSystemSource();
        const id = tray.connect('notification-added', (_s, n) => notes.push(`${n.title} | ${n.body}`));
        try {
            const b = c.button(/Quit AI Tracker/);
            ok(b, 'no Quit button');
            b.emit('clicked', 1);
            ok(!c.ind.menu.isOpen, 'menu still open after Quit');
            eq(disabled.length, 0, 'turned off during the click (it must wait until the click is over)');
            await waitFor(() => disabled.length > 0, 'the extension to be turned off', 3000);
        } finally {
            delete em.disableExtension;
            tray.disconnect(id);
        }
        eq(JSON.stringify(disabled), JSON.stringify([ext.uuid]), 'extensions turned off');
        ok(/^AI Tracker quit \| .*search for AI Tracker/.test(notes[0] ?? ''), `notification: ${notes[0]}`);
    });

    test('App', 'the app opens the menu: like a click, one collector run, and nothing more if already open', async c => {
        c.close();
        await c.idle();
        scenario('healthy');
        const before = runs();
        const r = await appOpen();
        eq(r.status, 0, `Open over D-Bus: ${r.out}`);
        await waitFor(() => c.ind.menu.isOpen, 'the menu to open');
        await c.idle();
        eq(runs() - before, 1, 'collector runs');
        const again = await appOpen();
        eq(again.status, 0, 'second Open');
        await sleep(400);
        ok(c.ind.menu.isOpen, 'menu closed by a second Open');
        eq(runs() - before, 1, 'collector runs after a second Open');
    });

    test('App', 'opened from Activities: the menu opens once the overview has closed', async c => {
        c.close();
        await c.idle();
        scenario('healthy');
        Main.overview.show();
        await waitFor(() => Main.overview.visible && !Main.overview.animationInProgress, 'the overview to show');
        try {
            await appOpen();
            await sleep(400);
            ok(!c.ind.menu.isOpen, 'menu opened behind the overview');
        } finally {
            Main.overview.hide();
        }
        await waitFor(() => c.ind.menu.isOpen, 'the menu after the overview closed', 5000);
        await c.idle();
    });

    test('App', 'the real ai-tracker command opens the running widget without a second copy', async c => {
        c.close();
        await c.idle();
        scenario('healthy');
        const r = await runCommand(['env', `AI_TRACKER_UUID=${ext.uuid}`, `${HOME}/.local/bin/ai-tracker`]);
        eq(r.status, 0, `ai-tracker: ${r.out}`);
        await waitFor(() => c.ind.menu.isOpen, 'the menu to open');
        eq(widgetsInPanel(), 1, 'widgets in the top bar');
        await c.idle();
    });

    // ---------------- the real collector's output ----------------
    test('Contract', 'the real collector\'s output (made-up fixture data) is drawn correctly', async c => {
        if (!exists(`${SC}/real-collector.stream`))
            throw skip('run verify/e2e/collector_e2e.py --out first (verify/test-all.sh does)');
        await c.show('real-collector');
        c.expectText(/user@example\.com/); c.expectText(/Example Org/); c.expectText(/^Ultra$/m);
        c.expectText(/Live limits are off/);
        c.expectText(/Connected · 2\/32 sessions/); c.expectText(/• Refactor auth flow/);
        c.expectText(/2 drops today, longest 14s/);
        c.tab('codex'); await sleep(500);
        c.expectText(/codex-user@example\.com/); c.expectText(/^Plus$/m);
        c.expectText(/^7%$/m); c.expectText(/^11%$/m); c.expectText(/^500$/m);
        c.expectText(/^1\.0M$/m); c.expectText(/^28\.0M$/m); c.expectText(/^1\.84B$/m);
        c.expectText(/Phone link connected · my-laptop/);
        c.tab('gemini'); await sleep(500);
        c.expectText(/gemini-user@example\.com|user@example\.com/); c.expectText(/^Ultra$/m);
        c.expectText(/Google login/);
        c.expectText(/^Gemini$/m); c.expectText(/^Google$/m);
        c.expectText(/^Claude & GPT$/m); c.expectText(/^Anthropic · OpenAI$/m);
        c.expectText(/^5-hour$/m);
        c.expectText(/^Weekly$/m);
        const pools = [];
        walk(c.menu(), a => {
            if (a.mapped && a.has_style_class_name?.('au-pool-group'))
                pools.push(a.has_style_class_name('au-pool-partner') ? 'partner' : 'gemini');
        });
        eq(pools, ['gemini', 'partner'], 'Gemini and Claude & GPT pool cards');
        c.expectText(/from cache/);
        c.expectText(/Connected/);
    });

    // ---------------- performance ----------------
    test('Performance', 'each streamed frame redraws in under 40 ms', async c => {
        c.ind.__frameMs = [];
        await c.show('stream');
        await c.show('history');
        const ms = c.ind.__frameMs;
        ok(ms.length >= 3, `frames measured: ${ms.length}`);
        const worst = Math.max(...ms);
        log('frame ms', ms.map(x => x.toFixed(1)).join(' '));
        ok(worst < 40, `slowest frame ${worst.toFixed(1)} ms`);
    });

    test('Performance', 'switching tabs takes under 40 ms', async c => {
        await c.show('history');
        const times = [];
        for (const k of ['codex', 'gemini', 'claude', 'gemini', 'codex', 'claude']) {
            const t0 = GLib.get_monotonic_time();
            c.tab(k);
            times.push((GLib.get_monotonic_time() - t0) / 1000);
            await sleep(400);
        }
        log('tab ms', times.map(x => x.toFixed(1)).join(' '));
        ok(Math.max(...times) < 40, `slowest switch ${Math.max(...times) .toFixed(1)} ms`);
    });

    // ---------------- lifecycle (last: these replace the indicator) ----------------
    test('Lifecycle', 'destroying the widget mid-run stops the collector', async c => {
        scenario('healthy', 30);
        c.open();
        await waitFor(() => c.ind._proc !== null, 'a run');
        // Not in the same frame as the open: GNOME Shell's own panel menus log errors when opened
        // and destroyed within one frame (a plain PanelMenu.Button does too); no person can do that.
        await sleep(300);
        const pid = c.ind._proc.get_identifier();
        ok(pid && exists(`/proc/${pid}`), 'collector process running');
        c.ind.destroy();
        await sleep(800);
        ok(!exists(`/proc/${pid}`), 'collector still running after destroy');
        const gone = await appOpen();
        ok(gone.status !== 0, 'the app link outlived the widget');
        ext.ind = await ext._load('?v=2');
        await sleep(500);
    });

    test('Lifecycle', 'reloading the UI module in place (an update) works', async c => {
        ok(c.ind && c.ind.menu, 'indicator from a re-imported module');
        await c.show('healthy');
        c.expectText(/user@example\.com/);
    });

    test('Lifecycle', 'a new widget removes leftover copies: one in the top bar, and the app reaches it', async c => {
        const previous = c.ind;
        const gone = new Set();
        const oldExtension = new PanelMenu.Button(0.5, 'Agent Usage', false); // the old extension's widget
        Main.panel.addToStatusArea('agent-usage@sigtunnel', oldExtension);
        oldExtension.connect('destroy', () => gone.add('old extension'));
        const loose = new PanelMenu.Button(0.5, 'Agent Usage', false); // in the top bar, but not registered
        const looseBox = loose.container;
        Main.panel._rightBox.insert_child_at_index(looseBox, 0);
        loose.connect('destroy', () => gone.add('loose'));
        const owned = new PanelMenu.Button(0.5, 'Agent Usage', false); // a running extension's own: left alone
        Main.panel.addToStatusArea('e2e-owner@test', owned);
        const other = new PanelMenu.Button(0.5, 'Something else', false); // not ours: left alone
        Main.panel.addToStatusArea('e2e-other@test', other);
        const em = Main.extensionManager;
        em.lookup = uuid => uuid === 'e2e-owner@test' ? {state: 1} : Object.getPrototypeOf(em).lookup.call(em, uuid);
        try {
            ext.ind = await ext._load('?v=leftover'); // a new widget while the previous one is still there
        } finally {
            delete em.lookup;
        }
        await sleep(300);
        try {
            ok(previous._destroyed, 'the previous copy is still there');
            ok(gone.has('old extension') && !Main.panel.statusArea['agent-usage@sigtunnel'], 'the old extension\'s copy is still there');
            // (identity checks only: touching a destroyed actor is itself an error)
            ok(gone.has('loose') && !Main.panel._rightBox.get_children().includes(looseBox), 'an unregistered copy in the top bar is still there');
            ok(Main.panel.statusArea['e2e-owner@test'] === owned, 'a running extension\'s own widget was removed');
            ok(Main.panel.statusArea['e2e-other@test'] === other, 'an unrelated button was removed');
        } finally {
            owned.destroy();
            other.destroy();
        }
        eq(widgetsInPanel(), 1, 'widgets in the top bar');
        scenario('healthy');
        const r = await appOpen();
        eq(r.status, 0, `Open over D-Bus: ${r.out}`);
        await waitFor(() => c.ind.menu.isOpen, 'the new copy\'s menu');
        await c.idle();
    });

    test('Lifecycle', 'no saved snapshot: no dot at login, skeletons on the first open', async c => {
        c.ind.destroy();
        await sleep(300);
        const snap = `${HOME}/.cache/agent-usage/last-snapshot.json`;
        if (exists(snap))
            GLib.unlink(snap);
        ext.ind = await ext._load('?v=3');
        await sleep(500);
        ok(!c.ind._badge.visible && !c.ind._data, 'dot or data without a snapshot');
        scenario('firstever');
        c.open();
        await waitFor(() => c.ind._pending.size > 0, 'first frame');
        ok(c.has(/updating…/), 'loading parts marked');
        await c.idle();
        eq(c.ind._pending.size, 0, 'parts still loading');
    });

    test('Lifecycle', 'collector missing: a clear message instead of a blank menu', async c => {
        GLib.rename(`${HOME}/.local/bin/agent-usage`, `${HOME}/.local/bin/agent-usage.off`);
        try {
            c.ind.destroy();
            await sleep(300);
            const snap = `${HOME}/.cache/agent-usage/last-snapshot.json`;
            if (exists(snap))
                GLib.unlink(snap);
            ext.ind = await ext._load('?v=4');
            await sleep(400);
            c.open();
            await sleep(600);
            c.expectText(/Collector not found/);
        } finally {
            GLib.rename(`${HOME}/.local/bin/agent-usage.off`, `${HOME}/.local/bin/agent-usage`);
        }
    });
}

const RANKED = level => level === 'warn' || level === 'bad';
