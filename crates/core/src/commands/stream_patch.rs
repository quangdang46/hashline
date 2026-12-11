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
//! operations — `SWAP`s (any length: the replacement may grow or shrink
//! the file), contiguous `DEL` ranges, `INS` at one anchor each, even
//! inserts anchored inside a swapped/deleted range — plus block
//! operations (`SWAP.BLK` / `DEL.BLK` / `INS.BLK.*`) whose span
//! resolves unambiguously, and `CUT`/`PUT` moves that pass the
//! changeset-parity gates — on a large file is copied line-by-line from
//! the loaded text straight into an atomic temp file in a single pass,
//! hashing only the anchor line(s) it validates and the
//! replacement/inserted lines it emits. The result file hash is
//! accumulated incrementally with a streaming xxh3 and verified by
//! re-hashing the written file — no whole-file `String` is ever
//! materialised. All targets refer to the pre-edit file, so ops are
//! sorted into file order first and applied at their original lines.
//!
//! Inserts follow the normal path's gap model: gap `g` sits after
//! original line `g`, every insert lands in its gap in patch order, and
//! a `SWAP`'s replacement occupies the content slot of its first
//! removed line — so `INS.PRE N` lands before a `SWAP N` replacement,
//! `INS.POST N` after it, and an insert anchored inside a range lands
//! right after the replacement (or at the deletion point for a pure
//! delete), ordered by gap then patch order within a gap.
//!
//! Eligibility is deliberately narrow and every doubt falls back to the
//! normal path (`None`): `CUT`/`PUT` moves the parity gates reject (a
//! paste inside its own cut, a cut longer than the run of lines it
//! jumps over, pasted lines that occur anywhere else in the file or in
//! another op's inserted text, a missing register, a paste before its
//! cut), block ops whose span cannot be
//! resolved (or that overlap another op's span, or that an insert
//! anchors inside of), overlapping ranges, a `DEL.BLK` whose trailing
//! blank is covered by a `Delete`, `SWAP`, or deleting block op that
//! comes later in patch order (a covering `CUT`, an earlier covering
//! delete, or an `INS.BLK` span streams with the span left
//! unextended — see [`resolve_block_spans`]), small files (below
//! `STREAM_PATCH_MIN_LINES` visible lines — the floor is a pure
//! performance heuristic: on a tiny file the fast path's fixed costs
//! outrun the clone it saves), and any anchor hash that does not match
//! exactly at the stated line (the normal path owns fuzzy relocation
//! and stale-anchor errors). Everything else streams — including
//! CRLF/CR/BOM/mixed endings (the writer emits the file's dominant
//! ending and re-attaches the BOM; the reported hash is over the
//! normalized text, exactly like a fresh `read`), dry-run (streamed
//! into a buffer and diffed, nothing written), `--verbose` (the
//! renderer re-loads the just-written file for the dump), and
//! `--emit-anchors` (the writer collects the fresh anchor listing as
//! it emits). A fast-path write is always atomic (temp file + fsync +
//! rename), even when `--safe` was not passed — strictly safer than
//! the direct truncate+write the normal path uses by default, and the
//! rename itself is O(1).
//!
//! Block ops are lowered to the same `StreamOp`s as line ops once their
//! span is known: a `SWAP.BLK` becomes a range replacement (any number
//! of payload lines), a `DEL.BLK` a range delete that also consumes the
//! trailing blank line exactly like the normal path, and
//! `INS.BLK.POST`/`INS.BLK.PRE` inserts after/before the span. The
//! span is resolved with the canonical `builtin_resolver` on the
//! pre-edit snapshot, the block anchor's hash is verified at its line
//! before resolving, and a `SWAP.BLK` payload gets the same
//! boundary-echo repair (and warnings) the normal path applies. Span
//! resolution needs owned `LineEntry`s, so block patches pay one extra
//! O(file) clone pass (`lines_without_hashes`, no hashing) — only when
//! block ops are present; the whole-file hash pass and the join are
//! still avoided. Line `SWAP`s get the same boundary-echo repair the
//! normal path applies, via the lines-based variants in `apply`, which
//! share one core with the entries-based ones, so the decision is
//! identical by construction.
//!
//! Cancellation and progress (issue #133): the streaming write loop
//! checks for a client cancellation every 4096 lines (see
//! `crate::cancel`) and reports progress when the MCP caller supplied
//! a `progressToken`. Aborting mid-write is safe — the write is atomic
//! and the temp file is discarded, so the original file is untouched.
//!
//! The reported changeset reproduces the normal path's classification
//! exactly for accepted batches: ops with no untouched original line
//! between them form one segment, and inside a segment deleted lines
//! pair with inserted lines front-to-front (a delete run immediately
//! followed by an insert run is a rewrite, so those lines report as
//! `modified`). The per-category cap (`MAX_REPORTED_CHANGES`, 1000)
//! matches the normal path's, including the truncation warning. One
//! documented divergence remains, shared with the single-op path: when
//! inserted content is byte-identical to a nearby deleted line, the
//! normal path's LCS diff may align them as equal and report fewer
//! changes, while this path reports the delete + insert it was asked
//! for. The file bytes are identical either way. `CUT`/`PUT` moves do
//! not share this divergence: the parity gates in
//! [`classify_stream_ops`] fall back whenever the pasted lines occur
//! anywhere else in the file or in another op's inserted text, so a
//! streamed move's changeset is the LCS's — a move the LCS would
//! attribute differently never streams. Block swaps hit this
//! more often than line swaps — a replacement function usually restates
//! the `fn … {` header and the `}` closer, which the LCS aligns as
//! unchanged while this path pairs them front-to-front as `modified` —
//! so block-swap changesets are pinned to the segment model here, not
//! to the LCS rows.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

use xxhash_rust::xxh3::Xxh3;

use crate::apply::{detect_boundary_issues_lines, repair_boundary_echo_lines};
use crate::cli::PatchCmd;
use crate::context::{CommandContext, OutputMode};
use crate::document::{FileContent, LineEntry};
use crate::error::HashlineError;
use crate::hash::{AnchorHash, format_short_hash16, short_hash_value16_indexed};
use crate::types::{Anchor, BlockMode, ChangeSet, ChangedLine, Cursor, Edit, InsertMode};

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
    /// Replace lines `start..=end` with `replacement`. Line swaps are
    /// 1-for-1 by classification; block swaps may replace a span with
    /// any number of lines, so the count is a real delta, not an
    /// invariant of this variant.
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
            StreamOp::Swap {
                start,
                end,
                replacement,
                ..
            } => total - (end - start + 1) + replacement.len(),
            StreamOp::Delete { start, end, .. } => total - (end - start + 1),
            StreamOp::InsertAfter { texts, .. }
            | StreamOp::InsertBefore { texts, .. }
            | StreamOp::InsertBof { texts }
            | StreamOp::InsertEof { texts } => total + texts.len(),
        }
    }

    /// Sort key: (gap, phase). Gap `g` sits after original line `g`
    /// (gap 0 is the start of the file, gap `total` the end). Inserts
    /// sort by their gap with phase 0, so inserts sharing a gap keep
    /// patch order (Rust's sort is stable) — exactly the normal path's
    /// rebuild, which appends each gap's payloads in patch order. A
    /// range op starting at line `s` sorts at gap `s - 1` with phase 1,
    /// after the inserts that land before it and before the inserts
    /// that land inside or after it. `BOF` is gap 0, `EOF` gap `total`.
    /// Ops are sorted by this key before streaming, so the patch may
    /// list them in any order — every target refers to the pre-edit
    /// file, and the gap model is exactly the normal path's rebuild
    /// order. (`saturating_sub` only guards the pre-validation sort:
    /// a 0 line is rejected by `op_in_range` before anything streams.)
    fn sort_key(&self, total: usize) -> (usize, u8) {
        match self {
            StreamOp::Swap { start, .. } | StreamOp::Delete { start, .. } => {
                (start.saturating_sub(1), 1)
            }
            StreamOp::InsertAfter { line, .. } => (*line, 0),
            StreamOp::InsertBefore { line, .. } => (line.saturating_sub(1), 0),
            StreamOp::InsertBof { .. } => (0, 0),
            StreamOp::InsertEof { .. } => (total, 0),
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

/// Context for resolving block edits in the streaming classifier.
/// Built only when the patch carries block ops: `entries` is one
/// `lines_without_hashes()` pass (a clone, no hashing) over the file,
/// because `resolve_span` reads owned `LineEntry`s. `lines` are the
/// borrowed `fc.lines()` slices used for anchor-hash validation and
/// the trailing-blank probe.
struct BlockCtx<'a> {
    entries: &'a [LineEntry],
    lines: &'a [&'a str],
    total: usize,
    path: &'a Path,
}

/// True when a group is exactly one deferred block edit. A group
/// mixing a block edit with anything else cannot come from the parser
/// (one `Edit::Block` per op) and is unclassifiable.
fn block_group<'a>(g: &'a [&'a Edit]) -> Option<&'a Edit> {
    match g {
        [e @ Edit::Block { .. }] => Some(e),
        _ => None,
    }
}

/// Resolve every block edit's span up front and decide the `DEL.BLK`
/// trailing-blank consumption, or `None` to fall back. Returns the
/// final 1-based inclusive span per group (`None` for non-block groups).
///
/// Anchor hashes are validated at the anchor line first (a mismatch
/// falls back so the normal path can raise its `StaleAnchor`); spans
/// are resolved on the pre-edit snapshot with the canonical resolver
/// and clamped to real lines. A `DEL.BLK` also consumes the blank line
/// after the span, exactly like the normal path — unless another op
/// already deletes that line, in which case the consume is skipped
/// and the span is left unextended: the normal path skips the consume
/// when the covering op comes first in patch order (already-deleted)
/// and errors when it comes second, so a covering `Delete` (or a
/// `SWAP`'s delete rows) that comes after the block op still falls
/// back to let the normal path raise the error, while a `CUT`
/// covering the blank never errors (it skips already-deleted members)
/// and an `INS.BLK` span never deletes anything, so neither forces a
/// fallback. A deleting block span (`SWAP.BLK`/`DEL.BLK`) covering
/// the blank always overlaps this span — a block span cannot start on
/// the blank line itself — so the overlap check rejects the patch
/// either way and the fallback is kept here.
fn resolve_block_spans(
    groups: &[Vec<&Edit>],
    ctx: &BlockCtx,
) -> Option<Vec<Option<(usize, usize)>>> {
    let mut spans: Vec<Option<(usize, usize)>> = vec![None; groups.len()];
    // Cached brace scan shared by every block op in the patch.
    let span_resolver = crate::builtin_resolver::SpanResolver::new(ctx.entries, ctx.path);
    for (gi, g) in groups.iter().enumerate() {
        let Some(Edit::Block {
            anchor,
            expected_hash,
            ..
        }) = block_group(g)
        else {
            continue;
        };
        let line = anchor.line;
        if line < 1 || line > ctx.total {
            return None;
        }
        if let Some(expected) = expected_hash {
            let actual = short_hash_value16_indexed(ctx.lines[line - 1], line);
            if !expected.matches(actual) {
                return None;
            }
        }
        let (s, e) = span_resolver.resolve(line - 1)?;
        let start = s + 1;
        let end = (e + 1).min(ctx.total);
        if start > end || start > ctx.total {
            return None;
        }
        spans[gi] = Some((start, end));
    }
    for (gi, g) in groups.iter().enumerate() {
        let Some((start, end)) = spans[gi] else {
            continue;
        };
        let Some(Edit::Block { mode, payloads, .. }) = block_group(g) else {
            continue;
        };
        if mode.is_none() && payloads.is_empty() {
            let blank = end + 1;
            if blank <= ctx.total && ctx.lines[blank - 1].trim().is_empty() {
                // Whether another op deletes the trailing blank, and
                // whether that forces a fallback (see the doc comment
                // above). A `Delete` — or a `SWAP`'s delete rows —
                // covering the blank only forces a fallback when it
                // comes after this `DEL.BLK` in patch order; a `CUT`
                // covering the blank never does, and an `INS.BLK`
                // span is not coverage at all.
                let mut covered = false;
                for (hj, h) in groups.iter().enumerate() {
                    if hj == gi {
                        continue;
                    }
                    if let Some((s, e)) = spans[hj] {
                        if let Some(Edit::Block { mode: m2, .. }) = block_group(h) {
                            if m2.is_none() && blank >= s && blank <= e {
                                return None;
                            }
                        }
                    }
                    for e in h {
                        match e {
                            Edit::Delete { anchor, .. } if anchor.line == blank => {
                                if hj > gi {
                                    return None;
                                }
                                covered = true;
                            }
                            Edit::Cut { anchor, end, .. }
                                if blank >= anchor.line && blank <= end.line =>
                            {
                                covered = true;
                            }
                            _ => {}
                        }
                    }
                }
                if !covered {
                    spans[gi] = Some((start, blank));
                }
            }
        }
    }
    Some(spans)
}

/// Classify one deferred block edit into a `StreamOp` from its resolved
/// span, or `None` to fall back. The returned warnings are the
/// boundary-echo repair/detection notes the normal path emits for a
/// `SWAP.BLK`; the caller emits them only once the fast path is
/// committed, so a fallback never double-reports them.
fn classify_block_group(
    edit: &Edit,
    span: (usize, usize),
    entries: &[LineEntry],
) -> Option<(StreamOp, Vec<String>)> {
    let Edit::Block { payloads, mode, .. } = edit else {
        return None;
    };
    let (start, end) = span;
    let mut warnings = Vec::new();
    match mode {
        None if payloads.is_empty() => Some((
            StreamOp::Delete {
                start,
                end,
                expected_first: None,
                expected_last: None,
            },
            warnings,
        )),
        None => {
            // Same boundary-echo repair the normal path's `SWAP.BLK`
            // arm applies, on the same entries: the payload that lands
            // must be byte-identical, not just close.
            let mut effective = payloads.clone();
            if let Some((repaired, warning)) =
                crate::apply::repair_boundary_echo(&effective, start, end, entries)
            {
                warnings.push(warning);
                effective = repaired;
            } else {
                for issue in crate::apply::detect_boundary_issues(&effective, start, end, entries) {
                    warnings.push(issue);
                }
            }
            Some((
                StreamOp::Swap {
                    start,
                    end,
                    expected_first: None,
                    expected_last: None,
                    replacement: effective,
                },
                warnings,
            ))
        }
        Some(BlockMode::InsertAfter) => Some((
            StreamOp::InsertAfter {
                line: end,
                expected: None,
                texts: payloads.clone(),
            },
            warnings,
        )),
        Some(BlockMode::InsertBefore) => Some((
            StreamOp::InsertBefore {
                line: start,
                expected: None,
                texts: payloads.clone(),
            },
            warnings,
        )),
    }
}

/// One `CUT`'s capture: the original lines it cut, plus the range
/// they came from. The lines borrow the pre-edit snapshot (`lines`),
/// so a `PUT` always pastes the original text — even when an earlier
/// op already rewrote the range (the normal path captures from the
/// same snapshot; a `SWAP`ed line still pastes its original text).
struct CutCapture<'a> {
    texts: Vec<&'a str>,
    start: usize,
    end: usize,
}

