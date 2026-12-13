// Strictly linear O(N) untrusted-byte decoding, 7-bit/8-bit ANSI/ECMA-48 escape stripping,
// control/BiDi normalization, query-URL redaction, and email redaction (R7-02..R12-02).
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

const UTF8_FATAL = new TextDecoder('utf-8', {fatal: true});

// Delete non-newline/non-tab C0/C1 controls & Unicode BiDi marks BEFORE credential classification
// (R10-02, R11-02 — matches collector/src/text.rs 1:1 so `pass\x07word=X` collapses to `password=X`).
const UNSAFE_REDACT_CTRL_RE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;

const isKeyChar = c => {
    const x = c.charCodeAt(0);
    return (x >= 48 && x <= 57) || (x >= 65 && x <= 90) || (x >= 97 && x <= 122) || x === 95 || x === 45;
};
const isWs = c => c === ' ' || c === '\t' || c === '\r' || c === '\n';
const isEmailLocal = c => isKeyChar(c) || c === '.' || c === '%' || c === '+';
const isEmailDomain = c => {
    const x = c.charCodeAt(0);
    return (x >= 48 && x <= 57) || (x >= 65 && x <= 90) || (x >= 97 && x <= 122) || x === 45 || x === 46;
};

// R12-02 / Neon R12-04: Decode raw subprocess bytes preserving valid UTF-8 sequences verbatim while
// mapping stray raw 8-bit C1 bytes (0x80..=0x9F, e.g. 0x9B CSI, 0x90 DCS, 0x9D OSC, 0x9C ST) to
// U+0080..U+009F instead of U+FFFD so stripAnsiLinear() catches raw 8-bit C1 escape sequences.
export function decodeUntrustedBytes(bytes) {
    if (!bytes || bytes.length === 0)
        return '';
    try {
        return UTF8_FATAL.decode(bytes);
    } catch {
        // Mixed/non-UTF-8 byte stream: walk sequences explicitly.
    }
    const n = bytes.length;
    const out = [];
    let i = 0;
    while (i < n) {
        const b0 = bytes[i];
        if (b0 < 0x80) {
            out.push(String.fromCharCode(b0));
            i++;
            continue;
        }
        let seqLen = 0;
        if (b0 >= 0xC2 && b0 <= 0xDF && i + 1 < n && (bytes[i + 1] & 0xC0) === 0x80) {
            seqLen = 2;
        } else if (b0 >= 0xE0 && b0 <= 0xEF && i + 2 < n &&
            (bytes[i + 1] & 0xC0) === 0x80 && (bytes[i + 2] & 0xC0) === 0x80 &&
            !(b0 === 0xE0 && bytes[i + 1] < 0xA0) &&
            !(b0 === 0xED && bytes[i + 1] >= 0xA0)) {
            seqLen = 3;
        } else if (b0 >= 0xF0 && b0 <= 0xF4 && i + 3 < n &&
            (bytes[i + 1] & 0xC0) === 0x80 && (bytes[i + 2] & 0xC0) === 0x80 &&
            (bytes[i + 3] & 0xC0) === 0x80 &&
            !(b0 === 0xF0 && bytes[i + 1] < 0x90) &&
            !(b0 === 0xF4 && bytes[i + 1] >= 0x90)) {
            seqLen = 4;
        }
        if (seqLen > 0) {
            out.push(UTF8_FATAL.decode(bytes.subarray(i, i + seqLen)));
            i += seqLen;
            continue;
        }
        out.push(b0 <= 0x9F ? String.fromCharCode(b0) : '\uFFFD');
        i++;
    }
    return out.join('');
}

export function normalizeControlsForRedaction(text) {
    return text.replace(UNSAFE_REDACT_CTRL_RE, '');
}

const isC1ControlStringIntro = cc => cc === 0x90 || cc === 0x98 || cc === 0x9d || cc === 0x9e || cc === 0x9f;
const isC1Introducer = cc => cc === 0x9b || isC1ControlStringIntro(cc);

