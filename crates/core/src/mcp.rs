//! MCP (Model Context Protocol) server for hashline.
//!
//! Runs over stdio and exposes hashline operations as MCP tools, plus
//! files as `hashline://file/<path>` resources (resources/list,
//! resources/read). Supports: initialize, tools/list, tools/call for
//! all hashline operations, prompts, cancellation, progress — and, when
//! the client declares the roots capability, the server asks the client
//! for its workspace roots (`roots/list`) and scopes `resources/list`
//! to them (see the roots section below). Input arrives either
//! `Content-Length` framed or newline-delimited; both are accepted.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::McpCmd;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash;
use crate::normalize::restore_line_endings;
use crate::parser::parse_patch;

/// Split normalized text into lines, discarding the trailing empty segment
/// that split('\n') produces when the text ends with '\n'.
fn split_text(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_newline = text.ends_with('\n');
    let parts: Vec<&str> = text.split('\n').collect();
    let mut lines: Vec<String> = parts.iter().map(|s| s.to_string()).collect();
    if trailing_newline && lines.last().map(|s| s.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    (lines, trailing_newline)
}

fn join_lines(lines: &[String], trailing_newline: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }
    if trailing_newline {
        lines.join("\n") + "\n"
    } else {
        lines.join("\n")
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct JsonRpcRequest {
    #[serde(default)]
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// `None` = notification (no `id` member — no response). `Some(Value)`
    /// = request to answer, including `Some(Value::Null)` for an explicit
    /// `"id": null`, which JSON-RPC requires be echoed back as `"id": null`.
    #[serde(default)]
    pub id: Option<Value>,
}

impl<'de> Deserialize<'de> for JsonRpcRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("JSON-RPC request must be an object"))?;
        let method = obj
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| serde::de::Error::custom("missing 'method' member"))?;
        // `Option<Value>` field deserialization cannot distinguish an absent
        // `id` (notification) from `"id": null` (a request that must be
        // answered) — both collapse to `None`, which silently dropped every
        // null-id request. Inspect the object directly instead.
        let id = obj.get("id").cloned();
        Ok(JsonRpcRequest {
            jsonrpc: obj
                .get("jsonrpc")
                .and_then(Value::as_str)
                .unwrap_or("2.0")
                .to_string(),
            method: method.to_string(),
            params: obj.get("params").cloned(),
            id,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

// ---------------------------------------------------------------------------
// MCP instructions — advertised during initialize so hosts auto-inject them
// into every agent session (issue #107).
// ---------------------------------------------------------------------------

const MCP_INSTRUCTIONS: &str = "\
Use hashline tools for hash-anchored edits rather than str_replace-style matching.
Workflow:
1. Call read with {\"file\":\"path\"} and inspect the content.
2. Call patch with the same file and a textual patch string, or a
   structured `operations` array. Put multiple operations in one call.
3. Verify the result and inspect any warnings. For another edit, use the
   full fresh listing returned by default with each patch, or call read
   again. Use `search` to find lines by content without reading the whole
   file, and `verify` to check anchors are still fresh before patching.

Critical rules:
- Copy 1-based N:hhhh anchors from the latest read; never invent or adjust hashes.
  The [path#HASH] header is a file tag, not a line anchor. Hash validation is
  limited to supplied anchors, not every line or the whole file.
- Prefix every payload line with + and preserve indentation after it. Do not
  include read-output prefixes or repeat unchanged boundary lines.
- Batch independent, non-overlapping edits using the same pre-edit coordinates.
  Inspect block boundaries with find_block before using block operations.
- On stale anchors or invalid targets, read again, reassess, and rebuild the
  patch; never bypass the error by stripping hashes.

Tools: read, patch, write, find_block, search, verify, remove_file, rename_file.
Use write for new files, patch for existing-file edits. See patch's parameter
schema for grammar, payload escaping, MCP examples, results and write limits.

Resources: files this server has seen are also addressable as
hashline://file/<path> URIs — resources/list discovers them and
resources/read returns the same anchored [path#HASH] + N:hhhh|content
listing as read, so its anchors can be used in patch directly. The path
in a URI is percent-encoded (#, ?, spaces and non-ASCII as %XX; / stays
the separator).

Roots: when the client declares the roots capability in initialize,
the server asks for the workspace roots (roots/list) and resources/list
only advertises files under those roots; a client that never answers
leaves resources/list unscoped. Tools and resources/read are not
restricted by roots — roots are advisory boundaries, not access control.

Protocol: prompts/list offers guided workflows (edit-with-anchors,
multi-file-edit, find-and-patch). Cancel a long request with
notifications/cancelled — the server checks for cancellation at chunk
boundaries while streaming patches and reads; a cancelled request
answers -32800, and a patch cancelled mid-write leaves the file
unchanged (the write is atomic). Pass progressToken in _meta to
receive notifications/progress during long reads and patches.";

const MCP_PATCH_FORMAT: &str = r#"Textual operations separated by newlines. Headers use 1-based line numbers; copy N:hhhh from read for hash validation at N (v1 N:hh anchors are still accepted). A trailing colon introduces payload on following lines.

Operations (headers below are followed by payload on separate lines unless noted):
- Replace one original line, even when the payload has multiple lines:
  SWAP N:hhhh:
  +replacement
- Replace the inclusive original range N through M (N <= M):
  SWAP N:hhhh..M:
  +first replacement line
  +second replacement line
  The hash validates N only, not M or interior lines. Use N:hhhh..M, not two hash-qualified endpoints. Bare N..M is accepted but has no hash protection.
- Insert before/after N: INS.PRE N:hhhh: / INS.POST N:hhhh:, followed by payload.
- Insert at the start/end: INS.HEAD: / INS.TAIL:, followed by payload; no anchor.
- Delete one line/an inclusive range: DEL N:hhhh / DEL N:hhhh..M; no payload. A range hash validates only its start.
- Replace/delete/insert before/after the enclosing block: SWAP.BLK N:hhhh: / DEL.BLK N:hhhh / INS.BLK.PRE N:hhhh: / INS.BLK.POST N:hhhh:. All except DEL.BLK take payload on following lines. Bare N is also accepted without hash validation. Boundaries use language-dependent brace/indent/end heuristics, not tree-sitter; find_block is a preview, not a guarantee of identical resolution. Prefer separate calls for block edits that interact with other changes.
- Move an inclusive range using a patch-local register: CUT N..M @name then PUT @name <K inserts before original line K; PUT @name without <K inserts at the start. Neither takes payload.

Each body line must begin with + at column 1; everything after that marker is content, including indentation. + alone inserts a blank line; ++value inserts literal +value; +-item inserts literal -item. Do not use unified-diff deletion rows or include read-output prefixes. Use DEL for deletion (SWAP without body also deletes its target).

MCP tools/call params examples (anchors are illustrative: substitute anchors from your own read; JSON \n encodes an actual newline in the patch string):
Replace line: {"name":"patch","arguments":{"file":"a.txt","patch":"SWAP 2:ab:\n+    new value"}}
Replace range: {"name":"patch","arguments":{"file":"a.txt","patch":"SWAP 2:ab..4:\n+first\n+second"}}
Insert: {"name":"patch","arguments":{"file":"a.txt","patch":"INS.POST 2:ab:\n+added\n+\n++literal plus\n+-literal minus"}}
Delete: {"name":"patch","arguments":{"file":"a.txt","patch":"DEL 2:ab..4"}}
Multiple operations: {"name":"patch","arguments":{"file":"a.txt","patch":"SWAP 2:ab:\n+replacement\nDEL 5:cd\nINS.TAIL:\n+last","return_updated_anchors":true}}

All targets in a batch refer to the same pre-edit file, not intermediate output. Keep operations independent and non-overlapping. Unknown/malformed operation keywords can reject the whole patch; other parser warnings may accompany a successful edit. Parsing/application failures do not write the file; this is not a crash-safe or concurrent-write guarantee. On failure, inspect the error, read again for stale/invalid anchors, and rebuild rather than guessing or removing hashes. Success returns OK path#hash edits=N changed=N and rows (~N:hhhh|content modified, +N:hhhh|content inserted, -N deleted), plus parser warnings when present; the full fresh anchor listing is returned by default (pass return_updated_anchors: false to opt out; dry-run never returns it). Writes are direct, not crash-safe transactions, and do not lock out concurrent writers. Pass `lock: true` (or set HASHLINE_LOCK=1 server-wide) to hold an exclusive lock across the patch instead; a contended lock fails with FILE_LOCKED after ~5s.

Structured alternative: pass `operations` (an array of operation objects) instead of `patch` — same ops, no `+`-prefix escaping, schema-validated per operation. Pass `request_id` (a client-chosen unique string, e.g. a UUID) to make a retry safe: repeating the same request_id with the same arguments returns the first result without re-applying; reusing it with different arguments is an error."#;

// ---------------------------------------------------------------------------
// MCP protocol types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ToolList {
    tools: Vec<ToolDefinition>,
}

#[derive(Serialize)]
struct ToolDefinition {
    name: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none", rename = "inputSchema")]
    input_schema: Option<Value>,
}

// ---------------------------------------------------------------------------
// Tool dispatch
// ---------------------------------------------------------------------------

fn tool_list() -> ToolList {
    ToolList {
        tools: vec![
            ToolDefinition {
                name: "read".into(),
                description: "Read a UTF-8 text file before editing. Returns [path#HASH] and N:hhhh|content for every visible line; copy N:hhhh anchors into patch headers.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Path to the existing UTF-8 text file to read"},
                        "json": {"type": "boolean", "description": "Return a JSON object with path, hash and lines instead of compact text; default false"}
                    },
                    "required": ["file"]
                })),
            },
            ToolDefinition {
                name: "patch".into(),
                description: "Edit an existing file using a textual patch (or a structured `operations` array) and anchors from read. Supports replacement, insertion, deletion and block operations; see the patch parameter for grammar and MCP examples. Exactly one of `patch` / `operations` is required.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Existing UTF-8 text file to patch; use anchors from the latest read of this file"},
                        "patch": {"type": "string", "description": MCP_PATCH_FORMAT},
                        "operations": {"type": "array", "description": "Structured alternative to `patch`: an array of operation objects, each {op, line/from/to, hash/end_hash, at, lines}. Ops: swap {line, hash?, lines}, swap_range {from, to, hash?, end_hash?, lines}, delete {line, hash?}, delete_range {from, to, hash?, end_hash?}, insert {at: before|after|bof|eof, line?, hash?, lines}, replace_block {line, hash?, lines}, delete_block {line, hash?}, insert_block_after/insert_block_before {line, hash?, lines}. hash/end_hash are 2-hex (v1) or 4-hex (v2) anchors; an op without hash anchors by bare line number (rejected under strict). swap with lines: [] deletes the line. Exactly one of `patch` / `operations` must be present."},
                        "request_id": {"type": "string", "description": "Optional client-chosen idempotency key for this patch. Repeating the same request_id with the same arguments returns the first result without re-applying; reusing it with different arguments is an error. Use a fresh id for each new patch (e.g. a UUID)."},
                        "dry_run": {"type": "boolean", "description": "Default false. Validate/apply in memory without writing. Returns a bounded unified-diff-style change list (same @@/+/− rows as `patch --dry-run`), never the whole file. Parser and apply-time warnings, when present, appear before the diff. Not a diff of context; no fresh anchor listing, even if return_updated_anchors is true."},
                        "return_updated_anchors": {"type": "boolean", "description": "Default true. After a successful non-dry-run write, append the complete [path#HASH] and N:hhhh|content listing for follow-up edits, so the next edit needs no extra read. Pass false to get only changed rows. Dry-run never returns the listing."},
                        "strict": {"type": "boolean", "description": "Default false. Reject patches that anchor existing lines by bare line number (N) with no content hash; use N:hhhh anchors from read instead. Also enabled server-wide by HASHLINE_STRICT=1."},
                        "lock": {"type": "boolean", "description": "Default false. Hold an exclusive lock on the file across load → apply → write, closing the concurrent-write race; if another patch holds the lock, this fails with FILE_LOCKED after ~5s instead of waiting forever. Also enabled server-wide by HASHLINE_LOCK=1."},
                        "json": {"type": "boolean", "description": "Return the result as a JSON object (success, file, hash, edits_applied, changed, warnings, updated_anchors when requested) instead of compact text; default false. structuredContent carries the same object either way."}
                    },
                    "required": ["file"]
                })),
            },
            ToolDefinition {
                name: "write".into(),
                description:
                    "Create a text file, or replace its entire content with force=true. Prefer patch for edits to existing files. Returns OK path#hash lines=N by default.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Destination file path; existing files require force=true"},
                        "content": {"type": "string", "description": "Complete file content, not a patch; CRLF is normalized to LF and a leading BOM is stripped"},
                        "force": {"type": "boolean", "description": "Allow replacing an existing file; default false. This is a whole-file overwrite, not an anchored edit."},
                        "json": {"type": "boolean", "description": "Return a JSON object with path, hash and lines instead of compact text; default false"}
                    },
                    "required": ["file", "content"]
                })),
            },
            ToolDefinition {
                name: "find_block".into(),
                description: "Preview a likely enclosing block using brace, indentation or Ruby end heuristics. Returns numbered, hashed block lines; falls back to the anchor line if no block is found. Not tree-sitter analysis.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Existing UTF-8 text file whose block boundaries should be inspected"},
                        "anchor": {"type": "string", "description": "N:hhhh anchor copied from read near the desired block (1-based line number and hash)"},
                        "json": {"type": "boolean", "description": "Return the block payload as a JSON object (file, line_count, language, block_lines) instead of compact text; default false. structuredContent carries the same object either way."}
                    },
                    "required": ["file", "anchor"]
                })),
            },
            ToolDefinition {
                name: "search".into(),
                description: "Find lines matching a substring or regex and return their N:hhhh anchors, so an agent never has to read a whole file and map grep output back to line numbers. Same matching as the `search` CLI command.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Path to the existing UTF-8 text file to search"},
                        "pattern": {"type": "string", "description": "Substring to find, or a Rust regex when regex is true"},
                        "regex": {"type": "boolean", "description": "Treat pattern as a Rust regex; default false. An invalid regex is an error, not an empty result"},
                        "ignore_case": {"type": "boolean", "description": "Case-insensitive matching; default false"},
                        "limit": {"type": "integer", "description": "Maximum number of matches to report; default unlimited"},
                        "json": {"type": "boolean", "description": "Return a JSON object (file, hash, match_count, matches: [{n, hash, content}]) instead of compact text; default false. structuredContent carries the same object either way."}
                    },
                    "required": ["file", "pattern"]
                })),
            },
            ToolDefinition {
                name: "verify".into(),
                description: "Check that N:hhhh anchors from an earlier read still point at the same content, before spending a patch on them. Returns one OK/STALE/MISSING row per anchor; stale or missing anchors make the result an error (after the full report), so a retry can gate on it.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Path to the existing UTF-8 text file the anchors came from"},
                        "anchors": {"type": "array", "description": "Anchors to check, e.g. [\"2:abcd\", \"5:1234\"]; a bare line number is rejected"},
                        "json": {"type": "boolean", "description": "Return a JSON object (file, hash, checked, ok, stale, missing, results: [{n, hash, status, actual}]) instead of compact text; default false. structuredContent carries the same object either way."}
                    },
                    "required": ["file", "anchors"]
                })),
            },
            ToolDefinition {
                name: "remove_file".into(),
                description: "Permanently delete an existing file, not individual lines. Returns OK path; no undo or anchor check.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Path to the existing file to permanently delete"},
                        "json": {"type": "boolean", "description": "Return a JSON object instead of compact text; default false"}
                    },
                    "required": ["file"]
                })),
            },
            ToolDefinition {
                name: "rename_file".into(),
                description: "Move an existing file to a destination that does not exist; creates destination parent directories. Returns OK src>dst; refuses to overwrite the destination.".into(),
                input_schema: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "src": {"type": "string", "description": "Path to the existing file to move"},
                        "dst": {"type": "string", "description": "New file path; must not already exist"},
                        "json": {"type": "boolean", "description": "Return a JSON object instead of compact text; default false"}
                    },
                    "required": ["src", "dst"]
                })),
            },
        ],
    }
}

/// A tool handler's result: the text payload for `content[0].text` plus an
/// optional structured object for `structuredContent` (which also backs
/// `json: true` text output, so both channels always agree). `None` omits
/// `structuredContent` entirely — used by compact `read`, where materializing
/// the per-line JSON payload cost ~1GB of peak RSS on large files for data
/// the caller never asked for.
#[derive(Clone)]
struct ToolOutput {
    text: String,
    structured: Option<Value>,
}

fn ok_output(text: String, structured: Value) -> ToolOutput {
    ToolOutput {
        text,
        structured: Some(structured),
    }
}

/// Success output with no `structuredContent` member at all.
fn ok_output_text_only(text: String) -> ToolOutput {
    ToolOutput {
        text,
        structured: None,
    }
}

/// Convert a [`HashlineError`] into a failed tool result. The text keeps the
/// `Error: ` prefix (the daemon/CLI error heuristic keys on it) and adds
/// `kind:`/`hint:` lines; the structured payload carries the same fields —
/// plus the variant's structured `details` — so MCP clients get the error
/// kind and recovery hint instead of a bare prose string.
fn err_output(error: &HashlineError) -> ToolOutput {
    let mut text = format!("Error: {error}");
    text.push_str(&format!("\nkind: {}", error.kind()));
    if let Some(hint) = error.hint() {
        text.push_str(&format!("\nhint: {hint}"));
    }
    if let Some(url) = error.report_url() {
        text.push_str(&format!("\nreport: {url}"));
    }
    let mut structured = serde_json::json!({
        "success": false,
        "kind": error.kind(),
        "error": error.to_string(),
    });
    if let Some(hint) = error.hint() {
        structured["hint"] = Value::String(hint.to_string());
    }
    if let Some(command) = error.command() {
        structured["command"] = Value::String(command.to_string());
    }
    if let Some(details) = crate::output::error_details(error) {
        structured["details"] = details;
    }
    if let Some(url) = error.report_url() {
        structured["report_url"] = Value::String(url.to_string());
    }
    ToolOutput {
        text,
        structured: Some(structured),
    }
}

