// Fast standalone GJS unit tests for AI Tracker's pure extension modules.
// Run with: gjs -m verify/unit/ui_unit.mjs

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

import {ActionRunner, resolveKillBin, resolveSetsidBin} from '../../extension/ai-tracker@danielmapar/lib/actionRunner.js';
import {loadSnapshot, resolveSnapshotPath} from '../../extension/ai-tracker@danielmapar/lib/collector.js';
import {
    clip, fmtDuration, fmtTokens, footerState, localMidnight, nowS, parseCollectionDay, planName, redactError,
    safeAntigravityLink, safeClaudeLink, safeLink, safeTailscaleLoginUrl, safeTailscaleUrl, sanitizeLabel,
} from '../../extension/ai-tracker@danielmapar/lib/format.js';
import {
    MAX_WINDOWS_PER_PROVIDER, accountIdentity, accountMatches, accountModel, apiKeyLimitsDetail, buildModel, displayPct,
    geminiPoolGroups, isVerifiedPostSwitchAccount, paceInfo, paceText, tokensModel, usageModel,
} from '../../extension/ai-tracker@danielmapar/lib/model.js';
import {
    AUTH_SCHEMES, SECRET_KEY_SET, SECRET_KEY_SUFFIXES, SECRET_TOKEN_PREFIXES,
    decodeUntrustedBytes, redactText,
} from '../../extension/ai-tracker@danielmapar/lib/redact.js';
import {rexConfirmFor, rexModel} from '../../extension/ai-tracker@danielmapar/lib/rexModel.js';
import {
    claudeRestartConfirmFor, claudeWorkers, codexHistory, codexWorkers, geminiWorkers,
    parseCapacity, serverHistory,
} from '../../extension/ai-tracker@danielmapar/lib/workersModel.js';

let passed = 0;
let failed = 0;

function check(cond, msg) {
    if (cond) {
        passed++;
    } else {
        failed++;
        printerr(`FAIL: ${msg}`);
    }
}

