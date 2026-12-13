// Strictly linear O(N), 100% NON-RECURSIVE bounded assignment-key probing & HTTP/API auth-scheme scanning (R12-01..R16-02).
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import {
    AUTH_SCHEMES, MULTI_WORD_SCHEMES, isAuthKey, isHorizWs, isKeyChar, isSecretKey, isWs,
    scanBalancedEnd, scanEscapedQuotedEnd, scanQuotedEnd,
} from './redactVocab.js';

const SINGLE_TOKEN_SCHEMES = new Set(['bearer', 'basic']);

// R14-01 (c102, c103, c105): Match Rust is_closing_outer_json_quote 1:1 so JSON-embedded values
// stop cleanly before the closing outer JSON quote without swallowing sibling fields like `"ok":"yes"`.
export function isClosingOuterJsonQuote(text, pos) {
    return text[pos] === '"' && (pos + 1 >= text.length || ',}]\r\n'.includes(text[pos + 1]));
}

// R16-02 / Neon R16-01: Strictly NON-RECURSIVE O(1) assignment-key probe (matches Rust probe_assignment_key_at 1:1).
// NEVER calls itself — eliminates unbounded recursion & O(N^2) stalls on repeated `a= ` chains.
export function probeAssignmentKeyAt(text, pos) {
    const n = text.length;
    if (pos >= n)
        return null;
    const ch = text[pos];
    if (ch === '"' || ch === "'") {
        let k = pos + 1;
        const limit = Math.min(n, pos + 65);
        while (k < limit && isKeyChar(text[k]))
            k++;
        if (k <= pos + 1 || k >= n || text[k] !== ch)
            return null;
        let sep = k + 1;
        while (sep < n && isHorizWs(text[sep]))
            sep++;
        if (sep >= n || (text[sep] !== ':' && text[sep] !== '='))
            return null;
        const key = text.slice(pos + 1, k);
        return {key, secret: isSecretKey(key), sep, quoted: true};
    }
    const cc0 = ch.charCodeAt(0);
    const isAlpha = (cc0 >= 65 && cc0 <= 90) || (cc0 >= 97 && cc0 <= 122);
    if (!isAlpha && ch !== '-' && ch !== '_')
        return null;
    let k = pos + 1;
    const limit = Math.min(n, pos + 64);
    while (k < limit && isKeyChar(text[k]))
        k++;
    if (k < n && isKeyChar(text[k]))
        return null;
    const key = text.slice(pos, k);
    const secret = isSecretKey(key);
    if (!isAlpha && !secret)
        return null;
    let sep = k;
    while (sep < n && isHorizWs(text[sep]))
        sep++;
    if (sep >= n || (text[sep] !== ':' && text[sep] !== '='))
        return null;
    if (text[sep] === ':')
        return {key, secret, sep, quoted: false};
    if (sep > k)
        return {key, secret, sep, quoted: false};
    const after = sep + 1;
    if (after >= n)
        return null;
    if (isHorizWs(text[after])) {
        // Unspaced-left, spaced-right `key= val`: ONLY match known secret keys followed by a non-delimiter value
        // (c67, c71, c114) — NEVER match non-secret Base64 `Q0FOQVJZX1RFU1Q= "expired"` (c124) or `a= ` chains!
        if (!secret)
            return null;
        let v = after;
        while (v < n && isHorizWs(text[v]))
            v++;
        if (v < n && !'\r\n,;)]}'.includes(text[v]))
            return {key, secret, sep, quoted: false};
        return null;
    }
    // Reject Base64 padding `abc=` / `abc==` / `abc=.` / `abc=)`: require a non-`=` non-punctuation char.
    if ('=\r\n.!?,;)]}'.includes(text[after]))
        return null;
    return {key, secret, sep, quoted: false};
}