fn io_err(context: &str, error: std::io::Error) -> ToolOutput {
    err_output(&HashlineError::Io(std::io::Error::new(
        error.kind(),
        format!("{context}: {error}"),
    )))
}

/// Line entries visible to callers. `lines_with_hashes` includes the
/// trailing empty segment `split('\n')` produces when the file ends with a
/// newline — that segment is not a real line, and emitting it produced a
/// phantom `N:hhhh|` anchor that `patch` then rejected as out of bounds.
fn visible_entries(fc: &FileContent) -> Vec<crate::document::LineEntry> {
    let mut entries = fc.lines_with_hashes();
    if fc.trailing_newline && entries.last().is_some_and(|e| e.content.is_empty()) {
        entries.pop();
    }
    entries
}

/// JSON line entries in the canonical `read --json` shape ({n, hash,
/// content}) — shared by read/write/find_block results.
fn lines_json(entries: &[crate::document::LineEntry]) -> Vec<Value> {
    entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            serde_json::json!({
                "n": i + 1,
                "hash": hash::format_short_hash16(entry.short_hash16),
                "content": entry.content,
            })
        })
        .collect()
}

fn handle_read(file: &str, json: bool) -> ToolOutput {
    let path = Path::new(file);
    let fc = match crate::cache::load(path) {
        Ok(fc) => fc,
        Err(e) => return err_output(&e),
    };
    let entries = visible_entries(&fc);
    if json {
        let structured = serde_json::json!({
            "path": fc.path.display().to_string(),
            "hash": fc.hash,
            "lines": lines_json(&entries),
        });
        return ok_output(
            serde_json::to_string(&structured).unwrap_or_default(),
            structured,
        );
    }
    // Agent-native compact: [path#hash] header + N:hhhh|content rows.
    // The path is escaped so `#`/newline in filenames cannot corrupt the
    // anchor header. No structuredContent: building the per-line JSON
    // payload here made MCP `read` ~7.5x slower and ~1GB heavier on large
    // files even though compact callers only consume the text.
    let mut out = format!(
        "[{}#{}]\n",
        crate::output::escape_compact_field(&fc.path.display().to_string()),
        fc.hash
    );
    for (i, entry) in entries.iter().enumerate() {
        out.push_str(&format!(
            "{}:{}|{}\n",
            i + 1,
            hash::format_short_hash16(entry.short_hash16),
            entry.content
        ));
        // Long reads are interruptible and report progress at chunk
        // boundaries (issue #133). The load+hash pass above has no chunk
        // loop to check, so only this emission loop is covered.
        if (i + 1) % crate::cancel::CANCEL_CHECK_LINES == 0 {
            if let Err(e) = crate::cancel::check_cancelled() {
                return err_output(&e);
            }
            crate::cancel::emit_progress((i + 1) as u64, entries.len() as u64);
        }
    }
    // A final progress tick when at least one checkpoint fired, so the
    // client sees the read complete.
    if entries.len() >= crate::cancel::CANCEL_CHECK_LINES {
        crate::cancel::emit_progress(entries.len() as u64, entries.len() as u64);
    }
    ok_output_text_only(out)
}

fn handle_find_block(file: &str, anchor_str: &str, json: bool) -> ToolOutput {
    let path = Path::new(file);
    let fc = match crate::cache::load(path) {
        Ok(fc) => fc,
        Err(e) => return err_output(&e),
    };
    // Resolve through the shared CLI implementation so MCP and
    // `hashline find-block` agree on boundaries *and* on failure: the old
    // MCP-only reimplementation silently fell back to the anchor line where
    // the CLI reports BLOCK_UNRESOLVED.
    let entries = fc.lines_with_hashes();
    let mut payload =
        match crate::commands::find_block::find_block_payload(&fc, &entries, anchor_str) {
            Ok(p) => p,
            Err(e) => return err_output(&e),
        };
    // `lines_with_hashes` includes the phantom trailing empty segment for
    // newline-terminated files; it is not a real line and its anchor is
    // rejected by `patch`. Drop it from the emitted block (the CLI
    // find-block has the same defect — tracked separately).
    payload
        .block_lines
        .retain(|l| !(l.content.is_empty() && l.n > fc.len()));
    let structured = serde_json::to_value(&payload).unwrap_or_default();
    if json {
        return ok_output(
            serde_json::to_string(&structured).unwrap_or_default(),
            structured,
        );
    }
    let lang = payload.language.as_deref().unwrap_or("Unknown");
    let mut out = format!(
        "OK file={} lang={} lines={}\n",
        crate::output::escape_compact_field(&payload.file),
        lang,
        payload.line_count
    );
    for line in &payload.block_lines {
        out.push_str(&format!("{}:{}|{}\n", line.n, line.hash, line.content));
    }
    ok_output(out, structured)
}

fn handle_remove_file(file: &str, json: bool) -> ToolOutput {
    let path = std::path::Path::new(file);
    // Same guards as CLI `remove` (bd-mcp-serve-parity-batch-nh8w):
    // device/reserved paths, existence, directory rejection.
    if let Err(e) = crate::commands::common::validate_remove_path(path) {
        return err_output(&e);
    }
    match std::fs::remove_file(path) {
        Ok(_) => {
            crate::cache::invalidate(path);
            let structured = serde_json::json!({"success": true, "file": file});
            if json {
                ok_output(
                    serde_json::to_string(&structured).unwrap_or_default(),
                    structured,
                )
            } else {
                // Agent-native compact
                ok_output(
                    format!("OK {}", crate::output::escape_compact_field(file)),
                    structured,
                )
            }
        }
        Err(e) => io_err("failed to remove file", e),
    }
}

fn handle_rename_file(src: &str, dst: &str, json: bool) -> ToolOutput {
    let src_path = std::path::Path::new(src);
    let dst_path = std::path::Path::new(dst);
    // Same guards as CLI `rename` without --force (bd-mcp-serve-parity-
    // batch-nh8w): device/reserved paths, source must be a regular file
    // (directories rejected — fs::rename would move whole trees on Unix),
    // src/dst must not alias, destination must not exist.
    if let Err(e) = crate::commands::common::validate_rename_paths(src_path, dst_path, false) {
        return err_output(&e);
    }
    if let Some(parent) = dst_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return io_err("failed to create destination parent directories", e);
        }
    }
    match std::fs::rename(src_path, dst_path) {
        Ok(_) => {
            crate::cache::invalidate(src_path);
            crate::cache::invalidate(dst_path);
            let structured = serde_json::json!({"success": true, "src": src, "dst": dst});
            if json {
                ok_output(
                    serde_json::to_string(&structured).unwrap_or_default(),
                    structured,
                )
            } else {
                // Agent-native compact
                ok_output(
                    format!(
                        "OK {}>{}",
                        crate::output::escape_compact_field(src),
                        crate::output::escape_compact_field(dst)
                    ),
                    structured,
                )
            }
        }
        Err(e) => io_err("failed to rename file", e),
    }
}

/// Build the `changed` array shared by compact-adjacent JSON output and
/// `structuredContent` — same shape as `patch --json`.
fn changed_json(changeset: &crate::types::ChangeSet) -> Value {
    let mut changed: Vec<Value> = Vec::new();
    for l in &changeset.modified {
        changed.push(serde_json::json!({
            "type": "modified", "n": l.line, "hash": l.hash, "content": l.content,
        }));
    }
    for l in &changeset.inserted {
        changed.push(serde_json::json!({
            "type": "inserted", "n": l.line, "hash": l.hash, "content": l.content,
        }));
    }
    for &n in &changeset.deleted {
        changed.push(serde_json::json!({"type": "deleted", "n": n}));
    }
    Value::Array(changed)
}

/// `updated_anchors` entries in the canonical `read --json` line shape
/// ({n, hash, content}) — identical to `patch --json --emit-anchors`.
fn updated_anchors_json(changeset: &crate::types::ChangeSet) -> Value {
    Value::Array(
        changeset
            .updated_anchors
            .iter()
            .map(|l| {
                serde_json::json!({
                    "n": l.line,
                    "hash": l.hash,
                    "content": l.content,
                })
            })
            .collect(),
    )
}

/// MCP `search`: same matching and output shapes as the `search` CLI
/// command (compact text by default, JSON object with `json: true`).
fn handle_search(
    file: &str,
    pattern: &str,
    regex: bool,
    ignore_case: bool,
    limit: Option<usize>,
    json: bool,
) -> ToolOutput {
    let path = Path::new(file);
    let fc = match crate::cache::load(path) {
        Ok(fc) => fc,
        Err(e) => return err_output(&e),
    };
    let (matches, total) =
        match crate::commands::search::search_matches(&fc, pattern, regex, ignore_case, limit) {
            Ok(found) => found,
            Err(e) => return err_output(&e),
        };
    if json {
        let structured = serde_json::json!({
            "success": true,
            "file": fc.path.display().to_string(),
            "hash": fc.hash,
            "match_count": matches.len(),
            "matches": matches
                .iter()
                .map(|(n, content, h)| serde_json::json!({
                    "n": n,
                    "hash": hash::format_short_hash16(*h),
                    "content": content,
                }))
                .collect::<Vec<_>>(),
        });
        let text = serde_json::to_string(&structured).unwrap_or_default();
        return ok_output(text, structured);
    }
    let mut text = format!(
        "OK file={} matches={} file_lines={}",
        crate::output::escape_compact_field(&fc.path.display().to_string()),
        matches.len(),
        total
    );
    for (line_no, content, short_hash) in &matches {
        text.push_str(&format!(
            "\n{}:{}|{}",
            line_no,
            hash::format_short_hash16(*short_hash),
            content
        ));
    }
    ok_output_text_only(text)
}

/// MCP `verify`: same report as the `verify` CLI command. A stale or
/// missing anchor still returns the full report — but as a failed result
/// (`success: false`, so `isError` is set), mirroring the CLI's
/// print-then-fail behavior.
fn handle_verify(file: &str, anchors: &[String], json: bool) -> ToolOutput {
    let path = Path::new(file);
    let fc = match crate::cache::load(path) {
        Ok(fc) => fc,
        Err(e) => return err_output(&e),
    };
    let rows = match crate::commands::verify::verify_anchors(&fc, anchors) {
        Ok(rows) => rows,
        Err(e) => return err_output(&e),
    };
    let ok = rows.iter().filter(|r| r.status == "OK").count();
    let stale = rows.iter().filter(|r| r.status == "STALE").count();
    let missing = rows.iter().filter(|r| r.status == "MISSING").count();
    let success = stale == 0 && missing == 0;
    if json {
        let structured = serde_json::json!({
            "success": success,
            "file": fc.path.display().to_string(),
            "hash": fc.hash,
            "checked": rows.len(),
            "ok": ok,
            "stale": stale,
            "missing": missing,
            "results": rows
                .iter()
                .map(|r| serde_json::json!({
                    "n": r.line,
                    "hash": r.hash,
                    "status": r.status,
                    "actual": r.actual,
                }))
                .collect::<Vec<_>>(),
        });
        let text = serde_json::to_string(&structured).unwrap_or_default();
        return ToolOutput {
            text,
            structured: Some(structured),
        };
    }
    let mut text = format!(
        "OK file={} checked={} ok={} stale={} missing={}",
        crate::output::escape_compact_field(&fc.path.display().to_string()),
        rows.len(),
        ok,
        stale,
        missing
    );
    for row in &rows {
        match row.status {
            "STALE" => text.push_str(&format!(
                "\n{}:{} STALE actual={}",
                row.line,
                row.hash,
                row.actual.as_deref().unwrap_or("")
            )),
            "MISSING" => text.push_str(&format!("\n{}:{} MISSING", row.line, row.hash)),
            _ => text.push_str(&format!("\n{}:{} OK", row.line, row.hash)),
        }
    }
    ToolOutput {
        text,
        structured: Some(serde_json::json!({
            "success": success,
            "file": fc.path.display().to_string(),
            "hash": fc.hash,
            "checked": rows.len(),
            "ok": ok,
            "stale": stale,
            "missing": missing,
        })),
    }
}

// Eight params: the eighth is the opt-in file lock (issue #131).
// Grouping them into a struct would churn every call site for no
// behaviour change, so the lint is allowed here.
#[allow(clippy::too_many_arguments)]
fn handle_patch(
    file: &str,
    patch_str: Option<&str>,
    operations: Option<&Value>,
    dry_run: bool,
    return_updated_anchors: bool,
    json: bool,
    strict: bool,
    lock: bool,
) -> ToolOutput {
    let path = Path::new(file);
    // Opt-in file lock (issue #131): acquire before the load so the
    // guard spans load → apply → write → verify; released on drop,
    // including every early return below.
    let _patch_lock = match crate::commands::file_lock::acquire_if_requested(path, lock) {
        Ok(guard) => guard,
        Err(e) => return err_output(&e),
    };
    let fc = match crate::cache::load(path) {
        Ok(fc) => fc,
        Err(e) => return err_output(&e),
    };
    // Exactly one of `patch` / `operations` — enforced by `call_tool`
    // before this is reached; the match arms below are exhaustive.
    let (edits, warnings, file_op, aborted) = match (patch_str, operations) {
        (Some(s), None) => parse_patch(s),
        (None, Some(ops)) => match crate::commands::json_patch::parse_json_operations(ops) {
            Ok((edits, warnings)) => (edits, warnings, None, false),
            Err(e) => return err_output(&e),
        },
        _ => unreachable!("call_tool enforces exactly one of patch/operations"),
    };

    // File-level ops (REM/MV) parse successfully but have no effect here —
    // reporting OK would claim an edit that never happened. The dedicated
    // remove_file/rename_file tools cover them.
    if file_op.is_some() {
        return err_output(&HashlineError::PatchRejected {
            reason: "patch contains a file-level operation (REM/MV) which the patch tool does not \
                     support; use remove_file or rename_file instead"
                .into(),
        });
    }
    if aborted {
        // Mirror the CLI: a rejected patch is a failure, not an empty edit.
        let reason = warnings
            .first()
            .map(|w| w.lines().next().unwrap_or(w).to_string())
            .unwrap_or_else(|| "the patch was rejected before any edits were applied".to_string());
        return err_output(&HashlineError::PatchRejected {
            reason: reason.into_boxed_str(),
        });
    }
    // Strict mode (issue #131): bare `N` anchors apply by position only.
    // Reject before any write, like the CLI --strict gate.
    if strict || crate::commands::patch::strict_from_env() {
        if let Err(e) = crate::commands::patch::reject_hashless_anchors(&warnings) {
            return err_output(&e);
        }
    }
    if edits.is_empty() {
        let error = if warnings.is_empty() {
            HashlineError::EmptyPatch
        } else {
            HashlineError::EmptyPatchWithReason {
                reason: warnings[0].clone().into_boxed_str(),
            }
        };
        return err_output(&error);
    }

    let (mut lines, _) = split_text(&fc.normalized);
    let orig_line_count = lines.len();

    // Same lazy-hashing rule as the CLI patch path: per-line short hashes
    // are only read for hash-qualified (`N:hhhh`) anchors.
    let entries = if crate::commands::patch::edits_need_hashes(&edits) {
        fc.lines_with_hashes()
    } else {
        fc.lines_without_hashes()
    };
    // Drain stale apply warnings from any earlier failed apply, then collect
    // the ones this apply emits (boundary-echo repairs, delimiter warnings).
    // They change file content and must reach the client — stderr is
    // invisible to MCP clients.
    let _ = crate::commands::patch::take_apply_warnings();
    // Anchor listing is opt-in and never emitted for dry-run, so don't pay
    // for it in the changeset there either.
    let want_anchors =
        (return_updated_anchors || crate::commands::patch::emit_anchors_from_env()) && !dry_run;
    let changeset = match crate::commands::patch::apply_edits_tracked(
        &mut lines,
        &entries,
        path,
        &edits,
        crate::commands::patch::count_operations(&edits),
        fc.trailing_newline,
        want_anchors,
    ) {
        Ok(cs) => cs,
        Err(e) => return err_output(&e),
    };
    // Mixed-EOL files are canonicalized to the dominant ending on
    // write-back — surface it in-band since MCP clients cannot see the
    // CLI's stderr warning (bd-write-safety-batch-sz62).
    let mixed_eol_warning = crate::normalize::has_mixed_line_endings(&fc.raw).then(|| {
        format!(
            "file has mixed line endings; write-back uses the dominant {:?} ending for every line",
            fc.newline.to_line_ending()
        )
    });
    let mut all_warnings = warnings.clone();
    if let Some(w) = mixed_eol_warning {
        all_warnings.push(w);
    }
    for w in crate::commands::patch::take_apply_warnings() {
        if !all_warnings.contains(&w) {
            all_warnings.push(w);
        }
    }

    let trailing_newline = crate::commands::patch::effective_trailing_newline(
        &edits,
        orig_line_count,
        fc.trailing_newline,
        !lines.is_empty(),
    );
    let result = join_lines(&lines, trailing_newline);
    let line_ending = fc.newline.to_line_ending();
    // Restore the file's dominant line ending (LF/CRLF/CR) and re-attach the
    // BOM `FileContent::load` stripped — same write-back contract as the
    // CLI `patch` command. `result` (LF, BOM-free) is kept for the dry-run
    // diff; `final_text` is what lands on disk.
    let mut final_text = restore_line_endings(&result, line_ending);
    if !fc.bom.is_empty() {
        final_text.insert_str(0, &fc.bom);
    }

    let emit_anchors = return_updated_anchors || crate::commands::patch::emit_anchors_from_env();

    if dry_run {
        // Bounded output: a unified-diff-style change list (same rows as
        // `patch --dry-run`), never the entire proposed file — dumping the
        // file cost ~33KB per call where the CLI diff is ~62B.
        // Diff the LF-normalized, BOM-free `result` — `final_text` carries
        // the file's EOL style and BOM which would diff as spurious lines.
        let diff_text = &result;
        let diff_lines = crate::commands::patch::format_diff(&fc.normalized, diff_text);
        let structured = serde_json::json!({
            "success": true,
            "dry_run": true,
            "file": file,
            "hash": changeset.file_hash,
            "edits_applied": changeset.edits_applied,
            "changed": changed_json(&changeset),
            "diff": diff_lines,
            "warnings": all_warnings,
        });
        if json {
            return ok_output(
                serde_json::to_string(&structured).unwrap_or_default(),
                structured,
            );
        }
        let mut out = String::new();
        if !all_warnings.is_empty() {
            out.push_str("warnings:\n");
            for w in &all_warnings {
                out.push_str(&format!("  - {w}\n"));
            }
        }
        for dl in &diff_lines {
            out.push_str(dl);
            out.push('\n');
        }
        return ok_output(out, structured);
    }

    // Same write-time stale-file guard + post-write byte verification as
    // the CLI patch path.
    // The write attempt may have changed the file on disk (or failed
    // after another writer changed it, which the drift check reports) —
    // either way the cached entry is no longer trustworthy.
    let write_result = crate::commands::patch::write_patch_output(path, &final_text, &fc, false);
    crate::cache::invalidate(path);
    match write_result {
        Ok(()) => {
            let changed_count =
                changeset.modified.len() + changeset.inserted.len() + changeset.deleted.len();
            let mut structured = serde_json::json!({
                "success": true,
                "file": file,
                "hash": changeset.file_hash,
                "edits_applied": changeset.edits_applied,
                "changed": changed_json(&changeset),
                "warnings": all_warnings,
            });
            if emit_anchors {
                structured["updated_anchors"] = updated_anchors_json(&changeset);
            }
            if json {
                return ok_output(
                    serde_json::to_string(&structured).unwrap_or_default(),
                    structured,
                );
            }
            // Agent-native compact output: OK header + changed lines only.
            let mut out = format!(
                "OK {}#{} edits={} changed={}",
                crate::output::escape_compact_field(file),
                changeset.file_hash,
                changeset.edits_applied,
                changed_count,
            );
            for line in &changeset.modified {
                out.push_str(&format!("\n~{}:{}|{}", line.line, line.hash, line.content));
            }
            for line in &changeset.inserted {
                out.push_str(&format!("\n+{}:{}|{}", line.line, line.hash, line.content));
            }
            for &line_num in &changeset.deleted {
                out.push_str(&format!("\n-{}", line_num));
            }
            if !all_warnings.is_empty() {
                out.push_str("\nwarnings:");
                for w in &all_warnings {
                    out.push_str(&format!("\n  - {w}"));
                }
            }
            // Opt-in (issue #119): full fresh anchor listing in `read`
            // format so the caller can chain edits without re-reading.
            if emit_anchors {
                out.push_str(&format!(
                    "\n[{}#{}]",
                    crate::output::escape_compact_field(file),
                    changeset.file_hash
                ));
                for line in &changeset.updated_anchors {
                    out.push_str(&format!("\n{}:{}|{}", line.line, line.hash, line.content));
                }
            }
            ok_output(out, structured)
        }
        Err(e) => err_output(&e),
    }
}

