//! Transcript entry parsers, token arithmetic, and stable dedupe/fingerprint hashes.

use memchr::memmem;
use serde::Deserialize;
use std::borrow::Cow;
use std::path::Path;

pub const NONE_TS: i64 = i64::MIN;
pub const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

/// `[uncached input, output, cache write, cache read]`
pub type Tok = [u64; 4];

pub fn add_sat(a: &mut Tok, b: &Tok) {
    for i in 0..4 {
        a[i] = a[i].saturating_add(b[i]);
    }
}

pub fn sub_sat(a: &mut Tok, b: &Tok) {
    for i in 0..4 {
        a[i] = a[i].saturating_sub(b[i]);
    }
}

pub fn sum_tok(t: Tok) -> u64 {
    t[0].saturating_add(t[1])
        .saturating_add(t[2])
        .saturating_add(t[3])
}

/// One counted entry: byte offset of its line, dedupe key hash (`None` = never deduped), usage.
pub struct Hit {
    pub off: u64,
    pub key: Option<u64>,
    pub tok: Tok,
}

pub struct Finders {
    pub a: memmem::Finder<'static>,
    pub b: Option<memmem::Finder<'static>>,
}

pub type ScanLineFn = fn(&[u8], &[u8], u64, i64, &Finders, &mut Vec<Hit>, &mut i64);

pub struct Spec {
    pub label: &'static str,
    pub rel_root: &'static str,
    pub cache_file: &'static str,
    pub magic: &'static [u8; 16],
    pub match_file: fn(&Path) -> bool,
    pub finder_a: &'static [u8],
    pub finder_b: Option<&'static [u8]>,
    pub scan_line: ScanLineFn,
}

pub const CLAUDE_SPEC: Spec = Spec {
    label: "claude tokens",
    rel_root: ".claude/projects",
    cache_file: "claude-tokens-v1.bin",
    magic: b"AU-CLAUDE-TOK-4\n",
    match_file: |p| p.extension().is_some_and(|x| x == "jsonl"),
    finder_a: b"\"usage\"",
    finder_b: Some(b"\"assistant\""),
    scan_line: scan_claude_line,
};

pub const GEMINI_SPEC: Spec = Spec {
    label: "gemini tokens",
    rel_root: ".gemini/antigravity-cli/brain",
    cache_file: "gemini-tokens-v1.bin",
    magic: b"AU-GEMINI-TOK-4\n",
    match_file: |p| p.file_name().is_some_and(|x| x == "transcript.jsonl"),
    finder_a: b"\"PLANNER_RESPONSE\"",
    finder_b: None,
    scan_line: scan_gemini_line,
};

#[derive(Deserialize)]
struct ClaudeEntry<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(rename = "requestId", borrow)]
    request_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    message: Option<ClaudeMsg<'a>>,
}

#[derive(Deserialize)]
struct ClaudeMsg<'a> {
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct GeminiEntry<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    created_at: Option<Cow<'a, str>>,
    step_index: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
}

pub fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Stable hash of `format!("{id}|{rid}")`.
pub fn claude_key_hash(id: &str, rid: &str) -> u64 {
    mix(fnv(fnv(fnv(FNV0, id.as_bytes()), b"|"), rid.as_bytes()))
}

/// Stable hash of `(file_path_bytes, step_index)`: NUL cannot appear in Unix paths.
pub fn gemini_key_hash(file_path: &[u8], idx: u64) -> u64 {
    mix(fnv(fnv(fnv(FNV0, file_path), &[0]), &idx.to_le_bytes()))
}

pub fn scan_claude_line(
    line: &[u8],
    _file_path: &[u8],
    off: u64,
    midnight: i64,
    fd: &Finders,
    hits: &mut Vec<Hit>,
    max_ts: &mut i64,
) {
    if fd.a.find(line).is_none() || fd.b.as_ref().is_some_and(|b| b.find(line).is_none()) {
        return;
    }
    let Ok(e) = serde_json::from_slice::<ClaudeEntry>(line) else {
        return;
    };
    if e.kind.as_deref() != Some("assistant") {
        return;
    }
    let Some(t) = e.timestamp.as_deref().and_then(crate::system::parse_iso) else {
        return;
    };
    let Some(m) = e.message else {
        return;
    };
    let Some(u) = m.usage else {
        return;
    };
    if t > *max_ts {
        *max_ts = t;
    }
    if t < midnight {
        return;
    }
    let id = m.id.as_deref().unwrap_or("");
    let rid = e.request_id.as_deref().unwrap_or("");
    let key = if id.is_empty() && rid.is_empty() {
        None
    } else {
        Some(claude_key_hash(id, rid))
    };
    let tok = [
        u.input_tokens.unwrap_or(0),
        u.output_tokens.unwrap_or(0),
        u.cache_creation_input_tokens.unwrap_or(0),
        u.cache_read_input_tokens.unwrap_or(0),
    ];
    hits.push(Hit { off, key, tok });
}

pub fn scan_gemini_line(
    line: &[u8],
    file_path: &[u8],
    off: u64,
    midnight: i64,
    fd: &Finders,
    hits: &mut Vec<Hit>,
    max_ts: &mut i64,
) {
    if fd.a.find(line).is_none() {
        return;
    }
    let Ok(e) = serde_json::from_slice::<GeminiEntry>(line) else {
        return;
    };
    if e.kind.as_deref() != Some("PLANNER_RESPONSE") {
        return;
    }
    let Some(t) = e.created_at.as_deref().and_then(crate::system::parse_iso) else {
        return;
    };
    if e.input_tokens.is_none()
        && e.output_tokens.is_none()
        && e.cache_creation_tokens.is_none()
        && e.cache_read_tokens.is_none()
    {
        return;
    }
    if t > *max_ts {
        *max_ts = t;
    }
    if t < midnight {
        return;
    }
    let key = e.step_index.map(|idx| gemini_key_hash(file_path, idx));
    let tok = [
        e.input_tokens.unwrap_or(0),
        e.output_tokens.unwrap_or(0),
        e.cache_creation_tokens.unwrap_or(0),
        e.cache_read_tokens.unwrap_or(0),
    ];
    hits.push(Hit { off, key, tok });
}
