//! High-level [`Editor`] API for embedding hashline in other tools.
//!
//! # Zero dot-folder design
//!
//! The [`Editor`] struct is hashline's library-first entry point. It accepts
//! dependencies via trait objects — no filesystem state, no config files,
//! no environment variables. Consumers bring their own [`SnapshotStore`] and
//! optionally their own [`BlockResolver`].
//!
//! ```rust,ignore
//! use hashline::{
//!     Editor, HashlineConfig,
//!     snapshot_store::InMemorySnapshotStore,
//! };
//!
//! let mut editor = Editor::with_store(
//!     InMemorySnapshotStore::new(),
//!     HashlineConfig::default(),
//! );
//! let result = editor.patch("src/main.rs", "SWAP 3:a7:\n+replaced")?;
//! ```
//!
//! No `.hashline/` directory is created. No config file is read.
//! Every concern is injected at construction time.
//!
//! # Thread safety
//!
//! [`Editor`] is not `Sync` by default because `SnapshotStore` methods
//! take `&mut self`. Wrap in `Mutex` for shared access.

use std::path::{Path, PathBuf};

use crate::block::BlockResolveError;
use crate::block::resolve_block_edits;
use crate::config::HashlineConfig;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash;
use crate::normalize::{LineEnding, detect_line_ending, restore_line_endings};
use crate::parser::parse_patch;
use crate::snapshot_store::SnapshotStore;
use crate::types::{BlockResolver as BlockResolverTrait, Edit};

// ---------------------------------------------------------------------------
// Result types
// ---------------------------------------------------------------------------

/// Result of an [`Editor::read`] call.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ReadResult {
    /// Absolute or relative path of the file.
    pub path: PathBuf,
    /// 4-hex content hash.
    pub hash: String,
    /// Lines with their hashes (trailing empty line omitted).
    pub lines: Vec<LineWithHash>,
}

/// A single line with its short hash.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LineWithHash {
    /// 1-based line number.
    pub n: usize,
    /// 2-char short xxh32 hash.
    pub hash: String,
    /// Line content (without newline).
    pub content: String,
}

/// Result of an [`Editor::patch`] call.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PatchResult {
    /// Number of edits successfully applied.
    pub applied_edits: usize,
    /// 4-hex content hash of the resulting file.
    pub hash: String,
    /// Diagnostics emitted by the parser/applier.
    pub warnings: Vec<String>,
    /// Full resulting text after patch.
    pub text: String,
    /// Whether this was a dry-run (no file was written).
    pub dry_run: bool,
    /// Whether the patch contained an explicit abort marker (`*** Abort`).
    ///
    /// An aborted patch is a deliberate no-op, NOT a successful apply —
    /// consumers must check this flag (or treat `applied_edits == 0` with
    /// `aborted == true` as "nothing was applied") instead of assuming `Ok`
    /// means the edits landed.
    pub aborted: bool,
}

/// Result of an [`Editor::write`] call.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WriteResult {
    /// Path of the written file.
    pub path: PathBuf,
    /// 4-hex content hash of the written file.
    pub hash: String,
    /// Lines with their hashes.
    pub lines: Vec<LineWithHash>,
}

/// Result of an [`Editor::find_block`] call.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FindBlockResult {
    /// Display name of the detected programming language (if known).
    pub language: Option<String>,
    /// Total lines in the file.
    pub line_count: usize,
    /// Lines belonging to the syntactic block (inclusive, 0-indexed).
    pub block_lines: Vec<LineWithHash>,
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

/// High-level API for hashline editing operations.
///
/// Wraps a [`SnapshotStore`] (for caching file snapshots) and an optional
/// [`BlockResolver`](BlockResolverTrait) (for syntactic block operations).
/// Every method returns a typed result — no I/O writers, no CLI context.
pub struct Editor {
    snapshot_store: Box<dyn SnapshotStore>,
    block_resolver: Option<Box<dyn BlockResolverTrait>>,
    config: HashlineConfig,
    noop_guard: crate::noop_guard::NoopGuard,
}

impl Editor {
    /// Create an `Editor` with a custom snapshot store and default config.
    pub fn with_store(store: impl SnapshotStore + 'static) -> Self {
        Self {
            snapshot_store: Box::new(store),
            block_resolver: None,
            config: HashlineConfig::default(),
            noop_guard: crate::noop_guard::NoopGuard::new(
                HashlineConfig::default().noop_guard_limit,
            ),
        }
    }

    /// Create an `Editor` with a custom store and config.
    pub fn new(store: impl SnapshotStore + 'static, config: HashlineConfig) -> Self {
        Self {
            snapshot_store: Box::new(store),
            block_resolver: None,
            config: config.clone(),
            noop_guard: crate::noop_guard::NoopGuard::new(config.noop_guard_limit),
        }
    }

    /// Convenience: create an `Editor` with no snapshot caching
    /// (equivalent to `NoopSnapshotStore`).
    pub fn without_snapshots() -> Self {
        let config = HashlineConfig {
            enable_snapshots: false,
            ..HashlineConfig::default()
        };
        Self {
            snapshot_store: Box::new(crate::snapshot_store::NoopSnapshotStore),
            block_resolver: None,
            noop_guard: crate::noop_guard::NoopGuard::new(config.noop_guard_limit),
            config,
        }
    }

    /// Set a custom block resolver.
    pub fn with_block_resolver(mut self, resolver: impl BlockResolverTrait + 'static) -> Self {
        self.block_resolver = Some(Box::new(resolver));
        self
    }

    /// Set the built-in heuristic block resolver.
    pub fn with_builtin_resolver(mut self) -> Self {
        self.block_resolver = Some(Box::new(crate::builtin_resolver::BuiltinBlockResolver));
        self
    }

    /// Set custom config (builder style).
    ///
    /// Rebuilds the no-op guard so `noop_guard_limit` (and
    /// `noop_guard_enabled`, read at patch time) take effect — previously
    /// the guard kept the limit captured at construction and silently
    /// ignored the new config's value.
    pub fn with_config(mut self, config: HashlineConfig) -> Self {
        self.noop_guard = crate::noop_guard::NoopGuard::new(config.noop_guard_limit);
        self.config = config;
        self
    }

    /// Return a reference to the snapshot store (for inspection).
    pub fn snapshot_store(&self) -> &dyn SnapshotStore {
        &*self.snapshot_store
    }

