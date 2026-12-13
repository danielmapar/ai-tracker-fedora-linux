// Strictly linear O(N) structured secret-value scanners: YAML block/plain/comment continuations,
// RFC 7230 folded headers, local flow delimiter depth, and O(1) target-line caches (R8-01..R15-04).
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import {isClosingOuterJsonQuote, probeAssignmentKeyAt, scanAuthSchemeValueEnd} from './redactAuth.js';
import {
    HEADER_KEY_SET, isHorizWs, isKeyChar, isWs, scanBalancedEnd, scanEscapedQuotedEnd, scanQuotedEnd,
} from './redactVocab.js';

// Jump past a contiguous run of blank lines and `#`-comment-only lines starting at newline `nlPos`,
// caching `[skipRunStart, skipRunEnd)` in `lineState` so repeated probes on `#pwd:\n` runs take O(1) (R12-07).
function advancePastBlankAndComments(text, nlPos, lineState) {
    const n = text.length;
    if (nlPos >= lineState.skipRunStart && nlPos < lineState.skipRunEnd)
        return lineState.skipRunEnd;
    let cur = nlPos;
    let lastNl = nlPos;
    while (cur < n) {
        let next = cur;
        if (text[next] === '\r' && next + 1 < n && text[next + 1] === '\n')
            next += 2;
        else if (text[next] === '\n' || text[next] === '\r')
            next++;
        else
            break;
        let p = next;
        while (p < n && isHorizWs(text[p]))
            p++;
        // R13-03: Reject non-blank, non-comment lines in O(1) BEFORE scanning to EOL.
        if (p < n && text[p] !== '\r' && text[p] !== '\n' && text[p] !== '#')
            break;
        let lineEnd = p;
        while (lineEnd < n && text[lineEnd] !== '\r' && text[lineEnd] !== '\n')
            lineEnd++;
        lastNl = lineEnd;
        cur = lineEnd;
    }
    if (lastNl > nlPos) {
        lineState.skipRunStart = nlPos;
        lineState.skipRunEnd = lastNl;
    }
    return lastNl;
}

// R12-07 (c78): Literal/folded YAML block body (`|` / `>`): ANY non-blank line with `indent > keyIndent`
// is block CONTENT (even if it begins with `#`), and any non-blank line with `indent <= keyIndent`
// terminates immediately in O(1) (no `#`-comment skipping!).
function scanYamlBlockBodyEnd(text, keyIndent, nlPos) {
    const n = text.length;
    let cur = nlPos;
    let lastEnd = -1;
    while (cur < n) {
        if (text[cur] === '\r' && cur + 1 < n && text[cur + 1] === '\n')
            cur += 2;
        else if (text[cur] === '\n' || text[cur] === '\r')
            cur++;
        else
            break;
        let indent = 0;
        while (cur + indent < n && isHorizWs(text[cur + indent]))
            indent++;
        const firstPos = cur + indent;
        if (firstPos >= n || text[firstPos] === '\r' || text[firstPos] === '\n') {
            cur = firstPos;
            continue;
        }
        // R13-03: Check indentation in O(1) BEFORE scanning to EOL.
        if (indent <= keyIndent)
            break;
        let lineEnd = firstPos;
        while (lineEnd < n && text[lineEnd] !== '\r' && text[lineEnd] !== '\n')
            lineEnd++;
        lastEnd = lineEnd;
        cur = lineEnd;
    }
    return lastEnd;
}

// R15-03 (c120, c121): YAML 1.2 mapping-key precision — ONLY `:` followed by whitespace/EOF (or quoted `"key":`)
// starts a new YAML/JSON mapping key; NEVER `=` (`body=CANARY_CONT_EQ`) or `:` + non-ws (`extra:CANARY_CONT_COL`).
function isYamlMappingKeyAt(text, pos) {
    const p = probeAssignmentKeyAt(text, pos);
    if (!p || text[p.sep] !== ':')
        return false;
    return p.quoted || p.sep + 1 >= text.length || isWs(text[p.sep + 1]);
}

