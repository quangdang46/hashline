//! Streaming patch fast-path (issue #132).
//!
//! The normal patch path clones the whole file into a `Vec<String>`,
//! hashes every line that carries an anchor, joins the result back into
//! one `String`, and writes it — several O(file) passes with O(file)
//! allocation, for what is usually a few small edits. `sed -i` rewrites
//! the file too, but it streams: the gap between hashline (~111 ms for a
//! 1-line patch on 100k lines) and `sed` (~65 ms) is mostly those extra
//! passes, not the write itself.
//!
//! This module streams the common case instead: a batch of simple
//! operations (1-for-1 `SWAP`s, contiguous `DEL` ranges, `INS` at one
//! anchor each) on a large LF file is copied line-by-line from the
//! loaded text straight into an atomic temp file in a single pass,
//! hashing only the anchor line(s) it validates and the
//! replacement/inserted lines it emits. The result file hash is
//! accumulated incrementally with a streaming xxh3 and verified by
//! re-hashing the written file — no whole-file `String` is ever
//! materialised. All targets refer to the pre-edit file, so ops are
//! sorted into file order first and applied at their original lines.
//!
//! Eligibility is deliberately narrow and every doubt falls back to the
//! normal path (`None`): block ops, `CUT`/`PUT`, overlapping ranges,
//! inserts anchored inside a swapped/deleted range, CRLF/CR/BOM/mixed
//! endings, small files, dry-run, `--verbose` (which dumps the full
//! file), `--emit-anchors` (which needs a full-file anchor listing),
//! and any anchor hash that does not match exactly at the stated line
//! (the normal path owns fuzzy relocation and stale-anchor errors). A
//! fast-path write is always atomic (temp file + fsync + rename), even
//! when `--safe` was not passed — strictly safer than the direct
//! truncate+write the normal path uses by default, and the rename
//! itself is O(1).
//!
//! The reported changeset reproduces the normal path's classification
//! exactly for accepted batches: ops with no untouched original line
//! between them form one segment, and inside a segment deleted lines
//! pair with inserted lines front-to-front (a delete run immediately
//! followed by an insert run is a rewrite, so those lines report as
//! `modified`). One documented divergence remains, shared with the
//! single-op path: when inserted content is byte-identical to a nearby
//! deleted line, the normal path's LCS diff may align them as equal
//! and report fewer changes, while this path reports the delete +
//! insert it was asked for. The file bytes are identical either way.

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

    /// Sort key: (target line, phase). At one line, inserts before the
    /// line come first, then the range op starting there, then inserts
    /// after it; `BOF` sorts first, `EOF` last. Ops are sorted by this
    /// key before streaming, so the patch may list them in any order.
    fn sort_key(&self) -> (usize, u8) {
        match self {
            StreamOp::Swap { start, .. } | StreamOp::Delete { start, .. } => (*start, 1),
            StreamOp::InsertAfter { line, .. } => (*line, 2),
            StreamOp::InsertBefore { line, .. } => (*line, 0),
            StreamOp::InsertBof { .. } => (0, 0),
            StreamOp::InsertEof { .. } => (usize::MAX, 0),
        }
    }

    /// First gap-boundary the op touches. Gap `g` sits after original
    /// line `g` (gap 0 is the start of the file).
    fn first_boundary(&self) -> usize {
        match self {
            StreamOp::Swap { start, .. } | StreamOp::Delete { start, .. } => start - 1,
            StreamOp::InsertAfter { line, .. } => *line,
            StreamOp::InsertBefore { line, .. } => line - 1,
            StreamOp::InsertBof { .. } => 0,
            StreamOp::InsertEof { .. } => usize::MAX,
        }
    }

    /// Last gap-boundary the op touches.
    fn last_boundary(&self, total: usize) -> usize {
        match self {
            StreamOp::Swap { end, .. } | StreamOp::Delete { end, .. } => *end,
            StreamOp::InsertAfter { line, .. } => *line,
            StreamOp::InsertBefore { line, .. } => line - 1,
            StreamOp::InsertBof { .. } => 0,
            StreamOp::InsertEof { .. } => total,
        }
    }

    /// Range `[start, end]` for `Swap`/`Delete`, else `None`.
    fn range(&self) -> Option<(usize, usize)> {
        match self {
            StreamOp::Swap { start, end, .. } | StreamOp::Delete { start, end, .. } => {
                Some((*start, *end))
            }
            _ => None,
        }
    }

    /// Anchor line an insert attaches to, else `None`.
    fn insert_anchor(&self) -> Option<usize> {
        match self {
            StreamOp::InsertAfter { line, .. } | StreamOp::InsertBefore { line, .. } => Some(*line),
            _ => None,
        }
    }

    /// Pre-edit line where this op's new content starts: `BOF` → 1,
    /// `Before(L)` → L, `After(L)` → L + 1, range → start, `EOF` →
    /// `total` + 1.
    fn pre_start(&self, total: usize) -> usize {
        match self {
            StreamOp::Swap { start, .. } | StreamOp::Delete { start, .. } => *start,
            StreamOp::InsertAfter { line, .. } => line + 1,
            StreamOp::InsertBefore { line, .. } => *line,
            StreamOp::InsertBof { .. } => 1,
            StreamOp::InsertEof { .. } => total + 1,
        }
    }

    /// Inserted contents in new-file order, or `&[]` for pure deletes.
    fn inserted_texts(&self) -> &[String] {
        match self {
            StreamOp::Swap { replacement, .. } => replacement,
            StreamOp::InsertAfter { texts, .. }
            | StreamOp::InsertBefore { texts, .. }
            | StreamOp::InsertBof { texts }
            | StreamOp::InsertEof { texts } => texts,
            StreamOp::Delete { .. } => &[],
        }
    }
}

