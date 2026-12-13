//! Text sanitization, secret redaction, ANSI stripping, and civil-calendar / ISO-8601 time helpers.

use crate::system::now;
use std::borrow::Cow;

fn is_c1_introducer(bytes: &[u8], i: usize) -> bool {
    i + 1 < bytes.len()
        && bytes[i] == 0xc2
        && matches!(bytes[i + 1], 0x90 | 0x98 | 0x9b | 0x9d | 0x9e | 0x9f)
}

fn skip_csi_body(bytes: &[u8], mut i: usize) -> usize {
    // Parameter bytes (0x30..=0x3f, including colon SGR `c49`/`c61`), intermediate (0x20..=0x2f), final (0x40..=0x7e).
    while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
        i += 1;
    }
    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
        i += 1;
    }
    i
}

fn skip_string_escape_body(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == 0x07 {
            return i + 1;
        }
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                return i + 2;
            }
            // Leave bare ESC unconsumed if NOT ST (`\x1b\\`) so a subsequent CSI/OSC starts cleanly (`c55`)!
            return i;
        }
        if bytes[i] == 0xc2 && i + 1 < bytes.len() {
            if bytes[i + 1] == 0x9c {
                return i + 2; // 8-bit ST (`\u{009c}`)
            }
            if is_c1_introducer(bytes, i) {
                return i; // Leave next C1 introducer unconsumed!
            }
        }
        i += 1;
    }
    i
}

/// Remove 7-bit ANSI CSI/OSC/DCS/SOS/PM/APC AND 8-bit C1 escape sequences (`\u{009b}` CSI,
/// `\u{009d}` OSC, `\u{0090}` DCS, `\u{0098}` SOS, `\u{009e}` PM, `\u{009f}` APC); borrows `s`
/// without allocating when no ESC or C1 lead byte is present (`c49`, `c55`, `c61`, R11-02).
pub fn strip_ansi(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    if !bytes.contains(&0x1b) && !bytes.contains(&0xc2) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'[' => {
                        i = skip_csi_body(bytes, i + 2);
                        continue;
                    }
                    b']' | b'P' | b'X' | b'^' | b'_' => {
                        i = skip_string_escape_body(bytes, i + 2);
                        continue;
                    }
                    _ => {
                        // ECMA-48 2-/3-byte ESC sequences: ESC + optional intermediates (0x20..=0x2F)
                        // + final byte (0x30..=0x7E), e.g. `tput sgr0` (`\x1b(B`), `\x1b7`, `\x1b=` (`c84`, `c85`).
                        let mut j = i + 1;
                        while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                            j += 1;
                        }
                        if j < bytes.len() && (0x30..=0x7e).contains(&bytes[j]) {
                            i = j + 1;
                            continue;
                        }
                        i = if j < bytes.len() && bytes[j] == 0x1b {
                            j
                        } else {
                            j.max(i + 1)
                        };
                        continue;
                    }
                }
            }
            i += 1;
            continue;
        }
        if bytes[i] == 0xc2 && i + 1 < bytes.len() {
            match bytes[i + 1] {
                0x9b => {
                    i = skip_csi_body(bytes, i + 2);
                    continue;
                }
                0x9d | 0x90 | 0x98 | 0x9e | 0x9f => {
                    i = skip_string_escape_body(bytes, i + 2);
                    continue;
                }
                0x9c => {
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

/// Decode untrusted external bytes preserving raw 8-bit C1 bytes (`0x80..=0x9F`) as their
/// Unicode C1 codepoints (`U+0080..=U+009F`) instead of `U+FFFD` so `strip_ansi()` strips raw
/// 8-bit CSI (`0x9B`), OSC (`0x9D`), DCS (`0x90`), ST (`0x9C`), etc. BEFORE credential
/// classification (`R12-02`, `Neon R12-04`).
pub fn decode_untrusted_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for &b in chunk.invalid() {
            if (0x80..=0x9f).contains(&b) {
                out.push(char::from(b));
            } else {
                out.push('\u{FFFD}');
            }
        }
    }
    out
}

/// Strip ANSI escapes AND pre-normalize forbidden C0/C1 controls + Unicode BiDi override/isolate
/// marks BEFORE credential classification while preserving `\n`, `\r`, and `\t` layout for
/// structured YAML/JSON/HTTP scanners (`c50`, R10-02).
fn normalize_before_redaction(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        if matches!(c, '\n' | '\r' | '\t') || !is_forbidden_char(c) {
            out.push(c);
        }
    }
    out
}

/// Control characters (C0, DEL, C1) and Unicode BiDi override/isolate characters.
pub fn is_forbidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Sanitize external display text: strip ANSI, C0/C1 controls, and Unicode BiDi overrides,
/// collapse whitespace to single spaces, and cap at `max_chars`.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let stripped = strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len().min(max_chars));
    let mut prev_ws = true;
    let mut count = 0usize;
    for c in stripped.chars() {
        if is_forbidden_char(c) {
            if matches!(c, '\n' | '\r' | '\t') && !prev_ws && count < max_chars {
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
            continue;
        }
        if c.is_whitespace() {
            if !prev_ws && count < max_chars {
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
            continue;
        }
        if count >= max_chars {
            break;
        }
        out.push(c);
        count += 1;
        prev_ws = false;
    }
    out.trim_end().to_string()
}

const SECRET_FIELD_KEYS: &[&str] = &[
    "token",
    "access_token",
    "accesstoken",
    "refresh_token",
    "refreshtoken",
    "id_token",
    "idtoken",
    "api_key",
    "apikey",
    "api-key",
    "x-api-key",
    "x_api_key",
    "xapikey",
    "secret",
    "client_secret",
    "clientsecret",
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "authorization",
    "proxy-authorization",
    "proxy_authorization",
    "proxyauthorization",
    "cookie",
    "set-cookie",
    "set_cookie",
    "setcookie",
    "session",
    "sessionid",
    "sessiontoken",
    "sid",
    "auth",
    "authtoken",
    "bearertoken",
    "sig",
    "signature",
    "credential",
    "credentials",
    "private_key",
    "privatekey",
    "jwt",
    "oauth",
    "bearer",
    "key",
    "x-amz-security-token",
    "x_amz_security_token",
    "xamzsecuritytoken",
    "x-amz-signature",
    "x_amz_signature",
    "xamzsignature",
    "x-goog-signature",
    "x_goog_signature",
    "xgoogsignature",
    "x-goog-credential",
    "x_goog_credential",
    "xgoogcredential",
];

const SECRET_FIELD_SUFFIXES: &[&str] = &[
    "_token",
    "-token",
    "_secret",
    "-secret",
    "_key",
    "-key",
    "_password",
    "-password",
    "_passwd",
    "-passwd",
    "_pwd",
    "-pwd",
    "_passphrase",
    "-passphrase",
    "_cookie",
    "-cookie",
    "_credential",
    "-credential",
    "_credentials",
    "-credentials",
    "_authorization",
    "-authorization",
    "_signature",
    "-signature",
    "_auth",
    "-auth",
    "_sig",
    "-sig",
    "_sid",
    "-sid",
    "_session",
    "-session",
];

const SECRET_TOKEN_PREFIXES: &[&str] = &[
    "sk-", "ya29.", "AIza", "tskey-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "xoxb-", "xoxp-",
    "xoxa-", "xoxr-", "xoxs-",
];

fn is_secret_field_key(key: &str) -> bool {
    let kl = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    if kl.is_empty() {
        return false;
    }
    let stripped = kl.trim_start_matches(['-', '_']);
    if stripped.is_empty() {
        return false;
    }
    SECRET_FIELD_KEYS.contains(&kl.as_str())
        || SECRET_FIELD_KEYS.contains(&stripped)
        || SECRET_FIELD_SUFFIXES.iter().any(|suf| kl.ends_with(suf))
}

const AUTH_SCHEMES: &[&str] = &[
    "bearer",
    "basic",
    "token",
    "digest",
    "apikey",
    "api-key",
    "oauth",
    "oauth2",
    "negotiate",
    "ntlm",
    "hoba",
    "mutual",
    "aws4-hmac-sha256",
    "scram-sha-256",
    "scram-sha-1",
    "dpop",
    "vapid",
    "hawk",
    "mac",
    "signature",
];

fn is_auth_scheme_key(key: &str) -> bool {
    let kl = key.to_ascii_lowercase();
    let stripped = kl.trim_start_matches(['-', '_']);
    matches!(
        stripped,
        "authorization"
            | "proxy-authorization"
            | "proxy_authorization"
            | "proxyauthorization"
            | "auth"
    ) || kl.ends_with("_auth")
        || kl.ends_with("-auth")
        || kl.ends_with("_authorization")
        || kl.ends_with("-authorization")
}

fn is_auth_scheme_word(w: &str) -> bool {
    AUTH_SCHEMES.contains(&w.to_ascii_lowercase().as_str())
}

/// True when `tok` looks like a separate `key=value` or `key:value` assignment, NOT Base64
/// trailing `=`/`==` padding even when followed by sentence punctuation (`Q0FOQVJZX1RFU1Q=.`, `c45`/`c59`).
fn looks_like_next_assignment(tok: &str) -> bool {
    let stripped = tok.trim_end_matches(['.', '!', '?', ')', ']', '}', ',', ';']);
    let core = stripped.trim_end_matches('=');
    !core.is_empty() && (core.contains('=') || core.contains(':'))
}

/// Schemes whose HTTP Authorization credentials may contain comma-separated `param="val"` pairs
/// (`c42`, `c57`, `c58`, R11-01).
fn is_parameterized_auth_scheme(w: &str) -> bool {
    matches!(
        w.to_ascii_lowercase().as_str(),
        "digest"
            | "aws4-hmac-sha256"
            | "oauth"
            | "oauth2"
            | "hawk"
            | "hoba"
            | "mutual"
            | "scram-sha-256"
            | "scram-sha-1"
            | "vapid"
            | "dpop"
            | "mac"
            | "signature"
    )
}

/// Bounded O(1) probe: if `bytes[pos..]` starts a `key=val` or `key:val` assignment (supporting
/// bounded horizontal whitespace on BOTH sides of `:` / `=` for secret keys, CLI/underscore-prefixed
/// secret keys like `--api-key=` / `_service_token=` (`R16-03`), and preserving Base64 trailing
/// `=`/`=.` padding distinction, `c45`, `c59`, `c67`–`c72`), returns the ASCII key slice.
fn probe_assignment_key_at<'a>(s: &'a str, bytes: &[u8], pos: usize) -> Option<&'a str> {
    if pos >= bytes.len() {
        return None;
    }
    let starts_prefix = matches!(bytes[pos], b'-' | b'_');
    if !bytes[pos].is_ascii_alphabetic() && !starts_prefix {
        return None;
    }
    let limit = (pos + 64).min(bytes.len());
    let mut ke = pos;
    while ke < limit && is_key_ident_byte(bytes[ke]) {
        ke += 1;
    }
    if ke == pos || (ke < bytes.len() && is_key_ident_byte(bytes[ke])) {
        return None;
    }
    let key = &s[pos..ke];
    // Prefixed keys (`--api-key`, `_service_token`) match ONLY when recognized as secret keys
    // (never matching pure numbers/dashes like `-1:`, `--:`, or non-secret CLI flags inside plain prose).
    if starts_prefix && !is_secret_field_key(key) {
        return None;
    }
    let mut j = ke;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b':' {
        return Some(key);
    }
    if bytes[j] == b'=' {
        // Spaced `key = ...` or `key\t=\t...` is always an assignment (`c70`, `c72`).
        if j > ke {
            return Some(key);
        }
        let after = j + 1;
        if after >= bytes.len() {
            return None;
        }
        if matches!(bytes[after], b' ' | b'\t') {
            // Unspaced-left, spaced-right `password= "CANARY"` / `password= CANARY` (`c67`, `c71`):
            // recognize when LHS is a known secret field key followed by a value (never matching
            // Base64 padded tokens like `Q0FOQVJZX1RFU1Q= ok`).
            if !is_secret_field_key(key) {
                return None;
            }
            let mut v = after;
            while v < bytes.len() && matches!(bytes[v], b' ' | b'\t') {
                v += 1;
            }
            if v < bytes.len()
                && !matches!(bytes[v], b'\r' | b'\n' | b',' | b';' | b')' | b']' | b'}')
            {
                return Some(key);
            }
            return None;
        }
        // Reject Base64 padding `abc=` / `abc==` / `abc=.`: require a non-`=` non-punctuation char.
        if !matches!(
            bytes[after],
            b'=' | b'\r' | b'\n' | b'.' | b'!' | b'?' | b',' | b';' | b')' | b']' | b'}'
        ) {
            return Some(key);
        }
    }
    None
}

/// Bounded O(1) probe: returns the quoted identifier key ONLY when `bytes[pos]` starts a quoted
/// key immediately followed (after optional horizontal whitespace) by `:` or `=` (`c73`, `c83`).
fn probe_quoted_key_with_sep<'a>(s: &'a str, bytes: &[u8], pos: usize) -> Option<&'a str> {
    if pos >= bytes.len() || !matches!(bytes[pos], b'"' | b'\'') {
        return None;
    }
    let key_end = probe_quoted_ident_key(bytes, pos)?;
    let mut j = key_end;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    (j < bytes.len() && matches!(bytes[j], b':' | b'=')).then_some(&s[pos + 1..key_end - 1])
}

/// True when `bytes[pos..]` starts an independent secret assignment (unquoted OR quoted key,
/// `c60`, `c67`–`c73`).
fn starts_secret_assignment_at(s: &str, bytes: &[u8], pos: usize) -> bool {
    probe_assignment_key_at(s, bytes, pos).is_some_and(is_secret_field_key)
        || probe_quoted_key_with_sep(s, bytes, pos).is_some_and(is_secret_field_key)
}

