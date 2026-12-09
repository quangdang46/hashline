//! Streaming single-operation patch fast-path (issue #132).
//!
//! The normal patch path clones the whole file into a `Vec<String>`,
//! hashes every line that carries an anchor, joins the result back into
//! one `String`, and writes it — several O(file) passes with O(file)
//! allocation, for what is usually a 1-line edit. `sed -i` rewrites the
//! file too, but it streams: the gap between hashline (~111 ms for a
//! 1-line patch on 100k lines) and `sed` (~65 ms) is mostly those extra
//! passes, not the write itself.
//!
//! This module streams the common case instead: one simple operation
//! (a 1-for-1 `SWAP`, a contiguous `DEL` range, or an `INS` at one
//! anchor) on a large LF file is copied line-by-line from the loaded
//! text straight into an atomic temp file, hashing only the anchor
//! line(s) it validates and the replacement/inserted lines it emits.
//! The result file hash is accumulated incrementally with a streaming
//! xxh3 and verified by re-hashing the written file — no whole-file
//! `String` is ever materialised.
//!
//! Eligibility is deliberately narrow and every doubt falls back to the
//! normal path (`None`): multi-op patches, block ops, `CUT`/`PUT`,
//! CRLF/CR/BOM/mixed endings, small files, dry-run, `--verbose`
//! (which dumps the full file), `--emit-anchors` (which needs a
//! full-file anchor listing), and any anchor hash that does not match
//! exactly at the stated line (the normal path owns fuzzy relocation
//! and stale-anchor errors). A fast-path write is always atomic
//! (temp file + fsync + rename), even when `--safe` was not passed —
//! strictly safer than the direct truncate+write the normal path uses
//! by default, and the rename itself is O(1).

use std::cell::Cell;
use std::io::{Read, Write};
use std::path::Path;

use xxhash_rust::xxh3::Xxh3;

use crate::cli::PatchCmd;
use crate::context::{CommandContext, OutputMode};
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash::{AnchorHash, format_short_hash16, short_hash_value16_indexed};
use crate::types::{Anchor, ChangeSet, ChangedLine, Cursor, Edit, InsertMode};

/// Only stream patches on files at least this large: below it the
/// normal path is already fast and the fast-path's setup (temp file,
/// verify pass) is not worth it.
const STREAM_PATCH_MIN_LINES: usize = 100;

/// Test hook: set to the fast-path's last decision. Tests call
/// [`try_stream_patch`] directly (not via `patch::run`) so the global
/// cannot race with other tests running in parallel.
#[cfg(test)]
pub(crate) static STREAM_PATCH_TAKEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A single simple operation the streaming writer can apply.
#[derive(Clone, Debug, Eq, PartialEq)]
enum StreamOp {
    /// Replace lines `start..=end` with `replacement`, one-for-one.
    Swap {
        start: usize,
        end: usize,
        expected_first: Option<AnchorHash>,
        expected_last: Option<AnchorHash>,
        replacement: Vec<String>,
    },
    /// Delete lines `start..=end`.
    Delete {
        start: usize,
        end: usize,
        expected_first: Option<AnchorHash>,
        expected_last: Option<AnchorHash>,
    },
    /// Insert `texts` after line `line`.
    InsertAfter {
        line: usize,
        expected: Option<AnchorHash>,
        texts: Vec<String>,
    },
    /// Insert `texts` before line `line`.
    InsertBefore {
        line: usize,
        expected: Option<AnchorHash>,
        texts: Vec<String>,
    },
    /// Insert `texts` at the start of the file.
    InsertBof { texts: Vec<String> },
    /// Insert `texts` at the end of the file.
    InsertEof { texts: Vec<String> },
}

impl StreamOp {
    fn new_line_count(&self, total: usize) -> usize {
        match self {
            StreamOp::Swap { .. } => total,
            StreamOp::Delete { start, end, .. } => total - (end - start + 1),
            StreamOp::InsertAfter { texts, .. }
            | StreamOp::InsertBefore { texts, .. }
            | StreamOp::InsertBof { texts }
            | StreamOp::InsertEof { texts } => total + texts.len(),
        }
    }
}

