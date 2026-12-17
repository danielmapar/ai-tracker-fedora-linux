//! "Tokens today" from local transcripts of Claude Code (`~/.claude/projects/**/*.jsonl`) and
//! Gemini / Antigravity CLI (`~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl`), computed
//! incrementally with strict cache invalidation and differential cold/warm parity.

mod cache;
mod parser;
mod scan;

use crate::cache::cache_dir;
use cache::{compact_cache, load, Cache};
use parser::{sum_tok, Spec, CLAUDE_SPEC, GEMINI_SPEC};
use scan::{prepare_plans, reconcile_files, scan_plans_batched};
use std::path::Path;
use std::time::Instant;

pub struct Report {
    pub value: serde_json::Value,
    pub trace: String,
    #[cfg(test)]
    pub peak_open_fds: usize,
}

/// Tokens Claude Code used on this machine today, from local session transcripts.
pub fn claude_tokens_today(h: &Path, midnight: i64) -> Report {
    tokens_today(h, midnight, &CLAUDE_SPEC)
}

/// Tokens Gemini (Antigravity CLI) used on this machine today, from local conversation transcripts.
pub fn gemini_tokens_today(h: &Path, midnight: i64) -> Report {
    tokens_today(h, midnight, &GEMINI_SPEC)
}

fn tokens_today(h: &Path, midnight: i64, spec: &Spec) -> Report {
    #[cfg(any(test, feature = "test-endpoints"))]
    if let Ok(ms_s) = std::env::var("AGENT_USAGE_TEST_DELAY_TOKENS_MS") {
        if let Ok(ms) = ms_s.trim().parse::<u64>() {
            if ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(ms.min(5_000)));
            }
        }
    }
    #[cfg(feature = "test-endpoints")]
    let budget = std::env::var("AGENT_USAGE_TEST_SHARD_BUDGET")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&b| b >= 1024)
        .map_or(cache::SHARD_BUDGET, |b| b.min(cache::SHARD_BUDGET));
    #[cfg(not(feature = "test-endpoints"))]
    let budget = cache::SHARD_BUDGET;
    let dir = cache_dir(h);
    tokens_today_with_budget(h, dir.as_deref(), midnight, spec, budget)
}

#[cfg(test)]
fn tokens_today_in(h: &Path, dir: Option<&Path>, midnight: i64, spec: &Spec) -> Report {
    tokens_today_with_budget(h, dir, midnight, spec, cache::SHARD_BUDGET)
}