// R16-01 & Neon R16-02: Auth-parameter probe used ONLY for non-Bearer/Basic schemes in scanAuthSchemeValueEnd.
// Calls non-recursive probeAssignmentKeyAt() ONLY when whitespace followed `=` (`vStart > eqPos + 1`),
// so unspaced params (`id=urn:X`, `id=a=X`, `id="X":extra`, `id=password="X"`, c125-c132) NEVER get rejected
// while spaced padded tokens (`Token Q0FOQVJZX1RFU1Q= host=prod-box`, c112-c117) stop cleanly before the next key.
function probeAuthParamAt(text, pos) {
    const n = text.length;
    if (pos >= n)
        return null;
    const cc0 = text.charCodeAt(pos);
    if (!((cc0 >= 65 && cc0 <= 90) || (cc0 >= 97 && cc0 <= 122)))
        return null;
    let k = pos + 1;
    const limit = Math.min(n, pos + 64);
    while (k < limit && isKeyChar(text[k]))
        k++;
    if (k < n && isKeyChar(text[k]))
        return null;
    let eqPos = k;
    while (eqPos < n && isHorizWs(text[eqPos]))
        eqPos++;
    if (eqPos >= n || text[eqPos] !== '=')
        return null;
    let vStart = eqPos + 1;
    while (vStart < n && isHorizWs(text[vStart]))
        vStart++;
    if (vStart >= n || text[vStart] === '\r' || text[vStart] === '\n' || ',}];'.includes(text[vStart]) ||
        isClosingOuterJsonQuote(text, vStart))
        return null;
    // R17-01 (c139 vs c59): Reject `=`, closers, or sentence-ending `.`/`!`/`?` before ws/EOF/delims (not `.opaque`).
    if (eqPos === k && vStart === eqPos + 1) {
        const vc = text[vStart];
        if ('=),;]}\r\n'.includes(vc))
            return null;
        if ('.!?'.includes(vc) && (vStart + 1 >= n || isWs(text[vStart + 1]) || ',;)]}'.includes(text[vStart + 1])))
            return null;
    }
    const key = text.slice(pos, k);
    let hasCommaAfterNext = false;
    if (vStart > eqPos + 1) {
        const nextP = probeAssignmentKeyAt(text, vStart);
        if (nextP) {
            let nextValStart = nextP.sep + 1;
            while (nextValStart < n && isHorizWs(text[nextValStart]))
                nextValStart++;
            let afterN = scanAuthParamValueToken(text, nextValStart);
            while (afterN < n && isHorizWs(text[afterN]))
                afterN++;
            hasCommaAfterNext = afterN < n && text[afterN] === ',';
            // R19-01 (c155 vs c117) & Neon R19-01 (c156, c157): Canonical RFC 4648 single-`=` Base64
            // check (>=15 chars, (len+1)%4===0, last char low 2 bits zero, >=1 digit/+/); keep comma-chained params.
            if (!hasCommaAfterNext) {
                const plausibleB64 = eqPos === k && key.length >= 15 && (key.length + 1) % 4 === 0 &&
                    /^[A-Za-z0-9+/]+$/.test(key) && /[0-9+/]/.test(key) &&
                    'AEIMQUYcgkosw048'.includes(key[key.length - 1]);
                if (nextP.secret || plausibleB64)
                    return null;
            }
        }
    }
    return {key, secret: isSecretKey(key), eqPos, vStart, hasComma: hasCommaAfterNext};
}

function isCliFlagTokenAt(text, pos, allowShort = true) {
    if (pos >= text.length || text[pos] !== '-' || pos + 1 >= text.length)
        return false;
    if (text[pos + 1] === '-')
        return true;
    if (!allowShort)
        return false;
    const nc = text.charCodeAt(pos + 1);
    return (nc >= 65 && nc <= 90) || (nc >= 97 && nc <= 122);
}

// R19-03/R19-04/Neon R19-02 (c158-c163): Unified non-recursive shell CLI argument token scanner handling
// balanced `[...]`/`{...}` + attached suffix, leading/embedded commas, `\ ` escapes, and attached quotes.
function scanCliArgTokenEnd(text, start) {
    const n = text.length;
    let j = start;
    while (j < n && !isWs(text[j]) && !';})]'.includes(text[j]) && !isClosingOuterJsonQuote(text, j)) {
        if (text[j] === '[' || text[j] === '{') {
            j = scanBalancedEnd(text, j);
            continue;
        }
        if (text[j] === '\\' && j + 1 < n) {
            if (text[j + 1] === '"' || text[j + 1] === "'") {
                j = scanEscapedQuotedEnd(text, j);
                continue;
            }
            if (text[j + 1] === '\r' || text[j + 1] === '\n')
                break;
            j += 2;
            continue;
        }
        if (text[j] === '"' || text[j] === "'") {
            j = scanQuotedEnd(text, j);
            continue;
        }
        j++;
    }
    return j;
}

// Consume one complete auth parameter value (handling attached quotes/escaped-quotes like `id="CANARY_Q":extra`
// c131 and `id=password="CANARY_PW"` c132 while stopping on whitespace, comma, or closing outer JSON quote).
function scanAuthParamValueToken(text, start) {
    const n = text.length;
    let j = start;
    while (j < n && !isWs(text[j]) && !',}];`'.includes(text[j]) && !isClosingOuterJsonQuote(text, j)) {
        if (text[j] === '\\' && j + 1 < n && (text[j + 1] === '"' || text[j + 1] === "'")) {
            j = scanEscapedQuotedEnd(text, j);
            continue;
        }
        if (text[j] === '"' || text[j] === "'") {
            j = scanQuotedEnd(text, j);
            continue;
        }
        j++;
    }
    return j;
}