fn handle_write(file: &str, content: &str, force: bool, json: bool) -> ToolOutput {
    let path = Path::new(file);

    // Check file exists — refuse unless force=true
    if path.exists() && !force {
        return err_output(&HashlineError::TargetExists {
            path: file.to_string(),
        });
    }

    let normalized = crate::normalize::normalize_to_lf(content);
    let bom_result = crate::normalize::strip_bom(&normalized);
    let write_content = bom_result.text;

    // Overwriting an existing file preserves its BOM marker and dominant
    // line-ending style (same rule as `hashline write --force`).
    let (bom, line_ending) = crate::document::probe_existing_style(path);
    let mut disk_content = crate::normalize::restore_line_endings(&write_content, line_ending);
    if !bom.is_empty() {
        disk_content.insert_str(0, &bom);
    }

    let write_result =
        crate::commands::common::fast_write(path, disk_content.as_bytes()).and_then(|()| {
            // Byte-exact post-write check: a concurrent overwrite is reported as
            // CONCURRENT_MODIFICATION, never a silent OK.
            crate::commands::common::verify_written_bytes(path, disk_content.as_bytes())
        });
    // The write attempt may have changed the file — invalidate before the
    // re-read below so a JSON write re-loads fresh content.
    crate::cache::invalidate(path);
    if let Err(e) = write_result {
        return err_output(&e);
    }

    // Compute hash and line count from the written content (canonical path).
    let file_hash = hash::compute_file_hash(&write_content);
    let line_count = write_content.lines().count();

    if json {
        // Re-read for the full line listing. A write that cannot be verified
        // is a *partial* failure — report it as an error, not "Written
        // successfully" text that the isError heuristic misses.
        match crate::cache::load(path) {
            Ok(fc) => {
                let entries = visible_entries(&fc);
                let structured = serde_json::json!({
                    "success": true,
                    "path": fc.path.display().to_string(),
                    "hash": fc.hash,
                    "lines": lines_json(&entries),
                });
                ok_output(
                    serde_json::to_string(&structured).unwrap_or_default(),
                    structured,
                )
            }
            Err(e) => err_output(&HashlineError::Io(std::io::Error::other(format!(
                "file written but re-read for verification failed: {e}"
            )))),
        }
    } else {
        // Agent-native compact: status line only, no re-read
        ok_output(
            format!(
                "OK {}#{} lines={}",
                crate::output::escape_compact_field(file),
                file_hash,
                line_count
            ),
            serde_json::json!({
                "success": true,
                "file": file,
                "hash": file_hash,
                "lines": line_count,
            }),
        )
    }
}

// ---------------------------------------------------------------------------
// Tool dispatch
// ---------------------------------------------------------------------------

/// Build an MCP `CallToolResult` from a tool handler's output.
///
/// Handlers report failures either as text beginning with `Error: ` or as a
/// structured payload with `"success": false`. The MCP spec's `isError`
/// flag marks those results as failures, so a client — including the CLI's
/// daemon routing — can tell "the tool failed" from "the tool succeeded and
/// produced this text" without sniffing the payload. `structuredContent`
/// carries the handler's structured object on both success and failure.
fn tool_result(output: ToolOutput) -> Value {
    let is_error = output.text.starts_with("Error: ")
        || output
            .structured
            .as_ref()
            .and_then(|s| s.get("success"))
            .and_then(Value::as_bool)
            == Some(false);
    let mut result = serde_json::json!({
        "content": [{"type": "text", "text": output.text}],
    });
    if let Some(structured) = output.structured {
        result["structuredContent"] = structured;
    }
    if is_error {
        result["isError"] = serde_json::json!(true);
    }
    result
}

/// Extract a required string parameter, or fail with JSON-RPC `-32602`
/// (Invalid params) — parameter problems are not "method not found".
fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, JsonRpcError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| JsonRpcError {
            code: -32602,
            message: format!("missing or invalid '{key}' parameter"),
            data: None,
        })
}

fn opt_bool(args: &Value, key: &str) -> bool {
    opt_bool_default(args, key, false)
}

fn opt_bool_default(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// Idempotency for MCP `patch` (refs #133): a retry of a timed-out call
/// must not apply the same edit twice. Keyed by a client-chosen
/// `request_id`; the fingerprint is the full argument set minus the
/// request_id itself. Only successful applies are cached — a failed call
/// wrote nothing, so retrying it must re-attempt. In-memory only, per
/// server process (a stdio session): a restart starts a fresh cache, and
/// reusing a request_id with *different* arguments is a hard error rather
/// than a silent replay. Capped at 128 entries (oldest evicted first).
struct IdempotencyCache {
    entries: HashMap<String, (String, ToolOutput)>,
    order: VecDeque<String>,
}

impl IdempotencyCache {
    const MAX_ENTRIES: usize = 128;

    fn lookup(
        &self,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<Option<ToolOutput>, HashlineError> {
        match self.entries.get(request_id) {
            None => Ok(None),
            Some((stored, output)) if stored == fingerprint => Ok(Some(output.clone())),
            Some(_) => Err(HashlineError::PatchRejected {
                reason: format!(
                    "request_id '{request_id}' was already used with different arguments; use a new request_id for a new patch"
                )
                .into_boxed_str(),
            }),
        }
    }

    fn store(&mut self, request_id: &str, fingerprint: String, output: ToolOutput) {
        if self.entries.len() >= Self::MAX_ENTRIES && !self.entries.contains_key(request_id) {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        if !self.entries.contains_key(request_id) {
            self.order.push_back(request_id.to_string());
        }
        self.entries
            .insert(request_id.to_string(), (fingerprint, output));
    }
}

static IDEMPOTENT_PATCHES: LazyLock<Mutex<IdempotencyCache>> = LazyLock::new(|| {
    Mutex::new(IdempotencyCache {
        entries: HashMap::new(),
        order: VecDeque::new(),
    })
});

/// `patch` tool entry point with the `patch` / `operations` mutual
/// exclusion and the `request_id` idempotency wrapper around
/// [`handle_patch`].
fn call_patch_with_idempotency(args: &Value) -> Result<ToolOutput, JsonRpcError> {
    let patch_arg = args.get("patch").and_then(Value::as_str);
    let ops_arg = args.get("operations");
    let request_id = args.get("request_id").and_then(Value::as_str);
    match (patch_arg, ops_arg) {
        (Some(_), Some(_)) => {
            return Err(JsonRpcError {
                code: -32602,
                message: "pass exactly one of 'patch' or 'operations'".to_string(),
                data: None,
            });
        }
        (None, None) => {
            return Err(JsonRpcError {
                code: -32602,
                message: "missing 'patch' or 'operations' parameter".to_string(),
                data: None,
            });
        }
        _ => {}
    }
    let file = require_str(args, "file")?;
    let run = || {
        handle_patch(
            file,
            patch_arg,
            ops_arg,
            opt_bool(args, "dry_run"),
            opt_bool_default(args, "return_updated_anchors", true),
            opt_bool(args, "json"),
            opt_bool(args, "strict"),
            opt_bool(args, "lock"),
        )
    };
    let Some(rid) = request_id else {
        return Ok(run());
    };
    // Fingerprint: the full argument set minus request_id, so a retry
    // with any changed argument is a different patch, not a replay.
    let mut fingerprinted = args.clone();
    if let Some(obj) = fingerprinted.as_object_mut() {
        obj.remove("request_id");
    }
    let fingerprint = serde_json::to_string(&fingerprinted).unwrap_or_default();
    {
        let cache = IDEMPOTENT_PATCHES.lock().unwrap_or_else(|e| e.into_inner());
        match cache.lookup(rid, &fingerprint) {
            Ok(Some(cached)) => return Ok(cached),
            Ok(None) => {}
            Err(e) => return Ok(err_output(&e)),
        }
    }
    let output = run();
    let is_success = output
        .structured
        .as_ref()
        .and_then(|s| s.get("success"))
        .and_then(Value::as_bool)
        == Some(true);
    if is_success {
        let mut cache = IDEMPOTENT_PATCHES.lock().unwrap_or_else(|e| e.into_inner());
        cache.store(rid, fingerprint, output.clone());
    }
    Ok(output)
}

fn call_tool(name: &str, args: &Value) -> Result<Value, JsonRpcError> {
    let output = match name {
        "read" | "hashline_read" => handle_read(require_str(args, "file")?, opt_bool(args, "json")),
        "search" | "hashline_search" => handle_search(
            require_str(args, "file")?,
            require_str(args, "pattern")?,
            opt_bool(args, "regex"),
            opt_bool(args, "ignore_case"),
            args.get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            opt_bool(args, "json"),
        ),
        "verify" | "hashline_verify" => {
            let anchors = args
                .get("anchors")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
            handle_verify(require_str(args, "file")?, &anchors, opt_bool(args, "json"))
        }
        "patch" | "hashline_patch" => call_patch_with_idempotency(args)?,
        "write" | "hashline_write" => handle_write(
            require_str(args, "file")?,
            require_str(args, "content")?,
            opt_bool(args, "force"),
            opt_bool(args, "json"),
        ),
        "find_block" | "hashline_find_block" => handle_find_block(
            require_str(args, "file")?,
            require_str(args, "anchor")?,
            opt_bool(args, "json"),
        ),
        "remove_file" => handle_remove_file(require_str(args, "file")?, opt_bool(args, "json")),
        "rename_file" => handle_rename_file(
            require_str(args, "src")?,
            require_str(args, "dst")?,
            opt_bool(args, "json"),
        ),
        _ => {
            return Err(JsonRpcError {
                code: -32602,
                message: format!("unknown tool: {name}"),
                data: None,
            });
        }
    };
    // A tool that aborted because the client cancelled the request
    // answers as a JSON-RPC -32800 error, not a tool result: the call
    // never completed, so there is no CallToolResult to return.
    if output
        .structured
        .as_ref()
        .and_then(|s| s.get("kind"))
        .and_then(Value::as_str)
        == Some("CANCELLED")
    {
        return Err(JsonRpcError {
            code: crate::cancel::JSON_RPC_CANCELLED,
            message: "request cancelled".to_string(),
            data: None,
        });
    }
    Ok(tool_result(output))
}

// ---------------------------------------------------------------------------
// MCP resources — files as `hashline://file/<path>` URIs (issue #133)
// ---------------------------------------------------------------------------

/// URI scheme for file resources. The path after the prefix is the
/// filesystem path as the `read` tool would accept it (relative or
/// absolute), percent-encoded so `#`, `?`, spaces and non-ASCII bytes
/// survive transport. `/` is kept as the path separator; every other
/// byte outside the unreserved set is `%XX` (uppercase hex).
const RESOURCE_URI_PREFIX: &str = "hashline://file/";

/// Percent-encode a filesystem path for a resource URI. Operates on the
/// lossy UTF-8 form — MCP parameters are JSON strings, so a non-UTF-8
/// path is already out of scope for the `read` tool too.
fn encode_resource_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decode the percent-encoded path of a resource URI. A truncated or
/// invalid `%XX` escape, or a decoded path that is not valid UTF-8, is a
/// -32602 (invalid params) — the URI names the resource, so a malformed
/// one is a parameter problem.
fn decode_resource_path(encoded: &str) -> Result<String, JsonRpcError> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = encoded.get(i + 1..i + 3).ok_or_else(|| JsonRpcError {
                code: -32602,
                message: format!("malformed resource URI: truncated percent-escape in '{encoded}'"),
                data: None,
            })?;
            let v = u8::from_str_radix(hex, 16).map_err(|_| JsonRpcError {
                code: -32602,
                message: format!("malformed resource URI: invalid percent-escape '%{hex}'"),
                data: None,
            })?;
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| JsonRpcError {
        code: -32602,
        message: "malformed resource URI: path is not valid UTF-8 after decoding".to_string(),
        data: None,
    })
}

/// Build the resource URI for a path, as advertised by `resources/list`.
fn resource_uri_for(path: &Path) -> String {
    format!("{RESOURCE_URI_PREFIX}{}", encode_resource_path(path))
}

/// Parse a `hashline://file/...` URI back into a filesystem path. Any
/// other scheme, a missing path, or a NUL byte is a -32602. No sandbox
/// is applied here — the `read` tool accepts any path too, so a resource
/// read has exactly the same reach; the URI is only an addressing form.
fn parse_resource_uri(uri: &str) -> Result<String, JsonRpcError> {
    let Some(encoded) = uri.strip_prefix(RESOURCE_URI_PREFIX) else {
        return Err(JsonRpcError {
            code: -32602,
            message: format!(
                "unknown resource URI: expected '{RESOURCE_URI_PREFIX}<path>', got '{uri}'"
            ),
            data: None,
        });
    };
    if encoded.is_empty() {
        return Err(JsonRpcError {
            code: -32602,
            message: "resource URI names no file: expected 'hashline://file/<path>'".to_string(),
            data: None,
        });
    }
    let decoded = decode_resource_path(encoded)?;
    if decoded.contains('\0') {
        return Err(JsonRpcError {
            code: -32602,
            message: "resource URI path contains a NUL byte".to_string(),
            data: None,
        });
    }
    Ok(decoded)
}

/// `resources/list`: the files this server process has seen (the
/// process-global cache, capped at 64 entries) as `hashline://file/...`
/// resources. Never a directory scan — an unseen file is still readable
/// via `resources/read` with a directly-constructed URI, or via the
/// `read` tool. An empty cache lists no resources, which is honest,
/// not an error.
///
/// When the client declared the roots capability and the server has
/// learned the roots (issue #133), only files under a known root are
/// advertised; a known-empty root list advertises nothing. When roots
/// are unknown — no capability, a failed or timed-out fetch, or HTTP —
/// the listing is unscoped, exactly as before this feature.
fn resource_list(session: &mut Session) -> Value {
    ensure_roots(session);
    let roots = session.roots_cached.as_ref();
    let resources: Vec<Value> = crate::cache::cached_paths()
        .iter()
        .filter(|path| match roots {
            None => true,
            Some(roots) => roots.iter().any(|r| path_under_root(path, &r.path)),
        })
        .map(|path| {
            let display = path.display().to_string();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| display.clone());
            serde_json::json!({
                "uri": resource_uri_for(path),
                "name": name,
                "description": format!("Anchored file content, same format as the read tool ({display})"),
                "mimeType": "text/plain",
            })
        })
        .collect();
    serde_json::json!({ "resources": resources })
}

/// `resources/read`: fetch one `hashline://file/...` resource. Returns
/// the same anchored `[path#HASH]` + `N:hhhh|content` listing as the
/// `read` tool (compact text, no per-line JSON — see `handle_read` for
/// why), so anchors from a resource read can be used in `patch`
/// directly. A missing file is a JSON-RPC error (-32602: the URI names
/// a resource that does not exist), not an empty result.
fn handle_resource_read(uri: &str) -> Result<Value, JsonRpcError> {
    let path = parse_resource_uri(uri)?;
    let fc = crate::cache::load(Path::new(&path)).map_err(|e| JsonRpcError {
        code: -32602,
        message: e.to_string(),
        data: Some(serde_json::json!({ "kind": e.kind() })),
    })?;
    let entries = visible_entries(&fc);
    let mut text = format!(
        "[{}#{}]\n",
        crate::output::escape_compact_field(&fc.path.display().to_string()),
        fc.hash
    );
    for (i, entry) in entries.iter().enumerate() {
        text.push_str(&format!(
            "{}:{}|{}\n",
            i + 1,
            hash::format_short_hash16(entry.short_hash16),
            entry.content
        ));
        // Same chunk-boundary cancellation/progress contract as `read`
        // (issue #133); a cancelled resource read answers -32800.
        if (i + 1) % crate::cancel::CANCEL_CHECK_LINES == 0 {
            crate::cancel::check_cancelled().map_err(|_| JsonRpcError {
                code: crate::cancel::JSON_RPC_CANCELLED,
                message: "request cancelled".to_string(),
                data: None,
            })?;
            crate::cancel::emit_progress((i + 1) as u64, entries.len() as u64);
        }
    }
    if entries.len() >= crate::cancel::CANCEL_CHECK_LINES {
        crate::cancel::emit_progress(entries.len() as u64, entries.len() as u64);
    }
    Ok(serde_json::json!({
        "contents": [{
            "uri": uri,
            "mimeType": "text/plain",
            "text": text,
        }],
    }))
}