/// Recognise a single simple operation in `edits`, or `None` to fall
/// back to the normal path. A `SWAP` lowers to replacement `Insert`s
/// plus one `Delete` per consumed line; a `DEL` range to `Delete`s
/// only; an `INS` to `Insert`s only — anything else (blocks, `CUT`/
/// `PUT`, multi-op patches) is not streamable here.
fn classify_stream_op(edits: &[Edit]) -> Option<StreamOp> {
    if edits.is_empty() {
        return None;
    }
    // One high-level operation only: every edit must share a line_num.
    let first_line = match &edits[0] {
        Edit::Insert { line_num, .. }
        | Edit::Delete { line_num, .. }
        | Edit::Block { line_num, .. }
        | Edit::Cut { line_num, .. }
        | Edit::Paste { line_num, .. } => *line_num,
    };
    if edits.iter().any(|e| {
        let n = match e {
            Edit::Insert { line_num, .. }
            | Edit::Delete { line_num, .. }
            | Edit::Block { line_num, .. }
            | Edit::Cut { line_num, .. }
            | Edit::Paste { line_num, .. } => *line_num,
        };
        n != first_line
    }) {
        return None;
    }

    let mut inserts: Vec<&Edit> = Vec::new();
    let mut deletes: Vec<&Edit> = Vec::new();
    for e in edits {
        match e {
            Edit::Insert { .. } => inserts.push(e),
            Edit::Delete { .. } => deletes.push(e),
            _ => return None,
        }
    }

    if !inserts.is_empty() && !deletes.is_empty() {
        // SWAP: replacement inserts (BeforeAnchor(start), mode
        // Replacement, no hash) + contiguous deletes from the same line,
        // one replacement per deleted line.
        let start = match &deletes[0] {
            Edit::Delete { anchor, .. } => anchor.line,
            _ => unreachable!(),
        };
        if inserts.len() != deletes.len() {
            return None;
        }
        let mut replacement = Vec::with_capacity(inserts.len());
        for ins in &inserts {
            let Edit::Insert {
                cursor,
                text,
                mode,
                block_start,
                expected_hash,
                ..
            } = ins
            else {
                return None;
            };
            if *mode != Some(InsertMode::Replacement)
                || block_start.is_some()
                || expected_hash.is_some()
                || *cursor != Cursor::BeforeAnchor(Anchor { line: start })
            {
                return None;
            }
            replacement.push(text.clone());
        }
        for (i, del) in deletes.iter().enumerate() {
            let Edit::Delete { anchor, .. } = del else {
                return None;
            };
            if anchor.line != start + i {
                return None;
            }
        }
        let expected_first = match &deletes[0] {
            Edit::Delete { expected_hash, .. } => *expected_hash,
            _ => unreachable!(),
        };
        let expected_last = match &deletes[deletes.len() - 1] {
            Edit::Delete { expected_hash, .. } => *expected_hash,
            _ => unreachable!(),
        };
        return Some(StreamOp::Swap {
            start,
            end: start + deletes.len() - 1,
            expected_first,
            expected_last,
            replacement,
        });
    }

    if inserts.is_empty() {
        // DEL range: contiguous deletes.
        let start = match &deletes[0] {
            Edit::Delete { anchor, .. } => anchor.line,
            _ => unreachable!(),
        };
        for (i, del) in deletes.iter().enumerate() {
            let Edit::Delete { anchor, .. } = del else {
                return None;
            };
            if anchor.line != start + i {
                return None;
            }
        }
        let expected_first = match &deletes[0] {
            Edit::Delete { expected_hash, .. } => *expected_hash,
            _ => unreachable!(),
        };
        let expected_last = match &deletes[deletes.len() - 1] {
            Edit::Delete { expected_hash, .. } => *expected_hash,
            _ => unreachable!(),
        };
        return Some(StreamOp::Delete {
            start,
            end: start + deletes.len() - 1,
            expected_first,
            expected_last,
        });
    }

    // Insert-only: every insert must share one cursor.
    let mut texts = Vec::with_capacity(inserts.len());
    let mut expected: Option<AnchorHash> = None;
    let mut expected_set = false;
    for ins in &inserts {
        let Edit::Insert {
            cursor: _,
            text,
            mode,
            block_start,
            expected_hash,
            ..
        } = ins
        else {
            return None;
        };
        if mode.is_some() || block_start.is_some() {
            return None;
        }
        if !expected_set {
            expected = *expected_hash;
            expected_set = true;
        } else if *expected_hash != expected {
            return None;
        }
        texts.push(text.clone());
    }
    let cursor = match &inserts[0] {
        Edit::Insert { cursor, .. } => cursor.clone(),
        _ => unreachable!(),
    };
    if inserts
        .iter()
        .any(|ins| !matches!(ins, Edit::Insert { cursor: c, .. } if *c == cursor))
    {
        return None;
    }
    match cursor {
        Cursor::AfterAnchor(a) => Some(StreamOp::InsertAfter {
            line: a.line,
            expected,
            texts,
        }),
        Cursor::BeforeAnchor(a) => Some(StreamOp::InsertBefore {
            line: a.line,
            expected,
            texts,
        }),
        Cursor::Bof => Some(StreamOp::InsertBof { texts }),
        Cursor::Eof => Some(StreamOp::InsertEof { texts }),
    }
}

