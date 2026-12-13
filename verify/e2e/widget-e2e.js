// End-to-end tests of the widget (extension/ai-tracker@danielmapar/ui.js) in a real GNOME Shell 50.
// Runs only inside verify/run.sh's sandbox (started by verify/e2e.sh): headless shell, throwaway
// HOME, a fake collector serving made-up scenarios, and fake systemctl / systemd-run / terminals
// that record what they were asked to run. Nothing here signs in or out, opens a browser or
// touches a real service.
//
// Each test drives the widget like a person would (open the menu, switch tabs, click buttons) and
// checks what is on screen and which commands were run. Results: e2e-results.json, checks.txt and
// one screenshot per test in the output folder.
import Atk from 'gi://Atk';
import Clutter from 'gi://Clutter';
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
        throw new Failure(`empty screenshot geometry for ${name}: ${w}x${h}`);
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
    .filter(a => a.constructor.name === 'AgentUsageIndicator' ||
        a.accessible_name === 'Agent Usage' ||
        a.accessible_name?.startsWith('AI Tracker')).length;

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
        c.ind._switchPending?.clear();
        c.ind._nowS = () => Date.now() / 1000;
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
        const screenshots = [];
        if (only && TESTS.length === 0) {
            results.push({
                group: 'Filter',
                name: `AU_E2E_ONLY=${only} matched 0 tests`,
                status: 'FAIL',
                ms: 0,
                error: `AU_E2E_ONLY=${only} matched 0 tests`,
            });
        }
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
                if (this.ind?.menu?.isOpen) {
                    await shot(slug, this.ind.menu.actor);
                    screenshots.push(`${slug}.png`);
                }
            } catch (e) {
                if (status === 'PASS') {
                    status = 'FAIL';
                    error = `screenshot capture failed: ${e?.message ?? e}`;
                }
            }
            results.push({group: t.group, name: t.name, status, ms: Date.now() - t0, error});
            log(status, `${t.group} › ${t.name}`, error ?? '');
            try {
                await this._reset(c);
            } catch (e) {
                log('reset failed', `${e}`);
            }
        }
        write(`${OUT}/screenshots.json`, JSON.stringify(screenshots, null, 1));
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

    test('Streaming', 'the collector dies mid-run: unfinished parts stay marked incomplete, nothing stays dimmed, footer warns', async c => {
        await c.show('dies');
        eq(c.ind._pending.size, 0, 'parts left loading');
        eq(c.ind._content.opacity, 255, 'content opacity');
        ok(/Collector stopped early/.test(c.ind._lastError?.title ?? ''), `error title: ${c.ind._lastError?.title}`);
        c.expectText(/Stopped early · saved/, 'R5-11: compact stopped-early footer');
        ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), 'R5-11: stopped-early footer not ellipsized');
        c.expectText(/saved · incomplete/, 'unfinished limits explicitly marked saved · incomplete');
    });

    test('Streaming', 'garbage output: the last good data stays, the footer warns', async c => {
        await c.show('healthy');
        await c.show('garbage');
        ok(c.ind._data !== null, 'data kept');
        ok(c.ind._lastError !== null, 'error recorded');
        c.expectText(/user@example\.com/, 'last data still shown');
        ok(c.ind._status.has_style_class_name('au-footer-warn'), 'footer in warning colour');
        c.expectText(/Refresh failed · saved \d\d:\d\d/, 'R5-11: compact failure footer preserves saved timestamp');
        ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), 'R5-11: failure footer fits without ellipsis');
        ok(/Could not read usage data/.test(c.ind._status.accessible_name ?? ''), 'R5-11: detailed explanation preserved in accessible_name');
    });

    test('Streaming', 'a hung collector is stopped after 25 s and the footer says it timed out', async c => {
        scenario('healthy', 60);
        c.open();
        await waitFor(() => c.ind._proc === null, 'the watchdog to stop the run', 32000);
        ok(/timed out/.test(c.ind._lastError?.title ?? ''), `error title: ${c.ind._lastError?.title}`);
        c.expectText(/Timed out · saved/, 'R5-11: compact timed-out footer');
        ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), 'R5-11: timed-out footer not ellipsized');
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
        c.expectNoText(/\[redacted-email\]/, 'Neon R15-01 / R15-10: personal Claude org never renders [redacted-email]');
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

    test('Tokens', 'R3-11: live midnight rollover invalidates rendered daily totals even when refresh fails', async c => {
        await c.show('healthy', 'codex');
        c.expectText(/^24\.5M$/m, 'Codex today shown before midnight');
        c.expectText(/^152\.0M$/m, 'Codex 7d shown before midnight');
        c.expectText(/^1\.84B$/m, 'Codex lifetime shown before midnight');
        c.tab('claude'); await sleep(150);
        c.expectText(/^182\.0M$/m, 'Claude Tokens today shown before midnight');

        // Advance clock across local midnight; failing collector refresh must NOT keep yesterday's daily totals.
        const beforeMidnight = c.ind._localMidnight();
        c.close(); await c.idle();
        const futureEpoch = nowS() + 2 * 86400;
        c.ind._nowS = () => futureEpoch;
        scenario('garbage', 0.1);
        c.tab('codex'); c.open();
        await c.idle(); await sleep(150);
        c.expectNoText(/^24\.5M$/m, 'yesterday Codex today invalidated on midnight reopen + failed refresh');
        c.expectText(/^152\.0M$/m, 'Codex 7-day preserved across midnight');
        c.expectText(/^1\.84B$/m, 'Codex lifetime preserved across midnight');
        c.tab('claude'); await sleep(150);
        c.expectNoText(/^182\.0M$/m, 'yesterday Claude Tokens today invalidated across midnight');

        // R4-10 & R5-09: A late midnight-spanning streamed frame stamped with today's generated_at
        // and yesterday's civil-date ("YYYY-MM-DD") _meta.collection_day (WITHOUT collected_at fallback)
        // MUST NOT resurrect yesterday's daily totals for Codex or Claude, nor may stale last-good cache.
        const prevCivilDay = GLib.DateTime.new_from_unix_local(beforeMidnight + 3600).format('%F');
        const midFrame = JSON.parse(readText(`${SC}/healthy.json`));
        midFrame.generated_at = futureEpoch;
        midFrame._meta = {collection_day: prevCivilDay};
        c.ind._accept(midFrame, 0.2, [], 'patch', c.ind._runSeq + 1);
        await sleep(100);
        c.expectNoText(/^182\.0M$/m, 'R5-09: civil-date midnight-spanning Claude frame keeps yesterday Tokens today hidden');
        c.tab('codex'); await sleep(150);
        c.expectNoText(/^24\.5M$/m, 'R5-09: civil-date midnight-spanning Codex frame keeps yesterday today hidden');
        c.expectText(/^152\.0M$/m, 'R5-09: civil-date midnight-spanning Codex frame preserves 7-day');
        c.expectText(/^1\.84B$/m, 'R5-09: civil-date midnight-spanning Codex frame preserves lifetime');

        const staleFrame = JSON.parse(readText(`${SC}/healthy.json`));
        staleFrame.generated_at = futureEpoch;
        staleFrame.codex.tokens = {
            error: 'timeout',
            stale: {
                account_email: 'user@example.com',
                today: 24500000, last_7_days: 152000000, lifetime: 1840000000,
                fetched_at: futureEpoch - 60, collection_day: prevCivilDay,
            },
        };
        c.ind._accept(staleFrame, 0.2, [], 'patch', c.ind._runSeq + 2);
        await sleep(100);
        c.expectNoText(/^24\.5M$/m, 'R5-09: stale last-good with yesterday civil-date never resurrects today');
        c.expectText(/^152\.0M$/m, 'R5-09: stale last-good preserves 7-day');
        c.expectText(/^1\.84B$/m, 'R5-09: stale last-good preserves lifetime');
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

    test('Remote · Claude', 'a terminal session not on Remote Control is named, with the unwrapped /rc hint', async c => {
        await c.show('heavy');
        c.expectText(/2 of 3 on Remote Control/);
        c.expectText(/Type \/rc in the remaining terminal\./);
        c.expectText(/Not connected: api-refactor/);
        walk(c.menu(), a => {
            if (a instanceof St.Label && a.mapped &&
                (a.has_style_class_name('au-row-detail') || a.has_style_class_name('au-row-hint'))) {
                const layout = a.clutter_text.get_layout();
                ok(!layout.is_ellipsized(), `actionable row text ellipsized: ${a.text}`);
            }
        });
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

    test('Remote · Claude', 'the copy button copies the link and preserves percent-encoded path separators (%26, %3D, %23)', async c => {
        const encoded = 'https://claude.ai/code/env_1%26x%3D2%23frag?environment=env_OK';
        await c.show(custom('encoded-link', 'healthy', d => { d.claude.workers.server.link = encoded; }));
        St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, 'before');
        await c.click(/Copy link/);
        eq(await clipboardText(), encoded, 'clipboard preserves %26/%3D/%23 verbatim');

        const orig = Gio.AppInfo.launch_default_for_uri;
        let opened = null;
        Gio.AppInfo.launch_default_for_uri = uri => { opened = uri; return true; };
        try {
            await c.click(/Open environment in browser/);
        } finally {
            Gio.AppInfo.launch_default_for_uri = orig;
        }
        eq(opened, encoded, 'browser launch preserves %26/%3D/%23 verbatim');
    });

    test('Remote · Claude', 'untrusted, userinfo, non-443 port, or wrong-path links are never offered', async c => {
        for (const bad of [
            'https://evil.example/code?environment=x',
            'https://attacker.com@claude.ai/code?environment=x',
            'https://claude.ai:8443/code?environment=x',
            'https://claude.ai/not-code?environment=x',
            'https://claude.ai/code?environment=env_OK&token=CANARY_QUERY',
            'https://claude.ai/code?token=CANARY_QUERY',
            'https://claude.ai/code\\evil',
        ]) {
            await c.show(custom('badlink', 'healthy', d => { d.claude.workers.server.link = bad; }));
            ok(!c.button(/Open environment in browser/), `open button shown for ${bad}`);
            ok(!c.button(/Copy link/), `copy button shown for ${bad}`);
        }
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
        await c.show(custom('relaydown', 'healthy', d => {
            d.codex.workers.service.relay = {status: 'errored', name: 'my-laptop', observation: 'verified'};
        }), 'codex');
        c.expectText(/Phone link errored/);
        const b = await c.click(/^Restart service/);
        eq(b.label, 'Stops running Codex tasks · click again', 'armed warning');
        b.emit('clicked', 1);
        await waitFor(() => /systemd-run --user --scope --quiet --collect -- \S*codex app-server daemon restart/.test(actions()), 'the restart command');
    });

    test('Remote · Codex', 'service not running: "Start service" runs non-destructive start in its own scope', async c => {
        await c.show('loggedout', 'codex');
        c.expectText(/Not running · phone access unavailable/);
        await c.click(/^Start service/);
        await waitFor(() => /systemd-run --user --scope --quiet --collect -- \S*codex remote-control start --json/.test(actions()), 'the non-destructive start command');
        ok(!/codex-remote-control\.service/.test(actions()), 'Start service must not invoke mutating watchdog');
    });

    test('Remote · Codex', 'a stray server: "Fix now" requires confirmation before running dedicated codex-remote-stop-stray helper', async c => {
        await c.show('heavy', 'codex');
        c.expectText(/Stray Codex server/); c.expectText(/Blocks phone access/);
        const b = await c.click(/^Fix now/, 'arm Fix now');
        eq(b.label, 'Stops unmanaged Codex server · click again', 'armed Fix now warning');
        await sleep(300);
        ok(!/codex-remote-stop-stray|codex-remote-control-watchdog|codex-remote-control\.service/.test(actions()), 'first click on Fix now executed nothing');
        b.emit('clicked', 1);
        await waitFor(() => /systemd-run --user --scope --quiet --collect -- \S*codex-remote-stop-stray/.test(actions()), 'dedicated codex-remote-stop-stray command');
        ok(!/codex-remote-control-watchdog|codex-remote-control\.service/.test(actions()), 'Fix now must never invoke legacy watchdog or systemd unit');
    });

    test('Remote · Codex', 'watchdog timer off: "Turn on" enables it', async c => {
        await c.show(custom('timeroff', 'healthy', d => { d.codex.workers.watchdog.timer_active = false; }), 'codex');
        c.expectText(/Timer is off/);
        await c.click(/^Turn on/);
        await waitFor(() => /systemctl --user enable --now codex-remote-control\.timer/.test(actions()), 'the enable command');
    });

    test('Remote · Codex', 'a failed watchdog check shows its message and "Check again" performs read-only refresh', async c => {
        await c.show('heavy', 'codex');
        c.expectText(/Last check failed/);
        c.expectText(/stray app-server found; restarting service/);
        const beforeRuns = runs();
        await c.click(/^Check again/, 'Check again read-only refresh');
        await waitFor(() => runs() > beforeRuns, 'read-only refresh started');
        await c.idle();
        eq(actions().trim(), '', 'Check again executes zero mutating systemd commands');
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

    test('Remote · Gemini', 'untrusted, cross-host, userinfo, or non-443 links are never offered on Gemini', async c => {
        for (const bad of [
            'https://claude.ai/code?environment=wrong',
            'https://evil@antigravity.google.com',
            'https://antigravity.google.com:8443/remote',
            'https://antigravity.google.com/remote/env_OK?token=CANARY_QUERY',
            'https://antigravity.google.com.evil.com',
        ]) {
            await c.show(custom('badlink-gemini', 'healthy', d => {
                d.gemini.workers.daemon.link = bad;
            }), 'gemini');
            ok(!c.button(/Open dashboard in browser/), `bad link shown: ${bad}`);
        }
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
        fix.emit('clicked', 1); await sleep(60); fix.emit('clicked', 1);
        await waitFor(() => c.ind._actionBusy !== null, 'busy');
        c.expectText(/Stopping stray Codex server…/, 'explicit footer busy text');
        const others = c.buttons(/^(Restart service|Check again)/);
        ok(others.length > 0 && others.every(b => !b.reactive), 'other buttons still clickable');
    });

    test('Fix buttons', 'a failed fix redacts secrets and shows actionable error in footer and under its button', async c => {
        await c.show('fixes', 'codex');
        write(`${SC}/action-fail`, 'simulated failure Bearer secret_tok_canary user@canary.example sk-secretcanary1234');
        const fix = c.button(/^Fix now/);
        fix.emit('clicked', 1); await sleep(60); fix.emit('clicked', 1);
        await waitFor(() => c.ind._actionBusy === null && c.ind._actionErr, 'the failure');
        ok(/failed/.test(c.ind._status.text), `footer: ${c.ind._status.text}`);
        c.expectText(/simulated failure/, 'actionable failure preserved');
        c.expectNoText(/secret_tok_canary|user@canary\.example|sk-secretcanary1234/, 'secrets scrubbed from UI error');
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
        // 2c) R6-08: Unverified running Rex with 0 sessions & 0 panes MUST require 2-step confirmation for Stop & Restart
        await c.show(custom('rex-zero-unv', 'rex-zero', d => { d.rex.observation = 'unverified'; }));
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(200);
        clearActions();
        await c.click(/^Stop$/, 'R6-08: arm Stop on unverified 0/0 Rex');
        c.expectText(/Confirm stop/, 'R6-08: unverified 0/0 Rex Stop must arm');
        c.expectText(/Status is unverified/, 'R6-08: unverified warning shown');
        ok(!/rex\.service/.test(actions()), 'R6-08: unverified Stop ran nothing on 1 click');
        await c.click(/^Restart$/, 'R6-08: arm Restart on unverified 0/0 Rex');
        c.expectText(/Confirm restart/, 'R6-08: unverified 0/0 Rex Restart must arm');
        ok(!/rex\.service/.test(actions()), 'R6-08: unverified Restart ran nothing on 1 click');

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
            ok(/Collector missing · Rex unverified/.test(c.ind._status.text), `footer reports unverified Rex: ${c.ind._status.text}`);
            ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), `Rex unverified footer must not ellipsize: ${c.ind._status.text}`);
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

        for (const badLogin of [
            'https://evil@login.tailscale.com/a/123',
            'https://login.tailscale.com:8443/a/123',
            'https://login.tailscale.com/a/123\\evil',
            'https://login.tailscale.com/a/123?next=evil',
        ]) {
            await c.show(custom('rex-badlogin2', 'rex-login', d => {
                d.rex.tailscale.login_url = badLogin;
            }));
            c.ind._rexToggle.emit('clicked', 1);
            await sleep(150);
            ok(!c.button(/Sign in to Tailscale/), `bad login_url rejected: ${badLogin}`);
        }
    });

    // ---------------- security & isolation regressions ----------------
    test('Security', 'cross-account switch and signed-out tabs never leak previous plan, totals, or quota errors', async c => {
        // 1) Signed-out Gemini with unrelated rate-limit error keeps login guidance
        await c.show(custom('gemini-signedout-rl', 'apierror', d => {
            d.gemini.account = {logged_in: false};
        }), 'gemini');
        c.expectText(/Signed out/);
        c.expectText(/Log in to Antigravity to see your limits/, 'signed-out Gemini shows login hint');
        c.expectNoText(/rate-limiting/, 'signed-out Gemini must never display rate-limit error');

        // 2) Account A -> Account B with pending usage must not inherit Account A's Ultra plan or rings
        await c.show('two', 'gemini');
        c.expectText(/^Ultra$/m, 'Account A has Ultra');
        const baseTwo = JSON.parse(readText(`${SC}/two.json`));
        const f1 = JSON.parse(JSON.stringify(baseTwo));
        f1.gemini.account = {logged_in: true, email: 'userB@example.com', auth_method: 'google'};
        f1.gemini.usage = {plan: 'ultra', windows: [{label: '5-hour · Gemini', pct: 88, resets_at: nowS() + 3600}]};
        f1.codex.account = {logged_in: false};
        f1.codex.tokens = {today: 99000000, last_7_days: 500000000, lifetime: 2000000000};
        f1.pending = ['gemini.usage', 'codex.tokens'];
        const f2 = JSON.parse(JSON.stringify(f1));
        f2.gemini.usage = {plan: 'pro', windows: [{label: '5-hour · Gemini', pct: 12, resets_at: nowS() + 3600}]};
        f2.codex.tokens = null;
        f2.pending = [];
        write(`${SC}/acct-switch.stream`, `0.05 ${JSON.stringify(f1)}\n0.8 ${JSON.stringify(f2)}\n`);
        c.close(); await c.idle();
        scenario('acct-switch', 0.05);
        c.tab('gemini'); c.open();
        await waitFor(() => c.ind._pending.has('gemini.usage'), 'account B pending frame');
        c.expectText(/userB@example\.com/, 'Account B email visible');
        c.expectNoText(/^Ultra$/m, 'Account A plan must not leak onto Account B while usage pending');
        c.expectNoText(/^88%$/m, 'Account A usage ring must not flash under Account B');
        c.tab('codex'); await sleep(150);
        c.expectNoText(/99\.0M|500\.0M|whole account/, 'Signed-out Codex must not display previous account totals');
        await c.idle();
    });

    test('Security', 'click-time Claude occupancy confirmation guards stale/malformed 0/32 and allows verified 0/32', async c => {
        // 1) Stale 0/32 (aged > 30 s) MUST require confirmation
        await c.show(custom('claude-reconn-zero', 'fixes', d => {
            d.claude.workers.server.capacity = '0/32';
            d.claude.workers.server.sessions = [];
        }));
        c.ind._providerFetchedMono -= 40_000_000;
        const staleBtn = await c.click(/^Restart anyway/, 'stale 0/32 restart');
        eq(staleBtn.label, 'Status may be outdated · click again', 'stale 0/32 arms instead of executing');
        await sleep(200);
        ok(!/restart claude/.test(actions()), 'stale 0/32 ran nothing on first click');

        // 2) Malformed capacity MUST require confirmation even if verification flags are set
        await c.show(custom('claude-reconn-badcap', 'fixes', d => {
            d.claude.workers.server.capacity = 'Capacity: 0/abc';
            d.claude.workers.server.capacity_verified = true;
            d.claude.workers.server.observation = 'verified';
            d.claude.workers.server.connectivity_observation = 'verified';
            d.claude.workers.server.occupancy_observation = 'verified';
            d.claude.workers.server.sessions = [];
        }));
        const badCapBtn = await c.click(/^Restart anyway/, 'malformed capacity restart');
        eq(badCapBtn.label, 'Ends its sessions · click again', 'malformed capacity arms');
        await sleep(200);
        ok(!/restart claude/.test(actions()), 'malformed capacity ran nothing on first click');

        // 2b) Historical/unverified or missing occupancy verification on 0/32 MUST require confirmation (R2-02, R3-05, R5-04)
        for (const [tag, patch] of [
            ['missing-occ', srv => { srv.capacity_verified = true; delete srv.occupancy_observation; }],
            ['null-occ', srv => { srv.capacity_verified = true; srv.occupancy_observation = null; }],
            ['unverified-occ', srv => { srv.capacity_verified = true; srv.occupancy_observation = 'unverified'; }],
            ['null-verified', srv => { srv.capacity_verified = null; srv.occupancy_observation = 'verified'; }],
            ['string-verified', srv => { srv.capacity_verified = 'true'; srv.occupancy_observation = 'verified'; }],
            ['false-verified', srv => { srv.capacity_verified = false; srv.occupancy_observation = 'verified'; }],
        ]) {
            clearActions();
            await c.show(custom(`claude-reconn-${tag}`, 'fixes', d => {
                d.claude.workers.server.capacity = '0/32';
                d.claude.workers.server.observation = 'verified';
                d.claude.workers.server.connectivity_observation = 'verified';
                d.claude.workers.server.sessions = [];
                patch(d.claude.workers.server);
            }));
            const btn = await c.click(/^Restart anyway/, `${tag} 0/32 restart`);
            eq(btn.label, 'Capacity unverified · click again', `${tag}: 0/32 arms instead of executing`);
            await sleep(150);
            ok(!/restart claude/.test(actions()), `${tag}: ran nothing on first click`);
        }

        // 3) Fresh affirmatively verified 0/32 (capacity_verified: true, occupancy_observation: 'verified') allows one-click restart
        clearActions();
        await c.show(custom('claude-reconn-verified-zero', 'fixes', d => {
            d.claude.workers.server.capacity = '0/32';
            d.claude.workers.server.capacity_verified = true;
            d.claude.workers.server.observation = 'verified';
            d.claude.workers.server.connectivity_observation = 'verified';
            d.claude.workers.server.occupancy_observation = 'verified';
            d.claude.workers.server.sessions = [];
        }));
        await c.click(/^Restart anyway/, 'fresh verified 0/32 one-click restart');
        await waitFor(() => /systemctl --user restart claude-remote-control\.service/.test(actions()), 'fresh verified 0/32 runs in one click');
    });

    test('Security', 'R3-03/R4-02: confirming Switch… cancels in-flight pre-switch stream, rejects stale runs, purges before Frame 1, and stays suppressed on failure', async c => {
        await c.show('healthy', 'codex');
        c.expectText(/user@example\.com/);
        c.expectText(/^Plus$/m);
        c.expectText(/^24\.5M$/m);

        // R4-02: Trigger Switch… -> Confirm WHILE a slow pre-switch collector stream is actively running
        // (WITHOUT manually cancelling the stream in the test!).
        c.close(); await c.idle();
        scenario('healthy', 1.8);
        c.tab('codex'); c.open();
        await waitFor(() => c.ind._streamHandle !== null, 'pre-switch slow collector stream active');
        const preSwitchSeq = c.ind._runSeq;
        await c.click(/^Switch…/, 'arm Codex switch during active stream');
        await c.click(/^Confirm$/, 'confirm Codex switch during active stream');
        await waitFor(() => !c.ind.menu.isOpen, 'menu closed after Confirm');
        eq(c.ind._streamHandle, null, 'R4-02: beginAccountSwitch cancelled active pre-switch stream immediately');
        eq(c.ind._switchPending.get('codex'), preSwitchSeq, 'R4-02: switch watermark recorded active generation');

        // Even if a late frame from the pre-switch generation arrives, it MUST NOT restore Account A or clear _switchPending.
        const staleAccountA = JSON.parse(readText(`${SC}/healthy.json`));
        c.ind._accept(staleAccountA, 0.2, [], 'patch', preSwitchSeq);
        ok(c.ind._switchPending.has('codex'), 'R4-02: pre-switch generation frame never clears _switchPending');
        eq(c.model('codex').account.identity, null, 'R4-02: pre-switch generation frame never restores Account A identity');
        eq(c.model('codex').account.loading, true, 'R4-02: pre-switch generation frame keeps account loading');
        eq(c.model('codex').account.title, 'Checking account…', 'R4-02: pre-switch generation frame stays in Checking account…');
        eq(c.model('codex').tokens, null, 'R4-02: pre-switch generation frame never restores Account A Codex tokens');

        // R5-02: A strictly newer frame returning {logged_in: false, observation: 'unavailable'} MUST preserve _switchPending!
        const unavailPost = JSON.parse(readText(`${SC}/healthy.json`));
        unavailPost.codex.account = {logged_in: false, observation: 'unavailable'};
        c.ind._accept(unavailPost, 0.2, [], 'patch', preSwitchSeq + 1);
        ok(c.ind._switchPending.has('codex'), 'R5-02: unavailable post-switch identity preserves _switchPending');
        eq(c.model('codex').account.unavailable, true, 'R5-02: unavailable post-switch identity renders unavailable');
        eq(c.model('codex').tokens, null, 'R5-02: unavailable post-switch identity keeps Codex tokens purged');

        // Reopen with FAILING collector immediately (zero manual stream cancel!): previous account MUST stay suppressed.
        scenario('garbage', 0.1);
        c.tab('codex');
        c.open();
        await c.idle(); await sleep(150);
        c.expectText(/Account status unavailable/, 'after failed post-switch refresh: unavailable state shown');
        c.expectNoText(/user@example\.com/, 'after failed refresh: previous email never restored');
        c.expectNoText(/^Plus$/m, 'after failed refresh: previous plan never restored');
        c.expectNoText(/^24\.5M$|^152\.0M$|^1\.84B$/m, 'after failed refresh: previous Codex totals never restored');
        ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), 'R5-11: post-switch failure footer fits without truncation');

        // Reopen with a slow collector (1.2 s) while still pending: inspect BEFORE Frame 1 arrives!
        c.close(); await c.idle();
        scenario('healthy', 1.2);
        c.tab('codex');
        c.open();
        await sleep(120);
        c.expectText(/Checking account…/, 'before Frame 1: calm Checking account… shown');
        c.expectNoText(/user@example\.com/, 'before Frame 1: previous email purged');
        c.expectNoText(/^Plus$/m, 'before Frame 1: previous plan purged');
        c.expectNoText(/^11%$/m, 'before Frame 1: previous limits purged');
        c.expectNoText(/^24\.5M$|^152\.0M$|^1\.84B$/m, 'before Frame 1: previous Codex account-wide tokens purged');
        c.expectText(/Phone link connected/, 'before Frame 1: local Remote access preserved');
        // Let the strictly newer post-switch run finish naturally and resolve _switchPending.
        await c.idle(); await sleep(150);
        ok(!c.ind._switchPending.has('codex'), 'R4-02: strictly newer live run resolves _switchPending');

        // Claude switch preserves machine-local Tokens today while purging account-scoped fields.
        await c.show('healthy', 'claude');
        await c.click(/^Switch…/, 'arm Claude switch');
        await c.click(/^Confirm$/, 'confirm Claude switch');
        scenario('garbage', 0.1);
        c.tab('claude'); c.open();
        await c.idle(); await sleep(150);
        c.expectNoText(/user@example\.com/, 'Claude post-switch failed refresh hides previous email');
        c.expectNoText(/^24%$/m, 'Claude post-switch failed refresh hides previous limits');
        c.expectText(/^182\.0M$/m, 'Claude post-switch preserves machine-local Tokens today');

        // R6-05, R7-08, R8-08 & Neon R7-N2: Verify stale-OAuth fallback suppression FIRST, then end
        // on the production-shaped Gemini API-key payload ({windows: [], credits: null}) so this test's
        // saved screenshot captures the clean API-key notice ("Limits unavailable for API keys").
        const apiKeyStaleScenario = custom('r6-05-gemini-apikey', 'healthy', d => {
            d.gemini.account = {logged_in: true, email: null, auth_method: 'apikey', observation: 'verified'};
            d.gemini.usage = {
                error: 'Quota unavailable for API key',
                stale: {plan: 'ultra', windows: [{label: '5-hour · Gemini', pct: 80}], fetched_at: nowS() - 60},
            };
        });
        await c.show(apiKeyStaleScenario, 'gemini');
        ok(!c.button(/^Switch…/), 'R6-05: API-key stale payload hides OAuth Switch…');
        c.expectNoText(/^Ultra$/m, 'R6-05: API-key auth suppresses stale OAuth plan');
        c.expectNoText(/^80%$/m, 'R6-05: API-key auth suppresses stale OAuth quota windows');

        // Production Gemini API-key switch: resolves _switchPending cleanly on first live post-switch run.
        await c.show('healthy', 'gemini');
        const apiKeyProdScenario = custom('r7-08-gemini-apikey-prod', 'healthy', d => {
            d.gemini.account = {logged_in: true, email: null, auth_method: 'apikey', observation: 'verified'};
            d.gemini.usage = {windows: [], credits: null};
        });
        await c.click(/^Switch…/, 'arm Gemini switch for API-key test');
        await c.click(/^Confirm$/, 'confirm Gemini switch for API-key test');
        await waitFor(() => !c.ind.menu.isOpen, 'menu closed after Gemini Confirm');
        scenario(apiKeyProdScenario, 0.05);
        c.tab('gemini'); c.open();
        await c.idle(); await sleep(120);
        ok(!c.ind._switchPending.has('gemini'), 'R6-05: verified API-key post-switch live run clears _switchPending immediately');
        c.expectNoText(/Checking account…/, 'R6-05: API-key auth does not stall in Checking account…');
        ok(!c.button(/^Switch…/), 'R6-05: API-key auth hides OAuth Switch… button');
        c.expectText(/^API key$/m, 'R7-08: API-key title rendered');
        c.expectText(/^Environment key$/m, 'R7-08: non-duplicate API-key subtitle rendered');
        c.expectText(/Limits unavailable for API keys/, 'R7-08: explicit API-key quota notice rendered for production payload');
        c.expectText(/Quota windows are only reported for Google account logins\./, 'R8-08: Gemini API-key quota explanation rendered');
        c.expectNoText(/No active limit windows/, 'R7-08: never mislabels API-key mode as No active limit windows');
    });

    test('Security', 'R3-01: missing codex-remote-stop-stray disables Fix now even if legacy watchdog exists', async c => {
        const helper = `${HOME}/.local/bin/codex-remote-stop-stray`;
        const legacy = `${HOME}/.local/bin/codex-remote-control-watchdog`;
        const backup = `${HOME}/.local/bin/codex-remote-stop-stray.bak`;
        GLib.rename(helper, backup);
        write(legacy, '#!/bin/sh\necho LEGACY_CALLED >> "$HOME/scenarios/actions.log"\nexit 0\n');
        GLib.chmod(legacy, 0o755);
        try {
            await c.show('heavy', 'codex');
            ok(!c.button(/^Fix now/), 'Fix now absent when dedicated helper is missing');
            c.expectText(/Run \.\/install\.sh to enable safe stray cleanup/, 'install.sh hint shown when helper absent');
            ok(!/LEGACY_CALLED/.test(actions()), 'legacy watchdog never invoked');
        } finally {
            GLib.rename(backup, helper);
            if (exists(legacy))
                GLib.unlink(legacy);
        }
        await c.show('heavy', 'codex');
        ok(c.button(/^Fix now/) !== null, 'Fix now restored once dedicated helper is installed');
    });

    test('Security', 'unknown/unverified Claude/Gemini daemons and all-pending Codex workers suppress repairs and false healthy banners', async c => {
        // R3-04: Active Claude with null state & observation=unverified never offers Restart anyway
        await c.show(custom('claude-null-unv', 'healthy', d => {
            d.claude.workers.server = {
                service_active: true, since: nowS() - 300, state: null, capacity: null,
                capacity_verified: false, link: null, sessions: [], observation: 'unverified',
            };
        }), 'claude');
        c.expectText(/Status unknown/, 'active Claude null/unverified shows Status unknown');
        ok(!c.button(/Restart/), 'active Claude null/unverified offers no Restart anyway button');

        // R4-04: Active Connected + observation=unverified MUST NOT render "Remote access healthy"
        await c.show(custom('claude-conn-unv', 'healthy', d => {
            d.claude.workers.server = {
                service_active: true, since: nowS() - 300, state: 'Connected', capacity: '0/32',
                capacity_verified: false, link: null, sessions: [], observation: 'unverified',
            };
        }), 'claude');
        c.expectText(/Unknown/, 'R4-04: Claude Connected+unverified renders Unknown chip');
        c.expectNoText(/Remote access healthy/, 'R4-04: Claude Connected+unverified never claims Remote access healthy');

        // R5-03: Missing observation on stopped or active service NEVER emits Start or Remote access healthy;
        // real collector watchdog timer_state: "reloading" renders calm Reloading…!
        await c.show(custom('claude-no-obs-down', 'healthy', d => {
            d.claude.workers.server = {service_active: false, state: null, sessions: []};
        }), 'claude');
        c.expectText(/Unknown/, 'R5-03: Claude service_active:false without observation renders Unknown');
        ok(!c.button(/Start server/), 'R5-03: missing observation on stopped Claude offers no Start server');

        await c.show(custom('codex-wd-timer-reloading', 'healthy', d => {
            d.codex.workers.watchdog = {timer_active: null, timer_state: 'reloading', observation: 'unverified'};
        }), 'codex');
        c.expectText(/Reloading…/, 'R5-03: real collector watchdog timer_state=reloading renders calm Reloading…');
        ok(!c.button(/Turn on/), 'R5-03: watchdog timer_state=reloading offers no Turn on button');

        // R7-04: Unavailable process scans for Claude & Gemini sessions render Unknown + warning (NEVER None / healthy).
        await c.show(custom('claude-sessions-unavail', 'healthy', d => {
            d.claude.workers.sessions = {total: 0, connected: 0, not_connected: [], observation: 'unavailable'};
        }), 'claude');
        c.expectText(/Session status unavailable/, 'R7-04: Claude unavailable sessions renders Session status unavailable');
        c.expectNoText(/No interactive sessions open/, 'R7-04: Claude unavailable sessions never claims No interactive sessions open');
        c.expectNoText(/Remote access healthy/, 'R7-04: Claude unavailable sessions never claims Remote access healthy');

        await c.show(custom('gemini-sessions-unavail', 'healthy', d => {
            d.gemini.workers.sessions = {total: 0, connected: 0, observation: 'unavailable'};
        }), 'gemini');
        c.expectText(/Session status unavailable/, 'R7-04: Gemini unavailable sessions renders Session status unavailable');
        c.expectNoText(/Remote access healthy/, 'R7-04: Gemini unavailable sessions never claims Remote access healthy');

        // R7-05: Two-frame Codex stopped process discovery + pending relay -> NO Start service -> connected relay -> Unknown.
        const rf1 = JSON.parse(readText(`${SC}/healthy.json`));
        rf1.codex.workers.service = {running: false, observation: 'verified', relay: null};
        rf1.pending = ['codex.relay'];
        const rf2 = JSON.parse(readText(`${SC}/healthy.json`));
        rf2.codex.workers.service = {running: false, observation: 'verified', relay: {status: 'connected', connected: true, observation: 'verified'}};
        rf2.pending = [];
        write(`${SC}/r7-05-relay-pending.stream`, `0.05 ${JSON.stringify(rf1)}\n0.5 ${JSON.stringify(rf2)}\n`);
        c.close(); await c.idle();
        scenario('r7-05-relay-pending', 0.05);
        c.tab('codex'); c.open();
        await waitFor(() => c.ind._pending.has('codex.relay'), 'R7-05 Frame 1 pending relay');
        ok(!c.button(/^Start service/), 'R7-05 Frame 1: stopped Codex with pending relay offers NO Start service');
        await c.idle(); await sleep(100);
        c.expectText(/Service status inconsistent/, 'R7-05 Frame 2: connected relay renders inconsistent Unknown');
        ok(!c.button(/^Start service/), 'R7-05 Frame 2: contradictory stopped+connected offers NO Start service');

        // R8-05: Early stream termination with pending codex.relay AND explicit unavailable relay both suppress Start service.
        write(`${SC}/r8-05-relay-early-die.stream`, `0.05 ${JSON.stringify(rf1)}\n`);
        c.close(); await c.idle();
        scenario('r8-05-relay-early-die', 0.05);
        c.tab('codex'); c.open();
        await c.idle(); await sleep(120);
        c.expectText(/Relay status unavailable/, 'R8-05: early-terminated relay renders Relay status unavailable');
        ok(!c.button(/^Start service/), 'R8-05: early-terminated relay suppresses Start service');

        await c.show(custom('r8-05-relay-unavail', 'healthy', d => {
            d.codex.workers.service = {running: false, observation: 'verified', relay: {status: 'unavailable', observation: 'unavailable'}};
        }), 'codex');
        c.expectText(/Relay status unavailable/, 'R8-05: unavailable relay renders Relay status unavailable');
        ok(!c.button(/^Start service/), 'R8-05: unavailable relay suppresses Start service');

        // R4-04: Transitional activating state stays calm with NO Start button
        await c.show(custom('claude-activating', 'healthy', d => {
            d.claude.workers.server = {
                service_active: false, service_state: 'activating', since: null, state: null,
                capacity: null, capacity_verified: false, link: null, sessions: [],
            };
        }), 'claude');
        c.expectText(/Starting…/, 'R4-04: transitional activating renders Starting…');
        c.expectText(/Checking remote access…/, 'R4-04: transitional activating banner is calm Checking remote access…');
        ok(!c.button(/Start server/), 'R4-04: transitional activating offers no Start server button');

        // R4-05 / Neon R4-01: Real collector Claude Reconnecting (connectivity verified, occupancy unverified)
        // preserves 2-step Restart anyway button while guarding against accidental 1-click restart!
        clearActions();
        await c.show(custom('claude-real-reconn', 'healthy', d => {
            d.claude.workers.server = {
                service_active: true, service_state: 'active', since: nowS() - 300, state: 'Reconnecting',
                capacity: '0/32', capacity_verified: false, link: null, sessions: [],
                observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'unverified',
            };
        }), 'claude');
        const realReconnBtn = await c.click(/^Restart anyway/, 'R4-05: real collector Claude Reconnecting exposes Restart anyway');
        eq(realReconnBtn.label, 'Capacity unverified · click again', 'R4-05: first click arms 2-step confirmation');
        await sleep(150);
        ok(!/restart claude/.test(actions()), 'R4-05: first click executes nothing');
        await c.click(/Capacity unverified · click again/, 'R4-05: second click executes restart');
        await waitFor(() => /systemctl --user restart claude-remote-control\.service/.test(actions()),
            'R4-05: second click restarts Claude server');

        // R12-05 & R13-04: Connected Claude server with capacity_verified=false NEVER renders "Connected · 0/32 sessions"
        // AND suppresses the clickable claude.ai/code session link when occupancy/capacity is unverified.
        await c.show(custom('claude-conn-unv-cap', 'healthy', d => {
            d.claude.workers.server = {
                service_active: true, since: nowS() - 300, state: 'Connected',
                capacity: '0/32', capacity_verified: false, link: 'https://claude.ai/code?environment=env_UNV', sessions: [],
                observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'unverified',
            };
        }), 'claude');
        c.expectText(/Connected · Capacity unverified/, 'R12-05: Connected Claude with unverified capacity shows Capacity unverified');
        c.expectNoText(/0\/32 sessions/, 'R12-05: Connected Claude with unverified capacity never shows 0/32 sessions');
        ok(!c.button(/Open environment in browser/), 'R13-04: unverified Claude occupancy suppresses Open environment button');

        // R11-05: Defense-in-depth redaction on Gemini daemon instance_name
        await c.show(custom('gemini-inst-redact', 'healthy', d => {
            d.gemini.workers.daemon = {
                service_active: true, since: nowS() - 300, state: 'Connected',
                instance_name: 'lab token=CANARY_HOST', link: 'https://antigravity.google.com',
                observation: 'verified',
            };
        }), 'gemini');
        c.expectText(/Connected · lab token=\[redacted\]/, 'R11-05: Gemini instance_name credential redacted');
        c.expectNoText(/CANARY_HOST/, 'R11-05: Gemini instance_name never leaks canary');

        // R2-CODE-1 & R2-13: Real collector Gemini Unknown/unverified payload
        await c.show(custom('gemini-unknown-unv', 'healthy', d => {
            d.gemini.workers.daemon = {
                service_active: true, since: nowS() - 300, state: 'Unknown', instance_name: 'devbox',
                link: 'https://antigravity.google.com', drops_today: null, observation: 'unverified', journal_ok: true,
            };
        }), 'gemini');
        c.expectText(/Status unknown · devbox/, 'Gemini Unknown/unverified renders clean status');
        c.expectNoText(/Unknown…/, 'Gemini Unknown/unverified must not append ellipsis');
        ok(!c.button(/Restart/), 'Gemini Unknown/unverified offers no restart button');

        // R2-CODE-2, R2-13 & R3-04: Frame 1 all-pending Codex workers render Checking… and calm Checking remote access… banner
        const f1 = JSON.parse(readText(`${SC}/healthy.json`));
        f1.codex.workers.service = {running: null, since: null, relay: null, observation: 'pending'};
        f1.codex.workers.watchdog = {timer_active: null, observation: 'pending'};
        f1.codex.workers.ssh = {active: null, observation: 'pending'};
        f1.pending = ['codex.service', 'codex.relay', 'codex.watchdog', 'codex.ssh'];
        const f2 = JSON.parse(readText(`${SC}/healthy.json`));
        f2.pending = [];
        write(`${SC}/pending-workers.stream`, `0.05 ${JSON.stringify(f1)}\n0.9 ${JSON.stringify(f2)}\n`);
        c.close(); await c.idle();
        scenario('pending-workers', 0.05);
        c.tab('codex'); c.open();
        await waitFor(() => c.ind._pending.has('codex.service'), 'all-pending codex frame');
        c.expectText(/Checking remote access…/, 'R3-04: all-pending Codex shows calm Checking remote access… banner');
        c.expectNoText(/Remote access healthy/, 'R3-04: all-pending Codex must never claim Remote access healthy');
        ok(!c.button(/Restart service/), 'pending Codex service offers no premature Restart service button');
        ok(!c.button(/Turn on/), 'pending Codex watchdog offers no premature Turn on button');
        await c.idle();
    });

    test('Security', 'hung actions time out cleanly, kill parent + descendants, skip step 2, and redact all credential canaries', async c => {
        await c.show('healthy');
        const origTimeout = c.ind._actionTimeoutMs;
        c.ind._actionTimeoutMs = 900;
        const step2Marker = `${SC}/step2-ran`;
        const descPidFile = `${SC}/desc-pid`;
        if (exists(step2Marker))
            GLib.unlink(step2Marker);
        if (exists(descPidFile))
            GLib.unlink(descPidFile);
        try {
            // 1) Hung multi-step action with sleeping descendant: kills BOTH parent and descendant, skips step 2 (R3-09)
            c.ind._runAction({
                id: 'test-hang', label: 'Repair test', busy: 'Running repair…',
                steps: [
                    ['sh', '-c', `sleep 30 & echo $! > ${descPidFile}; sleep 30`],
                    ['sh', '-c', `touch ${step2Marker}`],
                ],
                done: 'Done', recheckMs: 60_000,
            });
            await waitFor(() => c.ind._actionProc !== null && exists(descPidFile) && readText(descPidFile).trim().length > 0, 'hung action + descendant spawned');
            const pid = c.ind._actionProc.get_identifier();
            const descPid = readText(descPidFile).trim();
            ok(pid && exists(`/proc/${pid}`), 'hung action parent alive');
            ok(descPid && exists(`/proc/${descPid}`), 'hung action descendant alive before timeout');
            c.expectText(/Running repair…/, 'explicit busy string shown');
            await waitFor(() => c.ind._actionBusy === null, 'hung action timed out', 4000);
            await sleep(400);
            ok(!pid || !exists(`/proc/${pid}`), 'hung action parent process killed');
            ok(!exists(`/proc/${descPid}`), 'R3-09: hung action descendant process killed');
            ok(!exists(step2Marker), 'step 2 never ran after step 1 timeout');
            ok(/timed out · unverified/.test(c.ind._status.text), `timeout footer: ${c.ind._status.text}`);
            if (c.ind._recheckId) { GLib.source_remove(c.ind._recheckId); c.ind._recheckId = 0; }

            // 2) Child exits while grandchild holds stderr open: finishes promptly without waiting for timeout
            c.ind._actionTimeoutMs = 6000;
            const t0 = Date.now();
            c.ind._runAction({
                id: 'test-inherited-stderr', label: 'Inherited test', busy: 'Checking…',
                argv: ['sh', '-c', '(sleep 8) >&2 & echo child-ok >&2; exit 0'],
                done: 'Inherited done', recheckMs: 60_000,
            });
            await waitFor(() => c.ind._actionBusy === null, 'inherited stderr action exits promptly', 2500);
            ok(Date.now() - t0 < 2200, `inherited stderr finished fast (${Date.now() - t0} ms)`);
            if (c.ind._recheckId) { GLib.source_remove(c.ind._recheckId); c.ind._recheckId = 0; }

            // 3) Full ActionRunner -> _actionErr -> rendered worker-row au-action-error path (R3-02, R4-01, R5-01)
            // Switch to `fixes` so id 'claude-restart' renders its visible .au-action-error label on screen!
            await c.show('fixes', 'claude');
            const renderedActionErrorText = () => {
                const found = [];
                walk(c.menu(), a => {
                    if (a instanceof St.Label && a.mapped && a.has_style_class_name('au-action-error'))
                        found.push(a.text);
                });
                return found.join('\n');
            };
            c.ind._runAction({
                id: 'claude-restart', label: 'Excess stderr', busy: 'Running…',
                argv: ['sh', '-c', 'head -c 200000 /dev/zero | tr "\\0" "x" >&2; echo "" >&2; echo "Bearer big_secret_99 failed" >&2; exit 1'],
                done: 'Done', recheckMs: 60_000,
            });
            await waitFor(() => c.ind._actionBusy === null, 'excess stderr action exits', 4000);
            ok(c.ind._actionErr && c.ind._actionErr.text.length <= 160, 'stderr clipped <= 160 chars');
            ok(!c.ind._actionErr.text.includes('big_secret_99'), 'canary scrubbed from excess stderr');

            // R5-01: JSON password crossing the exact 16 KiB capture boundary through ActionRunner -> au-action-error!
            c.ind._runAction({
                id: 'claude-restart', label: '16KiB boundary', busy: 'Running…',
                argv: ['sh', '-c',
                    'python3 -c \'import sys; sys.stderr.write("x"*16370 + "\\"password\\":\\"CANARY_16K_BOUNDARY_SECRET\\"\\n")\'; exit 1'],
                done: 'Done', recheckMs: 60_000,
            });
            await waitFor(() => c.ind._actionBusy === null, '16 KiB boundary action exits', 4000);
            const rowErr16k = renderedActionErrorText();
            ok(rowErr16k.length > 0, 'R5-01: 16 KiB failure renders visible .au-action-error row label');
            eq(c.ind._actionErr.text, 'Command failed (output truncated).', 'R6-01: 16 KiB sensitive truncation returns exact generic message');
            ok(!c.ind._actionErr.text.includes('CANARY_16K') && !rowErr16k.includes('CANARY_16K'),
                `R5-01: 16 KiB crossing password never leaks in _actionErr or rendered label (${rowErr16k})`);

            // R12-02: Real ActionRunner subprocess stderr carrying raw 8-bit 0x9B CSI byte (decodeUntrustedBytes -> redactError -> .au-action-error).
            c.ind._runAction({
                id: 'claude-restart', label: 'Raw 0x9B C1', busy: 'Running…',
                argv: ['sh', '-c',
                    'python3 -c \'import sys; sys.stderr.buffer.write(b"raw9b \\x9b31msk-ant-api99123456\\x9b0m\\n")\'; exit 1'],
                done: 'Done', recheckMs: 60_000,
            });
            await waitFor(() => c.ind._actionBusy === null, 'raw 0x9B action exits', 4000);
            const rowErr9b = renderedActionErrorText();
            ok(rowErr9b.includes('raw9b') && c.ind._actionErr.text.includes('raw9b'),
                `R12-02: raw 0x9B rendered error keeps marker (${rowErr9b})`);
            ok(!c.ind._actionErr.text.includes('sk-ant-api99123456') && !rowErr9b.includes('sk-ant-api99123456'),
                `R12-02: raw 0x9B CSI sk- token never leaks (${rowErr9b})`);

            // R12-13 & R13-01..R19-05: Drive rendered action-error verification directly from shared verify/redaction-corpus.json
            // covering ALL 164/164 corpus canaries (c01-c164) through _actionErr -> real .au-action-error St.Label!
            const {redactError} = await import('./lib/format.js');
            const corpusPath = `${SC}/redaction-corpus.json`;
            ok(exists(corpusPath), `R12-13: shared redaction corpus staged at ${corpusPath}`);
            const corpus = JSON.parse(readText(corpusPath));
            ok(Array.isArray(corpus.canaries) && corpus.canaries.length >= 164,
                `R12-13: expected >= 164 shared corpus canaries, got ${corpus.canaries?.length}`);
            for (const entry of corpus.canaries) {
                const redacted = redactError(entry.input, 160);
                c.ind._actionErr = {id: 'claude-restart', text: redacted || 'The command failed.'};
                c.ind._render('patch');
                ok(c.ind._actionErr.text.length <= 160, `R12-13 [${entry.name}]: clipped <= 160 chars`);
                const rowErr = renderedActionErrorText();
                ok(rowErr.length > 0, `R12-13 [${entry.name}]: rendered .au-action-error visible`);
                const screenText = c.text();
                for (const m of entry.must_contain ?? []) {
                    ok(c.ind._actionErr.text.includes(m), `R12-13 [${entry.name}]: marker ${m} missing in _actionErr (${c.ind._actionErr.text})`);
                    ok(rowErr.includes(m), `R12-13 [${entry.name}]: marker ${m} missing in .au-action-error (${rowErr})`);
                }
                for (const f of entry.forbidden ?? []) {
                    ok(!c.ind._actionErr.text.includes(f), `R12-13 [${entry.name}]: forbidden ${f} leaked in _actionErr`);
                    ok(!rowErr.includes(f), `R12-13 [${entry.name}]: forbidden ${f} leaked in .au-action-error`);
                    ok(!screenText.includes(f), `R12-13 [${entry.name}]: forbidden ${f} leaked on screen`);
                }
            }

            // 4) R4-08 & R5-08: Missing trusted setsid OR kill fails closed and spawns zero unprotected child processes.
            const noSetsidMarker = `${SC}/r408-nosetsid-ran`;
            if (exists(noSetsidMarker))
                GLib.unlink(noSetsidMarker);
            const origResolve = c.ind._actionRunner._resolveSetsid;
            const origKill = c.ind._actionRunner._resolveKill;
            c.ind._actionRunner._resolveSetsid = () => null;
            try {
                c.ind._runAction({
                    id: 'test-no-setsid', label: 'No setsid test', busy: 'Running…',
                    argv: ['sh', '-c', `touch ${noSetsidMarker}`],
                    done: 'Done', recheckMs: 60_000,
                });
                await waitFor(() => c.ind._actionBusy === null, 'missing-setsid action completes immediately', 2000);
                ok(/setsid process-group launcher unavailable/.test(c.ind._actionErr?.text ?? ''),
                    `R4-08: missing setsid reports explicit error (${c.ind._actionErr?.text})`);
                ok(!exists(noSetsidMarker), 'R4-08: missing setsid never executed child command');

                c.ind._actionRunner._resolveSetsid = origResolve;
                c.ind._actionRunner._resolveKill = () => null;
                c.ind._runAction({
                    id: 'test-no-kill', label: 'No kill test', busy: 'Running…',
                    argv: ['sh', '-c', `touch ${noSetsidMarker}`],
                    done: 'Done', recheckMs: 60_000,
                });
                await waitFor(() => c.ind._actionBusy === null, 'missing-kill action completes immediately', 2000);
                ok(/trusted kill utility unavailable/.test(c.ind._actionErr?.text ?? ''),
                    `R5-08: missing trusted kill reports explicit error (${c.ind._actionErr?.text})`);
                ok(!exists(noSetsidMarker), 'R5-08: missing trusted kill never executed child command');
            } finally {
                c.ind._actionRunner._resolveSetsid = origResolve;
                c.ind._actionRunner._resolveKill = origKill;
                if (exists(noSetsidMarker))
                    GLib.unlink(noSetsidMarker);
            }
        } finally {
            c.ind._actionTimeoutMs = origTimeout;
            if (exists(descPidFile))
                GLib.unlink(descPidFile);
        }
    });

    test('Security', 'oversized > 1 MiB NDJSON lines are rejected before decoding and next refresh recovers', async c => {
        await c.show('healthy');
        const huge = `${'{"pad":"'}${'a'.repeat(1_200_000)}${'"}\n'}`;
        write(`${SC}/oversized.json`, huge);
        await c.show('oversized');
        ok(c.ind._lastError !== null, 'oversized frame rejected');
        ok(/Could not read usage data/.test(c.ind._lastError?.title ?? ''), 'oversized error title recorded');
        c.expectText(/Refresh failed · saved/, 'R5-11: compact error reported on oversized frame');
        ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), 'R5-11: oversized frame footer not ellipsized');
        await c.show('two');
        ok(!c.ind._lastError, 'normal refresh recovers cleanly after oversized frame');
        c.expectText(/^38%$/m, 'recovered fresh data rendered');
    });

    // ---------------- layout, visual geometry & scrollbar clearance ----------------
    test('Layout', 'no ellipsized actionable labels, centered chips, 6-window clearance, and scrollbar clearance on 768p/2x', async c => {
        // 1) Centered chips & non-ellipsized banner/details on heavy & many
        await c.show('heavy');
        const checkUnclipped = tag => {
            walk(c.menu(), a => {
                if (a instanceof St.Label && a.mapped &&
                    (a.has_style_class_name('au-banner-text') || a.has_style_class_name('au-row-detail') ||
                     a.has_style_class_name('au-row-hint'))) {
                    ok(!a.clutter_text.get_layout().is_ellipsized(), `${tag}: ellipsized ${a.style_class}: ${a.text}`);
                }
            });
        };
        checkUnclipped('heavy');

        let checkedChips = 0;
        walk(c.menu(), a => {
            if (a.mapped && a.has_style_class_name?.('au-chip')) {
                const inner = a.get_children()[0];
                if (inner && inner.mapped) {
                    const [cx] = a.get_transformed_position();
                    const [cw] = a.get_transformed_size();
                    const [ix] = inner.get_transformed_position();
                    const [iw] = inner.get_transformed_size();
                    const leftGap = ix - cx;
                    const rightGap = (cx + cw) - (ix + iw);
                    ok(Math.abs(leftGap - rightGap) <= 4, `chip not centered (left=${leftGap.toFixed(1)}, right=${rightGap.toFixed(1)})`);
                    checkedChips++;
                }
            }
        });
        ok(checkedChips >= 2, `checked ${checkedChips} chips`);

        // 2) Six-window 3-column clearance >= 6 px and unwrapped banner/labels
        await c.show('many');
        checkUnclipped('many');
        walk(c.menu(), a => {
            if (a instanceof St.Label && a.mapped &&
                (a.has_style_class_name('au-gauge-label-sm') || a.has_style_class_name('au-gauge-model-sm')))
                ok(!a.clutter_text.get_layout().is_ellipsized(), `6-window gauge label ellipsized: ${a.text}`);
        });
        const resetLabels = [];
        walk(c.menu(), a => {
            if (a instanceof St.Label && a.mapped && a.has_style_class_name('au-gauge-reset-sm')) {
                const [lx, ly] = a.get_transformed_position();
                const [lw] = a.get_transformed_size();
                resetLabels.push({x: lx, y: ly, w: lw, text: a.text});
            }
        });
        ok(resetLabels.length === 6, `expected 6 reset labels, got ${resetLabels.length}`);
        for (let aIdx = 0; aIdx < resetLabels.length; aIdx++) {
            for (let bIdx = aIdx + 1; bIdx < resetLabels.length; bIdx++) {
                const r1 = resetLabels[aIdx], r2 = resetLabels[bIdx];
                if (Math.abs(r1.y - r2.y) < 12) {
                    const [left, right] = r1.x < r2.x ? [r1, r2] : [r2, r1];
                    const gap = right.x - (left.x + left.w);
                    ok(gap >= 6, `cramped 3-col labels "${left.text}" & "${right.text}": gap=${gap.toFixed(1)}px`);
                }
            }
        }

        // 2b) R6-10: Four-window Codex view renders complete gpt-5-codex-mini captions without ellipsis at 1x, 768p & 2x HiDPI!
        c.tab('codex'); await sleep(200);
        c.ind._fitViewport(); await sleep(100);
        let miniCount = 0;
        const [mvx] = c.ind._viewport.get_transformed_position();
        const [mvw] = c.ind._viewport.get_transformed_size();
        walk(c.menu(), a => {
            if (a instanceof St.Label && a.mapped &&
                (a.has_style_class_name('au-gauge-label-sm') || a.has_style_class_name('au-gauge-model-sm'))) {
                ok(!a.clutter_text.get_layout().is_ellipsized(), `R6-10: 4-window Codex gauge caption ellipsized: ${a.text}`);
                const [lx] = a.get_transformed_position();
                const [lw] = a.get_transformed_size();
                ok(lx >= mvx - 1 && (lx + lw) <= (mvx + mvw + 1),
                    `R6-10: Codex caption "${a.text}" overflows viewport ([${lx.toFixed(1)}, ${(lx + lw).toFixed(1)}])`);
                if (a.text === 'gpt-5-codex-mini')
                    miniCount++;
            }
        });
        eq(miniCount, 2, `R6-10: expected 2 complete "gpt-5-codex-mini" model captions, got ${miniCount}`);

        // 3) Whenever the viewport actually scrolls (including wrapped heavy Codex & expanded Rex),
        // .au-viewport-scroll MUST be set and Switch… MUST keep >= 10 * scale px right clearance.
        const checkScrollClearance = async tag => {
            c.ind._fitViewport();
            await sleep(150);
            const vadj = c.ind._viewport.vadjustment ?? c.ind._viewport.get_vscroll_bar?.()?.adjustment ?? null;
            const actuallyScrolls = Boolean(vadj && vadj.page_size > 0 && vadj.upper > vadj.page_size + 1);
            if (actuallyScrolls) {
                ok(c.ind._viewport.has_style_class_name('au-viewport-scroll'),
                    `${tag}: viewport scrolls (upper=${vadj.upper.toFixed(1)} > page=${vadj.page_size.toFixed(1)}) without .au-viewport-scroll`);
            }
            if (c.ind._viewport.has_style_class_name('au-viewport-scroll')) {
                const swBtn = c.button(/^Switch…/);
                ok(swBtn, `${tag}: Switch button visible`);
                const [vx] = c.ind._viewport.get_transformed_position();
                const [vw] = c.ind._viewport.get_transformed_size();
                const [bx] = swBtn.get_transformed_position();
                const [bw] = swBtn.get_transformed_size();
                const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor || 1;
                const clearance = (vx + vw) - (bx + bw);
                ok(clearance >= 10 * scale, `${tag}: Switch… right clearance ${clearance.toFixed(1)}px (< ${10 * scale}px scrollbar width)`);
            }
        };

        await c.show('heavy', 'codex');
        await checkScrollClearance('heavy-codex');

        await c.show('rex-running');
        c.ind._rexToggle.emit('clicked', 1);
        await sleep(250);
        await checkScrollClearance('rex-expanded');
    });

    // ---------------- keyboard, focus restoration & ARIA ----------------
    test('Keyboard', 'arrow-key tabs, Escape disarms before close, tab-switch disarms, focus restores, and ARIA roles', async c => {
        await c.show('healthy');
        // ARIA roles and accessible names
        eq(c.ind._tabs.accessible_role, Atk.Role.PAGE_TAB_LIST, 'tab list ARIA role');
        eq(c.ind._tabButtons.claude.accessible_role, Atk.Role.PAGE_TAB, 'tab ARIA role');
        ok(c.ind.accessible_name.startsWith('AI Tracker'), `panel accessible_name: ${c.ind.accessible_name}`);
        let ringWithAcc = 0;
        walk(c.menu(), a => {
            if (a.mapped && a.has_style_class_name?.('au-ring-stack') && /24% used/.test(a.accessible_name ?? ''))
                ringWithAcc++;
        });
        ok(ringWithAcc >= 1, 'rings expose descriptive accessible_name');
        ok(c.button(/Open environment in browser/)?.accessible_name === 'Open environment in browser', 'browser link accessible_name');

        // Real virtual keyboard events through Clutter's seat (GNOME Shell 50/51 ClutterBackend API)
        const seat = global.stage.get_context().get_backend().get_default_seat();
        const kb = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        const pressKey = async sym => {
            kb.notify_keyval(GLib.get_monotonic_time(), sym, Clutter.KeyState.PRESSED);
            await sleep(30);
            kb.notify_keyval(GLib.get_monotonic_time(), sym, Clutter.KeyState.RELEASED);
            await sleep(150);
        };
        c.ind._tabButtons.claude.grab_key_focus();
        await sleep(60);
        await pressKey(Clutter.KEY_Right);
        eq(c.ind._tab, 'codex', 'KEY_Right switches Claude -> Codex');
        await pressKey(Clutter.KEY_End);
        eq(c.ind._tab, 'gemini', 'KEY_End switches to Gemini');
        await pressKey(Clutter.KEY_Home);
        eq(c.ind._tab, 'claude', 'KEY_Home switches back to Claude');

        // Arm Switch… -> accessible_name updates -> switching tabs disarms it
        const sw = await c.click(/^Switch…/, 'arm Switch');
        ok(/Confirm switching Claude/.test(sw.accessible_name), `armed accessible_name: ${sw.accessible_name}`);
        c.tab('codex'); await sleep(150);
        c.tab('claude'); await sleep(150);
        eq(c.button(/^Switch…/)?.label, 'Switch…', 'switching tabs disarms armed Switch');
        c.expectNoText(/Click Confirm/, 'warning cleared after tab switch');

        // Arm Switch… -> Escape disarms WITHOUT closing the menu
        const sw2 = await c.click(/^Switch…/, 'arm Switch for Escape');
        sw2.grab_key_focus();
        await sleep(50);
        await pressKey(Clutter.KEY_Escape);
        ok(c.ind.menu.isOpen, 'menu stays open after Escape disarms');
        eq(c.button(/^Switch…/)?.label, 'Switch…', 'Escape disarmed Switch');

        // Focus restoration across stream section patch
        const swBtn = c.button(/^Switch…/);
        swBtn.grab_key_focus();
        await sleep(50);
        ok(global.stage.get_key_focus() === swBtn, 'Switch focused before patch');
        const patched = JSON.parse(readText(`${SC}/healthy.json`));
        patched.claude.account.plan = 'max';
        c.ind._accept(patched, 0.1, [], 'patch', c.ind._runSeq);
        await sleep(50);
        const rebuiltSw = c.button(/^Switch…/);
        ok(rebuiltSw && rebuiltSw !== swBtn, 'account section rebuilt on plan change');
        ok(global.stage.get_key_focus() === rebuiltSw, 'keyboard focus restored to rebuilt Switch button');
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

    test('Performance', 'authoritative ring percentage displays immediately without mid-animation mismatch', async c => {
        await c.show('healthy');
        const upd = JSON.parse(readText(`${SC}/two.json`));
        c.ind._accept(upd, 0.1, [], 'patch', c.ind._runSeq);
        // Immediately (WITHOUT calling ring.finish()), the numeric label must already match 38% and 24%.
        c.expectText(/^38%$/m, 'immediate authoritative 38%');
        c.expectText(/^24%$/m, 'immediate authoritative 24%');
        c.expectNoText(/^0%$/m, 'never flashes 0% during transition');
    });

    test('Performance', 'switching tabs takes under 16 ms after idle pre-warm', async c => {
        await c.show('history');
        await sleep(300); // allow low-priority idle pre-warm of inactive tabs
        const times = [];
        for (const k of ['codex', 'gemini', 'claude', 'gemini', 'codex', 'claude']) {
            const t0 = GLib.get_monotonic_time();
            c.tab(k);
            times.push((GLib.get_monotonic_time() - t0) / 1000);
            await sleep(250);
        }
        log('tab ms', times.map(x => x.toFixed(1)).join(' '));
        ok(Math.max(...times) < 16, `slowest switch ${Math.max(...times).toFixed(1)} ms (>= 16 ms)`);
    });

    test('Performance', 'visible-paint tab switches stay under 40 ms p95 over 100 transitions (including 6-ring view)', async c => {
        await c.show('many');
        await sleep(300); // allow idle pre-warm of 6-ring Claude + 4-ring Codex/Gemini pages
        const awaitPaint = () => new Promise(resolve => {
            let done = false;
            const finish = () => {
                if (done)
                    return;
                done = true;
                if (sigId)
                    global.stage.disconnect(sigId);
                if (tid)
                    GLib.source_remove(tid);
                resolve();
            };
            const sigId = global.stage.connect('after-paint', finish);
            const tid = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500, () => {
                finish();
                return GLib.SOURCE_REMOVE;
            });
            global.stage.queue_redraw();
        });
        const order = ['codex', 'gemini', 'claude'];
        const times = [];
        for (let step = 0; step < 100; step++) {
            const k = order[step % order.length];
            const t0 = GLib.get_monotonic_time();
            c.tab(k);
            await awaitPaint();
            const dt = (GLib.get_monotonic_time() - t0) / 1000;
            ok(c.ind._content.opacity > 0, `visible-paint step ${step} (${k}) must start at nonzero opacity`);
            eq(c.ind._content.translation_x, 0, `R3-13: step ${step} (${k}) uses opacity-only transition (0px horizontal shift)`);
            // R4-11: Checked tab pill updates synchronously on Frame 0 (0 ms CSS transition lag, matching active page).
            const activeTabBtn = c.ind._tabButtons[k];
            eq(activeTabBtn.checked, true, `R4-11: step ${step} (${k}) tab button checked immediately`);
            ok(activeTabBtn.has_style_pseudo_class('checked'), `R4-11: step ${step} (${k}) tab has :checked style immediately`);
            eq(activeTabBtn.get_theme_node().get_transition_duration(), 0,
                `R4-11: step ${step} (${k}) checked tab has 0ms background transition lag`);
            ok(activeTabBtn.get_theme_node().get_background_gradient()[0] !== St.GradientType.NONE,
                `R4-11: step ${step} (${k}) checked tab renders active provider gradient immediately`);
            for (const other of order) {
                if (other !== k)
                    eq(c.ind._tabButtons[other].checked, false, `R4-11: step ${step} (${other}) deselected immediately`);
            }
            const activeBox = c.ind._pages[k]?.box;
            const [bw, bh] = activeBox ? activeBox.get_transformed_size() : [0, 0];
            ok(bw > 0 && bh > 0, `visible-paint step ${step} (${k}) has visible geometry (${bw}x${bh})`);
            if (step < 6) {
                // R3-13: Assert strict horizontal containment inside the viewport on first painted frame for every tab.
                const [vx] = c.ind._viewport.get_transformed_position();
                const [vw] = c.ind._viewport.get_transformed_size();
                walk(activeBox, a => {
                    if (!a.mapped)
                        return;
                    const cls = a.style_class ?? '';
                    if (a instanceof St.Label && (a.has_style_class_name('au-gauge-label-sm') || a.has_style_class_name('au-gauge-model-sm')))
                        ok(!a.clutter_text.get_layout().is_ellipsized(), `R6-10: visible-paint ${k} gauge caption ellipsized: ${a.text}`);
                    if (a === activeBox || /\bau-(?:banner-text|account-name|button|chip)\b/.test(cls)) {
                        const [ax] = a.get_transformed_position();
                        const [aw] = a.get_transformed_size();
                        ok(ax >= vx - 1 && (ax + aw) <= (vx + vw + 1),
                            `R3-13: clipped ${cls || 'page'} on ${k} ([${ax.toFixed(1)}, ${(ax + aw).toFixed(1)}] outside viewport [${vx.toFixed(1)}, ${(vx + vw).toFixed(1)}])`);
                    }
                });
            }
            times.push(dt);
        }
        const sorted = [...times].sort((a, b) => a - b);
        const p50 = sorted[Math.floor(sorted.length * 0.5)];
        const p95 = sorted[Math.floor(sorted.length * 0.95)];
        const worst = sorted[sorted.length - 1];
        const scale = St.ThemeContext.get_for_stage(global.stage).scale_factor || 1;
        log(`visible-paint @${scale}x (100 switches)`, `p50=${p50.toFixed(1)}ms`, `p95=${p95.toFixed(1)}ms`, `max=${worst.toFixed(1)}ms`);
        ok(p95 < 40, `visible-paint p95 ${p95.toFixed(1)} ms >= 40 ms`);
    }, 30000);

    // ---------------- lifecycle (last: these replace the indicator) ----------------
    test('Lifecycle', 'destroying the widget mid-action stops the running fix subprocess', async c => {
        await c.show('healthy');
        c.ind._runAction({
            id: 'test-destroy-action', label: 'Long fix', busy: 'Running long fix…',
            argv: ['sh', '-c', 'sleep 30'], done: 'Done',
        });
        await waitFor(() => c.ind._actionProc !== null, 'action process running');
        const pid = c.ind._actionProc.get_identifier();
        ok(pid && exists(`/proc/${pid}`), 'action subprocess alive');
        c.ind.destroy();
        await sleep(500);
        ok(!exists(`/proc/${pid}`), 'action subprocess killed on destroy');
        ext.ind = await ext._load('?v=after-action-destroy');
        await sleep(400);
    });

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

    test('Lifecycle', 'versioned builds/<timestamp>/ hot-reload loads updated nested lib/ modules in-place', async c => {
        const copyBuild = (stamp, patchFormat) => {
            const dir = `${ext.path}/builds/${stamp}`;
            GLib.mkdir_with_parents(`${dir}/lib`, 0o755);
            Gio.File.new_for_path(`${ext.path}/ui.js`).copy(
                Gio.File.new_for_path(`${dir}/ui.js`), Gio.FileCopyFlags.OVERWRITE, null, null);
            const libDir = Gio.File.new_for_path(`${ext.path}/lib`);
            const en = libDir.enumerate_children('standard::name', Gio.FileQueryInfoFlags.NONE, null);
            let info;
            while ((info = en.next_file(null)) !== null) {
                const name = info.get_name();
                if (!name.endsWith('.js'))
                    continue;
                Gio.File.new_for_path(`${ext.path}/lib/${name}`).copy(
                    Gio.File.new_for_path(`${dir}/lib/${name}`), Gio.FileCopyFlags.OVERWRITE, null, null);
            }
            if (patchFormat) {
                const fp = `${dir}/lib/format.js`;
                const src = readText(fp).replace("return 'Pro';", "return 'Pro';").replace("pro: 'Pro'", "pro: 'Pro v2'");
                write(fp, src);
            }
            return `file://${dir}/ui.js`;
        };
        const u1 = copyBuild('20261212000001', false);
        const u2 = copyBuild('20261212000002', true);
        c.ind.destroy(); await sleep(250);
        const m1 = await import(u1);
        ext.ind = m1.createIndicator(ext);
        Main.panel.addToStatusArea(`${ext.uuid}-b1`, ext.ind);
        await sleep(350);
        await c.show('healthy');
        c.expectText(/^Pro$/m, 'build 1 loads original nested lib/format.js');
        ext.ind.destroy(); await sleep(300);
        const m2 = await import(u2);
        ext.ind = m2.createIndicator(ext);
        Main.panel.addToStatusArea(`${ext.uuid}-b2`, ext.ind);
        await sleep(350);
        await c.show('healthy');
        c.expectText(/^Pro v2$/m, 'build 2 hot-reloads updated nested lib/format.js in the same Shell session');
        eq(widgetsInPanel(), 1, 'no duplicate indicators after nested hot-reload');
        ext.ind.destroy(); await sleep(300);
        ext.ind = await ext._load('?v=after-builds');
        await sleep(350);
    });

    test('Lifecycle', 'oversized > 1 MiB snapshot, disabled cache env, symlinked cache dir, and yesterday rollover are handled safely', async c => {
        c.ind.destroy();
        await sleep(250);
        const snap = `${HOME}/.cache/agent-usage/last-snapshot.json`;
        write(snap, `{"claude":{"pad":"${'a'.repeat(1_200_000)}"}}`);
        ext.ind = await ext._load('?v=oversized-snap');
        await sleep(500);
        ok(!c.ind._data && !c.ind._fromDisk, 'oversized > 1 MiB snapshot rejected cleanly');
        GLib.unlink(snap);

        // R2-10: Empty AGENT_USAGE_CACHE_DIR disables disk snapshot loading
        const validSnap = readText(`${SC}/snapshot-heavy.json`);
        write(snap, validSnap);
        Gio.File.new_for_path(snap).set_attribute_uint32('unix::mode', 0o600, Gio.FileQueryInfoFlags.NONE, null);
        GLib.setenv('AGENT_USAGE_CACHE_DIR', '', true);
        try {
            c.ind.destroy(); await sleep(200);
            ext.ind = await ext._load('?v=cache-disabled');
            await sleep(400);
            ok(!c.ind._data && !c.ind._fromDisk, 'empty AGENT_USAGE_CACHE_DIR disables disk snapshot loading');

            // Symlinked cache directory rejected
            const linkDir = `${HOME}/.cache/agent-usage-symlink`;
            if (exists(linkDir))
                GLib.unlink(linkDir);
            Gio.File.new_for_path(linkDir).make_symbolic_link(`${HOME}/.cache/agent-usage`, null);
            GLib.setenv('AGENT_USAGE_CACHE_DIR', linkDir, true);
            c.ind.destroy(); await sleep(200);
            ext.ind = await ext._load('?v=cache-symlink');
            await sleep(400);
            ok(!c.ind._data && !c.ind._fromDisk, 'symlinked AGENT_USAGE_CACHE_DIR rejected cleanly');
            GLib.unlink(linkDir);
        } finally {
            GLib.unsetenv('AGENT_USAGE_CACHE_DIR');
        }

        // Midnight rollover on disk snapshot hides yesterday's daily totals while keeping Codex lifetime
        const oldSnap = JSON.parse(readText(`${SC}/healthy.json`));
        oldSnap.generated_at = nowS() - 2 * 86400;
        write(snap, JSON.stringify(oldSnap));
        Gio.File.new_for_path(snap).set_attribute_uint32('unix::mode', 0o600, Gio.FileQueryInfoFlags.NONE, null);
        c.ind.destroy(); await sleep(200);
        ext.ind = await ext._load('?v=midnight-snap');
        await waitFor(() => c.ind._fromDisk && c.ind._models !== null, 'yesterday snapshot loaded', 4000);
        eq(c.model('claude').tokens, null, 'yesterday disk snapshot hides Claude Tokens today');
        eq(c.model('codex').tokens.tiles[0].value, '–', 'yesterday disk snapshot hides Codex today total');
        eq(c.model('codex').tokens.tiles[2].value, '1.84B', 'yesterday disk snapshot keeps Codex lifetime');

        // R6-09: First refresh failure after loading a disk snapshot MUST show warning footer
        // instead of masking the error with "Saved HH:MM · opens update it".
        scenario('garbage', 0.1);
        c.open();
        await c.idle(); await sleep(150);
        ok(c.ind._fromDisk && c.ind._lastError !== null, 'R6-09: disk snapshot retained after first-refresh failure');
        ok(c.ind._status.has_style_class_name('au-footer-warn'), 'R6-09: warning tone applied over disk snapshot');
        c.expectText(/Refresh failed · saved /, 'R6-09: failure footer takes precedence over disk-snapshot copy');
        c.expectNoText(/opens update it/, 'R6-09: disk-snapshot copy does not mask refresh failure');
        ok(!c.ind._status.clutter_text.get_layout().is_ellipsized(), 'R6-09: disk-snapshot failure footer fits without ellipsis');
        ok(/Could not read usage data/.test(c.ind._status.accessible_name ?? ''), 'R6-09: full detail preserved in accessible_name');
        GLib.unlink(snap);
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