/// Per-patch clipboard for `CUT`/`PUT`, threaded through
/// classification in patch order: a `PUT` reads exactly what an
/// earlier `CUT` in the same patch captured — never a later one,
/// never another patch's. A second `CUT` into the same register
/// overwrites the first, exactly like the normal path's clipboard.
#[derive(Default)]
struct CutClipboard<'a> {
    named: HashMap<&'a str, CutCapture<'a>>,
    anon: Option<CutCapture<'a>>,
}

/// One streamed `PUT`, kept for the changeset-parity gates that run
/// after every group is classified: the pasted lines, the gap they
/// land in, and the `CUT` they came from. `gap` is the gap index the
/// paste lands in (0 is the file head, `N - 1` for `PUT … <N`).
struct PutInfo<'a> {
    texts: Vec<&'a str>,
    gap: usize,
    cut_start: usize,
    cut_end: usize,
}

/// True when a group is exactly one `CUT` edit. A group mixing a
/// `CUT` with anything else cannot come from the parser (one op per
/// patch-text line) and is unclassifiable.
fn cut_group<'a>(g: &'a [&'a Edit]) -> Option<&'a Edit> {
    match g {
        [e @ Edit::Cut { .. }] => Some(e),
        _ => None,
    }
}

/// True when a group is exactly one `PUT` edit.
fn paste_group<'a>(g: &'a [&'a Edit]) -> Option<&'a Edit> {
    match g {
        [e @ Edit::Paste { .. }] => Some(e),
        _ => None,
    }
}

/// True when an insert anchors inside a block span: a block swap's
/// replacement routinely restates the span's boundary lines, so the
/// segment model would misclassify the inside insert (as `modified`
/// instead of `inserted`) where the normal path's LCS aligns the
/// restated lines as unchanged. Line-range inserts stream (their
/// changeset matches except for the documented byte-identical
/// divergence). Block inserts (`INS.BLK.*`) are classified by
/// [`classify_block_group`] and never reach here.
fn insert_inside_block_span(op: &StreamOp, block_spans: &[(usize, usize)]) -> bool {
    match op.insert_anchor() {
        Some(anchor) => block_spans
            .iter()
            .any(|(s, e)| anchor >= *s && anchor <= *e),
        None => false,
    }
}

/// Lower one `CUT` group to a range `Delete` and capture its lines
/// on the clipboard, or `None` to fall back. The capture is the
/// ORIGINAL lines from the pre-edit snapshot, exactly like the normal
/// path — the parser drops a `CUT` end hash, so only the start
/// anchor's hash is carried (`expected_first`). The normal path
/// skips already-deleted members of the range, but the stream path
/// never has to reproduce that: overlapping ranges are rejected by
/// the overlap check at the end of [`classify_stream_ops`], so a
/// `CUT` overlapping another op's range always falls back. A range
/// the snapshot cannot supply (shape-only classification with no
/// lines) also falls back.
fn classify_cut<'a>(
    edit: &'a Edit,
    lines: &[&'a str],
    clipboard: &mut CutClipboard<'a>,
) -> Option<StreamOp> {
    let Edit::Cut {
        anchor,
        end,
        register,
        expected_hash,
        ..
    } = edit
    else {
        return None;
    };
    let start = anchor.line;
    let end_line = end.line;
    if start < 1 || end_line < start {
        return None;
    }
    let texts: Vec<&str> = (start..=end_line)
        .map(|line| lines.get(line - 1).copied())
        .collect::<Option<Vec<_>>>()?;
    let capture = CutCapture {
        texts,
        start,
        end: end_line,
    };
    match register {
        Some(name) => {
            clipboard.named.insert(name.as_str(), capture);
        }
        None => clipboard.anon = Some(capture),
    }
    Some(StreamOp::Delete {
        start,
        end: end_line,
        expected_first: *expected_hash,
        expected_last: None,
    })
}

/// Lower one `PUT` group to an insert of the lines an earlier `CUT`
/// in the same patch captured, or `None` to fall back: the register
/// was never captured (the normal path raises
/// `ClipboardMissingRegister` / `ClipboardEmptyAnon` there), the
/// capture is empty (the normal path skips an empty paste, but as an
/// op it would still bridge segments in [`changeset_for`] and change
/// the pairing — so the normal path owns the no-op), or the cursor
/// is not "before a line" / file head (the normal path raises
/// `InvalidAnchor` for those).
fn classify_paste<'a>(
    edit: &Edit,
    clipboard: &CutClipboard<'a>,
) -> Option<(StreamOp, PutInfo<'a>)> {
    let Edit::Paste {
        cursor, register, ..
    } = edit
    else {
        return None;
    };
    let capture = match register {
        Some(name) => clipboard.named.get(name.as_str()),
        None => clipboard.anon.as_ref(),
    }?;
    if capture.texts.is_empty() {
        return None;
    }
    let texts: Vec<String> = capture.texts.iter().map(|s| s.to_string()).collect();
    let (op, gap) = match cursor {
        Cursor::BeforeAnchor(a) => (
            StreamOp::InsertBefore {
                line: a.line,
                expected: None,
                texts,
            },
            a.line.saturating_sub(1),
        ),
        Cursor::Bof => (StreamOp::InsertBof { texts }, 0),
        _ => return None,
    };
    let info = PutInfo {
        texts: capture.texts.clone(),
        gap,
        cut_start: capture.start,
        cut_end: capture.end,
    };
    Some((op, info))
}

/// Lines in the 1-based interval `[lo, hi]` that no other op deletes:
/// the jumped-over run between a `CUT` and its `PUT`, minus every line
/// another op's range (a `DEL`, `SWAP`, or second `CUT`) covers. The
/// put's own source `CUT` never overlaps the interval by construction
/// (it ends at `cut_end`, the interval starts after it — or ends
/// before `cut_start` for a move up), so no exclusion is needed.
/// Overlapping ranges are merged so a line is never double-counted.
fn surviving_gap_lines(lo: usize, hi: usize, ops: &[StreamOp]) -> usize {
    if lo > hi {
        return 0;
    }
    let mut covered: Vec<(usize, usize)> = ops
        .iter()
        .filter_map(|op| op.range())
        .filter(|(s, e)| *e >= lo && *s <= hi)
        .map(|(s, e)| (s.max(lo), e.min(hi)))
        .collect();
    covered.sort_unstable();
    let mut covered_len = 0usize;
    let mut cur: Option<(usize, usize)> = None;
    for (s, e) in covered {
        match cur {
            Some((cs, ce)) if s <= ce + 1 => cur = Some((cs, ce.max(e))),
            Some((cs, ce)) => {
                covered_len += ce - cs + 1;
                cur = Some((s, e));
            }
            None => cur = Some((s, e)),
        }
    }
    if let Some((cs, ce)) = cur {
        covered_len += ce - cs + 1;
    }
    (hi - lo + 1).saturating_sub(covered_len)
}

/// Changeset-parity gates for streamed `CUT`/`PUT` pairs. The bytes
/// are right for any move — the writer just deletes a range and
/// inserts the captured lines elsewhere — but the reported changeset
/// must also match the normal path's LCS diff, and the LCS aligns a
/// moved block only when the move is unambiguous:
///
/// * the paste must land outside the cut's own span: pasting inside
///   it is a net identity (the LCS reports nothing) while the segment
///   model would report the delete + insert;
/// * the cut must be shorter than the run of lines it jumps over
///   (`k < d`): when the cut is longer, the LCS aligns the cut block
///   as equal and reports the jumped-over lines as moved instead, and
///   when the lengths tie the LCS tie-break decides — either way the
///   segment model and the LCS disagree;
/// * the pasted lines must occur nowhere else in the file: a pasted
///   line byte-identical to any other line lets the LCS align the
///   paste with that line and report a different line as deleted (or
///   a different line number as inserted) — the same divergence the
///   plain-op path documents for duplicate content, but here it is
///   gated instead of accepted, because a move's whole point is
///   which lines moved. (This subsumes the two narrower checks: the
///   jumped-over gap lines are file lines, and lines deleted by
///   another op are file lines too, so either overlap fails here.)
/// * the pasted lines must not duplicate text another op inserts:
///   the LCS would align the two copies arbitrarily and the pairing
///   would differ. This also covers pasting one register twice.
///
/// `ops` are the classified ops (pre-sort); `lines` are the file's
/// normalized lines. Only the first `total` entries of `lines` are
/// real lines — the phantom trailing entry (when the file ends with
/// a newline) is not a line and must not count as a duplicate.
fn check_cut_put_parity(puts: &[PutInfo], ops: &[StreamOp], lines: &[&str], total: usize) -> bool {
    // Occurrences of each distinct line in the file, for the
    // uniqueness gate below.
    let mut file_counts: HashMap<&str, usize> = HashMap::new();
    for line in lines.iter().take(total).copied() {
        *file_counts.entry(line).or_insert(0) += 1;
    }
    // Occurrences of each distinct inserted text across all ops, for
    // the cross-op duplication gate below.
    let mut inserted_counts: HashMap<&str, usize> = HashMap::new();
    for op in ops {
        for text in op.inserted_texts() {
            *inserted_counts.entry(text.as_str()).or_insert(0) += 1;
        }
    }
    for put in puts {
        let k = put.cut_end - put.cut_start + 1;
        // (a) Paste outside the cut's own span.
        if put.gap >= put.cut_start - 1 && put.gap <= put.cut_end {
            return false;
        }
        // (b) Cut shorter than the jumped-over run — counting only
        // the lines that survive. The LCS matches the gap in place
        // only on lines another op has not deleted; when a second
        // `CUT` eats most of the gap, the LCS matches the moved block
        // instead and the segment pairing disagrees (it would report
        // the paste as `modified` against the second cut's lines).
        let (lo, hi) = if put.gap > put.cut_end {
            (put.cut_end + 1, put.gap)
        } else {
            (put.gap + 1, put.cut_start - 1)
        };
        let d = surviving_gap_lines(lo, hi, ops);
        if k >= d {
            return false;
        }
        // (g) + (h): every pasted line occurs in the file only inside
        // its own cut, and no other op inserts the same text. Count
        // per distinct string so a cut that repeats a line internally
        // still streams.
        let mut own: HashMap<&str, usize> = HashMap::new();
        for text in put.texts.iter().copied() {
            *own.entry(text).or_insert(0) += 1;
        }
        for (&text, &count) in own.iter() {
            if file_counts.get(text).copied().unwrap_or(0) != count {
                return false;
            }
            if inserted_counts.get(text).copied().unwrap_or(0) != count {
                return false;
            }
        }
    }
    true
}

/// Recognise a batch of simple, block, and cut/paste operations in
/// `edits`, or `None` to fall back to the normal path. Edits are
/// grouped by patch-text line number (one high-level operation per
/// line), each group classified on its own, then the ops are sorted
/// into file order by gap — the patch may list them in any order,
/// since every target refers to the pre-edit file. Block groups
/// resolve their span first (see [`resolve_block_spans`]); overlapping
/// ranges are rejected, and inserts anchored inside a swapped/deleted
/// range are accepted: the gap model places them after the range's
/// replacement (or at the deletion point), exactly like the normal
/// path's rebuild. A `CUT` lowers to a range delete that also captures
/// the original lines on a per-patch clipboard, and a `PUT` lowers to
/// an insert of the lines an earlier `CUT` captured — the clipboard is
/// threaded through the groups in patch order, so a `PUT` never reads
/// a later `CUT` or another patch's capture. After classification the
/// parity gates in [`check_cut_put_parity`] reject any move the normal
/// path's LCS would report differently, so a streamed move's bytes and
/// changeset both match the normal path. `lines` are the file's
/// normalized lines (phantom trailing entry included) for
/// boundary-echo repair of line swaps and for the `CUT` captures;
/// `total` is the visible line count.
///
/// Returns the ops plus any boundary-echo warnings collected while
/// classifying swaps. The caller emits those warnings only once the
/// fast path is committed.
fn classify_stream_ops(
    edits: &[Edit],
    lines: &[&str],
    total: usize,
    block: Option<&BlockCtx>,
) -> Option<(Vec<StreamOp>, Vec<String>)> {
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
    let has_block = groups.iter().any(|g| block_group(g).is_some());
    let spans = if has_block {
        resolve_block_spans(&groups, block?)?
    } else {
        vec![None; groups.len()]
    };
    // `spans[gi]` is `Some` only when `block` was `Some`, so these
    // entries are the real ones whenever they are read below.
    let block_entries: &[LineEntry] = match block {
        Some(ctx) => ctx.entries,
        None => &[],
    };
    let block_spans: Vec<(usize, usize)> = spans.iter().filter_map(|s| *s).collect();
    let mut ops = Vec::with_capacity(groups.len());
    let mut warnings = Vec::new();
    // Per-patch clipboard for `CUT`/`PUT`, threaded through the
    // groups in patch order (see [`CutClipboard`]), plus one record
    // per streamed `PUT` for the parity gates below.
    let mut clipboard = CutClipboard::default();
    let mut puts: Vec<PutInfo> = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        if let Some(span) = spans[gi] {
            let (op, mut w) = classify_block_group(g[0], span, block_entries)?;
            warnings.append(&mut w);
            ops.push(op);
        } else {
            if g.iter().any(|e| matches!(e, Edit::Block { .. })) {
                return None;
            }
            if let Some(cut) = cut_group(g) {
                // `CUT` lowers to a range delete; the capture goes on
                // the clipboard for a later `PUT` in the same patch.
                ops.push(classify_cut(cut, lines, &mut clipboard)?);
            } else if let Some(paste) = paste_group(g) {
                let (op, info) = classify_paste(paste, &clipboard)?;
                if insert_inside_block_span(&op, &block_spans) {
                    return None;
                }
                puts.push(info);
                ops.push(op);
            } else {
                let (op, mut w) = classify_group(g, lines)?;
                if insert_inside_block_span(&op, &block_spans) {
                    return None;
                }
                warnings.append(&mut w);
                ops.push(op);
            }
        }
    }
    // Changeset-parity gates for every streamed `PUT`: a move the
    // normal path's LCS would report differently must fall back —
    // never guess (see [`check_cut_put_parity`]).
    if !puts.is_empty() && !check_cut_put_parity(&puts, &ops, lines, total) {
        return None;
    }
    ops.sort_by_key(|op| op.sort_key(total));
    let mut ranges: Vec<(usize, usize)> = ops.iter().filter_map(|op| op.range()).collect();
    ranges.sort_unstable();
    for w in ranges.windows(2) {
        if w[1].0 <= w[0].1 {
            return None;
        }
    }
    Some((ops, warnings))
}