/// True when the anchor hash(es) of `op` match exactly at the stated
/// line(s). Any mismatch returns `false` so the caller falls back to
/// the normal path, which owns fuzzy relocation and stale-anchor
/// errors — the fast path never guesses a new location.
fn anchor_hashes_match(lines: &[&str], op: &StreamOp) -> bool {
    let at = |line: usize, expected: Option<AnchorHash>| -> bool {
        match expected {
            None => true,
            Some(h) => lines
                .get(line.wrapping_sub(1))
                .map(|c| h.matches(short_hash_value16_indexed(c, line)))
                .unwrap_or(false),
        }
    };
    match op {
        StreamOp::Swap {
            start,
            end,
            expected_first,
            expected_last,
            ..
        }
        | StreamOp::Delete {
            start,
            end,
            expected_first,
            expected_last,
            ..
        } => at(*start, *expected_first) && (*end == *start || at(*end, *expected_last)),
        StreamOp::InsertAfter { line, expected, .. }
        | StreamOp::InsertBefore { line, expected, .. } => at(*line, *expected),
        StreamOp::InsertBof { .. } | StreamOp::InsertEof { .. } => true,
    }
}

/// Lines the op touches must exist.
fn op_in_range(op: &StreamOp, total: usize) -> bool {
    match op {
        StreamOp::Swap { start, end, .. } | StreamOp::Delete { start, end, .. } => {
            *start >= 1 && *end <= total && *start <= *end
        }
        StreamOp::InsertAfter { line, .. } | StreamOp::InsertBefore { line, .. } => {
            *line >= 1 && *line <= total
        }
        StreamOp::InsertBof { .. } | StreamOp::InsertEof { .. } => total >= 1,
    }
}

/// Streaming writer: emits lines separated by `\n`, hashing as it goes.
/// The trailing newline is the caller's decision (see
/// [`crate::commands::patch::effective_trailing_newline`]), written
/// after the last line, not as part of it.
struct Emitter<'a> {
    out: std::io::BufWriter<&'a mut std::fs::File>,
    hasher: Xxh3,
    first: bool,
}

impl<'a> Emitter<'a> {
    fn emit(&mut self, content: &str) -> std::io::Result<()> {
        if !self.first {
            self.out.write_all(b"\n")?;
            self.hasher.update(b"\n");
        }
        self.out.write_all(content.as_bytes())?;
        self.hasher.update(content.as_bytes());
        self.first = false;
        Ok(())
    }

    fn finish_newline(&mut self) -> std::io::Result<()> {
        self.out.write_all(b"\n")?;
        self.hasher.update(b"\n");
        Ok(())
    }
}

