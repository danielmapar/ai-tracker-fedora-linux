//! Centralized private cache directory resolution, ownership-validated safe file reads/deletes,
//! atomic private writes, and strict account-scoped last-good fallback storage.

use crate::system::{env_on, home, now};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum size accepted for cached JSON / binary state files (4 MiB).
pub const MAX_CACHE_FILE_BYTES: u64 = 4 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Pure cache directory resolver (aligned 1:1 with JS `lib/collector.js` — R2-10, R7-10).
/// - `no_cache` (`AGENT_USAGE_NO_CACHE=1`) disables caching.
/// - `AGENT_USAGE_CACHE_DIR`: trimmed; empty/whitespace-only disables caching (`None`);
///   relative paths (e.g. `"."`, `"relative/dir"`) are REJECTED (`None`, never `chmod 0700` CWD!);
///   only absolute paths override the location.
/// - Otherwise honors absolute `XDG_CACHE_HOME` (matching GLib/GNOME Shell), else `$HOME/.cache/agent-usage`.
pub fn resolve_cache_dir_from(
    h: &Path,
    no_cache: bool,
    cache_override: Option<&OsStr>,
    xdg_cache_home: Option<&OsStr>,
) -> Option<PathBuf> {
    if no_cache {
        return None;
    }
    if let Some(d) = cache_override {
        let p = match d.to_str() {
            Some(s) => {
                let t = s.trim();
                if t.is_empty() {
                    return None;
                }
                PathBuf::from(t)
            }
            None => PathBuf::from(d),
        };
        return p.is_absolute().then_some(p);
    }
    if let Some(xdg) = xdg_cache_home.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Some(p.join("agent-usage"));
        }
    }
    Some(h.join(".cache/agent-usage"))
}

/// Resolve the collector cache directory from process environment.
pub fn cache_dir(h: &Path) -> Option<PathBuf> {
    let no_cache = env_on("AGENT_USAGE_NO_CACHE");
    let cache_override = std::env::var_os("AGENT_USAGE_CACHE_DIR");
    let xdg_cache_home = std::env::var_os("XDG_CACHE_HOME");
    resolve_cache_dir_from(
        h,
        no_cache,
        cache_override.as_deref(),
        xdg_cache_home.as_deref(),
    )
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Verify immediate parent directory is not a symlink and not an unsticky foreign-writable dir.
fn parent_dir_safe(dir: &Path, uid: u32) -> bool {
    let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return true;
    };
    let Ok(pmd) = fs::symlink_metadata(parent) else {
        // Parent may not exist yet before DirBuilder::create; if it doesn't exist, check closest existing ancestor.
        return parent.parent().is_none_or(|anc| parent_dir_safe(anc, uid));
    };
    if pmd.file_type().is_symlink() || !pmd.is_dir() {
        return false;
    }
    let mode = pmd.permissions().mode();
    let sticky = (mode & 0o1000) != 0;
    let writable_by_others = (mode & 0o022) != 0;
    // Allow our own non-symlink dir, or a sticky system root like /tmp (1777), or non-writable system dirs (/home, /).
    pmd.uid() == uid || !writable_by_others || sticky
}

/// Validate an existing cache directory BEFORE reading or deleting any file inside it (R2-10):
/// rejects symlinks, symlinked parents, foreign ownership, and group/world-writable directories.
pub fn is_safe_existing_dir(dir: &Path) -> bool {
    let uid = current_uid();
    if !parent_dir_safe(dir, uid) {
        return false;
    }
    let Ok(md) = fs::symlink_metadata(dir) else {
        return false;
    };
    !md.file_type().is_symlink()
        && md.is_dir()
        && md.uid() == uid
        && (md.permissions().mode() & 0o022) == 0
}