function eq(got, want, msg) {
    const ok = JSON.stringify(got) === JSON.stringify(want);
    if (ok) {
        passed++;
    } else {
        failed++;
        printerr(`FAIL: ${msg} — got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
    }
}

// ---------- 1. Strict canonical URL validation matrix (AT-SEC-2, AT-SEC-7, R2-11, R10-04) ----------
eq(safeClaudeLink('https://claude.ai/code?environment=env_OK'), 'https://claude.ai/code?environment=env_OK', 'valid Claude link');
eq(safeClaudeLink('https://claude.ai:443/code?environment=env_123'), 'https://claude.ai/code?environment=env_123', 'Claude :443 canonicalizes');
eq(safeClaudeLink('https://CLAUDE.AI/code/session/1'), 'https://claude.ai/code/session/1', 'Claude uppercase host canonicalizes');
eq(
    safeClaudeLink('https://claude.ai/code/env_1%26x%3D2%23frag?environment=env_OK'),
    'https://claude.ai/code/env_1%26x%3D2%23frag?environment=env_OK',
    'Claude link preserves %26, %3D, %23 in path verbatim with benign environment query',
);

for (const bad of [
    'https://attacker.com@claude.ai/code',
    'https://claude.ai@attacker.com/code',
    'https://claude.ai:8443/code',
    'https://claude.ai:80/code',
    'http://claude.ai/code',
    'https://claude.ai.evil.com/code',
    'https://claude.ai/other-path',
    'https://claude.ai/code/../admin',
    'https://claude.ai/code/%2e%2e/admin',
    'https://claude.ai/code/%2E%2E/admin',
    'https://claude.ai/code?environment=bad_%ZZ',
    'https://claude.ai/code?environment=env_OK&token=CANARY_QUERY',
    'https://claude.ai/code?token=CANARY_QUERY',
    'https://claude.ai/code?environment=',
    'https://claude.ai/code?environment=env_1%26x%3D2%23frag',
    'https://claude.ai/code\\evil',
    'https://claude.ai/code%2f..%2fadmin',
    'https://claude.ai/code%5cevil',
    'https://claude.ai/code%40evil',
    'https://claude.ai/code#fragment',
    'https://claude.ai/code\r\nX-Inject: 1',
    'https://claude.ai/code\x00',
    'https://claude.ai/code evil',
    'https://antigravity.google.com',
]) {
    eq(safeClaudeLink(bad), null, `safeClaudeLink rejects ${JSON.stringify(bad)}`);
}

eq(safeAntigravityLink('https://antigravity.google.com'), 'https://antigravity.google.com', 'valid Antigravity root');
eq(safeAntigravityLink('https://antigravity.google.com/'), 'https://antigravity.google.com', 'Antigravity root slash canonicalizes');
eq(safeAntigravityLink('https://antigravity.google.com:443/remote/env_OK'), 'https://antigravity.google.com/remote/env_OK', 'Antigravity :443 canonicalizes');
eq(
    safeAntigravityLink('https://antigravity.google.com/remote/a%26b%3D1%23c'),
    'https://antigravity.google.com/remote/a%26b%3D1%23c',
    'Antigravity link preserves %26, %3D, %23 in path verbatim',
);

for (const bad of [
    'https://evil@antigravity.google.com',
    'https://antigravity.google.com:8443/remote',
    'https://antigravity.google.com.evil.com/remote',
    'https://claude.ai/code',
    'https://antigravity.google.com/a\\b',
    'https://antigravity.google.com/a#frag',
    'https://antigravity.google.com/a/../b',
    'https://antigravity.google.com/%2e%2e/secret',
    'https://antigravity.google.com/remote/env_OK?token=CANARY_QUERY',
    'https://antigravity.google.com/remote/a%26b?k=1%262%3D3%234',
    'https://antigravity.google.com/remote?x=%ZZ',
    'https://antigravity.google.com/a\n',
]) {
    eq(safeAntigravityLink(bad), null, `safeAntigravityLink rejects ${JSON.stringify(bad)}`);
}

eq(safeLink('https://claude.ai/code?environment=x', 'claude.ai'), 'https://claude.ai/code?environment=x', 'safeLink dispatches Claude');
eq(safeLink('https://claude.ai/code?environment=x', 'antigravity.google.com'), null, 'safeLink blocks cross-host');

eq(safeTailscaleUrl('https://rex-fedora.tail624f02.ts.net/'), 'https://rex-fedora.tail624f02.ts.net', 'Tailscale HTTPS canonicalizes');
eq(safeTailscaleUrl('https://rex-fedora.tail624f02.ts.net:443'), 'https://rex-fedora.tail624f02.ts.net', 'Tailscale HTTPS :443 canonicalizes');
for (const bad of [
    'http://rex.tail.ts.net',
    'https://user@rex.tail.ts.net',
    'https://rex.tail.ts.net:8443',
    'https://rex.tail.ts.net/path',
    'https://rex.tail.ts.net.evil.com',
    'https://rex.tail.ts.net\\x',
]) {
    eq(safeTailscaleUrl(bad), null, `safeTailscaleUrl rejects ${JSON.stringify(bad)}`);
}

eq(safeTailscaleLoginUrl('https://login.tailscale.com/a/fake123'), 'https://login.tailscale.com/a/fake123', 'valid Tailscale login URL');
eq(safeTailscaleLoginUrl('https://login.tailscale.com:443/a/fake123'), 'https://login.tailscale.com/a/fake123', 'Tailscale login :443 canonicalizes');
for (const bad of [
    'https://login.tailscale.com/',
    'https://login.tailscale.com:8443/a/123',
    'https://evil@login.tailscale.com/a/123',
    'https://login.tailscale.com/a/123\\evil',
    'https://login.tailscale.com/a/123?next=https://evil.com',
    'https://login.tailscale.com/a/123#frag',
    'https://login.tailscale.com/a/123%2f..%2fadmin',
    'https://login.tailscale.com/evil/123',
    'https://login.tailscale.com.evil.com/a/123',
]) {
    eq(safeTailscaleLoginUrl(bad), null, `safeTailscaleLoginUrl rejects ${JSON.stringify(bad)}`);
}

// ---------- 2. Sanitization & error redaction (AT-SEC-5) ----------
eq(sanitizeLabel('Hello\u202eWorld\x07\nLine2'), 'Hello World Line2', 'sanitizeLabel strips BiDi and control chars');
eq(clip('abcdef', 5), 'abcd…', 'clip truncates cleanly');

const canaryErr = 'first line\nAuth failed: Bearer secret_tok_999 for user@secret.example using sk-abcdef1234567890 ya29.abc.def https://host/p?sig=canary123\u202e';
const redacted = redactError(canaryErr);
check(!redacted.includes('secret_tok_999'), 'redactError scrubs Bearer token');
check(!redacted.includes('sk-abcdef1234567890'), 'redactError scrubs sk- token');
check(!redacted.includes('ya29.abc.def'), 'redactError scrubs ya29 token');
check(!redacted.includes('user@secret.example'), 'redactError scrubs email');
check(!redacted.includes('canary123'), 'redactError scrubs signed URL query');
check(!redacted.includes('\u202e'), 'redactError strips BiDi override');
eq(redactError('Failed to restart unit: simulated failure'), 'Failed to restart unit: simulated failure', 'redactError preserves actionable message');

// R2-04 & R3-02: Quoted JSON, complete Cookie/Authorization headers, passwd=, and standalone JWTs.
{
    const jsonErr = redactError('{"error":"denied","password":"CANARY_JSON_PW","passwd":"CANARY_PASSWD","access_token":"CANARY_JSON_AT","cookie":"CANARY_JSON_CK"}');
    check(!jsonErr.includes('CANARY_JSON_PW'), 'redactError scrubs quoted JSON password');
    check(!jsonErr.includes('CANARY_PASSWD'), 'redactError scrubs quoted JSON passwd');
    check(!jsonErr.includes('CANARY_JSON_AT'), 'redactError scrubs quoted JSON access_token');
    check(!jsonErr.includes('CANARY_JSON_CK'), 'redactError scrubs quoted JSON cookie');

    const cookieErr = redactError('Cookie: sid=CANARY_COOKIE_1; session=CANARY_COOKIE_2');
    check(!cookieErr.includes('CANARY_COOKIE_1') && !cookieErr.includes('CANARY_COOKIE_2'),
        `redactError scrubs complete multi-segment Cookie header: ${cookieErr}`);

    const setCookieErr = redactError('Set-Cookie: a=CANARY_SC1; HttpOnly; b=CANARY_SC2');
    check(!setCookieErr.includes('CANARY_SC1') && !setCookieErr.includes('CANARY_SC2'),
        'redactError scrubs complete Set-Cookie header');

    const authErr = redactError('Authorization: Bearer CANARY_BEARER_TOKEN extra=CANARY_AUTH_2');
    check(!authErr.includes('CANARY_BEARER_TOKEN') && !authErr.includes('CANARY_AUTH_2'),
        'redactError scrubs complete Authorization header');

    const jwt = 'eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJDQU5BUllfSldUIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c';
    const jwtErr = redactError(`upstream rejected ${jwt} in body`);
    check(!jwtErr.includes('eyJhbGci') && !jwtErr.includes('CANARY_JWT') && !jwtErr.includes('SflKxw'),
        `redactError scrubs standalone JWT: ${jwtErr}`);

    const kvErr = redactError('auth failed: password=CANARY_KV_PW passwd=CANARY_KV_P2 api_key="CANARY_KV_KEY"');
    check(!kvErr.includes('CANARY_KV_PW'), 'redactError scrubs password=...');
    check(!kvErr.includes('CANARY_KV_P2'), 'redactError scrubs passwd=...');
    check(!kvErr.includes('CANARY_KV_KEY'), 'redactError scrubs quoted api_key');

    // R4-01 / Neon R4-02: session=, sid=, pwd=, quoted JSON sid/session, multiline JSON password, Proxy-Authorization.
    const sessKv = redactError('session=TEST_SESSION sid=TEST_SID passwd=TEST_PASSWD pwd=TEST_PWD');
    for (const c of ['TEST_SESSION', 'TEST_SID', 'TEST_PASSWD', 'TEST_PWD'])
        check(!sessKv.includes(c), `R4-01: redactError scrubs unquoted ${c}: ${sessKv}`);

    const sessJson = redactError('{"sid":"TEST_JSON_SID","session":"TEST_JSON_SESSION","pwd":"TEST_JSON_PWD"}');
    for (const c of ['TEST_JSON_SID', 'TEST_JSON_SESSION', 'TEST_JSON_PWD'])
        check(!sessJson.includes(c), `R4-01: redactError scrubs JSON ${c}: ${sessJson}`);

    const multiJson = redactError('{\n  "password":\n    "CANARY_MULTI"\n}');
    check(!multiJson.includes('CANARY_MULTI'), `R4-01: redactError scrubs multiline JSON password: ${multiJson}`);

    const multiJson2 = redactError('fatal error:\n"password":\n  "CANARY_MULTI_2"');
    check(!multiJson2.includes('CANARY_MULTI_2'), `R4-01: redactError scrubs multiline JSON on last line: ${multiJson2}`);

    const proxyAuth = redactError('Proxy-Authorization: Token CANARY_PROXY extra=CANARY_PROXY_2');
    check(!proxyAuth.includes('CANARY_PROXY') && !proxyAuth.includes('CANARY_PROXY_2'),
        `R4-01: redactError scrubs complete Proxy-Authorization header: ${proxyAuth}`);

    // R5-01: Aligned Rust/JS secret vocabulary, scalar JSON numbers, unterminated quotes & truncated captures.
    const proxyField = redactError('proxy_authorization=CANARY_FIELD auth=CANARY_AUTH sig=CANARY_SIG signature=CANARY_SIGN');
    for (const c of ['CANARY_FIELD', 'CANARY_AUTH', 'CANARY_SIG', 'CANARY_SIGN'])
        check(!proxyField.includes(c), `R5-01: redactError scrubs ${c}: ${proxyField}`);

    const proxyJson = redactError('{"proxy_authorization":"CANARY_JSON","sid":1234567,"x_api_key":"CANARY_XAPI"}');
    for (const c of ['CANARY_JSON', '1234567', 'CANARY_XAPI'])
        check(!proxyJson.includes(c), `R5-01: redactError scrubs JSON ${c}: ${proxyJson}`);

    const untermJson = redactError('{"password":"CANARY_UNTERM_PREFIX');
    check(!untermJson.includes('CANARY_UNTERM_PREFIX'), `R5-01: redactError scrubs unterminated JSON quote: ${untermJson}`);

    const truncJson = redactError(`${'x'.repeat(16360)}"password":"CANARY_16K_BOUNDARY`, 160, {truncated: true});
    check(!truncJson.includes('CANARY_16K_BOUNDARY') && truncJson === 'Command failed (output truncated).',
        `R5-01: truncated 16 KiB sensitive capture fails closed: ${truncJson}`);

    // R6-01, R6-03 & Neon R6-N1: Escaped unterminated strings, canonical key/passphrase/spaced KV,
    // unconditional truncated JWT redaction, and bounded-time O(N) ReDoS regression.
    const escUnterm = redactError('{"password":"ignored\\"CANARY_TAIL');
    check(!escUnterm.includes('CANARY_TAIL'), `R6-01: escaped unterminated quote never leaks suffix: ${escUnterm}`);

    const keyPass = redactError('{"key":"CANARY_KEY","passphrase":"CANARY_PASS"}');
    check(!keyPass.includes('CANARY_KEY') && !keyPass.includes('CANARY_PASS'),
        `R6-01: canonical key & passphrase JSON redacted: ${keyPass}`);

    const spacedKv = redactError('failed: password = CANARY_SPACED key : CANARY_KEY_SPACED');
    check(!spacedKv.includes('CANARY_SPACED') && !spacedKv.includes('CANARY_KEY_SPACED'),
        `R6-01: spaced KV assignments redacted: ${spacedKv}`);

    const truncJwtUncond = redactError('upstream eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJDQU5BUllfVFJVTkM', 160, {truncated: false});
    check(!truncJwtUncond.includes('CANARY_TRUNC') && !truncJwtUncond.includes('eyJhbGci'),
        `R6-N1: upstream-truncated 2-segment JWT redacted unconditionally: ${truncJwtUncond}`);

    // Bounded-time ReDoS check: 16 KiB pathological escaped-quote input must complete in < 15 ms with 0 leak.
    const redosInput = `{"password":"${'a\\"'.repeat(5450)}CANARY_REDOS`;
    const t0 = GLib.get_monotonic_time();
    const redosOut = redactError(redosInput, 160, {truncated: false});
    const redosMs = (GLib.get_monotonic_time() - t0) / 1000;
    check(!redosOut.includes('CANARY_REDOS'), `R6-03: ReDoS input redacted cleanly: ${redosOut}`);
    check(redosMs < 15, `R6-03: linear O(N) redaction on 16 KiB pathological input (${redosMs.toFixed(2)} ms < 15 ms)`);
    print(`ui-unit: R6-03 16 KiB escaped-quote redaction = ${redosMs.toFixed(2)} ms`);

    // R7-01: Auth scheme + credential together, structured arrays/objects, YAML indented secrets,
    // suffix keys (GITHUB_TOKEN=), and non-eyJ payload 2-segment truncated JWTs.
    const authScheme = redactError('authorization=Bearer CANARY_OPAQUE proxy_authorization = Basic CANARY_BASIC');
    check(!authScheme.includes('CANARY_OPAQUE') && !authScheme.includes('CANARY_BASIC'),
        `R7-01: auth scheme + credential redacted together: ${authScheme}`);

    const credArr = redactError('{"credentials":["CANARY_ARRAY"],"secret":{"nested":["CANARY_OBJ"]}}');
    check(!credArr.includes('CANARY_ARRAY') && !credArr.includes('CANARY_OBJ'),
        `R7-01: structured array/object secret values redacted: ${credArr}`);

    const yamlSec = redactError('password:\n  CANARY_YAML\n  CANARY_YAML_2');
    check(!yamlSec.includes('CANARY_YAML') && !yamlSec.includes('CANARY_YAML_2'),
        `R7-01: multi-line YAML indented secret redacted: ${yamlSec}`);

    const ghTok = redactError('env leak: GITHUB_TOKEN=CANARY_GH');
    check(!ghTok.includes('CANARY_GH'), `R7-01: suffix key GITHUB_TOKEN redacted: ${ghTok}`);

    // Base64URL payload starting with space (` "sub":"CANARY_WS"`) starts with `ICJ`, not `eyJ`.
    const truncJwtNonEyj = redactError('upstream eyJhbGciOiJIUzI1NiJ9.ICJzdWIiOiJDQU5BUllfV1Mi');
    check(!truncJwtNonEyj.includes('eyJhbGci') && !truncJwtNonEyj.includes('ICJzdWI'),
        `R7-01: 2-segment truncated JWT with non-eyJ payload redacted: ${truncJwtNonEyj}`);

    // R8-01, R9-01/R9-08 & R10-01..R10-03: Verify 100% 4-set vocabulary parity & all 56 non-vacuous canaries
    // against shared verify/redaction-corpus.json through BOTH redactText() (full multiline) AND redactError()!
    const selfPath = Gio.File.new_for_uri(import.meta.url).get_path();
    const corpusPath = GLib.canonicalize_filename('../redaction-corpus.json', GLib.path_get_dirname(selfPath));
    const [, corpusBytes] = GLib.file_get_contents(corpusPath);
    const corpus = JSON.parse(new TextDecoder().decode(corpusBytes));
    const setEq = (a, b) => a.size === b.size && [...a].every(v => b.has(v));
    check(setEq(SECRET_KEY_SET, new Set(corpus.explicit_keys)),
        `R10-01: SECRET_KEY_SET (${SECRET_KEY_SET.size}) matches corpus explicit_keys (${corpus.explicit_keys.length}) 1:1`);
    check(setEq(new Set(SECRET_KEY_SUFFIXES), new Set(corpus.suffixes)),
        `R10-01: SECRET_KEY_SUFFIXES (${SECRET_KEY_SUFFIXES.length}) matches corpus suffixes (${corpus.suffixes.length}) 1:1`);
    check(setEq(new Set(SECRET_TOKEN_PREFIXES), new Set(corpus.token_prefixes)),
        `R10-01: SECRET_TOKEN_PREFIXES (${SECRET_TOKEN_PREFIXES.length}) matches corpus token_prefixes (${corpus.token_prefixes.length}) 1:1`);
    check(setEq(AUTH_SCHEMES, new Set(corpus.auth_schemes)),
        `R10-01: AUTH_SCHEMES (${AUTH_SCHEMES.size}) matches corpus auth_schemes (${corpus.auth_schemes.length}) 1:1`);
    eq(corpus.canaries.length, 164, 'R19-01..R19-05: shared redaction corpus contains all 164 non-vacuous canaries');
    for (const c of corpus.canaries) {
        const fullOut = redactText(c.input);
        const errOut = redactError(c.input, 240, {truncated: false});
        for (const f of c.forbidden) {
            check(!fullOut.includes(f), `R10-01 corpus redactText [${c.name}]: forbidden ${JSON.stringify(f)} leaked in ${JSON.stringify(fullOut)}`);
            check(!errOut.includes(f), `R10-01 corpus redactError [${c.name}]: forbidden ${JSON.stringify(f)} leaked in ${JSON.stringify(errOut)}`);
        }
        for (const m of c.must_contain ?? []) {
            check(fullOut.includes(m), `R10-01 corpus redactText [${c.name}]: missing must_contain ${JSON.stringify(m)} in ${JSON.stringify(fullOut)}`);
            check(errOut.includes(m), `R10-01 corpus redactError [${c.name}]: missing must_contain ${JSON.stringify(m)} in ${JSON.stringify(errOut)}`);
        }
    }
    const yamlBlankFull = redactText('password: |\n  CANARY_PIPE_1\n\n  CANARY_PIPE_2\nstatus: ok');
    check(!yamlBlankFull.includes('CANARY_PIPE_1') && !yamlBlankFull.includes('CANARY_PIPE_2') && yamlBlankFull.includes('status: ok'),
        `R9-01: redactText scrubs YAML block scalar with internal blank line: ${JSON.stringify(yamlBlankFull)}`);
    eq(redactError('password: |\n  CANARY_PIPE_1\n\n  CANARY_PIPE_2\nstatus: ok'), 'status: ok',
        'R8-01: YAML block scalar with internal blank line scrubs secret lines and preserves status: ok');

    // R12-02 / Neon R12-04: Raw 8-bit C1 byte boundary decoding (`0x9B`, `0x90`, `0x07`) preserves valid UTF-8!
    {
        const enc = new TextEncoder();
        const rawBytes = new Uint8Array([
            ...enc.encode('b01 '),
            0x9B, ...enc.encode('31msk-ant-api99123456'), 0x9B, ...enc.encode('0m '),
            ...enc.encode('✔ · '),
            ...enc.encode('pass'), 0x90, ...enc.encode('dcs'), 0x07, ...enc.encode('word=CANARY_RAW_DCS'),
        ]);
        const decoded = decodeUntrustedBytes(rawBytes);
        check(decoded.includes('✔ · '), `R12-02: decodeUntrustedBytes preserves valid multibyte UTF-8: ${JSON.stringify(decoded)}`);
        check(decoded.includes('\u009b31m'), 'R12-02: decodeUntrustedBytes maps raw 0x9B to U+009B instead of U+FFFD');
        const fullOut = redactText(decoded);
        const errOut = redactError(decoded, 240);
        check(fullOut.includes('b01') && fullOut.includes('✔ · '), `R12-02: redactText keeps marker + UTF-8: ${fullOut}`);
        check(!fullOut.includes('sk-ant-api99123456') && !errOut.includes('sk-ant-api99123456'),
            `R12-02: raw 0x9B CSI sk- token redacted: ${errOut}`);
        check(!fullOut.includes('CANARY_RAW_DCS') && !errOut.includes('CANARY_RAW_DCS'),
            `R12-02: raw 0x90..0x07 split key redacted: ${errOut}`);

        const csiBidi = redactText('b02 \u009b31\u202esk-ant-api99123456');
        check(csiBidi.includes('b02') && !csiBidi.includes('sk-ant-api99123456'),
            `R12-02: malformed CSI before BiDi mark strips cleanly: ${csiBidi}`);
        const yamlTs = redactText('b03 password: alpha, 12:34 CANARY_TS_TAIL');
        check(yamlTs.includes('b03') && !yamlTs.includes('CANARY_TS_TAIL'),
            `R12-03: YAML plain scalar with numeric 12:34 does not split early: ${yamlTs}`);
        const escOauth = redactText('b04 {"err":"authorization=OAuth oauth_token=\\"CANARY_ESC_OAUTH\\""}');
        check(escOauth.includes('b04') && !escOauth.includes('CANARY_ESC_OAUTH'),
            `R12-01: JSON-embedded escaped parameterized OAuth redacted: ${escOauth}`);

        // Neon R13-01: Raw invalid UTF-8 bytes 0xFF and truncated 0xE2 + 0x9B CSI before sk- tokens.
        const rawFf = new Uint8Array([...enc.encode('r2 '), 0xFF, ...enc.encode('sk-ant-api99123456')]);
        const outFf = redactText(decodeUntrustedBytes(rawFf));
        check(outFf.includes('r2') && !outFf.includes('sk-ant-api99123456'),
            `Neon R13-01: raw 0xFF before sk- token redacted: ${JSON.stringify(outFf)}`);
        const rawE29b = new Uint8Array([...enc.encode('r3 '), 0xE2, 0x9B, ...enc.encode('31msk-ant-api99123456')]);
        const outE29b = redactText(decodeUntrustedBytes(rawE29b));
        check(outE29b.includes('r3') && !outE29b.includes('sk-ant-api99123456'),
            `Neon R13-01: raw 0xE2 0x9B 31m before sk- token redacted: ${JSON.stringify(outE29b)}`);

        // Astra R13-01 & R13-02: Bearer preserves unrelated kv; YAML attached quotes & semicolon assignment separation.
        const bearerKeep = redactText('r4 authorization=Bearer host=prod-box');
        check(bearerKeep.includes('r4') && bearerKeep.includes('host=prod-box'),
            `R13-01: Bearer followed by unrelated host=prod-box preserves host=prod-box: ${bearerKeep}`);
        const yamlAttach = redactText('r5 password: foo "CANARY_1"bar CANARY_2');
        check(yamlAttach.includes('r5') && !yamlAttach.includes('CANARY_1') && !yamlAttach.includes('CANARY_2'),
            `R13-02: YAML attached quoted word + trailing token redacted: ${yamlAttach}`);
        const yamlSemiKeep = redactText('r6 password: first; host=prod-box');
        check(yamlSemiKeep.includes('r6') && !yamlSemiKeep.includes('first') && yamlSemiKeep.includes('host=prod-box'),
            `R13-02: YAML semicolon followed by assignment preserves host=prod-box: ${yamlSemiKeep}`);

        // R14-01 & R14-02: JSON-embedded custom auth preserves sibling JSON fields; flow-context [password: X] keeps closing ].
        const jsonAuthSib = redactText('r7 {"msg":"auth=CustomScheme id=\\"CANARY_SIB\\"","ok":"yes"}');
        check(jsonAuthSib.includes('r7') && !jsonAuthSib.includes('CANARY_SIB') && jsonAuthSib.includes('"ok":"yes"'),
            `R14-01: JSON-embedded escaped auth preserves sibling field: ${jsonAuthSib}`);
        const flowBracket = redactText('r8 [password: CANARY_FLOW]');
        check(flowBracket.includes('r8') && !flowBracket.includes('CANARY_FLOW') && flowBracket.endsWith(']'),
            `R14-02: enclosing flow [password: X] stops before closing ]: ${flowBracket}`);

        // R15-02, Neon R15-03 & R15-04: Spaced nested flow bracket & unprefixed shallower-indent comment continuations.
        const flowNestedSp = redactText('r9 [password: first[foo] CANARY_ARR_SP]');
        check(flowNestedSp.includes('r9') && !flowNestedSp.includes('CANARY_ARR_SP') && flowNestedSp.endsWith(']'),
            `R15-02: [password: first[foo] CANARY_ARR_SP] redacts nested bracket tail and keeps ]: ${flowNestedSp}`);
        const shallowInd = redactText('  secret: first,\n# password: second,\n CANARY_UNPREF_1');
        check(!shallowInd.includes('CANARY_UNPREF_1'),
            `Neon R15-03: deeper rejected key never poisons shallower key continuation: ${JSON.stringify(shallowInd)}`);
        const shallowSeq = redactText('  #pwd: x,\n#pwd: x,\n- CANARY_UNPREF_SEQ');
        check(!shallowSeq.includes('CANARY_UNPREF_SEQ'),
            `Neon R15-03: deeper rejected key never poisons shallower seq continuation: ${JSON.stringify(shallowSeq)}`);

        // R16-03 & R16-01: Leading `-`/`_` stripped secret keys & nested secret auth params.
        const prefixedKeys = redactText('r10 _token=CAN_T --jwt=CAN_J --api-key=CAN_K _password=CAN_P');
        for (const f of ['CAN_T', 'CAN_J', 'CAN_K', 'CAN_P'])
            check(!prefixedKeys.includes(f), `R16-03: leading-dash/underscore key redacted (${f}): ${prefixedKeys}`);
        const nestedAuth = redactText('r11 authorization=ApiKey key=password="CAN_N1" authorization=ApiKey key= password="CAN_N2"');
        check(nestedAuth.includes('r11') && !nestedAuth.includes('CAN_N1') && !nestedAuth.includes('CAN_N2'),
            `R16-01: nested secret-key ApiKey params redacted cleanly: ${nestedAuth}`);

        // R17-03: Space-separated CLI flags: auth scheme + flag preservation when next arg is another flag.
        const cliAuth = redactText('r12 --authorization Bearer CAN_CLI_B --verbose --token --keep-flag -v');
        check(cliAuth.includes('r12') && !cliAuth.includes('CAN_CLI_B') &&
            cliAuth.includes('--verbose') && cliAuth.includes('--keep-flag') && cliAuth.includes('-v'),
            `R17-03: space-separated CLI --authorization Bearer redacted & adjacent flags preserved: ${cliAuth}`);
    }

    // Warm up JIT once before linear scaling benchmarks so cold-start compilation does not skew timings.
    redactError('a.'.repeat(512), 160, {truncated: false});
    redactError('http://'.repeat(256), 160, {truncated: false});
    redactError('https://'.repeat(256), 160, {truncated: false});
    redactError(`${'pwd: | # '.repeat(128)}\n`, 160, {truncated: false});
    redactError(`${'"pwd": | # '.repeat(128)}`, 160, {truncated: false});
    redactError('pwd=x '.repeat(256), 160, {truncated: false});
    redactError('#pwd:\n'.repeat(256), 160, {truncated: false});
    redactError('# pwd: |\n'.repeat(256), 160, {truncated: false});
    redactError('# pwd: a\n'.repeat(256), 160, {truncated: false});

    // R7-02, R8-02 & R9-03: True O(N) linear scaling on 16 KiB dotted string, repeated quotes, repeated '@',
    // repeated http:// / https:// URLs, repeated YAML block comment headers, and repeated KV pairs!
    const dotted16k = 'a.'.repeat(8192);
    const td0 = GLib.get_monotonic_time();
    const dottedOut = redactError(dotted16k, 160, {truncated: false});
    const dottedMs = (GLib.get_monotonic_time() - td0) / 1000;
    check(dottedOut.length <= 160, 'R7-02: 16 KiB dotted string clipped cleanly');
    check(dottedMs < 5, `R7-02: 16 KiB dotted string without '@' runs in O(N) (${dottedMs.toFixed(2)} ms < 5 ms)`);
    print(`ui-unit: R7-02 16 KiB dotted-string redaction = ${dottedMs.toFixed(2)} ms`);

    const quotes16k = '"foo" '.repeat(2730);
    const tq0 = GLib.get_monotonic_time();
    redactError(quotes16k, 160, {truncated: false});
    const quotesMs = (GLib.get_monotonic_time() - tq0) / 1000;
    check(quotesMs < 5, `R7-02: 16 KiB repeated quoted tokens runs in O(N) (${quotesMs.toFixed(2)} ms < 5 ms)`);

    const at16k = 'a@'.repeat(8192);
    const ta0 = GLib.get_monotonic_time();
    redactError(at16k, 160, {truncated: false});
    const atMs = (GLib.get_monotonic_time() - ta0) / 1000;
    check(atMs < 10, `R7-02: 16 KiB repeated '@' runs in O(N) (${atMs.toFixed(2)} ms < 10 ms)`);

    const medianMs = fn => {
        const samples = [];
        for (let r = 0; r < 5; r++) {
            const tStart = GLib.get_monotonic_time();
            fn();
            samples.push((GLib.get_monotonic_time() - tStart) / 1000);
        }
        samples.sort((a, b) => a - b);
        return samples[2];
    };

    for (const scheme of ['http://', 'https://']) {
        const timings = [];
        for (const targetBytes of [2048, 4096, 8192, 16384]) {
            const input = scheme.repeat(Math.ceil(targetBytes / scheme.length));
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms16k = timings[timings.length - 1];
        check(ms16k < 10, `R8-02: 16 KiB repeated '${scheme}' runs in O(N) (${ms16k.toFixed(2)} ms < 10 ms; 2K..16K=${timings.map(t => t.toFixed(2)).join('/')})`);
        print(`ui-unit: R8-02 2K/4K/8K/16K '${scheme}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')}`);
    }

    // R9-03 & R10-05/Neon R10-01: Linear 2K/4K/8K/16K warm-median scaling across LF, CRLF, and no-newline EOF!
    for (const [tag, makeInput] of [
        ['pwd: | #  (LF)', n => `${'pwd: | # '.repeat(Math.ceil(n / 9))}\n`],
        ['pwd: | #  (CRLF)', n => `${'pwd: | # '.repeat(Math.ceil(n / 9))}\r\n`],
        ['pwd: | #  (EOF)', n => 'pwd: | # '.repeat(Math.ceil(n / 9))],
        ['"pwd": | #  (LF)', n => `${'"pwd": | # '.repeat(Math.ceil(n / 11))}\n`],
        ['"pwd": | #  (CRLF)', n => `${'"pwd": | # '.repeat(Math.ceil(n / 11))}\r\n`],
        ['"pwd": | #  (EOF)', n => '"pwd": | # '.repeat(Math.ceil(n / 11))],
        ['pwd=x ', n => 'pwd=x '.repeat(Math.ceil(n / 6))],
    ]) {
        const timings = [];
        for (const targetBytes of [2048, 4096, 8192, 16384]) {
            const input = makeInput(targetBytes);
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms16k = timings[timings.length - 1];
        check(ms16k < 5, `R10-05: 16 KiB repeated '${tag}' warm median runs in O(N) (${ms16k.toFixed(2)} ms < 5 ms; 2K..16K=${timings.map(t => t.toFixed(2)).join('/')})`);
        print(`ui-unit: R10-05 2K/4K/8K/16K '${tag}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')}`);
    }

    // R12-07 / Neon R12-01: Multiline `#`-comment YAML scaling benchmarks (must stay strict O(N), < 8 ms at 16 KiB!).
    for (const [tag, makeInput] of [
        ['#pwd:\\n (LF)', n => '#pwd:\n'.repeat(Math.ceil(n / 6))],
        ['#pwd:\\r\\n (CRLF)', n => '#pwd:\r\n'.repeat(Math.ceil(n / 7))],
        ['#pwd: (EOF)', n => `${'#pwd:\n'.repeat(Math.ceil(n / 6))}#pwd:`],
        ['# pwd: |\\n', n => '# pwd: |\n'.repeat(Math.ceil(n / 9))],
        ['# pwd:\\n', n => '# pwd:\n'.repeat(Math.ceil(n / 7))],
        ['# pwd: a\\n', n => '# pwd: a\n'.repeat(Math.ceil(n / 9))],
        ['# pwd: a + comment suffix', n => `${'# pwd: a\n'.repeat(Math.ceil(n / 18))}${'# trailing\n'.repeat(Math.ceil(n / 22))}`],
    ]) {
        const timings = [];
        for (const targetBytes of [2048, 4096, 8192, 16384]) {
            const input = makeInput(targetBytes);
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms16k = timings[timings.length - 1];
        check(ms16k < 8, `R12-07: 16 KiB '${tag}' warm median runs in O(N) (${ms16k.toFixed(2)} ms < 8 ms; 2K..16K=${timings.map(t => t.toFixed(2)).join('/')})`);
        print(`ui-unit: R12-07 2K/4K/8K/16K '${tag}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')}`);
    }

    // R13-03: Proportional non-comment suffix doubling benchmarks (half `#pwd:\n` + half single uninterrupted
    // non-indented line) — must stay strictly O(N) with 16 KiB < 4 ms and doubling ratio < 2.8x!
    for (const [tag, makeInput] of [
        ['#pwd:\\n + non-comment suffix', n => `${'#pwd:\n'.repeat(Math.ceil(n / 12))}${'x'.repeat(Math.floor(n / 2))}`],
        ['# pwd: |\\n + non-comment suffix', n => `${'# pwd: |\n'.repeat(Math.ceil(n / 18))}${'x'.repeat(Math.floor(n / 2))}`],
    ]) {
        const warmIn = makeInput(4096);
        redactError(warmIn, 160, {truncated: false});
        const timings = [];
        for (const targetBytes of [2048, 4096, 8192, 16384]) {
            const input = makeInput(targetBytes);
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms8k = timings[2];
        const ms16k = timings[3];
        const ratio = ms8k > 0.05 ? ms16k / ms8k : 1;
        check(ms16k < 4, `R13-03: 16 KiB '${tag}' runs in O(N) (${ms16k.toFixed(2)} ms < 4 ms; 2K..16K=${timings.map(t => t.toFixed(2)).join('/')})`);
        check(ratio < 2.8, `R13-03: '${tag}' 8K->16K doubling ratio is linear (${ratio.toFixed(2)}x < 2.8x)`);
        print(`ui-unit: R13-03 2K/4K/8K/16K '${tag}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')} (${ratio.toFixed(2)}x)`);
    }

    // R14-03 & R15-03: Astra's exact O(N^2) comma/semicolon-continuation rejected-body & assignment-continuation benchmarks!
    for (const [tag, makeInput] of [
        ['#pwd: x,\\n + "a": body', n => `${'#pwd: x,\n'.repeat(Math.ceil(n / 18))}  "a": ${' x\n'.repeat(Math.ceil(n / 6))}`],
        ['#pwd: x;\\n + "a": body', n => `${'#pwd: x;\n'.repeat(Math.ceil(n / 18))}  "a": ${' x\n'.repeat(Math.ceil(n / 6))}`],
        ['#pwd: x;\\n + body=y (LF)', n => `${'#pwd: x;\n'.repeat(Math.ceil(n / 18))}${'  body=y\n'.repeat(Math.ceil(n / 18))}`],
        ['#pwd: x;\\r\\n + body=y (CRLF)', n => `${'#pwd: x;\r\n'.repeat(Math.ceil(n / 20))}${'  body=y\r\n'.repeat(Math.ceil(n / 20))}`],
    ]) {
        redactError(makeInput(4096), 160, {truncated: false});
        const timings = [];
        for (const targetBytes of [2048, 4096, 8192, 16384]) {
            const input = makeInput(targetBytes);
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms8k = timings[2];
        const ms16k = timings[3];
        const ratio = ms8k > 0.05 ? ms16k / ms8k : 1;
        check(ms16k < 4, `R14-03: 16 KiB '${tag}' runs in O(N) (${ms16k.toFixed(2)} ms < 4 ms; 2K..16K=${timings.map(t => t.toFixed(2)).join('/')})`);
        check(ratio < 2.5, `R14-03: '${tag}' 8K->16K doubling ratio is linear (${ratio.toFixed(2)}x < 2.5x)`);
        print(`ui-unit: R14-03 2K/4K/8K/16K '${tag}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')} (${ratio.toFixed(2)}x)`);
    }

    // R16-02 & Neon R16-01: 16 KiB repeated right-spaced `a= ` chains (previously crashed with InternalError: too much recursion
    // and stalled 3,436 ms!). Must NOT throw, stay < 25 ms at 16 KiB, and scale linearly (< 3.5x doubling ratio)!
    for (const [tag, makeInput] of [
        ['password: + a= chain', n => `password: ${'a= '.repeat(Math.floor((n - 10) / 3))}`],
        ['authorization=ApiKey + a= chain', n => `authorization=ApiKey ${'a= '.repeat(Math.floor((n - 21) / 3))}`],
    ]) {
        redactError(makeInput(4096), 160, {truncated: false});
        const timings = [];
        for (const targetBytes of [2048, 4096, 8192, 16384]) {
            const input = makeInput(targetBytes);
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms8k = timings[2];
        const ms16k = timings[3];
        const ratio = ms8k > 0.05 ? ms16k / ms8k : 1;
        check(ms16k < 25, `R16-02: 16 KiB '${tag}' non-recursive O(N) (${ms16k.toFixed(2)} ms < 25 ms; 2K..16K=${timings.map(t => t.toFixed(2)).join('/')})`);
        check(ratio < 3.5, `R16-02: '${tag}' 8K->16K doubling ratio is linear (${ratio.toFixed(2)}x < 3.5x)`);
        print(`ui-unit: R16-02 2K/4K/8K/16K '${tag}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')} (${ratio.toFixed(2)}x)`);
    }

    // R18-04 / Neon R18-03: O(1) cached target-line metadata with wide horizontal-space padding before colon or key!
    for (const [tag, makeInput] of [
        ['#pwd: x + wide pre-colon ws', n => `${'#pwd: x\n'.repeat(Math.ceil(n / 16))}  a${' '.repeat(Math.floor(n / 2))}: body\n`],
        ['  #pwd: x + wide indent ws', n => `${'  #pwd: x\n'.repeat(Math.ceil(n / 20))}${' '.repeat(Math.floor(n / 2))}a: body\n`],
    ]) {
        redactError(makeInput(4096), 160, {truncated: false});
        const timings = [];
        for (const targetBytes of [4096, 8192, 16384, 32768]) {
            const input = makeInput(targetBytes);
            timings.push(medianMs(() => redactError(input, 160, {truncated: false})));
        }
        const ms16k = timings[2];
        const ms32k = timings[3];
        const ratio = ms16k > 0.05 ? ms32k / ms16k : 1;
        check(ms16k < 5, `R18-04: 16 KiB '${tag}' runs in O(N) (${ms16k.toFixed(2)} ms < 5 ms; 4K..32K=${timings.map(t => t.toFixed(2)).join('/')})`);
        check(ratio < 3.0, `R18-04: '${tag}' 16K->32K doubling ratio is linear (${ratio.toFixed(2)}x < 3.0x)`);
        print(`ui-unit: R18-04 4K/8K/16K/32K '${tag}' = ${timings.map(t => `${t.toFixed(2)}ms`).join(' / ')} (${ratio.toFixed(2)}x)`);
    }
}

// ---------- 3. Cross-account isolation & explicit observation states (AT-SEC-2, AT-CODE-1, AT-CODE-3) ----------
{
    const m = buildModel('gemini', {
        account: {logged_in: true, email: 'userB@example.com'},
        usage: {plan: 'ultra', windows: [{label: '5-hour', pct: 80}]},
        tokens: {today_total: 1000, today_output: 100, today_uncached_input: 50},
        workers: {daemon: {service_active: true, state: 'Connected'}, sessions: {total: 0, connected: 0}},
    }, new Set(['gemini.usage']));
    eq(m.account.plan, null, 'pending usage must NEVER assign previous account plan to account B');
}

{
    const m = buildModel('gemini', {
        account: {logged_in: true, email: 'userB@example.com'},
        usage: {account_email: 'userA@example.com', plan: 'ultra', windows: [{label: '5-hour', pct: 80}]},
        workers: {daemon: {service_active: true, state: 'Connected'}, sessions: {total: 0, connected: 0}},
    });
    eq(m.account.plan, null, 'mismatched account_email must NEVER leak plan');
    eq(m.usage.windows.length, 0, 'mismatched account_email must NEVER render previous account windows');
}

{
    // Signed-out Codex must never display whole-account tokens even if pending payload still contains them.
    const t = tokensModel('codex', {today: 24500000, last_7_days: 152000000, lifetime: 1840000000}, false);
    eq(t, null, 'signed-out Codex drops whole-account tokens');
    // Local Claude/Gemini machine transcripts remain independent when signed out.
    const localT = tokensModel('claude', {today_total: 10000, today_output: 500, today_uncached_input: 100}, false);
    check(localT !== null && localT.aside === 'this computer', 'signed-out Claude keeps machine-local transcript totals');
}

{
    // Signed-out Gemini keeps login guidance even when usage carries unrelated rate-limit error.
    const m = buildModel('gemini', {
        account: {logged_in: false},
        usage: {error: 'Google is rate-limiting quota checks'},
        workers: {daemon: {service_active: false}, sessions: {total: 0, connected: 0}},
    });
    eq(m.account.loggedIn, false, 'signed-out Gemini loggedIn=false');
    eq(m.account.meta, 'Log in to Antigravity to see your limits', 'signed-out Gemini preserves sign-in guidance');
}

{
    // Pending account lookup must NEVER pretend loggedIn=true.
    const acc = accountModel('claude', null, true);
    eq(acc.loading, true, 'pending account marked loading');
    eq(acc.loggedIn, false, 'pending account is NOT loggedIn');
    const unavail = accountModel('gemini', {error: 'keyring locked'}, false);
    eq(unavail.unavailable, true, 'account error marked unavailable (distinct from signed out)');
    const unavailObs = accountModel('codex', {logged_in: false, observation: 'unavailable'}, false);
    eq(unavailObs.unavailable, true, 'R5-02: observation=unavailable without error is unavailable, not signed out');

    // R5-02, R6-05, R6-06: Post-switch identity verification matrix (strict 'verified' + API-key terminal state).
    eq(isVerifiedPostSwitchAccount({logged_in: true, email: 'b@example.com', observation: 'verified'}), true,
        'R5-02: verified signed-in with email resolves switch');
    eq(isVerifiedPostSwitchAccount({logged_in: true, email: null, auth_method: 'apikey', observation: 'verified'}), true,
        'R6-05: verified Gemini API-key auth (email=null) resolves switch cleanly');
    eq(isVerifiedPostSwitchAccount({logged_in: false, observation: 'verified'}), true,
        'R5-02: explicitly verified signed-out resolves switch');
    eq(isVerifiedPostSwitchAccount({logged_in: false, observation: 'ok'}), false,
        'R6-06: observation="ok" is NOT accepted as verified');
    eq(isVerifiedPostSwitchAccount({logged_in: true, email: 'b@example.com', observation: 'ok'}), false,
        'R6-06: signed-in with observation="ok" is NOT accepted as verified');
    eq(isVerifiedPostSwitchAccount({logged_in: false, observation: 'unavailable'}), false,
        'R5-02: unavailable identity MUST NOT clear _switchPending');
    eq(isVerifiedPostSwitchAccount({logged_in: false, observation: 'unverified'}), false,
        'R5-02: unverified signed-out MUST NOT clear _switchPending');
    eq(isVerifiedPostSwitchAccount({logged_in: false}), false,
        'R5-02: missing-observation signed-out MUST NOT clear _switchPending');
    eq(isVerifiedPostSwitchAccount({logged_in: true, email: 'b@example.com', observation: 'unavailable'}), false,
        'R5-02: signed-in with observation=unavailable MUST NOT clear _switchPending');
    eq(isVerifiedPostSwitchAccount({logged_in: true, observation: 'verified'}), false,
        'R5-02: signed-in without identity or API key MUST NOT clear _switchPending');
    eq(isVerifiedPostSwitchAccount({logged_in: false, observation: 'verified', error: 'err'}), false,
        'R5-02: account error MUST NOT clear _switchPending');

    // R6-05: API-key account represents distinct terminal state, suppresses OAuth Switch & stale OAuth fallback.
    const mApiKey = buildModel('gemini', {
        account: {logged_in: true, email: null, auth_method: 'apikey', observation: 'verified'},
        usage: {
            error: 'Quota unavailable for API key',
            stale: {plan: 'ultra', windows: [{label: '5-hour · Gemini', pct: 80}], fetched_at: 1000},
        },
        workers: {daemon: {service_active: true, state: 'Connected', observation: 'verified'}, sessions: {total: 0, connected: 0}},
    });
    eq(mApiKey.account.state, 'api_key', 'R6-05: API-key account uses distinct api_key state');
    eq(mApiKey.account.title, 'API key', 'R7-08: API-key account title is API key');
    eq(mApiKey.account.meta, 'Environment key', 'R7-08: API-key account subtitle does not duplicate "API key"');
    eq(mApiKey.account.canSwitch, false, 'R6-05: API-key account suppresses OAuth Switch button');
    eq(mApiKey.account.plan, null, 'R6-05: API-key account never inherits stale OAuth plan');
    eq(mApiKey.usage.windows.length, 0, 'R6-05: API-key account suppresses stale OAuth fallback windows');

    // R6-09: Footer prioritizes _lastError && _data ahead of _fromDisk.
    const nowEpoch = Math.floor(Date.now() / 1000);
    const ftDiskErr = footerState({
        fromDisk: true, hasData: true, fetchedAt: nowEpoch - 120,
        lastError: {title: 'Collector timed out', detail: 'No complete answer within 25 s.', at: nowEpoch},
    }, nowEpoch);
    check(/^Timed out · saved /.test(ftDiskErr.text), `R6-09: disk+error footer shows Timed out (got ${ftDiskErr.text})`);
    eq(ftDiskErr.tone, 'warn', 'R6-09: disk+error footer uses warn tone');
    check(ftDiskErr.accDesc.includes('Collector timed out'), 'R6-09: disk+error preserves full accessible description');
    const ftDiskOk = footerState({
        fromDisk: true, hasData: true, fetchedAt: nowEpoch - 120, lastError: null,
    }, nowEpoch);
    check(ftDiskOk.text.includes('opens update it'), 'R6-09: healthy disk snapshot still shows opens update it');
}

{
    // Unfinished stream parts are explicitly marked incomplete/saved, never fresh.
    const m = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {windows: [{label: 'Weekly', pct: 20}]},
        tokens: {today: 1000, last_7_days: 7000, lifetime: 50000},
        workers: {service: {running: true, relay: {status: 'connected'}}, watchdog: {timer_active: true}, ssh: {active: true}},
    }, new Set(), new Set(['codex.usage', 'codex.tokens']));
    eq(m.usage.incomplete, true, 'unfinished usage marked incomplete');
    eq(m.tokens.aside, 'saved · incomplete', 'unfinished tokens marked saved · incomplete');

    // Direct usageModel validation for account mismatch vs verified match.
    eq(usageModel({account_email: 'other@example.com', windows: [{label: 'Weekly', pct: 10}]}, true, 'me@example.com').windows.length,
        0, 'usageModel rejects foreign account windows');
    eq(usageModel({account_email: 'me@example.com', windows: [{label: 'Weekly', pct: 42}]}, true, 'me@example.com').windows[0].pct,
        42, 'usageModel accepts matching account windows');
}

{
    // Midnight rollover protection on ordinary cached / disk-loaded daily fields.
    const midnight = localMidnight();
    const yesterday = midnight - 600;
    const codexOld = tokensModel('codex', {
        today: 24500000, last_7_days: 152000000, lifetime: 1840000000, fetched_at: yesterday,
    }, true, 'a@example.com', false, null, midnight);
    eq(codexOld.tiles[0].value, '–', 'midnight rollover hides yesterday Codex today total on ordinary cache');
    eq(codexOld.tiles[1].value, '152.0M', 'midnight rollover preserves Codex 7-day total');
    eq(codexOld.tiles[2].value, '1.84B', 'midnight rollover preserves Codex lifetime total');

    const claudeOldSnap = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today_total: 182000000, today_output: 940000, today_uncached_input: 2100},
        workers: {server: {service_active: true, state: 'Connected'}, sessions: {total: 0, connected: 0}, auto_connect: true},
    }, new Set(), new Set(), {snapshotDay: yesterday, midnight});
    eq(claudeOldSnap.tokens, null, 'midnight rollover hides yesterday Claude Tokens today from disk snapshot');

    const claudeTodaySnap = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today_total: 182000000, today_output: 940000, today_uncached_input: 2100},
        workers: {server: {service_active: true, state: 'Connected'}, sessions: {total: 0, connected: 0}, auto_connect: true},
    }, new Set(), new Set(), {snapshotDay: midnight + 60, midnight});
    check(claudeTodaySnap.tokens !== null, 'same-day disk snapshot keeps Claude Tokens today');

    // R3-11: localMidnight(epochS) rolls cleanly forward across midnight for live rendered invalidation.
    const nextDayMidnight = localMidnight(midnight + 86400 + 3600);
    check(nextDayMidnight > midnight, 'localMidnight(nextDay) advances past current local day');
    const codexRolled = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today: 24500000, last_7_days: 152000000, lifetime: 1840000000},
        workers: {service: {running: true, relay: {status: 'connected'}}, watchdog: {timer_active: true}, ssh: {active: true}},
    }, new Set(), new Set(), {snapshotDay: midnight + 60, midnight: nextDayMidnight});
    eq(codexRolled.tokens.tiles[0].value, '–', 'R3-11: live midnight rollover clears Codex today');
    eq(codexRolled.tokens.tiles[1].value, '152.0M', 'R3-11: live midnight rollover preserves Codex 7-day');
    eq(codexRolled.tokens.tiles[2].value, '1.84B', 'R3-11: live midnight rollover preserves Codex lifetime');

    // R4-10: Single stream spanning midnight carries yesterday's collection_day/collected_at even if emitted after midnight.
    const codexMidSpan = tokensModel('codex', {
        today: 12300, last_7_days: 152000000, lifetime: 1840000000, collection_day: yesterday,
    }, true, 'a@example.com', false, midnight + 10, midnight);
    eq(codexMidSpan.tiles[0].value, '–', 'R4-10: per-part collection_day from yesterday hides Codex today');
    eq(codexMidSpan.tiles[1].value, '152.0M', 'R4-10: per-part collection_day preserves Codex 7-day');

    const codexMidSpanAt = tokensModel('codex', {
        today: 12300, last_7_days: 152000000, lifetime: 1840000000, collected_at: midnight - 5,
    }, true, 'a@example.com', false, midnight + 10, midnight);
    eq(codexMidSpanAt.tiles[0].value, '–', 'R4-10: per-part collected_at before midnight hides Codex today');

    const claudeMidSpan = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today_total: 12300, today_output: 100, today_uncached_input: 50, collection_day: yesterday},
        workers: {server: {service_active: true, state: 'Connected', observation: 'verified'}, sessions: {total: 0, connected: 0}, auto_connect: true},
    }, new Set(), new Set(), {snapshotDay: midnight + 10, midnight});
    eq(claudeMidSpan.tokens, null, 'R4-10: Claude per-part yesterday collection_day hides Tokens today');

    // R5-09: Civil-date "YYYY-MM-DD" strings parse cleanly without collected_at fallback, including stale last-good cache.
    const yDt = GLib.DateTime.new_from_unix_local(midnight - 43200);
    const yStr = yDt.format('%F');
    const tStr = GLib.DateTime.new_from_unix_local(midnight + 3600).format('%F');
    check(parseCollectionDay(yStr) < midnight, `R5-09: parseCollectionDay(${yStr}) < local midnight`);
    eq(parseCollectionDay(tStr), midnight, `R5-09: parseCollectionDay(${tStr}) === local midnight`);
    check(Number.isNaN(parseCollectionDay('2026-02-31')), 'R5-09: invalid civil date rejected as NaN');

    const codexCivilPrev = tokensModel('codex', {
        today: 24500000, last_7_days: 152000000, lifetime: 1840000000, collection_day: yStr,
    }, true, 'a@example.com', false, null, midnight);
    eq(codexCivilPrev.tiles[0].value, '–', 'R5-09: civil-date yesterday collection_day without collected_at clears Codex today');
    eq(codexCivilPrev.tiles[1].value, '152.0M', 'R5-09: civil-date yesterday preserves Codex 7-day');
    eq(codexCivilPrev.tiles[2].value, '1.84B', 'R5-09: civil-date yesterday preserves Codex lifetime');

    // Stale last-good written after midnight (fetched_at >= midnight) but calculated for yesterday (collection_day: yStr).
    const codexStaleCivilPrev = tokensModel('codex', {
        error: 'timeout',
        stale: {
            account_email: 'a@example.com',
            today: 24500000, last_7_days: 152000000, lifetime: 1840000000,
            fetched_at: midnight + 120, collection_day: yStr,
        },
    }, true, 'a@example.com', false, null, midnight);
    eq(codexStaleCivilPrev.tiles[0].value, '–', 'R5-09: stale last-good with yesterday civil-date clears Codex today even if fetched_at is today');
    eq(codexStaleCivilPrev.tiles[1].value, '152.0M', 'R5-09: stale last-good preserves 7-day');
    eq(codexStaleCivilPrev.tiles[2].value, '1.84B', 'R5-09: stale last-good preserves lifetime');

    const claudeCivilPrev = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today_total: 12300, today_output: 100, today_uncached_input: 50},
        workers: {server: {service_active: true, state: 'Connected', observation: 'verified'}, sessions: {total: 0, connected: 0}, auto_connect: true},
    }, new Set(), new Set(), {snapshotDay: yStr, midnight});
    eq(claudeCivilPrev.tokens, null, 'R5-09: civil-date snapshotDay yesterday hides Claude Tokens today');
}