    /// Return a mutable reference to the snapshot store.
    pub fn snapshot_store_mut(&mut self) -> &mut dyn SnapshotStore {
        &mut *self.snapshot_store
    }

    // ------------------------------------------------------------------
    // Read
    // ------------------------------------------------------------------

    /// Read a file and return its content with per-line hashes.
    ///
    /// Records the file state in the snapshot store for subsequent stale-anchor
    /// detection during patching.
    pub fn read(&mut self, path: &Path) -> Result<ReadResult, HashlineError> {
        let fc = FileContent::load(path)?;
        let entries = fc.lines_with_hashes();
        let raw_lines = fc.lines();

        // Record snapshot (if enabled)
        if self.config.enable_snapshots {
            let seen: Vec<usize> = (1..=raw_lines.len()).collect();
            self.snapshot_store
                .record(&fc.path.to_string_lossy(), &fc.normalized, Some(&seen));
        }

        // Build result lines (skip trailing empty from final newline)
        let lines: Vec<LineWithHash> = entries
            .iter()
            .enumerate()
            .filter(|(i, entry)| {
                !(entry.content.is_empty() && *i == raw_lines.len() - 1 && fc.trailing_newline)
            })
            .map(|(i, entry)| LineWithHash {
                n: i + 1,
                hash: hash::format_short_hash16(entry.short_hash16),
                content: entry.content.clone(),
            })
            .collect();

        Ok(ReadResult {
            path: fc.path,
            hash: fc.hash,
            lines,
        })
    }

    // ------------------------------------------------------------------
    // Patch
    // ------------------------------------------------------------------

    /// Apply a hashline patch to a file.
    ///
    /// 1. Reads the current file content.
    /// 2. Parses the patch string into edits.
    /// 3. Resolves any `SWAP.BLK` / `DEL.BLK` / `INS.BLK.*` operations using
    ///    the configured block resolver.
    /// 4. Applies edits to the in-memory text.
    /// 5. Writes the result back to disk.
    /// 6. Records the new file state in the snapshot store.
    pub fn patch(&mut self, path: &Path, patch_str: &str) -> Result<PatchResult, HashlineError> {
        self.patch_inner(path, patch_str, false)
    }

    /// Like [`Editor::patch`] but does not write to disk.
    /// Returns the diff and final text for preview.
    pub fn dry_run(&mut self, path: &Path, patch_str: &str) -> Result<PatchResult, HashlineError> {
        self.patch_inner(path, patch_str, true)
    }

    fn patch_inner(
        &mut self,
        path: &Path,
        patch_str: &str,
        dry_run: bool,
    ) -> Result<PatchResult, HashlineError> {
        let fc = FileContent::load(path)?;
        let text = &fc.normalized;
        let (edits, warnings, file_op, aborted) = parse_patch(patch_str);

        // File-level ops (REM/MV) have no meaning for a text-mutation
        // library — previously they were parsed and silently dropped while
        // the line edits applied. Fail closed instead.
        if file_op.is_some() {
            return Err(HashlineError::PatchRejected {
                reason: "patch contains a file-level operation (REM/MV) which \
                         Editor does not support; apply it via the filesystem \
                         or the `hashline patch` CLI command"
                    .into(),
            });
        }

        // Handle abort / empty patch
        if edits.is_empty() {
            if aborted {
                return Ok(PatchResult {
                    applied_edits: 0,
                    hash: fc.hash.clone(),
                    warnings,
                    text: text.to_string(),
                    dry_run,
                    aborted: true,
                });
            }
            return if warnings.is_empty() {
                Err(HashlineError::EmptyPatch)
            } else {
                Err(HashlineError::EmptyPatchWithReason {
                    reason: warnings[0].clone().into_boxed_str(),
                })
            };
        }

        // Resolve block edits (plugins can provide their own resolver)
        let resolved = resolve_block_edits(
            &edits,
            text,
            &path.to_string_lossy(),
            self.block_resolver.as_deref(),
        )
        .map_err(|err| block_resolve_error(err, path))?;

        // Apply edits to in-memory lines. On a stale anchor, attempt
        // snapshot-based recovery (Phase 3): replay the edits against each
        // cached snapshot whose hashes match (newest first), then
        // 3-way-merge onto the live content. Fail-closed — if recovery is
        // unavailable or ambiguous, the original StaleAnchor error is
        // surfaced.
        let mut lines: Vec<String> = split_normalized(text);
        let orig_line_count = lines.len();
        // Lazy hashing, same as the CLI patch path: short hashes are only
        // read for hash-qualified (`N:hh`) anchors.
        let entries = if crate::commands::patch::edits_need_hashes(&resolved) {
            fc.lines_with_hashes()
        } else {
            fc.lines_without_hashes()
        };
        let had_trailing_newline = fc.trailing_newline;
        let mut all_warnings = warnings;
        // Set when snapshot recovery supplies the post-edit text — its own
        // trailing-newline state wins over the live file's flag.
        let mut recovered_trailing: Option<bool> = None;

        let apply_result =
            crate::commands::patch::apply_edits(&mut lines, &entries, path, &resolved);
        if let Err(HashlineError::StaleAnchor { .. }) = apply_result {
            let mut recovered_lines: Option<Vec<String>> = None;
            if self.config.enable_snapshots {
                // Candidate snapshots: every retained version of this path,
                // newest first. The anchor may name ANY snapshot a producer
                // read — not just the head — so recovery must try them all;
                // passing only the head hash made strategy-2 (session-chain)
                // unreachable because `is_head` was always true.
                let path_key = path.to_string_lossy();
                let mut candidates: Vec<String> = self
                    .snapshot_store
                    .versions(&path_key)
                    .iter()
                    .map(|s| s.hash.clone())
                    .collect();
                if candidates.is_empty() {
                    if let Some(head) = self.snapshot_store.head(&path_key) {
                        candidates.push(head.hash);
                    }
                }
                if candidates.is_empty() {
                    candidates.push(fc.hash.clone());
                }

                let apply_fn = |snapshot_text: &str, edits: &[Edit]| {
                    crate::commands::patch::apply_edits_pure(snapshot_text, edits, path)
                        .map_err(|e| e.to_string())
                };
                for file_hash in candidates {
                    let recovery = crate::recovery::Recovery::new(&*self.snapshot_store);
                    let args = crate::recovery::RecoveryArgs {
                        path: path_key.to_string(),
                        current_text: text.to_string(),
                        file_hash,
                        edits: resolved.clone(),
                    };
                    if let Some(recovered) = recovery.try_recover(&args, apply_fn) {
                        for w in &recovered.warnings {
                            eprintln!("warning: {w}");
                        }
                        // Surface recovery warnings in the result too —
                        // library consumers never saw the stderr copy.
                        all_warnings.extend(recovered.warnings);
                        // Rejoin the recovered text (LF-normalized already).
                        recovered_trailing = Some(recovered.text.ends_with('\n'));
                        recovered_lines = Some(split_normalized(&recovered.text));
                        break;
                    }
                }
            }
            match recovered_lines {
                Some(recovered) => lines = recovered,
                None => {
                    // Recovery failed — surface the original stale error.
                    apply_result?;
                }
            }
        } else {
            apply_result?;
        }

        // Rejoin (LF-normalized). Deleting the final unterminated line
        // promotes the new last line to terminated — same rule as the
        // CLI/MCP patch paths (bd-hashline-cleanup-batch-uv54).
        let trailing_newline = match recovered_trailing {
            Some(t) => t,
            None => crate::commands::patch::effective_trailing_newline(
                &resolved,
                orig_line_count,
                had_trailing_newline,
                !lines.is_empty(),
            ),
        };
        let result = if trailing_newline && !lines.is_empty() {
            lines.join("\n") + "\n"
        } else if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n")
        };

