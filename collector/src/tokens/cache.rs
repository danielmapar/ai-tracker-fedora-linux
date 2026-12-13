//! Compact varint binary incremental token cache with generation- & digest-bound overflow shards.
//!
//! Each deduplication winner encodes with LEB128 varints (~16–19 bytes instead of 52 bytes),
//! keeping 150,000+ daily winners inside a single < 3 MiB file. If daily winners ever exceed
//! `SHARD_BUDGET` (3 MiB, strictly below the 4 MiB `MAX_CACHE_FILE_BYTES` ceiling), excess winners
//! are partitioned across private shard files (`<cache>.s0`, `<cache>.s1`, ...) that are bound to
//! the primary manifest via a unique `generation_id` AND per-shard whole-file FNV-64 digests
//! recorded inside the primary manifest. Overflow shards are written atomically BEFORE publishing
//! the primary manifest so an interrupted or overlapping save can NEVER combine a new primary
//! manifest with stale shards (R4-09).

use super::parser::{fnv, Spec, Tok, FNV0, NONE_TS};
use crate::cache::{
    read_cache_bytes, remove_cache_file, write_private_checked, MAX_CACHE_FILE_BYTES,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Strict per-file serialized byte budget (3 MiB, safely below `MAX_CACHE_FILE_BYTES` = 4 MiB).
pub const SHARD_BUDGET: usize = 3 * 1024 * 1024;
/// Maximum number of winner overflow shards persisted alongside the primary cache file.
const MAX_SHARDS: usize = 16;
const SHARD_MAGIC: &[u8; 16] = b"AU-TOK-SHARD-02\n";

static GEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_generation_id() -> u64 {
    let seq = GEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let mut seed = [0u8; 24];
    seed[0..8].copy_from_slice(&seq.to_le_bytes());
    seed[8..16].copy_from_slice(&nanos.to_le_bytes());
    seed[16..24].copy_from_slice(&pid.to_le_bytes());
    fnv(FNV0, &seed).max(1)
}

#[derive(Clone)]
pub struct FileState {
    pub path: Vec<u8>,
    pub dev: u64,
    pub ino: u64,
    /// Bytes `[0, offset)` have been read; `offset` is 0 or just after a `'\n'` (or at a stop line).
    pub offset: u64,
    /// Exact on-disk file length at last scan (detects appends/rewrites even for stopped files).
    pub file_size: u64,
    pub mtime_ns: i64,
    /// Newest timestamp of any countable entry in `[0, offset)`.
    pub max_ts: i64,
    pub head: u64,
    pub tail: u64,
    /// A non-UTF-8 line starts at `offset`. Revalidated immediately on any metadata change.
    pub stopped: bool,
}

impl FileState {
    pub fn new(path: Vec<u8>) -> Self {
        FileState {
            path,
            dev: 0,
            ino: 0,
            offset: 0,
            file_size: 0,
            mtime_ns: i64::MIN,
            max_ts: NONE_TS,
            head: 0,
            tail: 0,
            stopped: false,
        }
    }

    pub fn reset(&mut self) {
        self.offset = 0;
        self.file_size = 0;
        self.max_ts = NONE_TS;
        self.head = 0;
        self.tail = 0;
        self.stopped = false;
        self.mtime_ns = i64::MIN;
    }
}

#[derive(Clone, Copy)]
pub struct Winner {
    pub file: u32,
    pub off: u64,
    pub tok: Tok,
}

pub struct Cache {
    pub root: Vec<u8>,
    pub midnight: i64,
    pub files: Vec<FileState>,
    pub nokey: Tok,
    pub winners: HashMap<u64, Winner>,
}

pub(crate) fn shard_name(base: &str, idx: usize) -> String {
    format!("{base}.s{idx}")
}

fn encode_winner(b: &mut Vec<u8>, k: u64, w: &Winner) {
    put(b, k);
    put_varint(b, u64::from(w.file));
    put_varint(b, w.off);
    for v in w.tok {
        put_varint(b, v);
    }
}

fn decode_winner(r: &mut Rd<'_>, file_count: usize) -> Option<(u64, Winner)> {
    let k = r.u64()?;
    let file_u64 = r.varint()?;
    let file = u32::try_from(file_u64).ok()?;
    if file as usize >= file_count {
        return None;
    }
    let off = r.varint()?;
    let tok = [r.varint()?, r.varint()?, r.varint()?, r.varint()?];
    Some((k, Winner { file, off, tok }))
}

/// Upper bound on encoded size of a single winner: 8 (hash) + 5 (u32 varint) + 5 × 10 (u64 varints).
const MAX_WINNER_BYTES: usize = 64;
/// Upper bound for primary manifest footer metadata (shard_count + MAX_SHARDS × 8B digests + inline_count + fnv64).
const PRIMARY_META_RESERVE: usize = 32 + MAX_SHARDS * 8;

impl Cache {
    pub fn empty(root: &[u8], midnight: i64) -> Cache {
        Cache {
            root: root.to_vec(),
            midnight,
            files: Vec::new(),
            nokey: [0; 4],
            winners: HashMap::new(),
        }
    }

    /// Encode header + file table + `nokey` + inline winners + generation-bound overflow shards.
    /// Every emitted buffer is strictly `<= shard_budget` (`<= 3 MiB < 4 MiB` read ceiling).
    /// Returns `None` only if the state would exceed `MAX_SHARDS` or if header metadata alone
    /// exceeds `shard_budget`.
    pub fn encode_partitioned_with_budget(
        &self,
        magic: &[u8; 16],
        generation_id: u64,
        shard_budget: usize,
    ) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
        let budget = shard_budget.min(SHARD_BUDGET);
        let mut head = Vec::with_capacity(96 + self.files.len() * 96);
        head.extend_from_slice(magic);
        put_bytes(&mut head, &self.root);
        put(&mut head, self.midnight as u64);
        put(&mut head, generation_id);
        put_varint(&mut head, self.files.len() as u64);
        for f in &self.files {
            put_bytes(&mut head, &f.path);
            put_varint(&mut head, f.dev);
            put_varint(&mut head, f.ino);
            put_varint(&mut head, f.offset);
            put_varint(&mut head, f.file_size);
            put(&mut head, f.mtime_ns as u64);
            put(&mut head, f.max_ts as u64);
            put(&mut head, f.head);
            put(&mut head, f.tail);
            head.push(f.stopped as u8);
        }
        for v in self.nokey {
            put_varint(&mut head, v);
        }
        if head.len() + PRIMARY_META_RESERVE > budget {
            return None;
        }

        let mut all_winners: Vec<(u64, Winner)> =
            self.winners.iter().map(|(&k, &w)| (k, w)).collect();
        all_winners.sort_unstable_by_key(|(k, _)| *k);

        let mut inline_buf = Vec::new();
        let mut inline_count = 0usize;
        let inline_limit = budget.saturating_sub(head.len() + PRIMARY_META_RESERVE);

        let mut idx = 0usize;
        while idx < all_winners.len() && inline_buf.len() + MAX_WINNER_BYTES <= inline_limit {
            let (k, w) = all_winners[idx];
            encode_winner(&mut inline_buf, k, &w);
            inline_count += 1;
            idx += 1;
        }

        let mut shards: Vec<Vec<u8>> = Vec::new();
        let mut shard_digests: Vec<u64> = Vec::new();
        let mut shard_idx = 0u32;
        while idx < all_winners.len() {
            if shards.len() >= MAX_SHARDS {
                return None;
            }
            let mut sb = Vec::with_capacity(budget.min(64 * 1024));
            sb.extend_from_slice(SHARD_MAGIC);
            sb.extend_from_slice(magic);
            put(&mut sb, self.midnight as u64);
            put(&mut sb, generation_id);
            put32(&mut sb, shard_idx);
            let count_pos = sb.len();
            put32(&mut sb, 0);
            let mut cnt = 0u32;
            while idx < all_winners.len() && sb.len() + MAX_WINNER_BYTES + 8 <= budget {
                let (k, w) = all_winners[idx];
                encode_winner(&mut sb, k, &w);
                cnt += 1;
                idx += 1;
            }
            if cnt == 0 {
                return None;
            }
            sb[count_pos..count_pos + 4].copy_from_slice(&cnt.to_le_bytes());
            let sum = fnv(FNV0, &sb);
            put(&mut sb, sum);
            let whole_digest = fnv(FNV0, &sb);
            shard_digests.push(whole_digest);
            shards.push(sb);
            shard_idx += 1;
        }

        put_varint(&mut head, shards.len() as u64);
        for d in &shard_digests {
            put(&mut head, *d);
        }
        put_varint(&mut head, inline_count as u64);
        head.extend_from_slice(&inline_buf);
        let sum = fnv(FNV0, &head);
        put(&mut head, sum);
        debug_assert!(head.len() <= budget);
        Some((head, shards))
    }

    pub fn decode_primary(b: &[u8], magic: &[u8; 16]) -> Option<(Cache, u64, Vec<u64>)> {
        if b.len() < magic.len() + 8 || &b[..magic.len()] != magic {
            return None;
        }
        let (body, sum) = b.split_at(b.len() - 8);
        if fnv(FNV0, body) != u64::from_le_bytes(sum.try_into().ok()?) {
            return None;
        }
        let mut r = Rd {
            b: body,
            p: magic.len(),
        };
        let root = r.bytes()?.to_vec();
        let midnight = r.u64()? as i64;
        let generation_id = r.u64()?;
        if generation_id == 0 {
            return None;
        }
        let nf = usize::try_from(r.varint()?).ok()?;
        let mut files = Vec::with_capacity(nf.min(1 << 16));
        for _ in 0..nf {
            let path = r.bytes()?.to_vec();
            let dev = r.varint()?;
            let ino = r.varint()?;
            let offset = r.varint()?;
            let file_size = r.varint()?;
            let mtime_ns = r.u64()? as i64;
            let max_ts = r.u64()? as i64;
            let head = r.u64()?;
            let tail = r.u64()?;
            let stopped = r.u8()? != 0;
            files.push(FileState {
                path,
                dev,
                ino,
                offset,
                file_size,
                mtime_ns,
                max_ts,
                head,
                tail,
                stopped,
            });
        }
        let nokey = [r.varint()?, r.varint()?, r.varint()?, r.varint()?];
        let shard_count = usize::try_from(r.varint()?).ok()?;
        if shard_count > MAX_SHARDS {
            return None;
        }
        let mut shard_digests = Vec::with_capacity(shard_count);
        for _ in 0..shard_count {
            shard_digests.push(r.u64()?);
        }
        let nw = usize::try_from(r.varint()?).ok()?;
        let mut winners = HashMap::with_capacity(nw.min(1 << 20));
        for _ in 0..nw {
            let (k, w) = decode_winner(&mut r, files.len())?;
            winners.insert(k, w);
        }
        if r.p != body.len() {
            return None;
        }
        Some((
            Cache {
                root,
                midnight,
                files,
                nokey,
                winners,
            },
            generation_id,
            shard_digests,
        ))
    }

    fn decode_shard_into(
        &mut self,
        b: &[u8],
        magic: &[u8; 16],
        expected_gen: u64,
        expected_idx: u32,
        expected_digest: u64,
    ) -> Option<()> {
        if fnv(FNV0, b) != expected_digest {
            return None;
        }
        if b.len() < SHARD_MAGIC.len() + magic.len() + 32 || &b[..SHARD_MAGIC.len()] != SHARD_MAGIC
        {
            return None;
        }
        let (body, sum) = b.split_at(b.len() - 8);
        if fnv(FNV0, body) != u64::from_le_bytes(sum.try_into().ok()?) {
            return None;
        }
        let mut r = Rd {
            b: body,
            p: SHARD_MAGIC.len(),
        };
        if r.take(magic.len())? != magic {
            return None;
        }
        let midnight = r.u64()? as i64;
        if midnight != self.midnight {
            return None;
        }
        let shard_gen = r.u64()?;
        if shard_gen != expected_gen {
            return None;
        }
        let shard_idx = r.u32()?;
        if shard_idx != expected_idx {
            return None;
        }
        let count = r.u32()? as usize;
        let file_count = self.files.len();
        self.winners.reserve(count.min(1 << 20));
        for _ in 0..count {
            let (k, w) = decode_winner(&mut r, file_count)?;
            self.winners.insert(k, w);
        }
        if r.p != body.len() {
            return None;
        }
        Some(())
    }
}