// R19-05 (c164): Stop parameterized auth before unquoted CLI options (`--verbose`, `-v`) when isCliFlag is true.
function scanParameterizedAuthEnd(text, start, isCliFlag = false) {
    const n = text.length;
    let j = start;
    while (j < n && text[j] !== '\r' && text[j] !== '\n' && text[j] !== '}' && text[j] !== ']') {
        if (isCliFlag && isHorizWs(text[j])) {
            let k = j;
            while (k < n && isHorizWs(text[k]))
                k++;
            if (k < n && isCliFlagTokenAt(text, k, true))
                return j;
            j = k;
            continue;
        }
        if (text[j] === '\\' && j + 1 < n && (text[j + 1] === '"' || text[j + 1] === "'")) {
            j = scanEscapedQuotedEnd(text, j);
            continue;
        }
        if (isClosingOuterJsonQuote(text, j))
            break;
        if (text[j] === '"' || text[j] === "'") {
            j = scanQuotedEnd(text, j);
            continue;
        }
        j++;
    }
    return j;
}

export function scanAuthSchemeValueEnd(text, keyLow, firstTok, tokEnd, isCliFlag = false) {
    const n = text.length;
    const schemeLow = firstTok.toLowerCase();
    const isAuth = isAuthKey(keyLow);
    const isKnownScheme = AUTH_SCHEMES.has(schemeLow);
    if (!isAuth && !isKnownScheme)
        return tokEnd;
    let ns = tokEnd;
    while (ns < n && isHorizWs(text[ns]))
        ns++;
    const leadStops = isCliFlag ? '}];' : ',}];';
    if (ns === tokEnd || ns >= n || text[ns] === '\r' || text[ns] === '\n' || leadStops.includes(text[ns]) ||
        isClosingOuterJsonQuote(text, ns))
        return tokEnd;
    // Neon R18-01 & Astra R18-02 (c148): Never consume a subsequent CLI flag (`--token` / `-v`) as an auth credential.
    if (isCliFlagTokenAt(text, ns, isCliFlag))
        return tokEnd;
    if (MULTI_WORD_SCHEMES.has(schemeLow))
        return scanParameterizedAuthEnd(text, ns, isCliFlag);

    if (SINGLE_TOKEN_SCHEMES.has(schemeLow)) {
        if (probeAssignmentKeyAt(text, ns))
            return tokEnd;
    } else {
        const param = probeAuthParamAt(text, ns);
        if (param) {
            if (param.hasComma)
                return scanParameterizedAuthEnd(text, ns, isCliFlag);
            const ve = scanAuthParamValueToken(text, param.vStart);
            let afterVal = ve;
            while (afterVal < n && isHorizWs(text[afterVal]))
                afterVal++;
            if (afterVal < n && text[afterVal] === ',')
                return scanParameterizedAuthEnd(text, ns, isCliFlag);
            return ve;
        }
        const assign = probeAssignmentKeyAt(text, ns);
        if (assign && assign.secret)
            return tokEnd;
    }

    if (isCliFlag)
        return scanCliArgTokenEnd(text, ns);
    if (text[ns] === '"' || text[ns] === "'")
        return scanQuotedEnd(text, ns);
    if (text[ns] === '\\' && ns + 1 < n && (text[ns + 1] === '"' || text[ns + 1] === "'"))
        return scanEscapedQuotedEnd(text, ns);
    let ve = ns;
    while (ve < n && !isWs(text[ve]) && !',}];"\'`'.includes(text[ve]) && !isClosingOuterJsonQuote(text, ve))
        ve++;
    return ve;
}

// R17-03..R19-05 (c141-c143, c148-c154, c158-c164): Scan complete CLI argument value (both `--flag value`
// and `--flag=value`) via unified scanCliArgTokenEnd + unconditional auth-scheme consumption.
export function scanCliFlagValueEnd(text, keyLow, vs, allowFlagValue = false) {
    const n = text.length;
    if (vs >= n)
        return -1;
    const vc = text[vs];
    if (vc === '\r' || vc === '\n' || ';})]'.includes(vc) || isClosingOuterJsonQuote(text, vs))
        return -1;
    if (!allowFlagValue && isCliFlagTokenAt(text, vs, true))
        return -1;
    const ve = scanCliArgTokenEnd(text, vs);
    if (ve <= vs)
        return -1;
    const authEnd = scanAuthSchemeValueEnd(text, keyLow, text.slice(vs, ve), ve, true);
    return authEnd > ve ? authEnd : ve;
}