        // Content hash is computed over the LF-normalized text — the same
        // contract `FileContent::load` uses — so `PatchResult.hash` matches
        // what a subsequent `read` reports even for CRLF files.
        let new_hash = hash::compute_file_hash(&result);

        // No-op loop guard: a patch that produces no net content change on the
        // same path with the same text, repeated `noop_guard_limit` times, is a
        // loop — surface a hard error so the agent re-reads and re-anchors
        // instead of spinning. Compare the LF-normalized result against the
        // LF-normalized original (`text`), not the EOL-restored `final_text`,
        // or CRLF files would never register as no-ops.
        let was_noop = result.as_str() == text.as_ref();
        if !dry_run && self.config.noop_guard_enabled {
            let fp = crate::noop_guard::fingerprint(patch_str);
            let path_str = path.to_string_lossy();
            if let Err(streak) = self.noop_guard.record(&path_str, fp, was_noop) {
                return Err(HashlineError::NoopLoop {
                    path: path.to_string_lossy().into_owned().into_boxed_str(),
                    attempts: streak,
                });
            }
        }

        let line_ending = fc.newline.to_line_ending();
        // Restore the file's dominant line ending (LF/CRLF/CR) and re-attach
        // the BOM `FileContent::load` stripped, matching the CLI patch path.
        let mut final_text = restore_line_endings(&result, line_ending);
        if !fc.bom.is_empty() {
            final_text.insert_str(0, &fc.bom);
        }

        if !dry_run {
            // Same write-time stale-file guard + post-write byte
            // verification as the CLI patch path: drift fails closed, and a
            // concurrent overwrite is reported instead of silently OK.
            crate::commands::patch::write_patch_output(path, &final_text, &fc, false)?;
        }

        // Record the post-patch state as a new snapshot version. Prior
        // versions are RETAINED (bounded by max_versions_per_path): they are
        // what recovery replays stale anchors against. The old code recorded
        // and then immediately invalidated the whole path history, which
        // made recovery dead across every patch boundary and wasted the
        // record.
        if self.config.enable_snapshots && !dry_run {
            self.snapshot_store
                .record(&path.to_string_lossy(), &final_text, None);
        }