fn edit_line_num(e: &Edit) -> usize {
    match e {
        Edit::Insert { line_num, .. }
        | Edit::Delete { line_num, .. }
        | Edit::Block { line_num, .. }
        | Edit::Cut { line_num, .. }
        | Edit::Paste { line_num, .. } => *line_num,
    }
}

/// Recognise a batch of simple operations in `edits`, or `None` to fall
/// back to the normal path. Edits are grouped by patch-text line number
/// (one high-level operation per line), each group classified on its
/// own, then the ops are sorted into file order — the patch may list
/// them in any order, since every target refers to the pre-edit file.
/// Overlapping ranges, and inserts anchored inside a swapped/deleted
/// range, are rejected: the normal path owns those cases.
fn classify_stream_ops(edits: &[Edit]) -> Option<Vec<StreamOp>> {
    if edits.is_empty() {
        return None;
    }
    let mut groups: Vec<Vec<&Edit>> = Vec::new();
    let mut group_lines: Vec<usize> = Vec::new();
    for e in edits {
        let n = edit_line_num(e);
        match group_lines.iter().position(|g| *g == n) {
            Some(i) => groups[i].push(e),
            None => {
                group_lines.push(n);
                groups.push(vec![e]);
            }
        }
    }
    let mut ops = Vec::with_capacity(groups.len());
    for g in &groups {
        ops.push(classify_group(g)?);
    }
    ops.sort_by_key(|op| op.sort_key());
    let mut ranges: Vec<(usize, usize)> = ops.iter().filter_map(|op| op.range()).collect();
    ranges.sort_unstable();
    for w in ranges.windows(2) {
        if w[1].0 <= w[0].1 {
            return None;
        }
    }
    for op in &ops {
        if let Some(anchor) = op.insert_anchor() {
            if ranges.iter().any(|(s, e)| anchor >= *s && anchor <= *e) {
                return None;
            }
        }
    }
    Some(ops)
}

