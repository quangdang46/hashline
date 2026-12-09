//! Process-global file-content cache for the daemon/MCP path (issue #132).
//!
//! Every MCP tool call used to [`FileContent::load`] its file fresh —
//! mmap + UTF-8 validation + normalization + xxh3 hashing on every
//! `read`, `search`, `verify`, and `patch`, even when the agent re-reads
//! the same file it just patched. A long-lived daemon (or `hashline mcp`
//! server) serves many requests for the same few files, so this module
//! keeps the loaded content in a process-global cache keyed by canonical
//! path. The daemon spawns one thread per connection with a fresh
//! [`crate::mcp::Session`] each time, so a per-session cache would be
//! useless — the cache has to be global.
//!
//! The cache is deliberately MCP/daemon-only: the one-shot CLI commands
//! load through [`FileContent::load`] directly and never touch it, so CLI
//! behavior is unchanged.
//!
//! Correctness (fail-loud) comes first, speed second:
//!
//! * Every hit is validated by `stat`ing the file and comparing length,
//!   mtime (seconds + nanoseconds), and — on Unix — device + inode
//!   against the fingerprint captured at load time. Any mismatch is a
//!   miss and reloads from disk. A file replaced between the stat and
//!   the load is still safe: the cached fingerprint predates the change,
//!   so the next request re-stats and misses.
//! * After any write through the daemon (`patch`, `write`, `remove`,
//!   `rename`) the entry is invalidated, so the next request reloads.
//! * The patch path's own drift check (`reject_if_source_drifted`,
//!   byte-exact on-disk comparison) still runs on every write, so even
//!   a cache entry that somehow went stale can only fail a patch, never
//!   silently apply it against the wrong content.
//!
//! Residual risk: a rewrite that lands with the *same* length and the
//! *same* mtime tick (same second + nanosecond, same inode) would look
//! fresh. On modern filesystems mtime has nanosecond resolution, so
//! this needs a same-size rewrite inside one nanosecond tick —
//! effectively only a deliberate `touch -m -d @<same>` plus a same-size
//! rewrite. External writers that change a file are expected to change
//! its mtime; the drift check remains the backstop for writes.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

use crate::document::FileContent;
use crate::error::HashlineError;

/// Maximum cached files. The daemon serves a working set of a few files;
/// 64 bounds memory while still covering a large session. A miss just
/// reloads, so eviction is never a correctness issue.
const MAX_ENTRIES: usize = 64;

/// Validation metadata captured at load time. Equality with a fresh stat
/// is the only thing that makes a hit trustworthy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl Fingerprint {
    /// `None` when the metadata cannot supply a trustworthy fingerprint
    /// (e.g. the filesystem reports no mtime) — the caller treats that
    /// as a permanent miss.
    fn of(md: &std::fs::Metadata) -> Option<Self> {
        let mtime = md.modified().ok()?;
        let since_epoch = mtime
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .ok()?;
        Some(Self {
            len: md.len(),
            mtime_secs: since_epoch.as_secs(),
            mtime_nanos: since_epoch.subsec_nanos(),
            #[cfg(unix)]
            dev: {
                use std::os::unix::fs::MetadataExt;
                md.dev()
            },
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                md.ino()
            },
        })
    }
}

struct Entry {
    content: Arc<FileContent>,
    fingerprint: Fingerprint,
}

#[derive(Default)]
struct State {
    map: HashMap<PathBuf, Entry>,
    /// Insertion order (oldest first) for FIFO eviction.
    order: VecDeque<PathBuf>,
}