        Ok(PatchResult {
            applied_edits: resolved.len(),
            hash: new_hash,
            warnings: all_warnings,
            text: final_text,
            dry_run,
            aborted: false,
        })
    }
    // ------------------------------------------------------------------
    // In-memory apply (no disk I/O)
    // ------------------------------------------------------------------

    /// Apply a hashline patch to an in-memory text buffer.
    ///
    /// Unlike [`Editor::patch`], this method does **not**:
    /// - Read or write to disk
    /// - Record or invalidate snapshots
    /// - Detect stale anchors (no prior snapshot context)
    ///
    /// It parses the patch, resolves block edits, applies them to the text,
    /// and returns the resulting text with metadata. Perfect for consumers
    /// like next-code that manage their own file I/O, snapshot stores, and
    /// bus events.
    ///
    /// `path` is a display name passed through to block resolution (language
    /// detection by extension). It does not need to point to an existing file.
    pub fn apply_to_text(
        &mut self,
        text: &str,
        patch_str: &str,
        path: &str,
    ) -> Result<PatchResult, HashlineError> {
        let (edits, warnings, file_op, aborted) = parse_patch(patch_str);

        // Same fail-closed rule as `patch_inner`: file-level ops are not
        // silently dropped in the in-memory path either.
        if file_op.is_some() {
            return Err(HashlineError::PatchRejected {
                reason: "patch contains a file-level operation (REM/MV) which \
                         Editor does not support"
                    .into(),
            });
        }

        if edits.is_empty() {
            if aborted {
                let hash = hash::compute_file_hash(text);
                return Ok(PatchResult {
                    applied_edits: 0,
                    hash,
                    warnings,
                    text: text.to_string(),
                    dry_run: false,
                    aborted: true,
                });
            }
            return if warnings.is_empty() {
                Err(HashlineError::EmptyPatch)
            } else {
                Err(HashlineError::EmptyPatchWithReason {
                    reason: warnings[0].clone().into_boxed_str(),
                })
            };
        }

        // Resolve block edits against the normalized (LF, no-BOM) text —
        // the same view `patch` gives the resolver via `FileContent`.
        let (work, entries, had_trailing_newline, line_ending, bom) = prepare_in_memory(text);
        let resolved = resolve_block_edits(&edits, &work, path, self.block_resolver.as_deref())
            .map_err(|err| block_resolve_error(err, Path::new(path)))?;

        let mut lines: Vec<String> = split_normalized(&work);
        let orig_line_count = lines.len();
        let path_obj = std::path::Path::new(path);

        crate::commands::patch::apply_edits(&mut lines, &entries, path_obj, &resolved)?;

        let trailing_newline = crate::commands::patch::effective_trailing_newline(
            &resolved,
            orig_line_count,
            had_trailing_newline,
            !lines.is_empty(),
        );
        let result = join_lines(&lines, trailing_newline);
        // Hash over the LF-normalized text — the same contract
        // `FileContent::load` uses — then restore the caller's dominant
        // line ending (LF/CRLF/CR) and BOM so the input's encoding
        // conventions round-trip.
        let new_hash = hash::compute_file_hash(&result);
        let mut result = restore_dominant_ending(&result, line_ending);
        if !bom.is_empty() {
            result.insert_str(0, &bom);
        }

        Ok(PatchResult {
            applied_edits: resolved.len(),
            hash: new_hash,
            warnings,
            text: result,
            dry_run: false,
            aborted: false,
        })
    }

    /// Apply pre-parsed edits to an in-memory text buffer.
    ///
    /// Unlike [`Editor::apply_to_text`], this method takes already-parsed
    /// [`Edit`](crate::types::Edit) items rather than a patch string.
    /// Useful when the consumer has already called `parse_patch` and wants
    /// to apply the same edits to multiple versions of a file (e.g. recovery).
    ///
    /// Like `apply_to_text`, it does **not** touch disk or snapshots.
    /// Block edits are resolved via the configured block resolver.
    pub fn apply_edits(
        &mut self,
        text: &str,
        edits: &[crate::types::Edit],
        path: &str,
    ) -> Result<PatchResult, HashlineError> {
        // Resolve block edits against the normalized text.
        let (work, entries, had_trailing_newline, line_ending, bom) = prepare_in_memory(text);
        let resolved = resolve_block_edits(edits, &work, path, self.block_resolver.as_deref())
            .map_err(|err| block_resolve_error(err, Path::new(path)))?;

        let mut lines: Vec<String> = split_normalized(&work);
        let orig_line_count = lines.len();
        let path_obj = std::path::Path::new(path);

        crate::commands::patch::apply_edits(&mut lines, &entries, path_obj, &resolved)?;

        let trailing_newline = crate::commands::patch::effective_trailing_newline(
            &resolved,
            orig_line_count,
            had_trailing_newline,
            !lines.is_empty(),
        );
        let result = join_lines(&lines, trailing_newline);
        let new_hash = hash::compute_file_hash(&result);
        let mut result = restore_dominant_ending(&result, line_ending);
        if !bom.is_empty() {
            result.insert_str(0, &bom);
        }

        Ok(PatchResult {
            applied_edits: resolved.len(),
            hash: new_hash,
            warnings: Vec::new(),
            text: result,
            dry_run: false,
            aborted: false,
        })
    }

    // ------------------------------------------------------------------
    // Write
    // ------------------------------------------------------------------

    /// Write content to a file and return its hashline representation.
    ///
    /// `force` controls whether an existing file is overwritten.
    pub fn write(
        &mut self,
        path: &Path,
        content: &str,
        force: bool,
    ) -> Result<WriteResult, HashlineError> {
        if path.exists() && !force {
            return Err(HashlineError::TargetExists {
                path: path.display().to_string(),
            });
        }

        let normalized = crate::normalize::normalize_to_lf(content);
        let bom_result = crate::normalize::strip_bom(&normalized);
        let write_content = bom_result.text;

        // Overwriting an existing file preserves its BOM marker and
        // dominant line-ending style (same rule as `hashline write --force`).
        let (bom, line_ending) = crate::document::probe_existing_style(path);
        let mut disk_content = crate::normalize::restore_line_endings(&write_content, line_ending);
        if !bom.is_empty() {
            disk_content.insert_str(0, &bom);
        }

        crate::commands::common::fast_write(path, disk_content.as_bytes())?;
        // Byte-exact post-write check: a concurrent writer that landed
        // between the write and this read is reported as
        // CONCURRENT_MODIFICATION, never a silent OK.
        crate::commands::common::verify_written_bytes(path, disk_content.as_bytes())?;

        // Record new snapshot
        if self.config.enable_snapshots {
            self.snapshot_store
                .record(&path.to_string_lossy(), &write_content, None);
        }

        // Build the result from the just-written content in memory — a
        // `FileContent::load` re-read here cost a third full-file pass
        // (mmap + UTF-8 validation + normalization + hashing) for data we
        // already hold. `normalized`/`trailing_newline`/`hash` match what
        // a re-load would produce; `raw` is unused on this path.
        let fc = FileContent {
            path: path.to_path_buf(),
            raw: "".into(),
            trailing_newline: write_content.ends_with('\n'),
            hash: hash::compute_file_hash(&write_content),
            normalized: write_content.into(),
            bom: String::new(),
            newline: crate::document::NewlineStyle::Lf,
        };
        let entries = fc.lines_with_hashes();
        let raw_lines = fc.lines();

        let lines: Vec<LineWithHash> = entries
            .iter()
            .enumerate()
            .filter(|(i, entry)| {
                !(entry.content.is_empty() && *i == raw_lines.len() - 1 && fc.trailing_newline)
            })
            .map(|(i, entry)| LineWithHash {
                n: i + 1,
                hash: hash::format_short_hash16(entry.short_hash16),
                content: entry.content.clone(),
            })
            .collect();

        Ok(WriteResult {
            path: fc.path,
            hash: fc.hash,
            lines,
        })
    }

    // ------------------------------------------------------------------
    // Find Block
    // ------------------------------------------------------------------

    /// Find the syntactic block containing a given anchor line.
    ///
    /// Uses the configured block resolver. Falls back to the built-in
    /// heuristic resolver if none was explicitly set.
    pub fn find_block(
        &self,
        path: &Path,
        anchor_str: &str,
    ) -> Result<FindBlockResult, HashlineError> {
        let fc = FileContent::load(path)?;
        let entries = fc.lines_with_hashes();

        let parsed = crate::anchor::parse_anchor(anchor_str)?;
        // Resolve against the entries already computed above —
        // `anchor::resolve` would recompute `lines_with_hashes` (a second
        // full-file xxh32 pass).
        let resolved = crate::anchor::resolve_with_entries(&parsed, &entries, &fc)?;
        let anchor_index = resolved.index;

        // Use configured resolver, or fall back to built-in
        let fallback = crate::builtin_resolver::BuiltinBlockResolver;
        let resolver: &dyn BlockResolverTrait = self.block_resolver.as_deref().unwrap_or(&fallback);

        let (language, start, end) = crate::builtin_resolver::resolve_block_boundaries(
            &entries,
            anchor_index,
            path,
            resolver,
        )?;

        let block_lines: Vec<LineWithHash> = entries[start..=end]
            .iter()
            .enumerate()
            .map(|(i, entry)| LineWithHash {
                n: start + i + 1,
                hash: hash::format_short_hash16(entry.short_hash16),
                content: entry.content.clone(),
            })
            .collect();

        Ok(FindBlockResult {
            language,
            line_count: fc.len(),
            block_lines,
        })
    }

    // ------------------------------------------------------------------
    // Snapshot management
    // ------------------------------------------------------------------

    /// Invalidate the cached snapshot for a single path.
    pub fn invalidate_snapshot(&mut self, path: &Path) {
        self.snapshot_store.invalidate(&path.to_string_lossy());
    }

    /// Clear all cached snapshots.
    pub fn clear_snapshots(&mut self) {
        self.snapshot_store.clear();
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn split_normalized(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut parts: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') && parts.last() == Some(&"") {
        parts.pop();
    }
    parts.iter().map(|s| s.to_string()).collect()
}

