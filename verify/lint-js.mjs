// GJS-aware static lint gate for AI Tracker extension, stylesheet, installer, and JS test suite.
// Uses SpiderMonkey's real ES module AST parser (Reflect.parse) — zero external npm packages required.
// Run with: gjs -m verify/lint-js.mjs

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

const SELF = Gio.File.new_for_uri(import.meta.url).get_path();
const VERIFY_DIR = GLib.path_get_dirname(SELF);
const ROOT = GLib.path_get_dirname(VERIFY_DIR);
const EXT_DIR = GLib.build_filenamev([ROOT, 'extension', 'ai-tracker@danielmapar']);
const MAX_EXT_MODULE_LINES = 550;

const errors = [];
let filesChecked = 0;

function fail(rel, msg) {
    errors.push(`${rel}: ${msg}`);
}

function readText(path) {
    const [, bytes] = GLib.file_get_contents(path);
    return new TextDecoder().decode(bytes);
}

function listJsFiles(dir, out = []) {
    const f = Gio.File.new_for_path(dir);
    let en;
    try {
        en = f.enumerate_children('standard::name,standard::type', Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null);
    } catch {
        return out;
    }
    let info;
    while ((info = en.next_file(null)) !== null) {
        const name = info.get_name();
        const full = GLib.build_filenamev([dir, name]);
        const type = info.get_file_type();
        if (type === Gio.FileType.DIRECTORY) {
            if (name === 'out' || name === 'out-e2e' || name === 'builds' || name === 'target' || name === '.git')
                continue;
            listJsFiles(full, out);
        } else if (type === Gio.FileType.REGULAR && (name.endsWith('.js') || name.endsWith('.mjs'))) {
            out.push(full);
        }
    }
    return out.sort();
}

function walkAst(node, fn, parent = null, key = null) {
    if (!node || typeof node !== 'object')
        return;
    if (Array.isArray(node)) {
        for (const item of node)
            walkAst(item, fn, parent, key);
        return;
    }
    if (typeof node.type === 'string')
        fn(node, parent, key);
    for (const [k, v] of Object.entries(node)) {
        if (k === 'loc')
            continue;
        if (v && typeof v === 'object')
            walkAst(v, fn, node, k);
    }
}

function lintJsSource(src, rel, {isExt, fullPath, importGraph}) {
    const lines = src.split('\n');
    if (isExt && lines.length > MAX_EXT_MODULE_LINES)
        fail(rel, `exceeds ${MAX_EXT_MODULE_LINES}-line module cap (${lines.length} lines)`);

    let ast;
    try {
        ast = Reflect.parse(src, {source: rel, target: 'module'});
    } catch (e) {
        fail(rel, `syntax error: ${e.message}`);
        return;
    }

    const importedNames = new Map(); // localName -> line
    const referencedIds = new Set();
    const relImports = [];

    walkAst(ast, (node, parent, key) => {
        if (node.type === 'ImportDeclaration') {
            const spec = node.moduleRequest?.source?.value ?? '';
            if (spec.startsWith('./') || spec.startsWith('../')) {
                const resolved = GLib.canonicalize_filename(spec, GLib.path_get_dirname(fullPath));
                relImports.push(resolved);
                if (!GLib.file_test(resolved, GLib.FileTest.IS_REGULAR))
                    fail(rel, `broken relative import '${spec}' (missing ${resolved})`);
            }
            for (const s of node.specifiers ?? []) {
                const local = s.name?.name ?? s.id?.name;
                if (local)
                    importedNames.set(local, s.loc?.start?.line ?? node.loc?.start?.line ?? 1);
            }
            return;
        }
        if (node.type === 'Identifier') {
            const isImportNode = parent?.type === 'ImportSpecifier' ||
                parent?.type === 'ImportDefaultSpecifier' ||
                parent?.type === 'ImportNamespaceSpecifier';
            const isNonComputedProp = parent?.type === 'MemberExpression' && key === 'property' && !parent.computed;
            const isPropKey = parent?.type === 'Property' && key === 'key' && !parent.computed && !parent.shorthand;
            if (!isImportNode && !isNonComputedProp && !isPropKey)
                referencedIds.add(node.name);
        }
        if (node.type === 'CallExpression' && node.callee?.type === 'Identifier' &&
            (node.callee.name === 'eval' || node.callee.name === 'Function')) {
            fail(rel, `line ${node.loc?.start?.line}: forbidden ${node.callee.name}() call`);
        }
        if (node.type === 'NewExpression' && node.callee?.type === 'Identifier' && node.callee.name === 'Function')
            fail(rel, `line ${node.loc?.start?.line}: forbidden new Function()`);
        if (node.type === 'WithStatement')
            fail(rel, `line ${node.loc?.start?.line}: forbidden with statement`);
        if (node.type === 'DebuggerStatement')
            fail(rel, `line ${node.loc?.start?.line}: leftover debugger statement`);
        if (node.type === 'VariableDeclaration' && node.kind === 'var')
            fail(rel, `line ${node.loc?.start?.line}: use let/const instead of var`);
    });

    for (const [name, line] of importedNames.entries()) {
        if (!referencedIds.has(name))
            fail(rel, `line ${line}: unused import '${name}'`);
    }

    if (isExt) {
        importGraph.set(fullPath, relImports);
        if (/\binnerHTML\b/.test(src))
            fail(rel, 'forbidden innerHTML reference');
        if (rel.endsWith('lib/collector.js') && /file_get_contents/.test(src))
            fail(rel, 'collector.js must use bounded async Gio reads, not GLib.file_get_contents');
        if (/\bstaleConfirm\b/.test(src))
            fail(rel, 'stale comment or identifier staleConfirm');
    }
}