impl State {
    fn insert(&mut self, key: PathBuf, content: Arc<FileContent>, fingerprint: Fingerprint) {
        if !self.map.contains_key(&key) {
            while self.map.len() >= MAX_ENTRIES {
                match self.order.pop_front() {
                    Some(old) => {
                        self.map.remove(&old);
                    }
                    None => break,
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(
            key,
            Entry {
                content,
                fingerprint,
            },
        );
    }

    fn invalidate(&mut self, key: &Path) {
        if self.map.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }
}

static CACHE: LazyLock<RwLock<State>> = LazyLock::new(|| RwLock::new(State::default()));

fn lock_read() -> std::sync::RwLockReadGuard<'static, State> {
    CACHE.read().unwrap_or_else(|e| e.into_inner())
}

fn lock_write() -> std::sync::RwLockWriteGuard<'static, State> {
    CACHE.write().unwrap_or_else(|e| e.into_inner())
}

/// Canonical path for the cache key: two spellings of one file (relative
/// vs absolute, symlinked vs direct) share one entry. Falls back to the
/// given path when canonicalization fails (e.g. the file does not exist
/// yet) — the load below then reports the real error.
fn cache_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Load `path`, serving a validated cache hit when the file is unchanged
/// since it was cached. Only the daemon/MCP path calls this; one-shot CLI
/// commands use [`FileContent::load`] directly.
///
/// The stat that validates a hit happens *before* the load, so a file
/// that changes between stat and load is cached under the pre-change
/// fingerprint and the next request misses and reloads.
pub(crate) fn load(path: &Path) -> Result<Arc<FileContent>, HashlineError> {
    let key = cache_key(path);
    let current = std::fs::metadata(path)
        .ok()
        .and_then(|md| Fingerprint::of(&md));
    if let Some(fp) = current {
        if let Some(entry) = lock_read().map.get(&key) {
            if entry.fingerprint == fp {
                return Ok(Arc::clone(&entry.content));
            }
        }
    }
    // Miss, stale entry, or unstattable file: load fresh outside the lock
    // (mmap + validation is the slow part; never hold the lock across it).
    let fresh = Arc::new(FileContent::load(path)?);
    if let Some(fp) = current {
        lock_write().insert(key, Arc::clone(&fresh), fp);
    }
    // Unstattable but loadable: return the fresh content without caching —
    // the next request re-stats and reloads anyway.
    Ok(fresh)
}

/// Drop the cached entry for `path`, if any. Called after any write
/// through the daemon so the next request reloads from disk. Harmless
/// when nothing is cached.
pub(crate) fn invalidate(path: &Path) {
    lock_write().invalidate(&cache_key(path));
}

/// Paths currently cached by this process, in insertion order (oldest
/// first). Backs `resources/list`: the server only advertises files it
/// has actually seen, never a directory scan.
pub(crate) fn cached_paths() -> Vec<PathBuf> {
    lock_read().order.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_file(path: &Path, content: &str) {
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f.sync_all().unwrap();
    }

    #[cfg(unix)]
    fn set_mtime_to(path: &Path, secs: i64) {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timeval {
                tv_sec: secs,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: secs,
                tv_usec: 0,
            },
        ];
        assert_eq!(unsafe { libc::utimes(c_path.as_ptr(), times.as_ptr()) }, 0);
    }

    #[test]
    fn cache_miss_then_hit_returns_same_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_file(&path, "alpha\nbeta\n");
        let first = load(&path).unwrap();
        assert_eq!(first.normalized.as_ref(), "alpha\nbeta\n");
        let second = load(&path).unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "second load must be a cache hit"
        );
    }

    #[test]
    fn cache_reloads_when_content_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.txt");
        write_file(&path, "one\n");
        let first = load(&path).unwrap();
        // Different length: the fingerprint must change on every filesystem.
        write_file(&path, "one\ntwo\nthree\n");
        let second = load(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.normalized.as_ref(), "one\ntwo\nthree\n");
    }

    #[test]
    #[cfg(unix)]
    fn cache_reloads_when_mtime_changes_same_length() {
        // Same length, different content, mtime pinned to a fixed time so
        // the test does not depend on filesystem timestamp granularity.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.txt");
        write_file(&path, "aaaa\n");
        set_mtime_to(&path, 1_700_000_000);
        let first = load(&path).unwrap();
        write_file(&path, "bbbb\n");
        set_mtime_to(&path, 1_700_000_010);
        let second = load(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.normalized.as_ref(), "bbbb\n");
    }

    #[test]
    fn cache_invalidate_forces_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.txt");
        write_file(&path, "v1\n");
        let first = load(&path).unwrap();
        invalidate(&path);
        let second = load(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.normalized.as_ref(), "v1\n");
    }

    #[test]
    fn cache_evicts_oldest_entries_when_full() {
        // Pure `State` test: the global cache is shared with every other
        // test in the process, so eviction through it would be racy.
        let mut state = State::default();
        let dir = tempfile::tempdir().unwrap();
        let mut first_key = None;
        for i in 0..=MAX_ENTRIES {
            let path = dir.path().join(format!("f{i}.txt"));
            write_file(&path, "x\n");
            let fc = Arc::new(FileContent::load(&path).unwrap());
            let fp = Fingerprint::of(&std::fs::metadata(&path).unwrap()).unwrap();
            if i == 0 {
                first_key = Some(cache_key(&path));
            }
            state.insert(cache_key(&path), fc, fp);
        }
        assert!(state.map.len() <= MAX_ENTRIES);
        assert!(!state.map.contains_key(&first_key.unwrap()));
    }

    #[test]
    fn cached_paths_lists_loaded_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("listed.txt");
        write_file(&path, "listed\n");
        let key = cache_key(&path);
        assert!(!cached_paths().contains(&key));
        let _ = load(&path).unwrap();
        assert!(cached_paths().contains(&key));
        invalidate(&path);
        assert!(!cached_paths().contains(&key));
    }

    #[test]
    fn cache_serves_concurrent_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.txt");
        write_file(&path, "shared\ncontent\n");
        // Pre-warm: every thread below must hit the same entry, so no
        // thread can race the first load and insert a second `Arc`.
        let warmed = load(&path).unwrap();
        let path = Arc::new(path);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let p = Arc::clone(&path);
            handles.push(std::thread::spawn(move || {
                for _ in 0..25 {
                    let fc = load(&p).unwrap();
                    assert_eq!(fc.normalized.as_ref(), "shared\ncontent\n");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // The entry survived the concurrent reads unchanged.
        assert!(Arc::ptr_eq(&warmed, &load(&path).unwrap()));
    }
}