/// True when `tok` looks like the non-`=` prefix of a single-`=`-padded canonical RFC 4648 Base64
/// credential (`len >= 15`, `(len + 1) % 4 == 0`, strict `[A-Za-z0-9+/]`, canonical single-`=` last
/// char with zero pad bits `[AEIMQUYcgkosw048]`, and at least one digit/`+`/`/`, e.g. `Q0FOQVJZX1RFU1Q`,
/// `c117`), NEVER matching camelCase or lowercase identifier words like `accessKeyId`, `projectName`,
/// `account`, or `id` (`c137`, `c138`, `c145`, `c146`, `c155`, `R19-01`).
fn is_plausible_b64_single_pad_prefix(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() >= 15
        && (b.len() + 1).is_multiple_of(4)
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(*c, b'+' | b'/'))
        && matches!(
            b[b.len() - 1],
            b'A' | b'E'
                | b'I'
                | b'M'
                | b'Q'
                | b'U'
                | b'Y'
                | b'c'
                | b'g'
                | b'k'
                | b'o'
                | b's'
                | b'w'
                | b'0'
                | b'4'
                | b'8'
        )
        && b.iter()
            .any(|c| c.is_ascii_digit() || matches!(*c, b'+' | b'/'))
}

/// Bounded O(1) check: when `v_start` begins an assignment (`key=val` / `"key":val`), returns true
/// if that assignment's value is immediately followed (after optional horizontal whitespace) by `,`
/// (indicating comma-chained parameterized auth params like `id= password="CANARY_A", nonce=CANARY_B`,
/// `c146`/`c147`, `R18-01`, `Neon R18-02`).
fn next_assignment_has_comma_continuation(bytes: &[u8], v_start: usize) -> bool {
    let key_end = if matches!(bytes[v_start], b'"' | b'\'') {
        let Some(ke) = probe_quoted_ident_key(bytes, v_start) else {
            return false;
        };
        ke
    } else {
        let limit = (v_start + 64).min(bytes.len());
        let mut ke = v_start;
        while ke < limit && is_key_ident_byte(bytes[ke]) {
            ke += 1;
        }
        if ke == v_start || (ke < bytes.len() && is_key_ident_byte(bytes[ke])) {
            return false;
        }
        ke
    };
    let mut sep = key_end;
    while sep < bytes.len() && matches!(bytes[sep], b' ' | b'\t') {
        sep += 1;
    }
    if sep >= bytes.len() || !matches!(bytes[sep], b'=' | b':') {
        return false;
    }
    let mut nv = sep + 1;
    while nv < bytes.len() && matches!(bytes[nv], b' ' | b'\t') {
        nv += 1;
    }
    if nv >= bytes.len() {
        return false;
    }
    let nv_end =
        if bytes[nv] == b'\\' && nv + 1 < bytes.len() && matches!(bytes[nv + 1], b'"' | b'\'') {
            scan_escaped_quoted_end(bytes, nv)
        } else if matches!(bytes[nv], b'"' | b'\'') {
            scan_quoted_end(bytes, nv)
        } else {
            let mut e = nv;
            while e < bytes.len()
                && !is_scalar_value_stop(bytes[e])
                && !matches!(bytes[e], b'"' | b'\'' | b'`')
            {
                e += 1;
            }
            e
        };
    let mut ac = nv_end;
    while ac < bytes.len() && matches!(bytes[ac], b' ' | b'\t') {
        ac += 1;
    }
    ac < bytes.len() && bytes[ac] == b','
}

/// Bounded O(1) predicate: true when `bytes[pos..]` starts an auth-scheme parameter
/// (`param = "val"` or `param=val`, with optional horizontal whitespace on BOTH sides of `=`),
/// while preserving Base64 trailing `=`/`=.` padding (`c45`, `c59`, `c74`, `c75`, `c87`–`c91`,
/// `c100`–`c104`, `c110`–`c117`, `c125`–`c132`, `c137`–`c139`, `c145`–`c147`, `c155`–`c157`).
fn probe_auth_param_at(s: &str, bytes: &[u8], pos: usize) -> bool {
    if pos >= bytes.len() || !bytes[pos].is_ascii_alphabetic() {
        return false;
    }
    let limit = (pos + 64).min(bytes.len());
    let mut ke = pos;
    while ke < limit && is_key_ident_byte(bytes[ke]) {
        ke += 1;
    }
    if ke == pos || (ke < bytes.len() && is_key_ident_byte(bytes[ke])) {
        return false;
    }
    let mut eq_pos = ke;
    while eq_pos < bytes.len() && matches!(bytes[eq_pos], b' ' | b'\t') {
        eq_pos += 1;
    }
    if eq_pos >= bytes.len() || bytes[eq_pos] != b'=' {
        return false;
    }
    let mut v_start = eq_pos + 1;
    while v_start < bytes.len() && matches!(bytes[v_start], b' ' | b'\t') {
        v_start += 1;
    }
    if v_start >= bytes.len() {
        return false;
    }
    // Reject Base64 padding `abc=` / `abc==` / `abc=.` when no whitespace precedes `=`.
    // R17-01 (`c139`): treat `.`, `!`, `?` as sentence-ending punctuation ONLY when followed by
    // whitespace, EOF, or delimiter — NEVER when followed by value chars like `id=.opaque`!
    if eq_pos == ke && v_start == eq_pos + 1 {
        if matches!(
            bytes[v_start],
            b'=' | b'\r' | b'\n' | b',' | b';' | b')' | b']' | b'}'
        ) {
            return false;
        }
        if matches!(bytes[v_start], b'.' | b'!' | b'?')
            && (v_start + 1 >= bytes.len()
                || matches!(
                    bytes[v_start + 1],
                    b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b')' | b']' | b'}'
                ))
        {
            return false;
        }
    }
    // R15-01 / R16-01 / R17-01 / R18-01 / Neon R18-02: ONLY when horizontal whitespace follows `=`
    // (`v_start > eq_pos + 1`):
    // - If `v_start` begins an assignment whose value is followed by `,` (comma-chained auth params,
    //   `c146`/`c147`), ACCEPT immediately so `scan_parameterized_auth_end` redacts the full param list!
    // - Otherwise reject independent SECRET assignments (`c112`–`c116`), and reject non-secret
    //   assignments (`host=prod-box`) ONLY when `eq_pos == ke` AND `&s[pos..ke]` is a plausible
    //   strict Base64 single-pad token (`c117`), so `account= a=CANARY_B` (`c145`) is redacted!
    if v_start > eq_pos + 1 {
        let next_is_secret = starts_secret_assignment_at(s, bytes, v_start);
        let next_is_assign = next_is_secret
            || probe_assignment_key_at(s, bytes, v_start).is_some()
            || probe_quoted_key_with_sep(s, bytes, v_start).is_some();
        if next_is_assign {
            if next_assignment_has_comma_continuation(bytes, v_start) {
                return true;
            }
            if next_is_secret || (eq_pos == ke && is_plausible_b64_single_pad_prefix(&s[pos..ke])) {
                return false;
            }
        }
    }
    if bytes[v_start] == b'\\'
        && v_start + 1 < bytes.len()
        && matches!(bytes[v_start + 1], b'"' | b'\'')
    {
        return true;
    }
    if matches!(bytes[v_start], b'"' | b'\'') {
        return true;
    }
    !is_scalar_value_stop(bytes[v_start])
        && bytes[v_start] != b'`'
        && !(bytes[v_start] == b'\\'
            && v_start + 1 < bytes.len()
            && matches!(bytes[v_start + 1], b'"' | b'\'' | b'\\'))
}

/// Scan a parameterized auth credential (`param="val", param2="val2"` or single value) through
/// `\r`/`\n`/`}`/`]` or an outer JSON closing quote (`c102`, `c103`), honoring quoted and
/// escaped-quoted parameter values (`c42`, `c57`, `c58`, `c100`–`c104`). When `is_cli_flag` is true
/// (`R19-05`, `R20-01`, `c164`), stops before trailing CLI options (`--verbose`, `-v`) outside
/// quotes and skips each horizontal whitespace run once (`i = nxt; continue;`) in strict O(N).
fn scan_parameterized_auth_end(bytes: &[u8], start: usize, is_cli_flag: bool) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if matches!(bytes[i], b'\r' | b'\n' | b'}' | b']') || is_closing_outer_json_quote(bytes, i)
        {
            break;
        }
        if is_cli_flag && matches!(bytes[i], b' ' | b'\t') {
            let mut nxt = i;
            while nxt < bytes.len() && matches!(bytes[nxt], b' ' | b'\t') {
                nxt += 1;
            }
            if nxt < bytes.len()
                && bytes[nxt] == b'-'
                && nxt + 1 < bytes.len()
                && (bytes[nxt + 1] == b'-' || bytes[nxt + 1].is_ascii_alphabetic())
            {
                break;
            }
            i = nxt;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'"' | b'\'') {
            i = scan_escaped_quoted_end(bytes, i);
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'') {
            i = scan_quoted_end(bytes, i);
            continue;
        }
        i += 1;
    }
    i
}

fn is_jwt_segment(seg: &str) -> bool {
    seg.len() >= 8
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// True for standalone 3-segment JWTs (`eyJ<8+>.<8+>.<8+>`), mid-signature truncated 3-segment
/// JWTs (`eyJ<8+>.<12+>.<b64>`), or truncated 2-segment JWTs (`eyJ<8+>.<12+>` or `eyJ<8+>.eyJ<8+>`),
/// regardless of whether the payload starts with `eyJ` or whitespace-padded JSON like `eyA...` (R7-01).
fn is_jwt_token(s: &str) -> bool {
    if !s.starts_with("eyJ") {
        return false;
    }
    let is_b64url = |seg: &str| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let mut parts = s.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), Some(c), None) => {
            is_jwt_segment(a)
                && is_jwt_segment(b)
                && (is_jwt_segment(c) || (b.len() >= 12 && is_b64url(c)))
        }
        (Some(a), Some(b), None, None) => {
            is_jwt_segment(a) && is_jwt_segment(b) && (b.starts_with("eyJ") || b.len() >= 12)
        }
        _ => false,
    }
}

fn is_secret_token(tok: &str) -> bool {
    let clean = tok.trim_end_matches(['.', '!', '?']);
    SECRET_TOKEN_PREFIXES
        .iter()
        .any(|p| clean.starts_with(p) && clean.len() > p.len())
        || is_jwt_token(clean)
}

/// Scan a quoted string starting at `bytes[start]` (`"` or `'`), honoring backslash escapes and
/// YAML doubled single-quote escaping (`''`, `c52`, R10-03).
/// Returns index just after the closing quote (or `bytes.len()` if unterminated).
fn scan_quoted_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if quote == b'\'' && bytes[i] == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            i += 2;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn is_key_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Scan an escaped quoted string `\"...\"` or `\'...\'` starting at `bytes[start]` (`\\`).
/// Uses exact backslash-run parity matching JS `scanEscapedQuotedEnd`:
/// - `bs == 1` (`\"`): closes the inner escaped string at `i + 2`.
/// - even `bs` (`\\"`): stops before the unescaped outer quote at `i + bs`.
/// - odd `bs >= 3` (`\\\"`): inner escaped quote inside JSON-in-JSON; advances `bs + 1` and continues.
fn scan_escaped_quoted_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start + 1];
    let mut i = start + 2;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let mut bs = 0usize;
            while i + bs < bytes.len() && bytes[i + bs] == b'\\' {
                bs += 1;
            }
            if i + bs < bytes.len() && bytes[i + bs] == quote {
                if bs == 1 {
                    return i + 2;
                }
                if bs.is_multiple_of(2) {
                    return i + bs;
                }
                i += bs + 1;
                continue;
            }
            i += bs;
            continue;
        }
        if bytes[i] == quote || matches!(bytes[i], b'\r' | b'\n') {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

/// Scan a balanced `[...]` or `{...}` JSON container linearly starting at `bytes[start]`,
/// honoring quoted strings and backslash escapes. Returns index past closing delimiter or `bytes.len()`.
fn scan_balanced_container_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = scan_quoted_end(bytes, i);
                continue;
            }
            b'[' | b'{' => depth += 1,
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Incremental O(N) leading-indentation & inline flow-bracket/brace tracker (R9-03, R14-02, R15-02):
/// eliminates per-match backward line scans while distinguishing block-context `[foo]` / `{foo}`
/// (`c108`, `c109`, `c119`) from enclosing inline flow collections (`[password: ...]`, `{"password": ...}`).
struct LineIndentTracker {
    pos: usize,
    indent: usize,
    in_indent: bool,
    bracket_depth: usize,
    brace_depth: usize,
}

impl LineIndentTracker {
    fn new() -> Self {
        Self {
            pos: 0,
            indent: 0,
            in_indent: true,
            bracket_depth: 0,
            brace_depth: 0,
        }
    }

    /// Monotonically advance to `target` in amortized O(1), returning
    /// `(line_indent, in_enclosing_bracket, in_enclosing_brace)`.
    fn advance_to(&mut self, bytes: &[u8], target: usize) -> (usize, bool, bool) {
        while self.pos < target {
            let b = bytes[self.pos];
            if matches!(b, b'\n' | b'\r') {
                self.indent = 0;
                self.in_indent = true;
                self.bracket_depth = 0;
                self.brace_depth = 0;
            } else {
                if self.in_indent {
                    if matches!(b, b' ' | b'\t') {
                        self.indent += 1;
                    } else {
                        self.in_indent = false;
                    }
                }
                match b {
                    b'[' => self.bracket_depth += 1,
                    b']' => self.bracket_depth = self.bracket_depth.saturating_sub(1),
                    b'{' => self.brace_depth += 1,
                    b'}' => self.brace_depth = self.brace_depth.saturating_sub(1),
                    _ => {}
                }
            }
            self.pos += 1;
        }
        (self.indent, self.bracket_depth > 0, self.brace_depth > 0)
    }
}

/// Cached O(1) metadata for the target line immediately following a YAML newline/comment run
/// (`R17-04`, exact 1:1 parity with JS `getDelimTargetMeta`). Prevents quadratic rescanning of
/// indentation and `is_yaml_mapping_key_at` whitespace across repeated rejected `#pwd: x,\n` lines.
#[derive(Clone, Copy)]
struct YamlTargetMeta {
    nl_pos: usize,
    indent: usize,
    content_start: usize,
    is_blank: bool,
    is_dash_ws: bool,
    is_yaml_map_key: bool,
}