// Strictly linear O(N) 7-bit ESC & 8-bit C1 ANSI/ECMA-48 escape stripper matching collector/src/text.rs 1:1:
// - CSI (ESC [ or 0x9B): strips introducer + parameter bytes (0x30..=0x3F) + intermediate (0x20..=0x2F)
//   + optional final byte (0x40..=0x7E) unconditionally (handles valid SGR, colon SGR c49/c61, and malformed
//   CSI interrupted by control/BiDi/EOF like \u009b31\x07sk-... c77 or \u009b31\u202esk-...).
// - Control strings (OSC/DCS/SOS/PM/APC, 7-bit or 8-bit): terminated by BEL (\x07), 7-bit ST (ESC \),
//   8-bit ST (0x9C), cleanly aborted on next escape introducer (c55, c76), or stripped through EOF.
export function stripAnsiLinear(text) {
    const introRe = /[\x1b\u0090\u0098\u009b\u009c\u009d\u009e\u009f]/g;
    const m = introRe.exec(text);
    if (!m)
        return text;
    const n = text.length;
    const out = [];
    let last = 0;
    const nextAt = pos => {
        introRe.lastIndex = pos;
        const hit = introRe.exec(text);
        return hit ? hit.index : -1;
    };
    let esc = m.index;
    while (esc !== -1) {
        const cc = text.charCodeAt(esc);
        const isCsi7 = cc === 0x1b && esc + 1 < n && text[esc + 1] === '[';
        if (isCsi7 || cc === 0x9b) {
            let j = cc === 0x9b ? esc + 1 : esc + 2;
            while (j < n && text.charCodeAt(j) >= 48 && text.charCodeAt(j) <= 63)
                j++;
            while (j < n && text.charCodeAt(j) >= 32 && text.charCodeAt(j) <= 47)
                j++;
            if (j < n && text.charCodeAt(j) >= 64 && text.charCodeAt(j) <= 126)
                j++;
            out.push(text.slice(last, esc));
            last = j;
            esc = nextAt(last);
            continue;
        }
        const isStr7 = cc === 0x1b && esc + 1 < n && '\]PX^_'.includes(text[esc + 1]);
        if (isStr7 || isC1ControlStringIntro(cc)) {
            let j = isStr7 ? esc + 2 : esc + 1;
            let end = n;
            let nextEsc = -1;
            while (j < n) {
                const c = text.charCodeAt(j);
                // R12-02 (c76): BEL (\x07) and 8-bit ST (0x9C) terminate ALL control strings (OSC/DCS/SOS/PM/APC).
                if (c === 0x07 || c === 0x9c) {
                    end = j + 1;
                    nextEsc = nextAt(end);
                    break;
                }
                if (c === 0x1b && j + 1 < n && text[j + 1] === '\\') {
                    end = j + 2;
                    nextEsc = nextAt(end);
                    break;
                }
                if (c === 0x1b || isC1Introducer(c)) {
                    end = j;
                    nextEsc = j;
                    break;
                }
                j++;
            }
            out.push(text.slice(last, esc));
            last = end;
            esc = nextEsc;
            continue;
        }
        if (cc === 0x9c) {
            out.push(text.slice(last, esc));
            last = esc + 1;
            esc = nextAt(last);
            continue;
        }
        // Neon R13-01 (c84, c85): Standard ECMA-48 2-/3-byte ESC sequences (e.g. \x1b(B, \x1b7, \x1b=):
        // ESC + optional intermediate bytes (0x20..=0x2F) + final byte (0x30..=0x7E).
        if (cc === 0x1b && esc + 1 < n) {
            let j = esc + 1;
            while (j < n && text.charCodeAt(j) >= 0x20 && text.charCodeAt(j) <= 0x2f)
                j++;
            if (j < n && text.charCodeAt(j) >= 0x30 && text.charCodeAt(j) <= 0x7e) {
                out.push(text.slice(last, esc));
                last = j + 1;
                esc = nextAt(last);
                continue;
            }
        }
        esc = nextAt(esc + 1);
    }
    if (last === 0)
        return text;
    out.push(text.slice(last));
    return out.join('');
}

// Anchor-driven O(N) query-URL redactor (R8-02): advances past scanned non-query URLs so every byte is visited once.
export function redactQueryUrlsLinear(text) {
    let pos = text.indexOf('://');
    if (pos === -1)
        return text;
    const n = text.length;
    const out = [];
    let emitted = 0;
    while (pos !== -1) {
        let start = -1;
        if (pos >= 5 && text.slice(pos - 5, pos).toLowerCase() === 'https' &&
            (pos - 5 === 0 || !isKeyChar(text[pos - 6])))
            start = pos - 5;
        else if (pos >= 4 && text.slice(pos - 4, pos).toLowerCase() === 'http' &&
            (pos - 4 === 0 || !isKeyChar(text[pos - 5])))
            start = pos - 4;
        if (start >= emitted) {
            let j = pos + 3;
            let qPos = -1;
            while (j < n && !isWs(text[j]) && text[j] !== '#' && !'"\'<>'.includes(text[j])) {
                if (text[j] === '?' && qPos === -1)
                    qPos = j;
                j++;
            }
            if (qPos > pos + 3 && j > qPos + 1) {
                out.push(text.slice(emitted, start), '[redacted-url]');
                emitted = j;
            }
            pos = text.indexOf('://', j);
            continue;
        }
        pos = text.indexOf('://', pos + 3);
    }
    if (emitted === 0)
        return text;
    out.push(text.slice(emitted));
    return out.join('');
}

// Anchor-driven O(N) email redactor (R7-02): 0.00 ms on 16 KiB dotted strings without '@'.
export function redactEmailsLinear(text) {
    let at = text.indexOf('@');
    if (at === -1)
        return text;
    const n = text.length;
    const out = [];
    let emitted = 0;
    while (at !== -1) {
        let l = at;
        while (l > emitted && isEmailLocal(text[l - 1]))
            l--;
        let r = at + 1;
        while (r < n && isEmailDomain(text[r]))
            r++;
        while (r > at + 1 && text[r - 1] === '.')
            r--;
        const domain = text.slice(at + 1, r);
        const dot = domain.lastIndexOf('.');
        const tld = dot > 0 ? domain.slice(dot + 1) : '';
        let tldAlpha = tld.length >= 2;
        for (let t = 0; tldAlpha && t < tld.length; t++) {
            const x = tld.charCodeAt(t);
            if (!((x >= 65 && x <= 90) || (x >= 97 && x <= 122)))
                tldAlpha = false;
        }
        if (l < at && tldAlpha) {
            out.push(text.slice(emitted, l), '[redacted-email]');
            emitted = r;
            at = text.indexOf('@', r);
            continue;
        }
        at = text.indexOf('@', Math.max(at + 1, r));
    }
    if (emitted === 0)
        return text;
    out.push(text.slice(emitted));
    return out.join('');
}