/// Rejoin mutated lines into text, restoring the trailing newline when the
/// input had one.
fn join_lines(lines: &[String], had_trailing_newline: bool) -> String {
    if had_trailing_newline && !lines.is_empty() {
        lines.join("\n") + "\n"
    } else if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n")
    }
}

/// Prepare an in-memory text buffer for patching.
///
/// Normalizes to LF and strips the BOM (the same view `FileContent::load`
/// gives the disk path), then builds per-line entries with the
/// **position-indexed** short hash — identical to
/// [`FileContent::lines_with_hashes`]. The previous implementation used the
/// non-indexed `short_hash_value`, which disagrees with `read`/`patch` on
/// symbol-only lines (`}`, `)`, blanks) and produced false `StaleAnchor`
/// errors for anchors obtained via [`Editor::read`].
///
/// Returns `(normalized_text, entries, had_trailing_newline, line_ending, bom)`.
/// `entries` includes the trailing empty line from `split('\n')`, matching
/// the disk path's `lines_with_hashes` contract. `bom` is the stripped BOM
/// marker (`"\u{FEFF}"` or empty) so callers can re-attach it on write-back.
fn prepare_in_memory(
    text: &str,
) -> (
    String,
    Vec<crate::document::LineEntry>,
    bool,
    LineEnding,
    String,
) {
    let bom = crate::normalize::strip_bom(&crate::normalize::normalize_to_lf(text));
    let work = bom.text;
    let entries: Vec<crate::document::LineEntry> = work
        .split('\n')
        .enumerate()
        .map(|(i, s)| crate::document::LineEntry {
            content: s.to_string(),
            short_hash: hash::short_hash_value_indexed(s, i + 1),
            short_hash16: hash::short_hash_value16_indexed(s, i + 1),
        })
        .collect();
    let had_trailing_newline = work.ends_with('\n');
    let line_ending = detect_line_ending(text);
    (work, entries, had_trailing_newline, line_ending, bom.bom)
}

/// Restore the dominant line ending detected in the caller's input text.
/// LF is the identity; CRLF and bare-CR re-encode every `\n` separator.
fn restore_dominant_ending(text: &str, ending: LineEnding) -> String {
    restore_line_endings(text, ending)
}