/// Monotonic O(N) cache for YAML comment-to-EOL, contiguous blank/`#`-comment run skipping, and
/// target-line metadata (`R9-03`, `R12-07`, `Neon R12-01`, `R17-04`). Guarantees every byte of any
/// blank/comment run or whitespace-heavy mapping key is visited AT MOST ONCE!
#[derive(Default)]
struct YamlScanCache {
    cached_line_end: usize,
    /// Contiguous blank / `#`-comment-only line skip interval `[run_start, run_end)`.
    comment_skip_run: Option<(usize, usize)>,
    /// Contiguous blank-only line skip interval `[run_start, run_end)` for literal/folded blocks.
    blank_skip_run: Option<(usize, usize)>,
    /// Cached metadata for the target line after `nl_pos` (`R17-04`).
    target_meta: Option<YamlTargetMeta>,
}

/// True when `rest` (already trimmed of leading horizontal whitespace) is empty, a YAML
/// comment-only line (`# ...`, `c51`), or a complete YAML block-scalar header line (`|`, `>`,
/// `|-`, `|+`, `>-`, `>+`, optional indent digit `1-9` and chomp `-`/`+` in either order,
/// optional trailing spaces and `# comment` to EOL).
fn is_yaml_block_header_line(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    if bytes.is_empty() || bytes[0] == b'#' {
        return true;
    }
    if !matches!(bytes[0], b'|' | b'>') {
        return false;
    }
    let mut k = 1usize;
    let mut saw_chomp = false;
    let mut saw_digit = false;
    for _ in 0..2 {
        if k >= bytes.len() {
            break;
        }
        if !saw_chomp && matches!(bytes[k], b'-' | b'+') {
            saw_chomp = true;
            k += 1;
        } else if !saw_digit && matches!(bytes[k], b'1'..=b'9') {
            saw_digit = true;
            k += 1;
        } else {
            break;
        }
    }
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
        k += 1;
    }
    k == bytes.len() || bytes[k] == b'#'
}

/// Match a YAML plain-continuation newline, comment-only value line (`: # note\n`, `c51`), OR
/// block-scalar header (`|`, `>`, `|-`, `|+`, `>-`, `>+`, optional indent digit `1-9` and chomp
/// `-`/`+` in either order, optional trailing spaces and `# comment` before `\r`/`\n`).
/// Returns `Some((nl_pos, skip_comments))` where `skip_comments == false` for literal/folded
/// blocks (`|`/`>`, so indented `#` lines are redacted content, `c78`) and `true` for empty/comment
/// value lines (`c65`). Uses `cache` so repeated `#` comments on one line stay strictly O(N).
fn scan_yaml_block_header_nl(
    bytes: &[u8],
    val_start: usize,
    cache: &mut YamlScanCache,
) -> Option<(usize, bool)> {
    if val_start >= bytes.len() {
        return None;
    }
    if matches!(bytes[val_start], b'\r' | b'\n') {
        return Some((val_start, true));
    }
    let (mut k, skip_comments) = if bytes[val_start] == b'#' {
        (val_start, true)
    } else if matches!(bytes[val_start], b'|' | b'>') {
        let mut p = val_start + 1;
        let mut saw_chomp = false;
        let mut saw_digit = false;
        for _ in 0..2 {
            if p >= bytes.len() {
                break;
            }
            if !saw_chomp && matches!(bytes[p], b'-' | b'+') {
                saw_chomp = true;
                p += 1;
            } else if !saw_digit && matches!(bytes[p], b'1'..=b'9') {
                saw_digit = true;
                p += 1;
            } else {
                break;
            }
        }
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        (p, false)
    } else {
        return None;
    };
    if k < bytes.len() && bytes[k] == b'#' {
        if k < cache.cached_line_end {
            k = cache.cached_line_end;
        } else {
            while k < bytes.len() && !matches!(bytes[k], b'\r' | b'\n') {
                k += 1;
            }
            cache.cached_line_end = k;
        }
    }
    (k < bytes.len() && matches!(bytes[k], b'\r' | b'\n')).then_some((k, skip_comments))
}

#[inline]
fn next_line_start(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos >= bytes.len() {
        return None;
    }
    let ls = if bytes[pos] == b'\r' && pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
        pos + 2
    } else if matches!(bytes[pos], b'\n' | b'\r') {
        pos + 1
    } else {
        return None;
    };
    (ls < bytes.len()).then_some(ls)
}

/// Skip any contiguous run of blank lines (and `#`-comment-only lines when `skip_comments == true`)
/// starting at line break `pos`, returning the line break immediately preceding the first non-skipped
/// line (or `bytes.len()` at EOF). Caches the run interval `[run_start, run_end)` in `YamlScanCache`
/// so every byte of any comment/blank run is scanned AT MOST ONCE across the whole pass (R12-07).
fn skip_yaml_intervening_runs(
    bytes: &[u8],
    pos: usize,
    skip_comments: bool,
    cache: &mut YamlScanCache,
) -> usize {
    let slot = if skip_comments {
        &mut cache.comment_skip_run
    } else {
        &mut cache.blank_skip_run
    };
    if let Some((rs, re)) = *slot {
        if pos >= rs && pos < re {
            return re;
        }
    }
    let mut cur = pos;
    while let Some(ls) = next_line_start(bytes, cur) {
        let mut ind = 0usize;
        while ls + ind < bytes.len() && matches!(bytes[ls + ind], b' ' | b'\t') {
            ind += 1;
        }
        let cs = ls + ind;
        if cs >= bytes.len() || matches!(bytes[cs], b'\r' | b'\n') {
            cur = cs;
            continue;
        }
        if skip_comments && bytes[cs] == b'#' {
            let mut cend = cs;
            while cend < bytes.len() && !matches!(bytes[cend], b'\r' | b'\n') {
                cend += 1;
            }
            cur = cend;
            continue;
        }
        break;
    }
    if cur > pos {
        *slot = Some((pos, cur));
    }
    cur
}

/// YAML 1.2 mapping-key precision (`R15-03`, `R16-09`, `c120`, `c121`, `c135`):
/// ONLY `:` followed by whitespace/EOF (or quoted `"key":`) starts a YAML/JSON mapping key;
/// NEVER `=` (`body=CANARY_CONT_EQ`) and NEVER `:` + non-ws (`extra:CANARY_CONT_COL`).
fn is_yaml_mapping_key_at(bytes: &[u8], pos: usize) -> bool {
    if pos >= bytes.len() {
        return false;
    }
    if matches!(bytes[pos], b'"' | b'\'') {
        let Some(key_end) = probe_quoted_ident_key(bytes, pos) else {
            return false;
        };
        let mut j = key_end;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        return j < bytes.len() && bytes[j] == b':';
    }
    if !bytes[pos].is_ascii_alphabetic() {
        return false;
    }
    let limit = (pos + 64).min(bytes.len());
    let mut ke = pos;
    while ke < limit && is_key_ident_byte(bytes[ke]) {
        ke += 1;
    }
    if ke == pos || (ke < bytes.len() && is_key_ident_byte(bytes[ke])) {
        return false;
    }
    let mut j = ke;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b':' {
        return false;
    }
    j + 1 >= bytes.len() || bytes[j + 1].is_ascii_whitespace()
}

/// Compute or reuse cached O(1) metadata for the target line starting after `nl_pos` (`R17-04`).
fn get_yaml_target_meta(
    bytes: &[u8],
    nl_pos: usize,
    cache: &mut YamlScanCache,
) -> Option<YamlTargetMeta> {
    if let Some(meta) = cache.target_meta {
        if meta.nl_pos == nl_pos {
            return Some(meta);
        }
    }
    let line_start = next_line_start(bytes, nl_pos)?;
    let mut indent = 0usize;
    while line_start + indent < bytes.len() && matches!(bytes[line_start + indent], b' ' | b'\t') {
        indent += 1;
    }
    let content_start = line_start + indent;
    let is_blank = content_start >= bytes.len() || matches!(bytes[content_start], b'\r' | b'\n');
    let (is_dash_ws, is_yaml_map_key) = if is_blank {
        (false, false)
    } else {
        (
            bytes[content_start] == b'-'
                && content_start + 1 < bytes.len()
                && matches!(bytes[content_start + 1], b' ' | b'\t'),
            is_yaml_mapping_key_at(bytes, content_start),
        )
    };
    let meta = YamlTargetMeta {
        nl_pos,
        indent,
        content_start,
        is_blank,
        is_dash_ws,
        is_yaml_map_key,
    };
    cache.target_meta = Some(meta);
    Some(meta)
}

/// Consume YAML indented continuation lines strictly deeper than `key_indent` (or same-indent
/// YAML sequence items `- ` when `skip_comments == true`).
/// - When `skip_comments == false` (literal/folded `|`/`>` block scalar, `c78`): ANY non-blank
///   line with `indent > key_indent` is content (even `#CANARY_HASH_BODY`), and any non-blank line
///   with `indent <= key_indent` terminates in O(1).
/// - When `skip_comments == true` (empty/comment/plain continuation, `c64`/`c65`): skips blank and
///   `#`-comment-only lines via O(N) cached run intervals (`R12-07`).
/// - When `stop_on_mapping_key == true` (plain-scalar continuation after `key: val`, `R16-09`):
///   stops before sibling YAML mapping keys (`host: prod-box-c135`, `c135`, `c144`) while still
///   redacting `body=CANARY_CONT_EQ` (`c120`) and `extra:CANARY_CONT_COL` (`c121`)!
fn scan_yaml_block_body(
    bytes: &[u8],
    nl_pos: usize,
    key_indent: usize,
    skip_comments: bool,
    stop_on_mapping_key: bool,
    cache: &mut YamlScanCache,
) -> Option<usize> {
    let mut pos = nl_pos;
    let mut last_content_end: Option<usize> = None;
    while pos < bytes.len() {
        pos = skip_yaml_intervening_runs(bytes, pos, skip_comments, cache);
        let Some(meta) = get_yaml_target_meta(bytes, pos, cache) else {
            break;
        };
        if meta.is_blank {
            pos = meta.content_start;
            continue;
        }
        if stop_on_mapping_key && meta.is_yaml_map_key {
            break;
        }
        let is_seq = skip_comments && meta.indent == key_indent && meta.is_dash_ws;
        if meta.indent <= key_indent && !is_seq {
            break;
        }
        let mut line_end = meta.content_start;
        while line_end < bytes.len() && !matches!(bytes[line_end], b'\r' | b'\n') {
            line_end += 1;
        }
        last_content_end = Some(line_end);
        pos = line_end;
    }
    last_content_end
}

fn is_scalar_value_stop(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b')' | b']' | b'}' | b'&'
    )
}

/// YAML plain-scalar word boundary: unlike `=` URL/form KVs, `)` and `&` are plain content (`c98`),
/// and `]` / `}` are checked contextually against enclosing flow depth (`c108`, `c109`, `c118`, `c119`).
fn is_yaml_plain_word_stop(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b';')
}

/// True when `bytes[pos]` is a `"` closing an outer JSON string (e.g. `{"msg":"password: x","ok":1}`)
/// rather than an interior/attached quote inside a YAML plain scalar (`c96`).
fn is_closing_outer_json_quote(bytes: &[u8], pos: usize) -> bool {
    bytes[pos] == b'"'
        && (pos + 1 >= bytes.len() || matches!(bytes[pos + 1], b',' | b'}' | b']' | b'\r' | b'\n'))
}

enum SecretValueScan {
    Redacted(usize),
    AlreadyRedacted(usize),
    None,
}

/// Scan one complete shell CLI argument token (`R18-03`, `Neon R18-01`, `R19-02`, `R19-03`,
/// `c141`–`c143`, `c148`–`c154`, `c158`–`c163`): consumes leading/embedded commas, balanced `[...]` /
/// `{...}` containers WITH attached suffix fragments, backslash-escaped chars (`\ `, `\"`, `\'`,
/// `\\`), and attached `"..."` / `'...'` quoted fragments, stopping at unescaped whitespace,
/// closing outer JSON quote, or unmatched `;`/`}`/`]`/`)`.
fn scan_cli_arg_token_end(bytes: &[u8], start: usize) -> usize {
    let mut k = start;
    while k < bytes.len() {
        let b = bytes[k];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'}' | b']' | b')') {
            break;
        }
        if is_closing_outer_json_quote(bytes, k) {
            break;
        }
        if matches!(b, b'[' | b'{') {
            k = scan_balanced_container_end(bytes, k);
            continue;
        }
        if b == b'\\' {
            if k + 1 < bytes.len() && matches!(bytes[k + 1], b'"' | b'\'') {
                k = scan_escaped_quoted_end(bytes, k);
            } else if k + 1 < bytes.len() && !matches!(bytes[k + 1], b'\r' | b'\n') {
                k += 2;
            } else {
                k += 1;
            }
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            k = scan_quoted_end(bytes, k);
            continue;
        }
        k += 1;
    }
    k
}