{
    // R5-03: Missing observation MUST NOT produce Start buttons or "Remote access healthy" across all 3 providers!
    const cwNoObsDown = claudeWorkers({server: {service_active: false, sessions: []}, sessions: {total: 0, connected: 0}, auto_connect: true});
    eq(cwNoObsDown.rows[0].chip, 'Unknown', 'R5-03: Claude service_active:false without observation is Unknown');
    eq(cwNoObsDown.rows[0].action, undefined, 'R5-03: Claude service_active:false without observation offers NO Start');

    const mClaudeNoObsConn = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {server: {service_active: true, state: 'Connected', capacity: '0/32', sessions: []}, sessions: {total: 0, connected: 0}, auto_connect: true},
    });
    eq(mClaudeNoObsConn.remote.rows[0].chip, 'Unknown', 'R5-03: Claude Connected without observation is Unknown');
    check(mClaudeNoObsConn.summary !== 'Remote access healthy', 'R5-03: Claude Connected without observation is NOT healthy');

    const xwNoObsDown = codexWorkers({
        service: {running: false, relay: {}},
        watchdog: {timer_active: false},
        ssh: {active: false},
        stray_servers: 0,
    });
    eq(xwNoObsDown.rows[0].action, undefined, 'R5-03: Codex running:false without observation offers NO Start');
    eq(xwNoObsDown.rows[1].action, undefined, 'R5-03: Codex timer_active:false without observation offers NO Turn on');
    eq(xwNoObsDown.rows[2].chip, 'Unknown', 'R5-03: Codex ssh.active:false without observation is Unknown');

    const mCodexNoObsConn = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    check(mCodexNoObsConn.summary !== 'Remote access healthy', 'R5-03: Codex relay connected without observation is NOT healthy');

    const gwNoObsDown = geminiWorkers({daemon: {service_active: false}, sessions: {total: 0, connected: 0}});
    eq(gwNoObsDown.rows[0].action, undefined, 'R5-03: Gemini service_active:false without observation offers NO Start');

    const mGeminiNoObsConn = buildModel('gemini', {
        account: {logged_in: true, email: 'a@example.com'},
        usage: {plan: 'pro', windows: [{label: '5-hour · Gemini', pct: 10}]},
        workers: {daemon: {service_active: true, state: 'Connected'}, sessions: {total: 0, connected: 0}},
    });
    check(mGeminiNoObsConn.summary !== 'Remote access healthy', 'R5-03: Gemini Connected without observation is NOT healthy');

    // R5-03: Exact real collector watchdog payload using timer_state: "reloading" renders calm Reloading…!
    const xwRealWatchdogReload = codexWorkers({
        service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
        watchdog: {timer_active: null, timer_state: 'reloading', observation: 'unverified'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    });
    eq(xwRealWatchdogReload.rows[1].level, 'idle', 'R5-03: collector watchdog timer_state=reloading is calm idle');
    eq(xwRealWatchdogReload.rows[1].chip, 'Reloading…', 'R5-03: collector watchdog timer_state=reloading renders Reloading…');
    eq(xwRealWatchdogReload.rows[1].action, undefined, 'R5-03: collector watchdog timer_state=reloading offers no Turn on');

    // R6-06: Strict 'verified'-only vocabulary (observation='ok' rejected) & contradictory stopped+connected reconciliation.
    const cwObsOk = claudeWorkers({
        server: {service_active: true, state: 'Connected', observation: 'ok', sessions: []},
        sessions: {total: 0, connected: 0}, auto_connect: true,
    });
    eq(cwObsOk.rows[0].chip, 'Unknown', 'R6-06: observation="ok" is NOT treated as verified on Claude');
    const cwObsOkDown = claudeWorkers({
        server: {service_active: false, observation: 'ok', sessions: []},
        sessions: {total: 0, connected: 0}, auto_connect: true,
    });
    eq(cwObsOkDown.rows[0].action, undefined, 'R6-06: observation="ok" stopped Claude offers NO Start');

    const xwContra = codexWorkers({
        service: {running: false, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
        watchdog: {timer_active: true, observation: 'verified'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    });
    eq(xwContra.rows[0].chip, 'Unknown', 'R6-06: Codex running:false + relay connected renders Unknown');
    eq(xwContra.rows[0].action, undefined, 'R6-06: contradictory Codex stopped+connected offers NO Start service');

    const cwContra = claudeWorkers({
        server: {service_active: false, state: 'Connected', observation: 'verified', sessions: []},
        sessions: {total: 0, connected: 0}, auto_connect: true,
    });
    eq(cwContra.rows[0].chip, 'Unknown', 'R6-06: Claude service_active:false + Connected renders Unknown');
    eq(cwContra.rows[0].action, undefined, 'R6-06: contradictory Claude stopped+connected offers NO Start server');

    const gwContra = geminiWorkers({
        daemon: {service_active: false, state: 'Connected', observation: 'verified'},
        sessions: {total: 0, connected: 0},
    });
    eq(gwContra.rows[0].chip, 'Unknown', 'R6-06: Gemini service_active:false + Connected renders Unknown');
    eq(gwContra.rows[0].action, undefined, 'R6-06: contradictory Gemini stopped+connected offers NO Start daemon');

    // R7-04: Unavailable/unverified terminal session scans render Unknown + warning (NEVER None / Remote access healthy).
    const mClaudeUnavailSes = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            server: {service_active: true, state: 'Connected', observation: 'verified', capacity: '0/32', sessions: []},
            sessions: {total: 0, connected: 0, not_connected: [], observation: 'unavailable'},
            auto_connect: true,
        },
    });
    eq(mClaudeUnavailSes.remote.rows[1].chip, 'Unknown', 'R7-04: Claude unavailable sessions chip is Unknown (not None)');
    eq(mClaudeUnavailSes.remote.rows[1].level, 'warn', 'R7-04: Claude unavailable sessions level is warn');
    check(mClaudeUnavailSes.summary !== 'Remote access healthy',
        `R7-04: Claude unavailable sessions never claims Remote access healthy: ${mClaudeUnavailSes.summary}`);

    const mGeminiUnavailSes = buildModel('gemini', {
        account: {logged_in: true, email: 'a@example.com', observation: 'verified'},
        usage: {plan: 'pro', windows: [{label: '5-hour · Gemini', pct: 10}]},
        workers: {
            daemon: {service_active: true, state: 'Connected', observation: 'verified', instance_name: 'devbox'},
            sessions: {total: 0, connected: 0, observation: 'unavailable'},
        },
    });
    eq(mGeminiUnavailSes.remote.rows[1].chip, 'Unknown', 'R7-04: Gemini unavailable sessions chip is Unknown (not None)');
    eq(mGeminiUnavailSes.remote.rows[1].level, 'warn', 'R7-04: Gemini unavailable sessions level is warn');
    check(mGeminiUnavailSes.summary !== 'Remote access healthy',
        `R7-04: Gemini unavailable sessions never claims Remote access healthy: ${mGeminiUnavailSes.summary}`);

    const mClaudeVerifiedZeroSes = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            server: {service_active: true, state: 'Connected', observation: 'verified', capacity: '0/32', sessions: []},
            sessions: {total: 0, connected: 0, not_connected: [], observation: 'verified'},
            auto_connect: true,
        },
    });
    eq(mClaudeVerifiedZeroSes.remote.rows[1].chip, 'None', 'R7-04: verified zero sessions preserves None chip');
    eq(mClaudeVerifiedZeroSes.summary, 'Remote access healthy', 'R7-04: verified zero sessions stays Remote access healthy');

    // R7-05: Two-frame Codex sequence — stopped process discovery while codex.relay is pending MUST NOT offer Start!
    const xwFrame1 = codexWorkers({
        service: {running: false, observation: 'verified', relay: null},
        watchdog: {timer_active: true, observation: 'verified'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    }, new Set(['codex.relay']));
    eq(xwFrame1.rows[0].level, 'idle', 'R7-05 Frame 1: stopped Codex with pending relay stays calm idle');
    eq(xwFrame1.rows[0].chip, 'Checking…', 'R7-05 Frame 1: stopped Codex with pending relay shows Checking…');
    eq(xwFrame1.rows[0].action, undefined, 'R7-05 Frame 1: pending relay suppresses codex-start button');

    const xwFrame2Contra = codexWorkers({
        service: {running: false, observation: 'verified', relay: {status: 'connected', connected: true, observation: 'verified'}},
        watchdog: {timer_active: true, observation: 'verified'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    }, new Set());
    eq(xwFrame2Contra.rows[0].chip, 'Unknown', 'R7-05 Frame 2 (connected): contradictory stopped+connected shows Unknown');
    eq(xwFrame2Contra.rows[0].action, undefined, 'R7-05 Frame 2 (connected): still suppresses codex-start button');

    const xwFrame2Down = codexWorkers({
        service: {running: false, observation: 'verified', relay: {status: 'service not running', observation: 'verified'}},
        watchdog: {timer_active: true, observation: 'verified'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    }, new Set());
    eq(xwFrame2Down.rows[0].action?.id, 'codex-start', 'R7-05 Frame 2 (down): resolved stopped service offers Start service');

    // R8-05: Full 5-state Codex relay matrix — early stream termination (_unfinished) and missing/unavailable/unverified
    // relay MUST surface Unknown and suppress Start service; only conclusive verified down enables Start service.
    const mCodexEarlyTerm = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt', observation: 'verified'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today: 100, last_7_days: 700, lifetime: 5000},
        workers: {
            service: {running: false, observation: 'verified', relay: {status: 'service not running', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    }, new Set(), new Set(['codex.relay']));
    eq(mCodexEarlyTerm.remote.rows[0].level, 'warn', 'R8-05 (early termination): unfinished codex.relay is warn');
    eq(mCodexEarlyTerm.remote.rows[0].chip, 'Unknown', 'R8-05 (early termination): unfinished codex.relay shows Unknown');
    eq(mCodexEarlyTerm.remote.rows[0].detail, 'Relay status unavailable', 'R8-05 (early termination): explains relay unavailable');
    eq(mCodexEarlyTerm.remote.rows[0].action, undefined, 'R8-05 (early termination): suppresses Start service');

    for (const [label, relayObj] of [
        ['null relay', null],
        ['empty relay', {}],
        ['unavailable relay', {status: 'unavailable', observation: 'unavailable'}],
        ['unverified relay', {status: 'service not running', observation: 'unverified'}],
        ['null connected', {status: 'service not running', connected: null, observation: 'verified'}],
    ]) {
        const xwUnavail = codexWorkers({
            service: {running: false, observation: 'verified', relay: relayObj},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        }, new Set());
        eq(xwUnavail.rows[0].chip, 'Unknown', `R8-05 (${label}): stopped Codex renders Unknown`);
        eq(xwUnavail.rows[0].action, undefined, `R8-05 (${label}): stopped Codex suppresses Start service`);
    }

    const xwVerifiedBoolDown = codexWorkers({
        service: {running: false, observation: 'verified', relay: {connected: false, observation: 'verified'}},
        watchdog: {timer_active: true, observation: 'verified'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    }, new Set());
    eq(xwVerifiedBoolDown.rows[0].action?.id, 'codex-start', 'R8-05: verified connected=false enables Start service');

    // R9-04: Explicit allowlist of conclusively down relay states — connecting renders calm Connecting…,
    // unfamiliar statuses (renegotiating) render Unknown, and neither exposes Start service!
    for (const [label, running, relayObj] of [
        ['stopped + connecting', false, {status: 'connecting', observation: 'verified'}],
        ['stopped + connecting + connected:false', false, {status: 'connecting', connected: false, observation: 'verified'}],
        ['running + connecting', true, {status: 'connecting', observation: 'verified'}],
    ]) {
        const xwConn = codexWorkers({
            service: {running, observation: 'verified', relay: relayObj},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        }, new Set());
        eq(xwConn.rows[0].level, 'idle', `R9-04 (${label}): renders calm idle`);
        eq(xwConn.rows[0].chip, 'Connecting…', `R9-04 (${label}): chip is Connecting…`);
        eq(xwConn.rows[0].action, undefined, `R9-04 (${label}): suppresses Start/Restart action`);
    }

    for (const [label, relayObj] of [
        ['unfamiliar status renegotiating', {status: 'renegotiating', observation: 'verified'}],
        ['unfamiliar status with connected:false', {status: 'renegotiating', connected: false, observation: 'verified'}],
    ]) {
        const xwUnfam = codexWorkers({
            service: {running: false, observation: 'verified', relay: relayObj},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        }, new Set());
        eq(xwUnfam.rows[0].level, 'warn', `R9-04 (${label}): renders warn`);
        eq(xwUnfam.rows[0].chip, 'Unknown', `R9-04 (${label}): renders Unknown`);
        eq(xwUnfam.rows[0].action, undefined, `R9-04 (${label}): suppresses Start service`);
    }

    const xwHeldByDesktop = codexWorkers({
        service: {running: false, observation: 'verified', relay: {status: 'errored', observation: 'verified'}},
        watchdog: {timer_active: true, observation: 'verified', relay_held_by: 'Codex Desktop'},
        ssh: {active: true, observation: 'verified'},
        stray_servers: 0,
    }, new Set());
    eq(xwHeldByDesktop.rows[0].action, undefined, 'R9-04: errored relay held by Codex Desktop suppresses Start service');

    // R8-03 & R11-07: Codex account identity prefers explicit account_id (`id:<lower>`) over email
    // and rejects email-only or other-account_id stale values when the active account has an account_id!
    const idOnlyAcc = {
        logged_in: true, email: null, account_id: 'acct_id_only_01',
        plan: 'plus', type: 'chatgpt', observation: 'verified',
    };
    eq(accountIdentity(idOnlyAcc), 'id:acct_id_only_01', 'R11-07: accountIdentity returns id:<lower> when account_id is present');
    eq(accountIdentity({logged_in: true, email: 'Shared@Example.com', account_id: 'Acct_A'}), 'id:acct_a',
        'R11-07: accountIdentity prefers explicit account_id over email');
    eq(accountIdentity({logged_in: true, email: 'Shared@Example.com'}), 'email:shared@example.com',
        'R11-07: accountIdentity falls back to email:<lower> when account_id is absent');
    eq(isVerifiedPostSwitchAccount(idOnlyAcc), true, 'R8-03: ID-only verified Codex account resolves post-switch');
    const idOnlyModel = buildModel('codex', {
        account: idOnlyAcc,
        usage: {account_email: 'other@example.com', plan: 'pro', windows: [{label: 'Weekly', pct: 42}]},
        tokens: {account_email: 'other@example.com', today: 900, last_7_days: 7000, lifetime: 99000},
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    eq(idOnlyModel.account.loggedIn, true, 'R8-03: ID-only Codex account is loggedIn');
    eq(idOnlyModel.account.title, 'Signed in', 'R8-03: ID-only Codex account title is Signed in');
    eq(idOnlyModel.account.plan, 'Plus', 'R8-03: ID-only Codex account keeps own Plus plan');
    eq(idOnlyModel.usage.windows.length, 0, 'R8-03: mismatched usage.account_email rejected on ID-only Codex account');
    eq(idOnlyModel.tokens, null, 'R8-03: mismatched tokens.account_email rejected on ID-only Codex account');

    // R11-07: Two Codex accounts sharing the same email (`acct_A` vs `acct_B`): email-only AND acct_A-tagged
    // stale limits/tokens MUST be rejected on Account B!
    const accB = {
        logged_in: true, email: 'same@example.com', account_id: 'acct_B',
        plan: 'plus', type: 'chatgpt', observation: 'verified',
    };
    eq(accountMatches({account_email: 'same@example.com'}, {accountId: 'acct_b', email: 'same@example.com'}), false,
        'R11-07: email-only tagged source rejected when signed-in account has explicit account_id');
    eq(accountMatches({account_id: 'acct_A', account_email: 'same@example.com'}, {accountId: 'acct_b', email: 'same@example.com'}), false,
        'R11-07: acct_A-tagged source rejected on acct_B with same email');
    eq(accountMatches({account_id: 'acct_B', account_email: 'same@example.com'}, {accountId: 'acct_b', email: 'same@example.com'}), true,
        'R11-07: matching acct_B source accepted on acct_B');
    const sharedEmailModel = buildModel('codex', {
        account: accB,
        usage: {
            error: 'timeout',
            stale: {account_email: 'same@example.com', plan: 'pro', windows: [{label: 'Weekly', pct: 88}], fetched_at: 1700000000},
        },
        tokens: {
            error: 'timeout',
            stale: {account_email: 'same@example.com', today: 500, last_7_days: 5000, lifetime: 99000, fetched_at: 1700000000},
        },
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    eq(sharedEmailModel.usage.windows.length, 0, 'R11-07: email-only stale usage rejected on ID-bearing Account B');
    eq(sharedEmailModel.tokens, null, 'R11-07: email-only stale tokens rejected on ID-bearing Account B');

    const sharedEmailWrongIdModel = buildModel('codex', {
        account: accB,
        usage: {account_id: 'acct_A', account_email: 'same@example.com', windows: [{label: 'Weekly', pct: 77}]},
        tokens: {account_id: 'acct_A', account_email: 'same@example.com', today: 400, last_7_days: 4000, lifetime: 88000},
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    eq(sharedEmailWrongIdModel.usage.windows.length, 0, 'R11-07: acct_A usage rejected on acct_B with same email');
    eq(sharedEmailWrongIdModel.tokens, null, 'R11-07: acct_A tokens rejected on acct_B with same email');

    // R12-09: Untagged stale payloads MUST be rejected when the signed-in account has an identity,
    // AND distinct 200-char account IDs sharing a 160-char prefix MUST NOT collide (256-char ID cap).
    const untaggedStaleModel = buildModel('codex', {
        account: accB,
        usage: {
            error: 'timeout',
            stale: {plan: 'pro', windows: [{label: 'Weekly', pct: 66}], fetched_at: 1700000000},
        },
        tokens: {
            error: 'timeout',
            stale: {today: 300, last_7_days: 3000, lifetime: 77000, fetched_at: 1700000000},
        },
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    eq(untaggedStaleModel.usage.windows.length, 0, 'R12-09: untagged stale usage rejected for ID-bearing Account B');
    eq(untaggedStaleModel.tokens, null, 'R12-09: untagged stale tokens rejected for ID-bearing Account B');
    eq(accountMatches({windows: [{label: 'Weekly', pct: 10}]}, {accountId: null, email: 'b@example.com'}, {requireTag: true}),
        false, 'R12-09: untagged stale usage rejected for email-only account too');

    const prefix180 = 'a'.repeat(180);
    const id200A = `${prefix180}_account_one_0001`;
    const id200B = `${prefix180}_account_two_0002`;
    eq(accountIdentity({logged_in: true, account_id: id200A}), `id:${id200A}`, 'R12-09: preserves full 200-char account_id');
    eq(accountMatches({account_id: id200A}, {accountId: id200B, email: null}, {requireTag: true}), false,
        'R12-09: distinct 200-char account IDs sharing 160-char prefix NEVER collide');
    eq(accountMatches({account_id: id200B}, {accountId: id200B, email: null}, {requireTag: true}), true,
        'R12-09: identical 200-char account IDs match cleanly');
    eq(accountIdentity({logged_in: true, account_id: 'x'.repeat(257)}), null,
        'R12-09: oversized >256-char account_id rejected as null');
    eq(accountIdentity({logged_in: true, account_id: 'x'.repeat(257), email: 'shared@example.com'}), null,
        'R12-09: oversized >256-char account_id fails closed instead of falling back to email');
    eq(accountMatches({account_id: 'x'.repeat(257)}, {accountId: id200B, email: null}, {requireTag: false}), false,
        'R12-09: corrupt oversized source account_id fails closed even when requireTag=false');

    // R12-04: Defense-in-depth redaction on Codex relay serverName (both kv & YAML comma forms).
    for (const [label, rawName, forbidden] of [
        ['token kv', 'lab token=TEST_HOST', 'TEST_HOST'],
        ['yaml comma', 'lab password: alpha, TEST_TAIL', 'TEST_TAIL'],
    ]) {
        const xwPoison = codexWorkers({
            service: {running: true, observation: 'verified', relay: {status: 'connected', name: rawName, observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        });
        check(!xwPoison.rows[0].detail.includes(forbidden),
            `R12-04 (${label}): Codex relay serverName redacts ${forbidden}: ${xwPoison.rows[0].detail}`);
        check(xwPoison.rows[0].detail.includes('Phone link connected · lab '),
            `R12-04 (${label}): Codex relay serverName preserves benign prefix: ${xwPoison.rows[0].detail}`);
    }

    // R12-05 & R13-04: Connected Claude server with capacity_verified=false NEVER renders "Connected · 0/32 sessions"
    // AND suppresses the clickable claude.ai/code session link when occupancy/capacity is unverified.
    const cwUnvCap = claudeWorkers({
        server: {
            service_active: true, state: 'Connected', observation: 'verified',
            connectivity_observation: 'verified', occupancy_observation: 'unverified',
            capacity: '0/32', capacity_verified: false, link: 'https://claude.ai/code?environment=env_UNV', sessions: [],
        },
        sessions: {total: 0, connected: 0, observation: 'verified'},
        auto_connect: true,
    });
    eq(cwUnvCap.rows[0].detail, 'Connected · Capacity unverified',
        'R12-05: Connected Claude with capacity_verified=false shows Capacity unverified (not 0/32 sessions)');
    check(!cwUnvCap.rows[0].detail.includes('0/32'), 'R12-05: unverified Connected Claude never displays 0/32');
    eq(cwUnvCap.link, null, 'R13-04: unverified Claude capacity/occupancy suppresses clickable claude.ai link');

    const cwVerCap = claudeWorkers({
        server: {
            service_active: true, state: 'Connected', observation: 'verified',
            connectivity_observation: 'verified', occupancy_observation: 'verified',
            capacity: '1/32', capacity_verified: true, link: 'https://claude.ai/code?environment=env_VER', sessions: ['a'],
        },
        sessions: {total: 0, connected: 0, observation: 'verified'},
        auto_connect: true,
    });
    eq(cwVerCap.link, 'https://claude.ai/code?environment=env_VER', 'R13-04: verified Claude occupancy preserves clickable link');

    // R14-04: Affirmative capacity_verified === true && occupancy_observation === 'verified' required for link & session count.
    for (const [label, extra] of [
        ['absent capacity_verified', {occupancy_observation: 'verified'}],
        ['null capacity_verified', {capacity_verified: null, occupancy_observation: 'verified'}],
        ['missing occupancy_observation', {capacity_verified: true}],
        ['unverified occupancy_observation', {capacity_verified: true, occupancy_observation: 'unverified'}],
    ]) {
        const cwGate = claudeWorkers({
            server: {
                service_active: true, state: 'Connected', observation: 'verified',
                connectivity_observation: 'verified', capacity: '0/32',
                link: 'https://claude.ai/code?environment=env_GATE', sessions: [], ...extra,
            },
            sessions: {total: 0, connected: 0, observation: 'verified'},
            auto_connect: true,
        });
        eq(cwGate.link, null, `R14-04 (${label}): suppresses clickable claude.ai link`);
        eq(cwGate.rows[0].detail, 'Connected · Capacity unverified',
            `R14-04 (${label}): shows Capacity unverified instead of 0/32 sessions`);
    }

    // R15-09: Strict parsed capacity bounds (0 <= used <= max <= 64) required alongside affirmative verification flags.
    for (const [label, badCap] of [
        ['oversized 65/65', '65/65'],
        ['used > max 33/32', '33/32'],
        ['zero max 0/0', '0/0'],
        ['malformed bogus', 'bogus'],
        ['null capacity', null],
        ['array ["0/32"] (R16-06)', ['0/32']],
        ['object {toString} (R16-06)', {toString: () => '0/32'}],
        ['number 0 (R16-06)', 0],
    ]) {
        eq(parseCapacity(badCap), null, `R15-09/R16-06 (${label}): parseCapacity rejects invalid capacity`);
        const srvObj = {
            service_active: true, state: 'Connected', observation: 'verified',
            connectivity_observation: 'verified', occupancy_observation: 'verified',
            capacity_verified: true, capacity: badCap,
            link: 'https://claude.ai/code?environment=env_BADCAP', sessions: [],
        };
        const cwBadCap = claudeWorkers({
            server: srvObj,
            sessions: {total: 0, connected: 0, observation: 'verified'},
            auto_connect: true,
        });
        eq(cwBadCap.rows[0].detail, 'Connected · Capacity unverified',
            `R15-09/R16-06 (${label}): invalid capacity displays Capacity unverified`);
        eq(cwBadCap.link, null, `R15-09/R16-06 (${label}): invalid capacity suppresses clickable claude.ai link`);
        check(claudeRestartConfirmFor(srvObj, false) !== null,
            `R15-09/R16-06 (${label}): invalid capacity never permits 1-click restart`);
    }
    const cwValidCap = claudeWorkers({
        server: {
            service_active: true, state: 'Connected', observation: 'verified',
            connectivity_observation: 'verified', occupancy_observation: 'verified',
            capacity_verified: true, capacity: '2/32',
            link: 'https://claude.ai/code?environment=env_OKCAP', sessions: ['s1', 's2'],
        },
        sessions: {total: 0, connected: 0, observation: 'verified'},
        auto_connect: true,
    });
    eq(cwValidCap.rows[0].detail, 'Connected · 2/32 sessions', 'R15-09: valid 2/32 displays live session count');
    eq(cwValidCap.link, 'https://claude.ai/code?environment=env_OKCAP', 'R15-09: valid 2/32 preserves clickable link');

    // Neon R15-01 & Astra R15-10: Personal Claude org === email suppresses cleanly; email org names never render `[redacted-email]`.
    const accPersonalOrg = accountModel('claude', {
        logged_in: true, email: 'user@example.com', org: 'user@example.com', plan: 'pro',
        auth_method: 'claude.ai', observation: 'verified',
    });
    eq(accPersonalOrg.meta, 'claude.ai login', 'Neon R15-01 / R15-10: personal org === email suppresses cleanly without [redacted-email]');
    check(!accPersonalOrg.meta.includes('[redacted-email]'), 'Neon R15-01: personal account meta never contains [redacted-email]');
    const accNamedEmailOrg = accountModel('claude', {
        logged_in: true, email: 'user@example.com', org: "user@example.com's Organization", plan: 'pro',
        auth_method: 'claude.ai', observation: 'verified',
    });
    eq(accNamedEmailOrg.meta, "user@example.com's Organization · claude.ai login",
        'Neon R15-01: email-containing org name preserved without [redacted-email]');

    // Astra R16-04 & Neon R16-04: Uncollapsed/unclipped org redaction BEFORE sanitizeLabel(..., 120).
    const accMultilineOrg = accountModel('claude', {
        logged_in: true, email: 'user@example.com',
        org: 'Acme password: first;\n  body=CANARY_ORG',
        plan: 'pro', auth_method: 'claude.ai', observation: 'verified',
    });
    check(!accMultilineOrg.meta.includes('CANARY_ORG'),
        `R16-04: multiline org YAML continuation redacted before whitespace collapse: ${accMultilineOrg.meta}`);
    const accLongOrg = accountModel('claude', {
        logged_in: true, email: 'user@example.com',
        org: `${'A'.repeat(110)} AIzaSyD1234567890abcdefghijk`,
        plan: 'pro', auth_method: 'claude.ai', observation: 'verified',
    });
    check(!accLongOrg.meta.includes('AIzaSy'),
        `R16-04: >120-char org token redacted BEFORE 120-char clipping: ${accLongOrg.meta}`);
    const accCliOrg = accountModel('claude', {
        logged_in: true, email: 'user@example.com',
        org: 'Acme --api-key CANARY_CLI_ORG --verbose',
        plan: 'pro', auth_method: 'claude.ai', observation: 'verified',
    });
    check(!accCliOrg.meta.includes('CANARY_CLI_ORG') && accCliOrg.meta.includes('--verbose'),
        `R17-03: org space-separated CLI flag redacted & --verbose preserved: ${accCliOrg.meta}`);

    // R14-05: Plan & external display string validation/redaction (never leak `token=CANARYPLAN`).
    eq(planName('token=CANARYPLAN'), null, 'R14-05: planName rejects secret-bearing token=CANARYPLAN');
    eq(planName('pro token=CANARYPLAN'), null, 'R14-05: planName rejects mixed pro token=CANARYPLAN');
    eq(planName('google_ai_ultra'), 'Ultra', 'R14-05: planName preserves google_ai_ultra -> Ultra');
    eq(planName('max_5x'), 'Max 5x', 'R14-05: planName preserves valid benign plan max_5x');
    const accPoisonPlan = accountModel('codex', {
        logged_in: true, email: 'a@example.com', plan: 'token=CANARYPLAN',
        org: 'Acme token=CANARYORG', type: 'chatgpt', observation: 'verified',
    });
    eq(accPoisonPlan.plan, null, 'R14-05: accountModel rejects secret-bearing plan');
    check(!accPoisonPlan.meta.includes('CANARYORG') && accPoisonPlan.meta.includes('[redacted]'),
        `R14-05: accountModel redacts secret in org metadata: ${accPoisonPlan.meta}`);

    // R13-05: Quota metadata (window labels & limit_reached) credential redaction before clipping/display.
    const mRedQuota = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {
            account_email: 'a@example.com',
            windows: [{label: 'Weekly · token=TEST_OTHER', pct: 98}],
            limit_reached: 'primary token=TEST_LR',
        },
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    check(!mRedQuota.usage.windows[0].label.includes('TEST_OTHER') && mRedQuota.usage.windows[0].label.includes('[redacted]'),
        `R13-05: quota window label redacts embedded token: ${mRedQuota.usage.windows[0].label}`);
    check(!mRedQuota.usage.limitReached.includes('TEST_LR') && mRedQuota.usage.limitReached.includes('[redacted]'),
        `R13-05: limit_reached redacts embedded token: ${mRedQuota.usage.limitReached}`);
    const mRedQuotaSummary = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {
            account_email: 'a@example.com',
            windows: [{label: 'Weekly · token=TEST_OTHER', pct: 98}],
        },
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    check(!mRedQuotaSummary.summary.includes('TEST_OTHER') && mRedQuotaSummary.summary.includes('token=[redacted]'),
        `R13-05: banner summary redacts quota window label token: ${mRedQuotaSummary.summary}`);

    // R13-06: Explicit invalid-identity state (257-codepoint ID, BiDi ID, whitespace ID) fails closed with ZERO stale
    // fallback to email-only plan / limits / tokens, while 256-codepoint Unicode IDs match Rust .chars().count() <= 256.
    const emoji256 = '🦀'.repeat(256);
    const emoji257 = '🦀'.repeat(257);
    eq(accountIdentity({logged_in: true, account_id: emoji256}), `id:${emoji256}`,
        'R13-06: 256-codepoint multibyte Unicode ID accepted (matches Rust .chars().count() <= 256)');
    eq(accountIdentity({logged_in: true, account_id: emoji257}), null,
        'R13-06: 257-codepoint multibyte Unicode ID rejected');
    for (const [label, badId] of [
        ['257-char ID', 'x'.repeat(257)],
        ['BiDi ID', 'acct_\u202ebad'],
        ['whitespace ID', 'acct bad id'],
        ['numeric ID (R14-06)', 123],
        ['object ID (R14-06)', {}],
        ['empty string ID (R14-06)', ''],
        ['whitespace-only ID (R14-06)', '   '],
    ]) {
        const mInv = buildModel('codex', {
            account: {logged_in: true, account_id: badId, email: 'shared@example.com', type: 'chatgpt', observation: 'verified'},
            usage: {
                error: 'offline',
                stale: {
                    account_email: 'shared@example.com', plan: 'pro', fetched_at: nowS() - 60,
                    windows: [{label: 'Weekly', pct: 77}],
                },
            },
            tokens: {
                error: 'offline',
                stale: {
                    account_email: 'shared@example.com', fetched_at: nowS() - 60,
                    today: 5000, last_7_days: 50000, lifetime: 999999,
                },
            },
            workers: {
                service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
                watchdog: {timer_active: true, observation: 'verified'},
                ssh: {active: true, observation: 'verified'},
                stray_servers: 0,
            },
        });
        eq(accountIdentity({logged_in: true, account_id: badId, email: 'shared@example.com'}), null,
            `R13-06/R14-06 (${label}): accountIdentity returns null`);
        eq(isVerifiedPostSwitchAccount({logged_in: true, account_id: badId, email: 'shared@example.com', observation: 'verified'}), false,
            `R13-06/R14-06 (${label}): invalid account_id NEVER clears post-switch pending`);
        eq(mInv.account.identityInvalid, true, `R13-06/R14-06 (${label}): account marks identityInvalid=true`);
        eq(mInv.account.plan, null, `R13-06/R14-06 (${label}): invalid identity NEVER derives stale email-only plan`);
        eq(mInv.usage.windows.length, 0, `R13-06/R14-06 (${label}): invalid identity NEVER reuses email-only stale windows`);
        eq(mInv.tokens, null, `R13-06/R14-06 (${label}): invalid identity NEVER reuses email-only stale tokens`);
    }

    // R13-10 & R14-07: Deterministic rendered quota-window cap (MAX_WINDOWS_PER_PROVIDER = 32), reserving ONLY
    // genuine base primary windows, retaining highest-utilization quotas, and preserving full-set warning summaries.
    {
        const manyWins = [{label: '5-hour', pct: 40}, {label: 'Weekly', pct: 55}];
        for (let k = 0; k < 9997; k++)
            manyWins.push({label: `Model ${k}`, pct: k % 70});
        manyWins.push({label: 'Hot Model', pct: 96});
        const uCap = usageModel({windows: manyWins});
        eq(uCap.windows.length, MAX_WINDOWS_PER_PROVIDER, 'R13-10: 10,000-window frame capped to MAX_WINDOWS_PER_PROVIDER (32)');
        eq(uCap.omittedWindows, 10000 - MAX_WINDOWS_PER_PROVIDER, 'R13-10: omittedWindows reports 9968 omitted windows');
        check(uCap.windows.some(w => w.label === '5-hour') && uCap.windows.some(w => w.label === 'Weekly'),
            'R13-10: primary 5-hour and Weekly windows preserved under cap');
        check(uCap.windows.some(w => w.label === 'Hot Model'),
            'R13-10: high-utilization (>=80%) window preserved under cap');
        const uCapComb = usageModel({windows: manyWins, omitted_windows: 50});
        eq(uCapComb.omittedWindows, 10000 - MAX_WINDOWS_PER_PROVIDER + 50,
            'R13-10: omittedWindows combines collector omitted_windows + JS cap overflow');

        // R14-07 Case 1: 33-window fixture where #33 is 100% (first 32 are 2%) -> 100% window retained + bad warning preserved!
        const w33 = Array.from({length: 32}, (_, idx) => ({label: `Model ${idx}`, pct: 2}));
        w33.push({label: 'Exhausted Model', pct: 100});
        const m33 = buildModel('claude', {
            account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
            usage: {account_email: 'a@example.com', windows: w33},
            workers: {
                server: {service_active: true, state: 'Connected', observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'verified', capacity_verified: true, capacity: '0/32', sessions: []},
                sessions: {total: 0, connected: 0, observation: 'verified'}, auto_connect: true,
            },
        });
        eq(m33.usage.windows.length, MAX_WINDOWS_PER_PROVIDER, 'R14-07: 33-window fixture capped to 32');
        eq(m33.usage.omittedWindows, 1, 'R14-07: 33-window fixture reports 1 omitted');
        check(m33.usage.windows.some(w => w.label === 'Exhausted Model' && w.pct === 100),
            'R14-07: 33rd window at 100% is RETAINED');
        eq(m33.level, 'bad', 'R14-07: 33rd window at 100% preserves bad severity');
        check(m33.summary.includes('Exhausted Model limit reached'),
            `R14-07: 33rd window preserves limit-reached warning summary: ${m33.summary}`);

        // R14-07 Case 2: 1,002-window fixture with `Weekly · Model ...` labels at 42% and late 99% windows!
        const w1002 = [{label: '5-hour', pct: 12}, {label: 'Weekly', pct: 20}];
        for (let k = 0; k < 998; k++)
            w1002.push({label: `Weekly · Model ${k}`, pct: 42});
        w1002.push({label: 'Weekly · Model HotA', pct: 99});
        w1002.push({label: 'Weekly · Model HotB', pct: 98});
        const m1002 = buildModel('claude', {
            account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
            usage: {account_email: 'a@example.com', windows: w1002},
            workers: {
                server: {service_active: true, state: 'Connected', observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'verified', capacity_verified: true, capacity: '0/32', sessions: []},
                sessions: {total: 0, connected: 0, observation: 'verified'}, auto_connect: true,
            },
        });
        eq(m1002.usage.windows.length, MAX_WINDOWS_PER_PROVIDER, 'R14-07: 1,002-window fixture capped to 32');
        eq(m1002.usage.windows[0].label, '5-hour', 'R14-07: base primary 5-hour presented first');
        eq(m1002.usage.windows[1].label, 'Weekly', 'R14-07: base primary Weekly presented second');
        eq(m1002.usage.windows[2].label, 'Weekly · Model HotA', 'R14-07: 99% sub-model window retained immediately after base primaries');
        eq(m1002.usage.windows[3].label, 'Weekly · Model HotB', 'R14-07: 98% sub-model window retained immediately after 99%');
        eq(m1002.level, 'bad', 'R14-07: 99% late window preserves bad severity');
        check(m1002.summary.includes('Weekly · Model HotA at 99%'),
            `R14-07: 99% late window preserved in summary: ${m1002.summary}`);

        // R15-07: Collector `highest_pct` acts as warning floor when omitted windows exceed the visible max!
        const w32Low = Array.from({length: 32}, (_, idx) => ({label: idx === 0 ? '5-hour' : `5-hour · M${idx}`, pct: 2}));
        const mOmitBad = buildModel('claude', {
            account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
            usage: {account_email: 'a@example.com', windows: w32Low, omitted_windows: 1, highest_pct: 100},
            workers: {
                server: {service_active: true, state: 'Connected', observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'verified', capacity_verified: true, capacity: '0/32', sessions: []},
                sessions: {total: 0, connected: 0, observation: 'verified'}, auto_connect: true,
            },
        });
        eq(mOmitBad.level, 'bad', 'R15-07: omitted window with highest_pct=100 raises severity to bad (never ok)');
        check(mOmitBad.summary.includes('Limit reached'), `R15-07: highest_pct=100 reports Limit reached: ${mOmitBad.summary}`);
        const mOmitWarn = buildModel('claude', {
            account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
            usage: {account_email: 'a@example.com', windows: w32Low, omitted_windows: 2, highest_pct: 85},
            workers: {
                server: {service_active: true, state: 'Connected', observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'verified', capacity_verified: true, capacity: '0/32', sessions: []},
                sessions: {total: 0, connected: 0, observation: 'verified'}, auto_connect: true,
            },
        });
        eq(mOmitWarn.level, 'warn', 'R15-07: omitted window with highest_pct=85 raises severity to warn');
        check(mOmitWarn.summary.includes('Near limit (85%)'), `R15-07: highest_pct=85 reports Near limit (85%): ${mOmitWarn.summary}`);
    }

    // R12-11: Monthly extra-usage fractional percentage consistency (99.5% -> 99%, >=100% overages preserved).
    eq(usageModel({windows: [], extra_usage: {pct: 99.5}}).extras[0].value, '99% of monthly',
        'R12-11: extra_usage 99.5% displays 99% of monthly (never premature 100%)');
    eq(usageModel({windows: [], extra_usage: {pct: 99.9}}).extras[0].value, '99% of monthly',
        'R12-11: extra_usage 99.9% displays 99% of monthly');
    eq(usageModel({windows: [], extra_usage: {pct: 100}}).extras[0].value, '100% of monthly',
        'R12-11: extra_usage 100% displays 100% of monthly');
    eq(usageModel({windows: [], extra_usage: {pct: 105.4}}).extras[0].value, '105% of monthly',
        'R12-11: extra_usage >=100% overage (105.4%) displays 105% of monthly');

    // R11-05: Defense-in-depth redaction on Gemini daemon instance_name.
    const gwPoisonInst = geminiWorkers({
        daemon: {
            service_active: true, state: 'Connected', observation: 'verified',
            instance_name: 'lab token=CANARY_HOST',
        },
        sessions: {total: 0, connected: 0, observation: 'verified'},
    });
    check(!gwPoisonInst.rows[0].detail.includes('CANARY_HOST'),
        `R11-05: Gemini instance_name redacts embedded credential: ${gwPoisonInst.rows[0].detail}`);
    eq(gwPoisonInst.rows[0].detail, 'Connected · lab token=[redacted]',
        'R11-05: Gemini instance_name keeps non-secret prefix with redacted credential');

    // R11-10: Fractional quotas 99.4%/99.5%/99.9%/100% display consistency & no "~<1m" projection.
    eq(displayPct(99.4), 99, 'R11-10: 99.4% displays 99');
    eq(displayPct(99.5), 99, 'R11-10: 99.5% caps at 99 (never 100 while unexhausted)');
    eq(displayPct(99.9), 99, 'R11-10: 99.9% caps at 99 (never 100 while unexhausted)');
    eq(displayPct(100), 100, 'R11-10: 100% displays 100');
    const nowT = 1700000000;
    const w999 = {label: '5-hour', pct: 99.9, resets_at: nowT + 3600};
    const p999 = paceInfo(w999, nowT);
    const pt999 = paceText(w999, p999);
    eq(pt999?.short, 'full in <1m', 'R11-10: sub-minute short projection omits tilde (never ~<1m)');
    eq(pt999?.text, 'At this pace: full in <1m', 'R11-10: sub-minute full projection text is clean');
    check(!`${pt999?.short ?? ''}`.includes('~<'), 'R11-10: never emits ~<1m');
    const m995 = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
        usage: {windows: [{label: '5-hour', pct: 99.5, resets_at: nowT + 3600}]},
        workers: {
            server: {service_active: true, state: 'Connected', observation: 'verified', capacity: '0/32', sessions: []},
            sessions: {total: 0, connected: 0, observation: 'verified'},
            auto_connect: true,
        },
    });
    check(m995.summary.includes('5-hour at 99%') && !m995.summary.includes('100%'),
        `R11-10: 99.5% banner summary shows 99% (never 100%): ${m995.summary}`);
    const m100 = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro', observation: 'verified'},
        usage: {windows: [{label: '5-hour', pct: 100, resets_at: nowT + 3600}]},
        workers: {
            server: {service_active: true, state: 'Connected', observation: 'verified', capacity: '0/32', sessions: []},
            sessions: {total: 0, connected: 0, observation: 'verified'},
            auto_connect: true,
        },
    });
    check(m100.summary.includes('5-hour limit reached'), `R11-10: 100% banner shows limit reached: ${m100.summary}`);
    eq(paceText({label: '5-hour', pct: 100, resets_at: nowT + 3600}, p999), null, 'R11-10: 100% suppresses pace projection');

    const idOnlyMatched = buildModel('codex', {
        account: idOnlyAcc,
        usage: {account_id: 'acct_id_only_01', windows: [{label: 'Weekly', pct: 15}]},
        tokens: {account_id: 'acct_id_only_01', today: 100, last_7_days: 700, lifetime: 5000},
        workers: {
            service: {running: true, observation: 'verified', relay: {status: 'connected', observation: 'verified'}},
            watchdog: {timer_active: true, observation: 'verified'},
            ssh: {active: true, observation: 'verified'},
            stray_servers: 0,
        },
    });
    eq(idOnlyMatched.usage.windows.length, 1, 'R8-03: matching usage.account_id accepted on ID-only Codex account');
    check(idOnlyMatched.tokens !== null, 'R8-03: matching tokens.account_id accepted on ID-only Codex account');

    // R8-08 / Neon R8-04: Provider-specific API-key empty-quota explanation copy.
    eq(apiKeyLimitsDetail('gemini'), 'Quota windows are only reported for Google account logins.', 'R8-08: Gemini API-key notice');
    eq(apiKeyLimitsDetail('codex'), 'Quota windows are only reported for ChatGPT account logins.', 'R8-08: Codex API-key notice');
    eq(apiKeyLimitsDetail('claude'), 'Quota windows are only reported for claude.ai account logins.', 'R8-08: Claude API-key notice');
    eq(apiKeyLimitsDetail('other'), 'Quota windows are only reported for account logins.', 'R8-08: fallback API-key notice');
}

{
    // R4-04: Active Connected + observation=unverified NEVER renders "Remote access healthy" across all 3 providers.
    const mClaudeUnvConn = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            server: {service_active: true, state: 'Connected', observation: 'unverified', capacity: '0/32', sessions: []},
            sessions: {total: 0, connected: 0},
            auto_connect: true,
        },
    });
    eq(mClaudeUnvConn.remote.rows[0].level, 'warn', 'R4-04: Claude Connected+unverified is warn');
    eq(mClaudeUnvConn.remote.rows[0].chip, 'Unknown', 'R4-04: Claude Connected+unverified chip is Unknown');
    check(mClaudeUnvConn.summary !== 'Remote access healthy', `R4-04: Claude Connected+unverified not healthy: ${mClaudeUnvConn.summary}`);

    const mGeminiUnvConn = buildModel('gemini', {
        account: {logged_in: true, email: 'a@example.com'},
        usage: {plan: 'pro', windows: [{label: '5-hour · Gemini', pct: 10}]},
        workers: {
            daemon: {service_active: true, state: 'Connected', observation: 'unverified', instance_name: 'devbox'},
            sessions: {total: 0, connected: 0},
        },
    });
    eq(mGeminiUnvConn.remote.rows[0].level, 'warn', 'R4-04: Gemini Connected+unverified is warn');
    eq(mGeminiUnvConn.remote.rows[0].chip, 'Unknown', 'R4-04: Gemini Connected+unverified chip is Unknown');
    check(mGeminiUnvConn.summary !== 'Remote access healthy', `R4-04: Gemini Connected+unverified not healthy: ${mGeminiUnvConn.summary}`);

    const mCodexUnvSvc = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            service: {running: true, observation: 'unverified', relay: {status: 'connected'}},
            watchdog: {timer_active: true},
            ssh: {active: true},
            stray_servers: 0,
        },
    });
    eq(mCodexUnvSvc.remote.rows[0].chip, 'Unknown', 'R4-04: Codex running+unverified service is Unknown');
    check(mCodexUnvSvc.summary !== 'Remote access healthy', 'R4-04: Codex running+unverified service not healthy');

    const mCodexUnvRelay = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            service: {running: true, relay: {status: 'connected', observation: 'unverified'}},
            watchdog: {timer_active: true},
            ssh: {active: true},
            stray_servers: 0,
        },
    });
    eq(mCodexUnvRelay.remote.rows[0].chip, 'Unknown', 'R4-04: Codex connected+unverified relay is Unknown');
    check(mCodexUnvRelay.summary !== 'Remote access healthy', 'R4-04: Codex connected+unverified relay not healthy');

    // R4-04: Missing service booleans NEVER emit Start/Turn on actions.
    const cwMissingBool = claudeWorkers({server: {}, sessions: {}, auto_connect: true});
    eq(cwMissingBool.rows[0].chip, 'Unknown', 'R4-04: missing Claude service_active is Unknown');
    eq(cwMissingBool.rows[0].action, undefined, 'R4-04: missing Claude service_active offers no Start');

    const xwMissingBool = codexWorkers({service: {}, watchdog: {}, ssh: {}, stray_servers: 0});
    eq(xwMissingBool.rows[0].chip, 'Unknown', 'R4-04: missing Codex running is Unknown');
    eq(xwMissingBool.rows[0].action, undefined, 'R4-04: missing Codex running offers no Start');
    eq(xwMissingBool.rows[1].chip, 'Unknown', 'R4-04: missing Codex timer_active is Unknown');
    eq(xwMissingBool.rows[1].action, undefined, 'R4-04: missing Codex timer_active offers no Turn on');
    eq(xwMissingBool.rows[2].chip, 'Unknown', 'R4-04: missing Codex ssh.active is Unknown');

    const gwMissingBool = geminiWorkers({daemon: {}, sessions: {}});
    eq(gwMissingBool.rows[0].chip, 'Unknown', 'R4-04: missing Gemini service_active is Unknown');
    eq(gwMissingBool.rows[0].action, undefined, 'R4-04: missing Gemini service_active offers no Start');

    // R4-04: Transitional systemd states (activating/deactivating/reloading) stay calm without Start buttons.
    const mClaudeActivating = buildModel('claude', {
        account: {logged_in: true, email: 'a@example.com', plan: 'pro'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        workers: {
            server: {service_active: false, service_state: 'activating', state: null, sessions: []},
            sessions: {total: 0, connected: 0},
            auto_connect: true,
        },
    });
    eq(mClaudeActivating.remote.rows[0].level, 'idle', 'R4-04: Claude activating is calm idle');
    eq(mClaudeActivating.remote.rows[0].chip, 'Starting…', 'R4-04: Claude activating chip is Starting…');
    eq(mClaudeActivating.remote.rows[0].action, undefined, 'R4-04: Claude activating offers no Start button');
    eq(mClaudeActivating.summary, 'Checking remote access…', 'R4-04: Claude activating banner is Checking remote access…');

    const xwTrans = codexWorkers({
        service: {running: false, service_state: 'deactivating'},
        watchdog: {timer_active: false, service_state: 'reloading'},
        ssh: {active: false, service_state: 'activating'},
        stray_servers: 0,
    });
    eq(xwTrans.rows[0].chip, 'Stopping…', 'R4-04: Codex deactivating shows Stopping…');
    eq(xwTrans.rows[0].action, undefined, 'R4-04: Codex deactivating offers no Start');
    eq(xwTrans.rows[1].chip, 'Reloading…', 'R4-04: Codex watchdog reloading shows Reloading…');
    eq(xwTrans.rows[1].action, undefined, 'R4-04: Codex watchdog reloading offers no Turn on');
    eq(xwTrans.rows[2].chip, 'Starting…', 'R4-04: Codex SSH activating shows Starting…');

    const gwTrans = geminiWorkers({
        daemon: {service_active: false, service_state: 'activating'},
        sessions: {total: 0, connected: 0},
    });
    eq(gwTrans.rows[0].chip, 'Starting…', 'R4-04: Gemini activating shows Starting…');
    eq(gwTrans.rows[0].action, undefined, 'R4-04: Gemini activating offers no Start');

    // R4-05 / Neon R4-01: Real collector Claude Reconnecting/Disconnected payload separates
    // connectivity_observation='verified' from occupancy_observation='unverified', capacity_verified=false.
    const cwRealReconn = claudeWorkers({
        server: {
            service_active: true, service_state: 'active', state: 'Reconnecting',
            capacity: '0/32', capacity_verified: false, sessions: [],
            observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'unverified',
        },
        sessions: {total: 0, connected: 0},
        auto_connect: true,
    });
    eq(cwRealReconn.rows[0].level, 'warn', 'R4-05: real-collector Claude Reconnecting renders warn');
    eq(cwRealReconn.rows[0].action?.id, 'claude-restart', 'R4-05: real-collector Claude Reconnecting exposes restart action');
    eq(cwRealReconn.rows[0].action?.label, 'Restart anyway', 'R4-05: real-collector Claude Reconnecting label is Restart anyway');
    eq(claudeRestartConfirmFor(cwRealReconn.rows[0].action?.serverSnapshot, false),
        'Capacity unverified · click again', 'R4-05: real-collector Claude Reconnecting STILL requires 2-step confirmation');

    const cwRealDisconn = claudeWorkers({
        server: {
            service_active: true, service_state: 'active', state: 'Disconnected',
            capacity: null, capacity_verified: false, sessions: [],
            observation: 'verified', connectivity_observation: 'verified', occupancy_observation: 'unverified',
        },
        sessions: {total: 0, connected: 0},
        auto_connect: true,
    });
    eq(cwRealDisconn.rows[0].level, 'bad', 'R4-05: real-collector Claude Disconnected renders bad');
    eq(cwRealDisconn.rows[0].action?.label, 'Restart server', 'R4-05: real-collector Claude Disconnected label is Restart server');
    eq(claudeRestartConfirmFor(cwRealDisconn.rows[0].action?.serverSnapshot, false),
        'Capacity unverified · click again', 'R4-05: real-collector Claude Disconnected requires 2-step confirmation');

    eq(claudeRestartConfirmFor({
        capacity: '0/32', capacity_verified: true, observation: 'verified', occupancy_observation: 'unverified', sessions: [],
    }, false), 'Capacity unverified · click again', 'R4-05: occupancy_observation=unverified overrides observation=verified');
    eq(claudeRestartConfirmFor({
        capacity: '0/32', capacity_verified: true, observation: 'verified', occupancy_observation: 'verified', sessions: [],
    }, false), null, 'R4-05: verified occupancy_observation + capacity_verified=true allows 1-click');
}

{
    // R3-04: Active Claude with null state / unverified observation NEVER offers Restart anyway.
    const cwNullUnv = claudeWorkers({
        server: {service_active: true, state: null, observation: 'unverified', capacity: null, sessions: []},
        sessions: {total: 0, connected: 0},
        auto_connect: true,
    });
    eq(cwNullUnv.rows[0].level, 'warn', 'R3-04: active Claude null-state/unverified is warn');
    eq(cwNullUnv.rows[0].chip, 'Unknown', 'R3-04: active Claude null-state/unverified chip is Unknown');
    eq(cwNullUnv.rows[0].action, undefined, 'R3-04: active Claude null-state/unverified offers NO Restart anyway');

    const cwReconnUnv = claudeWorkers({
        server: {service_active: true, state: 'Reconnecting', observation: 'unverified', capacity: '0/32', sessions: []},
        sessions: {total: 0, connected: 0},
        auto_connect: true,
    });
    eq(cwReconnUnv.rows[0].action, undefined, 'R3-04: Claude observation=unverified offers NO restart button');

    // R3-04: Failed daemon connection (observation=unavailable/unverified) is NEVER misclassified as stopped service.
    const xwFailedProbe = codexWorkers({
        service: {running: false, observation: 'unavailable'},
        watchdog: {timer_active: false, observation: 'unverified'},
        ssh: {active: false, observation: 'unavailable'},
        stray_servers: 0,
    });
    eq(xwFailedProbe.rows[0].chip, 'Unknown', 'R3-04: Codex failed probe is Unknown, not stopped');
    eq(xwFailedProbe.rows[0].action, undefined, 'R3-04: Codex failed probe offers no Start service button');
    eq(xwFailedProbe.rows[1].chip, 'Unknown', 'R3-04: Codex unverified watchdog is Unknown, not Off');
    eq(xwFailedProbe.rows[1].action, undefined, 'R3-04: Codex unverified watchdog offers no Turn on button');

    // R3-04: All-Checking Codex model aggregates as calm Checking remote access…, NEVER Remote access healthy.
    const mChecking = buildModel('codex', {
        account: {logged_in: true, email: 'a@example.com', plan: 'plus', type: 'chatgpt'},
        usage: {windows: [{label: 'Weekly', pct: 10}]},
        tokens: {today: 100, last_7_days: 700, lifetime: 5000},
        workers: {
            service: {running: null, observation: 'pending'},
            watchdog: {timer_active: null, observation: 'pending'},
            ssh: {active: null, observation: 'pending'},
            stray_servers: 0,
        },
    }, new Set(['codex.service', 'codex.watchdog', 'codex.ssh']));
    eq(mChecking.summary, 'Checking remote access…', 'R3-04: all-Checking rows produce Checking remote access… banner');
    eq(mChecking.level, 'idle', 'R3-04: all-Checking banner level is idle (not green ok)');

    // R2-CODE-1 & R2-13: Real collector-shaped Gemini Unknown/unverified payload never offers Restart anyway.
    const gwReal = geminiWorkers({
        daemon: {
            service_active: true, since: 1000, state: 'Unknown', instance_name: 'devbox',
            link: 'https://antigravity.google.com', drops_today: null, observation: 'unverified', journal_ok: true,
        },
        sessions: {total: 0, connected: 0},
    });
    eq(gwReal.rows[0].level, 'warn', 'collector Gemini Unknown/unverified is warn');
    eq(gwReal.rows[0].chip, 'Unknown', 'collector Gemini Unknown/unverified chip is Unknown');
    eq(gwReal.rows[0].detail, 'Status unknown · devbox', 'collector Gemini Unknown/unverified detail has no stray ellipsis');
    eq(gwReal.rows[0].action, undefined, 'collector Gemini Unknown/unverified offers no premature restart button');

    // Legacy null-state Gemini daemon stays safe too.
    const gw = geminiWorkers({daemon: {service_active: true, state: null, instance_name: 'devbox'}, sessions: {total: 0, connected: 0}});
    eq(gw.rows[0].level, 'warn', 'active Gemini daemon without state is warn, not ok');
    eq(gw.rows[0].chip, 'Unknown', 'active Gemini daemon without state shows Unknown chip');
    eq(gw.rows[0].action, undefined, 'active Gemini daemon without state offers no restart');

    // R2-CODE-2 & R2-13: Frame 1 slow systemctl observation=pending renders calm Checking… with zero buttons.
    const cwPend = claudeWorkers({
        server: {service_active: null, state: null, observation: 'pending', sessions: []},
        sessions: {total: 0, connected: 0, observation: 'pending'},
        auto_connect: true,
    }, new Set(['claude.server', 'claude.sessions']));
    eq(cwPend.rows[0].level, 'idle', 'pending Claude server is calm idle');
    eq(cwPend.rows[0].chip, 'Checking…', 'pending Claude server chip is Checking…');
    eq(cwPend.rows[0].action, undefined, 'pending Claude server offers no premature action');
    eq(cwPend.rows[1].chip, 'Checking…', 'pending Claude sessions chip is Checking…');

    const xwPend = codexWorkers({
        service: {running: true, since: 1000, relay: null},
        stray_servers: 0,
        watchdog: {timer_active: null, observation: 'pending'},
        ssh: {active: null, observation: 'pending'},
    }, new Set(['codex.relay', 'codex.watchdog', 'codex.ssh']));
    eq(xwPend.rows[0].level, 'idle', 'pending Codex relay is calm idle');
    eq(xwPend.rows[0].chip, 'Checking…', 'pending Codex relay chip is Checking…');
    eq(xwPend.rows[0].action, undefined, 'pending Codex relay offers no premature Restart service button');
    eq(xwPend.rows[1].level, 'idle', 'pending Codex watchdog is calm idle');
    eq(xwPend.rows[1].action, undefined, 'pending Codex watchdog offers no premature Turn on button');
    eq(xwPend.rows[2].level, 'idle', 'pending Codex SSH is calm idle');

    // Unverified/unknown Codex relay also offers no premature Restart service button.
    const xwUnkRelay = codexWorkers({
        service: {running: true, relay: {status: 'unknown', observation: 'unverified'}},
        stray_servers: 0,
        watchdog: {timer_active: true},
        ssh: {active: true},
    });
    eq(xwUnkRelay.rows[0].chip, 'Unknown', 'unverified Codex relay chip is Unknown');
    eq(xwUnkRelay.rows[0].action, undefined, 'unverified Codex relay offers no premature Restart service button');

    const gwPend = geminiWorkers({
        daemon: {service_active: null, state: null, observation: 'pending'},
        sessions: {total: 0, connected: 0},
    }, new Set(['gemini.daemon']));
    eq(gwPend.rows[0].level, 'idle', 'pending Gemini daemon is calm idle');
    eq(gwPend.rows[0].chip, 'Checking…', 'pending Gemini daemon chip is Checking…');
    eq(gwPend.rows[0].action, undefined, 'pending Gemini daemon offers no premature action');

    // Unreadable systemd disables remediation buttons across providers.
    const cw = claudeWorkers({server: {service_active: null, state: 'unreadable'}, sessions: {total: 0, connected: 0}, auto_connect: true});
    eq(cw.rows[0].chip, 'Unknown', 'unreadable Claude systemd shows Unknown');
    eq(cw.rows[0].action, undefined, 'unreadable Claude systemd offers no remediation button');

    const xw = codexWorkers({
        service: {running: null}, watchdog: {timer_active: null}, ssh: {active: null}, stray_servers: 0,
    });
    eq(xw.rows[0].chip, 'Unknown', 'unreadable Codex service shows Unknown');
    eq(xw.rows[0].action, undefined, 'unreadable Codex service offers no Start button');
    eq(xw.rows[1].chip, 'Unknown', 'unreadable Codex watchdog shows Unknown');
    eq(xw.rows[1].action, undefined, 'unreadable Codex watchdog offers no Turn on button');
    eq(xw.rows[2].chip, 'Unknown', 'unreadable Codex SSH shows Unknown');
}

// ---------- 4. Click-time Claude occupancy confirmation (AT-SEC-4, R2-02, R3-05, R5-04) ----------
eq(parseCapacity('0/32'), {used: 0, max: 32}, 'parseCapacity parses 0/32');
eq(parseCapacity('2/32'), {used: 2, max: 32}, 'parseCapacity parses 2/32');
eq(parseCapacity('Capacity: 0/32'), null, 'parseCapacity rejects unanchored string');
eq(parseCapacity('0/abc'), null, 'parseCapacity rejects malformed max');
eq(parseCapacity('0/0'), null, 'parseCapacity rejects 0/0');

eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, observation: 'verified', occupancy_observation: 'verified', sessions: []}, false),
    null, 'R5-04: fresh verified 0/32 with explicit occupancy_observation=verified allows one-click restart');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, observation: 'verified', sessions: []}, false),
    'Capacity unverified · click again', 'R5-04: generic observation=verified with MISSING occupancy_observation requires 2-step confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, observation: 'verified', occupancy_observation: null, sessions: []}, false),
    'Capacity unverified · click again', 'R5-04: generic observation=verified with NULL occupancy_observation requires 2-step confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, observation: 'ok', sessions: []}, false),
    'Capacity unverified · click again', 'R5-04: observation=ok without occupancy_observation=verified requires 2-step confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', sessions: []}, false), 'Capacity unverified · click again', 'R3-05: missing capacity_verified requires confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: null, observation: 'verified', occupancy_observation: 'verified', sessions: []}, false), 'Capacity unverified · click again', 'R3-05: null capacity_verified requires confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: 'true', observation: 'verified', occupancy_observation: 'verified', sessions: []}, false), 'Capacity unverified · click again', 'R3-05: string "true" capacity_verified requires confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: false, observation: 'verified', occupancy_observation: 'verified', sessions: []}, false), 'Capacity unverified · click again', 'R3-05: false capacity_verified requires confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, occupancy_observation: 'unverified', sessions: []}, false), 'Capacity unverified · click again', 'R3-05: unverified occupancy_observation requires confirmation');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, occupancy_observation: 'verified', sessions: null}, false), 'Capacity unverified · click again', 'R3-05: non-array sessions requires confirmation');