fn put(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put_varint(b: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            b.push(byte);
            break;
        }
        b.push(byte | 0x80);
    }
}

fn put_bytes(b: &mut Vec<u8>, v: &[u8]) {
    put_varint(b, v.len() as u64);
    b.extend_from_slice(v);
}

struct Rd<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn varint(&mut self) -> Option<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let byte = self.u8()?;
            out |= u64::from(byte & 0x7f).checked_shl(shift)?;
            if byte & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
        }
        None
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.varint()?).ok()?;
        self.take(n)
    }
}

/// Load a binary token cache (plus any generation/digest-verified overflow shards) safely.
/// Rejects the entire cache if ANY shard is missing, corrupt, or from a different generation.
pub fn load(dir: &Path, spec: &Spec) -> Option<Cache> {
    let b = read_cache_bytes(dir, spec.cache_file, MAX_CACHE_FILE_BYTES)?;
    let (mut cache, generation_id, shard_digests) = Cache::decode_primary(&b, spec.magic)?;
    for (idx, expected_digest) in shard_digests.into_iter().enumerate() {
        let sname = shard_name(spec.cache_file, idx);
        let sb = read_cache_bytes(dir, &sname, MAX_CACHE_FILE_BYTES)?;
        cache.decode_shard_into(&sb, spec.magic, generation_id, idx as u32, expected_digest)?;
    }
    Some(cache)
}

