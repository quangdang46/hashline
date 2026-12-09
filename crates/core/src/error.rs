#![allow(dead_code)]

use thiserror::Error;

/// Where users report unexpected hashline failures. One canonical URL so the
/// CLI, the JSON payload, and any wrapper all point at the same place.
pub const ISSUES_URL: &str = "https://github.com/quangdang46/hashline/issues";

#[derive(Debug, Error)]
pub enum HashlineError {
    #[error("{command} is not implemented yet")]
    NotImplemented { command: &'static str },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("file '{path}' is not valid UTF-8")]
    InvalidUtf8 { path: String },

    #[error("file '{path}' appears to be binary and cannot be edited safely")]
    BinaryFile { path: String },

    #[error("file '{path}' uses mixed newline styles")]
    MixedNewlines { path: String },

    #[error("invalid anchor '{anchor}'")]
    InvalidAnchor { anchor: String },

    #[error("invalid range anchor '{range}'")]
    InvalidRange { range: String },

    #[error("hash '{hash}' not found in {path}")]
    HashNotFound { hash: String, path: String },

    #[error("hash '{hash}' matches {count} lines in {path} (lines {lines})")]
    AmbiguousHash {
        hash: String,
        count: usize,
        lines: String,
        path: String,
    },

    #[error(
        "line {line} content changed since last read in {path} (expected hash {expected}, got {actual}){relocated_suffix}"
    )]
    StaleAnchor {
        anchor: Box<str>,
        line: usize,
        expected: Box<str>,
        actual: Box<str>,
        path: Box<str>,
        relocated_suffix: Box<str>,
    },

    #[error("file '{path}' changed since the last read")]
    StaleFile { path: String },

    #[error("file '{path}' was modified by another process while hashline was writing it")]
    ConcurrentModification { path: String },

    #[error(
        "file '{path}' is locked by another patch (timed out after {timeout:?} waiting for the lock)"
    )]
    FileLocked {
        path: String,
        timeout: std::time::Duration,
    },

    #[error("invalid indent amount '{amount}' (expected +N or -N)")]
    InvalidIndentAmount { amount: String },

    #[error("range start (line {start}) is after range end (line {end})")]
    InvalidIndentRange { start: usize, end: usize },

    #[error(
        "dedent by {amount} would underflow line {line_no} (only {available} leading {kind} available)"
    )]
    IndentUnderflow {
        line_no: usize,
        amount: usize,
        available: usize,
        kind: &'static str,
    },

    #[error("range uses mixed indentation styles (spaces and tabs) at line {line_no}")]
    MixedIndentation { line_no: usize },

    #[error(
        "could not find balanced block boundary from line {line_no} — check for unmatched braces or inconsistent indentation"
    )]
    UnbalancedBlock { line_no: usize },

    #[error("block language is ambiguous at line {line_no} — use an explicit range anchor instead")]
    AmbiguousBlockLanguage { line_no: usize },

    #[error("invalid pattern '{pattern}': {message}")]
    InvalidPattern { pattern: String, message: String },

    #[error("diff hunk at line {hunk_line} could not be matched to current file content")]
    DiffHunkMismatch { hunk_line: usize },

    #[error("diff targets '{diff_file}' but file argument is '{given_file}'")]
    DiffFileMismatch {
        diff_file: String,
        given_file: String,
    },

    #[error("target '{path}' already exists — use --force to overwrite it")]
    TargetExists { path: String },

    #[error("'{path}' and the rename destination resolve to the same file")]
    SameFile { path: String },

    #[error("'{path}' is a directory — this command only supports regular files")]
    IsDirectory { path: String },

    #[error("invalid path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("implode directory '{path}' is missing .meta.json")]
    ImplodeMissingMeta { path: String },

    #[error("implode metadata in '{path}' is invalid: {reason}")]
    ImplodeInvalidMeta { path: String, reason: String },

    #[error("implode directory '{path}' contains unexpected entry '{entry}'")]
    ImplodeDirtyDirectory { path: String, entry: String },

    #[error("implode directory '{path}' is missing line file for line {line_no}")]
    ImplodeMissingLineFile { path: String, line_no: usize },

    #[error("workflow pack '{path}' is invalid: {reason}")]
    InvalidWorkflowPack { path: String, reason: String },

    #[error("patch failed at operation {op_index}: {reason}")]
    PatchFailed { op_index: usize, reason: String },

    #[error("patch produced no edits — input was empty or all operations were rejected")]
    EmptyPatch,

    #[error("patch produced no edits: {reason}")]
    EmptyPatchWithReason { reason: Box<str> },

    #[error("patch rejected: {reason}")]
    PatchRejected { reason: Box<str> },

    #[error(
        "no-op loop detected: {attempts} consecutive identical no-op patches on '{path}' — re-read the file and re-anchor, or change the patch"
    )]
    NoopLoop { path: Box<str>, attempts: usize },

    #[error("multi-line content is only supported for range edits")]
    MultiLineContentUnsupported,

    #[error("mutation index {index} is out of bounds for document with {len} lines")]
    MutationIndexOutOfBounds { index: usize, len: usize },

    #[error("mutation range {start}..={end} is invalid for document with {len} lines")]
    InvalidMutationRange {
        start: usize,
        end: usize,
        len: usize,
    },

    #[error("server error: {message}")]
    ServerError { message: String, kind: String },

    #[error("update failed: {message}")]
    UpdateFailed { message: String },

    #[error(
        "outline input '{path}' is too large to parse safely: {actual} {unit} (limit: {limit} {unit})"
    )]
    OutlineInputTooLarge {
        path: String,
        actual: usize,
        limit: usize,
        unit: &'static str,
    },

    #[error("outline does not support '{language}' files (only Rust and Python): {path}")]
    UnsupportedLanguage { path: String, language: String },

    #[error("query '{query}' not found in {path}")]
    QueryNotFound { query: String, path: String },

    #[error("query '{query}' matches {count} lines in {path} (lines {lines})")]
    AmbiguousQuery {
        query: String,
        count: usize,
        lines: String,
        path: String,
    },

    #[error("query range covers {count} lines, exceeds maximum of {max}")]
    QueryRangeTooLarge { count: usize, max: usize },

    /// Free-form error for the SHA-256 backward-compat module
    /// (`sha256_window`). Not used by the native xxh32 path.
    #[cfg(feature = "sha256-anchors")]
    #[error("{0}")]
    Sha256Anchor(String),

    #[error("parse error at line {line}: {message}")]
    ParseError { line: usize, message: String },

    #[error("file not found: '{path}'")]
    FileNotFound { path: String },

    #[error("file '{path}' hash mismatch: expected {expected}, got {actual}")]
    StaleHash {
        path: String,
        expected: String,
        actual: String,
    },

    #[error("cannot recover from inconsistency in '{path}'")]
    CannotRecover { path: String },

    #[error("block unresolved at line {line}: {message}")]
    BlockUnresolved { line: usize, message: String },

    #[error("missing snapshot tag in '{path}'")]
    MissingSnapshotTag { path: String },

    #[error("no block resolver configured")]
    NoBlockResolver,

    #[error(
        "register '{register}' was never captured — a `PUT @{register}` needs a `CUT ... @{register}` earlier in the same patch"
    )]
    ClipboardMissingRegister { register: String },

    #[error(
        "anonymous register is empty — a `PUT` without `@name` needs a `CUT` earlier in the same patch"
    )]
    ClipboardEmptyAnon,

    #[error("operation cancelled by client request")]
    Cancelled,
}