function detectCycles(importGraph) {
    const state = new Map(); // 0=unvisited, 1=visiting, 2=done
    const stack = [];
    const dfs = node => {
        state.set(node, 1);
        stack.push(node);
        for (const next of importGraph.get(node) ?? []) {
            if (!importGraph.has(next))
                continue;
            const st = state.get(next) ?? 0;
            if (st === 1) {
                const cycle = [...stack.slice(stack.indexOf(next)), next]
                    .map(p => p.slice(ROOT.length + 1)).join(' -> ');
                fail('extension-dag', `circular import cycle detected: ${cycle}`);
            } else if (st === 0) {
                dfs(next);
            }
        }
        stack.pop();
        state.set(node, 2);
    };
    for (const node of importGraph.keys()) {
        if ((state.get(node) ?? 0) === 0)
            dfs(node);
    }
}

function lintCss(cssPath) {
    const rel = cssPath.slice(ROOT.length + 1);
    const src = readText(cssPath).replace(/\/\*[\s\S]*?\*\//g, '');
    // GNOME Shell St CSS only supports a single box-shadow value; comma-separated shadows emit St-WARNING.
    const re = /box-shadow\s*:\s*([^;]+);/gi;
    let m;
    while ((m = re.exec(src)) !== null) {
        const stripped = m[1].replace(/rgba?\([^)]*\)/gi, 'COLOR');
        if (stripped.includes(','))
            fail(rel, `multiple box-shadow values unsupported by GNOME St: box-shadow: ${m[1].trim()}`);
    }
    filesChecked++;
}

function lintInstaller(instPath) {
    const rel = instPath.slice(ROOT.length + 1);
    const src = readText(instPath);
    if (/sed\s+["']s\|@BIN@/.test(src))
        fail(rel, 'unsafe sed substitution for @BIN@ (must use literal Python escaping)');
    filesChecked++;
}

// Lint all owned JS/MJS modules, stylesheet, and installer.
const importGraph = new Map();
const jsFiles = [...listJsFiles(EXT_DIR), ...listJsFiles(VERIFY_DIR)];
for (const fullPath of jsFiles) {
    const rel = fullPath.slice(ROOT.length + 1);
    const isExt = fullPath.startsWith(`${EXT_DIR}/`);
    lintJsSource(readText(fullPath), rel, {isExt, fullPath, importGraph});
    filesChecked++;
}
detectCycles(importGraph);
lintCss(GLib.build_filenamev([EXT_DIR, 'stylesheet.css']));
lintInstaller(GLib.build_filenamev([ROOT, 'install.sh']));

// Optional self-test mode to prove the linter fails closed on injected violations.
if (ARGV.includes('--self-test')) {
    const before = errors.length;
    lintJsSource('import {unused} from "./constants.js"; eval("1"); var x = 1;', 'self-test.js',
        {isExt: false, fullPath: `${EXT_DIR}/ui.js`, importGraph: new Map()});
    const caught = errors.length - before;
    errors.splice(before);
    if (caught < 3) {
        printerr(`lint-js self-test FAILED: expected >= 3 violations, caught ${caught}`);
        imports.system.exit(1);
    }
    print(`lint-js self-test: caught ${caught} injected violations as expected`);
}

if (errors.length > 0) {
    for (const e of errors)
        printerr(`FAIL ${e}`);
    printerr(`lint-js: ${filesChecked} files checked, ${errors.length} violation(s)`);
    imports.system.exit(1);
}
print(`lint-js: ${filesChecked} files checked, 0 violations`);