// Neon R15-03, Astra R18-04 & Neon R18-03: Key-indent-aware O(1) target-line metadata cache per `nlSkip`
// (matches Rust `get_yaml_target_meta()` 1:1 — computes `indent`, `firstPos`, `isBlank`, `isDashWs`, and
// `isYamlMapKey` ONCE per boundary so wide-space padding before keys or colons never rescans in O(N^2)).
function getDelimTargetMeta(text, nlSkip, lineState) {
    if (lineState.delimTarget && lineState.delimTarget.nl === nlSkip)
        return lineState.delimTarget;
    const n = text.length;
    let next = nlSkip;
    if (text[next] === '\r' && next + 1 < n && text[next + 1] === '\n')
        next += 2;
    else if (text[next] === '\n' || text[next] === '\r')
        next++;
    else
        return null;
    let indent = 0;
    while (next + indent < n && isHorizWs(text[next + indent]))
        indent++;
    const firstPos = next + indent;
    const isBlank = firstPos >= n || text[firstPos] === '\r' || text[firstPos] === '\n';
    const isDashWs = !isBlank && text[firstPos] === '-' && firstPos + 1 < n && isHorizWs(text[firstPos + 1]);
    const isYamlMapKey = !isBlank && isYamlMappingKeyAt(text, firstPos);
    const meta = {nl: nlSkip, indent, firstPos, isBlank, isDashWs, isYamlMapKey};
    lineState.delimTarget = meta;
    return meta;
}

// Scans YAML indented continuations for empty-value/plain/comment keys via O(1) blank/comment + target-meta caches.
function scanYamlIndentedEnd(text, keyIndent, nlPos, lineState, stopOnMappingKey = false) {
    const n = text.length;
    let cur = nlPos;
    let lastEnd = -1;
    while (cur < n) {
        cur = advancePastBlankAndComments(text, cur, lineState);
        if (cur >= n)
            break;
        const meta = getDelimTargetMeta(text, cur, lineState);
        if (!meta)
            break;
        if (meta.isBlank) {
            cur = meta.firstPos;
            continue;
        }
        const isSeq = meta.indent === keyIndent && meta.isDashWs;
        if (meta.indent <= keyIndent && !isSeq)
            break;
        // R17-05 (c144): Stop before sibling YAML mapping keys on ordinary plain-scalar continuations.
        if (stopOnMappingKey && meta.isYamlMapKey)
            break;
        let lineEnd = meta.firstPos;
        while (lineEnd < n && text[lineEnd] !== '\r' && text[lineEnd] !== '\n')
            lineEnd++;
        lastEnd = lineEnd;
        cur = lineEnd;
    }
    return lastEnd;
}

// YAML block-scalar header (`|`, `>`, `|-`, `|+`, `>-`, `>+`, optional indent digit 1-9)
// OR YAML comment-only value line (`password: # note\n# another\n  CANARY`).
function scanYamlBlockScalarEnd(text, lineState, start) {
    const n = text.length;
    if (start >= n)
        return -1;
    const first = text[start];
    const isBlock = first === '|' || first === '>';
    if (!isBlock && first !== '#')
        return -1;
    if (lineState.failedYamlLine === lineState.lineStart)
        return -1;
    let p = start;
    if (isBlock) {
        p = start + 1;
        let sawChomp = false;
        let sawIndent = false;
        while (p < n) {
            const c = text[p];
            if (!sawChomp && (c === '-' || c === '+')) {
                sawChomp = true;
                p++;
            } else if (!sawIndent && c >= '1' && c <= '9') {
                sawIndent = true;
                p++;
            } else {
                break;
            }
        }
        while (p < n && isHorizWs(text[p]))
            p++;
    }
    if (p < n && text[p] === '#') {
        while (p < n && text[p] !== '\r' && text[p] !== '\n')
            p++;
    }
    if (p >= n) {
        lineState.failedYamlLine = lineState.lineStart;
        return -1;
    }
    if (text[p] !== '\r' && text[p] !== '\n')
        return -1;
    const end = isBlock
        ? scanYamlBlockBodyEnd(text, lineState.lineIndent, p)
        : scanYamlIndentedEnd(text, lineState.lineIndent, p, lineState);
    if (end <= p)
        lineState.failedYamlLine = lineState.lineStart;
    return end;
}

// Consume RFC 7230 folded header continuation lines (CRLF/LF followed by SP or HTAB — R11-03 c66).
function scanFoldedHeaderEnd(text, start) {
    const n = text.length;
    let ve = start;
    while (ve < n && text[ve] !== '\r' && text[ve] !== '\n')
        ve++;
    while (ve < n) {
        let nl = ve;
        if (text[nl] === '\r' && nl + 1 < n && text[nl + 1] === '\n')
            nl += 2;
        else if (text[nl] === '\n' || text[nl] === '\r')
            nl++;
        else
            break;
        if (nl < n && isHorizWs(text[nl])) {
            ve = nl;
            while (ve < n && text[ve] !== '\r' && text[ve] !== '\n')
                ve++;
            continue;
        }
        break;
    }
    return ve;
}