// ---------------------------------------------------------------------------
// MCP prompts — guided workflows (issue #133)
// ---------------------------------------------------------------------------

/// One argument of a guided prompt. `default` is substituted when an
/// optional argument is absent; required arguments without a value are
/// a -32602 error.
struct PromptArgument {
    name: &'static str,
    description: &'static str,
    required: bool,
    default: &'static str,
}

/// A guided workflow prompt: a static template with `{arg}` placeholders
/// substituted from the `prompts/get` arguments. Templates reference
/// only real tool names (`read`, `patch`, `search`, `verify`,
/// `find_block`) and the `N:hhhh` anchor format.
struct PromptSpec {
    name: &'static str,
    description: &'static str,
    arguments: &'static [PromptArgument],
    template: &'static str,
}

const PROMPTS: &[PromptSpec] = &[
    PromptSpec {
        name: "edit-with-anchors",
        description: "Guided anchored edit: read a file, then patch it by N:hhhh anchors.",
        arguments: &[
            PromptArgument {
                name: "file",
                description: "Path of the file to edit",
                required: true,
                default: "",
            },
            PromptArgument {
                name: "goal",
                description: "What to change in the file",
                required: false,
                default: "make the requested change",
            },
        ],
        template: "Edit {file} to {goal}.\n\nWorkflow (use the hashline tools, not str_replace-style matching):\n1. Call read with {\"file\": \"{file}\"} and copy the 1-based N:hhhh anchors from the listing.\n2. If you need to find a line first, call search with {\"file\": \"{file}\", \"pattern\": \"<text>\"} — it returns anchors directly, without reading the whole file.\n3. Call patch with the same file and a textual patch (or an `operations` array), anchoring every target with its N:hhhh hash. Prefix payload lines with + and preserve indentation after it.\n4. If the patch reports a stale anchor, call verify with the anchors first, then read again and rebuild the patch from fresh anchors — never strip hashes to bypass the error.\n5. For a follow-up edit, use the fresh anchor listing the patch returns by default (return_updated_anchors), or call read again.",
    },
    PromptSpec {
        name: "multi-file-edit",
        description: "Safe multi-file edit: one file at a time, verify anchors, idempotent retries.",
        arguments: &[
            PromptArgument {
                name: "files",
                description: "Comma-separated paths of the files to edit",
                required: true,
                default: "",
            },
            PromptArgument {
                name: "goal",
                description: "The change to apply to each file",
                required: false,
                default: "make the requested change",
            },
        ],
        template: "Apply this change across {files}: {goal}.\n\nWorkflow (one file at a time — never batch edits across files in a single patch call):\n1. For each file, call read and copy its N:hhhh anchors. Anchors are per-file; never reuse an anchor from another file.\n2. Call patch on one file, check the result, then move to the next. If a patch fails with a stale anchor, call verify for that file, read it again, and rebuild that file's patch.\n3. Pass a fresh request_id (e.g. a UUID) with each patch so a timed-out retry does not apply the same edit twice; reuse a request_id only for an exact retry of the same arguments.\n4. If another writer may touch these files, pass lock: true on patch (or set HASHLINE_LOCK=1 server-wide) to hold an exclusive lock across each patch.\n5. After all files are patched, call verify on the edited anchors to confirm they still point at the new content.",
    },
    PromptSpec {
        name: "find-and-patch",
        description: "Find lines with search, verify their anchors, then patch.",
        arguments: &[
            PromptArgument {
                name: "file",
                description: "Path of the file to search and edit",
                required: true,
                default: "",
            },
            PromptArgument {
                name: "pattern",
                description: "Substring or regex to find",
                required: true,
                default: "",
            },
            PromptArgument {
                name: "goal",
                description: "What to change on the matched lines",
                required: false,
                default: "make the requested change",
            },
        ],
        template: "In {file}, find lines matching \"{pattern}\" and {goal}.\n\nWorkflow:\n1. Call search with {\"file\": \"{file}\", \"pattern\": \"{pattern}\"} (add \"regex\": true for a Rust regex) — it returns N:hhhh anchors without reading the whole file.\n2. Call verify with {\"file\": \"{file}\", \"anchors\": [...]} to confirm the anchors are still fresh.\n3. Call patch with the verified anchors. Use find_block first if the edit targets an enclosing block (SWAP.BLK / DEL.BLK / INS.BLK.*).\n4. If verify reports STALE or MISSING, read the file again and rebuild the patch from fresh anchors — never patch on stale anchors.",
    },
];

/// `prompts/list`: the static guided workflows above.
fn prompt_list() -> Value {
    serde_json::json!({
        "prompts": PROMPTS
            .iter()
            .map(|p| serde_json::json!({
                "name": p.name,
                "description": p.description,
                "arguments": p
                    .arguments
                    .iter()
                    .map(|a| serde_json::json!({
                        "name": a.name,
                        "description": a.description,
                        "required": a.required,
                    }))
                    .collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
    })
}

/// `prompts/get`: render one prompt with `{arg}` placeholders
/// substituted from `arguments`. An unknown prompt name or a missing
/// required argument is a -32602 error, not an empty message.
fn prompt_get(name: &str, args: &Value) -> Result<Value, JsonRpcError> {
    let spec = PROMPTS
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| JsonRpcError {
            code: -32602,
            message: format!("unknown prompt: {name}"),
            data: None,
        })?;
    let mut values: HashMap<&str, String> = HashMap::new();
    for arg in spec.arguments {
        match args.get(arg.name).and_then(Value::as_str) {
            Some(v) => {
                values.insert(arg.name, v.to_string());
            }
            None if arg.required => {
                return Err(JsonRpcError {
                    code: -32602,
                    message: format!(
                        "missing required argument '{}' for prompt '{name}'",
                        arg.name
                    ),
                    data: None,
                });
            }
            None => {
                values.insert(arg.name, arg.default.to_string());
            }
        }
    }
    let mut text = spec.template.to_string();
    for (key, value) in &values {
        text = text.replace(&format!("{{{key}}}"), value);
    }
    Ok(serde_json::json!({
        "description": spec.description,
        "messages": [{
            "role": "user",
            "content": {"type": "text", "text": text},
        }],
    }))
}

// ---------------------------------------------------------------------------
// Notifications, progress, and the threaded transport (issue #133)
// ---------------------------------------------------------------------------

/// Handle a JSON-RPC notification (no `id`). Returns true when the
/// notification was consumed. Only `notifications/cancelled` is
/// actionable: it records the request id in the process-global
/// cancellation registry (see `crate::cancel`), so a cancel sent while
/// another request is executing reaches the registry even though the
/// executing thread is busy. All other notifications are ignored —
/// they expect no response and carry nothing the server acts on.
pub fn handle_notification(request: &JsonRpcRequest) -> bool {
    match request.method.as_str() {
        "notifications/cancelled" => {
            if let Some(id) = request.params.as_ref().and_then(|p| p.get("requestId")) {
                crate::cancel::cancel_request(id);
            }
            true
        }
        _ => false,
    }
}

/// The MCP `progressToken` for a request lives in `params._meta`
/// (2024-11-05). Only a string or number token is honoured; anything
/// else is treated as no token rather than an error.
pub(crate) fn progress_token_of(request: &JsonRpcRequest) -> Option<Value> {
    request
        .params
        .as_ref()
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get("progressToken"))
        .filter(|t| t.is_string() || t.is_number())
        .cloned()
}

/// The `-32800` response for a request the client cancelled (MCP
/// 2024-11-05 reserves -32800 for request cancellation).
pub fn cancelled_response(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".into(),
        id,
        result: None,
        error: Some(JsonRpcError {
            code: crate::cancel::JSON_RPC_CANCELLED,
            message: "request cancelled".to_string(),
            data: None,
        }),
    }
}

/// One parsed line from a JSON-RPC stream: either a request to answer
/// or a malformed line that deserves a -32700 parse error.
#[derive(Debug)]
pub(crate) enum Incoming {
    Request(JsonRpcRequest),
    ParseError(String),
}

/// Largest `Content-Length` frame the stdio/Unix-socket transports
/// accept, in bytes — the same 16 MiB the HTTP transport allows
/// (`HTTP_MAX_BODY_BYTES` in `serve.rs`). A larger frame is refused
/// with a -32700 parse error and the reader ends: the server never
/// allocates an unbounded buffer for a corrupt length.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Largest header block a `Content-Length` frame may carry, in bytes —
/// the same 64 KiB the HTTP transport allows (`HTTP_MAX_HEADER_BYTES`
/// in `serve.rs`). A header block past this is refused the same way.
const MAX_FRAME_HEADER_BYTES: usize = 64 * 1024;

/// What one read from a JSON-RPC stream produced. The reader must know
/// whether a malformed frame can be skipped (its boundary is known) or
/// the stream is desynced (it is not), so the two cases are distinct.
enum MessageRead {
    /// A complete message body (JSON text, possibly with whitespace).
    Message(String),
    /// A malformed frame whose error must be reported, but the stream
    /// is still in sync — report and keep reading.
    SoftError(String),
    /// A malformed frame the stream cannot be resynced from: report
    /// once, then end the reader.
    HardError(String),
    /// Clean end of stream (EOF, or an I/O error reading).
    Eof,
}

/// The `Content-Length` value of a header line, if the line is one:
/// `Some(Ok(n))` for a valid decimal length, `Some(Err(reason))` for a
/// malformed one, `None` when the line is not a `Content-Length`
/// header. Header names are case-insensitive (HTTP convention); the
/// value must be bare decimal digits — a sign, spaces inside, or
/// anything else is malformed.
fn content_length_of(line: &str) -> Option<Result<usize, String>> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (name, value) = line.split_once(':')?;
    if !name.eq_ignore_ascii_case("content-length") {
        return None;
    }
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Err(format!(
            "parse error: invalid Content-Length value {value:?}"
        )));
    }
    match value.parse::<usize>() {
        Ok(n) => Some(Ok(n)),
        Err(_) => Some(Err(format!(
            "parse error: Content-Length value {value:?} is too large"
        ))),
    }
}

/// Read one JSON-RPC message from `reader`: either a `Content-Length`
/// framed message — a `Content-Length: N` header line, further headers
/// (ignored), a blank line, then exactly N bytes of JSON — or one
/// newline-delimited JSON line. Both line endings (`\r\n`, `\n`) work
/// for the headers. Framed bodies may span lines (pretty-printed
/// JSON), which line-delimited reading could never carry: the length,
/// not the newline, ends the message.
///
/// A bad length, a duplicate length, an oversized header block, or a
/// length past [`MAX_FRAME_BYTES`] is a hard error: the frame boundary
/// is unknown (or the frame is refused), so the stream cannot be
/// resynced and the reader ends after one -32700. A body that is not
/// valid UTF-8 is a soft error — its N bytes are consumed, so the next
/// message still starts cleanly. EOF mid-frame ends the reader
/// silently: the peer is gone, so there is nobody to answer.
fn next_message<R: BufRead>(reader: &mut R) -> MessageRead {
    let mut first = String::new();
    match reader.read_line(&mut first) {
        Ok(0) => return MessageRead::Eof,
        Ok(_) => {}
        Err(_) => return MessageRead::Eof,
    }
    let len = match content_length_of(&first) {
        Some(Ok(n)) => n,
        Some(Err(msg)) => return MessageRead::HardError(msg),
        None => return MessageRead::Message(first),
    };
    if len > MAX_FRAME_BYTES {
        return MessageRead::HardError(format!(
            "parse error: Content-Length {len} exceeds the {MAX_FRAME_BYTES}-byte frame limit"
        ));
    }
    // Header lines until the blank line; anything but a second
    // Content-Length is ignored.
    let mut header_bytes = first.len();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return MessageRead::Eof,
            Ok(_) => {}
            Err(_) => return MessageRead::Eof,
        }
        header_bytes += line.len();
        if header_bytes > MAX_FRAME_HEADER_BYTES {
            return MessageRead::HardError(
                "parse error: framed message headers exceed the 65536-byte limit".to_string(),
            );
        }
        if line.trim().is_empty() {
            break;
        }
        if content_length_of(&line).is_some() {
            return MessageRead::HardError(
                "parse error: duplicate Content-Length header".to_string(),
            );
        }
    }
    let mut body = Vec::new();
    if reader
        .by_ref()
        .take(len as u64)
        .read_to_end(&mut body)
        .is_err()
    {
        return MessageRead::Eof;
    }
    if body.len() < len {
        return MessageRead::Eof; // Truncated body: the stream ended.
    }
    match String::from_utf8(body) {
        Ok(text) => MessageRead::Message(text),
        Err(_) => {
            MessageRead::SoftError("parse error: framed message is not valid UTF-8".to_string())
        }
    }
}

/// Read JSON-RPC messages from `reader` — `Content-Length` framed or
/// newline-delimited (see `next_message`) — forwarding requests and parse
/// errors to `tx`. Runs on its own thread so `notifications/cancelled`
/// is consumed — and recorded in the cancellation registry — while
/// another thread is busy executing a long request. All other
/// notifications are dropped here (they expect no response); a
/// notification must never execute a mutation with no channel to report
/// the outcome. Returns when the stream ends or the receiver goes away.
///
/// A line with no `method` but an `id` plus `result`/`error` is a
/// response to a server-initiated request (currently only `roots/list`,
/// issue #133): it is routed to the session through `roots` when one is
/// attached, never answered as a request and never a parse error. A
/// `notifications/roots/list_changed` notification only sets the stale
/// flag in `roots` — the next `resources/list` re-asks for the list.
pub(crate) fn read_requests<R: BufRead>(
    reader: &mut R,
    tx: mpsc::Sender<Incoming>,
    roots: Option<RootsReader>,
) {
    loop {
        let message = match next_message(reader) {
            MessageRead::Message(text) => text,
            MessageRead::SoftError(msg) => {
                if tx.send(Incoming::ParseError(msg)).is_err() {
                    break;
                }
                continue;
            }
            MessageRead::HardError(msg) => {
                // One -32700 for the bad frame; the stream cannot be
                // resynced, so the reader ends here.
                let _ = tx.send(Incoming::ParseError(msg));
                break;
            }
            MessageRead::Eof => break,
        };
        let trimmed = message.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                if tx
                    .send(Incoming::ParseError(format!("parse error: {e}")))
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };
        let Some(obj) = value.as_object() else {
            // Not an object: the request parser reports the shape error,
            // exactly as before.
            if tx
                .send(Incoming::ParseError(
                    "parse error: JSON-RPC request must be an object".to_string(),
                ))
                .is_err()
            {
                break;
            }
            continue;
        };
        if obj.get("method").and_then(Value::as_str).is_none() {
            // No method: a response to a server-initiated request, or a
            // malformed line. Responses carry `id` plus `result`/`error`.
            let is_response =
                obj.contains_key("id") && (obj.contains_key("result") || obj.contains_key("error"));
            if is_response {
                if let Some(roots) = &roots {
                    let _ = roots.response_tx.send(ClientResponse {
                        id: obj.get("id").cloned().unwrap_or(Value::Null),
                        result: obj.get("result").cloned(),
                        error: obj
                            .get("error")
                            .and_then(|e| serde_json::from_value(e.clone()).ok()),
                    });
                }
                continue;
            }
            if tx
                .send(Incoming::ParseError(
                    "parse error: missing 'method' member".to_string(),
                ))
                .is_err()
            {
                break;
            }
            continue;
        }
        let request: JsonRpcRequest = match serde_json::from_value(value) {
            Ok(req) => req,
            Err(e) => {
                if tx
                    .send(Incoming::ParseError(format!("parse error: {e}")))
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };
        if request.id.is_none() {
            // Notification: cancellation is actionable, and so is
            // roots/list_changed (it only marks the cached roots stale).
            if request.method == "notifications/roots/list_changed" {
                if let Some(roots) = &roots {
                    roots.stale.store(true, Ordering::SeqCst);
                }
                continue;
            }
            handle_notification(&request);
            continue;
        }
        if tx.send(Incoming::Request(request)).is_err() {
            break;
        }
    }
}

/// Spawn the writer thread for a JSON-RPC stream: it owns `writer` and
/// writes every line it receives (responses and progress
/// notifications), flushing after each. The caller keeps the sender;
/// dropping every sender ends the thread (after it drains). Returns
/// the sender and the join handle — join it before returning from the
/// transport so the last response is never lost to process exit.
pub(crate) fn spawn_writer<W: Write + Send + 'static>(
    writer: W,
) -> (mpsc::Sender<String>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<String>();
    let handle = std::thread::spawn(move || {
        let mut writer = io::BufWriter::new(writer);
        for msg in rx {
            if writer.write_all(msg.as_bytes()).is_err() {
                break;
            }
            if writer.flush().is_err() {
                break;
            }
        }
        let _ = writer.flush();
    });
    (tx, handle)
}

/// Serialize a response the way the transport writes it: one JSON line
/// (the writer thread appends nothing — the newline is part of the
/// message, so progress notifications and responses share one shape).
pub(crate) fn response_line(response: &JsonRpcResponse) -> String {
    serde_json::to_string(response).unwrap_or_default() + "\n"
}