/// Shared O(N) secret value scanner used identically for quoted keys, unquoted keys, and space-separated
/// CLI flags (`sep == b' '`, R8-01..R18-03): handles YAML plain/block-scalar continuations, escaped
/// quotes (`\"...\"`), quoted strings, balanced `[...]`/`{...}` containers, shell CLI arg tokens,
/// multi-word auth schemes (`Digest`, `AWS4-HMAC-SHA256`), custom auth schemes on auth keys, and
/// `<scheme> <credential>` values on ANY secret key.
#[allow(clippy::too_many_arguments)]
fn scan_secret_value_end(
    s: &str,
    bytes: &[u8],
    key: &str,
    sep: u8,
    val_start: usize,
    key_indent: usize,
    in_enclosing_bracket: bool,
    in_enclosing_brace: bool,
    yaml_cache: &mut YamlScanCache,
) -> SecretValueScan {
    if val_start >= bytes.len() {
        return SecretValueScan::None;
    }
    if sep == b':' {
        if let Some((nl_pos, skip_comments)) =
            scan_yaml_block_header_nl(bytes, val_start, yaml_cache)
        {
            if let Some(yaml_end) =
                scan_yaml_block_body(bytes, nl_pos, key_indent, skip_comments, false, yaml_cache)
            {
                return SecretValueScan::Redacted(yaml_end);
            }
        }
    }
    if sep == b' ' {
        if s[val_start..].starts_with("[redacted]") {
            let end = val_start + "[redacted]".len();
            if end == bytes.len()
                || matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\r' | b'\n' | b';' | b'}' | b']' | b')'
                )
            {
                return SecretValueScan::AlreadyRedacted(end);
            }
        }
    } else {
        if bytes[val_start] == b'\\'
            && val_start + 1 < bytes.len()
            && matches!(bytes[val_start + 1], b'"' | b'\'')
        {
            return SecretValueScan::Redacted(scan_escaped_quoted_end(bytes, val_start));
        }
        if matches!(bytes[val_start], b'"' | b'\'') {
            return SecretValueScan::Redacted(scan_quoted_end(bytes, val_start));
        }
        if matches!(bytes[val_start], b'[' | b'{') {
            return SecretValueScan::Redacted(scan_balanced_container_end(bytes, val_start));
        }
        if s[val_start..].starts_with("[redacted]") {
            let end = val_start + "[redacted]".len();
            if end == bytes.len() || is_scalar_value_stop(bytes[end]) {
                return SecretValueScan::AlreadyRedacted(end);
            }
        }
    }
    let mut k = val_start;
    let mut local_bracket_depth = 0usize;
    let mut local_brace_depth = 0usize;
    if sep == b' ' {
        k = scan_cli_arg_token_end(bytes, val_start);
    } else if sep == b':' {
        while k < bytes.len()
            && !is_yaml_plain_word_stop(bytes[k])
            && !is_closing_outer_json_quote(bytes, k)
        {
            if bytes[k] == b'[' {
                local_bracket_depth += 1;
            } else if bytes[k] == b']' {
                if local_bracket_depth > 0 {
                    local_bracket_depth -= 1;
                } else if in_enclosing_bracket {
                    break;
                }
            } else if bytes[k] == b'{' {
                local_brace_depth += 1;
            } else if bytes[k] == b'}' {
                if local_brace_depth > 0 {
                    local_brace_depth -= 1;
                } else if in_enclosing_brace {
                    break;
                }
            } else if bytes[k] == b'\\'
                && k + 1 < bytes.len()
                && matches!(bytes[k + 1], b'"' | b'\'' | b'\\')
            {
                break;
            }
            k += 1;
        }
    } else {
        while k < bytes.len() && !is_scalar_value_stop(bytes[k]) {
            k += 1;
        }
    }
    if k == val_start {
        return SecretValueScan::None;
    }
    let first_tok = &s[val_start..k];
    let is_auth = is_auth_scheme_key(key);
    let is_known_scheme = is_auth_scheme_word(first_tok);
    if is_auth || is_known_scheme {
        let mut m = k;
        while m < bytes.len() && matches!(bytes[m], b' ' | b'\t') {
            m += 1;
        }
        let is_cli = sep == b' ';
        if m > k
            && m < bytes.len()
            && !matches!(bytes[m], b'\r' | b'\n' | b';' | b')' | b']' | b'}' | b'&')
            && (is_cli || bytes[m] != b',')
            && !(bytes[m] == b'-'
                && m + 1 < bytes.len()
                && (bytes[m + 1] == b'-' || (is_cli && bytes[m + 1].is_ascii_alphabetic())))
        {
            let is_bearer_or_basic =
                first_tok.eq_ignore_ascii_case("bearer") || first_tok.eq_ignore_ascii_case("basic");
            if is_parameterized_auth_scheme(first_tok) {
                k = scan_parameterized_auth_end(bytes, m, is_cli);
            } else if !is_bearer_or_basic {
                if probe_auth_param_at(s, bytes, m) {
                    // Parameterized auth params on custom or known schemes (`c74`, `c75`, `c87`–`c91`,
                    // `c100`–`c104`, `c110`, `c111`), EVEN when the first param is itself a secret key!
                    k = scan_parameterized_auth_end(bytes, m, is_cli);
                } else if starts_secret_assignment_at(s, bytes, m) {
                    // Independent secret assignment (`password: ...` or `"password":"..."`): defer to next iteration.
                } else if sep == b' ' {
                    let ve = scan_cli_arg_token_end(bytes, m);
                    let next_tok = &s[m..ve];
                    if ve > m && (is_known_scheme || !looks_like_next_assignment(next_tok)) {
                        k = ve;
                    }
                } else if bytes[m] == b'\\'
                    && m + 1 < bytes.len()
                    && matches!(bytes[m + 1], b'"' | b'\'')
                {
                    k = scan_escaped_quoted_end(bytes, m);
                } else if matches!(bytes[m], b'"' | b'\'') {
                    k = scan_quoted_end(bytes, m);
                } else {
                    let mut ve = m;
                    while ve < bytes.len()
                        && !is_scalar_value_stop(bytes[ve])
                        && !matches!(bytes[ve], b'"' | b'\'' | b'`')
                    {
                        if bytes[ve] == b'\\'
                            && ve + 1 < bytes.len()
                            && matches!(bytes[ve + 1], b'"' | b'\'' | b'\\')
                        {
                            break;
                        }
                        ve += 1;
                    }
                    let next_tok = &s[m..ve];
                    if is_known_scheme || !looks_like_next_assignment(next_tok) {
                        k = ve;
                    }
                }
            } else if starts_secret_assignment_at(s, bytes, m)
                || probe_assignment_key_at(s, bytes, m).is_some()
                || probe_quoted_key_with_sep(s, bytes, m).is_some()
            {
                // Bearer/Basic followed directly by an independent assignment (`c60`, `c67`–`c73`,
                // or `authorization=Bearer host=prod-box`): stop before the next KV!
            } else if sep == b' ' {
                let ve = scan_cli_arg_token_end(bytes, m);
                if ve > m {
                    k = ve;
                }
            } else if bytes[m] == b'\\'
                && m + 1 < bytes.len()
                && matches!(bytes[m + 1], b'"' | b'\'')
            {
                k = scan_escaped_quoted_end(bytes, m);
            } else if matches!(bytes[m], b'"' | b'\'') {
                k = scan_quoted_end(bytes, m);
            } else {
                let mut ve = m;
                while ve < bytes.len()
                    && !is_scalar_value_stop(bytes[ve])
                    && !matches!(bytes[ve], b'"' | b'\'' | b'`')
                {
                    if bytes[ve] == b'\\'
                        && ve + 1 < bytes.len()
                        && matches!(bytes[ve + 1], b'"' | b'\'' | b'\\')
                    {
                        break;
                    }
                    ve += 1;
                }
                k = ve;
            }
        }
    }
    // R11-03..R15-03: For `:`-separated YAML plain scalars (`c63`, `c64`, `c79`–`c83`, `c93`–`c98`,
    // `c105`–`c109`, `c118`–`c123`), consume plain scalar words, embedded `[foo]` / `{foo}` in block
    // context, interior/attached quotes & apostrophes, `)`/`&`, and comma-/semicolon-separated clauses
    // (including indented continuations after trailing `,` or `;`)!
    if sep == b':' {
        loop {
            let mut m = k;
            while m < bytes.len() && matches!(bytes[m], b' ' | b'\t') {
                m += 1;
            }
            if m >= bytes.len() {
                break;
            }
            if matches!(bytes[m], b'\r' | b'\n') {
                if let Some(yaml_end) =
                    scan_yaml_block_body(bytes, m, key_indent, true, true, yaml_cache)
                {
                    k = yaml_end;
                }
                break;
            }
            if bytes[m] == b',' {
                let mut ac = m + 1;
                while ac < bytes.len() && matches!(bytes[ac], b' ' | b'\t') {
                    ac += 1;
                }
                if ac < bytes.len() && matches!(bytes[ac], b'\r' | b'\n') {
                    // Trailing comma followed by indented YAML continuation (`c93`, `c94`)!
                    if let Some(yaml_end) =
                        scan_yaml_block_body(bytes, ac, key_indent, true, true, yaml_cache)
                    {
                        k = yaml_end;
                    }
                    break;
                }
                if ac >= bytes.len()
                    || bytes[ac] == b';'
                    || (bytes[ac] == b'}' && local_brace_depth == 0 && in_enclosing_brace)
                    || (bytes[ac] == b']' && local_bracket_depth == 0 && in_enclosing_bracket)
                    || is_closing_outer_json_quote(bytes, ac)
                    || probe_assignment_key_at(s, bytes, ac).is_some()
                    || probe_quoted_key_with_sep(s, bytes, ac).is_some()
                {
                    break;
                }
                k = m + 1;
                continue;
            }
            if bytes[m] == b';' {
                // In YAML plain scalars, support indented continuations after trailing `;` (`c106`,
                // `c107`, `c120`, `c121`) AND stop before `;` ONLY on EOF/closer/assignment (`c95`).
                let mut ac = m + 1;
                while ac < bytes.len() && matches!(bytes[ac], b' ' | b'\t') {
                    ac += 1;
                }
                if ac < bytes.len() && matches!(bytes[ac], b'\r' | b'\n') {
                    if let Some(yaml_end) =
                        scan_yaml_block_body(bytes, ac, key_indent, true, true, yaml_cache)
                    {
                        k = yaml_end;
                    }
                    break;
                }
                if ac >= bytes.len()
                    || (bytes[ac] == b'}' && local_brace_depth == 0 && in_enclosing_brace)
                    || (bytes[ac] == b']' && local_bracket_depth == 0 && in_enclosing_bracket)
                    || is_closing_outer_json_quote(bytes, ac)
                    || probe_assignment_key_at(s, bytes, ac).is_some()
                    || probe_quoted_key_with_sep(s, bytes, ac).is_some()
                {
                    break;
                }
                k = m + 1;
                continue;
            }
            if (bytes[m] == b'}' && local_brace_depth == 0 && in_enclosing_brace)
                || (bytes[m] == b']' && local_bracket_depth == 0 && in_enclosing_bracket)
                || (m > k && bytes[m] == b'#')
            {
                break;
            }
            if is_closing_outer_json_quote(bytes, m) {
                break;
            }
            let at_word_boundary = m > k || matches!(bytes[k - 1], b',' | b';');
            if at_word_boundary
                && (probe_assignment_key_at(s, bytes, m).is_some()
                    || probe_quoted_key_with_sep(s, bytes, m).is_some())
            {
                break;
            }
            if bytes[m] == b'\\' && m + 1 < bytes.len() && matches!(bytes[m + 1], b'"' | b'\'') {
                k = scan_escaped_quoted_end(bytes, m);
                continue;
            }
            if bytes[m] == b'"' {
                k = scan_quoted_end(bytes, m);
                continue;
            }
            let mut ve = m;
            while ve < bytes.len()
                && !is_yaml_plain_word_stop(bytes[ve])
                && !is_closing_outer_json_quote(bytes, ve)
            {
                if bytes[ve] == b'[' {
                    local_bracket_depth += 1;
                } else if bytes[ve] == b']' {
                    if local_bracket_depth > 0 {
                        local_bracket_depth -= 1;
                    } else if in_enclosing_bracket {
                        break;
                    }
                } else if bytes[ve] == b'{' {
                    local_brace_depth += 1;
                } else if bytes[ve] == b'}' {
                    if local_brace_depth > 0 {
                        local_brace_depth -= 1;
                    } else if in_enclosing_brace {
                        break;
                    }
                } else if bytes[ve] == b'\\'
                    && ve + 1 < bytes.len()
                    && matches!(bytes[ve + 1], b'"' | b'\'' | b'\\')
                {
                    break;
                }
                ve += 1;
            }
            if ve == m {
                break;
            }
            k = ve;
        }
    }
    SecretValueScan::Redacted(k)
}

/// Bounded O(1) probe for a quoted ASCII identifier key (`<= 64` bytes, `[A-Za-z0-9_-]` only).
/// Prevents O(N^2) rescanning on adversarial inputs with repeated `\"` or rejected quotes (R7-02).
fn probe_quoted_ident_key(bytes: &[u8], start: usize) -> Option<usize> {
    const MAX_KEY_LEN: usize = 64;
    let quote = bytes[start];
    let limit = (start + 1 + MAX_KEY_LEN).min(bytes.len());
    let mut k = start + 1;
    while k < limit {
        if bytes[k] == quote {
            return (k > start + 1).then_some(k + 1);
        }
        if !is_key_ident_byte(bytes[k]) {
            return None;
        }
        k += 1;
    }
    if k < bytes.len() && bytes[k] == quote && k > start + 1 {
        Some(k + 1)
    } else {
        None
    }
}

/// Bounded O(1) probe for an escaped quoted ASCII identifier key `\"key\"` (`<= 64` bytes).
/// Handles JSON-in-JSON error logs like `{"err":"{\"password\":\"SECRET\"}"}` in O(N).
fn probe_escaped_quoted_ident_key(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    const MAX_KEY_LEN: usize = 64;
    if start + 2 >= bytes.len()
        || bytes[start] != b'\\'
        || !matches!(bytes[start + 1], b'"' | b'\'')
    {
        return None;
    }
    let quote = bytes[start + 1];
    let key_start = start + 2;
    let limit = (key_start + MAX_KEY_LEN).min(bytes.len());
    let mut k = key_start;
    while k < limit {
        if bytes[k] == b'\\' && k + 1 < bytes.len() && bytes[k + 1] == quote {
            return (k > key_start).then_some((k, k + 2));
        }
        if !is_key_ident_byte(bytes[k]) {
            return None;
        }
        k += 1;
    }
    if k + 1 < bytes.len() && bytes[k] == b'\\' && bytes[k + 1] == quote && k > key_start {
        Some((k, k + 2))
    } else {
        None
    }
}

