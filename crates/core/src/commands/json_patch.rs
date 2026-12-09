//! Structured JSON patch input (refs #133).
//!
//! A JSON alternative to the text DSL for agents that build patches
//! programmatically: no `+`-prefix escaping, no anchor syntax to memorize,
//! and schema validation that names the offending operation instead of
//! failing the whole patch with a line number.
//!
//! Document shape: `{"operations": [...]}`. Each operation lowers to the
//! same [`Edit`]s the DSL parser produces for the equivalent text op, so
//! the applier, streaming fast-path, strict mode, warnings, and output are
//! identical — the JSON layer is purely a different front-end.
//!
//! ```json
//! {"operations": [
//!   {"op": "swap", "line": 5, "hash": "abcd", "lines": ["new line"]},
//!   {"op": "delete", "line": 10, "hash": "1234"},
//!   {"op": "insert", "at": "after", "line": 3, "hash": "5678", "lines": ["x"]},
//!   {"op": "insert", "at": "bof", "lines": ["header"]},
//!   {"op": "swap_range", "from": 2, "to": 4, "hash": "ab", "end_hash": "cd", "lines": ["a", "b"]},
//!   {"op": "replace_block", "line": 4, "hash": "abcd", "lines": ["fn f() {", "}"]}
//! ]}
//! ```
//!
//! Rules, mirroring the DSL:
//! - `hash` / `end_hash` are 2-hex (v1) or 4-hex (v2) anchor hashes. An op
//!   without `hash` anchors by bare line number and produces the same
//!   hashless-anchor warning the DSL does, so `--strict` rejects it.
//! - `swap` with an empty `lines` array deletes the line, like `SWAP N:`
//!   with no body. An empty `insert` payload is ignored, like the DSL.
//! - `line` / `from` / `to` are 1-based; `from` must be `<= to`.
//! - `at` is `before` | `after` | `bof` | `eof`; `line` is required for
//!   before/after and forbidden for bof/eof (as is `hash` there).
//! - CUT/PUT register moves are not expressible here yet — use the text
//!   DSL for them.

use serde::Deserialize;

use crate::error::HashlineError;
use crate::hash::{AnchorHash, parse_short_hash};
use crate::messages::HASHLESS_ANCHOR_WARNING;
use crate::types::{Anchor, BlockMode, Cursor, Edit, InsertMode};

/// Top-level structured patch document.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonPatchDoc {
    pub operations: Vec<JsonOp>,
}