/// Ensure `dir` is a real directory owned by the current UID with mode `0700` and safe parent.
/// Rejects symlinks, symlinked parents, foreign-owned directories, and dirs that cannot be tightened.
pub fn private_dir(dir: &Path) -> bool {
    let uid = current_uid();
    if !parent_dir_safe(dir, uid) {
        return false;
    }
    if let Ok(md) = fs::symlink_metadata(dir) {
        if md.file_type().is_symlink() || !md.is_dir() {
            return false;
        }
    } else if fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .is_err()
    {
        return false;
    }
    if !parent_dir_safe(dir, uid) {
        return false;
    }
    let Ok(md) = fs::symlink_metadata(dir) else {
        return false;
    };
    if md.file_type().is_symlink() || !md.is_dir() || md.uid() != uid {
        return false;
    }
    if md.permissions().mode() & 0o077 != 0 {
        if fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).is_err() {
            return false;
        }
        let Ok(md2) = fs::symlink_metadata(dir) else {
            return false;
        };
        if md2.file_type().is_symlink()
            || !md2.is_dir()
            || md2.uid() != uid
            || (md2.permissions().mode() & 0o077 != 0)
        {
            return false;
        }
    }
    true
}

/// Serialize concurrent collectors around a login renewal. Callers must re-read the login
/// once they hold the lock: the previous holder has usually just renewed it.
pub fn lock_dir(dir: &Path, deadline: std::time::Instant) -> Option<fs::File> {
    use std::os::fd::AsRawFd;
    if !private_dir(dir) {
        return None;
    }
    let file = fs::File::open(dir).ok()?;
    loop {
        // SAFETY: the directory fd stays open for the lifetime of the guard.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(file);
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
            || std::time::Instant::now() >= deadline
        {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

/// Read a regular non-symlink file without blocking (rejects FIFOs/sockets/symlinks and files > `max_bytes`).
pub fn read_bytes_capped(p: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() || md.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity((md.len() as usize).min(64 * 1024));
    f.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

/// Read a cached file inside `dir` ONLY after validating directory & file ownership, non-symlink
/// ancestry, non-writable-by-others permissions, regular file type, and byte cap.
pub fn read_cache_bytes(dir: &Path, name: &str, max_bytes: u64) -> Option<Vec<u8>> {
    if !is_safe_cache_name(name) || !is_safe_existing_dir(dir) {
        return None;
    }
    let uid = current_uid();
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
        .ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file()
        || md.uid() != uid
        || (md.permissions().mode() & 0o022) != 0
        || md.len() > max_bytes
    {
        return None;
    }
    let mut buf = Vec::with_capacity((md.len() as usize).min(64 * 1024));
    f.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

/// Read and parse a verified private cached JSON file inside `dir`.
pub fn read_cache_json(dir: &Path, name: &str) -> Option<Value> {
    let b = read_cache_bytes(dir, name, MAX_CACHE_FILE_BYTES)?;
    serde_json::from_slice(&b).ok()
}

/// Safely delete a cached file ONLY when both `dir` and the target file pass ownership/symlink checks.
pub fn remove_cache_file(dir: &Path, name: &str) -> bool {
    if !is_safe_cache_name(name) || !is_safe_existing_dir(dir) {
        return false;
    }
    let path = dir.join(name);
    let uid = current_uid();
    let Ok(md) = fs::symlink_metadata(&path) else {
        return false;
    };
    if md.file_type().is_symlink() || !md.is_file() || md.uid() != uid {
        return false;
    }
    fs::remove_file(&path).is_ok()
}

/// Read and parse a regular non-symlink JSON file capped at `MAX_CACHE_FILE_BYTES`.
pub fn read_json(p: &Path) -> Option<Value> {
    let b = read_bytes_capped(p, MAX_CACHE_FILE_BYTES)?;
    serde_json::from_slice(&b).ok()
}

fn create_temp(tmp: &Path) -> std::io::Result<File> {
    let open = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp)
    };
    match open() {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            fs::remove_file(tmp)?;
            open()
        }
        r => r,
    }
}

fn is_safe_cache_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != "."
        && name != ".."
}

/// Atomic write of a private (mode `0600`) file in a verified private cache directory.
/// Returns `true` iff both write and atomic rename succeeded.
pub fn write_private_checked(dir: &Path, name: &str, data: &[u8]) -> bool {
    if !is_safe_cache_name(name) || !private_dir(dir) {
        return false;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let ok = create_temp(&tmp)
        .and_then(|mut f| f.write_all(data))
        .is_ok();
    if !ok || fs::rename(&tmp, dir.join(name)).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Atomic write of a private (mode `0600`) file in a verified private cache directory.
pub fn write_private(dir: &Path, name: &str, data: &[u8]) {
    let _ = write_private_checked(dir, name, data);
}

/// Typed account identity distinguishing email addresses from opaque account IDs (R9-05).
/// Eliminates `@`-substring heuristics so an `accountId` like `"acct@example.invalid"` is always
/// serialized and matched as `account_id` / `id:...`, never misclassified as `account_email`.
pub const MAX_ACCOUNT_IDENTITY_CHARS: usize = 256;

/// Typed account identity distinguishing email addresses from opaque account IDs (R9-05, R12-09).
/// Eliminates `@`-substring heuristics and silent prefix truncation: rejects empty, whitespace/
/// control-containing, or `> 256`-char identifiers cleanly so distinct long IDs never collide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountIdentity {
    Email(String),
    Id(String),
}

impl AccountIdentity {
    /// Bind cached data to a provider, user and workspace without exposing raw routing IDs.
    pub fn fingerprint(provider: &str, fields: &impl serde::Serialize) -> Result<String, ()> {
        use std::fmt::Write;
        let encoded = serde_json::to_vec(fields).map_err(|_| ())?;
        let hash = ring::digest::digest(&ring::digest::SHA256, &encoded);
        let mut id = format!("{provider}-");
        for b in hash.as_ref() {
            write!(&mut id, "{b:02x}").unwrap();
        }
        Ok(id)
    }

    fn validate_ident(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > MAX_ACCOUNT_IDENTITY_CHARS
            || trimmed
                .chars()
                .any(|c| crate::text::is_forbidden_char(c) || c.is_whitespace())
        {
            return None;
        }
        Some(trimmed.to_string())
    }

    pub fn email(raw: &str) -> Option<Self> {
        Self::validate_ident(raw).map(Self::Email)
    }

    pub fn id(raw: &str) -> Option<Self> {
        Self::validate_ident(raw).map(Self::Id)
    }

    /// Extract normalized identity from a provider `account` object (`account_id` takes precedence
    /// when present; an invalid/oversized `account_id` fails closed instead of falling back to `email`,
    /// aligned 1:1 with JS `accountIdentity()`, R13-06).
    pub fn from_account_value(acc: &Value) -> Option<Self> {
        if acc.get("logged_in").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        if let Some(raw_id) = acc.get("account_id").filter(|v| !v.is_null()) {
            return raw_id.as_str().and_then(Self::id);
        }
        acc.get("email")
            .and_then(Value::as_str)
            .and_then(Self::email)
    }

    /// Extract normalized identity from a wire/placeholder payload tagged with `account_id` or
    /// `account_email` (R14-06). If `account_id` is present and non-null, an invalid value
    /// (`123`, `{}`, `""`, whitespace, BiDi, `> 256` chars) fails closed instead of falling back
    /// to `account_email`!
    pub fn from_tagged_payload(val: &Value) -> Option<Self> {
        if let Some(raw_id) = val.get("account_id").filter(|v| !v.is_null()) {
            return raw_id.as_str().and_then(Self::id);
        }
        if let Some(raw_email) = val.get("account_email").filter(|v| !v.is_null()) {
            return raw_email.as_str().and_then(Self::email);
        }
        None
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Email(_) => "email",
            Self::Id(_) => "id",
        }
    }

    pub fn raw(&self) -> &str {
        match self {
            Self::Email(s) | Self::Id(s) => s.as_str(),
        }
    }

    pub fn canonical_key(&self) -> String {
        match self {
            Self::Email(e) => format!("email:{}", e.to_ascii_lowercase()),
            Self::Id(id) => format!("id:{}", id.to_ascii_lowercase()),
        }
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.kind_str() == other.kind_str() && self.raw().eq_ignore_ascii_case(other.raw())
    }
}

fn tag_wire_account(v: &mut Value, acct: &AccountIdentity) {
    if let Some(obj) = v.as_object_mut() {
        match acct {
            AccountIdentity::Email(e) => {
                obj.remove("account_id");
                obj.insert("account_email".into(), json!(e));
            }
            AccountIdentity::Id(id) => {
                obj.remove("account_email");
                obj.insert("account_id".into(), json!(id));
            }
        }
    }
}

/// Last good value of an account-scoped live part, persisted in `dir`.
///
/// Security invariants (R2-01, R2-10, R8-03, R9-05):
/// - Successful values are saved ONLY when a typed `AccountIdentity` is known, tagged with
///   `_account` + `_account_kind` (internal) and `account_email` OR `account_id` (wire-visible)
///   plus `fetched_at`.
/// - Failed fetches attach `stale` (retaining exact wire tag) ONLY when both the saved identity
///   and current identity match in BOTH kind (`email` vs `id`) and value (case-insensitively).
/// - Legacy untagged cache files are discarded ONLY inside an ownership-verified safe directory.
pub fn with_last_good_in(
    dir: Option<&Path>,
    name: &str,
    mut v: Value,
    ok: bool,
    account: Option<&AccountIdentity>,
) -> Value {
    if ok {
        v["fetched_at"] = json!(now());
        if let Some(acct) = account {
            tag_wire_account(&mut v, acct);
            if let Some(d) = dir {
                let mut to_save = v.clone();
                to_save["_account"] = json!(acct.raw());
                to_save["_account_kind"] = json!(acct.kind_str());
                write_private(d, name, to_save.to_string().as_bytes());
            }
        }
    } else if let Some(d) = dir {
        if let Some(mut prev) =
            read_cache_json(d, name).filter(|p| p.is_object() && p.get("error").is_none())
        {
            let saved_acct = prev.as_object_mut().and_then(|o| o.remove("_account"));
            let saved_kind = prev.as_object_mut().and_then(|o| o.remove("_account_kind"));
            // R10-06: Require explicit `_account_kind` (`"id"` or `"email"`). Reject and discard
            // any legacy pre-typed cache lacking `_account_kind` so a previously misclassified
            // opaque ID like `acct@example.invalid` can NEVER collide with an Email identity.
            let saved_identity = saved_acct
                .as_ref()
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|raw| match saved_kind.as_ref().and_then(Value::as_str) {
                    Some("id") => AccountIdentity::id(raw),
                    Some("email") => AccountIdentity::email(raw),
                    _ => None,
                });
            match (saved_identity, account) {
                (Some(saved), Some(cur)) if saved.matches(cur) => {
                    tag_wire_account(&mut prev, &saved);
                    v["stale"] = prev;
                }
                (None, _) => {
                    let _ = remove_cache_file(d, name);
                }
                _ => {}
            }
        }
    }
    v
}