check(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, occupancy_observation: 'verified', sessions: []}, true) !== null, 'stale verified 0/32 requires confirmation');
eq(claudeRestartConfirmFor({capacity: '2/32', capacity_verified: true, occupancy_observation: 'verified', sessions: []}, false), 'Ends 2 sessions · click again', 'nonzero 2/32 names sessions');
eq(claudeRestartConfirmFor({capacity: '0/32', capacity_verified: true, occupancy_observation: 'verified', sessions: ['active-task']}, false), 'Ends 1 session · click again', 'listed session overrides 0/32');
check(claudeRestartConfirmFor({capacity: 'malformed', capacity_verified: true, occupancy_observation: 'verified', sessions: []}, false) !== null, 'malformed capacity requires confirmation');
check(claudeRestartConfirmFor({capacity: null, capacity_verified: true, occupancy_observation: 'verified', sessions: []}, false) !== null, 'missing capacity requires confirmation');

// ---------- 5. Safe Codex controls, dedicated stop-stray helper (R3-01), Claude hint split ----------
{
    const xwPayload = {
        service: {running: false, observation: 'verified', relay: {status: 'service not running', observation: 'verified'}},
        stray_servers: 1,
        watchdog: {timer_active: true, observation: 'verified', last_ok: false, last_message: 'failed'},
        ssh: {active: true, observation: 'verified'},
    };
    // Fail-closed when dedicated codex-remote-stop-stray helper is absent (default or false).
    const xwNoHelper = codexWorkers(xwPayload);
    const strayNoHelper = xwNoHelper.rows.find(r => /Stray/.test(r.name));
    eq(strayNoHelper?.action, undefined, 'R3-01: Fix now disabled when codex-remote-stop-stray helper is absent');
    check(/install\.sh/.test(strayNoHelper?.hint ?? ''), 'R3-01: missing helper shows install.sh guidance');

    const xwDown = codexWorkers(xwPayload, new Set(), {hasStopStrayHelper: true});
    const startAct = xwDown.rows.find(r => r.name === 'Background service')?.action;
    const fixAct = xwDown.rows.find(r => /Stray/.test(r.name))?.action;
    const checkAct = xwDown.rows.find(r => r.name === 'Watchdog')?.action;

    check(startAct.argv.includes('remote-control') && startAct.argv.includes('start'), 'Codex Start service runs non-destructive start');
    check(!startAct.argv.includes('codex-remote-control.service'), 'Codex Start service does not invoke mutating watchdog');
    check(fixAct.argv.some(a => a.endsWith('/codex-remote-stop-stray')) &&
        !fixAct.argv.some(a => a.includes('codex-remote-control-watchdog')) &&
        !fixAct.argv.includes('codex-remote-control.service'),
        'R3-01: Codex Fix now invokes ONLY dedicated codex-remote-stop-stray helper');
    check(typeof fixAct.confirm === 'string' && fixAct.confirm.length > 0, 'Codex Fix now requires confirmation');
    eq(checkAct.refreshOnly, true, 'Codex Check again is pure read-only observation');
    eq(startAct.busy, 'Starting Codex service…', 'Codex Start explicit busy text');
    eq(fixAct.busy, 'Stopping stray Codex server…', 'Codex Fix explicit busy text');
}