/// Stream `op` into an atomic temp file and verify the result by
/// re-hashing what landed on disk. Returns `(file_hash, new_line_count)`.
fn stream_write(
    path: &Path,
    fc: &FileContent,
    op: &StreamOp,
    lines: &[&str],
    total: usize,
    trailing_after: bool,
) -> Result<(String, usize), HashlineError> {
    let new_count = op.new_line_count(total);
    let digest: Cell<u64> = Cell::new(0);
    crate::commands::common::atomic_write_with_check(
        path,
        |file| {
            let mut em = Emitter {
                out: std::io::BufWriter::with_capacity(64 * 1024, file),
                hasher: Xxh3::new(),
                first: true,
            };
            for line_no in 1..=total {
                let content = lines[line_no - 1];
                match op {
                    StreamOp::Swap {
                        start,
                        end,
                        replacement,
                        ..
                    } => {
                        if line_no >= *start && line_no <= *end {
                            if line_no == *start {
                                for text in replacement {
                                    em.emit(text)?;
                                }
                            }
                            continue;
                        }
                        em.emit(content)?;
                    }
                    StreamOp::Delete { start, end, .. } => {
                        if line_no >= *start && line_no <= *end {
                            continue;
                        }
                        em.emit(content)?;
                    }
                    StreamOp::InsertBefore { line, texts, .. } => {
                        if line_no == *line {
                            for text in texts {
                                em.emit(text)?;
                            }
                        }
                        em.emit(content)?;
                    }
                    StreamOp::InsertAfter { line, texts, .. } => {
                        em.emit(content)?;
                        if line_no == *line {
                            for text in texts {
                                em.emit(text)?;
                            }
                        }
                    }
                    StreamOp::InsertBof { texts } => {
                        if line_no == 1 {
                            for text in texts {
                                em.emit(text)?;
                            }
                        }
                        em.emit(content)?;
                    }
                    StreamOp::InsertEof { texts } => {
                        em.emit(content)?;
                        if line_no == total {
                            for text in texts {
                                em.emit(text)?;
                            }
                        }
                    }
                }
            }
            if trailing_after && new_count > 0 {
                em.finish_newline()?;
            }
            em.out.flush()?;
            digest.set(em.hasher.digest());
            Ok(())
        },
        || crate::commands::patch::reject_if_source_drifted(path, fc),
    )?;
    let written = digest.get();
    verify_streamed_hash(path, written)?;
    Ok((format!("{:04x}", (written >> 48) as u16), new_count))
}

/// Re-hash the file on disk and compare with the digest accumulated
/// while writing. A mismatch means the file was overwritten (or the
/// write torn) between rename and verify — report it as a concurrent
/// modification instead of a silent OK.
fn verify_streamed_hash(path: &Path, expected: u64) -> Result<(), HashlineError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Xxh3::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    if hasher.digest() != expected {
        return Err(HashlineError::ConcurrentModification {
            path: path.display().to_string(),
        });
    }
    Ok(())
}

fn changed_line(line: usize, content: &str) -> ChangedLine {
    ChangedLine {
        line,
        hash: format_short_hash16(short_hash_value16_indexed(content, line)),
        content: content.to_string(),
    }
}

fn changeset_for(op: &StreamOp, file_hash: String, new_count: usize) -> ChangeSet {
    let (modified, inserted, deleted) = match op {
        StreamOp::Swap {
            start, replacement, ..
        } => (
            replacement
                .iter()
                .enumerate()
                .map(|(i, text)| changed_line(start + i, text))
                .collect(),
            Vec::new(),
            Vec::new(),
        ),
        StreamOp::Delete { start, end, .. } => (Vec::new(), Vec::new(), (*start..=*end).collect()),
        StreamOp::InsertAfter { line, texts, .. } => (
            Vec::new(),
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| changed_line(line + 1 + i, text))
                .collect(),
            Vec::new(),
        ),
        StreamOp::InsertBefore { line, texts, .. } => (
            Vec::new(),
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| changed_line(line + i, text))
                .collect(),
            Vec::new(),
        ),
        StreamOp::InsertBof { texts } => (
            Vec::new(),
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| changed_line(1 + i, text))
                .collect(),
            Vec::new(),
        ),
        // InsertEof lines land at (new_count - texts.len() + 1 + i);
        // they are filled in below, once new_count is known.
        StreamOp::InsertEof { .. } => (Vec::new(), Vec::new(), Vec::new()),
    };
    // InsertEof lines land at (new_count - texts.len() + 1 + i); the
    // placeholder above is replaced here.
    let inserted = if let StreamOp::InsertEof { texts } = op {
        texts
            .iter()
            .enumerate()
            .map(|(i, text)| changed_line(new_count - texts.len() + 1 + i, text))
            .collect()
    } else {
        inserted
    };
    ChangeSet {
        edits_applied: 1,
        modified,
        inserted,
        deleted,
        file_hash,
        line_count: new_count,
        updated_anchors: Vec::new(),
    }
}