/// Classify one high-level operation (all edits sharing one patch-text
/// `line_num`) into a [`StreamOp`], or `None` to fall back to the
/// normal path. A `SWAP` lowers to replacement `Insert`s plus one
/// `Delete` per consumed line — any number of replacement lines (the
/// writer handles range replacement for line swaps exactly as it does
/// for block swaps); a `DEL` range to `Delete`s only; an `INS` to
/// `Insert`s only — anything else is not streamable here. `CUT`/`PUT`
/// groups never reach this function: the caller classifies them with
/// the clipboard (see [`classify_cut`] / [`classify_paste`]); the
/// catch-all below still rejects them defensively. Block edits never
/// reach this function: they are classified separately by
/// [`classify_block_group`].
///
/// Returns the op plus any boundary-echo warnings collected while
/// classifying a `SWAP` (the normal path emits the same repair notes
/// for line swaps). The caller emits those warnings only once the fast
/// path is committed.
fn classify_group(edits: &[&Edit], lines: &[&str]) -> Option<(StreamOp, Vec<String>)> {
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
        // Replacement, no hash) + contiguous deletes from the same line.
        // Any replacement length: the gap model places the payload in
        // the content slot of the first removed line.
        let start = match &deletes[0] {
            Edit::Delete { anchor, .. } => anchor.line,
            _ => unreachable!(),
        };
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
        let end = start + deletes.len() - 1;
        // Same boundary-echo repair the normal path's line-`SWAP` arm
        // applies, on the same lines: the payload that lands must be
        // byte-identical, not just close.
        let mut warnings = Vec::new();
        if let Some((repaired, warning)) =
            repair_boundary_echo_lines(&replacement, start, end, lines)
        {
            warnings.push(warning);
            replacement = repaired;
        } else {
            for issue in detect_boundary_issues_lines(&replacement, start, end, lines) {
                warnings.push(issue);
            }
        }
        return Some((
            StreamOp::Swap {
                start,
                end,
                expected_first,
                expected_last,
                replacement,
            },
            warnings,
        ));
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
        return Some((
            StreamOp::Delete {
                start,
                end: start + deletes.len() - 1,
                expected_first,
                expected_last,
            },
            Vec::new(),
        ));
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
    let op = match cursor {
        Cursor::AfterAnchor(a) => StreamOp::InsertAfter {
            line: a.line,
            expected,
            texts,
        },
        Cursor::BeforeAnchor(a) => StreamOp::InsertBefore {
            line: a.line,
            expected,
            texts,
        },
        Cursor::Bof => StreamOp::InsertBof { texts },
        Cursor::Eof => StreamOp::InsertEof { texts },
    };
    Some((op, Vec::new()))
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

/// Streaming writer: emits lines separated by `separator`, hashing as
/// it goes. Two xxh3 digests are accumulated: one over the bytes
/// actually written (BOM + separator + trailing newline) for the
/// on-disk verify, and one over the normalized bytes (`\n` separators,
/// no BOM) whose digest is the reported file hash — `FileContent::hash`
/// is computed over normalized text, so a CRLF/BOM stream reporting
/// the written-bytes hash would disagree with a fresh `read`. For
/// LF/no-BOM the two digests are identical. The trailing newline is
/// the caller's decision (see
/// [`crate::commands::patch::effective_trailing_newline`]), written
/// after the last line, not as part of it. When `anchors` is `Some`,
/// one `ChangedLine` per emitted line is collected in new-file order
/// (for `--emit-anchors`); the collection is O(file) but only paid
/// when the caller opted in — the normal path pays the same.
struct Emitter<'a, W: Write> {
    out: std::io::BufWriter<W>,
    written: Xxh3,
    normalized: Xxh3,
    separator: &'a str,
    first: bool,
    new_line: usize,
    anchors: Option<Vec<ChangedLine>>,
}

impl<'a, W: Write> Emitter<'a, W> {
    fn new(
        out: W,
        separator: &'a str,
        bom: &'a str,
        collect_anchors: bool,
    ) -> std::io::Result<Self> {
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, out);
        let mut written = Xxh3::new();
        if !bom.is_empty() {
            out.write_all(bom.as_bytes())?;
            written.update(bom.as_bytes());
        }
        Ok(Self {
            out,
            written,
            normalized: Xxh3::new(),
            separator,
            first: true,
            new_line: 0,
            anchors: if collect_anchors {
                Some(Vec::new())
            } else {
                None
            },
        })
    }

    fn emit(&mut self, content: &str) -> std::io::Result<()> {
        if !self.first {
            self.out.write_all(self.separator.as_bytes())?;
            self.written.update(self.separator.as_bytes());
            self.normalized.update(b"\n");
        }
        self.out.write_all(content.as_bytes())?;
        self.written.update(content.as_bytes());
        self.normalized.update(content.as_bytes());
        self.first = false;
        self.new_line += 1;
        if let Some(anchors) = self.anchors.as_mut() {
            anchors.push(changed_line(self.new_line, content));
        }
        Ok(())
    }

    fn finish_newline(&mut self) -> std::io::Result<()> {
        self.out.write_all(self.separator.as_bytes())?;
        self.written.update(self.separator.as_bytes());
        self.normalized.update(b"\n");
        Ok(())
    }

    /// Flush and return `(written_digest, normalized_digest, anchors)`.
    fn finish(mut self) -> std::io::Result<(u64, u64, Option<Vec<ChangedLine>>)> {
        self.out.flush()?;
        Ok((
            self.written.digest(),
            self.normalized.digest(),
            self.anchors,
        ))
    }
}

/// Apply `ops` (pre-sorted by gap) to `lines`, emitting the result
/// through `em`. Inserts are drained by gap: gap `g` sits after
/// original line `g`, so an insert anchored inside a range lands right
/// after the range's replacement (or at the deletion point for a pure
/// delete), ordered by gap then patch order within a gap — the normal
/// path's rebuild order. `trailing_after` appends the final separator
/// after the last line when the result keeps a trailing newline; it is
/// ignored when `new_count` is 0 (an emptied file is empty, not a lone
/// newline — `effective_trailing_newline` returns the old flag when the
/// result is empty, so the caller must not let it through alone).
fn emit_ops<W: Write>(
    em: &mut Emitter<'_, W>,
    ops: &[StreamOp],
    lines: &[&str],
    total: usize,
    new_count: usize,
    trailing_after: bool,
) -> std::io::Result<()> {
    let mut op_idx = 0usize;
    let mut skip_until = 0usize; // lines below this were consumed by a range op
    for line_no in 1..=total {
        // Cancellation/progress checkpoint (issue #133): the write is
        // atomic, so aborting here leaves the original file untouched
        // — the temp file is discarded.
        if line_no % crate::cancel::CANCEL_CHECK_LINES == 0 {
            crate::cancel::check_cancelled()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Interrupted, e.to_string()))?;
            crate::cancel::emit_progress(line_no as u64, total as u64);
        }
        if line_no < skip_until {
            continue;
        }
        // Inserts in the gap before this line (gap `line_no - 1`):
        // `BOF` / `Before(line_no)` / `After(line_no - 1)`, in patch order.
        while let Some(op) = ops.get(op_idx) {
            let in_gap = match op {
                StreamOp::InsertBof { .. } => line_no == 1,
                StreamOp::InsertBefore { line, .. } => *line == line_no,
                StreamOp::InsertAfter { line, .. } => *line + 1 == line_no,
                _ => false,
            };
            if !in_gap {
                break;
            }
            for text in op.inserted_texts() {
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
                    op_idx += 1;
                    // Inserts anchored inside the range (gaps
                    // `start..end`): `After(start..end)` and
                    // `Before(start + 1..=end)`. They land right after
                    // the replacement (or at the deletion point).
                    while let Some(op) = ops.get(op_idx) {
                        let in_range = match op {
                            StreamOp::InsertAfter { line, .. } => *line >= start && *line < end,
                            StreamOp::InsertBefore { line, .. } => *line > start && *line <= end,
                            _ => false,
                        };
                        if !in_range {
                            break;
                        }
                        for text in op.inserted_texts() {
                            em.emit(text)?;
                        }
                        op_idx += 1;
                    }
                    skip_until = end + 1;
                    continue;
                }
            }
        }
        em.emit(lines[line_no - 1])?;
    }
    // Inserts in the final gap (gap `total`): `After(total)` /
    // `Before(total + 1)` / `EOF`, in patch order.
    while let Some(op) = ops.get(op_idx) {
        let in_gap = match op {
            StreamOp::InsertAfter { line, .. } => *line == total,
            StreamOp::InsertBefore { line, .. } => *line == total + 1,
            StreamOp::InsertEof { .. } => true,
            _ => false,
        };
        if !in_gap {
            break;
        }
        for text in op.inserted_texts() {
            em.emit(text)?;
        }
        op_idx += 1;
    }
    // A final progress tick when at least one checkpoint fired, so the
    // client sees the write complete.
    if total >= crate::cancel::CANCEL_CHECK_LINES {
        crate::cancel::emit_progress(total as u64, total as u64);
    }
    if trailing_after && new_count > 0 {
        em.finish_newline()?;
    }
    Ok(())
}