/// Map a [`BlockResolveError`] onto the public error type.
///
/// A stale block anchor becomes `StaleAnchor` (not `BlockUnresolved`) so the
/// caller sees the same error, recovery path, and hint that a line-op stale
/// anchor produces. Resolution failures stay `BlockUnresolved`.
fn block_resolve_error(err: BlockResolveError, path: &Path) -> HashlineError {
    match err {
        BlockResolveError::Unresolved(message) => {
            HashlineError::BlockUnresolved { line: 0, message }
        }
        BlockResolveError::StaleAnchor {
            line,
            expected,
            actual,
        } => HashlineError::StaleAnchor {
            anchor: format!("{}:{}", line, expected.render()).into(),
            line,
            expected: expected.render().into(),
            actual: expected.render_actual(actual).into(),
            path: path.display().to_string().into(),
            relocated_suffix: String::new().into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot_store::InMemorySnapshotStore;
    use std::fs;
    use tempfile::TempDir;

    fn temp_file(content: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.rs");
        fs::write(&path, content).unwrap();
        (dir, path)
    }

    #[test]
    fn test_read_returns_lines_with_hashes() {
        let (_d, path) = temp_file("fn main() {\n    let x = 1;\n}\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store).with_builtin_resolver();

        let result = ed.read(&path).unwrap();
        assert_eq!(result.lines.len(), 3);
        assert_eq!(result.lines[0].content, "fn main() {");
        assert_eq!(result.lines[0].hash.len(), 4);
    }

    #[test]
    fn test_patch_applies_swap() {
        let (_d, path) = temp_file("line1\nline2\nline3\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        let result = ed.patch(&path, "SWAP 2:\n+replaced").unwrap();
        assert_eq!(result.applied_edits, 2);

        let readback = fs::read_to_string(&path).unwrap();
        assert_eq!(readback, "line1\nreplaced\nline3\n");
    }

    // -- bd-eol-bom-u7h ----------------------------------------------------

    #[test]
    fn test_patch_preserves_bom_and_crlf_on_disk() {
        let (_d, path) = temp_file("\u{FEFF}line1\r\nline2\r\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        ed.patch(&path, "SWAP 2:\n+replaced").unwrap();
        let disk = fs::read(&path).unwrap();
        assert_eq!(disk, "\u{FEFF}line1\r\nreplaced\r\n".as_bytes());
    }

    #[test]
    fn test_patch_preserves_pure_cr_on_disk() {
        let (_d, path) = temp_file("line1\rline2\r");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        ed.patch(&path, "SWAP 2:\n+replaced").unwrap();
        let disk = fs::read(&path).unwrap();
        assert_eq!(disk, b"line1\rreplaced\r");
    }

    #[test]
    fn test_apply_to_text_preserves_bom_and_crlf() {
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        let result = ed
            .apply_to_text("\u{FEFF}a\r\nb\r\n", "SWAP 2:\n+X", "mem.txt")
            .unwrap();
        assert_eq!(result.text, "\u{FEFF}a\r\nX\r\n");
        // The reported hash stays over the LF-normalized, BOM-free text.
        assert_eq!(result.hash, hash::compute_file_hash("a\nX\n"));
    }

    #[test]
    fn test_apply_to_text_preserves_pure_cr() {
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        let result = ed
            .apply_to_text("a\rb\r", "SWAP 2:\n+X", "mem.txt")
            .unwrap();
        assert_eq!(result.text, "a\rX\r");
    }

    #[test]
    fn test_write_force_preserves_existing_style() {
        let (_d, path) = temp_file("\u{FEFF}old\rdata\r");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        ed.write(&path, "x\ny", true).unwrap();
        let disk = fs::read(&path).unwrap();
        assert_eq!(disk, "\u{FEFF}x\ry".as_bytes());
    }

    #[test]
    fn test_dry_run_does_not_modify_file() {
        let (_d, path) = temp_file("line1\nline2\nline3\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);
        let original = fs::read_to_string(&path).unwrap();

        let result = ed.dry_run(&path, "SWAP 2:\n+replaced").unwrap();
        assert!(result.dry_run);
        assert!(result.text.contains("replaced"));

        let unchanged = fs::read_to_string(&path).unwrap();
        assert_eq!(unchanged, original);
    }

    #[test]
    fn test_noop_loop_guard_fires_after_limit() {
        // A patch that targets a line whose content is already the payload
        // produces no net change. Repeating the SAME patch 3x must surface
        // NoopLoop, not silently succeed.
        let (_d, path) = temp_file("line1\nline2\nline3\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        // SWAP 2 to the same content — net no-op.
        let noop_patch = "SWAP 2:\n+line2";
        ed.patch(&path, noop_patch).unwrap();
        ed.patch(&path, noop_patch).unwrap();
        let err = ed.patch(&path, noop_patch).unwrap_err();
        assert!(
            err.to_string().contains("no-op loop"),
            "expected NoopLoop error, got: {err}"
        );
    }

    #[test]
    fn test_noop_guard_does_not_block_real_edits() {
        let (_d, path) = temp_file("line1\nline2\nline3\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        // Same patch that DOES change content, applied repeatedly: first apply
        // changes, the rest are no-ops relative to the new content but the
        // guard fires only on identical repeated no-ops of the SAME text.
        // The first apply is a real change (resets streak).
        ed.patch(&path, "SWAP 2:\n+replaced").unwrap();
        // Re-applying the same patch to the already-replaced file is a no-op:
        // streak 1, then 2 (both Ok), then 3 → NoopLoop.
        ed.patch(&path, "SWAP 2:\n+replaced").unwrap();
        ed.patch(&path, "SWAP 2:\n+replaced").unwrap();
        let err = ed.patch(&path, "SWAP 2:\n+replaced").unwrap_err();
        assert!(
            err.to_string().contains("no-op loop"),
            "expected NoopLoop on 3rd identical no-op, got: {err}"
        );
        let readback = fs::read_to_string(&path).unwrap();
        assert_eq!(readback, "line1\nreplaced\nline3\n");
    }

    #[test]
    fn test_phase3_recovery_on_external_shift() {
        // Phase 3: read records a snapshot; an external edit shifts the target
        // line; a patch anchored to the OLD snapshot's hashes should recover
        // via 3-way merge instead of failing stale.
        let (_d, path) = temp_file("alpha\nbeta\ngamma\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        // Read → records snapshot (hash of "beta" at line 2).
        let read = ed.read(&path).unwrap();
        let beta_hash = &read.lines[1].hash; // line 2 = "beta"

        // External edit: insert a line above "beta" (now "beta" is line 3).
        fs::write(&path, "alpha\ninserted\nbeta\ngamma\n").unwrap();

        // Patch anchored to the OLD hash (line 2, but content now at line 3).
        // The anchor hash no longer matches line 2 → recovery should kick in.
        let patch = format!("SWAP 2:{beta_hash}:\n+replaced");
        let result = ed.patch(&path, &patch).unwrap();
        assert!(
            result.text.contains("replaced"),
            "recovery should apply the swap"
        );
        let readback = fs::read_to_string(&path).unwrap();
        assert_eq!(readback, "alpha\ninserted\nreplaced\ngamma\n");
    }

    #[test]
    fn test_write_creates_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("new.rs");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        let result = ed.write(&path, "fn hello() {}", false).unwrap();
        assert_eq!(result.lines.len(), 1);

        assert!(path.exists());
    }

    #[test]
    fn test_write_without_force_fails_on_existing() {
        let (_d, path) = temp_file("existing\n");
        let mut ed = Editor::without_snapshots();
        let err = ed.write(&path, "new", false).unwrap_err();
        assert!(matches!(err, HashlineError::TargetExists { .. }));
    }

    #[test]
    fn test_write_with_force_overwrites() {
        let (_d, path) = temp_file("original\n");
        let mut ed = Editor::without_snapshots();
        let result = ed.write(&path, "replaced", true).unwrap();
        assert_eq!(result.lines.len(), 1);
        assert_eq!(result.lines[0].content, "replaced");
    }

    #[test]
    fn test_block_resolutions() {
        use crate::hash::{format_short_hash, short_hash_value};
        let content = "fn hello() {\n    let x = 1;\n}\nfn world() {\n    let y = 2;\n}\n";
        let (_d, path) = temp_file(content);
        let ed = Editor::without_snapshots().with_builtin_resolver();

        let hash = format_short_hash(short_hash_value("fn hello() {"));
        let result = ed.find_block(&path, &format!("1:{hash}")).unwrap();
        assert!(result.block_lines.len() >= 3);
    }

    #[test]
    fn test_patch_returns_hash() {
        let (_d, path) = temp_file("aaa\nbbb\nccc\n");
        let mut ed = Editor::without_snapshots();

        let result = ed.patch(&path, "SWAP 2:\n+xxx").unwrap();
        // Hash is a 4-hex string
        assert_eq!(result.hash.len(), 4);
    }

    #[test]
    fn test_stale_anchor_is_detected() {
        // If we read, modify the file externally, then patch,
        // hashline should detect the stale anchor.
        let (_d, path) = temp_file("line1\noriginal\nline3\n");
        let mut ed = Editor::without_snapshots();

        // Change the file externally
        fs::write(&path, "line1\nmodified\nline3\n").unwrap();

        let result = ed.patch(&path, "SWAP 2:47:\n+xxx");
        // This should error because line 2's hash changed
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("content changed since last read"),
            "expected StaleAnchor error, got: {err}"
        );
    }

    #[test]
    fn test_empty_patch_errors() {
        let (_d, path) = temp_file("aaa\nbbb\nccc\n");
        let mut ed = Editor::without_snapshots();
        let err = ed.patch(&path, "").unwrap_err();
        assert!(matches!(err, HashlineError::EmptyPatch));
    }

    #[test]
    fn test_invalidate_and_clear() {
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::new(store, HashlineConfig::default());
        let (_d, path) = temp_file("data\n");

        let _ = ed.read(&path).unwrap();
        assert!(ed.snapshot_store().head(&path.to_string_lossy()).is_some());

        ed.invalidate_snapshot(&path);
        assert!(ed.snapshot_store().head(&path.to_string_lossy()).is_none());

        let _ = ed.read(&path).unwrap();
        assert!(ed.snapshot_store().head(&path.to_string_lossy()).is_some());

        ed.clear_snapshots();
        assert!(ed.snapshot_store().head(&path.to_string_lossy()).is_none());
    }

    // ------------------------------------------------------------------
    // Block ops through the library API (bd-ctw)
    //
    // `BuiltinBlockResolver::resolve` returns 0-based indices from the
    // `find_*_block` helpers while `BlockSpan` is documented as 1-indexed.
    // Treating the span as 1-based (before the fix) shifted every block op
    // one line up, so `SWAP.BLK 3:` rewrote lines 1..2 and left line 4.
    // ------------------------------------------------------------------

    #[test]
    fn editor_swap_blk_replaces_the_addressed_block() {
        let (_d, path) = temp_file("fn a() {}\nfn b() {\n    let x = 1;\n}\n");
        let mut ed = Editor::without_snapshots().with_builtin_resolver();
        let hash = ed.read(&path).unwrap().lines[2].hash.clone();

        let result = ed
            .patch(&path, &format!("SWAP.BLK 3:{hash}:\n+    let x = 42;"))
            .unwrap();

        assert_eq!(result.text, "fn a() {}\n    let x = 42;\n");
    }

    #[test]
    fn editor_del_blk_removes_only_the_addressed_block() {
        let (_d, path) = temp_file("fn a() {}\nfn b() {\n    let x = 1;\n}\n");
        let mut ed = Editor::without_snapshots().with_builtin_resolver();
        let hash = ed.read(&path).unwrap().lines[2].hash.clone();

        let result = ed.patch(&path, &format!("DEL.BLK 3:{hash}")).unwrap();

        assert_eq!(result.text, "fn a() {}\n");
    }

    #[test]
    fn editor_ins_blk_post_and_pre_land_outside_the_block() {
        let body = "fn a() {}\nfn b() {\n    let x = 1;\n}\n";

        let (_d, path) = temp_file(body);
        let mut ed = Editor::without_snapshots().with_builtin_resolver();
        let hash = ed.read(&path).unwrap().lines[2].hash.clone();
        let out = ed
            .patch(&path, &format!("INS.BLK.POST 3:{hash}:\n+    // after"))
            .unwrap();
        assert_eq!(
            out.text,
            "fn a() {}\nfn b() {\n    let x = 1;\n}\n    // after\n"
        );

        let (_d2, path2) = temp_file(body);
        let mut ed2 = Editor::without_snapshots().with_builtin_resolver();
        let hash2 = ed2.read(&path2).unwrap().lines[2].hash.clone();
        let out2 = ed2
            .patch(&path2, &format!("INS.BLK.PRE 3:{hash2}:\n+    // before"))
            .unwrap();
        assert_eq!(
            out2.text,
            "fn a() {}\n    // before\nfn b() {\n    let x = 1;\n}\n"
        );
    }

    #[test]
    fn find_block_reports_1_based_lines_after_span_conversion() {
        let (_d, path) = temp_file("fn a() {}\nfn b() {\n    let x = 1;\n}\n");
        let ed = Editor::without_snapshots().with_builtin_resolver();
        // Line 3 sits inside `fn b()`, which spans lines 2..=4.
        let result = ed.find_block(&path, "3").unwrap();
        let lines: Vec<usize> = result.block_lines.iter().map(|l| l.n).collect();
        assert_eq!(lines, vec![2, 3, 4]);
    }

    // ------------------------------------------------------------------
    // Block hash validation through the library API (bd-0bz)
    //
    // `resolve_block_edits` lowers a deferred `Block` edit into concrete
    // inserts/deletes. Before this fix it read `expected_hash` through `..`
    // and hardcoded `None`, so a `N:HH` hash on a block op was silently
    // dropped and an arbitrary hash was accepted.
    // ------------------------------------------------------------------

    #[test]
    fn editor_block_ops_reject_stale_anchor_hash() {
        let body = "fn a() {\n}\n";
        let cases = [
            "SWAP.BLK 1:ff:\n+x",
            "DEL.BLK 1:ff",
            "INS.BLK.POST 1:ff:\n+x",
            "INS.BLK.PRE 1:ff:\n+x",
        ];
        for patch in cases {
            let (_d, path) = temp_file(body);
            let mut ed = Editor::without_snapshots().with_builtin_resolver();
            let err = ed.patch(&path, patch).unwrap_err();
            assert!(
                matches!(err, HashlineError::StaleAnchor { line: 1, .. }),
                "{patch}: expected StaleAnchor, got {err:?}"
            );
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                body,
                "{patch}: rejected patch must not touch the file"
            );
        }
    }

    #[test]
    fn editor_block_ops_accept_matching_anchor_hash() {
        let body = "fn a() {\n}\n";
        for patch in [
            "SWAP.BLK 1:{h}:\n+fn z() {{\n+}}",
            "INS.BLK.POST 1:{h}:\n+// note",
            "INS.BLK.PRE 1:{h}:\n+// note",
        ] {
            let (_d, path) = temp_file(body);
            let mut ed = Editor::without_snapshots().with_builtin_resolver();
            let hash = ed.read(&path).unwrap().lines[0].hash.clone();
            let patch = patch.replace("{h}", &hash);
            let applied = ed.patch(&path, &patch);
            assert!(
                applied.is_ok(),
                "{patch}: matching hash should apply, got {:?}",
                applied.err()
            );
        }
    }

    #[test]
    fn editor_block_ops_accept_hashless_anchor() {
        let (_d, path) = temp_file("fn a() {\n}\n");
        let mut ed = Editor::without_snapshots().with_builtin_resolver();
        ed.patch(&path, "DEL.BLK 1").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
    }

    // ------------------------------------------------------------------
    // bd-editor-library-2rn regressions
    // ------------------------------------------------------------------

    #[test]
    fn aborted_patch_is_distinguishable_from_success() {
        let (_d, path) = temp_file("line1\nline2\n");
        let mut ed = Editor::without_snapshots();

        let result = ed.patch(&path, "*** Abort\nSWAP 1:\n+x").unwrap();
        assert!(result.aborted, "abort marker must set aborted=true");
        assert_eq!(result.applied_edits, 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), "line1\nline2\n");

        // A normal patch reports aborted=false.
        let ok = ed.patch(&path, "SWAP 1:\n+x").unwrap();
        assert!(!ok.aborted);
    }

    #[test]
    fn apply_to_text_aborted_is_distinguishable() {
        let mut ed = Editor::without_snapshots();
        let result = ed.apply_to_text("a\nb\n", "*** Abort", "x.txt").unwrap();
        assert!(result.aborted);
        assert_eq!(result.applied_edits, 0);
        assert_eq!(result.text, "a\nb\n");
    }

    #[test]
    fn patch_retains_snapshot_history_across_patches() {
        // bd-editor-library-2rn(a): record-then-invalidate wiped the whole
        // path history on every patch, so recovery was dead across patch
        // boundaries. After a patch, prior versions must survive.
        let (_d, path) = temp_file("alpha\nbeta\ngamma\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        ed.read(&path).unwrap();
        ed.patch(&path, "SWAP 2:\n+changed").unwrap();

        let versions = ed.snapshot_store().versions(&path.to_string_lossy());
        assert!(
            versions.len() >= 2,
            "pre- and post-patch snapshots must both be retained, got {}",
            versions.len()
        );
        // The post-patch state is the head.
        let head = ed.snapshot_store().head(&path.to_string_lossy()).unwrap();
        assert_eq!(head.text, "alpha\nchanged\ngamma\n");
    }

    #[test]
    fn recovery_survives_across_a_patch_boundary() {
        // Read v1 → patch to v2 → external drift disjoint from the edit
        // region → patch anchored to v1's hash goes stale and must recover
        // against the retained v2 snapshot. Before the fix, patch()
        // invalidated the whole path history after every patch, so no
        // snapshot survived the boundary and this surfaced StaleAnchor.
        let (_d, path) = temp_file("alpha\nbeta\ngamma\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        let read = ed.read(&path).unwrap();
        let beta_hash = read.lines[1].hash.clone(); // "beta" at line 2 (v1)

        // First patch succeeds normally (v1 → v2 = "ALPHA\nbeta\ngamma\n").
        ed.patch(&path, "SWAP 1:\n+ALPHA").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "ALPHA\nbeta\ngamma\n");

        // External drift: insert a line above "beta" (now line 3) and append
        // a tail — disjoint from the line-2 swap we are about to request.
        fs::write(&path, "ALPHA\nNEW\nbeta\ngamma\ntail\n").unwrap();

        // Anchor to the v1 hash at line 2 — current line 2 is "NEW", so the
        // anchor is stale and recovery must kick in.
        let result = ed
            .patch(&path, &format!("SWAP 2:{beta_hash}:\n+replaced"))
            .unwrap();
        assert!(
            result.text.contains("replaced"),
            "recovery across patch boundary should apply the swap: {:?}",
            result.text
        );
        // The disjoint external edits must survive the merge.
        assert!(result.text.contains("NEW"), "got: {:?}", result.text);
        assert!(result.text.contains("tail"), "got: {:?}", result.text);
    }

    #[test]
    fn recovery_warnings_reach_patch_result() {
        let (_d, path) = temp_file("alpha\nbeta\ngamma\n");
        let store = InMemorySnapshotStore::new();
        let mut ed = Editor::with_store(store);

        let read = ed.read(&path).unwrap();
        let beta_hash = read.lines[1].hash.clone();
        fs::write(&path, "alpha\ninserted\nbeta\ngamma\n").unwrap();

        let result = ed
            .patch(&path, &format!("SWAP 2:{beta_hash}:\n+replaced"))
            .unwrap();
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("3-way merge") || w.contains("replay")),
            "recovery warning must appear in PatchResult.warnings: {:?}",
            result.warnings
        );
    }

    #[test]
    fn apply_to_text_uses_indexed_hashes() {
        // Anchors from `read` use position-indexed hashes. `apply_to_text`
        // must validate against the same scheme or symbol-only lines
        // (`}`, `)`, blanks) produce false StaleAnchor errors.
        let body = "fn a() {\n    let x = 1;\n}\n";
        let (_d, path) = temp_file(body);
        let mut ed = Editor::without_snapshots().with_builtin_resolver();
        let read = ed.read(&path).unwrap();
        // Line 3 is "}" — a symbol-only line whose hash is position-seeded.
        let brace_hash = read.lines[2].hash.clone();

        let result = ed
            .apply_to_text(body, &format!("SWAP 3:{brace_hash}:\n+}}"), "x.rs")
            .unwrap();
        assert!(result.text.contains("}"), "got: {:?}", result.text);
    }

    #[test]
    fn apply_to_text_preserves_crlf() {
        let mut ed = Editor::without_snapshots();
        let result = ed
            .apply_to_text("a\r\nb\r\n", "SWAP 2:\n+B", "x.txt")
            .unwrap();
        assert_eq!(result.text, "a\r\nB\r\n", "CRLF must not come back mixed");
    }

    #[test]
    fn with_config_honors_noop_guard_limit() {
        // with_config used to keep the guard built at construction time,
        // silently ignoring the new limit.
        let (_d, path) = temp_file("line1\nline2\n");
        let config = HashlineConfig {
            noop_guard_limit: 1,
            ..HashlineConfig::default()
        };
        let mut ed = Editor::with_store(InMemorySnapshotStore::new()).with_config(config);

        // A single identical no-op patch must trip a limit of 1.
        let err = ed.patch(&path, "SWAP 2:\n+line2").unwrap_err();
        assert!(
            err.to_string().contains("no-op loop"),
            "expected NoopLoop with limit=1, got: {err}"
        );
    }
}