{
    const cw = claudeWorkers({
        server: {service_active: true, state: 'Reconnecting', observation: 'verified', connectivity_observation: 'verified', capacity: '2/32', sessions: ['a', 'b']},
        sessions: {total: 3, connected: 2, not_connected: ['api-refactor']},
        auto_connect: false,
    });
    const term = cw.rows.find(r => r.name === 'Terminal sessions');
    eq(term.detail, '2 of 3 on Remote Control', 'Terminal sessions count separated cleanly');
    eq(term.hint, 'Type /rc in the remaining terminal.', 'Actionable /rc hint on its own wrapped line');
    const srvAct = cw.rows.find(r => r.name === 'Phone & web sessions').action;
    eq(srvAct.busy, 'Restarting Claude server…', 'Claude restart explicit busy text');
    eq(srvAct.confirmKind, 'claude-restart', 'Claude restart uses click-time confirmation');
}

// ---------- 6. Rex model, explicit busy labels & confirmation policy (R6-08) ----------
{
    const rm = rexModel({
        installed: true, state: 'running', observation: 'verified', sessions: 1, terminals: 4,
        socket_usable: true, socket_active: true, enabled: 'socket',
        by_tool: {claude: 2, codex: 1, gemini: 1},
        tailscale: {configured: true, state: 'ready', https_url: 'https://rex.tail123.ts.net'},
    });
    const stopAct = rm.actions.find(a => a.id === 'rex-stop');
    const restartAct = rm.actions.find(a => a.id === 'rex-restart');
    eq(rm.observation, 'verified', 'R6-08: rexModel preserves observation field');
    eq(rm.verified, true, 'R6-08: rexModel sets verified=true only for observation=verified');
    eq(stopAct.busy, 'Stopping Rex…', 'Rex Stop explicit busy text');
    eq(restartAct.busy, 'Restarting Rex…', 'Rex Restart explicit busy text');
    check(rexConfirmFor(rm, stopAct, false)?.note.includes('2 Claude + 1 Codex + 1 Gemini'), 'Rex confirm names AI tools');

    const rmZero = rexModel({
        installed: true, state: 'running', observation: 'verified', sessions: 0, terminals: 0,
        socket_usable: true, socket_active: true, enabled: 'socket',
        by_tool: {claude: 0, codex: 0, gemini: 0},
        tailscale: {configured: false, state: 'off'},
    });
    const stopZero = rmZero.actions.find(a => a.id === 'rex-stop');
    const restartZero = rmZero.actions.find(a => a.id === 'rex-restart');
    eq(rexConfirmFor(rmZero, stopZero, false), null, 'fresh verified 0/0/0 Rex allows one-click Stop');
    eq(rexConfirmFor(rmZero, restartZero, false), null, 'fresh verified 0/0/0 Rex allows one-click Restart');
    check(rexConfirmFor(rmZero, stopZero, true)?.note.includes('outdated'), 'stale 0/0/0 Rex forces confirmation');

    // R6-08: Missing, 'unverified', or 'ok' observation on 0/0/0 running Rex MUST require 2-step confirmation.
    for (const [label, obs] of [['missing', undefined], ['unverified', 'unverified'], ['ok', 'ok']]) {
        const rmUnv = rexModel({
            installed: true, state: 'running', ...(obs !== undefined ? {observation: obs} : {}),
            sessions: 0, terminals: 0, socket_usable: true, socket_active: true, enabled: 'socket',
            by_tool: {claude: 0, codex: 0, gemini: 0},
            tailscale: {configured: false, state: 'off'},
        });
        eq(rmUnv.verified, false, `R6-08: ${label} Rex observation is not verified`);
        const sAct = rmUnv.actions.find(a => a.id === 'rex-stop');
        const rAct = rmUnv.actions.find(a => a.id === 'rex-restart');
        check(rexConfirmFor(rmUnv, sAct, false)?.note.includes('unverified'),
            `R6-08: ${label} observation forces Stop confirmation`);
        check(rexConfirmFor(rmUnv, rAct, false)?.note.includes('unverified'),
            `R6-08: ${label} observation forces Restart confirmation`);
    }

    const rmStopped = rexModel({installed: true, state: 'stopped', observation: 'verified', enabled: 'socket', socket_usable: true, socket_active: false});
    eq(rmStopped.actions[0].busy, 'Starting Rex…', 'Rex Start explicit busy text');
}

