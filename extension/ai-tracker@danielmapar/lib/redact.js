// Strictly linear O(N) error & credential redaction pipeline (R5-01..R12-07).
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.
// Every stage uses monotonic index/anchor scanning & O(1) interval caches with zero backtracking.

import {scanCliFlagValueEnd} from './redactAuth.js';
import {scanSecretValue} from './redactValues.js';
import {
    AUTH_SCHEMES, SECRET_KEY_SET, SECRET_KEY_SUFFIXES, SECRET_TOKEN_PREFIXES, UNSAFE_TEXT_RE,
    decodeUntrustedBytes, isHorizWs, isKeyChar, isSchemeStop, isSecretKey, isSensitiveToken,
    isTokenDelim, isWs, normalizeControlsForRedaction, redactEmailsLinear,
    redactQueryUrlsLinear, stripAnsiLinear,
} from './redactVocab.js';

export {
    AUTH_SCHEMES, SECRET_KEY_SET, SECRET_KEY_SUFFIXES, SECRET_TOKEN_PREFIXES,
    UNSAFE_TEXT_RE, decodeUntrustedBytes, isSecretKey, stripAnsiLinear,
};

export function sanitizeLabel(v, maxLen = 240) {
    const cleaned = stripAnsiLinear(`${v ?? ''}`).replace(UNSAFE_TEXT_RE, ' ').replace(/\s+/g, ' ').trim();
    return cleaned.length > maxLen ? `${cleaned.slice(0, maxLen - 1)}…` : cleaned;
}

function redactStructuredSecrets(text) {
    const n = text.length;
    let out = null;
    let last = 0;
    let i = 0;
    // Incrementally track lineStart, lineIndent, flow depths & O(1) caches (R9-03..R15-04).
    const lineState = {
        cursor: 0, lineStart: 0, lineIndent: 0, inLeadingWs: true, lineBracketDepth: 0, lineBraceDepth: 0,
        failedYamlLine: -1, skipRunStart: -1, skipRunEnd: -1, delimTarget: null,
    };
    const syncLineState = pos => {
        while (lineState.cursor < pos) {
            const c = text[lineState.cursor];
            if (c === '\n' || c === '\r') {
                lineState.cursor++;
                lineState.lineStart = lineState.cursor;
                lineState.lineIndent = 0;
                lineState.inLeadingWs = true;
                lineState.lineBracketDepth = 0;
                lineState.lineBraceDepth = 0;
                lineState.failedYamlLine = -1;
            } else {
                if (lineState.inLeadingWs) {
                    if (isHorizWs(c))
                        lineState.lineIndent++;
                    else
                        lineState.inLeadingWs = false;
                }
                if (c === '[')
                    lineState.lineBracketDepth++;
                else if (c === ']' && lineState.lineBracketDepth > 0)
                    lineState.lineBracketDepth--;
                else if (c === '{')
                    lineState.lineBraceDepth++;
                else if (c === '}' && lineState.lineBraceDepth > 0)
                    lineState.lineBraceDepth--;
                lineState.cursor++;
            }
        }
    };
    const emit = (from, to, repl) => {
        if (!out)
            out = [];
        if (from > last)
            out.push(text.slice(last, from));
        out.push(repl);
        last = to;
    };
    while (i < n) {
        const ch = text[i];
        if (ch === '"' || ch === "'") {
            let k = i + 1;
            while (k < n && isKeyChar(text[k]))
                k++;
            if (k > i + 1 && k < n && text[k] === ch) {
                const key = text.slice(i + 1, k);
                if (isSecretKey(key)) {
                    let sep = k + 1;
                    while (sep < n && isWs(text[sep]))
                        sep++;
                    if (sep < n && (text[sep] === ':' || text[sep] === '=')) {
                        syncLineState(i);
                        const hit = scanSecretValue(text, lineState, key.toLowerCase(), sep, true);
                        if (hit) {
                            emit(i, hit.end, hit.quoted ? `"${key}":"[redacted]"` : `"${key}":[redacted]`);
                            i = hit.end;
                            continue;
                        }
                    }
                }
                i = k + 1;
                continue;
            }
            i++;
            continue;
        }
        if (isKeyChar(ch) && (i === 0 || !isKeyChar(text[i - 1]))) {
            let ke = i + 1;
            while (ke < n && isKeyChar(text[ke]))
                ke++;
            const key = text.slice(i, ke);
            if (isSecretKey(key)) {
                let sep = ke;
                if (sep + 1 < n && text[sep] === '\\' && (text[sep + 1] === '"' || text[sep + 1] === "'"))
                    sep += 2;
                while (sep < n && isHorizWs(text[sep]))
                    sep++;
                if (key.startsWith('--') && sep < n && text[sep] === '=' && sep + 1 < n && !isWs(text[sep + 1])) {
                    // R19-02 (c158-c160): Route `--<secret-flag>=<value>` through complete CLI argument scanner.
                    const cliEnd = scanCliFlagValueEnd(text, key.toLowerCase(), sep + 1, true);
                    if (cliEnd > sep + 1) {
                        emit(i, cliEnd, `${key}=[redacted]`);
                        i = cliEnd;
                        continue;
                    }
                } else if (sep < n && (text[sep] === ':' || text[sep] === '=')) {
                    syncLineState(i);
                    const hit = scanSecretValue(text, lineState, key.toLowerCase(), sep, false);
                    if (hit) {
                        emit(i, hit.end, `${key}=[redacted]`);
                        i = hit.end;
                        continue;
                    }
                } else if (key.startsWith('--') && sep > ke && sep < n) {
                    // R17-03 (c141-c143): Space-separated CLI credential flag (`--api-key VAL`, `--token "VAL"`).
                    const cliEnd = scanCliFlagValueEnd(text, key.toLowerCase(), sep);
                    if (cliEnd > sep) {
                        emit(i, cliEnd, `${key} [redacted]`);
                        i = cliEnd;
                        continue;
                    }
                }
            }
            i = ke;
            continue;
        }
        i++;
    }
    if (!out)
        return text;
    if (last < n)
        out.push(text.slice(last));
    return out.join('');
}