function scanPlainDelimIndentedEnd(text, keyIndent, nlPos, lineState) {
    return scanYamlIndentedEnd(text, keyIndent, nlPos, lineState, true);
}

// Consume YAML plain multi-word scalars (commas, semicolons, nested brackets/braces, attached quotes — R12-03..R15-04)
// and indented continuations (`password: first,\n  CANARY` / `password: first;\n  CANARY`) on `key: value` lines.
function scanYamlPlainContinuation(text, lineState, startEnd, initBracket, initBrace) {
    const n = text.length;
    const encBracket = lineState.lineBracketDepth > 0;
    const encBrace = lineState.lineBraceDepth > 0;
    let localBracket = initBracket;
    let localBrace = initBrace;
    let ve = startEnd;
    while (ve < n) {
        let ws = ve;
        while (ws < n && isHorizWs(text[ws]))
            ws++;
        if (ws >= n)
            break;
        const nc = text[ws];
        if (nc === '\r' || nc === '\n')
            break;
        if (nc === ']' && localBracket === 0 && encBracket)
            break;
        if (nc === '}' && localBrace === 0 && encBrace)
            break;
        if (nc === '#' && ws > ve)
            break;
        if (isClosingOuterJsonQuote(text, ws))
            break;
        if (nc === ',' || nc === ';') {
            let after = ws + 1;
            while (after < n && isHorizWs(text[after]))
                after++;
            if (after < n && (text[after] === '\r' || text[after] === '\n')) {
                const yamlCont = scanPlainDelimIndentedEnd(text, lineState.lineIndent, after, lineState);
                if (yamlCont > after)
                    return yamlCont;
                break;
            }
            if (after >= n || (text[after] === '}' && localBrace === 0 && encBrace) ||
                (text[after] === ']' && localBracket === 0 && encBracket) ||
                isClosingOuterJsonQuote(text, after) || probeAssignmentKeyAt(text, after))
                break;
            ve = ws + 1;
            continue;
        }
        if (nc === '\\' && ws + 1 < n && (text[ws + 1] === '"' || text[ws + 1] === "'")) {
            ve = scanEscapedQuotedEnd(text, ws);
            continue;
        }
        if (nc === '"') {
            if (ws > ve && probeAssignmentKeyAt(text, ws))
                break;
            ve = scanQuotedEnd(text, ws);
            continue;
        }
        if (nc === "'") {
            if (ws > ve && probeAssignmentKeyAt(text, ws))
                break;
            ve = ws === ve ? ws + 1 : scanQuotedEnd(text, ws);
            continue;
        }
        if (ws > ve && probeAssignmentKeyAt(text, ws))
            break;
        let nxt = ws;
        while (nxt < n && !isWs(text[nxt]) && !',;"`'.includes(text[nxt]) && text[nxt] !== "'" &&
            !isClosingOuterJsonQuote(text, nxt)) {
            const c = text[nxt];
            if (c === '[') {
                localBracket++;
                nxt++;
                continue;
            }
            if (c === ']') {
                if (localBracket > 0) {
                    localBracket--;
                    nxt++;
                    continue;
                }
                if (encBracket)
                    break;
                nxt++;
                continue;
            }
            if (c === '{') {
                localBrace++;
                nxt++;
                continue;
            }
            if (c === '}') {
                if (localBrace > 0) {
                    localBrace--;
                    nxt++;
                    continue;
                }
                if (encBrace)
                    break;
                nxt++;
                continue;
            }
            if (c === '\\' && nxt + 1 < n && (text[nxt + 1] === '"' || text[nxt + 1] === "'" || text[nxt + 1] === '\\'))
                break;
            nxt++;
        }
        if (nxt === ws)
            break;
        ve = nxt;
    }
    let eol = ve;
    while (eol < n && isHorizWs(text[eol]))
        eol++;
    if (eol < n && (text[eol] === '\r' || text[eol] === '\n')) {
        const yamlCont = scanYamlIndentedEnd(text, lineState.lineIndent, eol, lineState, true);
        if (yamlCont > eol)
            ve = yamlCont;
    }
    return ve;
}

