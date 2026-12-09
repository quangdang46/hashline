//! Opt-in exclusive file lock for `patch` (issue #131).
//!
//! The drift check in [`crate::commands::patch::reject_if_source_drifted`]
//! narrows the concurrent-write window to a single re-read, but a writer
//! landing between the last check and the rename still wins — closing
//! that residual race needs a lock held across the whole load → apply →
//! write → verify sequence. That is what this module provides, opt-in
//! via `--lock` / `HASHLINE_LOCK=1` / the MCP `patch` tool's `lock`
//! parameter. Default behavior is unchanged: without the flag no lock
//! is taken and the drift-check behavior is exactly as before.
//!
//! Platform split (no new dependencies — a `Cargo.lock` update through
//! the API is not feasible, so only `libc` (already a dependency) and
//! `std` are used):
//!
//! * Unix: [`libc::flock`] (`LOCK_EX | LOCK_NB` with bounded retry).
//!   Kernel-managed: the lock is tied to the open file description we
//!   hold, so it is released when our fd closes or the process dies —
//!   there is no stale state to heal. Other fds the patch opens for
//!   the same file (the mmap in `FileContent::load`, temp files) are
//!   separate descriptions and cannot release it. Hard links share the
//!   lock because it is per-inode.
//! * Other platforms (Windows): a lockfile in the system temp dir,
//!   `<temp>/hashline-locks/hashline-lock-<hash-of-canonical-path>.lock`,
//!   created atomically with `create_new`. The file carries the holder's
//!   pid plus a unique token, so `Drop` only removes the file when its
//!   content is still ours — a stealer that took over after the file
//!   aged out never loses its lock to our drop. A lockfile older than
//!   [`LOCKFILE_STALE_AFTER`] is treated as abandoned (its holder died
//!   without removing it) and may be stolen; a patch normally holds the
//!   lock for milliseconds, so 60s is far past any legitimate hold and
//!   a lock can never block later patches permanently. Known limits of
//!   the lockfile scheme: it coordinates processes of the same user
//!   (one temp dir per user), and two hard links to the same file map
//!   to different lockfiles. The flock path has neither limit.
//!
//! A lock that cannot be acquired within [`LOCK_TIMEOUT`] fails with
//! [`crate::error::HashlineError::FileLocked`] — an agent is never left
//! hanging on a stuck lock.

use std::path::Path;
use std::time::Duration;

use crate::error::HashlineError;

/// How long a patch waits for a contended lock before failing with
/// [`HashlineError::FileLocked`]. Long enough for another patch to
/// finish (patches take milliseconds to seconds); short enough that an
/// agent never hangs forever on a stuck lock.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// A lockfile older than this is treated as abandoned (its holder died
/// without removing it) and may be stolen. Only used on platforms
/// without `flock`; a patch normally holds the lock for milliseconds,
/// so 60s is far past any legitimate hold.
pub const LOCKFILE_STALE_AFTER: Duration = Duration::from_secs(60);

/// How long to sleep between lock attempts while waiting.
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// A held exclusive lock on one file. Released on drop (RAII): the
/// guard owns the lock for exactly the load → apply → write → verify
/// window of a patch, and any early return (including `?` on error)
/// unlocks.
///
/// `Debug` is derived so tests can use `Result::unwrap_err` on lock
/// results. (The derive does not count as a read for dead-code
/// analysis, so the field itself carries the allow below.)
#[derive(Debug)]
pub struct FileLock {
    // Held purely for ownership: dropping this field releases the
    // lock (fd close on Unix, lockfile removal elsewhere). Nothing
    // ever reads it, which is the whole point of the RAII guard.
    #[allow(dead_code)]
    inner: imp::Inner,
}

impl FileLock {
    /// Acquire an exclusive lock on `path`, waiting up to
    /// [`LOCK_TIMEOUT`].
    pub(crate) fn acquire(path: &Path) -> Result<Self, HashlineError> {
        Self::acquire_with(path, LOCK_TIMEOUT, LOCKFILE_STALE_AFTER)
    }

    /// Acquire with explicit timeout / staleness. Tests use short
    /// values so contention tests do not wait out the production
    /// timeouts; `stale_after` is only meaningful on platforms without
    /// `flock`.
    pub(crate) fn acquire_with(
        path: &Path,
        timeout: Duration,
        stale_after: Duration,
    ) -> Result<Self, HashlineError> {
        Ok(Self {
            inner: imp::acquire(path, timeout, stale_after)?,
        })
    }
}

/// Acquire the patch lock when requested (`--lock` flag or
/// `HASHLINE_LOCK=1`), else `None`. The caller keeps the returned
/// guard alive for the whole patch operation.
pub(crate) fn acquire_if_requested(
    path: &Path,
    flag: bool,
) -> Result<Option<FileLock>, HashlineError> {
    if flag || lock_from_env() {
        Ok(Some(FileLock::acquire(path)?))
    } else {
        Ok(None)
    }
}