/// Stream `ops` into an atomic temp file and verify the result by
/// re-hashing what landed on disk. Returns `(file_hash, new_line_count,
/// updated_anchors)`: `file_hash` is over the normalized text (the
/// digest the `normalized` hasher accumulated), so it agrees with a
/// fresh `read` even for CRLF/BOM files; the on-disk verify compares
/// the written-bytes digest instead. `updated_anchors` is the fresh
/// anchor listing when `collect_anchors`, else empty. Ops are
/// pre-sorted into file order; the single pass applies each one at its
/// pre-edit line (`BOF` first, `EOF` last).
#[allow(clippy::too_many_arguments)]
fn stream_write(
    path: &Path,
    fc: &FileContent,
    ops: &[StreamOp],
    lines: &[&str],
    total: usize,
    trailing_after: bool,
    separator: &str,
    bom: &str,
    collect_anchors: bool,
) -> Result<(String, usize, Vec<ChangedLine>), HashlineError> {
    let new_count = ops.iter().fold(total, |n, op| op.new_line_count(n));
    // A request cancelled before the write starts aborts without
    // touching the file (issue #133).
    crate::cancel::check_cancelled()?;
    let written_digest: Cell<u64> = Cell::new(0);
    let normalized_digest: Cell<u64> = Cell::new(0);
    let anchors_cell: Cell<Option<Vec<ChangedLine>>> = Cell::new(None);
    if let Err(e) = crate::commands::common::atomic_write_with_check(
        path,
        |file| {
            let mut em = Emitter::new(file, separator, bom, collect_anchors)?;
            emit_ops(&mut em, ops, lines, total, new_count, trailing_after)?;
            let (written, normalized, anchors) = em.finish()?;
            written_digest.set(written);
            normalized_digest.set(normalized);
            anchors_cell.set(anchors);
            Ok(())
        },
        || crate::commands::patch::reject_if_source_drifted(path, fc),
    ) {
        // The write closure can only surface cancellation as an io
        // error (it returns io::Result); recover the real cause here.
        if crate::cancel::was_cancelled() {
            return Err(HashlineError::Cancelled);
        }
        return Err(e);
    }
    let written = written_digest.get();
    let normalized = normalized_digest.get();

    verify_streamed_hash(path, written)?;
    Ok((
        format!("{:04x}", (normalized >> 48) as u16),
        new_count,
        anchors_cell.take().unwrap_or_default(),
    ))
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

fn changeset_for(
    ops: &[StreamOp],
    file_hash: String,
    new_count: usize,
    total: usize,
    updated_anchors: Vec<ChangedLine>,
) -> ChangeSet {
    // Group ops into segments: maximal runs with no untouched original
    // line between them. Inside a segment the diff the normal path
    // computes pairs deleted lines with inserted lines front-to-front
    // (a delete run immediately followed by an insert run is a rewrite),
    // so reproduce that pairing here instead of reporting every delete
    // and insert separately — otherwise `DEL 10..12` + `INS.PRE 13`
    // would report deleted [10, 11, 12] + inserted, where the normal
    // path reports modified + deleted [12].
    let mut modified_raw: Vec<(usize, &str)> = Vec::new();
    let mut inserted_raw: Vec<(usize, &str)> = Vec::new();
    let mut deleted: Vec<usize> = Vec::new();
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
            if k < paired {
                modified_raw.push((seg_post_start + k, text));
            } else {
                inserted_raw.push((seg_post_start + k, text));
            }
        }
        let deleted_len = seg_deleted.len();
        let inserted_len = seg_inserted.len();
        deleted.extend(seg_deleted.into_iter().skip(paired));
        delta += inserted_len as isize - deleted_len as isize;
        i = j;
    }

    // Bound the reported change list, exactly like the normal path's
    // `compute_changeset`: a wholesale rewrite can produce tens of
    // thousands of entries — a token flood for agent consumers. Cap
    // each category and say so; the file itself is still written
    // correctly, and `updated_anchors` (opt-in) always carries the full
    // listing. Materialize `ChangedLine`s only for the capped survivors
    // so a wholesale rewrite does not pay O(changed lines) hashing and
    // cloning for rows the cap discards.
    const MAX_REPORTED_CHANGES: usize = 1000;
    let mut omitted = 0usize;
    for vec in [&mut modified_raw, &mut inserted_raw] {
        if vec.len() > MAX_REPORTED_CHANGES {
            omitted += vec.len() - MAX_REPORTED_CHANGES;
            vec.truncate(MAX_REPORTED_CHANGES);
        }
    }
    if deleted.len() > MAX_REPORTED_CHANGES {
        omitted += deleted.len() - MAX_REPORTED_CHANGES;
        deleted.truncate(MAX_REPORTED_CHANGES);
    }
    if omitted > 0 {
        crate::commands::patch::emit_apply_warning(&format!(
            "changeset truncated: {omitted} changed lines not shown \
             (showing first {MAX_REPORTED_CHANGES} per category)"
        ));
    }
    let materialize = |rows: Vec<(usize, &str)>| -> Vec<ChangedLine> {
        rows.into_iter()
            .map(|(line, content)| changed_line(line, content))
            .collect()
    };
    ChangeSet {
        edits_applied: ops.len(),
        modified: materialize(modified_raw),
        inserted: materialize(inserted_raw),
        deleted,
        file_hash,
        line_count: new_count,
        updated_anchors,
    }
}

/// Classify `edits` against the pre-edit `lines` and validate every
/// op's range and anchor hashes, or `None` to fall back to the normal
/// path. Shared by the write and dry-run fast paths. On success the
/// collected boundary-echo warnings (and the mixed-endings warning,
/// when the file has them) are emitted — only now that the fast path
/// is committed, so a fallback never double-reports when the normal
/// path re-applies the patch.
fn classify_and_validate(
    edits: &[Edit],
    fc: &FileContent,
    lines: &[&str],
    total: usize,
    path: &Path,
) -> Option<Vec<StreamOp>> {
    // Block ops resolve their span against owned `LineEntry`s; build
    // them only when the patch carries block edits, so simple patches
    // pay no clone at all.
    let block_entries: Option<Vec<LineEntry>> = if crate::block::has_block_edit(edits) {
        Some(fc.lines_without_hashes())
    } else {
        None
    };
    let block_ctx = block_entries.as_ref().map(|entries| BlockCtx {
        entries,
        lines,
        total,
        path,
    });
    let (ops, warnings) = classify_stream_ops(edits, lines, total, block_ctx.as_ref())?;
    for op in &ops {
        if !op_in_range(op, total) || !anchor_hashes_match(lines, op) {
            return None;
        }
    }
    for w in &warnings {
        crate::commands::patch::emit_apply_warning(w);
    }
    if crate::normalize::has_mixed_line_endings(&fc.raw) {
        crate::commands::patch::warn_mixed_line_endings(fc.newline.to_line_ending());
    }
    Some(ops)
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
    // Dry-run never writes: the caller routes it to `try_stream_dry_run`
    // instead, but refuse to write from here even if miscalled.
    if cmd.dry_run {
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
    let Some(ops) = classify_and_validate(edits, fc, &lines, total, &cmd.file) else {
        return Ok(None);
    };
    let new_count = ops.iter().fold(total, |n, op| op.new_line_count(n));
    let trailing_after = crate::commands::patch::effective_trailing_newline(
        edits,
        total,
        fc.trailing_newline,
        new_count > 0,
    );
    // Verbose mode dumps the full file from `lines` in
    // `render_patch_output`; it ignores anchors, so there is nothing
    // to collect there.
    let collect_anchors = emit_anchors && !matches!(ctx.output_mode(), OutputMode::Verbose);
    let (file_hash, new_count, updated_anchors) = stream_write(
        &cmd.file,
        fc,
        &ops,
        &lines,
        total,
        trailing_after,
        fc.newline.separator(),
        fc.bom.as_str(),
        collect_anchors,
    )?;
    #[cfg(test)]
    STREAM_PATCH_TAKEN.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(Some(changeset_for(
        &ops,
        file_hash,
        new_count,
        total,
        updated_anchors,
    )))
}

/// Streaming dry-run: stream the patch into an in-memory buffer
/// (normalized text, `\n` separators, no BOM) and diff it against the
/// original normalized text — the same diff the normal dry-run path
/// reports, without cloning the file, joining, or writing. Returns the
/// diff rows, or `None` to fall back to the normal dry-run path.
/// `path` is the target file (its extension drives block-span
/// resolution, exactly as in the write path).
pub(crate) fn try_stream_dry_run(
    fc: &FileContent,
    edits: &[Edit],
    path: &Path,
) -> Result<Option<Vec<String>>, HashlineError> {
    let lines = fc.lines();
    let total = if fc.trailing_newline && !lines.is_empty() {
        lines.len() - 1
    } else {
        lines.len()
    };
    if total < STREAM_PATCH_MIN_LINES {
        return Ok(None);
    }
    let Some(ops) = classify_and_validate(edits, fc, &lines, total, path) else {
        return Ok(None);
    };
    let new_count = ops.iter().fold(total, |n, op| op.new_line_count(n));
    let trailing_after = crate::commands::patch::effective_trailing_newline(
        edits,
        total,
        fc.trailing_newline,
        new_count > 0,
    );
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut em = Emitter::new(&mut buf, "\n", "", false)?;
        emit_ops(&mut em, &ops, &lines, total, new_count, trailing_after)?;
        em.finish()?;
    }
    // Every emitted byte came from a `&str` line or a `"\n"` separator,
    // so the buffer is valid UTF-8 by construction.
    let result = String::from_utf8(buf).expect("streamed patch output is valid UTF-8");
    Ok(Some(crate::commands::patch::format_diff(
        &fc.normalized,
        &result,
    )))
}

#[cfg(test)]
mod tests {
    use super::{changeset_for, classify_stream_ops, try_stream_dry_run, try_stream_patch};
    use crate::context::{CommandContext, OutputMode};
    use crate::document::FileContent;
    use crate::parser::parse_patch;

    fn hh(content: &str, line: usize) -> String {
        crate::hash::format_short_hash(crate::hash::short_hash_value_indexed(content, line))
    }

    fn hh16(content: &str, line: usize) -> String {
        crate::hash::format_short_hash16(crate::hash::short_hash_value16_indexed(content, line))
    }

    /// Classify against an empty line table (no boundary repair
    /// possible) — for shape-only tests that need no file.
    fn classify(edits: &[crate::types::Edit]) -> Option<(Vec<super::StreamOp>, Vec<String>)> {
        classify_stream_ops(edits, &[], 150, None)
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
        stream_patch_file(content, patch_text, "a.txt", json, verbose, emit_anchors)
    }