// ---------- 7. Structured history signatures & persisted daily totals (R2-08) ----------
{
    const h = serverHistory({service_active: true, since: 1000, drops_today: [{at: 2000, secs: 5}]});
    check(Array.isArray(h.sig), 'serverHistory.sig is a structured array (no double JSON.stringify)');
    const ch = codexHistory({running: true, since: 1000}, {events_today: {restarts: 1, relay_misses: 0, recent: []}});
    check(Array.isArray(ch.sig), 'codexHistory.sig is a structured array (no double JSON.stringify)');

    // R2-08: Persisted daily count & longest duration win over a truncated 200-item timeline array.
    const truncated = Array.from({length: 200}, (_, idx) => ({at: 2000 + idx, secs: 5}));
    const hFull = serverHistory({
        service_active: true, since: 1000,
        drops_today: truncated,
        drops_count_today: 201,
        longest_drop_sec_today: 420,
    });
    eq(hFull.count, 201, 'serverHistory prefers persisted drops_count_today (201 > 200)');
    check(hFull.text(5000).includes('201 drops today, longest 7m'), `serverHistory renders persisted count+longest: ${hFull.text(5000)}`);
}

// ---------- 8. Formatting & pool grouping sanity ----------
eq(fmtTokens(182000000), '182.0M', 'fmtTokens formats millions');
eq(fmtDuration(7500), '2h 5m', 'fmtDuration formats hours + mins');
const pools = geminiPoolGroups([
    {label: '5-hour · Gemini', pct: 22},
    {label: '5-hour · Claude & GPT', pct: 5},
]);
eq(pools?.map(p => p.key), ['gemini', 'partner'], 'geminiPoolGroups splits Gemini and partner pools');