// ---------------------------------------------------------------------------
// MCP roots (issue #133)
// ---------------------------------------------------------------------------
//
// Roots are a *client* capability (MCP 2024-11-05, client/roots): the
// client declares `roots` in its `initialize` capabilities, the server
// learns the list by sending a `roots/list` request, and the client
// notifies `notifications/roots/list_changed` (no payload) when the list
// changes. Roots are advisory boundaries, not access control — the
// server uses them only to scope `resources/list`; tools and
// `resources/read` are never restricted by roots.
//
// The server never advertises a roots capability in `initialize`: roots
// is not a server capability in this protocol version.
//
// A `roots/list` round-trip is server-initiated, so it needs a request
// channel the transport did not have before this feature: the reader
// thread routes client responses (a JSON object with `id` plus
// `result`/`error` and no `method`) to the session that asked, and the
// executor waits for the matching response with a bounded timeout. A
// client that declared roots support but never answers cannot stall the
// session: the fetch fails, `resources/list` answers unscoped, and a
// later `list_changed` notification re-enables a retry. There is no
// channel over HTTP (one request/response, fresh session per request),
// so roots are never fetched there.

/// One workspace root the client declared: a `file://` URI resolved to
/// a filesystem path (canonicalized when possible; the raw path
/// otherwise), plus the client's optional display name.
#[derive(Clone, Debug)]
pub(crate) struct Root {
    pub path: PathBuf,
    // The client's optional display name: part of the MCP root shape,
    // kept for debugging and tests; scoping only needs the path.
    #[allow(dead_code)]
    pub name: Option<String>,
}

/// A response from the client to a server-initiated request (currently
/// only `roots/list`). Carried from the reader thread to the session
/// that asked; never answered as a request.
#[derive(Clone, Debug)]
pub(crate) struct ClientResponse {
    pub id: Value,
    pub result: Option<Value>,
    pub error: Option<JsonRpcError>,
}

/// What the reader thread needs to route server-initiated protocol
/// traffic: client responses to our `roots/list` requests, and the
/// staleness flag set on `notifications/roots/list_changed`.
pub(crate) struct RootsReader {
    pub response_tx: mpsc::Sender<ClientResponse>,
    pub stale: Arc<AtomicBool>,
}

/// Transport handles for the server-initiated `roots/list` round-trip.
/// Owned by one session; absent (via `Session::new`) on transports
/// without a channel (HTTP).
struct RootsChannel {
    /// Writer sender: the `roots/list` request goes out on this channel.
    out_tx: mpsc::Sender<String>,
    /// Client responses arrive here, fed by the reader thread.
    responses: mpsc::Receiver<ClientResponse>,
    /// Set by the reader thread on `notifications/roots/list_changed`.
    stale: Arc<AtomicBool>,
    /// Server-chosen request ids (`hashline-roots-<n>`).
    next_id: AtomicU64,
}

/// How long a `roots/list` round-trip may take before the server gives
/// up and answers `resources/list` unscoped. A well-behaved local
/// client answers immediately; the bound only stops a client that
/// declared roots support but never answers from stalling the session.
const ROOTS_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum roots kept from one `roots/list` answer (same bound as the
/// 64-entry file cache; a client offering more is almost certainly a bug).
const MAX_ROOTS: usize = 64;

/// Resolve a root `file://` URI to a filesystem path, or `None` when
/// the URI is not a `file://` URI or its path is malformed.
/// `file://localhost/` is accepted (same as `file:///`); on Windows a
/// `file:///C:/...` URI loses its leading slash. The path is
/// canonicalized when possible so it compares equal to the cache's
/// canonical keys; when the target does not exist (yet) the raw path is
/// kept — it simply matches nothing.
fn root_path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = decode_resource_path(rest).ok()?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }
    let mut path = decoded;
    // Windows drive URI: file:///C:/x -> C:/x (a leading slash before a
    // drive letter is not a drive path on Windows).
    if path.len() >= 3
        && path.as_bytes()[0] == b'/'
        && path.as_bytes()[1].is_ascii_alphabetic()
        && path.as_bytes()[2] == b':'
    {
        path.remove(0);
    }
    let pb = PathBuf::from(&path);
    Some(std::fs::canonicalize(&pb).unwrap_or(pb))
}

/// Parse a `roots/list` result into roots. Only `file://` URIs are kept
/// (the spec MUSTs them); anything else is dropped, never an error — a
/// client sending a bad root is a client bug, and dropping it keeps the
/// session working. `None` when the result is not a `{roots: [...]}` object
/// at all: a protocol violation, so the fetch fails and `resources/list`
/// answers unscoped.
fn parse_roots_result(result: &Value) -> Option<Vec<Root>> {
    let roots = result.get("roots")?.as_array()?;
    let mut out = Vec::new();
    for entry in roots {
        if out.len() >= MAX_ROOTS {
            break;
        }
        let Some(uri) = entry.get("uri").and_then(Value::as_str) else {
            continue;
        };
        let Some(path) = root_path_from_uri(uri) else {
            continue;
        };
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        out.push(Root { path, name });
    }
    Some(out)
}

/// True when `path` is under `root` (component-wise: `/a/bc` is not
/// under `/a/b`).
fn path_under_root(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// Fetch the client's roots with a server-initiated `roots/list`
/// request, or `None` when the client doesn't support roots, the
/// round-trip failed or timed out, or the client answered with an error
/// or a malformed result. Never fails the caller: `resources/list`
/// answers unscoped instead.
fn fetch_roots(session: &mut Session, timeout: Duration) -> Option<Vec<Root>> {
    let channel = session.roots_channel.as_mut()?;
    let id_num = channel.next_id.fetch_add(1, Ordering::SeqCst);
    let id = Value::String(format!("hashline-roots-{id_num}"));
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "roots/list",
    });
    let line = serde_json::to_string(&request).unwrap_or_default() + "\n";
    if channel.out_tx.send(line).is_err() {
        return None; // Writer gone: the transport is shutting down.
    }
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match channel.responses.recv_timeout(remaining) {
            Ok(resp) => {
                if resp.id != id {
                    // Stale answer to an earlier timed-out fetch.
                    continue;
                }
                if resp.error.is_some() {
                    // The client refused the roots/list request.
                    return None;
                }
                return resp.result.as_ref().and_then(parse_roots_result);
            }
            Err(_) => return None, // Timeout, or the reader thread ended.
        }
    }
}

/// Make sure the session's cached roots are fresh: fetch them with a
/// server-initiated `roots/list` when the client declared roots support
/// and nothing is cached (or the list changed). Never fails the caller.
fn ensure_roots(session: &mut Session) {
    ensure_roots_with_timeout(session, ROOTS_LIST_TIMEOUT);
}

fn ensure_roots_with_timeout(session: &mut Session, timeout: Duration) {
    if !session.roots_supported || session.roots_channel.is_none() {
        return;
    }
    // Consume a list_changed notification, if one arrived: the cache is
    // stale and a previous failure no longer blocks a retry.
    let stale = session
        .roots_channel
        .as_ref()
        .map(|c| c.stale.swap(false, Ordering::SeqCst))
        .unwrap_or(false);
    if stale {
        session.roots_cached = None;
        session.roots_fetch_failed = false;
    }
    if session.roots_cached.is_some() || session.roots_fetch_failed {
        return;
    }
    match fetch_roots(session, timeout) {
        Some(roots) => session.roots_cached = Some(roots),
        None => session.roots_fetch_failed = true,
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

pub struct Session {
    _server_info: Option<Value>,
    /// The client declared the roots capability in `initialize`.
    roots_supported: bool,
    /// Roots from the last `roots/list` round-trip (`None` = unknown).
    roots_cached: Option<Vec<Root>>,
    /// A `roots/list` round-trip already failed (or timed out); don't
    /// retry until a list_changed notification arrives.
    roots_fetch_failed: bool,
    /// Channel for the server-initiated `roots/list` round-trip; `None`
    /// on transports without one (HTTP) and in tests.
    roots_channel: Option<RootsChannel>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn new() -> Self {
        Session {
            _server_info: None,
            roots_supported: false,
            roots_cached: None,
            roots_fetch_failed: false,
            roots_channel: None,
        }
    }

    /// Attach the transport channel for the server-initiated `roots/list`
    /// round-trip (stdio and Unix socket transports; not HTTP). The
    /// reader thread gets the matching `RootsReader` separately.
    pub(crate) fn attach_roots(
        &mut self,
        out_tx: mpsc::Sender<String>,
        responses: mpsc::Receiver<ClientResponse>,
        stale: Arc<AtomicBool>,
    ) {
        self.roots_channel = Some(RootsChannel {
            out_tx,
            responses,
            stale,
            next_id: AtomicU64::new(1),
        });
    }

    /// Drop the roots channel at shutdown. The channel holds a clone of
    /// the writer sender, so it must be released before the writer is
    /// joined — otherwise the writer channel never closes and the join
    /// blocks forever (the server would never exit on stdin EOF / socket
    /// close).
    pub(crate) fn detach_roots(&mut self) {
        self.roots_channel = None;
    }
}

// ---------------------------------------------------------------------------
// Main request handler
// ---------------------------------------------------------------------------

pub fn handle_request(request: &JsonRpcRequest, session: &mut Session) -> JsonRpcResponse {
    let id = request.id.clone();
    // A request the client already cancelled answers -32800 without
    // executing (issue #133). The entry is consumed here so a later
    // request reusing the id is not poisoned.
    if let Some(id_value) = &request.id {
        if crate::cancel::is_request_cancelled(id_value) {
            crate::cancel::clear_request(id_value);
            return cancelled_response(id);
        }
    }
    let result: Result<Value, JsonRpcError> = match request.method.as_str() {
        "initialize" => {
            // Roots is a client capability (issue #133): record whether
            // this client offers it, so the first `resources/list` can
            // ask for the list. A re-initialize clears the cached roots
            // (a new capability set takes effect). The server advertises
            // no roots capability itself — roots is not a server
            // capability in this protocol version.
            let roots_cap = request
                .params
                .as_ref()
                .and_then(|p| p.get("capabilities"))
                .and_then(|c| c.get("roots"));
            session.roots_supported = roots_cap.is_some_and(Value::is_object);
            session.roots_cached = None;
            session.roots_fetch_failed = false;
            let info = serde_json::json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
                "serverInfo": {
                    "name": "hashline",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": MCP_INSTRUCTIONS
            });
            session._server_info = Some(info.clone());
            Ok(info)
        }
        "tools/list" => Ok(serde_json::to_value(tool_list()).unwrap_or_default()),
        "prompts/list" => Ok(prompt_list()),
        "prompts/get" => {
            let name = request
                .params
                .as_ref()
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str);
            match name {
                Some(name) => {
                    let args = request
                        .params
                        .as_ref()
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or(serde_json::json!({}));
                    prompt_get(name, &args)
                }
                None => Err(JsonRpcError {
                    code: -32602,
                    message: "missing 'name' parameter for prompts/get".to_string(),
                    data: None,
                }),
            }
        }
        "notifications/cancelled" => {
            // A cancellation sent as a request (with an id) rather than a
            // notification: record it and answer with an empty result.
            // The usual notification path is handled by the transport
            // before it reaches here.
            handle_notification(request);
            Ok(serde_json::json!({}))
        }
        "notifications/roots/list_changed" => {
            // Same as the notification path, but sent as a request: mark
            // the cached roots stale (the next `resources/list` re-asks)
            // and answer with an empty result.
            session.roots_cached = None;
            session.roots_fetch_failed = false;
            Ok(serde_json::json!({}))
        }
        "resources/list" => Ok(resource_list(session)),
        "resources/read" => {
            let uri = request
                .params
                .as_ref()
                .and_then(|p| p.get("uri"))
                .and_then(Value::as_str);
            match uri {
                Some(uri) => handle_resource_read(uri),
                None => Err(JsonRpcError {
                    code: -32602,
                    message: "missing 'uri' parameter for resources/read".to_string(),
                    data: None,
                }),
            }
        }
        "tools/call" => {
            let params = request
                .params
                .as_ref()
                .and_then(|p| p.as_object())
                .cloned()
                .unwrap_or_default();
            let tool_name = params.get("name").and_then(|v| v.as_str());
            match tool_name {
                Some(name) => {
                    let arguments = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or(serde_json::json!({}));
                    call_tool(name, &arguments)
                }
                // A missing tool name is an invalid-params error (-32602),
                // not "method not found" (-32601).
                None => Err(JsonRpcError {
                    code: -32602,
                    message: "missing 'name' parameter for tools/call".to_string(),
                    data: None,
                }),
            }
        }
        "ping" => Ok(serde_json::json!({})),
        // -32601 Method not found — reserved for unknown JSON-RPC methods.
        _ => Err(JsonRpcError {
            code: -32601,
            message: format!("unknown method: {}", request.method),
            data: None,
        }),
    };

    // The request is done: forget its cancellation entry so a later
    // request reusing the id is not poisoned (the transport's
    // end_request does the same for the thread-local context; clearing
    // twice is harmless).
    if let Some(id_value) = &request.id {
        crate::cancel::clear_request(id_value);
    }

    match result {
        Ok(data) => JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id,
            result: Some(data),
            error: None,
        },
        Err(error) => JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(error),
        },
    }
}

pub fn write_error<W: Write>(
    writer: &mut W,
    id: Option<Value>,
    code: i32,
    message: &str,
    data: Option<Value>,
) -> io::Result<()> {
    let response = JsonRpcResponse {
        jsonrpc: "2.0".into(),
        // JSON-RPC requires `"id": null` on errors where the request id
        // could not be determined (e.g. parse errors) — omitting the member
        // is a spec violation that strict clients reject.
        id: Some(id.unwrap_or(Value::Null)),
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.to_string(),
            data,
        }),
    };
    serde_json::to_writer(&mut *writer, &response)?;
    writeln!(&mut *writer)
}

pub fn dispatch_tool(
    tool_name: &str,
    params: &Option<Value>,
    _session: &mut Session,
) -> Result<Value, JsonRpcError> {
    let args = params
        .as_ref()
        .and_then(|p| p.as_object())
        .and_then(|o| o.get("arguments"))
        .cloned()
        .unwrap_or(serde_json::json!({}));
    // Propagate the JSON-RPC error code: -32602 for parameter problems,
    // never the -32601 that was previously applied to everything.
    call_tool(tool_name, &args)
}