/// One structured operation. `deny_unknown_fields` on every variant means
/// a misplaced field (e.g. `lines` on a `delete`) is a hard error naming
/// the field, not a silently dropped value.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum JsonOp {
    #[serde(rename = "swap")]
    Swap {
        line: usize,
        hash: Option<String>,
        lines: Option<Vec<String>>,
    },
    #[serde(rename = "swap_range")]
    SwapRange {
        from: usize,
        to: usize,
        hash: Option<String>,
        end_hash: Option<String>,
        lines: Option<Vec<String>>,
    },
    #[serde(rename = "delete")]
    Delete { line: usize, hash: Option<String> },
    #[serde(rename = "delete_range")]
    DeleteRange {
        from: usize,
        to: usize,
        hash: Option<String>,
        end_hash: Option<String>,
    },
    #[serde(rename = "insert")]
    Insert {
        at: InsertAt,
        line: Option<usize>,
        hash: Option<String>,
        lines: Option<Vec<String>>,
    },
    #[serde(rename = "replace_block")]
    ReplaceBlock {
        line: usize,
        hash: Option<String>,
        lines: Option<Vec<String>>,
    },
    #[serde(rename = "delete_block")]
    DeleteBlock { line: usize, hash: Option<String> },
    #[serde(rename = "insert_block_after")]
    InsertBlockAfter {
        line: usize,
        hash: Option<String>,
        lines: Option<Vec<String>>,
    },
    #[serde(rename = "insert_block_before")]
    InsertBlockBefore {
        line: usize,
        hash: Option<String>,
        lines: Option<Vec<String>>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum InsertAt {
    Before,
    After,
    Bof,
    Eof,
}

/// Parse a structured patch document from its JSON text (CLI
/// `--input-format json`). JSON syntax errors surface as
/// [`HashlineError::Json`]; semantic errors (unknown op, bad hash, line 0,
/// missing/extra fields) as [`HashlineError::PatchRejected`] naming the
/// 1-based operation index.
pub fn parse_json_patch(input: &str) -> Result<(Vec<Edit>, Vec<String>), HashlineError> {
    let doc: JsonPatchDoc = serde_json::from_str(input)?;
    lower(doc.operations)
}

/// Parse the MCP `operations` array (already a JSON value) into edits.
pub fn parse_json_operations(
    value: &serde_json::Value,
) -> Result<(Vec<Edit>, Vec<String>), HashlineError> {
    let ops: Vec<JsonOp> = serde_json::from_value(value.clone())?;
    lower(ops)
}

fn rejected(op_index: usize, reason: String) -> HashlineError {
    HashlineError::PatchRejected {
        reason: format!("operation {op_index}: {reason}").into_boxed_str(),
    }
}

fn parse_hash(
    op_index: usize,
    hash: &Option<String>,
    what: &str,
) -> Result<Option<AnchorHash>, HashlineError> {
    match hash {
        None => Ok(None),
        Some(h) => parse_short_hash(h)
            .ok_or_else(|| {
                rejected(
                    op_index,
                    format!("{what} '{h}' is not a 2- or 4-hex anchor hash (N:hh / N:hhhh)"),
                )
            })
            .map(Some),
    }
}

fn check_line(op_index: usize, line: usize, what: &str) -> Result<(), HashlineError> {
    if line == 0 {
        return Err(rejected(
            op_index,
            format!("{what} is 0; line numbers are 1-based"),
        ));
    }
    Ok(())
}

fn check_range(op_index: usize, from: usize, to: usize) -> Result<(), HashlineError> {
    check_line(op_index, from, "range start")?;
    check_line(op_index, to, "range end")?;
    if from > to {
        return Err(rejected(
            op_index,
            format!("range start ({from}) is after range end ({to})"),
        ));
    }
    Ok(())
}

fn require_lines(
    op_index: usize,
    lines: Option<Vec<String>>,
    what: &str,
) -> Result<Vec<String>, HashlineError> {
    lines.ok_or_else(|| rejected(op_index, format!("{what} requires a 'lines' array")))
}

/// Lower structured operations to the same [`Edit`]s the DSL parser
/// produces — same decomposition (one `Insert` per replacement line +
/// one `Delete` per consumed line), same hash placement (start hash on
/// the first `Delete`, end hash on the last), same `line_num`/`index`
/// numbering (operation position / global edit counter).
fn lower(ops: Vec<JsonOp>) -> Result<(Vec<Edit>, Vec<String>), HashlineError> {
    let mut edits: Vec<Edit> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut hashless = false;
    let mut index = 0usize;

    for (pos, op) in ops.into_iter().enumerate() {
        let op_index = pos + 1;
        let line_num = op_index;
        match op {
            JsonOp::Swap { line, hash, lines } => {
                check_line(op_index, line, "line")?;
                let h = parse_hash(op_index, &hash, "hash")?;
                if h.is_none() {
                    hashless = true;
                }
                let payloads = require_lines(op_index, lines, "swap")?;
                push_replace(
                    &mut edits, &mut index, line_num, line, line, h, None, payloads,
                );
            }
            JsonOp::SwapRange {
                from,
                to,
                hash,
                end_hash,
                lines,
            } => {
                check_range(op_index, from, to)?;
                let h = parse_hash(op_index, &hash, "hash")?;
                let eh = parse_hash(op_index, &end_hash, "end_hash")?;
                if h.is_none() {
                    hashless = true;
                }
                let payloads = require_lines(op_index, lines, "swap_range")?;
                push_replace(&mut edits, &mut index, line_num, from, to, h, eh, payloads);
            }
            JsonOp::Delete { line, hash } => {
                check_line(op_index, line, "line")?;
                let h = parse_hash(op_index, &hash, "hash")?;
                if h.is_none() {
                    hashless = true;
                }
                push_deletes(&mut edits, &mut index, line_num, line, line, h, None);
            }
            JsonOp::DeleteRange {
                from,
                to,
                hash,
                end_hash,
            } => {
                check_range(op_index, from, to)?;
                let h = parse_hash(op_index, &hash, "hash")?;
                let eh = parse_hash(op_index, &end_hash, "end_hash")?;
                if h.is_none() {
                    hashless = true;
                }
                push_deletes(&mut edits, &mut index, line_num, from, to, h, eh);
            }
            JsonOp::Insert {
                at,
                line,
                hash,
                lines,
            } => {
                let payloads = require_lines(op_index, lines, "insert")?;
                if payloads.is_empty() {
                    // The DSL ignores an empty insert payload; do the same.
                    continue;
                }
                let (cursor, expected) = match at {
                    InsertAt::Before | InsertAt::After => {
                        let l = line.ok_or_else(|| {
                            rejected(
                                op_index,
                                "insert 'before'/'after' requires 'line'".to_string(),
                            )
                        })?;
                        check_line(op_index, l, "line")?;
                        let h = parse_hash(op_index, &hash, "hash")?;
                        if h.is_none() {
                            hashless = true;
                        }
                        let cursor = if at == InsertAt::Before {
                            Cursor::BeforeAnchor(Anchor { line: l })
                        } else {
                            Cursor::AfterAnchor(Anchor { line: l })
                        };
                        (cursor, h)
                    }
                    InsertAt::Bof | InsertAt::Eof => {
                        if line.is_some() {
                            return Err(rejected(
                                op_index,
                                "insert 'bof'/'eof' takes no 'line'".to_string(),
                            ));
                        }
                        if hash.is_some() {
                            return Err(rejected(
                                op_index,
                                "insert 'bof'/'eof' takes no 'hash'".to_string(),
                            ));
                        }
                        (
                            if at == InsertAt::Bof {
                                Cursor::Bof
                            } else {
                                Cursor::Eof
                            },
                            None,
                        )
                    }
                };
                for text in &payloads {
                    edits.push(Edit::Insert {
                        cursor: cursor.clone(),
                        text: text.clone(),
                        line_num,
                        index,
                        mode: None,
                        block_start: None,
                        expected_hash: expected,
                    });
                    index += 1;
                }
            }
            JsonOp::ReplaceBlock { line, hash, lines } => {
                check_line(op_index, line, "line")?;
                let h = parse_hash(op_index, &hash, "hash")?;
                if h.is_none() {
                    hashless = true;
                }
                let payloads = require_lines(op_index, lines, "replace_block")?;
                edits.push(Edit::Block {
                    anchor: Anchor { line },
                    payloads,
                    line_num,
                    index,
                    mode: None,
                    expected_hash: h,
                });
                index += 1;
            }
            JsonOp::DeleteBlock { line, hash } => {
                check_line(op_index, line, "line")?;
                let h = parse_hash(op_index, &hash, "hash")?;
                if h.is_none() {
                    hashless = true;
                }
                edits.push(Edit::Block {
                    anchor: Anchor { line },
                    payloads: Vec::new(),
                    line_num,
                    index,
                    mode: None,
                    expected_hash: h,
                });
                index += 1;
            }
            JsonOp::InsertBlockAfter { line, hash, lines } => {
                check_line(op_index, line, "line")?;
                let h = parse_hash(op_index, &hash, "hash")?;
                if h.is_none() {
                    hashless = true;
                }
                let payloads = require_lines(op_index, lines, "insert_block_after")?;
                if payloads.is_empty() {
                    warnings.push(format!(
                        "line {line_num}: INS.BLK.POST with no payload lines was ignored"
                    ));
                    continue;
                }
                edits.push(Edit::Block {
                    anchor: Anchor { line },
                    payloads,
                    line_num,
                    index,
                    mode: Some(BlockMode::InsertAfter),
                    expected_hash: h,
                });
                index += 1;
            }
            JsonOp::InsertBlockBefore { line, hash, lines } => {
                check_line(op_index, line, "line")?;
                let h = parse_hash(op_index, &hash, "hash")?;
                if h.is_none() {
                    hashless = true;
                }
                let payloads = require_lines(op_index, lines, "insert_block_before")?;
                if payloads.is_empty() {
                    warnings.push(format!(
                        "line {line_num}: INS.BLK.PRE with no payload lines was ignored"
                    ));
                    continue;
                }
                edits.push(Edit::Block {
                    anchor: Anchor { line },
                    payloads,
                    line_num,
                    index,
                    mode: Some(BlockMode::InsertBefore),
                    expected_hash: h,
                });
                index += 1;
            }
        }
    }

    if hashless {
        warnings.push(HASHLESS_ANCHOR_WARNING.to_owned());
    }
    Ok((edits, warnings))
}

/// A replacement (or a delete when `payloads` is empty): one replacement
/// `Insert` per payload line, then one `Delete` per consumed line —
/// exactly the DSL `SWAP` decomposition.
#[allow(clippy::too_many_arguments)]
fn push_replace(
    edits: &mut Vec<Edit>,
    index: &mut usize,
    line_num: usize,
    start: usize,
    end: usize,
    hash: Option<AnchorHash>,
    end_hash: Option<AnchorHash>,
    payloads: Vec<String>,
) {
    if payloads.is_empty() {
        push_deletes(edits, index, line_num, start, end, hash, end_hash);
        return;
    }
    let cursor = Cursor::BeforeAnchor(Anchor { line: start });
    for text in &payloads {
        edits.push(Edit::Insert {
            cursor: cursor.clone(),
            text: text.clone(),
            line_num,
            index: *index,
            mode: Some(InsertMode::Replacement),
            block_start: None,
            expected_hash: None,
        });
        *index += 1;
    }
    push_deletes(edits, index, line_num, start, end, hash, end_hash);
}

/// One `Delete` per line; the start hash binds the first line, the end
/// hash (when present) binds the last — the DSL range rule.
fn push_deletes(
    edits: &mut Vec<Edit>,
    index: &mut usize,
    line_num: usize,
    start: usize,
    end: usize,
    hash: Option<AnchorHash>,
    end_hash: Option<AnchorHash>,
) {
    for line in start..=end {
        let expected_hash = if line == start {
            hash
        } else if line == end {
            end_hash
        } else {
            None
        };
        edits.push(Edit::Delete {
            anchor: Anchor { line },
            line_num,
            index: *index,
            expected_hash,
        });
        *index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_patch;

    /// JSON and DSL must lower to the *same* edits for the equivalent op,
    /// except `line_num`: the DSL counts patch-text lines (so the second op
    /// in a multi-op patch has a line number past its payload), while JSON
    /// numbers operations 1..=n. The numbering only feeds error messages
    /// and op counting, where 1..=n is the right semantic for JSON.
    fn normalize_line_num(edit: &Edit) -> Edit {
        let mut e = edit.clone();
        match &mut e {
            Edit::Insert { line_num, .. }
            | Edit::Delete { line_num, .. }
            | Edit::Block { line_num, .. }
            | Edit::Cut { line_num, .. }
            | Edit::Paste { line_num, .. } => *line_num = 0,
        }
        e
    }

    fn assert_same_as_dsl(json: &str, dsl: &str) {
        let (je, jw) = parse_json_patch(json).unwrap();
        let (de, _dw, _fo, aborted) = parse_patch(dsl);
        assert!(!aborted, "DSL fixture aborted: {dsl}");
        let je_norm: Vec<Edit> = je.iter().map(normalize_line_num).collect();
        let de_norm: Vec<Edit> = de.iter().map(normalize_line_num).collect();
        assert_eq!(je_norm, de_norm, "JSON {json} vs DSL {dsl}");
        // JSON line numbers are the 1-based operation positions: every
        // edit from operation k carries line_num k (a swap lowers to two
        // edits with the same line_num). The distinct line numbers, in
        // order, must be exactly 1..=n with no gaps.
        let mut seen: Vec<usize> = Vec::new();
        for e in &je {
            let ln = match e {
                Edit::Insert { line_num, .. }
                | Edit::Delete { line_num, .. }
                | Edit::Block { line_num, .. }
                | Edit::Cut { line_num, .. }
                | Edit::Paste { line_num, .. } => *line_num,
            };
            if seen.last() != Some(&ln) {
                seen.push(ln);
            }
        }
        let expected: Vec<usize> = (1..=seen.len()).collect();
        assert_eq!(
            seen, expected,
            "JSON {json}: line numbers are not 1..=n op positions"
        );
        assert!(jw.is_empty(), "unexpected JSON warnings for {json}: {jw:?}");
    }

    #[test]
    fn swap_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"swap","line":5,"hash":"abcd","lines":["new"]}]}"#,
            "SWAP 5:abcd:\n+new",
        );
    }

    #[test]
    fn swap_v1_hash_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"swap","line":5,"hash":"ab","lines":["new"]}]}"#,
            "SWAP 5:ab:\n+new",
        );
    }

    #[test]
    fn swap_empty_lines_is_delete_like_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"swap","line":5,"hash":"abcd","lines":[]}]}"#,
            "SWAP 5:abcd:",
        );
    }

    #[test]
    fn swap_range_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"swap_range","from":2,"to":4,"hash":"ab","end_hash":"cd","lines":["a","b"]}]}"#,
            "SWAP 2:ab..4:cd:\n+a\n+b",
        );
    }

    #[test]
    fn delete_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"delete","line":10,"hash":"1234"}]}"#,
            "DEL 10:1234",
        );
    }

    #[test]
    fn delete_range_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"delete_range","from":2,"to":4,"hash":"ab","end_hash":"cd"}]}"#,
            "DEL 2:ab..4:cd",
        );
    }

    #[test]
    fn insert_after_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"insert","at":"after","line":3,"hash":"5678","lines":["x","y"]}]}"#,
            "INS.POST 3:5678:\n+x\n+y",
        );
    }

    #[test]
    fn insert_before_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"insert","at":"before","line":3,"hash":"5678","lines":["x"]}]}"#,
            "INS.PRE 3:5678:\n+x",
        );
    }

    #[test]
    fn insert_bof_and_eof_match_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"insert","at":"bof","lines":["head"]},{"op":"insert","at":"eof","lines":["tail"]}]}"#,
            "INS.HEAD:\n+head\nINS.TAIL:\n+tail",
        );
    }

    #[test]
    fn replace_block_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"replace_block","line":4,"hash":"abcd","lines":["fn f() {","}"]}]}"#,
            "SWAP.BLK 4:abcd:\n+fn f() {\n+}",
        );
    }

    #[test]
    fn delete_block_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"delete_block","line":4,"hash":"abcd"}]}"#,
            "DEL.BLK 4:abcd",
        );
    }

    #[test]
    fn insert_block_after_matches_dsl() {
        assert_same_as_dsl(
            r#"{"operations":[{"op":"insert_block_after","line":4,"hash":"abcd","lines":["x"]}]}"#,
            "INS.BLK.POST 4:abcd:\n+x",
        );
    }

    #[test]
    fn hashless_op_warns_like_dsl() {
        let (_edits, warnings) =
            parse_json_patch(r#"{"operations":[{"op":"delete","line":10}]}"#).unwrap();
        assert!(warnings.contains(&HASHLESS_ANCHOR_WARNING.to_string()));
    }

    #[test]
    fn invalid_json_is_json_error() {
        assert!(matches!(
            parse_json_patch("{not json"),
            Err(HashlineError::Json(_))
        ));
    }

    #[test]
    fn unknown_op_is_rejected() {
        let err = parse_json_patch(r#"{"operations":[{"op":"explode","line":1}]}"#).unwrap_err();
        assert!(matches!(err, HashlineError::Json(_)), "{err}");
    }

    #[test]
    fn bad_hash_is_rejected_with_op_index() {
        let err = parse_json_patch(r#"{"operations":[{"op":"delete","line":1,"hash":"xyz"}]}"#)
            .unwrap_err();
        assert!(matches!(err, HashlineError::PatchRejected { .. }), "{err}");
        assert!(err.to_string().contains("operation 1"), "{err}");
    }

    #[test]
    fn line_zero_is_rejected() {
        let err = parse_json_patch(r#"{"operations":[{"op":"delete","line":0}]}"#).unwrap_err();
        assert!(matches!(err, HashlineError::PatchRejected { .. }), "{err}");
    }

    #[test]
    fn reversed_range_is_rejected() {
        let err = parse_json_patch(r#"{"operations":[{"op":"delete_range","from":5,"to":2}]}"#)
            .unwrap_err();
        assert!(matches!(err, HashlineError::PatchRejected { .. }), "{err}");
    }

    #[test]
    fn insert_bof_with_line_is_rejected() {
        let err = parse_json_patch(
            r#"{"operations":[{"op":"insert","at":"bof","line":1,"lines":["x"]}]}"#,
        )
        .unwrap_err();
        assert!(matches!(err, HashlineError::PatchRejected { .. }), "{err}");
    }

    #[test]
    fn swap_without_lines_is_rejected() {
        let err =
            parse_json_patch(r#"{"operations":[{"op":"swap","line":1,"hash":"ab"}]}"#).unwrap_err();
        assert!(matches!(err, HashlineError::PatchRejected { .. }), "{err}");
    }

    #[test]
    fn delete_with_lines_is_rejected() {
        let err = parse_json_patch(r#"{"operations":[{"op":"delete","line":1,"lines":["x"]}]}"#)
            .unwrap_err();
        assert!(matches!(err, HashlineError::Json(_)), "{err}");
    }
}