// Unified O(N) secret-value scanner shared by BOTH quoted and unquoted secret keys (R8-01..R15-04).
export function scanSecretValue(text, lineState, keyLow, sep, quotedKey) {
    const n = text.length;
    let vsH = sep + 1;
    while (vsH < n && isHorizWs(text[vsH]))
        vsH++;

    if (!quotedKey && HEADER_KEY_SET.has(keyLow) && text[sep] === ':') {
        if (vsH < n && (text[vsH] === '\r' || text[vsH] === '\n')) {
            const yamlEnd = scanYamlIndentedEnd(text, lineState.lineIndent, vsH, lineState);
            return yamlEnd > vsH ? {end: yamlEnd, quoted: false} : null;
        }
        const blockEnd = scanYamlBlockScalarEnd(text, lineState, vsH);
        if (blockEnd > vsH)
            return {end: blockEnd, quoted: false};
        return {end: scanFoldedHeaderEnd(text, sep + 1), quoted: false};
    }

    if (text[sep] === ':') {
        const blockEnd = scanYamlBlockScalarEnd(text, lineState, vsH);
        if (blockEnd > vsH)
            return {end: blockEnd, quoted: false};
    }

    let vs = vsH;
    if (vsH < n && (text[vsH] === '\r' || text[vsH] === '\n')) {
        if (quotedKey) {
            let vsW = vsH;
            while (vsW < n && isWs(text[vsW]))
                vsW++;
            if (vsW < n && ('"\'[{'.includes(text[vsW]) ||
                (text[vsW] === '\\' && vsW + 1 < n && (text[vsW + 1] === '"' || text[vsW + 1] === "'")))) {
                vs = vsW;
            } else if (text[sep] === ':') {
                const yamlEnd = scanYamlIndentedEnd(text, lineState.lineIndent, vsH, lineState);
                if (yamlEnd > vsH)
                    return {end: yamlEnd, quoted: false};
                vs = vsW;
            } else {
                vs = vsW;
            }
        } else if (text[sep] === ':') {
            const yamlEnd = scanYamlIndentedEnd(text, lineState.lineIndent, vsH, lineState);
            return yamlEnd > vsH ? {end: yamlEnd, quoted: false} : null;
        } else {
            return null;
        }
    }

    if (vs >= n || (!quotedKey && (text[vs] === '\r' || text[vs] === '\n')))
        return null;
    const vc = text[vs];
    if (vc === '\\' && vs + 1 < n && (text[vs + 1] === '"' || text[vs + 1] === "'"))
        return {end: scanEscapedQuotedEnd(text, vs), quoted: false};
    if (vc === '"' || vc === "'")
        return {end: scanQuotedEnd(text, vs), quoted: true};
    if (vc === '[' || vc === '{')
        return {end: scanBalancedEnd(text, vs), quoted: false};
    if (',}];'.includes(vc))
        return null;
    if (vs > sep + 1 && probeAssignmentKeyAt(text, vs)?.secret)
        return null;
    // R15-02 & Neon R15-04 (c118, c119): Track local nested `[...]` and `{...}` depths against enclosing flow depth.
    const encBracket = text[sep] !== ':' || lineState.lineBracketDepth > 0;
    const encBrace = text[sep] !== ':' || lineState.lineBraceDepth > 0;
    let localBracket = 0;
    let localBrace = 0;
    let ve = vs;
    while (ve < n && !isWs(text[ve]) && !',;"`'.includes(text[ve]) && !isClosingOuterJsonQuote(text, ve)) {
        const c = text[ve];
        if (c === '[') {
            localBracket++;
            ve++;
            continue;
        }
        if (c === ']') {
            if (localBracket > 0) {
                localBracket--;
                ve++;
                continue;
            }
            if (encBracket)
                break;
            ve++;
            continue;
        }
        if (c === '{') {
            localBrace++;
            ve++;
            continue;
        }
        if (c === '}') {
            if (localBrace > 0) {
                localBrace--;
                ve++;
                continue;
            }
            if (encBrace)
                break;
            ve++;
            continue;
        }
        if (c === "'" && (ve === vs || ve + 1 >= n || !isKeyChar(text[ve + 1])))
            break;
        ve++;
    }
    const authEnd = scanAuthSchemeValueEnd(text, keyLow, text.slice(vs, ve), ve);
    if (authEnd > ve)
        ve = authEnd;
    if (text[sep] === ':')
        ve = scanYamlPlainContinuation(text, lineState, ve, localBracket, localBrace);
    return {end: ve, quoted: false};
}
