//! `hashline snapshot <file>`, `hashline snapshots [file]`, and
//! `hashline snapshot-restore <file> <hash>` — durable snapshots (issue #131).
//!
//! The in-memory snapshot store dies with the process. These commands use
//! the file-backed [`FileSnapshotStore`] under `~/.hashline/snapshots`
//! (overridable with `HASHLINE_SNAPSHOT_DIR`), so a snapshot taken in one
//! invocation survives to the next.
//!
//! Restore is a write, so it goes through the same fail-loud checks as a
//! patch: the snapshot must exist for the file (`HASH_NOT_FOUND`
//! otherwise), and the file must not have changed in an unaccounted way
//! since the snapshot was taken (`STALE_FILE`). A restore only proceeds
//! when the current content is either the snapshot itself or another
//! retained version in the store — or when the caller asserts the current
//! file tag explicitly with `--from <hash>`. Restoring never overwrites
//! changes made outside the snapshot history.

use std::io::Write;

use crate::cli::{SnapshotCmd, SnapshotRestoreCmd, SnapshotsCmd};
use crate::commands::common::{atomic_write, verify_written_bytes};
use crate::commands::file_lock::acquire_if_requested;
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::normalize::restore_line_endings;
use crate::snapshot_store::{FileSnapshotStore, SnapshotStore};

/// Record the current content of `file` as a durable snapshot and print
/// its tag. The tag is the snapshot id used by `snapshot-restore`.
pub fn run_snapshot<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SnapshotCmd,
) -> Result<(), HashlineError> {
    let fc = FileContent::load(&cmd.file)?;
    let path_str = cmd.file.to_string_lossy().into_owned();
    let mut store = FileSnapshotStore::default_dir();
    let hash = store.record(&path_str, &fc.normalized, None);
    // `record` returns the tag even when persistence failed (trait
    // contract, same as the in-memory store) — verify the snapshot
    // actually landed before reporting success.
    let snapshot = store.by_hash(&path_str, &hash).ok_or_else(|| {
        HashlineError::Io(std::io::Error::other(format!(
            "failed to persist snapshot {hash} for '{path_str}'"
        )))
    })?;

    if cmd.json {
        let payload = serde_json::json!({
            "file": fc.path.display().to_string(),
            "hash": fc.hash,
            "recorded_at": snapshot.recorded_at,
            "snapshot": hash,
        });
        writeln!(ctx.stdout(), "{payload}")?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK {}#{} snapshot={}",
            fc.path.display(),
            fc.hash,
            hash
        )?;
    }
    Ok(())
}

/// List retained snapshots — for one file, or for all files when no file
/// is given. Newest first.
pub fn run_snapshots<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SnapshotsCmd,
) -> Result<(), HashlineError> {
    let store = FileSnapshotStore::default_dir();
    let snapshots = match &cmd.file {
        Some(file) => store.versions(&file.to_string_lossy()),
        None => store.list_all(),
    };

    if cmd.json {
        let rows: Vec<serde_json::Value> = snapshots
            .iter()
            .map(|s| {
                serde_json::json!({
                    "file": s.path,
                    "hash": s.hash,
                    "recorded_at": s.recorded_at,
                })
            })
            .collect();
        let payload = serde_json::json!({ "snapshots": rows });
        writeln!(ctx.stdout(), "{payload}")?;
    } else {
        match &cmd.file {
            Some(file) => writeln!(
                ctx.stdout(),
                "OK file={} snapshots={}",
                file.display(),
                snapshots.len()
            )?,
            None => writeln!(ctx.stdout(), "OK snapshots={}", snapshots.len())?,
        }
        for s in &snapshots {
            writeln!(
                ctx.stdout(),
                "  {} {} recorded_at={}",
                s.hash,
                s.path,
                s.recorded_at
            )?;
        }
    }
    Ok(())
}

