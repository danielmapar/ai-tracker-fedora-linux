// Canonical credential redaction vocabulary shared 1:1 with collector/src/text.rs
// and verified against verify/redaction-corpus.json (R8-01, R10-01, R11-01, R12-02).
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

export {
    decodeUntrustedBytes, normalizeControlsForRedaction, redactEmailsLinear,
    redactQueryUrlsLinear, stripAnsiLinear,
} from './redactAnsi.js';

// Strip C0/C1 control characters and Unicode BiDi override/isolate marks from external text.
export const UNSAFE_TEXT_RE = /[\x00-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;

// Exact 57 explicit secret keys (aligned 1:1 with collector/src/text.rs & verify/redaction-corpus.json).
export const SECRET_KEY_SET = new Set([
    'token', 'access_token', 'accesstoken', 'refresh_token', 'refreshtoken',
    'id_token', 'idtoken', 'api_key', 'apikey', 'api-key',
    'x-api-key', 'x_api_key', 'xapikey', 'secret', 'client_secret', 'clientsecret',
    'password', 'passwd', 'pwd', 'passphrase',
    'authorization', 'proxy-authorization', 'proxy_authorization', 'proxyauthorization',
    'cookie', 'set-cookie', 'set_cookie', 'setcookie',
    'session', 'sessionid', 'sessiontoken', 'sid',
    'auth', 'authtoken', 'bearertoken', 'sig', 'signature',
    'credential', 'credentials', 'private_key', 'privatekey',
    'jwt', 'oauth', 'bearer', 'key',
    'x-amz-security-token', 'x_amz_security_token', 'xamzsecuritytoken',
    'x-amz-signature', 'x_amz_signature', 'xamzsignature',
    'x-goog-signature', 'x_goog_signature', 'xgoogsignature',
    'x-goog-credential', 'x_goog_credential', 'xgoogcredential',
]);

// Exact 32 secret key suffixes.
export const SECRET_KEY_SUFFIXES = [
    '_token', '-token', '_secret', '-secret', '_key', '-key',
    '_password', '-password', '_passwd', '-passwd', '_pwd', '-pwd',
    '_passphrase', '-passphrase', '_cookie', '-cookie',
    '_credential', '-credential', '_credentials', '-credentials',
    '_authorization', '-authorization', '_signature', '-signature',
    '_auth', '-auth', '_sig', '-sig', '_sid', '-sid', '_session', '-session',
];

// Exact 14 known provider/service secret token prefixes + minimum token length per prefix.
export const SECRET_TOKEN_PREFIXES = [
    'sk-', 'ya29.', 'AIza', 'tskey-',
    'ghp_', 'gho_', 'ghu_', 'ghs_', 'ghr_',
    'xoxb-', 'xoxp-', 'xoxa-', 'xoxr-', 'xoxs-',
];

export const TOKEN_PREFIX_RULES = [
    ['sk-', 11], ['ya29.', 8], ['AIza', 20], ['tskey-', 14],
    ['ghp_', 12], ['gho_', 12], ['ghu_', 12], ['ghs_', 12], ['ghr_', 12],
    ['xoxb-', 13], ['xoxp-', 13], ['xoxa-', 13], ['xoxr-', 13], ['xoxs-', 13],
];

export const HEADER_KEY_SET = new Set([
    'authorization', 'proxy-authorization', 'proxy_authorization', 'proxyauthorization',
    'cookie', 'set-cookie', 'set_cookie', 'setcookie', 'x-api-key', 'x_api_key', 'xapikey',
]);

export const AUTH_KEY_SET = new Set(['authorization', 'proxy-authorization', 'proxy_authorization', 'proxyauthorization', 'auth']);

// Exact 20 canonical HTTP/API auth schemes (aligned 1:1 with collector/src/text.rs & verify/redaction-corpus.json).
export const AUTH_SCHEMES = new Set([
    'bearer', 'basic', 'token', 'digest', 'apikey', 'api-key', 'oauth', 'oauth2',
    'negotiate', 'ntlm', 'hoba', 'mutual', 'aws4-hmac-sha256', 'scram-sha-256',
    'scram-sha-1', 'dpop', 'vapid', 'hawk', 'mac', 'signature',
]);

export const MULTI_WORD_SCHEMES = new Set([
    'digest', 'aws4-hmac-sha256', 'oauth', 'oauth2', 'hawk',
    'hoba', 'mutual', 'scram-sha-256', 'scram-sha-1', 'vapid', 'dpop', 'mac', 'signature',
]);

export function isSecretKey(raw) {
    const k = raw.toLowerCase();
    if (SECRET_KEY_SET.has(k))
        return true;
    // R16-03 (c133, c134, c136): Strip leading `-`/`_` so `--token`, `--api-key`, `_password`, `_token` match 1:1 with Rust.
    const stripped = k.replace(/^[-_]+/, '');
    if (stripped.length > 0 && SECRET_KEY_SET.has(stripped))
        return true;
    for (const s of SECRET_KEY_SUFFIXES) {
        if (k.length > s.length && k.endsWith(s))
            return true;
    }
    return false;
}

// R17-02 (c140): Normalize leading `-`/`_` so `--proxyAuthorization` and `_proxyauthorization` match 1:1 with Rust.
export function isAuthKey(keyLow) {
    const k = keyLow.toLowerCase().replace(/^[-_]+/, '');
    return AUTH_KEY_SET.has(k) ||
        k.endsWith('_authorization') || k.endsWith('-authorization') ||
        k.endsWith('_auth') || k.endsWith('-auth');
}

export const isKeyChar = c => {
    const x = c.charCodeAt(0);
    return (x >= 48 && x <= 57) || (x >= 65 && x <= 90) || (x >= 97 && x <= 122) || x === 95 || x === 45;
};
export const isWs = c => c === ' ' || c === '\t' || c === '\r' || c === '\n';
export const isHorizWs = c => c === ' ' || c === '\t';
export const isB64Url = s => {
    for (let i = 0; i < s.length; i++) {
        const x = s.charCodeAt(i);
        if (!((x >= 48 && x <= 57) || (x >= 65 && x <= 90) || (x >= 97 && x <= 122) || x === 45 || x === 95))
            return false;
    }
    return true;
};

const TOKEN_DELIMS = new Set([
    ' ', '\t', '\r', '\n', ',', ';', '"', "'", ':', '=', '/',
    '(', ')', '[', ']', '{', '}', '<', '>', '`', '\\', '?', '&',
]);
const SCHEME_STOPS = new Set(['"', "'", ',', ';', '}', ']', ')', '>', '`']);

// Neon R13-01 (c86): Treat U+FFFD and any non-ASCII char (> 0x7F) as token delimiters.
export const isTokenDelim = c => c.charCodeAt(0) > 0x7f || TOKEN_DELIMS.has(c);
export const isSchemeStop = (text, i) => {
    const c = text[i];
    if (isWs(c) || SCHEME_STOPS.has(c))
        return true;
    return c === '\\' && i + 1 < text.length && (text[i + 1] === '"' || text[i + 1] === "'");
};

export function trimTrailingSentencePunct(tok) {
    let end = tok.length;
    while (end > 0) {
        const c = tok[end - 1];
        if (c === '.' || c === '!' || c === '?')
            end--;
        else
            break;
    }
    return end === tok.length ? tok : tok.slice(0, end);
}

export function isSensitiveToken(rawTok) {
    const tok = trimTrailingSentencePunct(rawTok);
    if (tok.startsWith('eyJ')) {
        const parts = tok.split('.');
        if (parts.length === 3) {
            return parts[0].length >= 8 && parts[1].length >= 8 &&
                (parts[2].length >= 8 || (parts[1].length >= 12 && parts[2].length >= 1)) &&
                parts.every(isB64Url);
        }
        if (parts.length === 2)
            return parts[0].length >= 8 && parts[1].length >= 6 && isB64Url(parts[0]) && isB64Url(parts[1]);
    }
    for (const [prefix, minLen] of TOKEN_PREFIX_RULES) {
        if (tok.length >= minLen && tok.startsWith(prefix))
            return true;
    }
    return false;
}

export function scanQuotedEnd(text, start) {
    const quote = text[start];
    let j = start + 1;
    while (j < text.length) {
        if (quote === "'" && text[j] === "'" && j + 1 < text.length && text[j + 1] === "'") {
            j += 2;
            continue;
        }
        if (text[j] === '\\') {
            j += 2;
            continue;
        }
        if (text[j] === quote)
            return j + 1;
        j++;
    }
    return text.length;
}

// Linear O(N) scanner for escaped quotes inside JSON strings (e.g. `{"msg":"password: \"CANARY\""}`).
export function scanEscapedQuotedEnd(text, start) {
    const n = text.length;
    const quote = text[start + 1];
    let j = start + 2;
    while (j < n) {
        const ch = text[j];
        if (ch === '\\') {
            let bs = 0;
            while (j + bs < n && text[j + bs] === '\\')
                bs++;
            if (j + bs < n && text[j + bs] === quote) {
                if (bs === 1)
                    return j + 2;
                if (bs % 2 === 0)
                    return j + bs;
                j += bs + 1;
                continue;
            }
            j += bs;
            continue;
        }
        if (ch === quote || ch === '\r' || ch === '\n')
            return j;
        j++;
    }
    return n;
}

// Linear O(N) balanced array/object scanner (handles nested structures, escapes, and EOF truncation).
export function scanBalancedEnd(text, start) {
    const n = text.length;
    let depth = 0;
    let j = start;
    while (j < n) {
        const ch = text[j];
        if (ch === '"' || ch === "'") {
            j = scanQuotedEnd(text, j);
            continue;
        }
        if (ch === '[' || ch === '{')
            depth++;
        else if (ch === ']' || ch === '}') {
            depth--;
            if (depth <= 0)
                return j + 1;
        }
        j++;
    }
    return n;
}