/// Pass 1: Strict O(N) escape-aware redaction of quoted JSON/structured secret assignments
/// using the exact same `scan_secret_value_end` logic as unquoted keys (R5-01..R9-03).
fn redact_quoted_json_secrets(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut indent_tracker = LineIndentTracker::new();
    let mut yaml_cache = YamlScanCache::default();
    while i < bytes.len() {
        let matched = if let Some((inner_end, key_end)) = probe_escaped_quoted_ident_key(bytes, i) {
            Some((&s[i + 2..inner_end], key_end, true, bytes[i + 1] as char))
        } else if matches!(bytes[i], b'"' | b'\'') {
            probe_quoted_ident_key(bytes, i)
                .map(|key_end| (&s[i + 1..key_end - 1], key_end, false, bytes[i] as char))
        } else {
            None
        };
        if let Some((key_inner, key_end, escaped, q)) = matched {
            if is_secret_field_key(key_inner) {
                let mut j = key_end;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b':' | b'=') {
                    let sep_byte = bytes[j];
                    let sep = sep_byte as char;
                    j += 1;
                    let after_sep = j;
                    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    // Prefer balanced JSON containers (`[...]`/`{...}`) and quoted strings over
                    // YAML block continuations for quoted JSON keys (`c54`, R10-03), while keeping
                    // quoted YAML block scalars (`"password": |\n  ...`) intact!
                    let mut j_ws = after_sep;
                    while j_ws < bytes.len() && bytes[j_ws].is_ascii_whitespace() {
                        j_ws += 1;
                    }
                    let starts_json_value = j_ws < bytes.len()
                        && (matches!(bytes[j_ws], b'[' | b'{' | b'"' | b'\'')
                            || (bytes[j_ws] == b'\\'
                                && j_ws + 1 < bytes.len()
                                && matches!(bytes[j_ws + 1], b'"' | b'\'')));
                    let (key_indent, in_enclosing_bracket, in_enclosing_brace) =
                        indent_tracker.advance_to(bytes, i);
                    let has_yaml_block = !starts_json_value
                        && sep_byte == b':'
                        && scan_yaml_block_header_nl(bytes, j, &mut yaml_cache)
                            .and_then(|(nl_pos, skip_comments)| {
                                scan_yaml_block_body(
                                    bytes,
                                    nl_pos,
                                    key_indent,
                                    skip_comments,
                                    false,
                                    &mut yaml_cache,
                                )
                            })
                            .is_some();
                    if !has_yaml_block {
                        j = j_ws;
                    }
                    match scan_secret_value_end(
                        s,
                        bytes,
                        key_inner,
                        sep_byte,
                        j,
                        key_indent,
                        in_enclosing_bracket,
                        in_enclosing_brace,
                        &mut yaml_cache,
                    ) {
                        SecretValueScan::Redacted(val_end) => {
                            if escaped {
                                out.push('\\');
                            }
                            out.push(q);
                            out.push_str(key_inner);
                            if escaped {
                                out.push('\\');
                            }
                            out.push(q);
                            out.push(sep);
                            if escaped {
                                out.push_str("\\\"[redacted]\\\"");
                            } else {
                                out.push_str("\"[redacted]\"");
                            }
                            i = val_end;
                            continue;
                        }
                        SecretValueScan::AlreadyRedacted(end) => {
                            out.push_str(&s[i..end]);
                            i = end;
                            continue;
                        }
                        SecretValueScan::None => {}
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Pass 3: Strict O(N) escape-aware redaction of unquoted secret assignments using the exact same
/// `scan_secret_value_end` logic as quoted keys (R6-01..R9-03).
///
/// Runs AFTER `redact_http_headers` so full multi-token HTTP headers are scrubbed to EOL first.
fn redact_unquoted_assignments(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut indent_tracker = LineIndentTracker::new();
    let mut yaml_cache = YamlScanCache::default();
    while i < bytes.len() {
        if is_key_ident_byte(bytes[i]) && (i == 0 || !is_key_ident_byte(bytes[i - 1])) {
            let mut key_end = i;
            while key_end < bytes.len() && is_key_ident_byte(bytes[key_end]) {
                key_end += 1;
            }
            let key_word = &s[i..key_end];
            if is_secret_field_key(key_word) {
                let mut j = key_end;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                    let sep_byte = bytes[j];
                    let sep_pos = j;
                    j += 1;
                    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    // R19-02 (`c158`–`c160`): Route attached `--<secret-flag>=<value>` through the
                    // unified shell CLI argument scanner (`sep == b' '`) so leading/embedded commas
                    // and attached balanced-container suffixes redact identically to `--<flag> <value>`.
                    let scan_sep = if key_word.starts_with("--")
                        && sep_byte == b'='
                        && j == sep_pos + 1
                        && j < bytes.len()
                        && !matches!(bytes[j], b'\r' | b'\n')
                    {
                        b' '
                    } else {
                        sep_byte
                    };
                    let (key_indent, in_enclosing_bracket, in_enclosing_brace) =
                        indent_tracker.advance_to(bytes, i);
                    match scan_secret_value_end(
                        s,
                        bytes,
                        key_word,
                        scan_sep,
                        j,
                        key_indent,
                        in_enclosing_bracket,
                        in_enclosing_brace,
                        &mut yaml_cache,
                    ) {
                        SecretValueScan::Redacted(val_end) => {
                            out.push_str(key_word);
                            out.push('=');
                            out.push_str("[redacted]");
                            i = val_end;
                            continue;
                        }
                        SecretValueScan::AlreadyRedacted(end) => {
                            out.push_str(&s[i..end]);
                            i = end;
                            continue;
                        }
                        SecretValueScan::None => {}
                    }
                } else if key_word.starts_with("--")
                    && j > key_end
                    && j < bytes.len()
                    && !matches!(bytes[j], b'\r' | b'\n' | b';' | b'}' | b']' | b')')
                    && !is_closing_outer_json_quote(bytes, j)
                    && !(bytes[j] == b'-'
                        && j + 1 < bytes.len()
                        && (bytes[j + 1] == b'-' || bytes[j + 1].is_ascii_alphabetic()))
                {
                    // R17-03 / R18-02 / R18-03 / Neon R18-01 (`c141`–`c143`, `c148`–`c154`):
                    // Space-separated CLI credential arguments (shell args incl. leading/embedded
                    // commas, escaped spaces, attached quotes, balanced JSON containers, & schemes).
                    let (key_indent, in_enclosing_bracket, in_enclosing_brace) =
                        indent_tracker.advance_to(bytes, i);
                    match scan_secret_value_end(
                        s,
                        bytes,
                        key_word,
                        b' ',
                        j,
                        key_indent,
                        in_enclosing_bracket,
                        in_enclosing_brace,
                        &mut yaml_cache,
                    ) {
                        SecretValueScan::Redacted(val_end) => {
                            out.push_str(key_word);
                            out.push(' ');
                            out.push_str("[redacted]");
                            i = val_end;
                            continue;
                        }
                        SecretValueScan::AlreadyRedacted(end) => {
                            out.push_str(&s[i..end]);
                            i = end;
                            continue;
                        }
                        SecretValueScan::None => {}
                    }
                }
            }
            out.push_str(key_word);
            i = key_end;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Pass 2: Redact complete HTTP `Proxy-Authorization:`, `Authorization:`, `Set-Cookie:`,
/// `Cookie:`, and `X-Api-Key:` header values through end-of-line so multi-item headers and
/// non-Bearer proxy auth tokens never leak, including inside quoted/JSON error wrappers (R4-01, R5-01).
///
/// Leaves empty or YAML block-scalar header lines (`authorization: |-`, `authorization:\n  ...`)
/// untouched so Pass 3's unified YAML scanner redacts the header AND all indented continuations
/// together (`c38`, R9-01).
fn redact_http_headers(s: &str) -> String {
    const HEADERS: &[(&str, &str)] = &[
        ("proxy-authorization", "Proxy-Authorization"),
        ("proxy_authorization", "Proxy-Authorization"),
        ("authorization", "Authorization"),
        ("set-cookie", "Set-Cookie"),
        ("cookie", "Cookie"),
        ("x-api-key", "X-Api-Key"),
        ("x_api_key", "X-Api-Key"),
    ];
    let lines: Vec<&str> = s
        .split('\n')
        .map(|raw| raw.strip_suffix('\r').unwrap_or(raw))
        .collect();
    let line_indent = |l: &str| l.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
    let mut lines_out = Vec::with_capacity(lines.len());
    let mut in_folded_header = false;
    // Monotonic O(1)-amortized lookahead pointers for YAML continuation verification (`c99`, R13-02).
    let mut next_nonblank = 0usize;
    let mut next_noncomment = 0usize;

    for (idx, &line) in lines.iter().enumerate() {
        if in_folded_header {
            let starts_ws = line
                .as_bytes()
                .first()
                .is_some_and(|b| matches!(b, b' ' | b'\t'));
            if starts_ws && !line.trim().is_empty() {
                // RFC 7230 folded header continuation line: swallow along with the redacted header.
                continue;
            }
            in_folded_header = false;
        }
        let cur_indent = line_indent(line);
        let lower = line.to_ascii_lowercase();
        let mut cut: Option<(usize, &str)> = None;
        for &(needle, canonical) in HEADERS {
            let mut search_from = 0usize;
            while let Some(rel) = lower[search_from..].find(needle) {
                let pos = search_from + rel;
                let prev_ok = pos == 0
                    || matches!(
                        lower.as_bytes()[pos - 1],
                        b' ' | b'\t' | b',' | b'(' | b'[' | b'{' | b';' | b'"' | b'\''
                    );
                let after = pos + needle.len();
                let rest = &lower[after..];
                let ws_len = rest.bytes().take_while(|b| b.is_ascii_whitespace()).count();
                if prev_ok && rest.as_bytes().get(ws_len) == Some(&b':') {
                    let after_colon = rest[ws_len + 1..].trim_start_matches([' ', '\t']);
                    let defer_yaml = if is_yaml_block_header_line(after_colon) {
                        // R13-02 (`c99`): Defer to Pass 3 ONLY when an indented YAML body actually
                        // follows on subsequent lines; single-line `Cookie: # CANARY_CK1; ...`
                        // MUST be redacted here through end-of-line!
                        let is_block_scalar =
                            after_colon.starts_with('|') || after_colon.starts_with('>');
                        if is_block_scalar {
                            next_nonblank = next_nonblank.max(idx + 1);
                            while next_nonblank < lines.len()
                                && lines[next_nonblank].trim().is_empty()
                            {
                                next_nonblank += 1;
                            }
                            next_nonblank < lines.len()
                                && line_indent(lines[next_nonblank]) > cur_indent
                        } else {
                            next_noncomment = next_noncomment.max(idx + 1);
                            while next_noncomment < lines.len() {
                                let t = lines[next_noncomment].trim_start_matches([' ', '\t']);
                                if t.is_empty() || t.starts_with('#') {
                                    next_noncomment += 1;
                                } else {
                                    break;
                                }
                            }
                            next_noncomment < lines.len() && {
                                let ni = line_indent(lines[next_noncomment]);
                                let nt = &lines[next_noncomment][ni..];
                                ni > cur_indent
                                    || (ni == cur_indent
                                        && (nt.starts_with("- ") || nt.starts_with("-\t")))
                            }
                        }
                    } else {
                        false
                    };
                    if !defer_yaml {
                        if cut.is_none_or(|(best, _)| pos < best) {
                            cut = Some((pos, canonical));
                        }
                        break;
                    }
                }
                search_from = after;
            }
        }
        if let Some((pos, canonical)) = cut {
            let mut replaced = String::with_capacity(pos + canonical.len() + 12);
            replaced.push_str(&line[..pos]);
            replaced.push_str(canonical);
            replaced.push_str("=[redacted]");
            lines_out.push(replaced);
            in_folded_header = true;
        } else {
            lines_out.push(line.to_string());
        }
    }
    lines_out.join("\n")
}

fn is_token_delim(b: u8) -> bool {
    !b.is_ascii()
        || b.is_ascii_whitespace()
        || matches!(
            b,
            b',' | b';'
                | b'"'
                | b'\''
                | b':'
                | b'='
                | b'/'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'<'
                | b'>'
                | b'`'
                | b'\\'
                | b'?'
                | b'&'
        )
}

fn is_scheme_secret_stop(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'"' | b'\'' | b',' | b';' | b'}' | b']' | b')' | b'>' | b'\r' | b'\n'
        )
}

/// Pass 4: Single-pass O(N) delimiter-based token scanner (R8-01).
/// Catches JSON-wrapped, KV-wrapped, colon-delimited, and URL-path tokens (`{"error":"Bearer ..."}`,
/// `{"error":"Basic ...=="}`, `{"msg":"sk-..."}`, `error:sk-...`, `https://.../v1/sk-...`, JWTs)
/// while keeping `Bearer`/`Basic` opaque credentials (including `/` and `=` padding) intact until
/// whitespace or a structural boundary.
fn redact_delimited_tokens(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut expect_scheme_secret = false;

    while i < bytes.len() {
        if expect_scheme_secret {
            // Preserve expectation across horizontal whitespace ONLY; reset on newline/structural boundary.
            if matches!(bytes[i], b' ' | b'\t') {
                out.push(bytes[i] as char);
                i += 1;
                continue;
            }
            if is_scheme_secret_stop(bytes[i])
                || (bytes[i] == b'\\'
                    && i + 1 < bytes.len()
                    && matches!(bytes[i + 1], b'"' | b'\'' | b'\\'))
            {
                expect_scheme_secret = false;
                continue;
            }
            if s[i..].starts_with("[redacted]") {
                out.push_str("[redacted]");
                i += "[redacted]".len();
                expect_scheme_secret = false;
                continue;
            }
            // Consume entire opaque Bearer/Basic credential span (including `/`, `+`, `=` padding!).
            let mut end = i;
            while end < bytes.len() && !is_scheme_secret_stop(bytes[end]) {
                if bytes[end] == b'\\'
                    && end + 1 < bytes.len()
                    && matches!(bytes[end + 1], b'"' | b'\'' | b'\\')
                {
                    break;
                }
                end += 1;
            }
            out.push_str("[redacted]");
            i = end;
            expect_scheme_secret = false;
            continue;
        }

        if is_token_delim(bytes[i]) {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let start = i;
        while i < bytes.len() && !is_token_delim(bytes[i]) {
            let ch = s[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
        let tok = &s[start..i];
        if tok.eq_ignore_ascii_case("bearer") || tok.eq_ignore_ascii_case("basic") {
            out.push_str(tok);
            expect_scheme_secret = true;
        } else if is_secret_token(tok) {
            out.push_str("[redacted]");
        } else {
            out.push_str(tok);
        }
    }
    out
}

/// Strictly validate and sanitize a provider subscription/plan tier string (R14-05).
/// Runs full credential redaction FIRST and constrains to recognized plan tier identifiers so
/// injected metadata like `"token=CANARYPLAN"` is never echoed or cached.
pub fn sanitize_plan_name(raw: &str) -> Option<String> {
    let scrubbed = sanitize_error(raw);
    let norm = scrubbed.trim().to_ascii_lowercase();
    match norm.as_str() {
        "free" | "plus" | "pro" | "max" | "ultra" | "team" | "business" | "enterprise" | "edu"
        | "education" | "go" | "standard" | "starter" | "hobby" | "personal" | "individual"
        | "api" | "scale" | "trial" | "basic" | "premium" | "unlimited" => Some(norm),
        _ => None,
    }
}

/// Sanitize and redact an error or untrusted title string in strict O(N) time: strips ANSI/control/
/// BiDi chars, redacts quoted/unquoted structured credentials (JSON, YAML plain & block scalars,
/// escaped quotes, balanced containers), full HTTP auth/cookie headers, delimited `Bearer`/`Basic`
/// credentials, API/OAuth/Tailscale/Slack/GitHub prefixes, and 2-/3-segment JWTs; caps output to
/// 160 characters (R3-02, R4-01, R5-01, R6-01, R7-01, R7-02, R8-01).
pub fn sanitize_error(raw: &str) -> String {
    let normalized = normalize_before_redaction(raw);
    let pass1 = redact_quoted_json_secrets(&normalized);
    let pass2 = redact_http_headers(&pass1);
    let pass3 = redact_unquoted_assignments(&pass2);
    let pass4 = redact_delimited_tokens(&pass3);
    sanitize_text(&pass4, 160)
}

/// Anchored Gemini (Antigravity CLI) daemon journal status line parser (R7-07).
/// Matches ONLY genuine Gemini daemon status log formats (`[RemoteControl] Connected`,
/// `✔ Connected · https://...`, `[RemoteControl] Reconnected after 5s`,
/// `[RemoteControl] stream disconnected, Reconnecting`, `[RemoteControl] Remote control enabled`,
/// `Error: ...`) and rejects metadata lines (`Instance name: Ready-Host`, `Hostname: Ready`,
/// `Language server listening ...`) or prose containing status words.
pub fn gemini_status_from_line(line: &str) -> Option<&'static str> {
    let mut s = line.trim();
    if s.is_empty() {
        return None;
    }
    // Strip up to 2 short leading bracket prefixes such as `[23:58:20]` / `[RemoteControl]`.
    for _ in 0..2 {
        if let Some(rest) = s.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                if end <= 32 {
                    s = rest[end + 1..].trim_start();
                    continue;
                }
            }
        }
        break;
    }
    // Explicitly reject metadata / startup / language-server lines so e.g. `Instance name: Ready`
    // NEVER matches connectivity state.
    if s.starts_with("Instance name:")
        || s.starts_with("Hostname:")
        || s.starts_with("Language server listening")
        || s.starts_with("Starting ")
        || s.starts_with("Started ")
        || s.starts_with("Listening on ")
    {
        return None;
    }
    let mut had_glyph = false;
    if let Some(ch) = s.chars().next() {
        if is_claude_status_glyph(ch) {
            had_glyph = true;
            s = s[ch.len_utf8()..].trim_start();
        }
    }
    if let Some(rest) = s.strip_prefix("Status:") {
        had_glyph = true;
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix("Reconnected") {
        if rest.is_empty() || rest.starts_with(" after ") || has_status_boundary(rest) {
            return Some("Connected");
        }
    }
    if let Some(rest) = s.strip_prefix("Remote control enabled") {
        if rest.is_empty()
            || has_status_boundary(rest)
            || rest.starts_with(|c: char| c.is_whitespace())
        {
            return Some("Connected");
        }
    }
    if s.starts_with("stream disconnected, Reconnecting")
        || s.starts_with("disconnected, Reconnecting")
    {
        return Some("Reconnecting");
    }
    if let Some(rest) = s.strip_prefix("stream disconnected") {
        if rest.is_empty() || has_status_boundary(rest) {
            return Some("Disconnected");
        }
    }
    for label in [
        "Connected",
        "Ready",
        "Reconnecting",
        "Connecting",
        "Disconnected",
        "Error",
    ] {
        if let Some(rest) = s.strip_prefix(label) {
            if has_status_boundary(rest)
                || (had_glyph && rest.starts_with(|c: char| c.is_whitespace()))
            {
                return Some(label);
            }
        }
    }
    None
}

fn is_claude_status_glyph(c: char) -> bool {
    matches!(
        c,
        '✔' | '✓'
            | '✗'
            | '✖'
            | '✕'
            | '⚠'
            | '●'
            | '○'
            | '◐'
            | '◌'
            | '↻'
            | '⟳'
            | '•'
            | '·'
            | '→'
    ) || ('\u{2800}'..='\u{28FF}').contains(&c)
}

fn has_status_boundary(rest: &str) -> bool {
    if rest.is_empty() {
        return true;
    }
    let t = rest.trim_start();
    rest.starts_with("...")
        || rest.starts_with('…')
        || rest.starts_with(':')
        || rest.starts_with('(')
        || rest.starts_with('·')
        || rest.starts_with('—')
        || (rest.len() > t.len()
            && (t.starts_with('·')
                || t.starts_with('—')
                || t.starts_with('(')
                || t.starts_with("...")
                || t.starts_with('…')))
}

/// Anchored Claude Remote Control journal status line parser (R5-05).
/// Recognizes ONLY genuine Remote Control status/transition formats (`✔ Connected · ...`,
/// `[HH:MM:SS] Reconnected after 6s`, `Reconnecting...`, `Disconnected`, `Error: ...`,
/// `Status: ...`) so arbitrary session titles containing status words (e.g. `"Investigate Error
/// handling"`, `"Fix Reconnecting loop"`, `"Disconnected client retry"`, `"Ready for release"`)
/// are NEVER misclassified as connectivity state changes or dropped from the session list.
pub fn claude_status_from_line(line: &str) -> Option<&'static str> {
    let mut s = line.trim();
    if s.is_empty() {
        return None;
    }
    // Strip optional leading bracket prefix such as `[23:58:20] ` or `[x] `.
    if let Some(rest) = s.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            if end <= 32 {
                s = rest[end + 1..].trim_start();
            }
        }
    }
    // Strip optional leading status glyph (e.g. `✔ `, `✗ `, spinner).
    let mut had_glyph = false;
    if let Some(ch) = s.chars().next() {
        if is_claude_status_glyph(ch) {
            had_glyph = true;
            s = s[ch.len_utf8()..].trim_start();
        }
    }
    // Strip optional leading `"Status: "` label.
    if let Some(rest) = s.strip_prefix("Status:") {
        had_glyph = true;
        s = rest.trim_start();
    }
    // Anchored reconnect transition: `Reconnected after <duration>`
    if let Some(rest) = s.strip_prefix("Reconnected after ") {
        if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            return Some("Connected");
        }
    }
    for label in [
        "Connected",
        "Ready",
        "Reconnecting",
        "Connecting",
        "Disconnected",
        "Error",
    ] {
        if let Some(rest) = s.strip_prefix(label) {
            if has_status_boundary(rest)
                || (had_glyph && rest.starts_with(|c: char| c.is_whitespace()))
            {
                return Some(label);
            }
        }
    }
    None
}

// ---------- time & civil calendar ----------

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of `days_from_civil`: days since 1970-01-01 -> `(year, month, day)`.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parse leading `"YYYY-MM-DD"` (also accepting `"YYYY-MM-DDT..."`) and validate calendar bounds.
pub fn parse_ymd(s: &str) -> Option<(i64, i64, i64)> {
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if b.len() > 10 && !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    if civil_from_days(days) != (y, m, d) {
        return None;
    }
    Some((y, m, d))
}

pub fn format_ymd(y: i64, m: i64, d: i64) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

/// Exact civil calendar dates `[today - (n - 1) ..= today]` (DST- and leap-year-safe).
pub fn calendar_last_n_days(today_ymd: &str, n: usize) -> Vec<String> {
    let Some((y, m, d)) = parse_ymd(today_ymd) else {
        return Vec::new();
    };
    let end_day = days_from_civil(y, m, d);
    (0..n)
        .rev()
        .map(|offset| {
            let (yy, mm, dd) = civil_from_days(end_day - offset as i64);
            format_ymd(yy, mm, dd)
        })
        .collect()
}

/// `"YYYY-MM-DDTHH:MM:SS[.frac][Z|±HH:MM|±HHMM]"` -> Unix seconds.
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let digits = |part: &str| -> Option<i64> {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        part.parse::<u32>().ok().map(i64::from)
    };
    let num = |a: usize, n: usize| -> Option<i64> { digits(s.get(a..a + n)?) };
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, se) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut t = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se;
    let tz = s
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    if let Some(&sign) = tz.as_bytes().first() {
        if sign == b'+' || sign == b'-' {
            let hh = digits(tz.get(1..3)?)?;
            let rest = tz.get(3..).unwrap_or("");
            let mm = if rest.is_empty() {
                0
            } else {
                let mm_str = rest.strip_prefix(':').unwrap_or(rest);
                if mm_str.len() != 2 {
                    return None;
                }
                digits(mm_str)?
            };
            if hh > 23 || mm > 59 {
                return None;
            }
            let off = hh * 3600 + mm * 60;
            t -= if sign == b'+' { off } else { -off };
        }
    }
    Some(t)
}

/// `(local date "YYYY-MM-DD", local midnight as Unix seconds)` via libc time zone rules.
pub fn today() -> (String, i64) {
    extern "C" {
        fn tzset();
    }
    // SAFETY: plain libc time calls on stack locals.
    unsafe {
        tzset();
        let t: libc::time_t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t, &mut tm).is_null() {
            let date = format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year as i64 + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            );
            tm.tm_hour = 0;
            tm.tm_min = 0;
            tm.tm_sec = 0;
            tm.tm_isdst = -1;
            let m = libc::mktime(&mut tm);
            if m != -1 {
                return (date, m as i64);
            }
        }
    }
    let n = now();
    (String::new(), n - n % 86_400)
}