// Single-pass O(N) delimiter-aware Bearer/Basic (including leading `/`), JWT, and API-key scanner (R8-01, R9-01).
function redactTokenSpansLinear(text) {
    const n = text.length;
    let out = null;
    let last = 0;
    let i = 0;
    let expectSchemeSecret = false;
    while (i < n) {
        if (expectSchemeSecret) {
            expectSchemeSecret = false;
            const wsStart = i;
            while (i < n && isHorizWs(text[i]))
                i++;
            if (i > wsStart && i < n && !isSchemeStop(text, i)) {
                const start = i;
                if (text.startsWith('[redacted]', start)) {
                    i = start + 10;
                    continue;
                }
                while (i < n && !isSchemeStop(text, i))
                    i++;
                if (i > start) {
                    if (!out)
                        out = [];
                    out.push(text.slice(last, start), '[redacted]');
                    last = i;
                }
                continue;
            }
            if (i >= n)
                break;
        }
        if (isTokenDelim(text[i])) {
            while (i < n && isTokenDelim(text[i]))
                i++;
            continue;
        }
        const start = i;
        while (i < n && !isTokenDelim(text[i]))
            i++;
        const len = i - start;
        if (len === 6 || len === 5) {
            const low = text.slice(start, i).toLowerCase();
            if (low === 'bearer' || low === 'basic') {
                expectSchemeSecret = true;
                continue;
            }
        }
        if (len >= 8) {
            let tokEnd = i;
            while (tokEnd > start && (text[tokEnd - 1] === '.' || text[tokEnd - 1] === '!' || text[tokEnd - 1] === '?'))
                tokEnd--;
            if (tokEnd - start >= 8 && isSensitiveToken(text.slice(start, tokEnd))) {
                if (!out)
                    out = [];
                out.push(text.slice(last, start), '[redacted]');
                last = tokEnd;
            }
        }
    }
    if (!out)
        return text;
    if (last < n)
        out.push(text.slice(last));
    return out.join('');
}

function hasSensitiveHint(text) {
    if (text.includes('{') || text.includes('[') || text.includes('"') || text.includes("'"))
        return true;
    const n = text.length;
    let i = 0;
    while (i < n) {
        if (!isTokenDelim(text[i])) {
            let j = i + 1;
            while (j < n && !isTokenDelim(text[j]))
                j++;
            const tok = text.slice(i, j);
            const low = tok.toLowerCase();
            if (low === 'bearer' || low === 'basic' || low.startsWith('eyj') ||
                isSecretKey(low) || (tok.length >= 8 && isSensitiveToken(tok)))
                return true;
            i = j;
            continue;
        }
        i++;
    }
    return false;
}

// Full multiline redaction pipeline (exported for non-vacuous corpus tests before line selection — R9-08).
// Optional `{redactEmails = true}` lets account org sanitization scrub secrets without masking email org names (Neon R15-01).
export function redactText(raw, {redactEmails = true} = {}) {
    let text = normalizeControlsForRedaction(stripAnsiLinear(`${raw ?? ''}`));
    text = redactStructuredSecrets(text);
    text = redactTokenSpansLinear(text);
    text = redactQueryUrlsLinear(text);
    if (redactEmails)
        text = redactEmailsLinear(text);
    return text;
}

export function redactError(raw, maxLen = 160, {truncated = false} = {}) {
    let text = normalizeControlsForRedaction(stripAnsiLinear(`${raw ?? ''}`));
    if (!text.trim())
        return '';
    if (truncated) {
        if (hasSensitiveHint(text))
            return 'Command failed (output truncated).';
        const lastNl = text.lastIndexOf('\n');
        if (lastNl < 0)
            return 'Command failed (output truncated).';
        text = text.slice(0, lastNl);
        if (!text.trim())
            return 'Command failed (output truncated).';
    }
    text = redactText(text);
    const lines = text
        .split(/\r\n|\r|\n/)
        .map(line => line.replace(UNSAFE_TEXT_RE, ' ').replace(/\s+/g, ' ').trim())
        .filter(Boolean);
    if (!lines.length)
        return truncated ? 'Command failed (output truncated).' : '';
    return sanitizeLabel(lines[lines.length - 1], maxLen);
}