// ---------- 9. Loader _uiModule() regex security contract ----------
{
    const re = /^(?:builds\/[0-9]{14}\/ui\.js|ui-[A-Za-z0-9_-]+\.js)$/;
    check(re.test('builds/20261212113000/ui.js'), 'loader regex accepts valid nested build');
    check(re.test('ui-20261212113000.js'), 'loader regex accepts legacy flat build');
    for (const bad of ['../ui.js', 'builds/../../ui.js', 'builds/123/ui.js', 'ui-a..b.js', 'builds/20261212113000/evil.js']) {
        check(!re.test(bad), `loader regex rejects ${bad}`);
    }
}

// ---------- 10. Cache path resolution & ownership/symlink snapshot guards (R2-10) ----------
{
    const savedNoCache = GLib.getenv('AGENT_USAGE_NO_CACHE');
    const savedCacheDir = GLib.getenv('AGENT_USAGE_CACHE_DIR');
    const savedXdg = GLib.getenv('XDG_CACHE_HOME');
    const restoreEnv = (k, v) => (v === null ? GLib.unsetenv(k) : GLib.setenv(k, v, true));
    try {
        GLib.unsetenv('AGENT_USAGE_NO_CACHE');
        GLib.setenv('AGENT_USAGE_CACHE_DIR', '', true);
        eq(resolveSnapshotPath(), null, 'empty AGENT_USAGE_CACHE_DIR disables disk snapshot caching');
        GLib.setenv('AGENT_USAGE_CACHE_DIR', 'relative/dir', true);
        eq(resolveSnapshotPath(), null, 'relative AGENT_USAGE_CACHE_DIR rejected');
        GLib.setenv('AGENT_USAGE_CACHE_DIR', '/tmp/au-custom-cache', true);
        eq(resolveSnapshotPath(), '/tmp/au-custom-cache/last-snapshot.json', 'absolute AGENT_USAGE_CACHE_DIR honored');
        GLib.setenv('AGENT_USAGE_NO_CACHE', '1', true);
        eq(resolveSnapshotPath(), null, 'AGENT_USAGE_NO_CACHE=1 disables disk snapshot caching');
        GLib.unsetenv('AGENT_USAGE_NO_CACHE');
        GLib.unsetenv('AGENT_USAGE_CACHE_DIR');
        GLib.setenv('XDG_CACHE_HOME', '/tmp/au-xdg-cache', true);
        eq(resolveSnapshotPath(), '/tmp/au-xdg-cache/agent-usage/last-snapshot.json', 'absolute XDG_CACHE_HOME honored');
    } finally {
        restoreEnv('AGENT_USAGE_NO_CACHE', savedNoCache);
        restoreEnv('AGENT_USAGE_CACHE_DIR', savedCacheDir);
        restoreEnv('XDG_CACHE_HOME', savedXdg);
    }

    const loadSync = path => {
        const loop = new GLib.MainLoop(null, false);
        let result;
        loadSnapshot(path, new Gio.Cancellable(), data => {
            result = data;
            loop.quit();
        });
        loop.run();
        return result;
    };

    const tmpRoot = GLib.dir_make_tmp('au-unit-snap-XXXXXX');
    try {
        const privDir = GLib.build_filenamev([tmpRoot, 'priv']);
        GLib.mkdir_with_parents(privDir, 0o700);
        const snap = GLib.build_filenamev([privDir, 'last-snapshot.json']);
        GLib.file_set_contents(snap, JSON.stringify({ok: true}));
        Gio.File.new_for_path(snap).set_attribute_uint32('unix::mode', 0o600, Gio.FileQueryInfoFlags.NONE, null);
        eq(loadSync(snap), {ok: true}, 'loadSnapshot accepts private owned 0700 dir + 0600 file');

        // Symlinked cache directory rejected
        const linkDir = GLib.build_filenamev([tmpRoot, 'linkdir']);
        Gio.File.new_for_path(linkDir).make_symbolic_link(privDir, null);
        eq(loadSync(GLib.build_filenamev([linkDir, 'last-snapshot.json'])), null, 'loadSnapshot rejects symlinked parent dir');

        // Symlinked snapshot file rejected
        const linkFile = GLib.build_filenamev([privDir, 'link.json']);
        Gio.File.new_for_path(linkFile).make_symbolic_link(snap, null);
        eq(loadSync(linkFile), null, 'loadSnapshot rejects symlinked snapshot file');

        // Group/world-writable directory rejected
        const looseDir = GLib.build_filenamev([tmpRoot, 'loose']);
        GLib.mkdir_with_parents(looseDir, 0o700);
        Gio.File.new_for_path(looseDir).set_attribute_uint32('unix::mode', 0o777, Gio.FileQueryInfoFlags.NONE, null);
        const looseSnap = GLib.build_filenamev([looseDir, 'last-snapshot.json']);
        GLib.file_set_contents(looseSnap, JSON.stringify({ok: true}));
        eq(loadSync(looseSnap), null, 'loadSnapshot rejects world-writable parent dir');

        // Foreign-owned directory (/tmp when non-root) rejected
        if (Gio.Credentials.new().get_unix_user() !== 0) {
            const foreignSnap = GLib.build_filenamev(['/tmp', `au-foreign-${GLib.uuid_string_random().slice(0, 8)}.json`]);
            GLib.file_set_contents(foreignSnap, JSON.stringify({ok: true}));
            try {
                eq(loadSync(foreignSnap), null, 'loadSnapshot rejects foreign-owned parent dir (/tmp)');
            } finally {
                GLib.unlink(foreignSnap);
            }
        }
    } finally {
        const rmrf = dir => {
            const f = Gio.File.new_for_path(dir);
            const en = f.enumerate_children('standard::name,standard::type,standard::is-symlink',
                Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null);
            let info;
            while ((info = en.next_file(null)) !== null) {
                const p = GLib.build_filenamev([dir, info.get_name()]);
                if (!info.get_is_symlink() && info.get_file_type() === Gio.FileType.DIRECTORY)
                    rmrf(p);
                else
                    GLib.unlink(p);
            }
            GLib.rmdir(dir);
        };
        rmrf(tmpRoot);
    }
}