/// Run the MCP server (CLI entry point).
///
/// The transport runs on three threads (issue #133): a reader thread
/// consumes input lines — so `notifications/cancelled` reaches the
/// cancellation registry while another request is executing — the main
/// thread executes one request at a time, and a writer thread owns
/// stdout and writes responses and progress notifications as they
/// arrive. Responses stay in request order (the main thread waits for
/// each one before taking the next request); progress notifications
/// interleave before their request's response. The writer thread is
/// joined before returning so the last response is never lost to
/// process exit; the reader thread is detached (it ends on EOF, and
/// the process exits with it otherwise).
pub fn run(_cmd: McpCmd) -> Result<(), HashlineError> {
    let (out_tx, writer) = spawn_writer(io::stdout());
    let (req_tx, req_rx) = mpsc::channel::<Incoming>();
    // Channel for the server-initiated `roots/list` round-trip (issue
    // #133): the reader thread routes client responses to the session,
    // and the session's fetch waits on them with a bounded timeout.
    let (resp_tx, resp_rx) = mpsc::channel::<ClientResponse>();
    let roots_stale = Arc::new(AtomicBool::new(false));
    let mut session = Session::new();
    session.attach_roots(out_tx.clone(), resp_rx, Arc::clone(&roots_stale));
    let mut reader = io::BufReader::new(io::stdin());
    let roots_reader = RootsReader {
        response_tx: resp_tx,
        stale: roots_stale,
    };
    std::thread::spawn(move || read_requests(&mut reader, req_tx, Some(roots_reader)));

    for incoming in req_rx {
        match incoming {
            Incoming::ParseError(msg) => {
                let response = JsonRpcResponse {
                    jsonrpc: "2.0".into(),
                    id: Some(Value::Null),
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: msg,
                        data: None,
                    }),
                };
                if out_tx.send(response_line(&response)).is_err() {
                    break;
                }
            }
            Incoming::Request(request) => {
                let token = progress_token_of(&request);
                crate::cancel::begin_request(request.id.as_ref(), token, Some(out_tx.clone()));
                let response = handle_request(&request, &mut session);
                crate::cancel::end_request();
                if out_tx.send(response_line(&response)).is_err() {
                    break;
                }
            }
        }
    }

    session.detach_roots();
    drop(out_tx);
    let _ = writer.join();
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- Tool results must flag failures (bd-bx2) -------------------------
    //
    // The daemon answers with the MCP `CallToolResult` shape. A tool failure
    // has to be distinguishable from a success, otherwise a CLI command
    // routed through the daemon reports exit 0 for every error.

    #[test]
    fn tool_result_flags_failures_with_is_error() {
        let failed = tool_result(err_output(&HashlineError::FileNotFound {
            path: "missing.txt".into(),
        }));
        assert_eq!(failed["isError"], json!(true), "{failed}");
        // The structured error must carry kind/hint, not just prose.
        let sc = &failed["structuredContent"];
        assert_eq!(sc["success"], json!(false), "{sc}");
        assert_eq!(sc["kind"], json!("FILE_NOT_FOUND"), "{sc}");
        assert!(sc["hint"].is_string(), "{sc}");
        assert!(sc["details"]["path"].is_string(), "{sc}");

        let ok = tool_result(ok_output(
            "OK file.txt#abcd lines=1".to_string(),
            json!({"success": true}),
        ));
        assert!(
            ok.get("isError").is_none(),
            "success must not be flagged: {ok}"
        );
        assert!(ok["structuredContent"].is_object(), "{ok}");
    }

    #[test]
    fn tool_result_flags_structured_failure_without_error_prefix() {
        // A handler that reports failure only via `"success": false` (e.g. a
        // JSON-mode error payload) must still set isError.
        let result = tool_result(ok_output(
            "{\"success\":false,\"kind\":\"IO\"}".to_string(),
            json!({"success": false, "kind": "IO"}),
        ));
        assert_eq!(result["isError"], json!(true), "{result}");
    }

    #[test]
    fn tool_call_on_missing_file_sets_is_error() {
        let args = json!({"file": "/nonexistent/path/does/not/exist.txt"});
        let result = call_tool("read", &args).expect("call_tool should return a result");
        assert_eq!(result["isError"], json!(true), "{result}");
    }

    #[test]
    fn tool_call_success_has_no_is_error_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "hello\n").unwrap();
        let args = json!({"file": path.to_string_lossy()});
        let result = call_tool("read", &args).expect("call_tool should return a result");
        assert!(result.get("isError").is_none(), "{result}");
    }

    #[test]
    fn initialize_includes_instructions() {
        let mut session = Session::new();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "initialize".into(),
            params: None,
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut session);
        let result = resp.result.unwrap();
        let instructions = result.get("instructions").and_then(|v| v.as_str());
        assert!(
            instructions.is_some(),
            "initialize response must include 'instructions' field"
        );
        let text = instructions.unwrap();
        assert!(
            text.contains("hashline"),
            "instructions should mention hashline"
        );
        assert!(
            text.contains("read"),
            "instructions should mention the read-first workflow"
        );
        assert!(
            text.contains("str_replace"),
            "instructions should mention str_replace preference"
        );
        assert!(
            text.contains("stale"),
            "instructions should mention stale-read rejection"
        );
    }

    #[test]
    fn tools_list_preserves_api_and_describes_every_parameter() {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/list".into(),
            params: None,
            id: Some(json!(1)),
        };
        let response = handle_request(&request, &mut Session::new());
        assert!(response.error.is_none());
        let result = response.result.unwrap();
        let tools = result["tools"].as_array().unwrap();
        let expected = [
            (
                "read",
                json!({"file": "string", "json": "boolean"}),
                json!(["file"]),
            ),
            (
                "patch",
                json!({"file": "string", "patch": "string", "operations": "array", "request_id": "string", "dry_run": "boolean", "return_updated_anchors": "boolean", "json": "boolean", "strict": "boolean", "lock": "boolean"}),
                json!(["file"]),
            ),
            (
                "write",
                json!({"file": "string", "content": "string", "force": "boolean", "json": "boolean"}),
                json!(["file", "content"]),
            ),
            (
                "find_block",
                json!({"file": "string", "anchor": "string", "json": "boolean"}),
                json!(["file", "anchor"]),
            ),
            (
                "search",
                json!({"file": "string", "pattern": "string", "regex": "boolean", "ignore_case": "boolean", "limit": "integer", "json": "boolean"}),
                json!(["file", "pattern"]),
            ),
            (
                "verify",
                json!({"file": "string", "anchors": "array", "json": "boolean"}),
                json!(["file", "anchors"]),
            ),
            (
                "remove_file",
                json!({"file": "string", "json": "boolean"}),
                json!(["file"]),
            ),
            (
                "rename_file",
                json!({"src": "string", "dst": "string", "json": "boolean"}),
                json!(["src", "dst"]),
            ),
        ];
        assert_eq!(tools.len(), expected.len());
        for (name, parameter_types, required) in expected {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            assert!(
                !tool["description"].as_str().unwrap().trim().is_empty(),
                "{name}"
            );
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "{name}");
            assert_eq!(schema["required"], required, "{name}");
            let properties = schema["properties"].as_object().unwrap();
            let types = parameter_types.as_object().unwrap();
            assert_eq!(properties.len(), types.len(), "{name}");
            for (parameter, expected_type) in types {
                let property = &properties[parameter];
                assert_eq!(&property["type"], expected_type, "{name}.{parameter}");
                assert!(
                    !property["description"].as_str().unwrap().trim().is_empty(),
                    "{name}.{parameter}"
                );
            }
        }
    }

    #[test]
    fn patch_batch_failures_leave_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let original = "first\nsecond\nthird\n";
        std::fs::write(&path, original).unwrap();
        let file = path.to_str().unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let first_hash = read["lines"][0]["hash"].as_str().unwrap();
        let second_hash = read["lines"][1]["hash"].as_str().unwrap();
        let stale_hash = if second_hash == "0000" {
            "0001"
        } else {
            "0000"
        };
        let valid = format!("SWAP 1:{first_hash}:\n+replacement");
        for (patch, error_fragment) in [
            (
                format!("{valid}\nDEL 2:{stale_hash}"),
                "changed since last read",
            ),
            (
                format!("{valid}\nINS.PRE 2:{stale_hash}:\n+added"),
                "changed since last read",
            ),
            (
                format!("{valid}\nINS.POST 2:{stale_hash}:\n+added"),
                "changed since last read",
            ),
            (format!("{valid}\nSWAP"), "malformed operation"),
        ] {
            let request = JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: "tools/call".into(),
                params: Some(json!({"name": "patch", "arguments": {"file": file, "patch": patch}})),
                id: Some(json!(1)),
            };
            let response = handle_request(&request, &mut Session::new());
            assert!(response.error.is_none());
            let result = response.result.unwrap();
            assert_eq!(result["isError"], true, "{result}");
            assert!(
                result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(error_fragment),
                "{result}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn strict_patch_rejects_bare_anchor_through_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let original = "one\ntwo\nthree\n";
        std::fs::write(&path, original).unwrap();
        let file = path.to_str().unwrap();
        // Strict: bare anchor rejected, file untouched.
        let rejected = call_tool(
            "patch",
            &json!({"file": file, "patch": "SWAP 2:\n+replaced", "strict": true}),
        )
        .unwrap();
        assert_eq!(rejected.get("isError"), Some(&json!(true)), "{rejected}");
        assert!(
            rejected["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("bare line-number anchors"),
            "{rejected}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Non-strict: the same patch applies.
        let applied = call_tool(
            "patch",
            &json!({"file": file, "patch": "SWAP 2:\n+replaced"}),
        )
        .unwrap();
        assert!(applied.get("isError").is_none(), "{applied}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\nreplaced\nthree\n"
        );
    }

    #[test]
    fn advertised_patch_examples_apply_through_mcp() {
        let original = "one\ntwo\nthree\nfour\nfive\nsix\n";
        let expected = [
            "one\n    new value\nthree\nfour\nfive\nsix\n",
            "one\nfirst\nsecond\nfive\nsix\n",
            "one\ntwo\nadded\n\n+literal plus\n-literal minus\nthree\nfour\nfive\nsix\n",
            "one\nfive\nsix\n",
            "one\nreplacement\nthree\nfour\nsix\nlast\n",
        ];
        let examples: Vec<Value> = MCP_PATCH_FORMAT
            .lines()
            .filter_map(|line| line.split_once(": {\"name\":").map(|(_, rest)| rest))
            .map(|rest| serde_json::from_str(&format!("{{\"name\":{rest}")).unwrap())
            .collect();
        assert_eq!(examples.len(), expected.len());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        for (example, expected_text) in examples.iter().zip(expected) {
            std::fs::write(&path, original).unwrap();
            let read: Value =
                serde_json::from_str(&handle_read(path.to_str().unwrap(), true).text).unwrap();
            let mut args = example["arguments"].clone();
            args["file"] = json!(path.to_str().unwrap());
            // The examples deliberately use placeholders, not fabricated real hashes.
            args["patch"] = json!(
                args["patch"]
                    .as_str()
                    .unwrap()
                    .replace(
                        "2:ab",
                        &format!("2:{}", read["lines"][1]["hash"].as_str().unwrap())
                    )
                    .replace(
                        "5:cd",
                        &format!("5:{}", read["lines"][4]["hash"].as_str().unwrap())
                    )
            );
            let result = call_tool(example["name"].as_str().unwrap(), &args).unwrap();
            assert!(result.get("isError").is_none(), "{result}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected_text);
        }
    }

    #[test]
    fn patch_preview_preserves_parser_warnings_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        for original in ["alpha\nbeta\n", "alpha\r\nbeta\r\n"] {
            std::fs::write(&path, original).unwrap();
            let original_bytes = std::fs::read(&path).unwrap();
            let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
            let anchor = format!("2:{}", read["lines"][1]["hash"].as_str().unwrap());
            let patch = format!("SWAP {anchor}:\n-beta\n+added");
            let preview = call_tool(
                "patch",
                &json!({"file": file, "patch": patch, "dry_run": true}),
            )
            .unwrap();
            assert!(preview.get("isError").is_none(), "{preview}");
            let preview_text = preview["content"][0]["text"].as_str().unwrap();
            // Bounded diff output: parser warnings first, then diff rows —
            // never the entire proposed file.
            assert!(preview_text.starts_with("warnings:\n"), "{preview_text}");
            assert!(
                preview_text.contains(crate::messages::MINUS_ROW_REJECTED),
                "{preview_text}"
            );
            assert!(preview_text.contains("@@ -- ++ @@"), "{preview_text}");
            let expected = if original.contains("\r\n") {
                "alpha\r\n-beta\r\nadded\r\n"
            } else {
                "alpha\n-beta\nadded\n"
            };
            assert_ne!(preview_text.trim(), expected, "{preview_text}");
            assert_eq!(std::fs::read(&path).unwrap(), original_bytes);

            let applied = call_tool(
                "patch",
                &json!({"file": file, "patch": patch, "dry_run": false}),
            )
            .unwrap();
            assert!(applied.get("isError").is_none(), "{applied}");
            let applied_text = applied["content"][0]["text"].as_str().unwrap();
            assert!(applied_text.starts_with("OK "), "{applied_text}");
            assert!(
                applied_text.contains(crate::messages::MINUS_ROW_REJECTED),
                "{applied_text}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn patch_structured_operations_apply_through_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let h2 = read["lines"][1]["hash"].as_str().unwrap().to_string();
        let result = call_tool(
            "patch",
            &json!({"file": file, "operations": [
                {"op": "swap", "line": 2, "hash": h2, "lines": ["TWO"]},
                {"op": "insert", "at": "eof", "lines": ["four"]},
            ]}),
        )
        .unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\nTWO\nthree\nfour\n"
        );
    }

    #[test]
    fn patch_operations_and_patch_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let err = call_tool(
            "patch",
            &json!({"file": file, "patch": "DEL 1", "operations": [{"op": "delete", "line": 1}]}),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("exactly one"), "{err:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn patch_neither_patch_nor_operations_is_invalid_params() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let err = call_tool("patch", &json!({"file": file})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("missing"), "{err:?}");
    }

    #[test]
    fn patch_request_id_dedupes_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let h2 = read["lines"][1]["hash"].as_str().unwrap().to_string();
        // Unique per test run: the idempotency cache is process-global.
        let rid = format!("dedup-test-{}", dir.path().display());
        let args = json!({"file": file, "operations": [
            {"op": "swap", "line": 2, "hash": h2, "lines": ["TWO"]},
        ], "request_id": rid});
        let first = call_tool("patch", &args).unwrap();
        assert!(first.get("isError").is_none(), "{first}");
        let second = call_tool("patch", &args).unwrap();
        assert!(second.get("isError").is_none(), "{second}");
        assert_eq!(
            first, second,
            "retry must return the cached result verbatim"
        );
        // Applied exactly once: the swap landed, the file was not
        // re-patched (a second apply would have failed stale-anchor).
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\nTWO\nthree\n");
    }

    #[test]
    fn patch_request_id_reuse_with_different_args_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let h2 = read["lines"][1]["hash"].as_str().unwrap().to_string();
        let rid = format!("reuse-test-{}", dir.path().display());
        let first = call_tool(
            "patch",
            &json!({"file": file, "operations": [
                {"op": "swap", "line": 2, "hash": h2, "lines": ["TWO"]},
            ], "request_id": rid}),
        )
        .unwrap();
        assert!(first.get("isError").is_none(), "{first}");
        let second = call_tool(
            "patch",
            &json!({"file": file, "operations": [
                {"op": "delete", "line": 3},
            ], "request_id": rid}),
        )
        .unwrap();
        assert_eq!(second.get("isError"), Some(&json!(true)), "{second}");
        assert!(
            second["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("already used with different arguments"),
            "{second}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\nTWO\nthree\n");
    }

    #[test]
    fn search_tool_returns_anchors_through_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "alpha\nbeta\ngamma\nbeta two\n").unwrap();
        let result = call_tool("search", &json!({"file": file, "pattern": "beta"})).unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("matches=2"), "{text}");
        assert!(text.contains("2:"), "{text}");
        assert!(text.contains("|beta"), "{text}");
        assert!(!text.contains("alpha"), "{text}");

        let json_result = call_tool(
            "search",
            &json!({"file": file, "pattern": "beta", "json": true}),
        )
        .unwrap();
        let payload = &json_result["structuredContent"];
        assert_eq!(payload["match_count"], 2);
        assert_eq!(payload["matches"][0]["n"], 2);
        assert_eq!(payload["matches"][0]["content"], "beta");

        let bad = call_tool(
            "search",
            &json!({"file": file, "pattern": "(", "regex": true}),
        )
        .unwrap();
        assert_eq!(bad.get("isError"), Some(&json!(true)), "{bad}");
    }

    #[test]
    fn verify_tool_reports_stale_as_error_through_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let h1 = read["lines"][0]["hash"].as_str().unwrap().to_string();
        let h2 = read["lines"][1]["hash"].as_str().unwrap().to_string();
        let ok_result = call_tool(
            "verify",
            &json!({"file": file, "anchors": [format!("1:{h1}"), format!("2:{h2}"),]}),
        )
        .unwrap();
        assert!(ok_result.get("isError").is_none(), "{ok_result}");
        assert!(
            ok_result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("checked=2 ok=2"),
            "{ok_result}"
        );

        let stale_result = call_tool(
            "verify",
            &json!({"file": file, "anchors": ["2:0000"], "json": true}),
        )
        .unwrap();
        assert_eq!(
            stale_result.get("isError"),
            Some(&json!(true)),
            "{stale_result}"
        );
        assert_eq!(stale_result["structuredContent"]["stale"], 1);
        assert_eq!(
            stale_result["structuredContent"]["results"][0]["status"],
            "STALE"
        );
    }

    #[test]
    fn patch_returns_fresh_anchors_by_default_in_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        // No return_updated_anchors param: the listing comes back by default.
        let result = call_tool(
            "patch",
            &json!({"file": file, "patch": "SWAP 2:\n+replaced"}),
        )
        .unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(&format!("\n[{file}#")), "{text}");
        assert!(text.contains("1:"), "{text}");
        // Explicit false still opts out.
        let no_anchors = call_tool(
            "patch",
            &json!({"file": file, "patch": "SWAP 1:\n+uno", "return_updated_anchors": false}),
        )
        .unwrap();
        assert!(no_anchors.get("isError").is_none(), "{no_anchors}");
        let text = no_anchors["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains(&format!("\n[{file}#")), "{text}");
    }

    #[test]
    fn patch_with_lock_param_applies_through_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let file = path.to_str().unwrap();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let result = call_tool(
            "patch",
            &json!({"file": file, "patch": "SWAP 2:\n+replaced", "lock": true}),
        )
        .unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\nreplaced\nthree\n"
        );
        // The lock was released: a second locked patch succeeds.
        let again = call_tool(
            "patch",
            &json!({"file": file, "patch": "SWAP 1:\n+uno", "lock": true}),
        )
        .unwrap();
        assert!(again.get("isError").is_none(), "{again}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "uno\nreplaced\nthree\n"
        );
    }

    #[test]
    fn patch_preview_and_anchor_opt_in_match_descriptions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let file = path.to_str().unwrap();
        let patch = "INS.TAIL:\n+new";
        let preview = handle_patch(file, Some(patch), None, true, true, false, false, false);
        // Bounded unified-diff output, not the whole proposed file.
        assert_eq!(preview.text, "@@ -- ++ @@\n+new\n", "{}", preview.text);
        assert_eq!(preview.structured.as_ref().unwrap()["dry_run"], json!(true));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");

        let result = handle_patch(file, Some(patch), None, false, false, false, false, false);
        assert!(result.text.starts_with("OK "), "{}", result.text);
        if !crate::commands::patch::emit_anchors_from_env() {
            assert!(
                !result.text.contains(&format!("\n[{file}#")),
                "{}",
                result.text
            );
        }
        let result = handle_patch(
            file,
            Some("INS.HEAD:\n+first"),
            None,
            false,
            true,
            false,
            false,
            false,
        );
        let fresh_read = handle_read(file, false).text;
        let fresh_rows = fresh_read
            .lines()
            .skip(1)
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            result.text.contains(&format!("\n[{file}#")),
            "{}",
            result.text
        );
        assert!(result.text.ends_with(&fresh_rows), "{}", result.text);
    }

    #[test]
    fn initialize_server_info_and_capabilities() {
        let mut session = Session::new();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "initialize".into(),
            params: None,
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut session);
        let result = resp.result.unwrap();
        assert_eq!(result["serverInfo"]["name"], "hashline");
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(
            result["capabilities"]["resources"].is_object(),
            "initialize must advertise the resources capability: {result}"
        );
        assert!(
            result["capabilities"]["prompts"].is_object(),
            "initialize must advertise the prompts capability: {result}"
        );
    }

    // ---- MCP resources (issue #133) ---------------------------------------

    fn resources_request(method: &str, params: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: method.into(),
            params: Some(params),
            id: Some(json!(1)),
        }
    }

    #[test]
    fn resources_list_advertises_seen_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        // The cache keys by canonical path, so list entries carry the
        // canonical spelling (differs from the temp path where /tmp is a
        // symlink).
        let canonical = std::fs::canonicalize(&path).unwrap();
        let file = canonical.to_str().unwrap();
        // Populate the process-global cache via a read, like a real session.
        let _ = handle_read(file, false);
        let req = resources_request("resources/list", json!({}));
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        let resources = resp.result.unwrap()["resources"]
            .as_array()
            .unwrap()
            .clone();
        let uri = resource_uri_for(&canonical);
        let entry = resources
            .iter()
            .find(|r| r["uri"] == uri)
            .unwrap_or_else(|| panic!("list must include the file just read: {resources:?}"));
        assert_eq!(entry["name"], json!("seen.txt"), "{entry}");
        assert_eq!(entry["mimeType"], json!("text/plain"), "{entry}");
        assert!(
            entry["description"].as_str().unwrap().contains(file),
            "{entry}"
        );
        // The advertised URI round-trips to the same path.
        assert_eq!(parse_resource_uri(&uri).unwrap(), file);
    }

    #[test]
    fn resources_read_returns_anchored_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let file = path.to_str().unwrap();
        let uri = resource_uri_for(&path);
        let req = resources_request("resources/read", json!({"uri": uri}));
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        let result = resp.result.unwrap();
        let contents = result["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["uri"], json!(uri));
        assert_eq!(contents[0]["mimeType"], json!("text/plain"));
        // Same anchored listing as the read tool, so its anchors patch.
        let text = contents[0]["text"].as_str().unwrap();
        assert_eq!(text, handle_read(file, false).text, "{text}");
        assert!(text.contains("1:"), "{text}");
        assert!(text.contains("|alpha"), "{text}");
        assert!(text.contains("|beta"), "{text}");
    }

    #[test]
    fn resources_read_missing_file_is_an_error() {
        let uri = "hashline://file//nonexistent/path/does/not/exist.txt";
        let req = resources_request("resources/read", json!({"uri": uri}));
        let resp = handle_request(&req, &mut Session::new());
        let error = resp.error.as_ref().unwrap();
        assert_eq!(error.code, -32602, "{resp:?}");
        assert!(resp.result.is_none());
    }

    #[test]
    fn resources_read_rejects_bad_uris() {
        for uri in [
            "https://example.com/x.txt",
            "hashline://other/x.txt",
            "hashline://file/",
            "hashline://file/%zz",
            "hashline://file/%2",
            "hashline://file/%00",
        ] {
            let req = resources_request("resources/read", json!({"uri": uri}));
            let resp = handle_request(&req, &mut Session::new());
            assert_eq!(
                resp.error.as_ref().map(|e| e.code),
                Some(-32602),
                "URI {uri} must be rejected with -32602: {resp:?}"
            );
        }
        // Missing `uri` parameter entirely.
        let req = resources_request("resources/read", json!({}));
        let resp = handle_request(&req, &mut Session::new());
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(-32602),
            "{resp:?}"
        );
    }

    // ---- MCP roots (issue #133) ---------------------------------------

    fn initialize_request(caps: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "initialize".into(),
            params: Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": caps,
                "clientInfo": { "name": "test", "version": "0" }
            })),
            id: Some(json!(1)),
        }
    }

    #[test]
    fn initialize_records_client_roots_capability() {
        let mut session = Session::new();
        let resp = handle_request(
            &initialize_request(json!({ "roots": { "listChanged": true } })),
            &mut session,
        );
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(session.roots_supported);
        // `roots: {}` (no listChanged) still counts as support.
        let resp = handle_request(&initialize_request(json!({ "roots": {} })), &mut session);
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(session.roots_supported);
        // No roots capability at all: roots stay unknown.
        let resp = handle_request(&initialize_request(json!({})), &mut session);
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(!session.roots_supported);
        // A re-initialize clears the cached roots.
        session.roots_supported = true;
        session.roots_cached = Some(Vec::new());
        let resp = handle_request(&initialize_request(json!({})), &mut session);
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(session.roots_cached.is_none());
        assert!(!session.roots_supported);
    }

    #[test]
    fn roots_result_parses_file_uris_only() {
        let result = json!({
            "roots": [
                { "uri": "file:///tmp/ws", "name": "ws" },
                { "uri": "https://example.com/ws" },
                { "uri": "relative/path" },
                { "name": "no uri" },
                { "uri": "file:///tmp/ws%20two" },
                { "uri": "file:///tmp/%zz" },
            ]
        });
        let roots = parse_roots_result(&result).unwrap();
        assert_eq!(roots.len(), 2, "{roots:?}");
        assert_eq!(roots[0].name.as_deref(), Some("ws"));
        assert!(roots[0].path.ends_with("ws"), "{roots:?}");
        assert!(roots[1].path.ends_with("ws two"), "{roots:?}");
        assert!(parse_roots_result(&json!({})).is_none());
        assert!(parse_roots_result(&json!({ "roots": "nope" })).is_none());
        assert_eq!(
            parse_roots_result(&json!({ "roots": [] })).unwrap().len(),
            0
        );
    }

    #[test]
    fn root_path_from_uri_handles_windows_drives() {
        // The drive form parses on any platform (the leading slash is
        // stripped); canonicalization only resolves existing paths.
        let p = root_path_from_uri("file:///C:/work/x").unwrap();
        assert_eq!(p, PathBuf::from("C:/work/x"));
        assert!(root_path_from_uri("file://localhost/tmp/ws").is_some());
        assert!(root_path_from_uri("file:///tmp/ws").is_some());
        assert!(root_path_from_uri("https://example.com/x").is_none());
        assert!(root_path_from_uri("/tmp/ws").is_none());
        assert!(root_path_from_uri("file://").is_none());
        assert!(root_path_from_uri("file:///tmp/%zz").is_none());
    }

    fn listed_uris(resp: JsonRpcResponse) -> Vec<String> {
        assert!(resp.error.is_none(), "{resp:?}");
        resp.result.unwrap()["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["uri"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn roots_scope_filters_resource_list() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let out = dir.path().join("out");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&out).unwrap();
        let inside = ws.join("a.txt");
        let outside = out.join("b.txt");
        std::fs::write(&inside, "alpha\n").unwrap();
        std::fs::write(&outside, "beta\n").unwrap();
        let inside_c = std::fs::canonicalize(&inside).unwrap();
        let outside_c = std::fs::canonicalize(&outside).unwrap();
        let ws_c = std::fs::canonicalize(&ws).unwrap();
        // Populate the process-global cache via reads, like a real session.
        let _ = handle_read(inside_c.to_str().unwrap(), false);
        let _ = handle_read(outside_c.to_str().unwrap(), false);
        let req = resources_request("resources/list", json!({}));
        // Roots unknown: both files advertised (existing behavior).
        let mut session = Session::new();
        let uris = listed_uris(handle_request(&req, &mut session));
        assert!(uris.contains(&resource_uri_for(&inside_c)), "{uris:?}");
        assert!(uris.contains(&resource_uri_for(&outside_c)), "{uris:?}");
        // Roots known: only the file under the root.
        session.roots_supported = true;
        session.roots_cached = Some(vec![Root {
            path: ws_c,
            name: None,
        }]);
        let uris = listed_uris(handle_request(&req, &mut session));
        assert!(uris.contains(&resource_uri_for(&inside_c)), "{uris:?}");
        assert!(!uris.contains(&resource_uri_for(&outside_c)), "{uris:?}");
        // Roots known but empty: nothing is in scope.
        session.roots_cached = Some(Vec::new());
        let uris = listed_uris(handle_request(&req, &mut session));
        assert!(!uris.contains(&resource_uri_for(&inside_c)), "{uris:?}");
        assert!(!uris.contains(&resource_uri_for(&outside_c)), "{uris:?}");
    }

    #[test]
    fn roots_list_changed_request_clears_cache() {
        let mut session = Session::new();
        session.roots_cached = Some(Vec::new());
        session.roots_fetch_failed = true;
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "notifications/roots/list_changed".into(),
            params: None,
            id: Some(json!(9)),
        };
        let resp = handle_request(&req, &mut session);
        assert!(resp.error.is_none(), "{resp:?}");
        assert_eq!(resp.result, Some(json!({})));
        assert!(session.roots_cached.is_none());
        assert!(!session.roots_fetch_failed);
    }

    #[test]
    fn read_requests_routes_client_responses_and_roots_changed() {
        use std::io::Cursor;
        let (resp_tx, resp_rx) = mpsc::channel::<ClientResponse>();
        let stale = Arc::new(AtomicBool::new(false));
        let (req_tx, req_rx) = mpsc::channel::<Incoming>();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":\"hashline-roots-1\",\"result\":{\"roots\":[]}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/roots/list_changed\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        read_requests(
            &mut reader,
            req_tx,
            Some(RootsReader {
                response_tx: resp_tx,
                stale: Arc::clone(&stale),
            }),
        );
        // The roots/list response went to the roots channel, not the
        // request channel, and is not a parse error.
        let resp = resp_rx.try_recv().expect("response must be routed");
        assert_eq!(resp.id, json!("hashline-roots-1"));
        assert_eq!(resp.result, Some(json!({ "roots": [] })));
        assert!(resp.error.is_none());
        // The list_changed notification only set the stale flag.
        assert!(stale.load(Ordering::SeqCst));
        // The ping request arrived as a request.
        match req_rx.try_recv().expect("ping must arrive") {
            Incoming::Request(req) => assert_eq!(req.method, "ping"),
            Incoming::ParseError(msg) => panic!("ping became a parse error: {msg}"),
        }
        assert!(req_rx.try_recv().is_err());
        assert!(resp_rx.try_recv().is_err());
    }

    /// Drive `read_requests` over `input` and collect what arrived:
    /// (requests in order, parse-error messages, routed client
    /// responses, roots-stale flag).
    fn drive_read_requests(
        input: &[u8],
    ) -> (Vec<JsonRpcRequest>, Vec<String>, Vec<ClientResponse>, bool) {
        use std::io::Cursor;
        let (resp_tx, resp_rx) = mpsc::channel::<ClientResponse>();
        let stale = Arc::new(AtomicBool::new(false));
        let (req_tx, req_rx) = mpsc::channel::<Incoming>();
        let mut reader = Cursor::new(input);
        read_requests(
            &mut reader,
            req_tx,
            Some(RootsReader {
                response_tx: resp_tx,
                stale: Arc::clone(&stale),
            }),
        );
        let mut requests = Vec::new();
        let mut errors = Vec::new();
        while let Ok(incoming) = req_rx.try_recv() {
            match incoming {
                Incoming::Request(req) => requests.push(req),
                Incoming::ParseError(msg) => errors.push(msg),
            }
        }
        let mut responses = Vec::new();
        while let Ok(resp) = resp_rx.try_recv() {
            responses.push(resp);
        }
        (requests, errors, responses, stale.load(Ordering::SeqCst))
    }

    /// One `ping` request, framed the way a real MCP client sends it.
    fn framed_ping(id: u64) -> Vec<u8> {
        let json = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"ping\"}}");
        format!("Content-Length: {}\r\n\r\n{json}", json.len()).into_bytes()
    }

    #[test]
    fn framed_request_is_read() {
        let (requests, errors, responses, stale) = drive_read_requests(&framed_ping(1));
        assert!(errors.is_empty(), "{errors:?}");
        assert!(responses.is_empty());
        assert!(!stale);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "ping");
        assert_eq!(requests[0].id, Some(json!(1)));
    }

    #[test]
    fn framed_message_accepts_lf_endings_and_extra_headers() {
        let json = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let input = format!(
            "Content-Length: {}\nContent-Type: application/json\n\n{json}",
            json.len()
        );
        let (requests, errors, _, _) = drive_read_requests(input.as_bytes());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, Some(json!(2)));
    }

    #[test]
    fn framed_body_may_span_lines() {
        // Pretty-printed JSON: the length, not the newline, ends the
        // message — line-delimited reading could never carry this.
        let json = "{\n  \"jsonrpc\": \"2.0\",\n  \"id\": 3,\n  \"method\": \"ping\"\n}";
        let input = format!("Content-Length: {}\r\n\r\n{json}", json.len());
        let (requests, errors, _, _) = drive_read_requests(input.as_bytes());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, Some(json!(3)));
    }

    #[test]
    fn framed_notification_and_response_are_routed() {
        let changed = r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#;
        let resp = r#"{"jsonrpc":"2.0","id":"hashline-roots-1","result":{"roots":[]}}"#;
        let mut input = format!("Content-Length: {}\r\n\r\n{changed}", changed.len()).into_bytes();
        input.extend_from_slice(format!("Content-Length: {}\r\n\r\n{resp}", resp.len()).as_bytes());
        let (requests, errors, responses, stale) = drive_read_requests(&input);
        assert!(requests.is_empty());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(stale);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].id, json!("hashline-roots-1"));
    }

    #[test]
    fn line_delimited_and_framed_messages_mix_in_order() {
        let mut input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".to_vec();
        input.extend_from_slice(&framed_ping(2));
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n");
        let (requests, errors, _, _) = drive_read_requests(&input);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].id, Some(json!(1)));
        assert_eq!(requests[1].id, Some(json!(2)));
        assert_eq!(requests[2].id, Some(json!(3)));
    }

    #[test]
    fn bad_content_length_reports_once_and_ends_reader() {
        // The length is unparseable, so the frame boundary is unknown:
        // one -32700, then the reader ends — the body must NOT execute
        // as a standalone message.
        let input =
            b"Content-Length: abc\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}";
        let (requests, errors, _, _) = drive_read_requests(input);
        assert!(requests.is_empty(), "body must not execute");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("Content-Length"), "{}", errors[0]);
    }

    #[test]
    fn duplicate_content_length_reports_once_and_ends_reader() {
        let input =
            b"Content-Length: 40\r\nContent-Length: 40\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}";
        let (requests, errors, _, _) = drive_read_requests(input);
        assert!(requests.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("duplicate"), "{}", errors[0]);
    }

    #[test]
    fn oversized_content_length_reports_once_and_ends_reader() {
        let input = b"Content-Length: 16777217\r\n\r\n{}";
        let (requests, errors, _, _) = drive_read_requests(input);
        assert!(requests.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("16777217"), "{}", errors[0]);
    }

    #[test]
    fn oversized_header_block_reports_once_and_ends_reader() {
        // One 70 KiB padding header: past the 64 KiB header cap.
        let mut input = b"Content-Length: 40\r\n".to_vec();
        input.extend_from_slice(b"X-Pad: ");
        input.extend_from_slice(&vec![b'a'; 70_000]);
        input.extend_from_slice(b"\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}");
        let (requests, errors, _, _) = drive_read_requests(&input);
        assert!(requests.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("headers"), "{}", errors[0]);
    }

    #[test]
    fn eof_mid_body_ends_reader_silently() {
        let input = b"Content-Length: 100\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,";
        let (requests, errors, _, _) = drive_read_requests(input);
        assert!(requests.is_empty());
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn framed_body_bad_json_is_soft_error_and_stream_continues() {
        let mut input = b"Content-Length: 7\r\n\r\nnotjson".to_vec();
        input.extend_from_slice(&framed_ping(5));
        let (requests, errors, _, _) = drive_read_requests(&input);
        assert_eq!(errors.len(), 1);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, Some(json!(5)));
    }

    #[test]
    fn framed_body_invalid_utf8_is_soft_error_and_stream_continues() {
        let mut input = b"Content-Length: 2\r\n\r\n".to_vec();
        input.extend_from_slice(&[0xff, 0xfe]);
        input.extend_from_slice(&framed_ping(6));
        let (requests, errors, _, _) = drive_read_requests(&input);
        assert_eq!(errors.len(), 1);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, Some(json!(6)));
    }

    #[test]
    fn content_length_name_is_case_insensitive() {
        let json = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
        let input = format!("content-length: {}\r\n\r\n{json}", json.len());
        let (requests, errors, _, _) = drive_read_requests(input.as_bytes());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, Some(json!(7)));
    }

    #[test]
    fn empty_framed_body_is_skipped_like_an_empty_line() {
        let mut input = b"Content-Length: 0\r\n\r\n".to_vec();
        input.extend_from_slice(&framed_ping(8));
        let (requests, errors, _, _) = drive_read_requests(&input);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, Some(json!(8)));
    }

    #[test]
    fn line_delimited_messages_still_work() {
        let input =
            b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\nnot json\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n";
        let (requests, errors, _, _) = drive_read_requests(input);
        assert_eq!(requests.len(), 2);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn roots_fetch_round_trip_with_fake_client() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let ws_c = std::fs::canonicalize(&ws).unwrap();
        let (out_tx, out_rx) = mpsc::channel::<String>();
        let (resp_tx, resp_rx) = mpsc::channel::<ClientResponse>();
        let stale = Arc::new(AtomicBool::new(false));
        let mut session = Session::new();
        session.attach_roots(out_tx, resp_rx, Arc::clone(&stale));
        session.roots_supported = true;
        // Fake client: answer the roots/list request with one root.
        let ws_uri = file_uri(&ws_c);
        let handle = std::thread::spawn(move || {
            let line = out_rx.recv().expect("server must send roots/list");
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["method"], "roots/list");
            let id = req["id"].clone();
            resp_tx
                .send(ClientResponse {
                    id,
                    result: Some(json!({ "roots": [{ "uri": ws_uri, "name": "ws" }] })),
                    error: None,
                })
                .unwrap();
        });
        let roots = fetch_roots(&mut session, Duration::from_secs(5)).expect("fetch must succeed");
        handle.join().unwrap();
        assert_eq!(roots.len(), 1, "{roots:?}");
        assert_eq!(roots[0].path, ws_c);
        assert_eq!(roots[0].name.as_deref(), Some("ws"));
    }

    #[test]
    fn roots_fetch_times_out_and_marks_failed() {
        let (out_tx, _out_rx) = mpsc::channel::<String>();
        let (_resp_tx, resp_rx) = mpsc::channel::<ClientResponse>();
        let stale = Arc::new(AtomicBool::new(false));
        let mut session = Session::new();
        session.attach_roots(out_tx, resp_rx, Arc::clone(&stale));
        session.roots_supported = true;
        // No client thread answers: the fetch must give up quickly.
        let start = Instant::now();
        assert!(fetch_roots(&mut session, Duration::from_millis(100)).is_none());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "fetch must time out, not hang"
        );
        // And ensure_roots records the failure (no retry until notified).
        ensure_roots_with_timeout(&mut session, Duration::from_millis(100));
        assert!(session.roots_fetch_failed);
        assert!(session.roots_cached.is_none());
        // A list_changed notification re-enables a retry.
        session
            .roots_channel
            .as_ref()
            .unwrap()
            .stale
            .store(true, Ordering::SeqCst);
        ensure_roots_with_timeout(&mut session, Duration::from_millis(100));
        assert!(session.roots_fetch_failed);
    }

    /// A canonical path as a `file://` URI, the way a real client sends
    /// a root (`file:///tmp/ws`, `file:///C:/ws` on Windows).
    fn file_uri(path: &Path) -> String {
        let s = path.to_string_lossy().replace('\\', "/");
        // On Windows, `canonicalize` returns a verbatim `\\?\C:\...` path;
        // a real client sends `file:///C:/...`, so strip that prefix first.
        let s = s.strip_prefix("//?/").unwrap_or(&s);
        format!("file:///{}", s.trim_start_matches('/'))
    }

    #[test]
    fn resource_uri_round_trips_special_chars() {
        // `?` is not a legal filename character on Windows, so the
        // on-disk part of this test uses space + `#` only; `?` is covered
        // below by the pure encode/decode round-trip.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a b#c.txt");
        std::fs::write(&path, "spaced\n").unwrap();
        let uri = resource_uri_for(&path);
        assert!(
            !uri.contains(' ') && !uri.contains('#'),
            "special chars must be percent-encoded: {uri}"
        );
        assert_eq!(parse_resource_uri(&uri).unwrap(), path.to_str().unwrap());
        // And the file is readable through the encoded URI.
        let req = resources_request("resources/read", json!({"uri": uri}));
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(
            resp.result.unwrap()["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("|spaced"),
            "encoded URI must read the file"
        );
        // Pure round-trip (no file involved) for `?` and non-ASCII.
        for name in ["a?b.txt", "café.txt"] {
            let uri = resource_uri_for(Path::new(name));
            assert!(!uri.contains('?'), "{uri}");
            assert_eq!(parse_resource_uri(&uri).unwrap(), name);
        }
    }

    // ---- bd-mcp-surface-2tv regressions ----------------------------------

    #[test]
    fn json_rpc_null_id_is_answered_with_null() {
        // `"id": null` is a request, not a notification — it must be
        // answered with `"id": null` echoed back.
        let req: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"ping","id":null}"#).unwrap();
        assert_eq!(req.id, Some(Value::Null));
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        assert_eq!(resp.id, Some(Value::Null));
        let wire = serde_json::to_string(&resp).unwrap();
        assert!(wire.contains("\"id\":null"), "{wire}");

        // An absent `id` member is a notification: no response.
        let notif: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"ping"}"#).unwrap();
        assert!(notif.id.is_none());
    }

    #[test]
    fn json_rpc_error_codes_distinguish_params_from_method() {
        let mut session = Session::new();
        // Missing required tool argument → -32602 Invalid params.
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({"name": "read", "arguments": {}})),
            id: Some(json!(7)),
        };
        let resp = handle_request(&req, &mut session);
        assert_eq!(resp.error.as_ref().unwrap().code, -32602, "{resp:?}");
        assert_eq!(resp.id, Some(json!(7)));

        // Unknown tool name → -32602 (it is a params problem).
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({"name": "nope", "arguments": {}})),
            id: Some(json!(8)),
        };
        let resp = handle_request(&req, &mut session);
        assert_eq!(resp.error.as_ref().unwrap().code, -32602, "{resp:?}");

        // Unknown JSON-RPC method → -32601 Method not found.
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "bogus/method".into(),
            params: None,
            id: Some(json!(9)),
        };
        let resp = handle_request(&req, &mut session);
        assert_eq!(resp.error.as_ref().unwrap().code, -32601, "{resp:?}");
    }

    #[test]
    fn read_omits_phantom_trailing_empty_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let file = path.to_str().unwrap();

        let compact = handle_read(file, false).text;
        let rows: Vec<&str> = compact.lines().skip(1).collect();
        assert_eq!(rows.len(), 2, "{compact}");

        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        assert_eq!(read["lines"].as_array().unwrap().len(), 2, "{read}");
    }

    #[test]
    fn find_block_uses_cli_semantics_and_errors_like_cli() {
        let dir = tempfile::tempdir().unwrap();
        // A .rs file with no braces: the CLI reports BLOCK_UNRESOLVED; the
        // old MCP reimplementation silently fell back to the anchor line.
        let path = dir.path().join("plain.rs");
        std::fs::write(&path, "let x = 1;\nlet y = 2;\n").unwrap();
        let file = path.to_str().unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let anchor = format!("1:{}", read["lines"][0]["hash"].as_str().unwrap());
        let result = call_tool("find_block", &json!({"file": file, "anchor": anchor})).unwrap();
        assert_eq!(result["isError"], json!(true), "{result}");
        assert_eq!(
            result["structuredContent"]["kind"],
            json!("BLOCK_UNRESOLVED"),
            "{result}"
        );

        // Positive case: an indent-structured Python block resolves and does
        // not emit the phantom trailing empty line.
        let py = dir.path().join("m.py");
        std::fs::write(&py, "def f():\n    x = 1\n    return x\n\ny = 2\n").unwrap();
        let py_file = py.to_str().unwrap();
        let read: Value = serde_json::from_str(&handle_read(py_file, true).text).unwrap();
        let anchor = format!("2:{}", read["lines"][1]["hash"].as_str().unwrap());
        let result = call_tool("find_block", &json!({"file": py_file, "anchor": anchor})).unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("OK file="), "{text}");
        assert!(text.contains("lang=Python"), "{text}");
        let block = &result["structuredContent"]["block_lines"];
        assert!(
            block
                .as_array()
                .unwrap()
                .iter()
                .all(|l| { !(l["content"].as_str() == Some("") && l["n"].as_u64().unwrap() > 4) }),
            "{block}"
        );
    }

    #[test]
    fn patch_surfaces_apply_time_warnings() {
        // A boundary-echo payload is *repaired* during apply — the repair
        // changes file content, so its warning must reach the MCP client
        // (previously it went only to the server's stderr and was lost).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "aaa\nbbb\nccc\n").unwrap();
        let file = path.to_str().unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let anchor = format!("2:{}", read["lines"][1]["hash"].as_str().unwrap());
        // Payload restates the surviving lines above/below the range —
        // repair_boundary_echo drops both echoes.
        let patch = format!("SWAP {anchor}:\n+aaa\n+NEW\n+ccc");
        let result = call_tool(
            "patch",
            &json!({"file": file, "patch": patch, "json": true}),
        )
        .unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        let payload: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let warnings = payload["warnings"].as_array().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.as_str().unwrap().contains("Auto-repaired")),
            "{payload}"
        );
        assert_eq!(payload["changed"][0]["content"], json!("NEW"), "{payload}");
        // The repair actually happened on disk.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "aaa\nNEW\nccc\n");
    }

    #[test]
    fn patch_dry_run_is_bounded_and_json_has_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        let content: String = (0..300).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &content).unwrap();
        let file = path.to_str().unwrap();
        let read: Value = serde_json::from_str(&handle_read(file, true).text).unwrap();
        let anchor = format!("150:{}", read["lines"][149]["hash"].as_str().unwrap());
        let patch = format!("SWAP {anchor}:\n+replaced line");

        // Compact dry-run: diff rows only — must not contain untouched lines.
        let preview = call_tool(
            "patch",
            &json!({"file": file, "patch": patch, "dry_run": true}),
        )
        .unwrap();
        let text = preview["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("+replaced line"), "{text}");
        assert!(
            !text.contains("line 0\n"),
            "dry-run dumped the file: {text}"
        );
        assert!(
            text.len() < 500,
            "dry-run output too large: {} bytes",
            text.len()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);

        // JSON dry-run: warnings array is always present.
        let preview = call_tool(
            "patch",
            &json!({"file": file, "patch": patch, "dry_run": true, "json": true}),
        )
        .unwrap();
        let payload: Value =
            serde_json::from_str(preview["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["dry_run"], json!(true), "{payload}");
        assert_eq!(payload["edits_applied"], json!(1), "{payload}");
        assert!(payload["warnings"].is_array(), "{payload}");
        assert!(payload["diff"].is_array(), "{payload}");
    }

    #[test]
    fn patch_json_updated_anchors_use_read_line_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let file = path.to_str().unwrap();
        let result = call_tool(
            "patch",
            &json!({
                "file": file,
                "patch": "INS.TAIL:\n+three",
                "return_updated_anchors": true,
                "json": true,
            }),
        )
        .unwrap();
        assert!(result.get("isError").is_none(), "{result}");
        let payload: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let anchors = payload["updated_anchors"].as_array().unwrap();
        assert_eq!(anchors.len(), 3, "{payload}");
        // Same {n, hash, content} shape as `read --json` — not {line, text}.
        assert_eq!(anchors[0]["n"], json!(1), "{anchors:?}");
        assert_eq!(anchors[0]["content"], json!("one"), "{anchors:?}");
        assert!(anchors[0]["hash"].is_string(), "{anchors:?}");
        assert!(anchors[0].get("line").is_none(), "{anchors:?}");
        assert!(anchors[0].get("text").is_none(), "{anchors:?}");
    }

    #[test]
    fn patch_rejects_file_ops_instead_of_silent_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "content\n").unwrap();
        let file = path.to_str().unwrap();
        // `REM`/`MV` file ops were parsed then silently discarded — the
        // client saw OK while nothing happened.
        for patch in ["REM", "MV other.txt"] {
            let result = call_tool("patch", &json!({"file": file, "patch": patch})).unwrap();
            assert_eq!(result["isError"], json!(true), "{patch}: {result}");
            assert_eq!(
                result["structuredContent"]["kind"],
                json!("PATCH_REJECTED"),
                "{patch}: {result}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "content\n");
        }
    }

    // ---- remove_file/rename_file CLI guard parity (bd-mcp-serve-parity) --

    #[test]
    fn remove_file_rejects_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("adir");
        std::fs::create_dir(&target).unwrap();
        let out = handle_remove_file(target.to_str().unwrap(), true);
        assert!(out.text.starts_with("Error:"), "{}", out.text);
        assert!(target.is_dir(), "directory must survive");
    }

    #[test]
    fn rename_file_applies_cli_guards() {
        let dir = tempfile::tempdir().unwrap();
        // Directory source: fs::rename would move the whole tree on Unix.
        let src_dir = dir.path().join("srcdir");
        std::fs::create_dir(&src_dir).unwrap();
        let out = handle_rename_file(
            src_dir.to_str().unwrap(),
            dir.path().join("dst").to_str().unwrap(),
            true,
        );
        assert!(out.text.starts_with("Error:"), "{}", out.text);
        assert!(src_dir.is_dir());

        // Existing destination: refused (no --force on the MCP tool).
        let src = dir.path().join("a.txt");
        let dst = dir.path().join("b.txt");
        std::fs::write(&src, "a").unwrap();
        std::fs::write(&dst, "b").unwrap();
        let out = handle_rename_file(src.to_str().unwrap(), dst.to_str().unwrap(), true);
        assert!(out.text.starts_with("Error:"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "b");

        // src == dst alias: refused before anything destructive.
        let out = handle_rename_file(
            src.to_str().unwrap(),
            dir.path().join(".").join("a.txt").to_str().unwrap(),
            true,
        );
        assert!(out.text.starts_with("Error:"), "{}", out.text);
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "a");

        // Happy path still works, including parent creation.
        let dst2 = dir.path().join("sub").join("dir").join("c.txt");
        let out = handle_rename_file(src.to_str().unwrap(), dst2.to_str().unwrap(), false);
        assert!(out.text.starts_with("OK"), "{}", out.text);
        assert!(!src.exists());
        assert_eq!(std::fs::read_to_string(&dst2).unwrap(), "a");
    }

    // ---- MCP cancellation, progress, prompts (issue #133) -----------

    fn cancelled_notification(request_id: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "notifications/cancelled".into(),
            params: Some(json!({ "requestId": request_id })),
            id: None,
        }
    }

    fn ping_request(id: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "ping".into(),
            params: None,
            id: Some(id),
        }
    }

    fn big_temp_file(dir: &tempfile::TempDir, lines: usize) -> String {
        let path = dir.path().join("big.txt");
        let mut content = String::new();
        for n in 1..=lines {
            content.push_str(&format!("line {n}\n"));
        }
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn cancelled_notification_is_recorded_and_consumed() {
        let id = json!("mcp-cancel-recorded");
        assert!(handle_notification(&cancelled_notification(id.clone())));
        assert!(crate::cancel::is_request_cancelled(&id));
        // A request with that id answers -32800 without executing...
        let resp = handle_request(&ping_request(id.clone()), &mut Session::new());
        assert!(resp.result.is_none(), "{resp:?}");
        assert_eq!(resp.error.as_ref().unwrap().code, -32800);
        // ...and the entry is consumed, so the id is free again.
        let resp = handle_request(&ping_request(id), &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        assert_eq!(resp.result.unwrap(), json!({}));
    }

    #[test]
    fn cancelled_notification_without_request_id_is_ignored() {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "notifications/cancelled".into(),
            params: Some(json!({})),
            id: None,
        };
        assert!(handle_notification(&req));
        // Unknown notifications are ignored, not errors.
        let other = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "notifications/initialized".into(),
            params: None,
            id: None,
        };
        assert!(!handle_notification(&other));
        // The session still answers afterwards.
        let resp = handle_request(
            &ping_request(json!("mcp-cancel-ignored")),
            &mut Session::new(),
        );
        assert!(resp.error.is_none(), "{resp:?}");
    }

    #[test]
    fn cancelled_as_a_request_is_recorded_and_answered() {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "notifications/cancelled".into(),
            params: Some(json!({ "requestId": "mcp-cancel-as-request" })),
            id: Some(json!(99)),
        };
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(crate::cancel::is_request_cancelled(&json!(
            "mcp-cancel-as-request"
        )));
        crate::cancel::clear_request(&json!("mcp-cancel-as-request"));
    }

    #[test]
    fn progress_token_extracted_from_meta() {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({"_meta": {"progressToken": "tok-9"}})),
            id: Some(json!(1)),
        };
        assert_eq!(progress_token_of(&req), Some(json!("tok-9")));
        let no_meta = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({})),
            id: Some(json!(1)),
        };
        assert_eq!(progress_token_of(&no_meta), None);
        // A non-string/number token is not honoured.
        let bad = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({"_meta": {"progressToken": true}})),
            id: Some(json!(1)),
        };
        assert_eq!(progress_token_of(&bad), None);
    }

    #[test]
    fn progress_token_emitted_during_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = big_temp_file(&dir, 9000);
        let (tx, rx) = mpsc::channel::<String>();
        let id = json!("mcp-progress-read");
        crate::cancel::begin_request(Some(&id), Some(json!("tok-progress-1")), Some(tx));
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({
                "name": "read",
                "arguments": {"file": file},
                "_meta": {"progressToken": "tok-progress-1"},
            })),
            id: Some(id),
        };
        let resp = handle_request(&req, &mut Session::new());
        crate::cancel::end_request();
        assert!(resp.error.is_none(), "{resp:?}");
        let mut notes: Vec<Value> = Vec::new();
        while let Ok(line) = rx.try_recv() {
            notes.push(serde_json::from_str(&line).unwrap());
        }
        // Checkpoints at 4096 and 8192, plus the final tick at 9000.
        assert!(
            notes.len() >= 3,
            "{}",
            serde_json::to_string(&notes).unwrap()
        );
        for note in &notes {
            assert_eq!(note["method"], "notifications/progress");
            assert_eq!(note["params"]["progressToken"], "tok-progress-1");
        }
        assert_eq!(notes.last().unwrap()["params"]["progress"], 9000);
        assert_eq!(notes.last().unwrap()["params"]["total"], 9000);
    }

    #[test]
    fn no_progress_without_token() {
        let dir = tempfile::tempdir().unwrap();
        let file = big_temp_file(&dir, 9000);
        let (tx, rx) = mpsc::channel::<String>();
        let id = json!("mcp-progress-none");
        crate::cancel::begin_request(Some(&id), None, Some(tx));
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "tools/call".into(),
            params: Some(json!({
                "name": "read",
                "arguments": {"file": file},
            })),
            id: Some(id),
        };
        let resp = handle_request(&req, &mut Session::new());
        crate::cancel::end_request();
        assert!(resp.error.is_none(), "{resp:?}");
        assert!(
            rx.try_recv().is_err(),
            "no token must mean no progress notification"
        );
    }

    #[test]
    fn cancelled_read_answers_32800_through_call_tool() {
        let dir = tempfile::tempdir().unwrap();
        let file = big_temp_file(&dir, 9000);
        let id = json!("mcp-cancel-read");
        crate::cancel::begin_request(Some(&id), None, None);
        crate::cancel::cancel_request(&id);
        let err = call_tool("read", &json!({"file": file})).unwrap_err();
        assert_eq!(err.code, -32800, "{err:?}");
        crate::cancel::end_request();
        // The entry was consumed and the file is untouched.
        assert!(!crate::cancel::is_request_cancelled(&id));
    }

    #[test]
    fn prompts_list_advertises_three_prompts() {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "prompts/list".into(),
            params: None,
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        let prompts = resp.result.unwrap()["prompts"].as_array().unwrap().clone();
        let names: Vec<&str> = prompts
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["edit-with-anchors", "multi-file-edit", "find-and-patch"]
        );
    }

    #[test]
    fn prompts_get_substitutes_arguments() {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "prompts/get".into(),
            params: Some(json!({
                "name": "edit-with-anchors",
                "arguments": {"file": "src/auth.rs", "goal": "rename foo to bar"},
            })),
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut Session::new());
        assert!(resp.error.is_none(), "{resp:?}");
        let text = resp.result.unwrap()["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.contains("src/auth.rs"), "{text}");
        assert!(text.contains("rename foo to bar"), "{text}");
        assert!(text.contains("read"), "{text}");
        assert!(text.contains("N:hhhh"), "{text}");
        // Optional arguments fall back to their default.
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "prompts/get".into(),
            params: Some(json!({
                "name": "edit-with-anchors",
                "arguments": {"file": "src/auth.rs"},
            })),
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut Session::new());
        let text = resp.result.unwrap()["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.contains("make the requested change"), "{text}");
    }

    #[test]
    fn prompts_get_rejects_unknown_name_and_missing_argument() {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "prompts/get".into(),
            params: Some(json!({
                "name": "no-such-prompt",
                "arguments": {},
            })),
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut Session::new());
        assert_eq!(resp.error.as_ref().unwrap().code, -32602);
        // Missing required argument `file`.
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            method: "prompts/get".into(),
            params: Some(json!({
                "name": "edit-with-anchors",
                "arguments": {},
            })),
            id: Some(json!(1)),
        };
        let resp = handle_request(&req, &mut Session::new());
        assert_eq!(resp.error.as_ref().unwrap().code, -32602);
    }
}