/// `true` when `err` is a routine environmental I/O failure — another
/// process holds the file open, a sharing/lock violation, a file with a
/// user-mapped section — rather than a hashline defect. These surface as
/// `io::ErrorKind::Uncategorized` on Windows, so they are recognized by
/// raw OS error code.
fn is_environmental_io_error(err: &std::io::Error) -> bool {
    match err.raw_os_error() {
        // Windows: ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33),
        // ERROR_DELETE_PENDING (303), ERROR_USER_MAPPED_FILE (1224).
        // These codes cannot collide with Unix errnos on Windows, and the
        // cfg keeps them from being misread as EPIPE/EDOM on Unix.
        #[cfg(windows)]
        Some(32 | 33 | 303 | 1224) => true,
        // Unix: EBUSY (device/file in use), ETXTBSY (executable being
        // written). Values come from libc so per-OS differences
        // (e.g. macOS ETXTBSY=86) are handled correctly.
        #[cfg(unix)]
        Some(code) => code == libc::EBUSY || code == libc::ETXTBSY,
        _ => false,
    }
}

/// Actionable hint for [`HashlineError::Io`], specialized for the
/// environmental errors above; generic path/permission advice otherwise.
fn io_hint(err: &std::io::Error) -> Option<&'static str> {
    match err.raw_os_error() {
        #[cfg(windows)]
        Some(32 | 33 | 303) => Some(
            "another process has the file open; close it (or the program holding it) and retry",
        ),
        #[cfg(windows)]
        Some(1224) => Some(
            "the file has a memory-mapped section or open handle; close the owning process and retry",
        ),
        #[cfg(unix)]
        Some(code) if code == libc::EBUSY || code == libc::ETXTBSY => {
            Some("the file is in use by another process; close it and retry")
        }
        _ => Some("check the file path and permissions, then retry the command"),
    }
}