// ---------- 11. ActionRunner fail-closed without setsid & trusted path resolution (R4-08) ----------
{
    const detected = resolveSetsidBin();
    check(detected === '/usr/bin/setsid' || detected === '/bin/setsid',
        `R4-08: resolveSetsidBin prefers trusted absolute path (got ${detected})`);

    const marker = GLib.build_filenamev([GLib.get_tmp_dir(), `au-r408-nosetsid-${GLib.uuid_string_random().slice(0, 8)}`]);
    if (GLib.file_test(marker, GLib.FileTest.EXISTS))
        GLib.unlink(marker);
    const runner = new ActionRunner({resolveSetsid: () => null});
    let res = null;
    const loop = new GLib.MainLoop(null, false);
    runner.runSteps([['sh', '-c', `touch ${marker}`]], {
        timeoutMs: 2000,
        onComplete: r => {
            res = r;
            loop.quit();
        },
    });
    if (!res)
        loop.run();
    eq(res?.ok, false, 'R4-08: missing setsid fails closed (ok=false)');
    eq(res?.timedOut, false, 'R4-08: missing setsid does not report timeout');
    check(/setsid process-group launcher unavailable/.test(res?.err ?? ''),
        `R4-08: missing setsid returns explicit error (got ${res?.err})`);
    check(!GLib.file_test(marker, GLib.FileTest.EXISTS), 'R4-08: missing setsid never spawns unprotected child');

    // R4-01: ActionRunner redacts full multiline stderr BEFORE picking the final display line.
    const liveRunner = new ActionRunner();
    let multiRes = null;
    const loop2 = new GLib.MainLoop(null, false);
    liveRunner.runSteps([['sh', '-c', 'printf "{\\n  \\"password\\":\\n    \\"CANARY_ACTION_MULTI\\"\\n}\\n" >&2; exit 1']], {
        timeoutMs: 3000,
        onComplete: r => {
            multiRes = r;
            loop2.quit();
        },
    });
    if (!multiRes)
        loop2.run();
    eq(multiRes?.ok, false, 'R4-01: ActionRunner multiline stderr failure reports ok=false');
    check(!`${multiRes?.err ?? ''}`.includes('CANARY_ACTION_MULTI'),
        `R4-01: ActionRunner redacts multiline JSON password before picking last line (got ${multiRes?.err})`);

    // R5-01: ActionRunner 16 KiB truncation boundary safety with JSON password crossing byte 16,384.
    let truncRes = null;
    const loop3 = new GLib.MainLoop(null, false);
    liveRunner.runSteps([['sh', '-c',
        'python3 -c \'import sys; sys.stderr.write("x"*16370 + "\\"password\\":\\"CANARY_16K_CROSS_BOUNDARY_SECRET\\"\\n")\' ; exit 1']], {
        timeoutMs: 3000,
        onComplete: r => {
            truncRes = r;
            loop3.quit();
        },
    });
    if (!truncRes)
        loop3.run();
    eq(truncRes?.ok, false, 'R5-01: 16 KiB crossing failure reports ok=false');
    check(!`${truncRes?.err ?? ''}`.includes('CANARY_16K') && !`${truncRes?.err ?? ''}`.includes('CANARY'),
        `R5-01: 16 KiB crossing password never leaks (got ${truncRes?.err})`);
    eq(truncRes?.err, 'Command failed (output truncated).',
        'R6-01: 16 KiB sensitive truncated capture returns exact generic message');

    // R6-01: ActionRunner end-to-end escaped unterminated quote & canonical {"key":"..."} redaction.
    let escRes = null;
    const loopEsc = new GLib.MainLoop(null, false);
    liveRunner.runSteps([['sh', '-c', 'printf \'%s\\n\' \'{"password":"ignored\\"CANARY_ACTION_TAIL\' >&2; exit 1']], {
        timeoutMs: 3000,
        onComplete: r => {
            escRes = r;
            loopEsc.quit();
        },
    });
    if (!escRes)
        loopEsc.run();
    eq(escRes?.ok, false, 'R6-01: ActionRunner escaped unterminated quote reports ok=false');
    check(!`${escRes?.err ?? ''}`.includes('CANARY_ACTION_TAIL'),
        `R6-01: ActionRunner scrubs escaped unterminated quote suffix (got ${escRes?.err})`);

    let keyRes = null;
    const loopKey = new GLib.MainLoop(null, false);
    liveRunner.runSteps([['sh', '-c', 'printf \'%s\\n\' \'{"key":"CANARY_ACTION_KEY"}\' >&2; exit 1']], {
        timeoutMs: 3000,
        onComplete: r => {
            keyRes = r;
            loopKey.quit();
        },
    });
    if (!keyRes)
        loopKey.run();
    eq(keyRes?.ok, false, 'R6-01: ActionRunner canonical key JSON reports ok=false');
    check(!`${keyRes?.err ?? ''}`.includes('CANARY_ACTION_KEY'),
        `R6-01: ActionRunner scrubs {"key":"..."} (got ${keyRes?.err})`);

    // R16-02 / Neon R16-01: ActionRunner handles 16 KiB repeated right-spaced `a= ` stderr without stack overflow
    // AND guarantees single-invocation onComplete + active=false even when redaction throws!
    let chainRes = null;
    let chainCalls = 0;
    const loopChain = new GLib.MainLoop(null, false);
    liveRunner.runSteps([['sh', '-c',
        'python3 -c \'import sys; sys.stderr.write("password: " + "a= "*5400 + "\\n")\'; exit 1']], {
        timeoutMs: 4000,
        onComplete: r => {
            chainCalls++;
            chainRes = r;
            loopChain.quit();
        },
    });
    if (!chainRes)
        loopChain.run();
    eq(chainCalls, 1, 'R16-02: ActionRunner invokes onComplete exactly once on 16 KiB a= chain stderr');
    eq(chainRes?.ok, false, 'R16-02: ActionRunner 16 KiB a= chain failure reports ok=false');
    eq(liveRunner.active, false, 'R16-02: ActionRunner resets active=false after 16 KiB a= chain');

    let cliRes = null;
    const loopCli = new GLib.MainLoop(null, false);
    liveRunner.runSteps([['sh', '-c', 'printf \'%s\\n\' \'err --token "CANARY_ACTION_CLI" --verbose\' >&2; exit 1']], {
        timeoutMs: 3000,
        onComplete: r => {
            cliRes = r;
            loopCli.quit();
        },
    });
    if (!cliRes)
        loopCli.run();
    eq(cliRes?.ok, false, 'R17-03: ActionRunner CLI flag stderr reports ok=false');
    check(!`${cliRes?.err ?? ''}`.includes('CANARY_ACTION_CLI') && `${cliRes?.err ?? ''}`.includes('--verbose'),
        `R17-03: ActionRunner redacts space-separated --token and keeps --verbose (got ${cliRes?.err})`);

    const throwRunner = new ActionRunner({
        redactError: () => {
            throw new Error('synthetic redactor failure');
        },
    });
    let throwRes = null;
    let throwCalls = 0;
    const loopThrow = new GLib.MainLoop(null, false);
    throwRunner.runSteps([['sh', '-c', 'echo "raw failure" >&2; exit 1']], {
        timeoutMs: 3000,
        onComplete: r => {
            throwCalls++;
            throwRes = r;
            loopThrow.quit();
        },
    });
    if (!throwRes)
        loopThrow.run();
    eq(throwCalls, 1, 'Neon R16-01: ActionRunner invokes onComplete exactly once even if redaction throws');
    eq(throwRes?.ok, false, 'Neon R16-01: ActionRunner reports ok=false when redaction throws');
    eq(throwRes?.err, 'Command failed (output unavailable).',
        'Neon R16-01: ActionRunner returns safe generic error string when redaction throws');
    eq(throwRunner.active, false, 'Neon R16-01: ActionRunner clears active=false when redaction throws');

    // R5-08: Strict trusted-only resolution for setsid & kill — NEVER fall back to untrusted PATH executables.
    const fakeBinDir = GLib.dir_make_tmp('au-r508-path-XXXXXX');
    const savedPath = GLib.getenv('PATH');
    try {
        for (const name of ['setsid', 'kill']) {
            const p = GLib.build_filenamev([fakeBinDir, name]);
            GLib.file_set_contents(p, '#!/bin/sh\nexit 0\n');
            Gio.File.new_for_path(p).set_attribute_uint32('unix::mode', 0o755, Gio.FileQueryInfoFlags.NONE, null);
        }
        GLib.setenv('PATH', `${fakeBinDir}:${savedPath ?? '/usr/bin:/bin'}`, true);
        eq(resolveSetsidBin(['/nonexistent/trusted/setsid']), null, 'R5-08: resolveSetsidBin never falls back to PATH');
        eq(resolveKillBin(['/nonexistent/trusted/kill']), null, 'R5-08: resolveKillBin never falls back to PATH');

        const killMarker = GLib.build_filenamev([fakeBinDir, 'should-not-run']);
        const noKillRunner = new ActionRunner({resolveKill: () => null});
        let killRes = null;
        const loop4 = new GLib.MainLoop(null, false);
        noKillRunner.runSteps([['sh', '-c', `touch ${killMarker}`]], {
            timeoutMs: 2000,
            onComplete: r => {
                killRes = r;
                loop4.quit();
            },
        });
        if (!killRes)
            loop4.run();
        eq(killRes?.ok, false, 'R5-08: missing trusted kill fails closed');
        check(/trusted kill utility unavailable/.test(killRes?.err ?? ''),
            `R5-08: missing trusted kill returns explicit error (got ${killRes?.err})`);
        check(!GLib.file_test(killMarker, GLib.FileTest.EXISTS), 'R5-08: missing trusted kill spawns zero children');
    } finally {
        if (savedPath === null)
            GLib.unsetenv('PATH');
        else
            GLib.setenv('PATH', savedPath, true);
        for (const name of ['setsid', 'kill', 'should-not-run']) {
            const p = GLib.build_filenamev([fakeBinDir, name]);
            if (GLib.file_test(p, GLib.FileTest.EXISTS))
                GLib.unlink(p);
        }
        GLib.rmdir(fakeBinDir);
    }
}

print(`ui-unit: ${passed} passed, ${failed} failed`);
if (failed > 0)
    imports.system.exit(1);