/// `HASHLINE_LOCK=1` enables the lock server-wide, mirroring
/// `HASHLINE_STRICT=1` for strict mode.
pub(crate) fn lock_from_env() -> bool {
    match std::env::var("HASHLINE_LOCK") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use crate::error::HashlineError;

    #[derive(Debug)]
    pub struct Inner {
        file: File,
    }

    pub fn acquire(
        path: &Path,
        timeout: Duration,
        _stale_after: Duration,
    ) -> Result<Inner, HashlineError> {
        // Any open fd can take an exclusive flock (even O_RDONLY); the
        // lock lives on this open file description and is released when
        // it closes. Other fds the patch opens for the same file (the
        // mmap in `FileContent::load`, temp files) are separate
        // descriptions and cannot release it.
        let file = File::open(path)?;
        let deadline = Instant::now() + timeout;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Inner { file });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(HashlineError::Io(err));
            }
            if Instant::now() >= deadline {
                return Err(HashlineError::FileLocked {
                    path: path.display().to_string(),
                    timeout,
                });
            }
            std::thread::sleep(super::LOCK_RETRY_INTERVAL);
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            // Explicit unlock; closing the fd would release it anyway.
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use std::collections::hash_map::DefaultHasher;
    use std::fs::{self, OpenOptions};
    use std::hash::{Hash, Hasher};
    use std::io::{ErrorKind, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    use crate::error::HashlineError;

    #[derive(Debug)]
    pub struct Inner {
        lock_path: PathBuf,
        token: String,
    }

    static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn lock_path_for(canonical: &Path) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        canonical.hash(&mut hasher);
        std::env::temp_dir()
            .join("hashline-locks")
            .join(format!("hashline-lock-{:016x}.lock", hasher.finish()))
    }

    fn is_stale(lock_path: &Path, stale_after: Duration) -> bool {
        let Ok(meta) = fs::metadata(lock_path) else {
            // Vanished between the failed create and here: just retry.
            return false;
        };
        let Ok(mtime) = meta.modified() else {
            return false;
        };
        match SystemTime::now().duration_since(mtime) {
            Ok(age) => age > stale_after,
            // mtime in the future (clock skew): treat as fresh.
            Err(_) => false,
        }
    }

    fn file_locked(path: &Path, timeout: Duration) -> HashlineError {
        HashlineError::FileLocked {
            path: path.display().to_string(),
            timeout,
        }
    }

    pub fn acquire(
        path: &Path,
        timeout: Duration,
        stale_after: Duration,
    ) -> Result<Inner, HashlineError> {
        // Canonicalize so the same file reached by different spellings
        // (symlinks, case variants on Windows) maps to one lockfile. A
        // missing file fails here with the same `Io` error
        // `FileContent::load` would produce.
        let canonical = fs::canonicalize(path)?;
        let lock_path = lock_path_for(&canonical);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Unique per acquisition so drop() can tell our lockfile apart
        // from one a stealer recreated after taking ours.
        let token = format!(
            "pid={} t={} n={}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let deadline = Instant::now() + timeout;
        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    file.write_all(token.as_bytes())?;
                    // Best effort: a crash between create and write leaves
                    // an empty file, which is_stale() heals by age.
                    let _ = file.sync_all();
                    return Ok(Inner { lock_path, token });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if is_stale(&lock_path, stale_after) {
                        // Abandoned by a dead holder: remove and retry the
                        // atomic create. If another stealer wins the race,
                        // create_new fails again and we loop.
                        let _ = fs::remove_file(&lock_path);
                        if Instant::now() >= deadline {
                            return Err(file_locked(path, timeout));
                        }
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(file_locked(path, timeout));
                    }
                    std::thread::sleep(super::LOCK_RETRY_INTERVAL);
                }
                Err(e) => return Err(HashlineError::Io(e)),
            }
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            // Remove only if the content is still ours: a stealer may
            // have taken the file (after it aged past stale_after) and
            // recreated it with its own token; deleting that would break
            // the stealer's lock.
            if let Ok(content) = fs::read_to_string(&self.lock_path) {
                if content == self.token {
                    let _ = fs::remove_file(&self.lock_path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_file(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        (dir, path)
    }

    #[test]
    fn second_acquire_times_out_with_file_locked() {
        let (_dir, path) = temp_file("one\ntwo\n");
        let _first = FileLock::acquire(&path).unwrap();
        let err = FileLock::acquire_with(&path, Duration::from_millis(100), LOCKFILE_STALE_AFTER)
            .unwrap_err();
        assert_eq!(err.kind(), "FILE_LOCKED");
        assert!(matches!(err, HashlineError::FileLocked { .. }));
    }

    #[test]
    fn lock_released_on_drop_allows_next_acquire() {
        let (_dir, path) = temp_file("one\ntwo\n");
        {
            let _first = FileLock::acquire(&path).unwrap();
        }
        // Dropped: the next acquire must succeed immediately.
        let _second = FileLock::acquire(&path).unwrap();
    }

    #[test]
    fn acquire_if_requested_flag_off_returns_none() {
        let (_dir, path) = temp_file("one\ntwo\n");
        assert!(acquire_if_requested(&path, false).unwrap().is_none());
    }

    #[test]
    fn acquire_missing_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.txt");
        assert!(FileLock::acquire(&path).is_err());
    }

    /// Non-unix only: the lockfile scheme must heal itself — a lockfile
    /// older than `stale_after` is stolen instead of blocking forever.
    /// On unix flock is kernel-managed, so there is no stale file to heal.
    #[cfg(not(unix))]
    #[test]
    fn stale_lockfile_is_stolen() {
        let (_dir, path) = temp_file("one\ntwo\n");
        let stale = Duration::from_millis(50);
        let _first = FileLock::acquire_with(&path, Duration::from_secs(5), stale).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // The first guard is still alive, but its lockfile aged past
        // `stale`: the second acquire steals it instead of timing out.
        let _second = FileLock::acquire_with(&path, Duration::from_secs(5), stale).unwrap();
        // And after both guards drop, the lock is free again — nothing
        // was left behind to block later patches.
        drop(_second);
        drop(_first);
        let _third = FileLock::acquire(&path).unwrap();
    }
}