/// `"14s"`, `"1m 5s"`, `"2h 3m"`, `"800ms"` -> whole seconds.
pub fn parse_dur(s: &str) -> Option<i64> {
    let (mut total, mut any) = (0.0, false);
    for tok in s.split_whitespace() {
        let tok = tok.trim_end_matches(['.', ',', ')']);
        let split = tok
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(tok.len());
        let (n, unit) = tok.split_at(split);
        let Ok(n) = n.parse::<f64>() else { break };
        let mul = match unit {
            "ms" => 0.001,
            "s" | "sec" => 1.0,
            "m" | "min" => 60.0,
            "h" => 3600.0,
            _ => break,
        };
        total += n * mul;
        any = true;
    }
    any.then(|| total.round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iso_rfc3339_offsets_and_validation() {
        let with_ns_off = parse_iso("2026-11-20T15:18:51.615636742-08:00").unwrap();
        let utc = parse_iso("2026-11-20T23:18:51Z").unwrap();
        let plus_off = parse_iso("2026-11-21T01:18:51.123456789+02:00").unwrap();
        let basic_off = parse_iso("2026-11-21T04:48:51+0530").unwrap();
        let hour_only_off = parse_iso("2026-11-21T01:18:51+02").unwrap();
        assert_eq!(with_ns_off, utc);
        assert_eq!(plus_off, utc);
        assert_eq!(basic_off, utc);
        assert_eq!(hour_only_off, utc);

        assert_eq!(parse_iso("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_iso("2026-11-20T25:00:00Z"), None);
        assert_eq!(parse_iso("2026/11/20T00:00:00Z"), None);
        assert_eq!(parse_iso("2026-+1-20T00:00:00Z"), None);
        assert_eq!(parse_iso("2026-11-20T12:00:00+25:00"), None);
        assert_eq!(parse_iso("2026-11-20T12:00:00+05:xx"), None);
    }

    #[test]
    fn strip_ansi_borrows_plain_and_handles_csi_and_osc() {
        assert!(matches!(
            strip_ansi("plain text"),
            Cow::Borrowed("plain text")
        ));
        assert_eq!(strip_ansi("\x1b[32m✔ Connected\x1b[0m"), "✔ Connected");
        assert_eq!(
            strip_ansi("a\x1b[15~b\x1b]8;;https://x\x07link\x1b]8;;\x1b\\"),
            "ablink"
        );
    }

    #[test]
    fn sanitize_text_and_error_strip_controls_bidi_and_secrets() {
        let dirty = "hello\x07\r\n\u{202E}dlrow\u{2066}!";
        assert_eq!(sanitize_text(dirty, 80), "hello dlrow!");

        let err = "HTTP 401 Bearer secret_tok_123 sk-ant-api99 ya29.a0AfH6SM ghp_abc123 https://s3.example/x?token=TOPSECRET&ok=1\u{202E}evil";
        let scrubbed = sanitize_error(err);
        for secret in [
            "secret_tok_123",
            "sk-ant-api99",
            "ya29.a0AfH6SM",
            "ghp_abc123",
            "TOPSECRET",
            "\u{202E}",
        ] {
            assert!(!scrubbed.contains(secret), "leaked {secret} in {scrubbed}");
        }
        assert!(scrubbed.contains("HTTP 401"));
        assert!(scrubbed.contains("ok=1"));
        assert!(scrubbed.chars().count() <= 160);

        // R3-02 comprehensive synthetic canaries: quoted JSON, escaped quotes, full Cookie/Auth headers,
        // unquoted passwd=, and standalone JWTs!
        let cases: &[(&str, &[&str])] = &[
            (
                r#"{"password":"CANARY_JSON_PW","passwd":"CANARY_PASSWD"}"#,
                &["CANARY_JSON_PW", "CANARY_PASSWD"],
            ),
            (
                r#"{"secret": "escaped\"quote CANARY_ESC_SECRET", "ok": "keep"}"#,
                &["CANARY_ESC_SECRET"],
            ),
            (
                "Cookie: sid=CANARY_COOKIE_1; session=CANARY_COOKIE_2",
                &["CANARY_COOKIE_1", "CANARY_COOKIE_2"],
            ),
            (
                "Set-Cookie: sid=CANARY_SET_1; HttpOnly; session=CANARY_SET_2",
                &["CANARY_SET_1", "CANARY_SET_2"],
            ),
            (
                "Authorization: Bearer CANARY_BEARER_TOKEN",
                &["CANARY_BEARER_TOKEN"],
            ),
            (
                "login failed passwd=CANARY_KV_PW session=CANARY_SESS sid=CANARY_SID",
                &["CANARY_KV_PW", "CANARY_SESS", "CANARY_SID"],
            ),
            (
                "jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJDQU5BUllfSldUIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c failed",
                &["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9", "JDQU5BUllfSldU", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"],
            ),
            // R4-01 / Neon R4-02 expanded parity canaries: Proxy-Authorization, quote-preceded headers,
            // JSON sid/session, unquoted session/sid/passwd, and multiline JSON secret assignment!
            (
                "Proxy-Authorization: Token CANARY_PROXY",
                &["CANARY_PROXY"],
            ),
            (
                r#"{"err":"Cookie: custom=CANARY_CK"}"#,
                &["CANARY_CK"],
            ),
            (
                r#"{"sid":"TEST_JSON_SID","session":"TEST_JSON_SESSION"}"#,
                &["TEST_JSON_SID", "TEST_JSON_SESSION"],
            ),
            (
                "session=TEST_SESSION sid=TEST_SID passwd=TEST_PASSWD",
                &["TEST_SESSION", "TEST_SID", "TEST_PASSWD"],
            ),
            (
                "{\n  \"password\":\n  \"CANARY_MULTI\"\n}",
                &["CANARY_MULTI"],
            ),
            // R5-01 unified parity canaries: proxy_authorization, numeric JSON sid, auth/sig/signature,
            // credential/jwt/oauth/bearer, x_api_key, and unterminated/truncated quoted assignments!
            (
                "proxy_authorization=CANARY_FIELD",
                &["CANARY_FIELD"],
            ),
            (
                r#"{"proxy_authorization":"CANARY_JSON"}"#,
                &["CANARY_JSON"],
            ),
            (
                r#"{"sid":1234567}"#,
                &["1234567"],
            ),
            (
                r#"{"password":"CANARY_LONG"#,
                &["CANARY_LONG"],
            ),
            (
                r#"password="CANARY_SPACE_1 CANARY_SPACE_2"#,
                &["CANARY_SPACE_1", "CANARY_SPACE_2"],
            ),
            (
                "auth=CANARY_AUTH sig=CANARY_SIG signature=CANARY_SIGN x_api_key=CANARY_XKEY credential=CANARY_CRED jwt=CANARY_JWT oauth=CANARY_OAUTH bearer=CANARY_BR",
                &[
                    "CANARY_AUTH",
                    "CANARY_SIG",
                    "CANARY_SIGN",
                    "CANARY_XKEY",
                    "CANARY_CRED",
                    "CANARY_JWT",
                    "CANARY_OAUTH",
                    "CANARY_BR",
                ],
            ),
            // R6-01 & Neon R6-N1: escaped quotes in unterminated JSON, spaced unquoted = / :,
            // key / passphrase / credentials / api-key, and truncated 2-segment JWTs!
            (
                r#"{"password":"ignored\"CANARY_TAIL"#,
                &["CANARY_TAIL"],
            ),
            (
                r#"{"key":"CANARY_KEY","passphrase":"CANARY_PASS","credentials":"CANARY_CREDS","api-key":"CANARY_DASH_KEY"}"#,
                &["CANARY_KEY", "CANARY_PASS", "CANARY_CREDS", "CANARY_DASH_KEY"],
            ),
            (
                "password = CANARY_SP_EQ passphrase = CANARY_PP_EQ proxy_authorization = CANARY_PA_EQ",
                &["CANARY_SP_EQ", "CANARY_PP_EQ", "CANARY_PA_EQ"],
            ),
            (
                "password: CANARY_SP_COL key: CANARY_KEY_COL passphrase: CANARY_PP_COL",
                &["CANARY_SP_COL", "CANARY_KEY_COL", "CANARY_PP_COL"],
            ),
            (
                "truncated jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJDQU5BUllfSldUMiJ9 failed",
                &["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9", "JDQU5BUllfSldUMiJ9"],
            ),
            (
                "cut-sig jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJDQU5BUllfSldUMyJ9.abc",
                &["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9", "JDQU5BUllfSldUMyJ9"],
            ),
            // R7-01 & Neon R7-N1: auth schemes, structured JSON arrays/objects, YAML indented values,
            // suffix-matched keys, set_cookie, and non-eyJ-payload 2-segment JWTs!
            (
                "authorization=Bearer CANARY_OPAQUE ok",
                &["CANARY_OPAQUE"],
            ),
            (
                "proxy_authorization = Basic CANARY_BASIC",
                &["CANARY_BASIC"],
            ),
            (
                r#"{"credentials":["CANARY_ARRAY","CANARY_ARRAY_2"]}"#,
                &["CANARY_ARRAY", "CANARY_ARRAY_2"],
            ),
            (
                r#"{"credentials":{"nested":"CANARY_OBJ"}}"#,
                &["CANARY_OBJ"],
            ),
            (
                r#"{"credentials":["CANARY_UNTERM_ARR"#,
                &["CANARY_UNTERM_ARR"],
            ),
            (
                "password:\n  CANARY_YAML\n  CANARY_YAML_2\nother: safe",
                &["CANARY_YAML", "CANARY_YAML_2"],
            ),
            (
                "GITHUB_TOKEN=CANARY_GH MY_API_KEY=CANARY_MYKEY set_cookie=CANARY_SC",
                &["CANARY_GH", "CANARY_MYKEY", "CANARY_SC"],
            ),
            (
                "padded-jwt eyJhbGciOiJIUzI1NiJ9.eyAic3ViIjoiQ0FOQVJZIn0 failed",
                &["eyJhbGciOiJIUzI1NiJ9", "eyAic3ViIjoiQ0FOQVJZIn0"],
            ),
        ];
        for (input, forbidden) in cases {
            let res = sanitize_error(input);
            for canary in *forbidden {
                assert!(
                    !res.contains(canary),
                    "canary {canary:?} leaked from {input:?} -> {res:?}"
                );
            }
        }
        assert!(
            sanitize_error("password:\n  CANARY_YAML\nother: safe").contains("other: safe"),
            "non-indented line after YAML secret should remain intact"
        );
        assert_eq!(
            sanitize_error("Cookie: sid=CANARY_COOKIE_1; session=CANARY_COOKIE_2"),
            "Cookie=[redacted]"
        );
        assert_eq!(
            sanitize_error("Proxy-Authorization: Token CANARY_PROXY"),
            "Proxy-Authorization=[redacted]"
        );
        assert_eq!(
            sanitize_error("Authorization: Bearer CANARY_BEARER_TOKEN"),
            "Authorization=[redacted]"
        );

        // R7-02: Strict O(N) linear scaling on 16 KiB adversarial repeated `\"` and dotted strings!
        let adv_quotes = "\\\"".repeat(8_192);
        let t0 = std::time::Instant::now();
        let _ = sanitize_error(&adv_quotes);
        assert!(
            t0.elapsed().as_millis() < 50,
            "16 KiB adversarial escaped quotes took {:?}",
            t0.elapsed()
        );
        let adv_dots = format!("eyJ{}", "a.".repeat(8_000));
        let t1 = std::time::Instant::now();
        let _ = sanitize_error(&adv_dots);
        assert!(
            t1.elapsed().as_millis() < 50,
            "16 KiB adversarial dotted string took {:?}",
            t1.elapsed()
        );
    }

    #[test]
    fn redaction_corpus_parity_and_all_canaries() {
        use std::collections::BTreeSet;
        let corpus: serde_json::Value =
            serde_json::from_str(include_str!("../../verify/redaction-corpus.json"))
                .expect("parse verify/redaction-corpus.json");

        let json_set = |field: &str| -> BTreeSet<String> {
            corpus[field]
                .as_array()
                .unwrap_or_else(|| panic!("missing array {field}"))
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let rust_keys: BTreeSet<String> = SECRET_FIELD_KEYS.iter().map(|s| (*s).into()).collect();
        let rust_sufs: BTreeSet<String> =
            SECRET_FIELD_SUFFIXES.iter().map(|s| (*s).into()).collect();
        let rust_pfxs: BTreeSet<String> =
            SECRET_TOKEN_PREFIXES.iter().map(|s| (*s).into()).collect();
        let rust_auth: BTreeSet<String> = AUTH_SCHEMES.iter().map(|s| (*s).into()).collect();

        assert_eq!(rust_keys.len(), 57);
        assert_eq!(rust_sufs.len(), 32);
        assert_eq!(rust_pfxs.len(), 14);
        assert_eq!(rust_auth.len(), 20);
        assert_eq!(rust_keys, json_set("explicit_keys"), "explicit_keys drift");
        assert_eq!(rust_sufs, json_set("suffixes"), "suffixes drift");
        assert_eq!(
            rust_pfxs,
            json_set("token_prefixes"),
            "token_prefixes drift"
        );
        assert_eq!(rust_auth, json_set("auth_schemes"), "auth_schemes drift");

        let canaries = corpus["canaries"].as_array().expect("canaries array");
        assert_eq!(canaries.len(), 164);
        for item in canaries {
            let name = item["name"].as_str().unwrap();
            let input = item["input"].as_str().unwrap();
            let scrubbed = sanitize_error(input);
            for forb in item["forbidden"].as_array().unwrap() {
                let f = forb.as_str().unwrap();
                assert!(
                    !scrubbed.contains(f),
                    "corpus canary {name:?} leaked {f:?} from {input:?} -> {scrubbed:?}"
                );
            }
            for must in item["must_contain"].as_array().unwrap() {
                let m = must.as_str().unwrap();
                assert!(
                    scrubbed.contains(m),
                    "corpus canary {name:?} dropped benign tag {m:?} from {input:?} -> {scrubbed:?}"
                );
            }
        }
        assert!(
            sanitize_error("password: |\n  CANARY_YAML_PIPE\n  CANARY_YAML_PIPE_2\nstatus: ok")
                .contains("status: ok"),
            "YAML block scalar must preserve following unindented line"
        );
        assert!(
            sanitize_error("client_secret: >-\n  CANARY_YAML_FOLD\nstatus: ok")
                .contains("status: ok"),
            "YAML folded block scalar must preserve following unindented line"
        );
        // Nested escaped-JSON-in-JSON and quoted YAML block scalar
        let nested = sanitize_error(r#"{"err":"{\"password\":\"CANARY_NESTED_ESC\"}"}"#);
        assert!(
            !nested.contains("CANARY_NESTED_ESC"),
            "nested escaped JSON leaked: {nested:?}"
        );
        let quoted_yaml = sanitize_error("\"password\": |\n  CANARY_QUOTED_YAML\nstatus: ok");
        assert!(
            !quoted_yaml.contains("CANARY_QUOTED_YAML") && quoted_yaml.contains("status: ok"),
            "quoted YAML block failed: {quoted_yaml:?}"
        );

        // R9-03 / Neon R9-03: Strict O(N) scaling proof on 64 KiB single-line KV, 64 KiB JSON,
        // and 16 KiB repeated YAML comment-header candidates (zero quadratic rescan!).
        let adv_kv = "key=a ".repeat(10_922);
        let t_kv = std::time::Instant::now();
        let _ = sanitize_error(&adv_kv);
        assert!(
            t_kv.elapsed() < std::time::Duration::from_millis(200),
            "64 KiB single-line KV took {:?}",
            t_kv.elapsed()
        );
        let adv_json = r#"{"key":"a"},"#.repeat(5_460);
        let t_json = std::time::Instant::now();
        let _ = sanitize_error(&adv_json);
        assert!(
            t_json.elapsed() < std::time::Duration::from_millis(200),
            "64 KiB single-line JSON took {:?}",
            t_json.elapsed()
        );
        let adv_yaml = "pwd: | # ".repeat(1_820);
        let t_yaml = std::time::Instant::now();
        let _ = sanitize_error(&adv_yaml);
        assert!(
            t_yaml.elapsed() < std::time::Duration::from_millis(200),
            "16 KiB repeated YAML header took {:?}",
            t_yaml.elapsed()
        );
        let adv_yaml_nl = format!("{}\n{}", "pwd: | # ".repeat(1_820), "a".repeat(16_384));
        let t_yaml_nl = std::time::Instant::now();
        let _ = sanitize_error(&adv_yaml_nl);
        assert!(
            t_yaml_nl.elapsed() < std::time::Duration::from_millis(200),
            "16 KiB YAML header + 16 KiB non-indented line took {:?}",
            t_yaml_nl.elapsed()
        );
        let adv_comments = format!(
            "pwd: # note\n{}status: ok",
            "# comment line\n".repeat(4_000)
        );
        let t_comments = std::time::Instant::now();
        let _ = sanitize_error(&adv_comments);
        assert!(
            t_comments.elapsed() < std::time::Duration::from_millis(200),
            "4k YAML comment lines took {:?}",
            t_comments.elapsed()
        );

        // R12-07 / Neon R12-01: Repeated `#`-comment lines containing secret keys (LF, CRLF, EOF,
        // and comment-only suffixes) MUST stay strictly O(N) (never quadratic!).
        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(120)
        } else {
            std::time::Duration::from_millis(15)
        };
        for (label, payload) in [
            ("64K # pwd: | LF", "# pwd: |\n".repeat(7_282)),
            ("64K #pwd: LF", "#pwd:\n".repeat(10_922)),
            ("64K # pwd: LF", "# pwd:\n".repeat(9_362)),
            ("64K # pwd: a LF", "# pwd: a\n".repeat(7_282)),
            ("64K #pwd: CRLF", "#pwd:\r\n".repeat(9_362)),
            (
                "64K #pwd: EOF",
                format!("{}#pwd:", "#pwd:\n".repeat(10_920)),
            ),
        ] {
            let t0 = std::time::Instant::now();
            let _ = sanitize_error(&payload);
            let dt = t0.elapsed();
            assert!(
                dt < budget,
                "R12-07 {label} took {dt:?} (budget {budget:?})"
            );
        }

        // R12-02: Raw 8-bit C1 bytes (0x9B CSI, 0x90 DCS, 0x9D OSC) decoded via
        // `decode_untrusted_bytes` strip cleanly BEFORE credential classification!
        let raw_c1 = b"raw-csi \x9b31msk-ant-api99123456\x9b0m ok";
        let decoded = decode_untrusted_bytes(raw_c1);
        let scrubbed_c1 = sanitize_error(&decoded);
        assert!(
            !scrubbed_c1.contains("sk-ant-api99123456") && scrubbed_c1.contains("raw-csi"),
            "R12-02 raw 0x9B CSI leaked key: {scrubbed_c1:?}"
        );
        let raw_dcs = b"raw-dcs pass\x90junk\x07word=CANARY_RAW_DCS";
        let scrubbed_dcs = sanitize_error(&decode_untrusted_bytes(raw_dcs));
        assert!(
            !scrubbed_dcs.contains("CANARY_RAW_DCS") && scrubbed_dcs.contains("raw-dcs"),
            "R12-02 raw 0x90 DCS leaked secret: {scrubbed_dcs:?}"
        );

        // Neon R13-01: Invalid UTF-8 bytes producing U+FFFD (0xFF, 0xE2 0x9B) MUST delimit tokens!
        let raw_ff = b"r2 \xffsk-ant-api99123456";
        let scrubbed_ff = sanitize_error(&decode_untrusted_bytes(raw_ff));
        assert!(
            !scrubbed_ff.contains("sk-ant-api99123456") && scrubbed_ff.contains("r2"),
            "Neon R13-01 raw 0xFF leaked key: {scrubbed_ff:?}"
        );
        let raw_e29b = b"r3 \xe2\x9b31msk-ant-api99123456";
        let scrubbed_e29b = sanitize_error(&decode_untrusted_bytes(raw_e29b));
        assert!(
            !scrubbed_e29b.contains("sk-ant-api99123456") && scrubbed_e29b.contains("r3"),
            "Neon R13-01 raw 0xE2 0x9B CSI leaked key: {scrubbed_e29b:?}"
        );

        // Astra R13-01 & R13-02 preservation + edge checks
        let bearer_host = sanitize_error("authorization=Bearer host=prod-box");
        assert!(
            bearer_host.contains("host=prod-box"),
            "R13-01 Bearer must preserve unrelated non-secret KV: {bearer_host:?}"
        );
        let yaml_semi_host = sanitize_error("password: first; host=prod-box");
        assert!(
            !yaml_semi_host.contains("first") && yaml_semi_host.contains("host=prod-box"),
            "R13-02 YAML semicolon must preserve following assignment: {yaml_semi_host:?}"
        );
        let json_embedded_yaml = sanitize_error(r#"{"msg":"password: CANARY_1","ok":"yes"}"#);
        assert!(
            !json_embedded_yaml.contains("CANARY_1")
                && json_embedded_yaml.contains(r#""ok":"yes""#),
            "R13-02 outer JSON closing quote must stay intact: {json_embedded_yaml:?}"
        );
        let yaml_attached_q = sanitize_error(r#"password: foo "CANARY_1"bar CANARY_2"#);
        assert!(
            !yaml_attached_q.contains("CANARY_1") && !yaml_attached_q.contains("CANARY_2"),
            "R13-02 attached quote in YAML plain scalar leaked: {yaml_attached_q:?}"
        );
        let cookie_hash_yaml = sanitize_error("Cookie: # note\n  CANARY_CK_IND\nstatus: ok");
        assert!(
            !cookie_hash_yaml.contains("CANARY_CK_IND") && cookie_hash_yaml.contains("status: ok"),
            "R13-02 multiline Cookie YAML body failed: {cookie_hash_yaml:?}"
        );
        let adv_cookie_hash = "Cookie: # x\n".repeat(5_000);
        let t_ck = std::time::Instant::now();
        let _ = sanitize_error(&adv_cookie_hash);
        assert!(
            t_ck.elapsed() < budget,
            "R13-02 60K Cookie # lines took {:?} (budget {budget:?})",
            t_ck.elapsed()
        );

        // R14-01, R14-02, R15-02, R15-03 extra edge preservation checks
        let flow_arr = sanitize_error("[password: first[foo]CANARY_ARR]");
        assert!(
            !flow_arr.contains("CANARY_ARR") && flow_arr.ends_with(']'),
            "R15-02 flow bracket preservation failed: {flow_arr:?}"
        );
        let flow_brace = sanitize_error("{password: first{foo}CANARY_BRACE}");
        assert!(
            !flow_brace.contains("CANARY_BRACE") && flow_brace.ends_with('}'),
            "R15-02 flow brace preservation failed: {flow_brace:?}"
        );
        let quoted_block_brace = sanitize_error("\"password\": first{foo}CANARY_QBRACE");
        assert!(
            !quoted_block_brace.contains("CANARY_QBRACE"),
            "R15-02 quoted block brace leaked: {quoted_block_brace:?}"
        );
        let shallow_indent =
            sanitize_error("  secret: first,\n# password: second,\n CANARY_SHALLOW_IND");
        assert!(
            !shallow_indent.contains("CANARY_SHALLOW_IND"),
            "R15-03 indented comment shallower continuation leaked: {shallow_indent:?}"
        );
        let tok_b64_host = sanitize_error("authorization=Token Q0FOQVJZX1RFU1Q= host=prod-box");
        assert!(
            !tok_b64_host.contains("Q0FOQVJZX1RFU1Q") && tok_b64_host.contains("host=prod-box"),
            "R14-01 Token + padded Base64 must preserve following host=prod-box: {tok_b64_host:?}"
        );
        let cli_flag_next = sanitize_error("cmd --token --verbose");
        assert!(
            cli_flag_next.contains("--verbose"),
            "R17-03 flag-without-value must preserve next flag: {cli_flag_next:?}"
        );
        let cli_auth_bearer = sanitize_error("cmd --authorization Bearer CANARY_CLI_B --verbose");
        assert!(
            !cli_auth_bearer.contains("CANARY_CLI_B") && cli_auth_bearer.contains("--verbose"),
            "R17-03 CLI --authorization Bearer must redact token and preserve --verbose: {cli_auth_bearer:?}"
        );
        assert_eq!(sanitize_plan_name("token=CANARYPLAN"), None);
        assert_eq!(sanitize_plan_name("Pro"), Some("pro".into()));

        // R14-03: Astra's comma/semicolon-continuation rejected-body 64 KiB O(N) benchmarks!
        for (label, payload) in [
            (
                "64K #pwd: x, + quoted key body",
                format!(
                    "{}{}",
                    "#pwd: x,\n".repeat(3_500),
                    "  \"a\": ".to_string() + &" x\n".repeat(10_000)
                ),
            ),
            (
                "64K #pwd: x; + quoted key body",
                format!(
                    "{}{}",
                    "#pwd: x;\n".repeat(3_500),
                    "  \"a\": ".to_string() + &" x\n".repeat(10_000)
                ),
            ),
            (
                "64K indent-2 #pwd: x, + indent-1 body",
                format!("{}{}", "  #pwd: x,\n".repeat(3_000), " x\n".repeat(10_000)),
            ),
            (
                "16K R16-01 password: + repeated a= ",
                format!("password: {}", "a= ".repeat(5_455)),
            ),
            (
                "16K R16-01 authorization=ApiKey + repeated a= ",
                format!("authorization=ApiKey {}", "a= ".repeat(5_450)),
            ),
            (
                "64K R17-04 #pwd: x, + whitespace-heavy mapping key",
                format!(
                    "{}  a{}: body\n",
                    "#pwd: x,\n".repeat(3_500),
                    " ".repeat(32_000)
                ),
            ),
        ] {
            let t0 = std::time::Instant::now();
            let _ = sanitize_error(&payload);
            let dt = t0.elapsed();
            assert!(
                dt < budget,
                "R14-03/R17-04 {label} took {dt:?} (budget {budget:?})"
            );
        }

        // R17-04: 16K/32K/64K doubling-ratio linear-time check on repeated `#pwd: x,\n` followed
        // by a whitespace-heavy rejected YAML mapping key (`"  a" + " ".repeat(N) + ": body\n"`).
        let mut prev_ns: Option<u128> = None;
        for half_bytes in [8_000usize, 16_000, 32_000] {
            let reps = half_bytes / 9;
            let payload = format!(
                "{}  a{}: body\n",
                "#pwd: x,\n".repeat(reps),
                " ".repeat(half_bytes)
            );
            let _ = sanitize_error(&payload); // warmup
            let mut samples_ns = [0u128; 5];
            for slot in &mut samples_ns {
                let t0 = std::time::Instant::now();
                let _ = sanitize_error(&payload);
                *slot = t0.elapsed().as_nanos().max(1);
            }
            samples_ns.sort_unstable();
            let ns = samples_ns[2];
            let dt = std::time::Duration::from_nanos(ns.min(u64::MAX as u128) as u64);
            assert!(
                dt < budget,
                "R17-04 doubling payload ({half_bytes}*2 B) took {dt:?} (budget {budget:?})"
            );
            if let Some(p) = prev_ns {
                // Linear O(N) grows ~2x per doubling (vs 4x for quadratic); allow generous 3.5x
                // ceiling (and skip ratio noise when under 1 ms total).
                if ns > 1_000_000 && p > 500_000 {
                    assert!(
                        ns * 10 <= p * 35,
                        "R17-04 non-linear scaling detected: prev={p}ns cur={ns}ns (ratio {:.2}x)",
                        ns as f64 / p as f64
                    );
                }
            }
            prev_ns = Some(ns);
        }

        // R20-01: Warmed median-of-5 16K/32K/64K doubling-ratio linear-scaling regression check
        // for whitespace-run CLI parameterized auth (`scan_parameterized_auth_end` with `i = nxt; continue;`).
        let r20_budget = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(60)
        } else {
            std::time::Duration::from_millis(5)
        };
        for (label, suffix, must_keep) in [
            ("R20-01 Digest spaces + tail", "b", None),
            (
                "R20-01 Digest spaces + --verbose",
                " --verbose",
                Some("--verbose"),
            ),
        ] {
            let mut prev_r20_ns: Option<u128> = None;
            for n in [16_384usize, 32_768, 65_536] {
                let payload = format!("--authorization Digest a{}{}", " ".repeat(n), suffix);
                let out = sanitize_error(&payload); // warmup
                assert!(
                    out.starts_with("--authorization [redacted]"),
                    "{label} ({n}B) failed to redact: {out:?}"
                );
                if let Some(keep) = must_keep {
                    assert!(
                        out.contains(keep),
                        "{label} ({n}B) dropped {keep:?}: {out:?}"
                    );
                }
                let mut samples_ns = [0u128; 5];
                for slot in &mut samples_ns {
                    let t0 = std::time::Instant::now();
                    let _ = sanitize_error(&payload);
                    *slot = t0.elapsed().as_nanos().max(1);
                }
                samples_ns.sort_unstable();
                let ns = samples_ns[2];
                let dt = std::time::Duration::from_nanos(ns.min(u64::MAX as u128) as u64);
                println!(
                    "[R20-01] {label} ({n}B): median={:.3} ms",
                    ns as f64 / 1_000_000.0
                );
                assert!(
                    dt < r20_budget,
                    "{label} ({n}B) took {dt:?} (budget {r20_budget:?})"
                );
                if let Some(p) = prev_r20_ns {
                    if ns > 1_000_000 && p > 500_000 {
                        assert!(
                            ns * 10 <= p * 35,
                            "{label} ({n}B) non-linear scaling: prev={p}ns cur={ns}ns (ratio {:.2}x)",
                            ns as f64 / p as f64
                        );
                    }
                }
                prev_r20_ns = Some(ns);
            }
        }
    }

    #[test]
    fn gemini_status_from_line_anchors_formats_and_ignores_instance_names() {
        assert_eq!(
            gemini_status_from_line("✔ Connected · https://antigravity.google.com/remote/env_1"),
            Some("Connected")
        );
        assert_eq!(
            gemini_status_from_line("[RemoteControl] Connected"),
            Some("Connected")
        );
        assert_eq!(
            gemini_status_from_line("[RemoteControl] Reconnected after 5s"),
            Some("Connected")
        );
        assert_eq!(
            gemini_status_from_line("[RemoteControl] stream disconnected, Reconnecting"),
            Some("Reconnecting")
        );
        assert_eq!(
            gemini_status_from_line("[RemoteControl] Remote control enabled"),
            Some("Connected")
        );
        for non_status in [
            "[RemoteControl] Instance name: Ready-Workstation",
            "[RemoteControl] Hostname: Connected-Box",
            "Instance name: Error-Node",
            "Language server listening on 127.0.0.1:41234",
            "[RemoteControl] Starting Antigravity daemon",
            "User note mentioning Ready inside prose",
        ] {
            assert_eq!(
                gemini_status_from_line(non_status),
                None,
                "non-status line {non_status:?} must not match Gemini status"
            );
        }
    }

    #[test]
    fn claude_status_from_line_anchors_status_formats_and_ignores_session_titles() {
        // Real Remote Control status / transition lines
        assert_eq!(
            claude_status_from_line("✔ Connected · my-laptop · Ready"),
            Some("Connected")
        );
        assert_eq!(
            claude_status_from_line("Reconnecting..."),
            Some("Reconnecting")
        );
        assert_eq!(
            claude_status_from_line("[23:58:20] Reconnected after 9s"),
            Some("Connected")
        );
        assert_eq!(
            claude_status_from_line("Reconnected after 10s"),
            Some("Connected")
        );
        assert_eq!(
            claude_status_from_line("✗ Disconnected from relay"),
            Some("Disconnected")
        );
        assert_eq!(
            claude_status_from_line("Disconnected: lost link"),
            Some("Disconnected")
        );
        assert_eq!(
            claude_status_from_line("Error: connection reset"),
            Some("Error")
        );
        assert_eq!(
            claude_status_from_line("✗ Disconnected · host"),
            Some("Disconnected")
        );

        // Prose session titles containing status words MUST NOT match (R5-05)
        for title in [
            "Investigate Error handling",
            "Fix Reconnecting loop",
            "Disconnected client retry",
            "Ready for release",
            "Connected sockets benchmark",
            "Connecting to new API",
            "Refactor auth flow",
        ] {
            assert_eq!(
                claude_status_from_line(title),
                None,
                "session title {title:?} must not match connectivity status"
            );
        }
    }

    #[test]
    fn calendar_last_7_days_handles_leap_year_and_month_boundary() {
        assert_eq!(
            calendar_last_n_days("2024-03-02", 7),
            vec![
                "2024-02-25",
                "2024-02-26",
                "2024-02-27",
                "2024-02-28",
                "2024-02-29",
                "2024-03-01",
                "2024-03-02"
            ]
        );
        assert_eq!(parse_ymd("2025-02-29"), None);
        assert_eq!(parse_ymd("2024-02-29"), Some((2024, 2, 29)));
    }
}