/// Persist the token cache atomically within `shard_budget`:
/// 1) Write ALL overflow shards FIRST (aborting without touching the primary manifest on any failure),
/// 2) Atomically publish the primary manifest referencing the exact `generation_id` & shard digests,
/// 3) Prune leftover higher-index shards (e.g. after day rollover).
pub fn save_with_budget(dir: &Path, spec: &Spec, cache: &Cache, shard_budget: usize) -> bool {
    let generation_id = next_generation_id();
    let Some((primary, shards)) =
        cache.encode_partitioned_with_budget(spec.magic, generation_id, shard_budget)
    else {
        return false;
    };
    for (idx, sb) in shards.iter().enumerate() {
        if !write_private_checked(dir, &shard_name(spec.cache_file, idx), sb) {
            return false;
        }
    }
    if !write_private_checked(dir, spec.cache_file, &primary) {
        return false;
    }
    for idx in shards.len()..MAX_SHARDS {
        let sname = shard_name(spec.cache_file, idx);
        if !remove_cache_file(dir, &sname) {
            break;
        }
    }
    true
}

/// Drop cache entries for deleted files and remap winner file indices.
pub fn compact_cache(c: &mut Cache, order: &[Option<u32>], dirty: &mut bool) {
    if !order.iter().any(|o| o.is_none()) {
        return;
    }
    let mut remap = vec![u32::MAX; c.files.len()];
    let mut kept = Vec::with_capacity(c.files.len());
    for (i, f) in std::mem::take(&mut c.files).into_iter().enumerate() {
        if order[i].is_some() {
            remap[i] = kept.len() as u32;
            kept.push(f);
        }
    }
    c.files = kept;
    c.winners.retain(|_, w| remap[w.file as usize] != u32::MAX);
    for w in c.winners.values_mut() {
        w.file = remap[w.file as usize];
    }
    *dirty = true;
}