/// Restore `file` to the snapshot identified by `hash`.
///
/// Drift check (fail loud, never blindly overwrite):
/// - the snapshot must exist for the file, else `HASH_NOT_FOUND`;
/// - with `--from <hash>`, the current file tag must equal it, else
///   `STALE_FILE`;
/// - without `--from`, the current content must be the snapshot itself
///   or another retained version in the store, else `STALE_FILE` (the
///   file was changed outside the snapshot history).
///
/// The restored text is written back in the file's current newline style
/// with its BOM re-attached, atomically with post-write verification,
/// mirroring the `patch` write-back path.
pub fn run_snapshot_restore<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SnapshotRestoreCmd,
) -> Result<(), HashlineError> {
    let path_str = cmd.file.to_string_lossy().into_owned();
    let hash = cmd.hash.to_ascii_lowercase();
    let store = FileSnapshotStore::default_dir();
    let snapshot = store
        .by_hash(&path_str, &hash)
        .ok_or_else(|| HashlineError::HashNotFound {
            hash: hash.clone(),
            path: path_str.clone(),
        })?;

    let fc = FileContent::load(&cmd.file)?;
    match &cmd.from {
        Some(from) => {
            if fc.hash != from.to_ascii_lowercase() {
                return Err(HashlineError::StaleFile { path: path_str });
            }
        }
        None => {
            if fc.normalized.as_ref() != snapshot.text
                && store.by_content(&path_str, &fc.normalized).is_none()
            {
                return Err(HashlineError::StaleFile { path: path_str });
            }
        }
    }

    // Hold the lock (when requested) across the check → write window so a
    // cooperating `--lock` patch cannot land in between.
    let _lock = acquire_if_requested(&cmd.file, cmd.lock)?;

    let mut disk_content = restore_line_endings(&snapshot.text, fc.newline.to_line_ending());
    if !fc.bom.is_empty() {
        disk_content.insert_str(0, &fc.bom);
    }
    atomic_write(&cmd.file, disk_content.as_bytes())?;
    verify_written_bytes(&cmd.file, disk_content.as_bytes())?;

    if cmd.json {
        let payload = serde_json::json!({
            "file": fc.path.display().to_string(),
            "hash": snapshot.hash,
            "restored": snapshot.hash,
        });
        writeln!(ctx.stdout(), "{payload}")?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK {}#{} restored={}",
            fc.path.display(),
            snapshot.hash,
            snapshot.hash
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CommandContext, OutputMode};
    use std::path::PathBuf;

    /// Serializes the env-var tests below: `HASHLINE_SNAPSHOT_DIR` is
    /// process-global and tests run in parallel, so unsynchronized
    /// mutation would leak one test's store dir into another's.
    static STORE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run `f` with `HASHLINE_SNAPSHOT_DIR` pointed at a fresh temp dir.
    fn with_store_dir<R>(f: impl FnOnce(&tempfile::TempDir) -> R) -> R {
        let _guard = STORE_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: the env var is only read by the store constructor, and
        // the mutex above serializes all such access in this module.
        unsafe {
            std::env::set_var(crate::snapshot_store::SNAPSHOT_DIR_ENV, dir.path());
        }
        let result = f(&dir);
        unsafe {
            std::env::remove_var(crate::snapshot_store::SNAPSHOT_DIR_ENV);
        }
        result
    }

    /// Run a command function against fresh in-memory stdio; returns
    /// (stdout, result).
    fn run_cmd(
        f: impl FnOnce(&mut CommandContext<'_, Vec<u8>, Vec<u8>>) -> Result<(), HashlineError>,
    ) -> (String, Result<(), HashlineError>) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let result = f(&mut ctx);
        (String::from_utf8(stdout).unwrap(), result)
    }

    fn write_file(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn snapshot_json(file: &PathBuf) -> serde_json::Value {
        let (out, result) = run_cmd(|ctx| {
            run_snapshot(
                ctx,
                SnapshotCmd {
                    file: file.clone(),
                    json: true,
                },
            )
        });
        result.unwrap();
        serde_json::from_str(out.trim()).unwrap()
    }

    #[test]
    fn snapshot_create_then_list() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "alpha\nbeta\n");
            let (out, result) = run_cmd(|ctx| {
                run_snapshot(
                    ctx,
                    SnapshotCmd {
                        file: file.clone(),
                        json: false,
                    },
                )
            });
            result.unwrap();
            assert!(out.starts_with("OK "), "{out}");
            assert!(out.contains("snapshot="), "{out}");

            let (out, result) = run_cmd(|ctx| {
                run_snapshots(
                    ctx,
                    SnapshotsCmd {
                        file: Some(file.clone()),
                        json: true,
                    },
                )
            });
            result.unwrap();
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["snapshots"].as_array().unwrap().len(), 1);
            // The stored path is the store's canonical key (`\` → `/`
            // on Windows), not the native spelling.
            assert_eq!(
                v["snapshots"][0]["file"].as_str().unwrap(),
                crate::snapshot_store::canonical_key(&file.to_string_lossy())
            );
        });
    }

    #[test]
    fn snapshot_create_json_reports_hash() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "hello\n");
            let v = snapshot_json(&file);
            assert_eq!(v["file"].as_str().unwrap(), file.to_string_lossy().as_ref());
            assert_eq!(v["snapshot"], v["hash"]);
            assert!(v["recorded_at"].as_u64().unwrap() > 0);
        });
    }

    #[test]
    fn restore_round_trip_with_from() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "version one\n");
            let created = snapshot_json(&file);
            let snap_hash = created["snapshot"].as_str().unwrap().to_owned();

            // External modification (not via hashline): the file is now v2.
            std::fs::write(&file, "version two\n").unwrap();
            let current = FileContent::load(&file).unwrap();

            // Without --from the current content is unknown to the store:
            // fail loud instead of overwriting.
            let (_out, result) = run_cmd(|ctx| {
                run_snapshot_restore(
                    ctx,
                    SnapshotRestoreCmd {
                        file: file.clone(),
                        hash: snap_hash.clone(),
                        from: None,
                        lock: false,
                        json: false,
                    },
                )
            });
            assert!(matches!(result, Err(HashlineError::StaleFile { .. })));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "version two\n");

            // With --from asserting the current tag, the restore proceeds.
            let (out, result) = run_cmd(|ctx| {
                run_snapshot_restore(
                    ctx,
                    SnapshotRestoreCmd {
                        file: file.clone(),
                        hash: snap_hash.clone(),
                        from: Some(current.hash.clone()),
                        lock: false,
                        json: false,
                    },
                )
            });
            result.unwrap();
            assert!(out.contains(&format!("restored={snap_hash}")), "{out}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "version one\n");
        });
    }

    #[test]
    fn restore_rejects_wrong_from_hash() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "v1\n");
            let created = snapshot_json(&file);
            let snap_hash = created["snapshot"].as_str().unwrap().to_owned();
            std::fs::write(&file, "v2\n").unwrap();

            let (_out, result) = run_cmd(|ctx| {
                run_snapshot_restore(
                    ctx,
                    SnapshotRestoreCmd {
                        file: file.clone(),
                        hash: snap_hash,
                        from: Some("dead".to_string()),
                        lock: false,
                        json: false,
                    },
                )
            });
            assert!(matches!(result, Err(HashlineError::StaleFile { .. })));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "v2\n");
        });
    }

    #[test]
    fn restore_unknown_snapshot_is_hash_not_found() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "v1\n");
            let (_out, result) = run_cmd(|ctx| {
                run_snapshot_restore(
                    ctx,
                    SnapshotRestoreCmd {
                        file: file.clone(),
                        hash: "beef".to_string(),
                        from: None,
                        lock: false,
                        json: false,
                    },
                )
            });
            assert!(matches!(result, Err(HashlineError::HashNotFound { .. })));
        });
    }

    #[test]
    fn restore_without_from_succeeds_for_known_version() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "v1\n");
            let created = snapshot_json(&file);
            let v1_hash = created["snapshot"].as_str().unwrap().to_owned();

            // Record v2 as well, so the current content is a known version.
            std::fs::write(&file, "v2\n").unwrap();
            let _ = snapshot_json(&file);

            let (out, result) = run_cmd(|ctx| {
                run_snapshot_restore(
                    ctx,
                    SnapshotRestoreCmd {
                        file: file.clone(),
                        hash: v1_hash.clone(),
                        from: None,
                        lock: false,
                        json: false,
                    },
                )
            });
            result.unwrap();
            assert!(out.contains(&format!("restored={v1_hash}")), "{out}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1\n");
        });
    }

    #[test]
    fn restore_preserves_crlf_and_bom() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_file(&dir, "a.txt", "\u{FEFF}one\r\ntwo\r\n");
            let created = snapshot_json(&file);
            let snap_hash = created["snapshot"].as_str().unwrap().to_owned();

            // Change the file (CRLF preserved), then restore with --from.
            std::fs::write(&file, "\u{FEFF}three\r\nfour\r\n").unwrap();
            let current = FileContent::load(&file).unwrap();
            let (_out, result) = run_cmd(|ctx| {
                run_snapshot_restore(
                    ctx,
                    SnapshotRestoreCmd {
                        file: file.clone(),
                        hash: snap_hash,
                        from: Some(current.hash),
                        lock: false,
                        json: false,
                    },
                )
            });
            result.unwrap();
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "\u{FEFF}one\r\ntwo\r\n"
            );
        });
    }

    #[test]
    fn snapshots_list_all() {
        with_store_dir(|_store| {
            let dir = tempfile::tempdir().unwrap();
            let a = write_file(&dir, "a.txt", "aaa\n");
            let b = write_file(&dir, "b.txt", "bbb\n");
            let _ = snapshot_json(&a);
            let _ = snapshot_json(&b);

            let (out, result) = run_cmd(|ctx| {
                run_snapshots(
                    ctx,
                    SnapshotsCmd {
                        file: None,
                        json: true,
                    },
                )
            });
            result.unwrap();
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["snapshots"].as_array().unwrap().len(), 2);
        });
    }
}