pub fn with_last_good(name: &str, v: Value, ok: bool, account: Option<&AccountIdentity>) -> Value {
    let dir = cache_dir(&home());
    with_last_good_in(dir.as_deref(), name, v, ok, account)
}

#[cfg(test)]
pub fn unique_test_dir(prefix: &str) -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn private_dir_rejects_symlinks_and_tightens_permissions() {
        let root = unique_test_dir("au-cache-priv");
        let real = root.join("real");
        fs::DirBuilder::new().mode(0o755).create(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(!private_dir(&link), "symlinked cache dir must be rejected");
        assert!(private_dir(&real), "owned dir should tighten to 0700");
        assert_eq!(
            fs::symlink_metadata(&real).unwrap().permissions().mode() & 0o777,
            0o700
        );

        if current_uid() != 0 {
            assert!(
                !private_dir(Path::new("/tmp")),
                "non-owned directory must be rejected"
            );
            assert!(
                !is_safe_existing_dir(Path::new("/tmp")),
                "non-owned dir rejected for read/delete"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_reads_and_legacy_delete_reject_symlinked_parent_and_unsafe_mode() {
        let root = unique_test_dir("au-cache-parent");
        let real_parent = root.join("real_parent");
        let real_cache = real_parent.join("agent-usage");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&real_cache)
            .unwrap();
        fs::write(
            real_cache.join("legacy.json"),
            br#"{"windows":[{"label":"Weekly","pct":50.0}]}"#,
        )
        .unwrap();

        // 1) Symlinked parent directory -> read and legacy delete BOTH refused!
        let sym_parent = root.join("sym_parent");
        std::os::unix::fs::symlink(&real_parent, &sym_parent).unwrap();
        let via_sym = sym_parent.join("agent-usage");
        assert!(
            !is_safe_existing_dir(&via_sym),
            "symlinked parent must be rejected"
        );
        assert!(read_cache_json(&via_sym, "legacy.json").is_none());
        let out = with_last_good_in(
            Some(&via_sym),
            "legacy.json",
            json!({"error":"offline"}),
            false,
            AccountIdentity::email("a@example.com").as_ref(),
        );
        assert!(out.get("stale").is_none());
        assert!(
            real_cache.join("legacy.json").exists(),
            "must not delete file through symlinked parent"
        );

        // 2) Group/world-writable cache dir (0775) -> read and legacy delete refused!
        fs::set_permissions(&real_cache, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(
            !is_safe_existing_dir(&real_cache),
            "group-writable cache dir must be rejected"
        );
        assert!(read_cache_json(&real_cache, "legacy.json").is_none());
        assert!(
            !remove_cache_file(&real_cache, "legacy.json"),
            "must not delete inside group-writable dir"
        );
        assert!(real_cache.join("legacy.json").exists());

        // Restore 0700 -> now safe to clean up legacy file.
        fs::set_permissions(&real_cache, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(is_safe_existing_dir(&real_cache));
        assert!(remove_cache_file(&real_cache, "legacy.json"));
        assert!(!real_cache.join("legacy.json").exists());

        // 3) Same-owner group/world-writable cache files (0666, 0620, 0602) inside a valid 0700 dir
        //    MUST be rejected on the opened file descriptor (R3-06)!
        for bad_mode in [0o666u32, 0o620, 0o602] {
            let fname = format!("writable-{bad_mode:o}.json");
            let p = real_cache.join(&fname);
            fs::write(&p, br#"{"ok":true}"#).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(bad_mode)).unwrap();
            assert!(
                read_cache_bytes(&real_cache, &fname, MAX_CACHE_FILE_BYTES).is_none(),
                "cache file with mode {bad_mode:o} must be rejected"
            );
            assert!(
                read_cache_json(&real_cache, &fname).is_none(),
                "cache json with mode {bad_mode:o} must be rejected"
            );
            // Tightening to 0600 makes the same file readable again.
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                read_cache_json(&real_cache, &fname),
                Some(json!({"ok": true}))
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_cache_dir_handles_custom_xdg_and_explicit_disable() {
        let h = Path::new("/home/alice");
        assert_eq!(
            resolve_cache_dir_from(h, true, None, None),
            None,
            "AGENT_USAGE_NO_CACHE disables"
        );
        assert_eq!(
            resolve_cache_dir_from(h, false, Some(OsStr::new("")), Some(OsStr::new("/xdg"))),
            None,
            "empty AGENT_USAGE_CACHE_DIR disables caching"
        );
        assert_eq!(
            resolve_cache_dir_from(h, false, Some(OsStr::new("   ")), Some(OsStr::new("/xdg"))),
            None,
            "whitespace-only AGENT_USAGE_CACHE_DIR must disable caching"
        );
        assert_eq!(
            resolve_cache_dir_from(h, false, Some(OsStr::new(".")), Some(OsStr::new("/xdg"))),
            None,
            "relative '.' AGENT_USAGE_CACHE_DIR must be rejected (R7-10)"
        );
        assert_eq!(
            resolve_cache_dir_from(
                h,
                false,
                Some(OsStr::new("relative/dir")),
                Some(OsStr::new("/xdg"))
            ),
            None,
            "relative AGENT_USAGE_CACHE_DIR must be rejected (R7-10)"
        );
        assert_eq!(
            resolve_cache_dir_from(
                h,
                false,
                Some(OsStr::new(" /custom/dir ")),
                Some(OsStr::new("/xdg"))
            ),
            Some(PathBuf::from("/custom/dir"))
        );
        assert_eq!(
            resolve_cache_dir_from(
                h,
                false,
                Some(OsStr::new("/custom/dir")),
                Some(OsStr::new("/xdg"))
            ),
            Some(PathBuf::from("/custom/dir"))
        );
        assert_eq!(
            resolve_cache_dir_from(h, false, None, Some(OsStr::new("/xdg/cache"))),
            Some(PathBuf::from("/xdg/cache/agent-usage"))
        );
        assert_eq!(
            resolve_cache_dir_from(h, false, None, Some(OsStr::new("relative/xdg"))),
            Some(PathBuf::from("/home/alice/.cache/agent-usage")),
            "relative XDG_CACHE_HOME must be ignored per XDG spec"
        );
    }

    #[test]
    fn read_json_rejects_symlink_fifo_and_oversized_file() {
        let root = unique_test_dir("au-cache-read");
        let target = root.join("real.json");
        fs::write(&target, br#"{"ok":true}"#).unwrap();
        assert_eq!(read_json(&target), Some(json!({"ok": true})));

        let link = root.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(read_json(&link), None, "symlinked json must be rejected");

        let fifo = root.join("pipe.json");
        let c_fifo = CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path string.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        assert_eq!(read_json(&fifo), None, "FIFO must be rejected immediately");

        let big = root.join("big.json");
        let mut payload = Vec::with_capacity(MAX_CACHE_FILE_BYTES as usize + 64);
        payload.extend_from_slice(b"{\"x\":\"");
        payload.resize(MAX_CACHE_FILE_BYTES as usize + 16, b'a');
        payload.extend_from_slice(b"\"}");
        fs::write(&big, &payload).unwrap();
        assert_eq!(read_json(&big), None, ">4 MiB json must be rejected");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn with_last_good_enforces_exact_account_tags_and_discards_untagged_legacy() {
        let root = unique_test_dir("au-last-good");
        let name = "usage-last.json";
        let email_a = AccountIdentity::email("a@example.com").unwrap();
        let email_a_upper = AccountIdentity::email("A@Example.com").unwrap();
        let email_b = AccountIdentity::email("b@example.com").unwrap();

        let saved = with_last_good_in(
            Some(&root),
            name,
            json!({ "windows": [{ "label": "Weekly", "pct": 42.0 }] }),
            true,
            Some(&email_a),
        );
        assert!(saved["fetched_at"].is_i64());
        assert_eq!(saved["account_email"], "a@example.com");
        assert!(saved.get("account_id").is_none());

        let err_a = with_last_good_in(
            Some(&root),
            name,
            json!({ "error": "offline" }),
            false,
            Some(&email_a_upper),
        );
        assert_eq!(err_a["stale"]["windows"][0]["pct"], 42.0);
        assert_eq!(err_a["stale"]["account_email"], "a@example.com");
        assert!(err_a["stale"]["fetched_at"].is_i64());
        assert!(err_a["stale"].get("_account").is_none());
        assert!(err_a["stale"].get("_account_kind").is_none());

        let err_b = with_last_good_in(
            Some(&root),
            name,
            json!({ "error": "offline" }),
            false,
            Some(&email_b),
        );
        assert!(err_b.get("stale").is_none());

        // R9-05: An opaque account_id containing `@` MUST stay `account_id` (NEVER `account_email`)
        // and MUST NOT collide with an `AccountIdentity::Email` having the exact same string!
        let id_at = AccountIdentity::id("acct@example.invalid").unwrap();
        let email_at = AccountIdentity::email("acct@example.invalid").unwrap();
        let saved_id = with_last_good_in(
            Some(&root),
            "id-at.json",
            json!({ "windows": [{ "label": "5-hour", "pct": 19.0 }] }),
            true,
            Some(&id_at),
        );
        assert_eq!(saved_id["account_id"], "acct@example.invalid");
        assert!(saved_id.get("account_email").is_none());

        let err_same_id = with_last_good_in(
            Some(&root),
            "id-at.json",
            json!({ "error": "offline" }),
            false,
            Some(&id_at),
        );
        assert_eq!(err_same_id["stale"]["account_id"], "acct@example.invalid");
        assert!(err_same_id["stale"].get("account_email").is_none());

        let err_email_kind_mismatch = with_last_good_in(
            Some(&root),
            "id-at.json",
            json!({ "error": "offline" }),
            false,
            Some(&email_at),
        );
        assert!(
            err_email_kind_mismatch.get("stale").is_none(),
            "Email identity MUST NOT inherit Id identity cache with same string"
        );

        let err_none = with_last_good_in(
            Some(&root),
            name,
            json!({ "error": "offline" }),
            false,
            None,
        );
        assert!(err_none.get("stale").is_none());

        write_private(
            &root,
            name,
            br#"{"windows":[{"label":"Weekly","pct":99.0}],"fetched_at":12345}"#,
        );
        let err_legacy = with_last_good_in(
            Some(&root),
            name,
            json!({ "error": "offline" }),
            false,
            Some(&email_a),
        );
        assert!(
            err_legacy.get("stale").is_none(),
            "untagged legacy cache must not match"
        );
        assert!(
            !root.join(name).exists(),
            "untagged legacy cache should be discarded"
        );

        // R10-06: Ambiguous legacy pre-typed cache lacking `_account_kind` (even with `_account`
        // and `account_email` set by the old `@`-heuristic!) MUST be rejected & discarded so an
        // opaque ID like `acct@example.invalid` can never collide with an Email identity on upgrade.
        let legacy_codex = "codex-usage-last.json";
        write_private(
            &root,
            legacy_codex,
            br#"{"_account":"acct@example.invalid","account_email":"acct@example.invalid","windows":[{"label":"Weekly","pct":88.0}],"fetched_at":12345}"#,
        );
        let err_legacy_kind = with_last_good_in(
            Some(&root),
            legacy_codex,
            json!({ "error": "offline" }),
            false,
            Some(&email_at),
        );
        assert!(
            err_legacy_kind.get("stale").is_none(),
            "legacy cache missing _account_kind MUST be rejected: {err_legacy_kind}"
        );
        assert!(
            !root.join(legacy_codex).exists(),
            "legacy cache missing _account_kind should be discarded"
        );

        // R12-09: Full 256-char identity comparisons keep two 200-char IDs sharing a 160-char prefix
        // distinct, and reject oversized (> 256-char) IDs without silent truncation!
        let prefix160 = "a".repeat(160);
        let id200_a = AccountIdentity::id(&format!("{prefix160}{}", "1".repeat(40))).unwrap();
        let id200_b = AccountIdentity::id(&format!("{prefix160}{}", "2".repeat(40))).unwrap();
        assert!(!id200_a.matches(&id200_b));
        assert!(AccountIdentity::id(&"x".repeat(257)).is_none());
        assert!(AccountIdentity::email(&format!("{}@example.com", "x".repeat(250))).is_none());
        // R13-06: Unicode code-point count (`chars().count() <= 256`, matching JS `[...s].length`)
        // and fail-closed invalid `account_id` (must NOT fall back to `email`).
        let unicode_256 = "é".repeat(256); // 512 UTF-8 bytes, 256 Unicode scalar values -> VALID
        let unicode_257 = "é".repeat(257); // 257 Unicode scalar values -> REJECTED
        assert!(AccountIdentity::id(&unicode_256).is_some());
        assert!(AccountIdentity::id(&unicode_257).is_none());
        assert!(AccountIdentity::from_account_value(&json!({
            "logged_in": true,
            "account_id": unicode_257,
            "email": "fallback@example.com",
        }))
        .is_none());
        // R14-06: Present invalid non-string / empty / whitespace / BiDi `account_id` MUST fail
        // closed in BOTH `from_account_value` AND `from_tagged_payload` (never fall back to email)!
        for bad_id in [
            json!(123),
            json!({}),
            json!(""),
            json!("   "),
            json!("a\u{202E}b"),
        ] {
            assert!(
                AccountIdentity::from_account_value(&json!({
                    "logged_in": true,
                    "account_id": bad_id,
                    "email": "fallback@example.com",
                }))
                .is_none(),
                "R14-06 from_account_value accepted bad account_id {bad_id}"
            );
            assert!(
                AccountIdentity::from_tagged_payload(&json!({
                    "account_id": bad_id,
                    "account_email": "fallback@example.com",
                }))
                .is_none(),
                "R14-06 from_tagged_payload accepted bad account_id {bad_id}"
            );
        }
        assert_eq!(
            AccountIdentity::from_tagged_payload(&json!({
                "account_id": Value::Null,
                "account_email": "alice@example.com",
            })),
            AccountIdentity::email("alice@example.com")
        );
        let _ = with_last_good_in(
            Some(&root),
            "long-id.json",
            json!({ "windows": [{ "label": "5-hour", "pct": 33.0 }] }),
            true,
            Some(&id200_a),
        );
        let err_long_b = with_last_good_in(
            Some(&root),
            "long-id.json",
            json!({ "error": "offline" }),
            false,
            Some(&id200_b),
        );
        assert!(
            err_long_b.get("stale").is_none(),
            "R12-09 200-char ID B must not inherit 200-char ID A cache: {err_long_b}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
