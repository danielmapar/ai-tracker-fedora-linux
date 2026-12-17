// Pure account identity normalization, cross-account matching, and account view model (R11-07, R12-09, R13-06).
// Zero GNOME Shell / Clutter / St dependencies — directly unit-testable under `gjs -m`.

import {authLabel, clip, planName, redactText, sanitizeLabel} from './format.js';

const LOGIN_HINTS = {
    claude: 'Log in to Claude Code to see your limits',
    codex: 'Log in to Codex to see your limits',
    gemini: 'Log in to Antigravity to see your limits',
};

const API_KEY_LIMITS_DETAILS = {
    gemini: 'Quota windows are only reported for Google account logins.',
    codex: 'Quota windows are only reported for ChatGPT account logins.',
    claude: 'Quota windows are only reported for claude.ai account logins.',
};

export function apiKeyLimitsDetail(key) {
    return API_KEY_LIMITS_DETAILS[key] ?? 'Quota windows are only reported for account logins.';
}

function isExternalCodexAccount(type) {
    return type === 'amazonBedrock' || type === 'gcp';
}

function isApiKeyMethod(method) {
    return sanitizeLabel(method ?? '', 64).toLowerCase().replace(/[\s_-]/g, '') === 'apikey';
}

export const MAX_ACCOUNT_ID_LEN = 256;
// Reject C0/C1 controls, Unicode BiDi override/isolate marks, and ANY whitespace inside an identity (R13-06).
const ID_UNSAFE_RE = /[\s\x00-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/;

// R14-06: Distinguish absent/null/undefined from ANY present value (including "", 123, {}) so present
// invalid account_id fields fail closed instead of falling back to email-only stale data.
function isPresentField(v) {
    return v !== undefined && v !== null;
}

// R12-09 & R13-06: Separate identity normalization from display clipping — keep full normalized IDs
// up to 256 Unicode code points (matching Rust `.chars().count() <= 256`) and reject empty,
// whitespace/control/BiDi-containing, or oversized (> 256 code-point) IDs cleanly.
export function cleanId(v) {
    if (typeof v !== 'string')
        return null;
    const trimmed = v.trim();
    if (!trimmed || ID_UNSAFE_RE.test(trimmed))
        return null;
    if (trimmed.length > MAX_ACCOUNT_ID_LEN && [...trimmed].length > MAX_ACCOUNT_ID_LEN)
        return null;
    return trimmed.toLowerCase();
}

// R11-07 & R13-06: Prefer explicit `account_id` over `email`; if an explicit `account_id` is present
// but fails validation (oversized, BiDi, control, whitespace), fail closed (null) — never fall back to email!
export function accountIdentity(acc) {
    if (!acc || typeof acc !== 'object' || !acc.logged_in)
        return null;
    if (isPresentField(acc.account_id)) {
        const id = cleanId(acc.account_id);
        return id ? `id:${id}` : null;
    }
    if (isPresentField(acc.email)) {
        const email = cleanId(acc.email);
        return email ? `email:${email}` : null;
    }
    return null;
}

// R11-07, R12-09, R13-06 & R14-06:
// - Reject immediately when expected identity is explicitly invalid (`{invalid: true}`) or any present
//   source tag fails validation.
// - When the signed-in account carries an explicit `account_id`, tagged sources MUST carry a matching
//   `account_id` (never email-only tags).
// - When `requireTag` is true (all stale-cache reuses), untagged payloads are strictly rejected.
export function accountMatches(source, expected, {requireTag = false} = {}) {
    if (expected && typeof expected === 'object' && expected.invalid === true)
        return false;
    if (!source || typeof source !== 'object')
        return !requireTag;
    const rawId = isPresentField(source.account_id);
    const rawEmail = isPresentField(source.account_email);
    const rawAny = isPresentField(source.account);
    const srcId = cleanId(source.account_id);
    const srcEmail = cleanId(source.account_email);
    const srcAny = cleanId(source.account);
    if ((rawId && !srcId) || (rawEmail && !srcEmail) || (rawAny && !srcAny))
        return false;
    const hasTag = Boolean(srcId || srcEmail || srcAny);
    if (expected === '__apikey__')
        return !hasTag;
    if (!expected)
        return !requireTag;
    if (!hasTag)
        return !requireTag;
    if (typeof expected === 'string') {
        const raw = expected.trim();
        if (raw.toLowerCase().startsWith('id:')) {
            const wantId = cleanId(raw.slice(3));
            if (!wantId)
                return false;
            return srcId ? srcId === wantId : Boolean(srcAny && !srcEmail && srcAny === wantId);
        }
        if (raw.toLowerCase().startsWith('email:')) {
            const wantEmail = cleanId(raw.slice(6));
            if (!wantEmail || srcId)
                return false;
            return (srcEmail ?? srcAny) === wantEmail;
        }
        const exp = cleanId(raw);
        if (!exp)
            return false;
        return (srcId ?? srcEmail ?? srcAny) === exp;
    }
    const expId = cleanId(expected.accountId);
    const expEmail = cleanId(expected.email);
    if (!expId && !expEmail)
        return !requireTag;
    if (expId) {
        if (srcId)
            return srcId === expId && (!srcEmail || !expEmail || srcEmail === expEmail);
        if (srcAny && !srcEmail)
            return srcAny === expId;
        return false;
    }
    if (srcId)
        return false;
    if (srcEmail && srcEmail !== expEmail)
        return false;
    if (srcAny && srcAny !== expEmail)
        return false;
    return true;
}

// Strict post-switch identity confirmation (R5-02, R6-05, R6-06):
// Clear _switchPending ONLY on affirmative observation === 'verified':
//   1. Verified signed-in with valid non-empty account identity (email/account_id),
//   2. Verified API-key authentication (email may be null; separate terminal state), OR
//   3. Explicitly verified signed-out (logged_in === false).
export function isVerifiedPostSwitchAccount(acc) {
    if (!acc || typeof acc !== 'object' || acc.error)
        return false;
    if (acc.observation !== 'verified')
        return false;
    if (acc.logged_in === true) {
        if (isApiKeyMethod(acc.auth_method ?? acc.type) || isExternalCodexAccount(acc.type))
            return true;
        return accountIdentity(acc) !== null;
    }
    if (acc.logged_in === false)
        return true;
    return false;
}

export function accountModel(key, acc, isPending = false) {
    if ((!acc || typeof acc !== 'object') && isPending) {
        return {
            state: 'loading',
            loggedIn: false,
            loading: true,
            unavailable: false,
            isApiKey: false,
            identityInvalid: false,
            canSwitch: false,
            identity: null,
            title: 'Checking account…',
            plan: null,
            meta: '',
        };
    }
    acc = acc && typeof acc === 'object' ? acc : {};
    if (acc.logged_in) {
        const rawMethod = key === 'codex' ? acc.type : acc.auth_method;
        const apiKey = isApiKeyMethod(rawMethod);
        const method = authLabel(rawMethod);
        if (key === 'codex' && isExternalCodexAccount(rawMethod)) {
            return {
                state: 'external', loggedIn: true, loading: false, unavailable: false,
                isApiKey: false, identityInvalid: false, canSwitch: false, identity: null,
                title: method, plan: null, meta: 'External credentials',
            };
        }
        const email = acc.email ? sanitizeLabel(acc.email, 120) : null;
        // Neon R15-01, Astra R15-10 & R16-04: Compare normalized org against email separately, then redact
        // the UNCOLLAPSED, UNCLIPPED rawOrg BEFORE sanitizeLabel(..., 120) so multiline YAML and >120-char
        // secrets are scrubbed before whitespace collapsing or clipping.
        const rawOrg = typeof acc.org === 'string' ? acc.org : '';
        const orgCmp = rawOrg ? sanitizeLabel(rawOrg, 256) : null;
        const isDupEmail = Boolean(email && orgCmp && orgCmp.toLowerCase() === email.toLowerCase());
        const org = !isDupEmail && rawOrg
            ? sanitizeLabel(redactText(rawOrg, {redactEmails: false}), 120) || null
            : null;
        const rawIdPresent = !apiKey && isPresentField(acc.account_id);
        const validId = apiKey ? null : cleanId(acc.account_id);
        const rawEmailPresent = !apiKey && isPresentField(acc.email);
        const validEmail = apiKey ? null : cleanId(acc.email);
        // R13-06 & R14-06: Preserve explicit invalid-identity state whenever a present account_id (or sole email) fails validation.
        const identityInvalid = (rawIdPresent && !validId) || (!rawIdPresent && rawEmailPresent && !validEmail);
        return {
            state: apiKey ? 'api_key' : 'signed_in',
            loggedIn: true,
            loading: false,
            unavailable: false,
            isApiKey: apiKey,
            identityInvalid,
            canSwitch: !apiKey,
            identity: (apiKey || identityInvalid) ? null : accountIdentity(acc),
            accountId: (apiKey || identityInvalid) ? null : validId,
            accountEmail: (apiKey || identityInvalid) ? null : validEmail,
            title: email || (apiKey ? 'API key' : 'Signed in'),
            plan: (apiKey || identityInvalid) ? null : planName(acc.plan),
            meta: apiKey && !email
                ? (org || 'Environment key')
                : [org, method].filter(Boolean).join(' · '),
        };
    }
    if (acc.error || acc.observation === 'unavailable' || acc.observation === 'unverified') {
        return {
            state: 'unavailable',
            loggedIn: false,
            loading: false,
            unavailable: true,
            isApiKey: false,
            identityInvalid: false,
            canSwitch: false,
            identity: null,
            title: 'Account status unavailable',
            plan: null,
            meta: acc.error ? clip(redactText(acc.error), 160) : 'Refresh to verify active account',
        };
    }
    return {
        state: 'signed_out',
        loggedIn: false,
        loading: false,
        unavailable: false,
        isApiKey: false,
        identityInvalid: false,
        canSwitch: true,
        identity: null,
        title: 'Not signed in',
        plan: null,
        meta: LOGIN_HINTS[key] ?? 'Log in to see your limits',
    };
}
