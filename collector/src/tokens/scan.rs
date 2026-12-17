//! Directory walk, cache invalidation, bounded-FD batched parallel chunk scanning, and staged merging.

use super::cache::{Cache, FileState, Winner};
use super::parser::{add_sat, fnv, sub_sat, Finders, Hit, Spec, Tok, FNV0, NONE_TS};
use memchr::memmem;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Read big regions in chunks of this size (aligned to line ends), in parallel.
const CHUNK: u64 = 1 << 20;
const MAX_THREADS: usize = 8;
/// Maximum number of changed files held open simultaneously during scanning (R3-10).
/// Bounds peak open file descriptors cleanly under tight `RLIMIT_NOFILE` while still saturating workers.
pub const PLAN_BATCH_SIZE: usize = 16;
/// Bytes hashed at the start of a file and just before the read offset to notice rewrites.
const FP: u64 = 64;
/// Largest region read in one piece (256 MiB).
const MAX_REGION: u64 = 256 << 20;

pub struct Found {
    pub path: PathBuf,
    pub md: fs::Metadata,
    /// `mtime >= midnight`, matching a full scan.
    pub included: bool,
}

/// File scan plan holding metadata/path ONLY (never holds open file descriptors across planning).
pub struct PlanMeta {
    pub idx: usize,
    pub path: Vec<u8>,
    pub start: u64,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub mtime_ns: i64,
}

struct OpenPlan<'a> {
    meta: &'a PlanMeta,
    file: Option<File>,
}

struct Job {
    plan: usize,
    start: u64,
    /// `None`: read to EOF (the last chunk of a file; may end with an unterminated line).
    end: Option<u64>,
}

#[derive(Default)]
struct JobOut {
    hits: Vec<Hit>,
    max_ts: i64,
    /// Offset just after the last `'\n'` read.
    done: u64,
    /// A complete line that is not UTF-8 starts here: stop reading the file there.
    stop: Option<u64>,
    /// Entries in an unterminated last line (counted this run, not persisted).
    tail: Vec<Hit>,
    io_error: bool,
    bytes: u64,
}

pub struct ScanSummary {
    pub total: Tok,
    pub bytes: u64,
    pub invalidated_today: bool,
    pub jobs: usize,
    pub threads: usize,
    #[cfg(test)]
    pub peak_open_fds: usize,
}

fn record(path: PathBuf, md: fs::Metadata, since: i64, out: &mut Vec<Found>) {
    if md.is_file() {
        out.push(Found {
            path,
            included: md.mtime() >= since,
            md,
        });
    }
}

// AGY writes one transcript per conversation. Probe the known path directly instead
// of enumerating all the generated artifacts and log shards in every conversation.
pub fn gemini_transcripts(root: &Path, since: i64, out: &mut Vec<Found>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let mut path = entry.path();
        path.push(".system_generated");
        if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        path.push("logs");
        if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        path.push("transcript.jsonl");
        if let Ok(md) = path.symlink_metadata() {
            record(path, md, since, out);
        }
    }
}

pub fn claude_transcripts(root: &Path, since: i64, out: &mut Vec<Found>) {
    walk(root, since, 4, out)
}

fn walk(dir: &Path, since: i64, depth: u32, out: &mut Vec<Found>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() && depth > 0 {
            walk(&e.path(), since, depth - 1, out);
        } else if ft.is_file() && e.file_name().as_bytes().ends_with(b".jsonl") {
            if let Ok(md) = e.metadata() {
                record(e.path(), md, since, out);
            }
        }
    }
}

fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.mtime()
        .wrapping_mul(1_000_000_000)
        .wrapping_add(md.mtime_nsec())
}

/// `(head hash, tail hash)` of a file read up to `offset`.
fn fingerprint(f: &File, offset: u64) -> Option<(u64, u64)> {
    let mut buf = [0u8; FP as usize];
    let n = FP.min(offset) as usize;
    f.read_exact_at(&mut buf[..n], 0).ok()?;
    let head = fnv(FNV0, &buf[..n]);
    f.read_exact_at(&mut buf[..n], offset - n as u64).ok()?;
    let tail = fnv(FNV0, &buf[..n]);
    Some((head, tail))
}

/// Open a transcript: never through a symlink, never blocking (e.g. on a FIFO), regular files only.
fn open_regular(p: &Path) -> std::io::Result<File> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    if f.metadata()?.is_file() {
        Ok(f)
    } else {
        Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

fn bytes_path(b: &[u8]) -> &Path {
    Path::new(std::ffi::OsStr::from_bytes(b))
}

fn too_big() -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, "region too large")
}