/// Try the streaming fast-path for a patch. `Ok(Some(changeset))`
/// means the patch was written + verified by this function; `Ok(None)`
/// means "not eligible, use the normal path"; `Err` is a hard failure
/// (write/verify error) that must be surfaced, not retried on the
/// normal path (the file may already have been renamed).
pub(crate) fn try_stream_patch<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: &PatchCmd,
    fc: &FileContent,
    edits: &[Edit],
    emit_anchors: bool,
) -> Result<Option<ChangeSet>, HashlineError> {
    #[cfg(test)]
    STREAM_PATCH_TAKEN.store(false, std::sync::atomic::Ordering::SeqCst);
    if cmd.dry_run || emit_anchors {
        return Ok(None);
    }
    if matches!(ctx.output_mode(), OutputMode::Verbose) {
        return Ok(None);
    }
    if !matches!(fc.newline, crate::document::NewlineStyle::Lf)
        || !fc.bom.is_empty()
        || crate::normalize::has_mixed_line_endings(&fc.raw)
    {
        return Ok(None);
    }
    let lines = fc.lines();
    let total = if fc.trailing_newline && !lines.is_empty() {
        lines.len() - 1
    } else {
        lines.len()
    };
    if total < STREAM_PATCH_MIN_LINES {
        return Ok(None);
    }
    let Some(op) = classify_stream_op(edits) else {
        return Ok(None);
    };
    if !op_in_range(&op, total) || !anchor_hashes_match(&lines, &op) {
        return Ok(None);
    }
    let new_count = op.new_line_count(total);
    let trailing_after = crate::commands::patch::effective_trailing_newline(
        edits,
        total,
        fc.trailing_newline,
        new_count > 0,
    );
    let (file_hash, new_count) = stream_write(&cmd.file, fc, &op, &lines, total, trailing_after)?;
    #[cfg(test)]
    STREAM_PATCH_TAKEN.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(Some(changeset_for(&op, file_hash, new_count)))
}

#[cfg(test)]
mod tests {
    use super::{classify_stream_op, try_stream_patch};
    use crate::context::{CommandContext, OutputMode};
    use crate::document::FileContent;
    use crate::parser::parse_patch;

    fn hh(content: &str, line: usize) -> String {
        crate::hash::format_short_hash(crate::hash::short_hash_value_indexed(content, line))
    }

    fn hh16(content: &str, line: usize) -> String {
        crate::hash::format_short_hash16(crate::hash::short_hash_value16_indexed(content, line))
    }

    fn big_content(n: usize) -> String {
        (1..=n)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn stream_patch(
        content: &str,
        patch_text: &str,
        json: bool,
        verbose: bool,
        emit_anchors: bool,
    ) -> (
        String,
        std::path::PathBuf,
        tempfile::TempDir,
        crate::types::ChangeSet,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let (edits, _warnings, file_op, aborted) = parse_patch(patch_text);
        assert!(file_op.is_none());
        assert!(!aborted);
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text.to_string(),
            dry_run: false,
            safe: false,
            json,
            verbose,
            emit_anchors,
            strict: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mode = crate::context::output_mode_for(&crate::cli::Commands::Patch(cmd.clone()));
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, mode);
        let cs = try_stream_patch(&mut ctx, &cmd, &fc, &edits, emit_anchors).unwrap();
        assert!(cs.is_some(), "expected fast-path to be taken");
        let cs = cs.unwrap();
        (std::fs::read_to_string(&path).unwrap(), path, dir, cs)
    }