impl HashlineError {
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            HashlineError::NoopLoop { .. } => Some(
                "re-read the file with `hashline read <file>` and re-anchor, or change the patch",
            ),
            HashlineError::NotImplemented { .. } => {
                Some("continue with the next planned implementation bead")
            }
            HashlineError::InvalidUtf8 { .. } => {
                Some("convert the file to UTF-8 before using hashline")
            }
            HashlineError::BinaryFile { .. } => Some("hashline only supports UTF-8 text files"),
            HashlineError::MixedNewlines { .. } => {
                Some("run `dos2unix <file>` or `unix2dos <file>` to normalize first")
            }
            HashlineError::InvalidAnchor { .. } => {
                Some("use a 2-char hash like 'f1' or a qualified anchor like '2:f1'")
            }
            HashlineError::InvalidRange { .. } => Some("use a range like '2:f1..4:9c'"),
            HashlineError::HashNotFound { .. } => {
                Some("run `hashline read <file>` to get current hashes")
            }
            HashlineError::AmbiguousHash { .. } => {
                Some("use a line-qualified hash like '2:f1' to disambiguate")
            }
            HashlineError::StaleAnchor { .. } => Some(
                "re-read the file with `hashline read <file>`; if the hash moved, use the reported line(s) and retry with a fresh qualified anchor",
            ),
            HashlineError::StaleFile { .. } => Some(
                "re-read the file metadata and retry with fresh --expect-mtime/--expect-inode values",
            ),
            HashlineError::ConcurrentModification { .. } => Some(
                "another process wrote to the file during the operation; re-read it and retry — do not assume your change landed",
            ),
            HashlineError::FileLocked { .. } => Some(
                "another patch is holding the lock on this file; wait for it to finish and retry, or drop --lock to run without the lock",
            ),
            HashlineError::Cancelled => {
                Some("the client cancelled the request; retry it if the edit is still needed")
            }
            HashlineError::Io(err) => io_hint(err),
            HashlineError::InvalidIndentAmount { .. } => {
                Some("use an amount like '+4' to indent or '-2' to dedent")
            }
            HashlineError::InvalidIndentRange { .. } => {
                Some("use a range where the start anchor resolves before the end anchor")
            }
            HashlineError::IndentUnderflow { .. } => {
                Some("reduce the dedent amount or narrow the target range")
            }
            HashlineError::MixedIndentation { .. } => {
                Some("normalize indentation in the target range before retrying the command")
            }
            HashlineError::UnbalancedBlock { .. } => {
                Some("check the surrounding braces or indentation and retry on a well-formed file")
            }
            HashlineError::AmbiguousBlockLanguage { .. } => {
                Some("rename the file to a supported extension or pass an explicit range instead")
            }
            HashlineError::InvalidPattern { .. } => Some("fix the pattern syntax and try again"),
            HashlineError::OutlineInputTooLarge { .. } => Some(
                "use `hashline read --anchor` for a focused view, or run on a smaller file region",
            ),
            HashlineError::UnsupportedLanguage { .. } => Some(
                "rename the file to a supported extension (.rs or .py), or use `hashline read` / `hashline find-block` for other languages",
            ),
            HashlineError::DiffHunkMismatch { .. } => {
                Some("re-generate the diff from the current file and retry the command")
            }
            HashlineError::DiffFileMismatch { .. } => {
                Some("check that the diff target matches the file argument and retry")
            }
            HashlineError::TargetExists { .. } => {
                Some("use --force to overwrite the existing file")
            }
            HashlineError::SameFile { .. } => Some(
                "choose a different destination — the source and destination resolve to the same file",
            ),
            HashlineError::IsDirectory { .. } => {
                Some("this command only operates on regular files, not directories")
            }
            HashlineError::InvalidPath { .. } => Some(
                "use a path to a regular file; device names and other special paths are not supported",
            ),
            HashlineError::UpdateFailed { .. } => Some(
                "check network connectivity, then retry; if it keeps failing, reinstall manually with the install.sh script from the repository",
            ),
            HashlineError::ImplodeMissingMeta { .. } => Some(
                "run `hashline explode <file> --out <dir>` first or restore the missing .meta.json",
            ),
            HashlineError::ImplodeInvalidMeta { .. } => {
                Some("recreate the exploded directory from a fresh `hashline explode` and retry")
            }
            HashlineError::ImplodeDirtyDirectory { .. } => {
                Some("remove unexpected files from the explode directory and retry the implode")
            }
            HashlineError::ImplodeMissingLineFile { .. } => Some(
                "restore the missing line file or regenerate the explode directory before retrying",
            ),
            HashlineError::InvalidWorkflowPack { .. } => {
                Some("fix the markdown frontmatter fields in the workflow pack and retry")
            }
            HashlineError::PatchFailed { .. } => {
                Some("fix the failing patch operation and retry the transaction")
            }
            HashlineError::EmptyPatch => {
                Some("verify the patch contains a valid operation (SWAP/DEL/INS.*) and re-run")
            }
            HashlineError::EmptyPatchWithReason { .. } => Some(
                "verify the patch syntax and re-run. The warning above may explain what was rejected.",
            ),
            HashlineError::PatchRejected { .. } => Some(
                "fix the rejected operation and re-run — the patch was rejected atomically, so no lines were changed",
            ),
            HashlineError::MultiLineContentUnsupported => Some(
                "use a range anchor like '2:f1..4:9c' for multi-line replacement, or use `hashline patch` for mixed edits",
            ),
            HashlineError::MutationIndexOutOfBounds { .. } => {
                Some("re-check the resolved line number against the current document and retry")
            }
            HashlineError::InvalidMutationRange { .. } => {
                Some("use a valid in-bounds range where the start line is not after the end line")
            }
            HashlineError::ServerError { .. } => {
                Some("ensure the daemon is running with `hashline daemon`")
            }
            HashlineError::QueryNotFound { .. } => {
                Some("check the query text against the file content and retry")
            }
            HashlineError::AmbiguousQuery { .. } => Some(
                "use a more specific query that matches exactly one line, or use an explicit anchor instead",
            ),
            HashlineError::QueryRangeTooLarge { .. } => {
                Some("narrow the query range by using a more specific start-query or end-query")
            }
            HashlineError::Json(_) => {
                Some("fix the JSON input or output handling and retry the command")
            }
            HashlineError::ParseError { .. } => {
                Some("check the input syntax around the reported line and retry")
            }
            HashlineError::FileNotFound { .. } => {
                Some("verify the file path exists and is accessible")
            }
            HashlineError::StaleHash { .. } => {
                Some("re-read the file with `hashline read <file>` to get current hashes")
            }
            HashlineError::CannotRecover { .. } => {
                Some("examine the file for structural issues and consider manual repair")
            }
            HashlineError::BlockUnresolved { .. } => {
                Some("check the block boundaries around the reported line and retry")
            }
            HashlineError::MissingSnapshotTag { .. } => {
                Some("ensure the file contains a snapshot tag marker")
            }
            HashlineError::NoBlockResolver => {
                Some("configure a block resolver before using block-based operations")
            }
            HashlineError::ClipboardMissingRegister { .. } => {
                Some("add a `CUT ... @name` earlier in the same patch before pasting `@name`")
            }
            HashlineError::ClipboardEmptyAnon => {
                Some("add a `CUT` earlier in the same patch before an unlabeled `PUT`")
            }
            #[cfg(feature = "sha256-anchors")]
            HashlineError::Sha256Anchor(_) => Some(
                "use the `sha256_window` module to recompute the expected hash from current content",
            ),
        }
    }

    /// Bug-report URL for errors that suggest hashline itself misbehaved,
    /// rather than the caller passing bad input.
    ///
    /// Routine, user-actionable failures — stale anchors, missing files, bad
    /// anchors, rejected patches — deliberately return `None`. A stale anchor
    /// is normal control flow, not a defect, and sending someone to the issue
    /// tracker for one is noise that buries the reports that matter.
    pub fn report_url(&self) -> Option<&'static str> {
        let unexpected = match self {
            // Most I/O failures are the caller's path or permissions, not a
            // defect — "file not found" and "access denied" are routine, and
            // a missing file surfaces as `Io`, not `FileNotFound`. Only the
            // kinds we cannot explain that way are worth a bug report.
            HashlineError::Io(err) => {
                !matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::AlreadyExists
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::IsADirectory
                        | std::io::ErrorKind::NotADirectory
                ) && !is_environmental_io_error(err)
            }
            HashlineError::Json(_)
            | HashlineError::ParseError { .. }
            | HashlineError::ServerError { .. }
            | HashlineError::CannotRecover { .. }
            | HashlineError::MutationIndexOutOfBounds { .. }
            | HashlineError::InvalidMutationRange { .. } => true,
            #[cfg(feature = "sha256-anchors")]
            HashlineError::Sha256Anchor(_) => true,
            _ => false,
        };
        unexpected.then_some(ISSUES_URL)
    }

    /// Machine-readable error kind for structured (JSON) error output. This is
    /// the stable contract agents key on — it does NOT change with message
    /// wording. Backward-compatible: the text/hint fields stay, `kind` is new.
    pub fn kind(&self) -> &'static str {
        match self {
            HashlineError::StaleAnchor { .. } | HashlineError::StaleHash { .. } => "STALE_ANCHOR",
            HashlineError::StaleFile { .. } => "STALE_FILE",
            HashlineError::ConcurrentModification { .. } => "CONCURRENT_MODIFICATION",
            HashlineError::FileLocked { .. } => "FILE_LOCKED",
            HashlineError::NoopLoop { .. } => "NOOP_LOOP",
            HashlineError::ClipboardMissingRegister { .. } | HashlineError::ClipboardEmptyAnon => {
                "CLIPBOARD"
            }
            HashlineError::EmptyPatch | HashlineError::EmptyPatchWithReason { .. } => "EMPTY_PATCH",
            HashlineError::PatchRejected { .. } => "PATCH_REJECTED",
            HashlineError::TargetExists { .. } => "TARGET_EXISTS",
            HashlineError::SameFile { .. } => "SAME_FILE",
            HashlineError::IsDirectory { .. } => "IS_DIRECTORY",
            HashlineError::InvalidPath { .. } => "INVALID_PATH",
            HashlineError::AmbiguousHash { .. } => "AMBIGUOUS_HASH",
            HashlineError::HashNotFound { .. } => "HASH_NOT_FOUND",
            HashlineError::InvalidAnchor { .. }
            | HashlineError::InvalidRange { .. }
            | HashlineError::InvalidIndentAmount { .. }
            | HashlineError::InvalidIndentRange { .. }
            | HashlineError::IndentUnderflow { .. }
            | HashlineError::MixedIndentation { .. } => "INVALID_ANCHOR",
            HashlineError::UnbalancedBlock { .. }
            | HashlineError::AmbiguousBlockLanguage { .. }
            | HashlineError::BlockUnresolved { .. } => "BLOCK_UNRESOLVED",
            HashlineError::BinaryFile { .. } => "BINARY_FILE",
            HashlineError::UnsupportedLanguage { .. } => "UNSUPPORTED_LANGUAGE",
            HashlineError::InvalidUtf8 { .. } => "INVALID_UTF8",
            HashlineError::FileNotFound { .. } => "FILE_NOT_FOUND",
            HashlineError::MissingSnapshotTag { .. } => "MISSING_SNAPSHOT_TAG",
            HashlineError::CannotRecover { .. } => "CANNOT_RECOVER",
            HashlineError::Io(_) => "IO",
            HashlineError::Json(_) => "JSON",
            HashlineError::PatchFailed { .. } => "PATCH_FAILED",
            HashlineError::UpdateFailed { .. } => "UPDATE",
            HashlineError::Cancelled => "CANCELLED",
            _ => "ERROR",
        }
    }

    pub fn command(&self) -> Option<&'static str> {
        match self {
            HashlineError::NotImplemented { command } => Some(command),
            HashlineError::Io(_)
            | HashlineError::Json(_)
            | HashlineError::InvalidUtf8 { .. }
            | HashlineError::BinaryFile { .. }
            | HashlineError::MixedNewlines { .. }
            | HashlineError::InvalidAnchor { .. }
            | HashlineError::InvalidRange { .. }
            | HashlineError::HashNotFound { .. }
            | HashlineError::AmbiguousHash { .. }
            | HashlineError::StaleAnchor { .. }
            | HashlineError::StaleFile { .. }
            | HashlineError::ConcurrentModification { .. }
            | HashlineError::FileLocked { .. }
            | HashlineError::InvalidIndentAmount { .. }
            | HashlineError::InvalidIndentRange { .. }
            | HashlineError::IndentUnderflow { .. }
            | HashlineError::MixedIndentation { .. }
            | HashlineError::UnbalancedBlock { .. }
            | HashlineError::AmbiguousBlockLanguage { .. }
            | HashlineError::InvalidPattern { .. }
            | HashlineError::OutlineInputTooLarge { .. }
            | HashlineError::UnsupportedLanguage { .. }
            | HashlineError::DiffHunkMismatch { .. }
            | HashlineError::DiffFileMismatch { .. }
            | HashlineError::TargetExists { .. }
            | HashlineError::SameFile { .. }
            | HashlineError::IsDirectory { .. }
            | HashlineError::InvalidPath { .. }
            | HashlineError::ImplodeMissingMeta { .. }
            | HashlineError::ImplodeInvalidMeta { .. }
            | HashlineError::ImplodeDirtyDirectory { .. }
            | HashlineError::ImplodeMissingLineFile { .. }
            | HashlineError::InvalidWorkflowPack { .. }
            | HashlineError::PatchFailed { .. }
            | HashlineError::EmptyPatch
            | HashlineError::EmptyPatchWithReason { .. }
            | HashlineError::PatchRejected { .. }
            | HashlineError::NoopLoop { .. }
            | HashlineError::MultiLineContentUnsupported
            | HashlineError::MutationIndexOutOfBounds { .. }
            | HashlineError::InvalidMutationRange { .. }
            | HashlineError::ServerError { .. }
            | HashlineError::QueryNotFound { .. }
            | HashlineError::AmbiguousQuery { .. }
            | HashlineError::QueryRangeTooLarge { .. }
            | HashlineError::ParseError { .. }
            | HashlineError::FileNotFound { .. }
            | HashlineError::StaleHash { .. }
            | HashlineError::CannotRecover { .. }
            | HashlineError::BlockUnresolved { .. }
            | HashlineError::MissingSnapshotTag { .. }
            | HashlineError::NoBlockResolver
            | HashlineError::ClipboardMissingRegister { .. }
            | HashlineError::ClipboardEmptyAnon
            | HashlineError::UpdateFailed { .. }
            | HashlineError::Cancelled => None,
            #[cfg(feature = "sha256-anchors")]
            HashlineError::Sha256Anchor(_) => None,
        }
    }

    pub fn log_as_error(&self) -> bool {
        matches!(
            self,
            HashlineError::NotImplemented { .. }
                | HashlineError::MutationIndexOutOfBounds { .. }
                | HashlineError::InvalidMutationRange { .. }
        )
    }

    /// Returns `true` if this is a [`StaleAnchor`] error, meaning the
    /// file content changed since the anchor was fetched. Retrying after
    /// a forced re-read may resolve it.
    pub fn is_stale_anchor(&self) -> bool {
        matches!(self, HashlineError::StaleAnchor { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::{HashlineError, ISSUES_URL};

    #[test]
    fn error_kind_is_machine_readable() {
        let stale = HashlineError::StaleAnchor {
            anchor: "2:aa".into(),
            line: 2,
            expected: "aa".into(),
            actual: "bb".into(),
            path: "demo.txt".into(),
            relocated_suffix: String::new().into(),
        };
        assert_eq!(stale.kind(), "STALE_ANCHOR");

        let noop = HashlineError::NoopLoop {
            path: "demo.txt".into(),
            attempts: 3,
        };
        assert_eq!(noop.kind(), "NOOP_LOOP");

        assert_eq!(HashlineError::EmptyPatch.kind(), "EMPTY_PATCH");
        assert_eq!(
            HashlineError::BinaryFile {
                path: "bin.dat".into()
            }
            .kind(),
            "BINARY_FILE"
        );
        assert_eq!(
            HashlineError::UnsupportedLanguage {
                path: "demo.js".into(),
                language: "js".into()
            }
            .kind(),
            "UNSUPPORTED_LANGUAGE"
        );
    }

    #[test]
    fn only_unexpected_errors_offer_a_bug_report_url() {
        let reportable = [
            HashlineError::Io(std::io::Error::other("boom")),
            HashlineError::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
            HashlineError::ParseError {
                line: 1,
                message: "bad".into(),
            },
            HashlineError::ServerError {
                message: "connection refused".into(),
                kind: "not_running".into(),
            },
            HashlineError::CannotRecover {
                path: "broken.txt".into(),
            },
            HashlineError::MutationIndexOutOfBounds { index: 5, len: 2 },
            HashlineError::InvalidMutationRange {
                start: 3,
                end: 1,
                len: 2,
            },
        ];
        for error in reportable {
            assert_eq!(
                error.report_url(),
                Some(ISSUES_URL),
                "expected a report URL for: {error:?}"
            );
        }

        // Routine, user-actionable errors must not point at the tracker.
        let routine = [
            HashlineError::StaleAnchor {
                anchor: "2:aa".into(),
                line: 2,
                expected: "aa".into(),
                actual: "bb".into(),
                path: "demo.txt".into(),
                relocated_suffix: "".into(),
            },
            HashlineError::InvalidAnchor {
                anchor: "bogus".into(),
            },
            HashlineError::HashNotFound {
                hash: "ff".into(),
                path: "demo.txt".into(),
            },
            HashlineError::FileNotFound {
                path: "missing.txt".into(),
            },
            // A missing or unreadable path arrives as `Io`, not
            // `FileNotFound`, and must not be treated as a hashline defect.
            HashlineError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such file",
            )),
            HashlineError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "access denied",
            )),
            HashlineError::EmptyPatch,
            HashlineError::ConcurrentModification {
                path: "demo.txt".into(),
            },
        ];
        for error in routine {
            assert_eq!(
                error.report_url(),
                None,
                "routine errors must not offer a report URL: {error:?}"
            );
        }
    }

    #[test]
    fn every_error_variant_has_a_recovery_hint() {
        let errors = vec![
            HashlineError::NotImplemented { command: "patch" },
            HashlineError::Io(std::io::Error::other("boom")),
            HashlineError::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
            HashlineError::InvalidUtf8 {
                path: "demo.txt".into(),
            },
            HashlineError::BinaryFile {
                path: "demo.bin".into(),
            },
            HashlineError::MixedNewlines {
                path: "demo.txt".into(),
            },
            HashlineError::InvalidAnchor {
                anchor: "bogus".into(),
            },
            HashlineError::InvalidRange {
                range: "1:aa..0:bb".into(),
            },
            HashlineError::HashNotFound {
                hash: "ff".into(),
                path: "demo.txt".into(),
            },
            HashlineError::AmbiguousHash {
                hash: "aa".into(),
                count: 2,
                lines: "1, 3".into(),
                path: "demo.txt".into(),
            },
            HashlineError::StaleAnchor {
                anchor: "2:aa".into(),
                line: 2,
                expected: "aa".into(),
                actual: "bb".into(),
                path: "demo.txt".into(),
                relocated_suffix: "".into(),
            },
            HashlineError::StaleFile {
                path: "demo.txt".into(),
            },
            HashlineError::InvalidIndentAmount {
                amount: "sideways".into(),
            },
            HashlineError::InvalidIndentRange { start: 4, end: 2 },
            HashlineError::IndentUnderflow {
                line_no: 2,
                amount: 2,
                available: 1,
                kind: "spaces",
            },
            HashlineError::MixedIndentation { line_no: 3 },
            HashlineError::UnbalancedBlock { line_no: 8 },
            HashlineError::AmbiguousBlockLanguage { line_no: 5 },
            HashlineError::InvalidPattern {
                pattern: "(".into(),
                message: "unclosed group".into(),
            },
            HashlineError::DiffHunkMismatch { hunk_line: 12 },
            HashlineError::DiffFileMismatch {
                diff_file: "a/demo.txt".into(),
                given_file: "demo.txt".into(),
            },
            HashlineError::TargetExists {
                path: "out/dir".into(),
            },
            HashlineError::ImplodeMissingMeta {
                path: "out/dir".into(),
            },
            HashlineError::ImplodeInvalidMeta {
                path: "out/dir/.meta.json".into(),
                reason: "missing newline".into(),
            },
            HashlineError::ImplodeDirtyDirectory {
                path: "out/dir".into(),
                entry: "notes.txt".into(),
            },
            HashlineError::ImplodeMissingLineFile {
                path: "out/dir".into(),
                line_no: 2,
            },
            HashlineError::PatchFailed {
                op_index: 1,
                reason: "bad op".into(),
            },
            HashlineError::MultiLineContentUnsupported,
            HashlineError::MutationIndexOutOfBounds { index: 5, len: 2 },
            HashlineError::InvalidMutationRange {
                start: 3,
                end: 1,
                len: 2,
            },
            HashlineError::ServerError {
                message: "connection refused".into(),
                kind: "not_running".into(),
            },
            HashlineError::QueryNotFound {
                query: "fn main".into(),
                path: "demo.txt".into(),
            },
            HashlineError::AmbiguousQuery {
                query: "println".into(),
                count: 3,
                lines: "5, 10, 15".into(),
                path: "demo.txt".into(),
            },
            HashlineError::QueryRangeTooLarge {
                count: 15000,
                max: 10000,
            },
            HashlineError::ParseError {
                line: 42,
                message: "unexpected token".into(),
            },
            HashlineError::FileNotFound {
                path: "missing.txt".into(),
            },
            HashlineError::StaleHash {
                path: "demo.txt".into(),
                expected: "aa".into(),
                actual: "bb".into(),
            },
            HashlineError::CannotRecover {
                path: "broken.txt".into(),
            },
            HashlineError::BlockUnresolved {
                line: 15,
                message: "mismatched braces".into(),
            },
            HashlineError::MissingSnapshotTag {
                path: "snapshot.txt".into(),
            },
            HashlineError::NoBlockResolver,
            HashlineError::ClipboardMissingRegister {
                register: "fn".into(),
            },
            HashlineError::ClipboardEmptyAnon,
            HashlineError::ConcurrentModification {
                path: "demo.txt".into(),
            },
            HashlineError::FileLocked {
                path: "demo.txt".into(),
                timeout: std::time::Duration::from_secs(5),
            },
            HashlineError::UnsupportedLanguage {
                path: "demo.js".into(),
                language: "js".into(),
            },
        ];

        for error in errors {
            assert!(
                error.hint().is_some(),
                "expected a recovery hint for error variant: {error:?}"
            );
        }
    }

    #[test]
    fn concurrent_modification_kind_and_hint() {
        let error = HashlineError::ConcurrentModification {
            path: "demo.txt".into(),
        };
        assert_eq!(error.kind(), "CONCURRENT_MODIFICATION");
        assert_eq!(error.report_url(), None);
        assert!(error.hint().unwrap().contains("another process"));
    }

    #[test]
    fn file_locked_kind_and_hint() {
        let error = HashlineError::FileLocked {
            path: "demo.txt".into(),
            timeout: std::time::Duration::from_secs(5),
        };
        assert_eq!(error.kind(), "FILE_LOCKED");
        assert_eq!(error.report_url(), None);
        assert!(error.hint().unwrap().contains("another patch"));
    }

    /// Windows os error 1224 (ERROR_USER_MAPPED_FILE) and the sharing/lock
    /// violations (32/33/303) are environmental, not hashline bugs: they
    /// must not offer a bug-report URL and must carry an actionable hint.
    #[cfg(windows)]
    #[test]
    fn environmental_io_errors_are_not_reportable() {
        for code in [32, 33, 303, 1224] {
            let error = HashlineError::Io(std::io::Error::from_raw_os_error(code));
            assert_eq!(
                error.report_url(),
                None,
                "os error {code} must not offer a report URL"
            );
            let hint = error.hint().expect("environmental I/O errors need a hint");
            assert!(
                hint.contains("another process") || hint.contains("memory-mapped"),
                "os error {code}: unexpected hint {hint:?}"
            );
        }
        // A genuinely unexpected I/O error still reports.
        let other = HashlineError::Io(std::io::Error::from_raw_os_error(50));
        assert_eq!(other.report_url(), Some(ISSUES_URL));
    }

    #[test]
    fn not_implemented_reports_command_name() {
        let error = HashlineError::NotImplemented { command: "patch" };
        assert_eq!(error.command(), Some("patch"));
    }

    #[test]
    fn stale_anchor_hint_mentions_relocated_lines() {
        let error = HashlineError::StaleAnchor {
            anchor: "2:aa".into(),
            line: 2,
            expected: "aa".into(),
            actual: "bb".into(),
            path: "demo.txt".into(),
            relocated_suffix: "; hash still exists at line(s) 9".into(),
        };

        assert_eq!(
            error.hint(),
            Some(
                "re-read the file with `hashline read <file>`; if the hash moved, use the reported line(s) and retry with a fresh qualified anchor"
            )
        );
        assert!(error.to_string().contains("hash still exists at line(s) 9"));
    }

    #[test]
    fn recoverable_validation_errors_do_not_log_as_error() {
        let error = HashlineError::StaleAnchor {
            anchor: "2:aa".into(),
            line: 2,
            expected: "aa".into(),
            actual: "bb".into(),
            path: "demo.txt".into(),
            relocated_suffix: "".into(),
        };

        assert!(!error.log_as_error());
    }

    #[test]
    fn invariant_failures_log_as_error() {
        assert!(
            HashlineError::InvalidMutationRange {
                start: 3,
                end: 1,
                len: 2,
            }
            .log_as_error()
        );
    }

    #[test]
    fn implode_errors_have_recovery_hints() {
        assert!(
            HashlineError::ImplodeMissingMeta { path: "out".into() }
                .hint()
                .is_some()
        );
        assert!(
            HashlineError::ImplodeInvalidMeta {
                path: "out/.meta.json".into(),
                reason: "bad".into()
            }
            .hint()
            .is_some()
        );
        assert!(
            HashlineError::ImplodeDirtyDirectory {
                path: "out".into(),
                entry: "notes.txt".into()
            }
            .hint()
            .is_some()
        );
        assert!(
            HashlineError::ImplodeMissingLineFile {
                path: "out".into(),
                line_no: 2
            }
            .hint()
            .is_some()
        );
    }
}