    fn stream_patch_file(
        content: &str,
        patch_text: &str,
        filename: &str,
        json: bool,
        verbose: bool,
        emit_anchors: bool,
    ) -> (
        String,
        std::path::PathBuf,
        tempfile::TempDir,
        crate::types::ChangeSet,
    ) {
        // Drain stale apply warnings so a test that asserts on them sees
        // only what this patch emitted.
        let _ = crate::commands::patch::take_apply_warnings();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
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

    /// 150-line Rust file: filler, then three functions, then filler.
    /// `fn alpha` spans lines 101..105, `fn beta` 107..112, `fn gamma`
    /// 114..117; a blank line follows each function (106, 113, 118).
    fn block_content() -> String {
        let mut lines: Vec<String> = Vec::new();
        for i in 1..=100 {
            lines.push(format!("line {i}"));
        }
        lines.push("fn alpha() {".to_string());
        lines.push("    let a = 1;".to_string());
        lines.push("    let b = 2;".to_string());
        lines.push("    let c = 3;".to_string());
        lines.push("}".to_string());
        lines.push(String::new());
        lines.push("fn beta() {".to_string());
        lines.push("    let d = 4;".to_string());
        lines.push("    let e = 5;".to_string());
        lines.push("    let f = 6;".to_string());
        lines.push("    let g = 7;".to_string());
        lines.push("}".to_string());
        lines.push(String::new());
        lines.push("fn gamma() {".to_string());
        lines.push("    let h = 8;".to_string());
        lines.push("    let i = 9;".to_string());
        lines.push("}".to_string());
        lines.push(String::new());
        for i in 119..=150 {
            lines.push(format!("line {i}"));
        }
        lines.join("\n") + "\n"
    }

    /// 150-line Rust file with a nested block: `fn outer` spans
    /// 101..105 and its `if` block spans 102..104, whose line below is
    /// the outer `}` — the shape a single-sided boundary echo needs.
    fn nested_block_content() -> String {
        let mut lines: Vec<String> = Vec::new();
        for i in 1..=100 {
            lines.push(format!("line {i}"));
        }
        lines.push("fn outer() {".to_string());
        lines.push("    if cond {".to_string());
        lines.push("        let y = 1;".to_string());
        lines.push("    }".to_string());
        lines.push("}".to_string());
        lines.push(String::new());
        for i in 107..=150 {
            lines.push(format!("line {i}"));
        }
        lines.join("\n") + "\n"
    }

    /// 150-line Rust file where a blank line sits *inside* an outer
    /// block: `fn outer` spans 101..107 and its `if` block spans
    /// 102..104, so the `if` block's trailing blank (line 105) is inside
    /// the outer span — the shape where an `INS.BLK` span covers a
    /// `DEL.BLK` trailing blank.
    fn blank_inside_outer_content() -> String {
        let mut lines: Vec<String> = Vec::new();
        for i in 1..=100 {
            lines.push(format!("line {i}"));
        }
        lines.push("fn outer() {".to_string());
        lines.push("    if cond {".to_string());
        lines.push("        let x = 1;".to_string());
        lines.push("    }".to_string());
        lines.push(String::new());
        lines.push("    let y = 2;".to_string());
        lines.push("}".to_string());
        lines.push(String::new());
        for i in 109..=150 {
            lines.push(format!("line {i}"));
        }
        lines.join("\n") + "\n"
    }

    /// Apply the same patch through the normal path and return the
    /// resulting text plus its LCS-diff changeset, for parity checks
    /// against the streaming fast-path.
    fn normal_apply(
        content: &str,
        patch_text: &str,
        filename: &str,
    ) -> (String, crate::types::ChangeSet) {
        normal_apply_inner(content, patch_text, filename, false)
    }

    /// Like [`normal_apply`] but with `--emit-anchors`, so the fresh
    /// anchor listing can be compared too.
    fn normal_apply_anchors(
        content: &str,
        patch_text: &str,
        filename: &str,
    ) -> (String, crate::types::ChangeSet) {
        normal_apply_inner(content, patch_text, filename, true)
    }

    fn normal_apply_inner(
        content: &str,
        patch_text: &str,
        filename: &str,
        emit_anchors: bool,
    ) -> (String, crate::types::ChangeSet) {
        let _ = crate::commands::patch::take_apply_warnings();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
        std::fs::write(&path, content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let (edits, _, _, _) = parse_patch(patch_text);
        let orig_line_count = if content.is_empty() {
            0
        } else {
            let mut parts: Vec<&str> = content.split('\n').collect();
            if content.ends_with('\n') {
                parts.pop();
            }
            parts.len()
        };
        let mut lines: Vec<String> = if content.is_empty() {
            Vec::new()
        } else {
            let mut parts: Vec<&str> = content.split('\n').collect();
            if content.ends_with('\n') {
                parts.pop();
            }
            parts.iter().map(|s| s.to_string()).collect()
        };
        let entries = fc.lines_with_hashes();
        let op_count = crate::commands::patch::count_operations(&edits);
        let cs = crate::commands::patch::apply_edits_tracked(
            &mut lines,
            &entries,
            &path,
            &edits,
            op_count,
            fc.trailing_newline,
            emit_anchors,
        )
        .unwrap();
        let trailing = crate::commands::patch::effective_trailing_newline(
            &edits,
            orig_line_count,
            fc.trailing_newline,
            !lines.is_empty(),
        );
        let result = if trailing && !lines.is_empty() {
            lines.join("\n") + "\n"
        } else {
            lines.join("\n")
        };
        (result, cs)
    }

    /// The normal path's dry-run diff rows for `patch_text`, for
    /// parity checks against `try_stream_dry_run`. Mirrors `run()`'s
    /// dry-run branch: apply in memory, then diff the LF-normalized
    /// result against the original normalized text.
    fn normal_dry_run(content: &str, patch_text: &str, filename: &str) -> Vec<String> {
        let _ = crate::commands::patch::take_apply_warnings();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
        std::fs::write(&path, content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let (edits, _, _, _) = parse_patch(patch_text);
        // Mirror production (`split_normalized`): the diff is over
        // normalized text, so split `fc.normalized`, not the raw
        // content — splitting raw CRLF content keeps a '\r' on every
        // unchanged line and the diff explodes to the whole file.
        let normalized = &fc.normalized;
        let orig_line_count = if normalized.is_empty() {
            0
        } else {
            let mut parts: Vec<&str> = normalized.split('\n').collect();
            if normalized.ends_with('\n') {
                parts.pop();
            }
            parts.len()
        };
        let mut lines: Vec<String> = if normalized.is_empty() {
            Vec::new()
        } else {
            let mut parts: Vec<&str> = normalized.split('\n').collect();
            if normalized.ends_with('\n') {
                parts.pop();
            }
            parts.iter().map(|s| s.to_string()).collect()
        };
        let entries = fc.lines_with_hashes();
        crate::commands::patch::apply_edits(&mut lines, &entries, &path, &edits).unwrap();
        let trailing = crate::commands::patch::effective_trailing_newline(
            &edits,
            orig_line_count,
            fc.trailing_newline,
            !lines.is_empty(),
        );
        let result = if trailing && !lines.is_empty() {
            lines.join("\n") + "\n"
        } else if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n")
        };
        crate::commands::patch::format_diff(&fc.normalized, &result)
    }

    /// The streaming dry-run's diff rows, or `None` when it falls back.
    /// Also asserts the file was left untouched.
    fn stream_dry_run(content: &str, patch_text: &str, filename: &str) -> Option<Vec<String>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
        std::fs::write(&path, content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let (edits, _, _, _) = parse_patch(patch_text);
        let rows = try_stream_dry_run(&fc, &edits, &path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            content,
            "dry-run must not write the file"
        );
        rows
    }

    fn try_stream_on(
        content: &str,
        patch_text: &str,
        dry_run: bool,
        verbose: bool,
        emit_anchors: bool,
    ) -> (bool, String) {
        try_stream_on_file(content, patch_text, "a.txt", dry_run, verbose, emit_anchors)
    }

    fn try_stream_on_file(
        content: &str,
        patch_text: &str,
        filename: &str,
        dry_run: bool,
        verbose: bool,
        emit_anchors: bool,
    ) -> (bool, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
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
        let ops = classify(&edits).unwrap().0;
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
        let ops = classify(&edits).unwrap().0;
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
        let ops = classify(&edits).unwrap().0;
        assert_eq!(ops.len(), 1);
        assert!(matches!(
            ops[0],
            super::StreamOp::InsertAfter { line: 3, .. }
        ));
    }

    #[test]
    fn classify_accepts_unequal_swap() {
        let (edits, _, _, _) = parse_patch("SWAP 2:\n+a\nSWAP 5:\n+b");
        let ops = classify(&edits).unwrap().0;
        assert_eq!(ops.len(), 2);
        assert!(matches!(ops[0], super::StreamOp::Swap { start: 2, .. }));
        assert!(matches!(ops[1], super::StreamOp::Swap { start: 5, .. }));
        // 2 replacements for 1 deleted line: streams (range replacement).
        let (edits, _, _, _) = parse_patch("SWAP 2:\n+a\n+b");
        let ops = classify(&edits).unwrap().0;
        assert_eq!(ops.len(), 1);
        assert!(matches!(
            ops[0],
            super::StreamOp::Swap {
                start: 2,
                end: 2,
                ..
            }
        ));
        assert_eq!(ops[0].inserted_texts().len(), 2);
        // 1 replacement for 3 deleted lines: streams (shrink).
        let (edits, _, _, _) = parse_patch("SWAP 2..4:\n+a");
        let ops = classify(&edits).unwrap().0;
        assert_eq!(ops.len(), 1);
        assert!(matches!(
            ops[0],
            super::StreamOp::Swap {
                start: 2,
                end: 4,
                ..
            }
        ));
        assert_eq!(ops[0].inserted_texts().len(), 1);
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
    fn stream_patch_cancelled_leaves_file_unchanged() {
        // Cancellation (issue #133): a request cancelled before the
        // write starts aborts with CANCELLED and the atomic write never
        // renames, so the file keeps its content.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let content = big_content(5000);
        std::fs::write(&path, &content).unwrap();
        let fc = FileContent::load(&path).unwrap();
        let patch_text = format!("SWAP 2500:{}:\n+patched", hh16("line 2500", 2500));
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
        let mode = crate::context::output_mode_for(&crate::cli::Commands::Patch(cmd.clone()));
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, mode);
        let id = serde_json::json!("stream-cancel-test");
        crate::cancel::begin_request(Some(&id), None, None);
        crate::cancel::cancel_request(&id);
        let err = try_stream_patch(&mut ctx, &cmd, &fc, &edits, false).unwrap_err();
        assert_eq!(err.kind(), "CANCELLED");
        crate::cancel::end_request();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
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
    fn stream_multi_op_insert_inside_range_streams() {
        // An insert anchored inside a swapped range lands right after
        // the replacement, ordered by gap — the normal path's rebuild.
        // (Previously a fallback; the gap writer now places it.)
        let content = big_content(150);
        let patch_text = "SWAP 50..52:\n+a\n+b\n+c\nINS.PRE 51:\n+inside";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 151);
        assert_eq!(lines[49], "a");
        assert_eq!(lines[50], "b");
        assert_eq!(lines[51], "c");
        assert_eq!(lines[52], "inside");
        assert_eq!(lines[53], "line 53");
        assert_eq!(cs.edits_applied, 2);
        assert_eq!(cs.modified.len(), 3);
        assert_eq!(cs.inserted.len(), 1);
        assert_eq!(cs.inserted[0].line, 53);
        assert_eq!(cs.inserted[0].content, "inside");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_swap_matches_normal_path() {
        // SWAP.BLK with a payload that shares no line with the span:
        // the segment model and the normal path's LCS agree exactly.
        let content = block_content();
        let patch_text =
            "SWAP.BLK 107:\n+fn beta2() {\n+    let z = 0;\n+    let y = 1;\n+    let w = 2;\n+});";
        let (after, path, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 149);
        assert_eq!(lines[106], "fn beta2() {");
        assert_eq!(lines[107], "    let z = 0;");
        assert_eq!(lines[110], "});");
        assert_eq!(lines[111], "");
        assert_eq!(lines[112], "fn gamma() {");
        assert_eq!(cs.edits_applied, 1);
        assert_eq!(cs.modified.len(), 5);
        assert_eq!(cs.deleted, vec![112]);
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_blank_anchor_resolves_to_next_block() {
        // A blank-line anchor is not unresolvable: the canonical resolver
        // scans forward over blank/doc lines to the next block (beta
        // here), and the normal path does the same — so the fast path
        // takes it.
        let content = block_content();
        let patch_text = "SWAP.BLK 106:\n+x";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 145);
        assert_eq!(lines[105], "");
        assert_eq!(lines[106], "x");
        assert_eq!(lines[107], "");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(
            cs.modified, normal_cs.modified,
            "stream modified != normal-path modified"
        );
        assert_eq!(
            cs.deleted, normal_cs.deleted,
            "stream deleted != normal-path deleted"
        );
    }

    #[test]
    fn stream_block_swap_shared_boundary_lines_follow_segment_model() {
        // A replacement function usually restates the `fn … {` header
        // and the `}` closer. The normal path's LCS aligns those as
        // unchanged (1 modified + deleted [109, 110, 111]); the stream
        // path pairs front-to-front (3 modified + deleted [110, 111,
        // 112]) — the documented divergence. Bytes must still agree.
        let content = block_content();
        let patch_text = "SWAP.BLK 107:\n+fn beta() {\n+    let z = 0;\n+}";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 147);
        assert_eq!(lines[106], "fn beta() {");
        assert_eq!(lines[107], "    let z = 0;");
        assert_eq!(lines[108], "}");
        assert_eq!(cs.modified.len(), 3);
        assert_eq!(cs.modified[0].line, 107);
        assert_eq!(cs.modified[0].content, "fn beta() {");
        assert_eq!(cs.modified[1].line, 108);
        assert_eq!(cs.modified[2].line, 109);
        assert_eq!(cs.deleted, vec![110, 111, 112]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(normal_cs.modified.len(), 1);
        assert_eq!(normal_cs.modified[0].line, 108);
        assert_eq!(normal_cs.deleted, vec![109, 110, 111]);
    }

    #[test]
    fn stream_block_delete_consumes_trailing_blank() {
        let content = block_content();
        let patch_text = "DEL.BLK 107";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 143);
        assert_eq!(lines[104], "}");
        assert_eq!(lines[105], "");
        assert_eq!(lines[106], "fn gamma() {");
        assert_eq!(cs.deleted, vec![107, 108, 109, 110, 111, 112, 113]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(
            cs.modified, normal_cs.modified,
            "stream modified != normal-path modified"
        );
        // The deleted set is the segment model's (span + trailing blank).
        // An LCS diff may instead align the surviving blank with the
        // post-span blank and report the pre-span blank deleted — same
        // bytes, different deleted-line reporting.
    }

    #[test]
    fn stream_block_swap_empty_payload_deletes() {
        // `SWAP.BLK` with no body deletes the block, like `DEL.BLK`.
        let content = block_content();
        let patch_text = "SWAP.BLK 107:";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 143);
        assert_eq!(lines[106], "fn gamma() {");
        assert_eq!(cs.deleted, vec![107, 108, 109, 110, 111, 112, 113]);
    }

    #[test]
    fn stream_block_insert_after_and_before() {
        let content = block_content();
        let patch_text = "INS.BLK.POST 101:\n+// after alpha\nINS.BLK.PRE 107:\n+// before beta";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 152);
        assert_eq!(lines[105], "// after alpha");
        assert_eq!(lines[106], "");
        assert_eq!(lines[107], "// before beta");
        assert_eq!(lines[108], "fn beta() {");
        assert_eq!(cs.edits_applied, 2);
        assert_eq!(cs.inserted.len(), 2);
        assert_eq!(cs.inserted[0].line, 106);
        assert_eq!(cs.inserted[1].line, 108);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_mixed_with_simple_ops() {
        let content = block_content();
        let patch_text = "SWAP.BLK 101:\n+fn alpha2() {\n+    let q = 1;\n+});\nDEL.BLK 107\nSWAP 130:\n+changed130";
        let (after, path, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 141);
        assert_eq!(lines[100], "fn alpha2() {");
        assert_eq!(lines[101], "    let q = 1;");
        assert_eq!(lines[102], "});");
        assert_eq!(lines[104], "fn gamma() {");
        assert_eq!(lines[120], "changed130");
        assert_eq!(cs.edits_applied, 3);
        assert_eq!(cs.modified.len(), 4);
        assert_eq!(cs.modified[0].line, 101);
        assert_eq!(cs.modified[3].line, 121);
        assert_eq!(
            cs.deleted,
            vec![104, 105, 107, 108, 109, 110, 111, 112, 113]
        );
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(
            cs.modified, normal_cs.modified,
            "stream modified != normal-path modified"
        );
        // The deleted set differs by one line from the LCS diff: the LCS
        // aligns the surviving blank with the post-span blank (old 113)
        // and reports the pre-span blank (old 106) deleted, while the
        // segment model deletes the post-span blank and keeps the
        // pre-span one. Same bytes, different deleted-line reporting —
        // inherent to the segment model, documented in the CHANGELOG.
    }

    #[test]
    fn stream_block_out_of_order_patch() {
        // Ops listed bottom-up still stream, in file order.
        let content = block_content();
        let patch_text = "DEL.BLK 107\nSWAP.BLK 101:\n+fn alpha2() {\n+    let q = 1;\n+});";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 141);
        assert_eq!(lines[100], "fn alpha2() {");
        assert_eq!(lines[104], "fn gamma() {");
        assert_eq!(cs.edits_applied, 2);
    }

    #[test]
    fn stream_block_json_replace_block_via_run() {
        // Structured JSON input lowers to the same block edits and
        // streams through patch::run end to end.
        let content = block_content();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, &content).unwrap();
        let json_patch = "{\"operations\":[{\"op\":\"replace_block\",\"line\":101,\"hash\":null,\"lines\":[\"fn alpha2() {\",\"    let q = 1;\",\"});\"]}]}";
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: json_patch.to_string(),
            dry_run: false,
            safe: false,
            json: false,
            verbose: false,
            emit_anchors: false,
            strict: false,
            lock: false,
            input_format: crate::cli::InputFormat::Json,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mode = crate::context::output_mode_for(&crate::cli::Commands::Patch(cmd.clone()));
        let mut ctx = CommandContext::new(&mut stdout, &mut stderr, mode);
        crate::commands::patch::run(&mut ctx, cmd).unwrap();
        let out = String::from_utf8(stdout).unwrap();
        assert!(out.starts_with("OK "), "{out}");
        let after = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[100], "fn alpha2() {");
        assert_eq!(lines[102], "});");
        let fc = FileContent::load(&path).unwrap();
        assert!(
            out.contains(&format!("#{}", fc.hash)),
            "{out} vs {}",
            fc.hash
        );
    }

    #[test]
    fn stream_block_swap_boundary_echo_repaired() {
        // The payload restates the surviving `}` below the if-block;
        // the normal path auto-repairs it away, and the stream path
        // must land the same bytes (and surface the same warning).
        let content = nested_block_content();
        let patch_text = "SWAP.BLK 102:\n+    if cond {\n+        let y = 2;\n+    }\n+}";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[101], "    if cond {");
        assert_eq!(lines[102], "        let y = 2;");
        assert_eq!(lines[103], "    }");
        assert_eq!(lines[104], "}");
        assert_eq!(cs.modified.len(), 3);
        let warnings = crate::commands::patch::take_apply_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Auto-repaired a boundary echo")),
            "expected repair warning, got {warnings:?}"
        );
        let (normal_after, _) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
    }

    #[test]
    fn stream_block_overlap_falls_back() {
        let content = block_content();
        let (taken, after) = try_stream_on_file(
            &content,
            "SWAP.BLK 101:\n+x\nSWAP.BLK 103:\n+y",
            "a.rs",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_unresolvable_falls_back() {
        let content = block_content();
        // Filler line far from any brace: no enclosing block, and the
        // anchor is not blank/doc/signature-like, so the resolver's
        // forward scan does not apply either.
        let (taken, after) =
            try_stream_on_file(&content, "SWAP.BLK 50:\n+x", "a.rs", false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_insert_inside_span_falls_back() {
        let content = block_content();
        let (taken, after) = try_stream_on_file(
            &content,
            "SWAP.BLK 101:\n+fn alpha2() {\n+}\nINS.PRE 103:\n+inside",
            "a.rs",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_trailing_blank_covered_falls_back() {
        let content = block_content();
        // Line 113 is the blank `DEL.BLK 107` would consume; deleting
        // it explicitly in the same patch must fall back (the normal
        // path rejects the double delete when the block op comes first).
        let (taken, after) = try_stream_on_file(
            &content,
            "DEL.BLK 107\nDEL 113",
            "a.rs",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_insert_on_trailing_blank_falls_back() {
        let content = block_content();
        let (taken, after) = try_stream_on_file(
            &content,
            "DEL.BLK 107\nINS.POST 113:\n+after",
            "a.rs",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_trailing_blank_covered_by_earlier_delete_streams() {
        // The mirror of `stream_block_trailing_blank_covered_falls_back`:
        // the covering `DEL` comes *first* in patch order, so the normal
        // path skips the `DEL.BLK` consume (already-deleted) instead of
        // erroring — the span is left unextended and the patch streams.
        let content = block_content();
        let patch_text = "DEL 113\nDEL.BLK 107";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 143);
        assert_eq!(lines[106], "fn gamma() {");
        assert_eq!(cs.deleted, vec![107, 108, 109, 110, 111, 112, 113]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_trailing_blank_covered_by_earlier_swap_streams() {
        // A `SWAP` covering the blank comes first, so the normal path
        // skips the consume and the patch streams: the swap's
        // replacement pairs with the deleted span front-to-front,
        // exactly like the normal path's LCS on the wholesale region.
        let content = block_content();
        let patch_text = "SWAP 113:\n+replaced\nDEL.BLK 107";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 144);
        assert_eq!(lines[106], "replaced");
        assert_eq!(lines[107], "fn gamma() {");
        assert_eq!(cs.deleted, vec![108, 109, 110, 111, 112, 113]);
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 107);
        assert_eq!(cs.modified[0].content, "replaced");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_trailing_blank_covered_by_cut_streams() {
        // A `CUT` covering the blank never errors in the normal path —
        // it skips already-deleted members in either order — so the
        // patch streams with the `CUT` first.
        let content = block_content();
        let patch_text = "CUT 113..113 @a\nDEL.BLK 107";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 143);
        assert_eq!(lines[106], "fn gamma() {");
        assert_eq!(cs.deleted, vec![107, 108, 109, 110, 111, 112, 113]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_trailing_blank_covered_by_cut_streams_either_order() {
        // Same as above with the `CUT` second: the normal path's `CUT`
        // still skips the already-deleted blank instead of erroring, so
        // this streams too.
        let content = block_content();
        let patch_text = "DEL.BLK 107\nCUT 113..113 @a";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 143);
        assert_eq!(lines[106], "fn gamma() {");
        assert_eq!(cs.deleted, vec![107, 108, 109, 110, 111, 112, 113]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_trailing_blank_covered_by_ins_blk_span_streams() {
        // An `INS.BLK` span covering the trailing blank never deletes
        // it, so it is not coverage at all: the `DEL.BLK` consumes the
        // blank exactly as if no other block op were there.
        let content = blank_inside_outer_content();
        let patch_text = "INS.BLK.POST 101:\n+extra\nDEL.BLK 102";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 147);
        assert_eq!(lines[101], "    let y = 2;");
        assert_eq!(lines[102], "}");
        assert_eq!(lines[103], "extra");
        assert_eq!(cs.deleted, vec![102, 103, 104, 105]);
        assert_eq!(cs.inserted.len(), 1);
        assert_eq!(cs.inserted[0].line, 104);
        assert_eq!(cs.inserted[0].content, "extra");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_block_wrong_hash_falls_back() {
        let content = block_content();
        let real = crate::hash::short_hash_value16_indexed("fn beta() {", 107);
        let wrong = crate::hash::format_short_hash16(real ^ 0x5555);
        let patch_text = format!("SWAP.BLK 107:{wrong}:\n+fn beta2() {{");
        let (taken, after) = try_stream_on_file(&content, &patch_text, "a.rs", false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_anchor_out_of_range_falls_back() {
        let content = block_content();
        let (taken, after) =
            try_stream_on_file(&content, "SWAP.BLK 999:\n+x", "a.rs", false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_block_cut_falls_back() {
        // A `CUT` overlapping the block span still falls back: the
        // normal path errors there when the block op comes first in
        // patch order (already-deleted) and skips the delete when it
        // comes second, so neither outcome may be guessed. (A `CUT`
        // that merely sits next to a block span streams — see the
        // `stream_cut_put_*` tests below.)
        let content = block_content();
        let (taken, after) = try_stream_on_file(
            &content,
            "SWAP.BLK 101:\n+fn alpha2() {\n+}\nCUT 103..104",
            "a.rs",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    // ---- New in this PR: CUT/PUT streaming ----

    #[test]
    fn stream_cut_without_put_streams() {
        // A `CUT` with no `PUT` is a plain range delete.
        let content = big_content(150);
        let patch_text = "CUT 100..102";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 147);
        assert_eq!(lines[99], "line 103");
        assert_eq!(cs.edits_applied, 1);
        assert_eq!(cs.deleted, vec![100, 101, 102]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_move_down_streams() {
        let content = big_content(150);
        let patch_text = "CUT 100..102 @m\nPUT @m <110";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[99], "line 103");
        assert_eq!(lines[106], "line 100");
        assert_eq!(lines[107], "line 101");
        assert_eq!(lines[108], "line 102");
        assert_eq!(lines[109], "line 110");
        assert_eq!(cs.edits_applied, 2);
        assert_eq!(cs.deleted, vec![100, 101, 102]);
        assert_eq!(cs.inserted.len(), 3);
        assert_eq!(cs.inserted[0].line, 107);
        assert_eq!(cs.inserted[0].content, "line 100");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_move_up_streams() {
        let content = big_content(150);
        let patch_text = "CUT 100..102 @m\nPUT @m <50";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[49], "line 100");
        assert_eq!(lines[52], "line 50");
        assert_eq!(lines[102], "line 103");
        assert_eq!(cs.deleted, vec![100, 101, 102]);
        assert_eq!(cs.inserted.len(), 3);
        assert_eq!(cs.inserted[0].line, 50);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_to_head_streams() {
        // A bare `PUT` pastes at the file head (gap 0).
        let content = big_content(150);
        let patch_text = "CUT 100..102 @m\nPUT @m";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 150);
        assert_eq!(lines[0], "line 100");
        assert_eq!(lines[3], "line 1");
        assert_eq!(cs.deleted, vec![100, 101, 102]);
        assert_eq!(cs.inserted[0].line, 1);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_anonymous_register_streams() {
        // No `@name` on either side: the anonymous register.
        let content = big_content(150);
        let patch_text = "CUT 100..102\nPUT <110";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines[106], "line 100");
        assert_eq!(lines[109], "line 110");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_with_hash_streams() {
        // The `CUT` start-anchor hash is verified exactly, like `DEL`.
        let content = big_content(150);
        let hash = hh16("line 100", 100);
        let patch_text = format!("CUT 100:{hash}..102 @m\nPUT @m <110");
        let (after, _, _dir, cs) = stream_patch(&content, &patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines[106], "line 100");
        let (normal_after, normal_cs) = normal_apply(&content, &patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_crlf_streams() {
        let content = big_content(150).replace('\n', "\r\n");
        let patch_text = "CUT 100..102 @m\nPUT @m <110";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        // The oracle runs on the normalized (LF) content: `normal_apply`
        // builds its lines from the raw text, so it is only a valid
        // oracle on LF, BOM-free input.
        let (expected_lf, normal_cs) = normal_apply(&big_content(150), patch_text, "a.txt");
        let expected = crate::normalize::restore_line_endings(
            &expected_lf,
            crate::normalize::LineEnding::Crlf,
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            expected.as_bytes(),
            "stream CUT/PUT CRLF bytes != normal-path CRLF bytes"
        );
        assert!(after.ends_with("\r\n"));
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_dry_run_matches_normal() {
        let content = big_content(150);
        let patch_text = "CUT 100..102 @m\nPUT @m <110";
        let rows = stream_dry_run(&content, patch_text, "a.txt");
        assert!(rows.is_some(), "expected dry-run fast-path to be taken");
        assert_eq!(
            rows.unwrap(),
            normal_dry_run(&content, patch_text, "a.txt"),
            "stream dry-run diff != normal-path dry-run diff"
        );
    }

    #[test]
    fn stream_cut_put_emit_anchors_matches_normal() {
        // The fresh anchor listing must match too, not just the bytes.
        let content = big_content(150);
        let patch_text = "CUT 100..102 @m\nPUT @m <110";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, true);
        let (normal_after, normal_cs) = normal_apply_anchors(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_combined_with_swap_streams() {
        // A move plus an unrelated `SWAP` elsewhere in the same patch.
        let content = big_content(150);
        let patch_text = "SWAP 50:\n+repl 50\nCUT 100..102 @m\nPUT @m <110";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines[49], "repl 50");
        assert_eq!(lines[106], "line 100");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 50);
        assert_eq!(cs.deleted, vec![100, 101, 102]);
        assert_eq!(cs.inserted[0].line, 107);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_into_deleted_range_streams() {
        // The paste lands inside another op's delete range: the gap
        // model puts it at the deletion point, and both paths pair
        // the delete + insert runs front-to-front as `modified`.
        let content = big_content(150);
        let patch_text = "DEL 120..122\nCUT 100..102 @m\nPUT @m <121";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 147);
        assert_eq!(lines[116], "line 100");
        assert_eq!(lines[119], "line 123");
        assert_eq!(cs.deleted, vec![100, 101, 102]);
        assert_eq!(cs.modified.len(), 3);
        assert_eq!(cs.modified[0].line, 117);
        assert_eq!(cs.modified[0].content, "line 100");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_cut_put_into_other_cut_range_falls_back() {
        // The paste lands inside a *different* `CUT`'s range — but it
        // does NOT stream: the second cut deletes most of the
        // jumped-over run (only lines 103-104 survive), so the cut (3
        // lines) is longer than the surviving gap (2) and the normal
        // path's LCS matches the moved block instead of the gap. The
        // segment pairing would report the paste as `modified`
        // against the second cut's lines; the normal path reports the
        // gap lines as inserted and the second cut's lines as deleted.
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100..102 @a\nPUT @a <107\nCUT 105..108 @b",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_long_jump_falls_back() {
        // k = 11 cut lines, d = 4 jumped-over lines: k > d, so the LCS
        // aligns the cut block as equal and reports the jumped-over
        // lines as moved instead — the segment model disagrees.
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100..110 @m\nPUT @m <115",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_equal_jump_falls_back() {
        // k = 3, d = 3: a tie the LCS tie-break decides, so fall back
        // rather than guess which way it goes.
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100..102 @m\nPUT @m <106",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_inside_own_range_falls_back() {
        // Pasting inside the cut's own span is a net identity (the
        // LCS reports nothing) — both strictly inside it and at either
        // edge (immediately before / after the cut range).
        let content = big_content(150);
        for patch_text in [
            "CUT 100..102 @m\nPUT @m <101",
            "CUT 100..102 @m\nPUT @m <100",
            "CUT 100..102 @m\nPUT @m <103",
        ] {
            let (taken, after) = try_stream_on(&content, patch_text, false, false, false);
            assert!(!taken, "expected fallback for {patch_text}");
            assert_eq!(after, content);
        }
    }

    #[test]
    fn stream_cut_put_shared_content_falls_back() {
        // The cut block's "line 101" also occurs at line 105, inside
        // the jumped-over gap: the LCS could align the paste with
        // that line and report a different line as deleted.
        let mut lines: Vec<String> = (1..=150).map(|i| format!("line {i}")).collect();
        lines[104] = "line 101".to_string();
        let content = lines.join("\n") + "\n";
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100..102 @m\nPUT @m <110",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_double_paste_falls_back() {
        // One register pasted twice: the two pastes are byte-identical
        // copies, so the LCS aligns them arbitrarily.
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100 @m\nPUT @m <110\nPUT @m <120",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_missing_register_falls_back() {
        // No `CUT` at all: the normal path raises
        // `ClipboardMissingRegister`; the stream never guesses.
        let content = big_content(150);
        let (taken, after) = try_stream_on(&content, "PUT @nope <5", false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_before_cut_falls_back() {
        // A `PUT` before its `CUT` in patch order reads an empty
        // clipboard; the normal path raises there too.
        let content = big_content(150);
        let (taken, after) = try_stream_on(&content, "PUT @m <5\nCUT 100 @m", false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_stale_hash_falls_back() {
        // Wrong start-anchor hash on the `CUT`: the normal path owns
        // the `StaleAnchor` error.
        let content = big_content(150);
        let real = crate::hash::short_hash_value16_indexed("line 100", 100);
        let wrong = crate::hash::format_short_hash16(real ^ 0x5555);
        let patch_text = format!("CUT 100:{wrong}..102 @m\nPUT @m <110");
        let (taken, after) = try_stream_on(&content, &patch_text, false, false, false);
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_out_of_range_falls_back() {
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100..102 @m\nPUT @m <999",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_overlapping_cut_falls_back() {
        // Overlapping `CUT` ranges: the normal path's second cut
        // captures lines the first already deleted, which the stream
        // never reproduces.
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "CUT 100..105 @a\nCUT 103..106 @b",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_after_swap_falls_back() {
        // Mirrors the normal path's `p9_cut_after_swap_*` behaviour:
        // a `CUT` of a `SWAP`ed line captures the ORIGINAL line and
        // the delete is a no-op for it. The stream never reproduces
        // skip-already-deleted — overlapping ranges fall back.
        let content = big_content(150);
        let (taken, after) = try_stream_on(
            &content,
            "SWAP 100:\n+repl\nCUT 100..101 @m\nPUT @m <110",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    #[test]
    fn stream_cut_put_blank_line_falls_back() {
        // The cut line is blank, and the file has two more blank lines
        // (113, 118): the pasted blank is indistinguishable from them,
        // so the LCS could attribute the move to any blank line.
        let content = block_content();
        let (taken, after) = try_stream_on_file(
            &content,
            "CUT 106 @m\nPUT @m <110",
            "a.rs",
            false,
            false,
            false,
        );
        assert!(!taken);
        assert_eq!(after, content);
    }

    // ---- New in this PR: unequal-length SWAP ----

    #[test]
    fn stream_unequal_swap_grows_file() {
        let content = big_content(150);
        let patch_text = "SWAP 100:\n+new-a\n+new-b\n+new-c";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 152);
        assert_eq!(lines[99], "new-a");
        assert_eq!(lines[100], "new-b");
        assert_eq!(lines[101], "new-c");
        assert_eq!(lines[102], "line 101");
        assert_eq!(cs.edits_applied, 1);
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 100);
        assert_eq!(cs.modified[0].content, "new-a");
        assert_eq!(cs.inserted.len(), 2);
        assert_eq!(cs.inserted[0].line, 101);
        assert_eq!(cs.inserted[1].line, 102);
        assert!(cs.deleted.is_empty());
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_unequal_swap_shrinks_file() {
        let content = big_content(150);
        let patch_text = "SWAP 100..102:\n+only";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[99], "only");
        assert_eq!(lines[100], "line 103");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 100);
        assert_eq!(cs.modified[0].content, "only");
        assert_eq!(cs.deleted, vec![101, 102]);
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    // ---- New in this PR: line-SWAP boundary-echo repair ----

    #[test]
    fn stream_line_swap_boundary_echo_repaired() {
        // Two-sided echo on a line SWAP: the payload restates the
        // surviving `fn alpha() {` above and `}` below the range. The
        // normal path auto-repairs it away; the stream path must land
        // the same bytes (and surface the same warning). Previously the
        // stream path had no repair for line swaps at all — a latent
        // byte divergence, hidden because echo payloads are usually
        // longer than the range (and therefore fell back).
        let content = block_content();
        let patch_text = "SWAP 102..104:\n+fn alpha() {\n+    let a = 9;\n+}";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[100], "fn alpha() {");
        assert_eq!(lines[101], "    let a = 9;");
        assert_eq!(lines[102], "}");
        assert_eq!(lines[103], "");
        assert_eq!(lines[104], "fn beta() {");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 102);
        assert_eq!(cs.modified[0].content, "    let a = 9;");
        assert_eq!(cs.deleted, vec![103, 104]);
        let warnings = crate::commands::patch::take_apply_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Auto-repaired a boundary echo")),
            "expected repair warning, got {warnings:?}"
        );
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_line_swap_trailing_closer_echo_repaired() {
        // Single-sided echo: the payload's trailing `}` duplicates the
        // surviving closer below the range.
        let content = block_content();
        let patch_text = "SWAP 102..104:\n+    let a = 9;\n+}";
        let (after, _, _dir, cs) =
            stream_patch_file(&content, patch_text, "a.rs", false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[101], "    let a = 9;");
        assert_eq!(lines[102], "}");
        let warnings = crate::commands::patch::take_apply_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Auto-repaired a boundary echo")),
            "expected repair warning, got {warnings:?}"
        );
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.rs");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    // ---- New in this PR: inserts inside a line range ----

    #[test]
    fn stream_insert_inside_delete_range() {
        let content = big_content(150);
        let patch_text = "DEL 50..52\nINS.POST 51:\n+inside";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[49], "inside");
        assert_eq!(lines[50], "line 53");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 50);
        assert_eq!(cs.modified[0].content, "inside");
        assert_eq!(cs.deleted, vec![51, 52]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_insert_after_range_end() {
        // An insert anchored at the range's last line: the old writer
        // drained `InsertAfter(end)` only while `line_no == end`, but
        // that line is skipped by the range op — so it silently
        // dropped the insert. The gap writer drains it at the top of
        // the next line instead.
        let content = big_content(150);
        let patch_text = "DEL 50..52\nINS.POST 52:\n+after-end";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 148);
        assert_eq!(lines[49], "after-end");
        assert_eq!(lines[50], "line 53");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 50);
        assert_eq!(cs.modified[0].content, "after-end");
        assert_eq!(cs.deleted, vec![51, 52]);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_insert_before_range_start() {
        let content = big_content(150);
        let patch_text = "SWAP 50:\n+repl\nINS.PRE 50:\n+before";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 151);
        assert_eq!(lines[49], "before");
        assert_eq!(lines[50], "repl");
        assert_eq!(lines[51], "line 51");
        assert_eq!(cs.modified.len(), 1);
        assert_eq!(cs.modified[0].line, 50);
        assert_eq!(cs.modified[0].content, "before");
        assert_eq!(cs.inserted.len(), 1);
        assert_eq!(cs.inserted[0].line, 51);
        assert_eq!(cs.inserted[0].content, "repl");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_same_gap_inserts_keep_patch_order() {
        // `INS.PRE 51` and `INS.POST 50` share gap 50. The normal path
        // emits same-gap inserts in patch order; the old sort key
        // (`After` phase 2 after `Before` phase 0 at the *next* line)
        // always put the `POST` first — a latent ordering divergence.
        let content = big_content(150);
        let patch_text = "INS.PRE 51:\n+pre51\nINS.POST 50:\n+post50";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines.len(), 152);
        assert_eq!(lines[50], "pre51");
        assert_eq!(lines[51], "post50");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
        // And the reverse patch order reverses the lines.
        let patch_text = "INS.POST 50:\n+post50\nINS.PRE 51:\n+pre51";
        let (after, _, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines[50], "post50");
        assert_eq!(lines[51], "pre51");
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    // ---- New in this PR: CRLF / CR / BOM / mixed endings ----

    #[test]
    fn stream_crlf_round_trip() {
        let content = big_content(150).replace('\n', "\r\n");
        let patch_text = "SWAP 100:\n+replaced 100\nINS.POST 50:\n+after50";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        // The oracle runs on the normalized (LF) content: `normal_apply`
        // builds its lines from the raw text, so it is only a valid
        // oracle on LF, BOM-free input.
        let (expected_lf, normal_cs) = normal_apply(&big_content(150), patch_text, "a.txt");
        let expected = crate::normalize::restore_line_endings(
            &expected_lf,
            crate::normalize::LineEnding::Crlf,
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            expected.as_bytes(),
            "stream CRLF bytes != normal-path CRLF bytes"
        );
        assert!(after.ends_with("\r\n"));
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_bom_round_trip() {
        let content = format!("\u{feff}{}", big_content(150));
        let patch_text = "SWAP 100:\n+replaced 100";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        // Oracle on the normalized (LF, BOM-free) content — see above.
        let (expected_lf, normal_cs) = normal_apply(&big_content(150), patch_text, "a.txt");
        let expected = format!("\u{feff}{expected_lf}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            expected.as_bytes(),
            "stream BOM bytes != normal-path BOM bytes"
        );
        assert!(after.starts_with('\u{feff}'));
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_crlf_no_trailing_newline() {
        let content = (1..=150)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let patch_text = "SWAP 100:\n+replaced 100";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        // Oracle on the normalized (LF, no trailing newline) content.
        let lf = (1..=150)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (expected_lf, normal_cs) = normal_apply(&lf, patch_text, "a.txt");
        let expected = crate::normalize::restore_line_endings(
            &expected_lf,
            crate::normalize::LineEnding::Crlf,
        );
        assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
        assert!(!after.ends_with("\r\n"));
        assert!(after.ends_with("line 150"));
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_bom_only_after_delete_all() {
        // Deleting every line of a BOM file leaves the BOM alone — not
        // a lone newline (the trailing-newline flag must not leak
        // through when the result is empty).
        let content = format!("\u{feff}{}", big_content(150));
        let patch_text = "DEL 1..150";
        let (_after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "\u{feff}".as_bytes(),
            "delete-all on a BOM file must leave only the BOM"
        );
        assert_eq!(cs.line_count, 0);
        assert_eq!(
            cs.file_hash,
            crate::hash::compute_file_hash(""),
            "hash of an emptied file is the hash of empty text"
        );
        // Oracle on the normalized (LF, BOM-free) content.
        let (normal_after, normal_cs) = normal_apply(&big_content(150), patch_text, "a.txt");
        assert_eq!(normal_after, "");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_delete_all_lines() {
        let content = big_content(150);
        let patch_text = "DEL 1..150";
        let (after, _path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        assert_eq!(after, "");
        assert_eq!(cs.line_count, 0);
        assert_eq!(cs.deleted.len(), 150);
        let (normal_after, normal_cs) = normal_apply(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    #[test]
    fn stream_mixed_endings_canonicalized() {
        // Mostly-LF file with two CRLF lines: the write-back uses the
        // dominant (LF) ending for every line, exactly like the normal
        // path (which warns; the stream path emits the same warning).
        let content = big_content(150)
            .replacen("line 10\n", "line 10\r\n", 1)
            .replacen("line 20\n", "line 20\r\n", 1);
        assert!(crate::normalize::has_mixed_line_endings(&content));
        let patch_text = "SWAP 100:\n+replaced 100";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, false);
        // Oracle on the normalized (LF) content — see the CRLF test.
        let (expected_lf, normal_cs) = normal_apply(&big_content(150), patch_text, "a.txt");
        assert_eq!(std::fs::read(&path).unwrap(), expected_lf.as_bytes());
        assert!(!after.contains('\r'));
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
    }

    // ---- New in this PR: dry-run, verbose, --emit-anchors ----

    #[test]
    fn stream_dry_run_matches_normal() {
        let content = big_content(150);
        let patch_text = "SWAP 50..52:\n+a\n+b\n+c\nINS.PRE 51:\n+inside\nSWAP 100:\n+repl100";
        let rows = stream_dry_run(&content, patch_text, "a.txt");
        assert!(rows.is_some(), "dry-run must stream");
        assert_eq!(rows.unwrap(), normal_dry_run(&content, patch_text, "a.txt"));
    }

    #[test]
    fn stream_dry_run_crlf_matches_normal() {
        // The dry-run diff is over normalized text, so a CRLF file
        // diffs exactly like its LF form.
        let content = big_content(150).replace('\n', "\r\n");
        let patch_text = "SWAP 100:\n+replaced 100";
        let rows = stream_dry_run(&content, patch_text, "a.txt");
        assert!(rows.is_some(), "dry-run must stream");
        assert_eq!(rows.unwrap(), normal_dry_run(&content, patch_text, "a.txt"));
    }

    #[test]
    fn stream_dry_run_via_run_matches_normal() {
        // End to end through patch::run: the printed text diff is the
        // normal dry-run's rows.
        let content = big_content(150);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let patch_text = "SWAP 100:\n+replaced 100";
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text.to_string(),
            dry_run: true,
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
        let expected: String = normal_dry_run(&content, patch_text, "a.txt")
            .iter()
            .map(|r| format!("{r}\n"))
            .collect();
        assert_eq!(String::from_utf8(stdout).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn stream_verbose_via_run_matches_normal() {
        // End to end through patch::run: verbose mode streams now, and
        // the renderer re-loads the just-written file for the dump —
        // byte-identical to the normal path's full-file listing.
        let content = big_content(150);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let patch_text = "SWAP 100:\n+replaced 100";
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text.to_string(),
            dry_run: false,
            safe: false,
            json: false,
            verbose: true,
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
        let (expected_text, _) = normal_apply(&content, patch_text, "a.txt");
        let hash = crate::hash::compute_file_hash(&expected_text);
        let mut expected = format!("[{}#{}]\n", path.display(), hash);
        for (i, line) in expected_text.lines().enumerate() {
            let h = crate::hash::format_short_hash16(crate::hash::short_hash_value16_indexed(
                line,
                i + 1,
            ));
            expected.push_str(&format!("{}:{}|{}\n", i + 1, h, line));
        }
        assert_eq!(String::from_utf8(stdout).unwrap(), expected);
    }

    #[test]
    fn stream_emit_anchors_matches_normal() {
        let content = big_content(150);
        let patch_text = "SWAP 100:\n+replaced 100\nINS.POST 50:\n+after50";
        let (after, path, _dir, cs) = stream_patch(&content, patch_text, false, false, true);
        let (normal_after, normal_cs) = normal_apply_anchors(&content, patch_text, "a.txt");
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs, normal_cs, "stream changeset != normal-path changeset");
        assert_eq!(cs.updated_anchors.len(), 151);
        // INS.POST 50 shifts the swap down one line: old line 100
        // lands on new line 101 (index 100); new line 100 is old line 99.
        assert_eq!(cs.updated_anchors[99].content, "line 99");
        assert_eq!(cs.updated_anchors[99].line, 100);
        assert_eq!(cs.updated_anchors[100].content, "replaced 100");
        assert_eq!(cs.updated_anchors[100].line, 101);
        assert_eq!(cs.updated_anchors[50].content, "after50");
        assert_eq!(cs.updated_anchors[50].line, 51);
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
    }

    #[test]
    fn stream_emit_anchors_json_via_run() {
        // End to end through patch::run: the JSON payload carries the
        // full fresh anchor listing, streamed piecewise.
        let content = big_content(150);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, &content).unwrap();
        let patch_text = "SWAP 100:\n+replaced 100";
        let cmd = crate::cli::PatchCmd {
            file: path.clone(),
            patch: patch_text.to_string(),
            dry_run: false,
            safe: false,
            json: true,
            verbose: false,
            emit_anchors: true,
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
        let payload: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(payload["success"], true);
        let anchors = payload["updated_anchors"].as_array().unwrap();
        assert_eq!(anchors.len(), 150);
        assert_eq!(anchors[99]["content"], "replaced 100");
        assert_eq!(anchors[99]["n"], 100);
        assert_eq!(anchors[0]["content"], "line 1");
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(payload["hash"], fc.hash);
    }

    // ---- New in this PR: changeset cap ----

    #[test]
    fn changeset_cap_truncates_per_category() {
        // A wholesale rewrite (1200 lines replaced) reports only the
        // first 1000 modified rows, exactly like the normal path's
        // `compute_changeset`, and warns once.
        let _ = crate::commands::patch::take_apply_warnings();
        let replacement: Vec<String> = (1..=1200).map(|i| format!("new {i}")).collect();
        let ops = vec![super::StreamOp::Swap {
            start: 1,
            end: 1200,
            expected_first: None,
            expected_last: None,
            replacement,
        }];
        let cs = changeset_for(&ops, "abcd".to_string(), 1200, 1200, Vec::new());
        assert_eq!(cs.modified.len(), 1000);
        assert_eq!(cs.modified[0].line, 1);
        assert_eq!(cs.modified[0].content, "new 1");
        assert_eq!(cs.modified[999].line, 1000);
        assert_eq!(cs.modified[999].content, "new 1000");
        assert!(cs.inserted.is_empty());
        assert!(cs.deleted.is_empty());
        assert_eq!(cs.edits_applied, 1);
        let warnings = crate::commands::patch::take_apply_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("changeset truncated: 200 changed lines")),
            "expected truncation warning, got {warnings:?}"
        );
    }

    #[test]
    fn stream_changeset_cap_matches_normal() {
        // 1200 one-line swaps: both paths cap `modified` at 1000 and
        // warn with the same text.
        let content = big_content(1200);
        let patch_text = (1..=1200)
            .map(|i| format!("SWAP {i}:\n+new {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (after, path, _dir, cs) = stream_patch(&content, &patch_text, false, false, false);
        let stream_warnings = crate::commands::patch::take_apply_warnings();
        assert!(
            stream_warnings
                .iter()
                .any(|w| w.contains("changeset truncated: 200 changed lines")),
            "expected stream truncation warning, got {stream_warnings:?}"
        );
        assert_eq!(cs.modified.len(), 1000);
        assert_eq!(cs.modified[0].line, 1);
        assert_eq!(cs.modified[999].line, 1000);
        let (normal_after, normal_cs) = normal_apply(&content, &patch_text, "a.txt");
        let normal_warnings = crate::commands::patch::take_apply_warnings();
        assert!(
            normal_warnings
                .iter()
                .any(|w| w.contains("changeset truncated: 200 changed lines")),
            "expected normal truncation warning, got {normal_warnings:?}"
        );
        assert_eq!(after, normal_after, "stream bytes != normal-path bytes");
        assert_eq!(cs.modified, normal_cs.modified);
        assert_eq!(cs.inserted, normal_cs.inserted);
        assert_eq!(cs.deleted, normal_cs.deleted);
        let fc = FileContent::load(&path).unwrap();
        assert_eq!(cs.file_hash, fc.hash, "fast-path hash != read hash");
    }
}