/// Classify one high-level operation (all edits sharing one patch-text
/// `line_num`) into a [`StreamOp`], or `None` to fall back to the
/// normal path. A `SWAP` lowers to replacement `Insert`s plus one
/// `Delete` per consumed line; a `DEL` range to `Delete`s only; an
/// `INS` to `Insert`s only — anything else (blocks, `CUT`/`PUT`) is
/// not streamable here.
fn classify_group(edits: &[&Edit]) -> Option<StreamOp> {
    let mut inserts: Vec<&Edit> = Vec::new();
    let mut deletes: Vec<&Edit> = Vec::new();
    for e in edits.iter().copied() {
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

/// Stream `ops` into an atomic temp file and verify the result by
/// re-hashing what landed on disk. Returns `(file_hash, new_line_count)`.
/// Ops are pre-sorted into file order; the single pass applies each one
/// at its pre-edit line (`BOF` first, `EOF` last).
fn stream_write(
    path: &Path,
    fc: &FileContent,
    ops: &[StreamOp],
    lines: &[&str],
    total: usize,
    trailing_after: bool,
) -> Result<(String, usize), HashlineError> {
    let new_count = ops.iter().fold(total, |n, op| op.new_line_count(n));
    let digest: Cell<u64> = Cell::new(0);
    crate::commands::common::atomic_write_with_check(
        path,
        |file| {
            let mut em = Emitter {
                out: std::io::BufWriter::with_capacity(64 * 1024, file),
                hasher: Xxh3::new(),
                first: true,
            };
            let mut op_idx = 0usize;
            let mut skip_until = 0usize; // lines below this were consumed by a range op
            // Inserts at the start of the file.
            while let Some(StreamOp::InsertBof { texts }) = ops.get(op_idx) {
                for text in texts {
                    em.emit(text)?;
                }
                op_idx += 1;
            }
            for line_no in 1..=total {
                if line_no < skip_until {
                    continue;
                }
                // Inserts before this line.
                while let Some(StreamOp::InsertBefore { line, texts, .. }) = ops.get(op_idx) {
                    if *line != line_no {
                        break;
                    }
                    for text in texts {
                        em.emit(text)?;
                    }
                    op_idx += 1;
                }
                // A range op starting here replaces or deletes the line(s).
                if let Some(op) = ops.get(op_idx) {
                    if let Some((start, end)) = op.range() {
                        if start == line_no {
                            if let StreamOp::Swap { replacement, .. } = op {
                                for text in replacement {
                                    em.emit(text)?;
                                }
                            }
                            skip_until = end + 1;
                            op_idx += 1;
                            continue;
                        }
                    }
                }
                em.emit(lines[line_no - 1])?;
                // Inserts after this line.
                while let Some(StreamOp::InsertAfter { line, texts, .. }) = ops.get(op_idx) {
                    if *line != line_no {
                        break;
                    }
                    for text in texts {
                        em.emit(text)?;
                    }
                    op_idx += 1;
                }
            }
            // Inserts at the end of the file.
            while let Some(StreamOp::InsertEof { texts }) = ops.get(op_idx) {
                for text in texts {
                    em.emit(text)?;
                }
                op_idx += 1;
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

/// Append one op's deleted lines (pre-edit numbers, in order) and
/// inserted contents (new-file order) to a segment's accumulators.
fn collect_op<'a>(op: &'a StreamOp, deleted: &mut Vec<usize>, inserted: &mut Vec<&'a String>) {
    if let Some((start, end)) = op.range() {
        deleted.extend(start..=end);
    }
    inserted.extend(op.inserted_texts());
}

fn changeset_for(ops: &[StreamOp], file_hash: String, new_count: usize, total: usize) -> ChangeSet {
    // Group ops into segments: maximal runs with no untouched original
    // line between them. Inside a segment the diff the normal path
    // computes pairs deleted lines with inserted lines front-to-front
    // (a delete run immediately followed by an insert run is a rewrite),
    // so reproduce that pairing here instead of reporting every delete
    // and insert separately — otherwise `DEL 10..12` + `INS.PRE 13`
    // would report deleted [10, 11, 12] + inserted, where the normal
    // path reports modified + deleted [12].
    let mut modified = Vec::new();
    let mut inserted = Vec::new();
    let mut deleted = Vec::new();
    let mut delta: isize = 0; // new - old line count from earlier segments
    let mut i = 0usize;
    while i < ops.len() {
        let seg_pre_start = ops[i].pre_start(total);
        let mut seg_deleted: Vec<usize> = Vec::new();
        let mut seg_inserted: Vec<&String> = Vec::new();
        let mut seg_last = ops[i].last_boundary(total);
        collect_op(&ops[i], &mut seg_deleted, &mut seg_inserted);
        let mut j = i + 1;
        while j < ops.len() && ops[j].first_boundary() <= seg_last {
            collect_op(&ops[j], &mut seg_deleted, &mut seg_inserted);
            seg_last = seg_last.max(ops[j].last_boundary(total));
            j += 1;
        }
        let seg_post_start = (seg_pre_start as isize + delta) as usize;
        let paired = seg_deleted.len().min(seg_inserted.len());
        for (k, text) in seg_inserted.iter().enumerate() {
            let row = changed_line(seg_post_start + k, text);
            if k < paired {
                modified.push(row);
            } else {
                inserted.push(row);
            }
        }
        let deleted_len = seg_deleted.len();
        let inserted_len = seg_inserted.len();
        deleted.extend(seg_deleted.into_iter().skip(paired));
        delta += inserted_len as isize - deleted_len as isize;
        i = j;
    }
    ChangeSet {
        edits_applied: ops.len(),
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
    let Some(ops) = classify_stream_ops(edits) else {
        return Ok(None);
    };
    for op in &ops {
        if !op_in_range(op, total) || !anchor_hashes_match(&lines, op) {
            return Ok(None);
        }
    }
    let new_count = ops.iter().fold(total, |n, op| op.new_line_count(n));
    let trailing_after = crate::commands::patch::effective_trailing_newline(
        edits,
        total,
        fc.trailing_newline,
        new_count > 0,
    );
    let (file_hash, new_count) = stream_write(&cmd.file, fc, &ops, &lines, total, trailing_after)?;
    #[cfg(test)]
    STREAM_PATCH_TAKEN.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(Some(changeset_for(&ops, file_hash, new_count, total)))
}

#[cfg(test)]
mod tests {
    use super::{classify_stream_ops, try_stream_patch};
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
            lock: false,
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
            lock: false,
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
        let ops = classify_stream_ops(&edits).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(
            ops[0],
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
        let ops = classify_stream_ops(&edits).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(
            ops[0],
            super::StreamOp::Delete {
                start: 2,
                end: 4,
                ..
            }
        ));
        let (edits, _, _, _) = parse_patch("INS.POST 3:\n+new");
        let ops = classify_stream_ops(&edits).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(
            ops[0],
            super::StreamOp::InsertAfter { line: 3, .. }
        ));
    }

    #[test]
    fn classify_accepts_multi_op_and_rejects_unequal_swap() {
        let (edits, _, _, _) = parse_patch("SWAP 2:\n+a\nSWAP 5:\n+b");
        let ops = classify_stream_ops(&edits).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(matches!(ops[0], super::StreamOp::Swap { start: 2, .. }));
        assert!(matches!(ops[1], super::StreamOp::Swap { start: 5, .. }));
        // 2 replacements for 1 deleted line: not 1-for-1.
        let (edits, _, _, _) = parse_patch("SWAP 2:\n+a\n+b");
        assert!(classify_stream_ops(&edits).is_none());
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
            lock: false,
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
            lock: false,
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
            lock: false,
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
            lock: false,
            input_format: crate::cli::InputFormat::Text,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, OutputMode::Compact);
        let cs = try_stream_patch(&mut ctx, &cmd, &fc, &edits, false).unwrap();
        assert!(cs.is_none());
    }
    #[test]
    fn stream_multi_op_two_swaps() {
        let content = big_content(150);
        let patch_text = "SWAP 20:\n+twenty\nSWAP 100:\n+hundred";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[19], "twenty");
        assert_eq!(lines[99], "hundred");
        assert_eq!(cs.edits_applied, 2);
        assert_eq!(cs.modified.len(), 2);
        assert_eq!(cs.modified[0].line, 20);
        assert_eq!(cs.modified[0].content, "twenty");
        assert_eq!(cs.modified[1].line, 100);
        assert_eq!(cs.modified[1].content, "hundred");
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
    }

    #[test]
    fn stream_multi_op_mixed_swap_delete_insert() {
        let content = big_content(150);
        let patch_text = "SWAP 10:\n+ten\nDEL 50..52\nINS.POST 100:\n+after100";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[9], "ten");
        // InsertAfter(100) lands at post line 100 - 3 (deleted) + 1.
        assert_eq!(lines[97], "after100");
        assert_eq!(lines[98], "line 101");
        assert_eq!(cs.edits_applied, 3);
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 10);
        assert_eq!(cs.deleted, vec![50, 51, 52]);
        assert_eq!(cs.inserted.len(), 1);
        assert_eq!(cs.inserted[0].line, 98);
        assert_eq!(cs.inserted[0].content, "after100");
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
    }

    #[test]
    fn stream_multi_op_delete_then_insert_pairs_as_modified() {
        // The normal path's diff pairs a delete run immediately followed
        // by an insert run as a rewrite; the stream path must report the
        // same rows: 2 modified + deleted [12], not deleted [10..12] +
        // 2 inserted.
        let content = big_content(150);
        let patch_text = "DEL 10..12\nINS.PRE 13:\n+new-a\n+new-b";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 149);
        assert_eq!(lines[9], "new-a");
        assert_eq!(lines[10], "new-b");
        assert_eq!(lines[11], "line 13");
        assert_eq!(cs.edits_applied, 2);
        assert_eq!(cs.modified.len(), 2);
        assert_eq!(cs.modified[0].line, 10);
        assert_eq!(cs.modified[0].content, "new-a");
        assert_eq!(cs.modified[1].line, 11);
        assert_eq!(cs.modified[1].content, "new-b");
        assert!(cs.inserted.is_empty());
        assert_eq!(cs.deleted, vec![12]);
    }

    #[test]
    fn stream_multi_op_insert_after_delete_pairs_as_modified() {
        let content = big_content(150);
        let patch_text = "INS.POST 9:\n+new-x\nDEL 10..12";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[9], "new-x");
        assert_eq!(lines[10], "line 13");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 10);
        assert_eq!(cs.modified[0].content, "new-x");
        assert!(cs.inserted.is_empty());
        assert_eq!(cs.deleted, vec![11, 12]);
    }

    #[test]
    fn stream_multi_op_out_of_order_patch() {
        // Ops listed bottom-up still stream, in file order.
        let content = big_content(150);
        let patch_text = "SWAP 100:\n+hundred\nSWAP 20:\n+twenty";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines[19], "twenty");
        assert_eq!(lines[99], "hundred");
        assert_eq!(cs.modified[0].line, 20);
        assert_eq!(cs.modified[1].line, 100);
    }

    #[test]
    fn stream_multi_op_bof_eof() {
        let content = big_content(150);
        let patch_text = "INS.HEAD:\n+first\nSWAP 75:\n+middle\nINS.TAIL:\n+last";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 152);
        assert_eq!(lines[0], "first");
        assert_eq!(lines[75], "middle");
        assert_eq!(lines[151], "last");
        assert_eq!(cs.edits_applied, 3);
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 76);
        assert_eq!(cs.inserted.len(), 2);
        assert_eq!(cs.inserted[0].line, 1);
        assert_eq!(cs.inserted[1].line, 152);
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
    }

    #[test]
    fn stream_multi_op_overlap_falls_back() {
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "SWAP 10..11:\n+a\n+b\nDEL 11..12",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_multi_op_anchor_mismatch_falls_back() {
        let content = big_content(150);
        let real = crate::hash::short_hash_value16_indexed("line 100", 100);
        let wrong = crate::hash::format_short_hash16(real ^ 0x5555);
        let patch_text = format!("SWAP 20:\n+twenty\nSWAP 100:{wrong}:\n+hundred");
        let (taken, after) = try_stream_on(&content, &patch_text, false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_multi_op_insert_inside_range_falls_back() {
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "SWAP 50..52:\n+a\n+b\n+c\nINS.PRE 51:\n+inside",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }
}