fn tokens_today_with_budget(
    h: &Path,
    dir: Option<&Path>,
    midnight: i64,
    spec: &Spec,
    shard_budget: usize,
) -> Report {
    let t0 = Instant::now();
    let root = h.join(spec.rel_root);
    let root_b = root.as_os_str().as_encoded_bytes().to_vec();
    let mut found = Vec::new();
    (spec.discover)(&root, midnight, &mut found);
    let t_walk = t0.elapsed();

    let loaded = dir.and_then(|d| load(d, spec)).filter(|c| c.root == root_b);
    let warm = loaded.is_some();
    let mut c = loaded.unwrap_or_else(|| Cache::empty(&root_b, midnight));
    let mut dirty = !warm;
    let mut new_day = false;
    if c.midnight != midnight {
        new_day = true;
        dirty = true;
        c.midnight = midnight;
        c.winners.clear();
        c.nokey = [0; 4];
        for f in &mut c.files {
            if f.max_ts >= midnight {
                f.reset();
            }
        }
    }

    let rec = reconcile_files(&mut c, &found, midnight, &mut dirty);
    let (order, todo, mut rebuild) = (rec.order, rec.todo, rec.rebuild);
    let plans = prepare_plans(&mut c, &todo, midnight, &mut rebuild, &mut dirty);
    let summary = scan_plans_batched(&mut c, &plans, &order, midnight, spec, &mut dirty);
    let t_scan = t0.elapsed();

    let mut total = summary.total;
    let mut bytes = summary.bytes;
    let total_jobs = summary.jobs;
    let threads = summary.threads;
    #[cfg(test)]
    let mut peak_open_fds = summary.peak_open_fds;

    // If a file that previously counted today failed final fingerprint verification mid-scan,
    // rebuild today's totals cleanly from a fresh walk so invalidated content cannot linger.
    if summary.invalidated_today {
        rebuild = true;
        c = Cache::empty(&root_b, midnight);
        let mut found2 = Vec::new();
        (spec.discover)(&root, midnight, &mut found2);
        let rec2 = reconcile_files(&mut c, &found2, midnight, &mut dirty);
        let (order2, todo2, mut rb2) = (rec2.order, rec2.todo, rec2.rebuild);
        let plans2 = prepare_plans(&mut c, &todo2, midnight, &mut rb2, &mut dirty);
        let summary2 = scan_plans_batched(&mut c, &plans2, &order2, midnight, spec, &mut dirty);
        total = summary2.total;
        bytes = bytes.saturating_add(summary2.bytes);
        #[cfg(test)]
        {
            peak_open_fds = peak_open_fds.max(summary2.peak_open_fds);
        }
        if let Some(d) = dir {
            compact_cache(&mut c, &order2, &mut dirty);
            cache::save_with_budget(d, spec, &c, shard_budget);
        }
    } else if let Some(d) = dir {
        compact_cache(&mut c, &order, &mut dirty);
        if dirty {
            cache::save_with_budget(d, spec, &c, shard_budget);
        }
    }

    let [input, output, cache_write, cache_read] = total;
    let trace = format!(
        "{}: {} files walked ({} today), {} read ({} chunks, {} threads), {:.1} MB, cache {}{}{} | walk {:.1} ms, scan {:.1} ms, total {:.1} ms",
        spec.label,
        found.len(),
        todo.len(),
        plans.len(),
        total_jobs,
        threads.max(1),
        bytes as f64 / 1e6,
        if warm { "warm" } else { "cold" },
        if new_day && warm { ", new day" } else { "" },
        if rebuild { ", rebuild" } else { "" },
        t_walk.as_secs_f64() * 1e3,
        (t_scan - t_walk).as_secs_f64() * 1e3,
        t0.elapsed().as_secs_f64() * 1e3,
    );
    Report {
        value: serde_json::json!({
            "today_total": sum_tok(total),
            "today_output": output,
            "today_uncached_input": input,
            "today_cache_read": cache_read,
            "today_cache_write": cache_write,
            "source": "local transcripts on this computer",
        }),
        trace,
        #[cfg(test)]
        peak_open_fds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::unique_test_dir;
    use serde_json::json;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    fn bump_mtime(p: &Path, add_secs: i64) {
        use std::os::unix::fs::MetadataExt;
        let md = fs::metadata(p).unwrap();
        let new_sec = md.mtime() + add_secs;
        let times = [
            libc::timespec {
                tv_sec: new_sec,
                tv_nsec: 123_456,
            },
            libc::timespec {
                tv_sec: new_sec,
                tv_nsec: 123_456,
            },
        ];
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path and two timespecs.
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0);
    }

    #[test]
    fn gemini_scanner_dedupes_within_file_not_across_files_and_ignores_full_transcript() {
        let dir = unique_test_dir("au-gemini-tok");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64; // 2025-11-20T00:00:00Z
        let c1 = dir.join(".gemini/antigravity-cli/brain/conv-1/.system_generated/logs");
        let c2 = dir.join(".gemini/antigravity-cli/brain/conv-2/.system_generated/logs");
        fs::create_dir_all(&c1).unwrap();
        fs::create_dir_all(&c2).unwrap();

        let lines1 = [
            json!({"step_index": 0, "type": "PLANNER_RESPONSE", "created_at": "2025-11-19T23:59:59Z", "input_tokens": 999, "output_tokens": 999}).to_string(),
            json!({"step_index": 1, "type": "GENERIC", "created_at": "2025-11-20T01:00:00Z", "content": "\"PLANNER_RESPONSE\"", "input_tokens": 888}).to_string(),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T01:00:01Z", "status": "ERROR"}).to_string(),
            json!({"step_index": 3, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T01:00:02Z", "input_tokens": 100, "output_tokens": 40, "cache_creation_tokens": 10, "cache_read_tokens": 500}).to_string(),
            json!({"step_index": 3, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T01:00:03Z", "input_tokens": 999, "output_tokens": 999}).to_string(),
            json!({"type": "PLANNER_RESPONSE", "created_at": "2025-11-20T01:00:04Z", "input_tokens": 5, "output_tokens": 2}).to_string(),
            json!({"type": "PLANNER_RESPONSE", "created_at": "2025-11-20T01:00:05Z", "input_tokens": 5, "output_tokens": 2}).to_string(),
        ];
        fs::write(c1.join("transcript.jsonl"), lines1.join("\n") + "\n").unwrap();
        fs::write(
            c1.join("transcript_full.jsonl"),
            json!({"step_index": 99, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T01:00:02Z", "input_tokens": 50000, "output_tokens": 50000}).to_string() + "\n",
        )
        .unwrap();
        fs::write(
            c2.join("transcript.jsonl"),
            json!({"step_index": 3, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T02:00:00Z", "input_tokens": 200, "output_tokens": 60, "cache_read_tokens": 300}).to_string() + "\n",
        )
        .unwrap();

        // Ignore similarly named user artifacts and links at every level.
        use std::os::unix::fs::symlink;
        let brain = dir.join(".gemini/antigravity-cli/brain");
        fs::copy(
            c1.join("transcript.jsonl"),
            brain.join("conv-1/transcript.jsonl"),
        )
        .unwrap();
        symlink(brain.join("conv-1"), brain.join("conv-link")).unwrap();
        fs::create_dir_all(brain.join("conv-3/.system_generated")).unwrap();
        symlink(&c1, brain.join("conv-3/.system_generated/logs")).unwrap();
        fs::create_dir_all(brain.join("conv-4/.system_generated/logs")).unwrap();
        symlink(
            c1.join("transcript.jsonl"),
            brain.join("conv-4/.system_generated/logs/transcript.jsonl"),
        )
        .unwrap();

        let r1 = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        assert!(r1.trace.contains("cache cold"), "{}", r1.trace);
        assert_eq!(r1.value["today_uncached_input"], 310);
        assert_eq!(r1.value["today_output"], 104);
        assert_eq!(r1.value["today_total"], 310 + 104 + 10 + 800);
        assert_eq!(r1.value["today_cache_read"], 800);
        assert_eq!(r1.value["today_cache_write"], 10);
        assert!(cache.join("gemini-tokens-v1.bin").exists());

        let mut f = OpenOptions::new()
            .append(true)
            .open(c2.join("transcript.jsonl"))
            .unwrap();
        writeln!(
            f,
            "{}",
            json!({"step_index": 4, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T03:00:00Z", "input_tokens": 20, "output_tokens": 6})
        )
        .unwrap();
        let r2 = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        assert!(r2.trace.contains("cache warm"), "{}", r2.trace);
        assert_eq!(r2.value["today_uncached_input"], 330);
        assert_eq!(r2.value["today_output"], 110);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn non_utf8_line_zero_and_line_two_recover_after_repair() {
        let dir = unique_test_dir("au-utf8-recover");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;
        let c1 = dir.join(".gemini/antigravity-cli/brain/conv-1/.system_generated/logs");
        fs::create_dir_all(&c1).unwrap();
        let path = c1.join("transcript.jsonl");

        // 1) Invalid UTF-8 on line 0 sets offset = 0, stopped = true.
        fs::write(&path, b"\xff\xfe\n").unwrap();
        assert_eq!(
            tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC).value["today_total"],
            0
        );

        // 2) Valid line 0 + invalid UTF-8 line 1 sets offset > 0, stopped = true.
        let line0 = json!({"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T04:00:00Z", "input_tokens": 42, "output_tokens": 8}).to_string();
        let mut bytes = format!("{line0}\n").into_bytes();
        bytes.extend_from_slice(b"\xff\xfe\n");
        fs::write(&path, &bytes).unwrap();
        bump_mtime(&path, 2);
        let r_mid = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        assert_eq!(r_mid.value["today_total"], 50);

        // 3) Repair line 1 in place (valid JSONL) -> warm MUST match cold!
        let line1 = json!({"step_index": 2, "type": "PLANNER_RESPONSE", "created_at": "2025-11-20T04:01:00Z", "input_tokens": 100, "output_tokens": 25}).to_string();
        fs::write(&path, format!("{line0}\n{line1}\n")).unwrap();
        bump_mtime(&path, 4);
        let warm = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        let cold = tokens_today_in(&dir, None, midnight, &GEMINI_SPEC);
        assert_eq!(warm.value, cold.value);
        assert_eq!(warm.value["today_total"], 175);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn same_inode_same_size_middle_rewrite_invalidates_and_matches_cold() {
        let dir = unique_test_dir("au-mid-rewrite");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;
        let proj = dir.join(".claude/projects/p1");
        fs::create_dir_all(&proj).unwrap();
        let path = proj.join("sess.jsonl");

        let mk = |mid: &str, rid: &str, inp: u64, pad: &str| {
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":\"2025-11-20T05:00:00Z\",\"requestId\":\"{rid}\",\"pad\":\"{pad}\",\"message\":{{\"id\":\"{mid}\",\"usage\":{{\"input_tokens\":{inp},\"output_tokens\":10}}}}}}\n"
            )
        };
        let header = mk("m0", "r0", 10, &"A".repeat(120));
        let middle = mk("m1", "r1", 100, "mid");
        let footer = mk("m2", "r2", 20, &"Z".repeat(120));
        let original = format!("{header}{middle}{footer}");
        fs::write(&path, &original).unwrap();

        let r1 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert_eq!(r1.value["today_uncached_input"], 130);

        // In-place rewrite of middle record: 100 -> 900 (EXACT same inode, EXACT same file size,
        // IDENTICAL first 64 bytes and IDENTICAL last 64 bytes — only middle bytes & mtime change!).
        let replaced_middle = mk("m1", "r1", 900, "mid");
        assert_eq!(middle.len(), replaced_middle.len());
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.write_all_at(replaced_middle.as_bytes(), header.len() as u64)
            .unwrap();
        drop(f);
        bump_mtime(&path, 5);

        let warm = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        let cold = tokens_today_in(&dir, None, midnight, &CLAUDE_SPEC);
        assert_eq!(warm.value, cold.value);
        assert_eq!(
            warm.value["today_uncached_input"], 930,
            "same-size middle rewrite must be recounted"
        );

        // Truncate/rotate & delete -> warm must equal cold
        fs::write(&path, &header).unwrap();
        bump_mtime(&path, 10);
        let warm_trunc = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        let cold_trunc = tokens_today_in(&dir, None, midnight, &CLAUDE_SPEC);
        assert_eq!(warm_trunc.value, cold_trunc.value);
        assert_eq!(warm_trunc.value["today_uncached_input"], 10);

        // Midnight rollover -> previous day excluded
        let next_day = midnight + 86_400;
        let warm_roll = tokens_today_in(&dir, Some(&cache), next_day, &CLAUDE_SPEC);
        assert!(warm_roll.trace.contains("new day"), "{}", warm_roll.trace);
        assert_eq!(warm_roll.value["today_total"], 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_binary_cache_rebuilds_cleanly() {
        let dir = unique_test_dir("au-corrupt-cache");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;
        let proj = dir.join(".claude/projects/p1");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("s.jsonl"),
            json!({
                "type": "assistant",
                "timestamp": "2025-11-20T06:00:00Z",
                "requestId": "r1",
                "message": { "id": "m1", "usage": { "input_tokens": 55, "output_tokens": 45 } }
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        let r1 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert_eq!(r1.value["today_total"], 100);

        // Flip a byte in the binary cache to break FNV checksum
        let cpath = cache.join("claude-tokens-v1.bin");
        let mut raw = fs::read(&cpath).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        fs::write(&cpath, &raw).unwrap();

        let r2 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert!(
            r2.trace.contains("cache cold"),
            "corrupt cache must fall back to cold scan: {}",
            r2.trace
        );
        assert_eq!(r2.value["today_total"], 100);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unterminated_tail_persists_across_warm_scans_and_handles_newline_and_middle_rewrite() {
        let dir = unique_test_dir("au-provisional-tail");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;

        // ---- 1) Claude transcript format ----
        let cproj = dir.join(".claude/projects/p-tail");
        fs::create_dir_all(&cproj).unwrap();
        let cpath = cproj.join("tail.jsonl");
        let c_rec1 = json!({
            "type": "assistant",
            "timestamp": "2025-11-20T06:00:00Z",
            "requestId": "req-1",
            "message": { "id": "m1", "usage": { "input_tokens": 100, "output_tokens": 20 } }
        })
        .to_string();
        let c_rec2_unterm = json!({
            "type": "assistant",
            "timestamp": "2025-11-20T06:05:00Z",
            "requestId": "req-2",
            "message": { "id": "m2", "usage": { "input_tokens": 200, "output_tokens": 50 } }
        })
        .to_string();

        // Single complete unterminated record: cold == warm1 == warm2
        fs::write(&cpath, &c_rec2_unterm).unwrap();
        let c_cold0 = tokens_today_in(&dir, None, midnight, &CLAUDE_SPEC);
        let c_warm1 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        let c_warm2 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert_eq!(c_cold0.value["today_total"], 250);
        assert_eq!(c_warm1.value, c_cold0.value);
        assert_eq!(
            c_warm2.value, c_cold0.value,
            "warm scan must preserve unterminated tail"
        );

        // Appending '\n' commits record exactly once (zero double-counting!)
        {
            let mut f = OpenOptions::new().append(true).open(&cpath).unwrap();
            f.write_all(b"\n").unwrap();
        }
        bump_mtime(&cpath, 2);
        let c_after_nl_warm = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        let c_after_nl_cold = tokens_today_in(&dir, None, midnight, &CLAUDE_SPEC);
        assert_eq!(c_after_nl_warm.value, c_after_nl_cold.value);
        assert_eq!(c_after_nl_warm.value["today_total"], 250);

        // Committed record + unterminated tail, then same-size middle rewrite -> invalidates & recounts!
        let c_rec1_alt = json!({
            "type": "assistant",
            "timestamp": "2025-11-20T06:00:00Z",
            "requestId": "req-1",
            "message": { "id": "m1", "usage": { "input_tokens": 900, "output_tokens": 20 } }
        })
        .to_string();
        assert_eq!(c_rec1.len(), c_rec1_alt.len());
        fs::write(&cpath, format!("{c_rec1}\n{c_rec2_unterm}")).unwrap();
        bump_mtime(&cpath, 4);
        let before_rewrite = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert_eq!(before_rewrite.value["today_total"], 120 + 250);

        {
            let f = OpenOptions::new().write(true).open(&cpath).unwrap();
            f.write_all_at(c_rec1_alt.as_bytes(), 0).unwrap();
        }
        bump_mtime(&cpath, 8);
        let after_rewrite_warm = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        let after_rewrite_cold = tokens_today_in(&dir, None, midnight, &CLAUDE_SPEC);
        assert_eq!(after_rewrite_warm.value, after_rewrite_cold.value);
        assert_eq!(
            after_rewrite_warm.value["today_total"],
            920 + 250,
            "same-size middle rewrite with unfinished tail must invalidate and recount"
        );

        // ---- 2) Gemini transcript format ----
        let gdir = dir.join(".gemini/antigravity-cli/brain/conv-tail/.system_generated/logs");
        fs::create_dir_all(&gdir).unwrap();
        let gpath = gdir.join("transcript.jsonl");
        let g_rec1 = json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "created_at": "2025-11-20T07:00:00Z",
            "input_tokens": 300,
            "output_tokens": 40,
            "cache_creation_tokens": 10,
            "cache_read_tokens": 100
        })
        .to_string();
        let g_rec2_unterm = json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "created_at": "2025-11-20T07:05:00Z",
            "input_tokens": 500,
            "output_tokens": 60,
            "cache_creation_tokens": 0,
            "cache_read_tokens": 100
        })
        .to_string();

        fs::write(&gpath, &g_rec2_unterm).unwrap();
        let g_cold0 = tokens_today_in(&dir, None, midnight, &GEMINI_SPEC);
        let g_warm1 = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        let g_warm2 = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        assert_eq!(g_cold0.value["today_total"], 660);
        assert_eq!(g_warm1.value, g_cold0.value);
        assert_eq!(
            g_warm2.value, g_cold0.value,
            "Gemini warm scan must preserve unterminated tail"
        );

        {
            let mut f = OpenOptions::new().append(true).open(&gpath).unwrap();
            f.write_all(b"\n").unwrap();
        }
        bump_mtime(&gpath, 2);
        let g_nl_warm = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        let g_nl_cold = tokens_today_in(&dir, None, midnight, &GEMINI_SPEC);
        assert_eq!(g_nl_warm.value, g_nl_cold.value);
        assert_eq!(g_nl_warm.value["today_total"], 660);

        // Gemini committed record + unterminated tail, then same-size middle rewrite
        let g_rec1_alt = json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "created_at": "2025-11-20T07:00:00Z",
            "input_tokens": 800,
            "output_tokens": 40,
            "cache_creation_tokens": 10,
            "cache_read_tokens": 100
        })
        .to_string();
        assert_eq!(g_rec1.len(), g_rec1_alt.len());
        fs::write(&gpath, format!("{g_rec1}\n{g_rec2_unterm}")).unwrap();
        bump_mtime(&gpath, 4);
        let g_before = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        assert_eq!(g_before.value["today_total"], 450 + 660);

        {
            let f = OpenOptions::new().write(true).open(&gpath).unwrap();
            f.write_all_at(g_rec1_alt.as_bytes(), 0).unwrap();
        }
        bump_mtime(&gpath, 8);
        let g_after_warm = tokens_today_in(&dir, Some(&cache), midnight, &GEMINI_SPEC);
        let g_after_cold = tokens_today_in(&dir, None, midnight, &GEMINI_SPEC);
        assert_eq!(g_after_warm.value, g_after_cold.value);
        assert_eq!(g_after_warm.value["today_total"], 950 + 660);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn large_85k_winners_compact_cache_reloads_warm_under_4mib() {
        use std::fmt::Write as _;
        let dir = unique_test_dir("au-tok-85k");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;
        let proj = dir.join(".claude/projects/p-big");
        fs::create_dir_all(&proj).unwrap();

        // 5 files × 17,000 unique dedup winners = 85,000 winners (exceeded 4 MiB in old 52B format!).
        let files_n = 5usize;
        let per_file = 17_000usize;
        let mut expected_input = 0u64;
        let mut expected_output = 0u64;
        for fi in 0..files_n {
            let mut buf = String::with_capacity(per_file * 150);
            for j in 0..per_file {
                let id = fi * per_file + j;
                let _ = writeln!(
                    buf,
                    r#"{{"type":"assistant","timestamp":"2025-11-20T06:00:00Z","requestId":"r{id}","message":{{"id":"m{id}","usage":{{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":20}}}}}}"#
                );
                expected_input += 10;
                expected_output += 5;
            }
            fs::write(proj.join(format!("s-{fi}.jsonl")), &buf).unwrap();
        }
        let expected_total = (files_n * per_file) as u64 * 35;

        let r_cold = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert_eq!(r_cold.value["today_total"], expected_total);
        assert_eq!(r_cold.value["today_uncached_input"], expected_input);
        assert_eq!(r_cold.value["today_output"], expected_output);

        // Verify persisted cache stays strictly below the 4 MiB read cap (compact varint ~1.5 MiB!)
        let csize = fs::metadata(cache.join("claude-tokens-v1.bin"))
            .unwrap()
            .len();
        assert!(
            csize < crate::cache::MAX_CACHE_FILE_BYTES,
            "85k-winner cache file must be < 4 MiB, got {csize} bytes"
        );

        // Warm rescan MUST reload cleanly with 0 files re-read and exact matching totals!
        let r_warm = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert!(
            r_warm.trace.contains("cache warm"),
            "85k-winner cache failed warm reload: {}",
            r_warm.trace
        );
        assert!(
            r_warm.trace.contains(", 0 read"),
            "warm reload must read 0 unchanged files: {}",
            r_warm.trace
        );
        assert_eq!(r_warm.value, r_cold.value);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn batched_scan_bounds_open_fds_across_250_changed_files() {
        let dir = unique_test_dir("au-tok-250fds");
        let cache = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;
        let proj = dir.join(".claude/projects/p-many");
        fs::create_dir_all(&proj).unwrap();

        let count = 250usize;
        for i in 0..count {
            let line = json!({
                "type": "assistant",
                "timestamp": "2025-11-20T06:00:00Z",
                "requestId": format!("req-{i}"),
                "message": { "id": format!("msg-{i}"), "usage": { "input_tokens": 11, "output_tokens": 9 } }
            })
            .to_string()
                + "\n";
            fs::write(proj.join(format!("f-{i:03}.jsonl")), line).unwrap();
        }

        let r1 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert_eq!(r1.value["today_total"], (count as u64) * 20);
        assert!(
            r1.peak_open_fds <= scan::PLAN_BATCH_SIZE,
            "peak open FDs {} exceeded batch cap {}",
            r1.peak_open_fds,
            scan::PLAN_BATCH_SIZE
        );

        let r2 = tokens_today_in(&dir, Some(&cache), midnight, &CLAUDE_SPEC);
        assert!(r2.trace.contains("cache warm"), "{}", r2.trace);
        assert_eq!(r2.value, r1.value);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn multi_shard_overflow_interrupted_save_and_day_rollover() {
        use std::fmt::Write as _;
        let dir = unique_test_dir("au-tok-shards");
        let cache_dir = dir.join(".cache/agent-usage");
        let midnight = 1_763_596_800i64;
        let proj = dir.join(".claude/projects/p-shards");
        fs::create_dir_all(&proj).unwrap();

        // 1,600 unique winners with an 8 KiB test shard budget -> forces >= 3 overflow shards!
        let n = 1_600usize;
        let mut buf = String::with_capacity(n * 150);
        for i in 0..n {
            let _ = writeln!(
                buf,
                r#"{{"type":"assistant","timestamp":"2025-11-20T06:00:00Z","requestId":"sr{i}","message":{{"id":"sm{i}","usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
            );
        }
        let fpath = proj.join("s.jsonl");
        fs::write(&fpath, &buf).unwrap();

        let small_budget = 8 * 1024;
        let r_gen1 =
            tokens_today_with_budget(&dir, Some(&cache_dir), midnight, &CLAUDE_SPEC, small_budget);
        assert_eq!(r_gen1.value["today_total"], (n as u64) * 15);

        // Verify >= 3 real overflow shards exist on disk and every file is <= small_budget!
        for idx in 0..3 {
            let sp = cache_dir.join(cache::shard_name(CLAUDE_SPEC.cache_file, idx));
            assert!(sp.exists(), "expected overflow shard {idx} at {sp:?}");
            assert!(
                fs::metadata(&sp).unwrap().len() as usize <= small_budget,
                "shard {idx} exceeded budget"
            );
        }
        let gen1_shard1 =
            fs::read(cache_dir.join(cache::shard_name(CLAUDE_SPEC.cache_file, 1))).unwrap();

        // 1) Warm reload across all overflow shards succeeds with 0 files re-read!
        let r_warm =
            tokens_today_with_budget(&dir, Some(&cache_dir), midnight, &CLAUDE_SPEC, small_budget);
        assert!(
            r_warm.trace.contains("cache warm") && r_warm.trace.contains(", 0 read"),
            "multi-shard warm reload failed: {}",
            r_warm.trace
        );
        assert_eq!(r_warm.value, r_gen1.value);

        // 2) Interrupted/overlapping same-day save: append 50 records -> saves gen2 shards.
        //    Then overwrite gen2's .s1 with gen1's valid same-day .s1 (different generation_id/digest).
        //    Warm load MUST reject the mismatched shard and rebuild exact gen2 totals!
        {
            let mut f = OpenOptions::new().append(true).open(&fpath).unwrap();
            for i in n..(n + 50) {
                writeln!(
                    f,
                    r#"{{"type":"assistant","timestamp":"2025-11-20T06:05:00Z","requestId":"sr{i}","message":{{"id":"sm{i}","usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
                )
                .unwrap();
            }
        }
        bump_mtime(&fpath, 5);
        let r_gen2 =
            tokens_today_with_budget(&dir, Some(&cache_dir), midnight, &CLAUDE_SPEC, small_budget);
        assert_eq!(r_gen2.value["today_total"], ((n + 50) as u64) * 15);

        // Plant gen1's valid same-day shard 1 over gen2's shard 1 -> generation/digest mismatch!
        let s1_path = cache_dir.join(cache::shard_name(CLAUDE_SPEC.cache_file, 1));
        fs::write(&s1_path, &gen1_shard1).unwrap();
        let r_mismatch =
            tokens_today_with_budget(&dir, Some(&cache_dir), midnight, &CLAUDE_SPEC, small_budget);
        assert!(
            r_mismatch.trace.contains("cache cold"),
            "mismatched shard generation/digest must trigger clean cold rebuild: {}",
            r_mismatch.trace
        );
        assert_eq!(r_mismatch.value["today_total"], ((n + 50) as u64) * 15);

        // 3) Day rollover prunes all previous-day overflow shards cleanly!
        let next_day = midnight + 86_400;
        let r_roll =
            tokens_today_with_budget(&dir, Some(&cache_dir), next_day, &CLAUDE_SPEC, small_budget);
        assert!(r_roll.trace.contains("new day"), "{}", r_roll.trace);
        assert_eq!(r_roll.value["today_total"], 0);
        for idx in 0..3 {
            let sp = cache_dir.join(cache::shard_name(CLAUDE_SPEC.cache_file, idx));
            assert!(
                !sp.exists(),
                "day rollover must prune previous-day shard {idx}"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }
}