fn read_region(f: &File, start: u64, end: Option<u64>, hint: u64) -> std::io::Result<Vec<u8>> {
    match end {
        Some(e) => {
            if e.saturating_sub(start) > MAX_REGION {
                return Err(too_big());
            }
            let mut buf = vec![0u8; (e - start) as usize];
            f.read_exact_at(&mut buf, start)?;
            Ok(buf)
        }
        None => {
            let mut buf = Vec::with_capacity(hint.min(MAX_REGION) as usize);
            let mut scratch = [0u8; 32 * 1024];
            let mut pos = start;
            loop {
                let max_left = (MAX_REGION + 1).saturating_sub(buf.len() as u64);
                if max_left == 0 {
                    return Err(too_big());
                }
                let take = (max_left as usize).min(scratch.len());
                match f.read_at(&mut scratch[..take], pos) {
                    Ok(0) => return Ok(buf),
                    Ok(n) => {
                        if buf.len() as u64 + n as u64 > MAX_REGION {
                            return Err(too_big());
                        }
                        buf.extend_from_slice(&scratch[..n]);
                        pos += n as u64;
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

fn scan_job(
    f: &File,
    file_path: &[u8],
    job: &Job,
    hint: u64,
    midnight: i64,
    fd: &Finders,
    spec: &Spec,
) -> JobOut {
    let mut out = JobOut {
        max_ts: NONE_TS,
        done: job.start,
        ..Default::default()
    };
    let buf = match read_region(f, job.start, job.end, hint) {
        Ok(b) => b,
        Err(_) => {
            out.io_error = true;
            return out;
        }
    };
    out.bytes = buf.len() as u64;
    let mut pos = 0usize;
    while pos < buf.len() {
        let off = job.start + pos as u64;
        match memchr::memchr(b'\n', &buf[pos..]) {
            Some(i) => {
                let line = &buf[pos..pos + i];
                if std::str::from_utf8(line).is_err() {
                    out.stop = Some(off);
                    break;
                }
                (spec.scan_line)(
                    line,
                    file_path,
                    off,
                    midnight,
                    fd,
                    &mut out.hits,
                    &mut out.max_ts,
                );
                pos += i + 1;
                out.done = job.start + pos as u64;
            }
            None => {
                let line = &buf[pos..];
                if std::str::from_utf8(line).is_ok() {
                    let mut ignored = NONE_TS;
                    (spec.scan_line)(
                        line,
                        file_path,
                        off,
                        midnight,
                        fd,
                        &mut out.tail,
                        &mut ignored,
                    );
                }
                break;
            }
        }
    }
    out
}

/// Split `[start, size)` into chunks aligned to `'\n'`; the last chunk reads to EOF.
fn split(f: &File, plan: usize, start: u64, size: u64, probe: &mut Vec<u8>, jobs: &mut Vec<Job>) {
    let mut s = start;
    while size > s && size - s > CHUNK + CHUNK / 2 {
        if probe.is_empty() {
            probe.resize(64 * 1024, 0);
        }
        let mut p = s + CHUNK - 1;
        let mut cut = None;
        while p < size {
            let n = probe.len().min((size - p) as usize);
            if f.read_exact_at(&mut probe[..n], p).is_err() {
                break;
            }
            if let Some(i) = memchr::memchr(b'\n', &probe[..n]) {
                cut = Some(p + i as u64 + 1);
                break;
            }
            p += n as u64;
        }
        match cut {
            Some(c) if c < size => {
                jobs.push(Job {
                    plan,
                    start: s,
                    end: Some(c),
                });
                s = c;
            }
            _ => break,
        }
    }
    jobs.push(Job {
        plan,
        start: s,
        end: None,
    });
}

pub struct Reconciled<'a> {
    pub order: Vec<Option<u32>>,
    pub todo: Vec<(usize, &'a fs::Metadata)>,
    pub rebuild: bool,
}

/// Match walked files against cached entries.
pub fn reconcile_files<'a>(
    c: &mut Cache,
    found: &'a [Found],
    midnight: i64,
    dirty: &mut bool,
) -> Reconciled<'a> {
    let mut order: Vec<Option<u32>> = vec![None; c.files.len()];
    let mut todo: Vec<(usize, &'a fs::Metadata)> = Vec::new();
    let mut new_files: Vec<FileState> = Vec::new();
    let mut rebuild = false;
    {
        let index: HashMap<&[u8], usize> = c
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.as_slice(), i))
            .collect();
        for (pos, fnd) in found.iter().enumerate() {
            let pb = fnd.path.as_os_str().as_encoded_bytes();
            let i = match index.get(pb) {
                Some(&i) => i,
                None => {
                    if !fnd.included {
                        continue;
                    }
                    let idx = c.files.len() + new_files.len();
                    new_files.push(FileState::new(pb.to_vec()));
                    order.push(None);
                    *dirty = true;
                    idx
                }
            };
            order[i] = Some(pos as u32);
            if fnd.included {
                todo.push((i, &fnd.md));
            } else if i < c.files.len() && c.files[i].max_ts >= midnight {
                rebuild = true;
            }
        }
    }
    c.files.extend(new_files);
    for (i, f) in c.files.iter().enumerate() {
        if order[i].is_none() && f.max_ts >= midnight {
            rebuild = true;
        }
    }
    Reconciled {
        order,
        todo,
        rebuild,
    }
}

/// Validate cached files against disk WITHOUT keeping file descriptors open (at most 1 FD during
/// planning), invalidate rewrites/repaired stopped files, and return metadata-only `PlanMeta`s.
pub fn prepare_plans(
    c: &mut Cache,
    todo: &[(usize, &fs::Metadata)],
    midnight: i64,
    rebuild: &mut bool,
    dirty: &mut bool,
) -> Vec<PlanMeta> {
    let mut checked: Vec<(usize, u64, u64, u64, i64)> = Vec::new();
    for &(i, md) in todo {
        let fs_ = &c.files[i];
        let has_provisional_tail = !fs_.stopped && fs_.file_size > fs_.offset;
        let unchanged = md.dev() == fs_.dev
            && md.ino() == fs_.ino
            && md.len() == fs_.file_size
            && mtime_ns(md) == fs_.mtime_ns
            && fs_.mtime_ns != i64::MIN;
        if unchanged && !has_provisional_tail {
            continue;
        }
        // Open briefly ONLY to validate metadata + fingerprint, then drop immediately (peak 1 FD).
        let (size, dev, ino, mt, fp_ok) = {
            let Ok(file) = open_regular(bytes_path(&fs_.path)) else {
                if fs_.max_ts >= midnight {
                    *rebuild = true;
                }
                c.files[i].reset();
                *dirty = true;
                continue;
            };
            let Ok(fmd) = file.metadata() else { continue };
            let (dev, ino, size, mt) = (fmd.dev(), fmd.ino(), fmd.len(), mtime_ns(&fmd));
            let need_fp = !fs_.stopped
                && !(fs_.offset == 0 && fs_.file_size == 0)
                && dev == fs_.dev
                && ino == fs_.ino
                && size > fs_.file_size
                && fs_.offset > 0;
            let fp_ok = if need_fp {
                fingerprint(&file, fs_.offset) == Some((fs_.head, fs_.tail))
            } else {
                true
            };
            (size, dev, ino, mt, fp_ok)
        };

        let fmd_unchanged = dev == fs_.dev
            && ino == fs_.ino
            && size == fs_.file_size
            && mt == fs_.mtime_ns
            && fs_.mtime_ns != i64::MIN;

        if fmd_unchanged && has_provisional_tail {
            checked.push((i, size, dev, ino, mt));
            continue;
        }

        let consistent = if fs_.stopped {
            false
        } else if fs_.offset == 0 && fs_.file_size == 0 {
            true
        } else if dev == fs_.dev && ino == fs_.ino && size > fs_.file_size {
            fs_.offset == 0 || fp_ok
        } else {
            false
        };

        if !consistent {
            if fs_.max_ts >= midnight || c.winners.values().any(|w| w.file as usize == i) {
                *rebuild = true;
            }
            c.files[i].reset();
            *dirty = true;
        }
        checked.push((i, size, dev, ino, mt));
    }

    if *rebuild {
        *dirty = true;
        c.winners.clear();
        c.nokey = [0; 4];
        let have: HashSet<usize> = checked.iter().map(|x| x.0).collect();
        for f in &mut c.files {
            if f.max_ts >= midnight {
                f.reset();
            }
        }
        for &(i, md) in todo {
            if have.contains(&i) || c.files[i].offset != 0 {
                continue;
            }
            checked.push((i, md.len(), md.dev(), md.ino(), mtime_ns(md)));
        }
    }

    let mut plans = Vec::new();
    for (idx, size, dev, ino, mt) in checked {
        let fs_ = &mut c.files[idx];
        if fs_.stopped || size <= fs_.offset {
            if fs_.mtime_ns != mt || fs_.dev != dev || fs_.ino != ino || fs_.file_size != size {
                fs_.mtime_ns = mt;
                fs_.dev = dev;
                fs_.ino = ino;
                fs_.file_size = size;
                *dirty = true;
            }
            continue;
        }
        plans.push(PlanMeta {
            idx,
            path: fs_.path.clone(),
            start: fs_.offset,
            size,
            dev,
            ino,
            mtime_ns: mt,
        });
    }
    plans
}

fn run_batch_jobs(
    plans: &[OpenPlan<'_>],
    jobs: &[Job],
    midnight: i64,
    fd: &Finders,
    spec: &Spec,
) -> (Vec<Option<JobOut>>, usize) {
    let mut outs: Vec<Option<JobOut>> = (0..jobs.len()).map(|_| None).collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(MAX_THREADS)
        .min(jobs.len());
    let hint = |j: &Job| match j.end {
        Some(e) => e - j.start,
        None => plans[j.plan].meta.size.saturating_sub(j.start),
    };
    if threads <= 1 {
        for (k, j) in jobs.iter().enumerate() {
            let p = &plans[j.plan];
            let out = match p.file.as_ref() {
                Some(f) => scan_job(f, &p.meta.path, j, hint(j), midnight, fd, spec),
                None => JobOut {
                    io_error: true,
                    ..Default::default()
                },
            };
            outs[k] = Some(out);
        }
    } else {
        let next = AtomicUsize::new(0);
        let work = || {
            let mut mine = Vec::new();
            loop {
                let k = next.fetch_add(1, Ordering::Relaxed);
                let Some(j) = jobs.get(k) else { break };
                let p = &plans[j.plan];
                let out = match p.file.as_ref() {
                    Some(f) => scan_job(f, &p.meta.path, j, hint(j), midnight, fd, spec),
                    None => JobOut {
                        io_error: true,
                        ..Default::default()
                    },
                };
                mine.push((k, out));
            }
            mine
        };
        let results: Vec<Vec<(usize, JobOut)>> = std::thread::scope(|s| {
            let hs: Vec<_> = (1..threads)
                .filter_map(|_| std::thread::Builder::new().spawn_scoped(s, work).ok())
                .collect();
            let mut all = Vec::with_capacity(hs.len() + 1);
            all.push(work());
            all.extend(hs.into_iter().map(|h| h.join().unwrap_or_default()));
            all
        });
        for (k, o) in results.into_iter().flatten() {
            outs[k] = Some(o);
        }
    }
    (outs, threads)
}

/// Scan `plans` in bounded FD batches (`<= PLAN_BATCH_SIZE` files open concurrently), verifying
/// fingerprints and staging per-file hits before closing each batch and folding final totals.
pub fn scan_plans_batched(
    c: &mut Cache,
    plans: &[PlanMeta],
    order: &[Option<u32>],
    midnight: i64,
    spec: &Spec,
    dirty: &mut bool,
) -> ScanSummary {
    let fd = Finders {
        a: memmem::Finder::new(spec.finder_a),
        b: spec.finder_b.map(memmem::Finder::new),
    };
    let mut bytes = 0u64;
    let mut total_jobs = 0usize;
    let mut max_threads = 1usize;
    #[cfg(test)]
    let mut peak_open_fds = 0usize;
    let mut invalidated_today = false;
    let mut new_hits: Vec<(usize, Hit)> = Vec::new();
    let mut provisional: Vec<(usize, Hit)> = Vec::new();
    let mut probe = Vec::new();

    for batch in plans.chunks(PLAN_BATCH_SIZE) {
        let mut open_plans: Vec<OpenPlan<'_>> = Vec::with_capacity(batch.len());
        #[cfg(test)]
        let mut open_count = 0usize;
        for meta in batch {
            let file = open_regular(bytes_path(&meta.path)).ok();
            #[cfg(test)]
            if file.is_some() {
                open_count += 1;
            }
            open_plans.push(OpenPlan { meta, file });
        }
        #[cfg(test)]
        {
            peak_open_fds = peak_open_fds.max(open_count);
        }

        let mut jobs = Vec::new();
        for (pi, p) in open_plans.iter().enumerate() {
            if let Some(ref f) = p.file {
                split(f, pi, p.meta.start, p.meta.size, &mut probe, &mut jobs);
            }
        }
        total_jobs += jobs.len();
        let (mut outs, threads) = run_batch_jobs(&open_plans, &jobs, midnight, &fd, spec);
        max_threads = max_threads.max(threads.max(1));

        let mut per_plan: Vec<Vec<JobOut>> = (0..open_plans.len()).map(|_| Vec::new()).collect();
        for (k, j) in jobs.iter().enumerate() {
            per_plan[j.plan].push(outs[k].take().unwrap_or_else(|| JobOut {
                io_error: true,
                ..Default::default()
            }));
        }

        for (pi, op) in open_plans.iter().enumerate() {
            let p = op.meta;
            let parts = std::mem::take(&mut per_plan[pi]);
            let Some(ref file) = op.file else {
                if c.files[p.idx].max_ts >= midnight {
                    c.files[p.idx].reset();
                    invalidated_today = true;
                    *dirty = true;
                }
                continue;
            };
            if parts.iter().any(|o| o.io_error) {
                if c.files[p.idx].max_ts >= midnight {
                    c.files[p.idx].reset();
                    invalidated_today = true;
                    *dirty = true;
                }
                continue;
            }
            let fs_ = &mut c.files[p.idx];
            let mut offset = fs_.offset;
            let mut max_ts = fs_.max_ts;
            let mut stopped = false;
            let mut staged_hits: Vec<(usize, Hit)> = Vec::new();
            let mut staged_prov: Vec<(usize, Hit)> = Vec::new();
            let mut file_bytes = 0u64;

            for o in parts {
                file_bytes = file_bytes.saturating_add(o.bytes);
                max_ts = max_ts.max(o.max_ts);
                staged_hits.extend(o.hits.into_iter().map(|h| (p.idx, h)));
                if let Some(s) = o.stop {
                    offset = s;
                    stopped = true;
                    break;
                }
                offset = o.done;
                staged_prov.extend(o.tail.into_iter().map(|h| (p.idx, h)));
            }

            let verified_meta = file.metadata().ok().filter(|m| {
                m.is_file() && m.dev() == p.dev && m.ino() == p.ino && m.len() >= offset
            });
            let fp = if verified_meta.is_some() {
                if offset > 0 {
                    fingerprint(file, offset)
                } else {
                    Some((0, 0))
                }
            } else {
                None
            };
            let Some((head, tail)) = fp else {
                if fs_.max_ts >= midnight {
                    fs_.reset();
                    invalidated_today = true;
                    *dirty = true;
                }
                continue;
            };

            bytes = bytes.saturating_add(file_bytes);
            let state_changed = fs_.dev != p.dev
                || fs_.ino != p.ino
                || fs_.offset != offset
                || fs_.file_size != p.size
                || fs_.mtime_ns != p.mtime_ns
                || fs_.max_ts != max_ts
                || fs_.head != head
                || fs_.tail != tail
                || fs_.stopped != stopped;
            *fs_ = FileState {
                path: std::mem::take(&mut fs_.path),
                dev: p.dev,
                ino: p.ino,
                offset,
                file_size: p.size,
                mtime_ns: p.mtime_ns,
                max_ts,
                head,
                tail,
                stopped,
            };
            new_hits.extend(staged_hits);
            provisional.extend(staged_prov);
            if state_changed {
                *dirty = true;
            }
        }
        // `open_plans` drops here -> all <= PLAN_BATCH_SIZE file descriptors closed before next batch!
    }

    let rank = |file: usize, off: u64| (order[file].unwrap_or(u32::MAX), off);
    for (fi, h) in new_hits {
        match h.key {
            None => add_sat(&mut c.nokey, &h.tok),
            Some(k) => {
                let better = match c.winners.get(&k) {
                    None => true,
                    Some(w) => rank(fi, h.off) < rank(w.file as usize, w.off),
                };
                if better {
                    c.winners.insert(
                        k,
                        Winner {
                            file: fi as u32,
                            off: h.off,
                            tok: h.tok,
                        },
                    );
                }
            }
        }
    }

    let mut total = c.nokey;
    for w in c.winners.values() {
        add_sat(&mut total, &w.tok);
    }
    let mut overlay: HashMap<u64, (usize, u64, Tok)> = HashMap::new();
    for (fi, h) in provisional {
        match h.key {
            None => add_sat(&mut total, &h.tok),
            Some(k) => {
                let cur = overlay
                    .get(&k)
                    .map(|&(f, o, t)| (rank(f, o), t))
                    .or_else(|| {
                        c.winners
                            .get(&k)
                            .map(|w| (rank(w.file as usize, w.off), w.tok))
                    });
                match cur {
                    None => {
                        add_sat(&mut total, &h.tok);
                        overlay.insert(k, (fi, h.off, h.tok));
                    }
                    Some((r, t)) if rank(fi, h.off) < r => {
                        sub_sat(&mut total, &t);
                        add_sat(&mut total, &h.tok);
                        overlay.insert(k, (fi, h.off, h.tok));
                    }
                    _ => {}
                }
            }
        }
    }
    ScanSummary {
        total,
        bytes,
        invalidated_today,
        jobs: total_jobs,
        threads: max_threads,
        #[cfg(test)]
        peak_open_fds,
    }
}