    fn try_stream_on(
        content: &str,
        patch_text: &str,
        dry_run: bool,
        verbose: bool,
        emit_anchors: bool,
    ) -> (bool, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let (edits, _, _, _) = parse_patch(patch_text);
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text.to_string(),
            dry_run,
            safe: false,
            json: false,
            verbose,
            emit_anchors,
            strict: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mode = crate::context::output_mode_for(&crate::cli::Commands::Patch(cmd.clone()));
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, mode);
        let cs = try_stream_patch(&mut ctx, &cmd, &fc, &edits, emit_anchors).unwrap();
        (cs.is_some(), std::fs::read_to_string(&path).unwrap())
    }

    #[test]
    fn streaming_xxh3_matches_one_shot() {
        use xxhash_rust::xxh3::Xxh3;
        let data = b"line one\nline two\nline three\n";
        let mut h = Xxh3::new();
        h.update(&data[..9]);
        h.update(&data[9..]);
        assert_eq!(h.digest(), crate::hash::full_hash_bytes64(data));
        assert_eq!(
            format!("{:04x}", (h.digest() >> 48) as u16),
            crate::hash::compute_file_hash(std::str::from_utf8(data).unwrap())
        );
    }

    #[test]
    fn classify_swap_single_line() {
        let (edits, _, _, _) = parse_patch("SWAP 5:\n+replaced");
        let op = classify_stream_op(&edits).unwrap();
        assert!(matches!(
            op,
            super::StreamOp::Swap {
                start: 5,
                end: 5,
                ..
            }
        ));
    }

    #[test]
    fn classify_delete_range_and_insert() {
        let (edits, _, _, _) = parse_patch("DEL 2..4");
        assert!(matches!(
            classify_stream_op(&edits).unwrap(),
            super::StreamOp::Delete {
                start: 2,
                end: 4,
                ..
            }
        ));
        let (edits, _, _, _) = parse_patch("INS.POST 3:\n+new");
        assert!(matches!(
            classify_stream_op(&edits).unwrap(),
            super::StreamOp::InsertAfter { line: 3, .. }
        ));
    }

    #[test]
    fn classify_rejects_multi_op_and_unequal_swap() {
        let (edits, _, _, _) = parse_patch("SWAP 2:\n+a\nSWAP 5:\n+b");
        assert!(classify_stream_op(&edits).is_none());
        // 2 replacements for 1 deleted line: not 1-for-1.
        let (edits, _, _, _) = parse_patch("SWAP 2:\n+a\n+b");
        assert!(classify_stream_op(&edits).is_none());
    }

    #[test]
    fn stream_swap_large_file() {
        let content = big_content(150);
        let h100 = hh("line 100", 100);
        let patch_text = format!("SWAP 100:{h100}:\n+replaced 100");
        let (after, path, _dir, cs) = stream_patch(&content, &patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[99], "replaced 100");
        assert_eq!(lines[0], "line 1");
        assert_eq!(lines[149], "line 150");
        assert!(after.ends_with('\n'));
        // The file hash the fast path reported must agree with a fresh
        // read of the file on disk, or the next patch's anchor check fails.
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 100);
        assert_eq!(cs.modified[0].content, "replaced 100");
    }

    #[test]
    fn stream_delete_and_insert_large_file() {
        let content = big_content(150);
        let h10 = hh("line 10", 10);
        let h12 = hh("line 12", 12);
        let patch_text = format!("DEL 10:{h10}..12:{h12}");
        let (after, _, _dir, cs) = stream_patch(&content, &patch_text, false, false, false);
        assert_eq!(after.lines().count(), 147);
        assert_eq!(cs.deleted, vec![10, 11, 12]);
        assert!(!after.contains("line 10\n"));
        let h50 = hh("line 50", 50);
        let patch_text = format!("INS.POST 50:{h50}:\n+inserted");
        let (after, _, _dir, cs) = stream_patch(&content, &patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 151);
        assert_eq!(lines[50], "inserted");
        assert_eq!(lines[51], "line 51");
        assert_eq!(cs.inserted.len(), 1);
        assert_eq!(cs.inserted[0].line, 51);
    }

    #[test]
    fn stream_run_level_output_matches_read() {
        // End-to-end through patch::run: the OK header hash must equal
        // the hash a fresh `read` reports for the patched file.
        let content = big_content(150);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: "SWAP 100:\n+replaced 100".to_string(),
            dry_run: false,
            safe: false,
            json: false,
            verbose: false,
            emit_anchors: false,
            strict: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mode = crate::context::output_mode_for(&crate::cli::Commands::Patch(cmd.clone()));
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, mode);
        crate::commands::patch::run(&mut ctx, cmd).unwrap();
        let out = String::from_utf8(stdout).unwrap();
        assert!(out.starts_with("OK "), "{out}");
        assert!(out.contains("~100:"), "{out}");
        let fc = FileContent::load(&path).unwrap();
        assert!(
            out.contains(&format!("#{}", fc.hash)),
            "{out} vs {}",
            fc.hash
        );
    }

    #[test]
    fn stream_swap_v2_anchor() {
        let content = big_content(150);
        let h100 = hh16("line 100", 100);
        let patch_text = format!("SWAP 100:{h100}:\n+replaced 100");
        let (after, _, _dir, cs) = stream_patch(&content, &patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[99], "replaced 100");
        assert_eq!(cs.modified.len(), 1);
    }

    #[test]
    fn stream_v2_wrong_hash_falls_back_without_writing() {
        let content = big_content(150);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let real = crate::hash::short_hash_value16_indexed("line 100", 100);
        let wrong = crate::hash::format_short_hash16(real ^ 0x5555);
        let patch_text = format!("SWAP 100:{wrong}:\n+replaced");
        let (edits, _, _, _) = parse_patch(&patch_text);
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text,
            dry_run: false,
            safe: false,
            json: false,
            verbose: false,
            emit_anchors: false,
            strict: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let cs = try_stream_patch(&mut ctx, &cmd, &fc, &edits, false).unwrap();
        assert!(cs.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn stream_falls_back_for_verbose_emit_anchors_dry_run_and_crlf() {
        let content = big_content(150);
        let (took, after) = try_stream_on(&content, "SWAP 100:\n+x", false, true, false);
        assert!(!took, "verbose must fall back");
        assert_eq!(after, content);
        let (took, after) = try_stream_on(&content, "SWAP 100:\n+x", false, false, true);
        assert!(!took, "emit-anchors must fall back");
        assert_eq!(after, content);
        let (took, after) = try_stream_on(&content, "SWAP 100:\n+x", true, false, false);
        assert!(!took, "dry-run must fall back");
        assert_eq!(after, content);
        let crlf = content.replace('\n', "\r\n");
        let (took, after) = try_stream_on(&crlf, "SWAP 100:\n+x", false, false, false);
        assert!(!took, "CRLF must fall back");
        assert_eq!(after, crlf);
    }

    #[test]
    fn stream_hash_mismatch_falls_back_without_writing() {
        let content = big_content(150);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        // Wrong hash for line 100, computed to be certainly different
        // from the real one: the fast path must decline and leave the
        // file untouched (the normal path then owns stale/fuzzy handling).
        let real = crate::hash::short_hash_value_indexed("line 100", 100);
        let wrong = crate::hash::format_short_hash(real ^ 0x55);
        let patch_text = format!("SWAP 100:{wrong}:\n+replaced");
        let (edits, _, _, _) = parse_patch(&patch_text);
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text,
            dry_run: false,
            safe: false,
            json: false,
            verbose: false,
            emit_anchors: false,
            strict: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let cs = try_stream_patch(&mut ctx, &cmd, &fc, &edits, false).unwrap();
        assert!(cs.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn stream_small_file_falls_back() {
        let content = big_content(10);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let (edits, _, _, _) = parse_patch("SWAP 5:\n+replaced");
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: "SWAP 5:\n+replaced".to_string(),
            dry_run: false,
            safe: false,
            json: false,
            verbose: false,
            emit_anchors: false,
            strict: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let cs = try_stream_patch(&mut ctx, &cmd, &fc, &edits, false).unwrap();
        assert!(cs.is_none());
    }
}
