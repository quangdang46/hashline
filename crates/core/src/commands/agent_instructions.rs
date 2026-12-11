//! `hashline agent-instructions [--format plain|claude|gemini|droid]` —
//! emit the instruction coding-agent hooks inject before each prompt,
//! plus a bounded prefetch of anchored listings for files the prompt
//! names:
//!
//! `Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file.`
//!
//! Claude Code and Codex (`UserPromptSubmit`), Gemini CLI
//! (`BeforeAgent`), and Factory Droid / Devin CLI (`UserPromptSubmit`)
//! accept `hookSpecificOutput.additionalContext` JSON; every other
//! agent either cannot inject context from a shell hook (Cursor
//! `beforeSubmitPrompt`, Copilot CLI command hooks) or has no verified
//! official equivalent (Windsurf), so they are intentionally not
//! targeted — best-effort native integration only. The command never
//! blocks, never rewrites the user's prompt, and never fails a hook: on
//! any internal error it still prints the line.
//!
//! Prefetch (bd-4tfb): when stdin is not a terminal, the hook payload
//! JSON (`prompt`, `cwd`) is read with a hard size cap. File paths the
//! prompt names that exist on disk (relative to the hook `cwd`) get
//! their anchored listing — the same `[path#hash]` + `N:hhhh|content`
//! shape `hashline read` prints — appended to the injected context, so
//! the agent's first edit needs no separate read round-trip. The
//! prefetch is hard-capped (see the `MAX_PREFETCH_*` constants),
//! sensitive-looking filenames are skipped, and every failure mode
//! (malformed JSON, missing/unreadable/binary file) degrades silently
//! to just the one-liner. Running the command by hand in a terminal
//! never reads stdin, so it cannot block waiting for input.

use std::collections::HashSet;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use crate::cli::{AgentHookFormat, AgentInstructionsCmd};
use crate::context::CommandContext;
use crate::document::FileContent;
use crate::error::HashlineError;
use crate::hash::{format_short_hash16, short_hash_value16_indexed};

/// The single instruction injected by every supported agent hook.
pub const INSTRUCTION: &str = "Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file.";

/// Prefetch caps. Rationale: the injected context is paid for on every
/// prompt, so it must stay small next to a typical prompt while still
/// covering the common "edit this file" case whole. Three files covers
/// multi-file prompts without turning the hook into a repo dump; 300
/// anchored lines total (~a few thousand tokens worst case, further
/// bounded by the byte cap) covers most hand-written files outright
/// and truncates generated/huge ones with a marker. The per-file byte
/// cap keeps the hook from mmap-ing and hashing a multi-MB file just
/// to show its first lines — the agent can `hashline read --range` it.
const MAX_PREFETCH_FILES: usize = 3;
const MAX_PREFETCH_LINES: usize = 300;
const MAX_PREFETCH_BYTES: usize = 64 * 1024;
const MAX_PREFETCH_FILE_BYTES: u64 = 1 << 20;
/// Bounded stdin read, mirroring `session --stdin`: a misbehaving host
/// must not make the hook hang or balloon memory.
const MAX_HOOK_STDIN_BYTES: u64 = 1 << 20;

/// Hook event names echoed back in the structured payload. Claude Code
/// and Codex both fire this on `UserPromptSubmit`; Gemini fires
/// `BeforeAgent`.
fn hook_event_name(format: AgentHookFormat) -> &'static str {
    match format {
        AgentHookFormat::Claude => "UserPromptSubmit",
        AgentHookFormat::Gemini => "BeforeAgent",
        AgentHookFormat::Droid => "UserPromptSubmit",
        AgentHookFormat::Plain => "UserPromptSubmit",
    }
}

fn format_name(format: AgentHookFormat) -> &'static str {
    match format {
        AgentHookFormat::Plain => "plain",
        AgentHookFormat::Claude => "claude",
        AgentHookFormat::Gemini => "gemini",
        AgentHookFormat::Droid => "droid",
    }
}

fn render(format: AgentHookFormat, context: &str) -> serde_json::Value {
    match format {
        AgentHookFormat::Plain => {
            let mut doc = serde_json::json!({ "instruction": INSTRUCTION });
            if context != INSTRUCTION {
                doc["additionalContext"] = serde_json::Value::String(context.to_string());
            }
            doc
        }
        AgentHookFormat::Claude | AgentHookFormat::Gemini | AgentHookFormat::Droid => {
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": hook_event_name(format),
                    "additionalContext": context,
                }
            })
        }
    }
}

pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: AgentInstructionsCmd,
) -> Result<(), HashlineError> {
    let input = read_hook_stdin();
    run_with_hook_input(ctx, cmd, &input)
}

fn run_with_hook_input<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: AgentInstructionsCmd,
    input: &[u8],
) -> Result<(), HashlineError> {
    // Hook contract: stdout is data. Never fail the host agent because
    // of an instruction print — fall back to the plain line.
    let context = build_context(input);
    let payload = render(cmd.format, &context);
    if cmd.json {
        let mut doc = payload.clone();
        if let Some(obj) = doc.as_object_mut() {
            obj.insert(
                "instruction".into(),
                serde_json::Value::String(INSTRUCTION.into()),
            );
            obj.insert(
                "format".into(),
                serde_json::Value::String(format_name(cmd.format).into()),
            );
        }
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&doc)?)?;
    } else {
        match cmd.format {
            AgentHookFormat::Plain => {
                writeln!(ctx.stdout(), "{context}")?;
            }
            AgentHookFormat::Claude | AgentHookFormat::Gemini | AgentHookFormat::Droid => {
                writeln!(ctx.stdout(), "{}", serde_json::to_string(&payload)?)?;
            }
        }
    }
    Ok(())
}

/// Read the hook payload from stdin, bounded, without ever failing.
/// A terminal stdin means a human ran the command by hand — return
/// empty immediately instead of blocking for input that will never
/// come. Oversized input is dropped whole (one-liner fallback) rather
/// than parsed truncated.
fn read_hook_stdin() -> Vec<u8> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    let _ = stdin.take(MAX_HOOK_STDIN_BYTES + 1).read_to_end(&mut buf);
    if buf.len() as u64 > MAX_HOOK_STDIN_BYTES {
        return Vec::new();
    }
    buf
}

/// The prompt + working directory a prompt hook passes as JSON on
/// stdin (Claude Code / Codex / Droid / Devin `UserPromptSubmit`,
/// Gemini `BeforeAgent` — all carry `prompt` and `cwd`).
struct HookPrompt {
    prompt: String,
    cwd: Option<PathBuf>,
}

fn parse_hook_prompt(input: &[u8]) -> Option<HookPrompt> {
    if input.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(input).ok()?;
    let pick = |keys: &[&str]| {
        keys.iter().find_map(|k| {
            v.get(k)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };
    let prompt = pick(&["prompt", "user_prompt", "userPrompt"])?;
    let cwd = pick(&["cwd"]).map(PathBuf::from);
    Some(HookPrompt { prompt, cwd })
}

/// The full injected context: always the one-liner, plus prefetched
/// anchored listings when the prompt names existing files. Any
/// failure anywhere degrades to the one-liner alone.
fn build_context(input: &[u8]) -> String {
    let Some(hook) = parse_hook_prompt(input) else {
        return INSTRUCTION.to_string();
    };
    let listings = prefetch_listings(&hook.prompt, hook.cwd.as_deref());
    if listings.is_empty() {
        return INSTRUCTION.to_string();
    }
    format!(
        "{INSTRUCTION}\n\nPrefetched anchored listings for file(s) named in the prompt — edit directly with these anchors, no need to re-read:\n\n{}",
        listings.join("\n\n")
    )
}

struct PrefetchFile {
    /// Path as the agent should address it (relative candidates stay
    /// relative to the hook cwd, exactly as named in the prompt).
    display: String,
    content: FileContent,
    total_lines: usize,
}

fn prefetch_listings(prompt: &str, cwd: Option<&Path>) -> Vec<String> {
    let base = match cwd {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(dir),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };

    let mut files: Vec<PrefetchFile> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for candidate in candidate_paths(prompt) {
        if files.len() >= MAX_PREFETCH_FILES {
            break;
        }
        if !looks_like_path(&candidate) {
            continue;
        }
        let (display, fs_path) = resolve_candidate(&candidate, &base);
        if is_sensitive_path(Path::new(&display)) || is_sensitive_path(&fs_path) {
            continue;
        }
        // Only regular files within the byte cap; everything else
        // (missing, directory, fifo/device, huge) is silently skipped.
        let Ok(meta) = std::fs::metadata(&fs_path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_PREFETCH_FILE_BYTES {
            continue;
        }
        // Dedupe by canonical path so `src/a.rs`, `./src/a.rs`, and a
        // symlinked spelling prefetch once; a symlink *to* a sensitive
        // file is skipped even under an innocuous name.
        let canonical = std::fs::canonicalize(&fs_path).unwrap_or_else(|_| fs_path.clone());
        if is_sensitive_path(&canonical) || !seen.insert(canonical) {
            continue;
        }
        // Binary / invalid-UTF-8 / unreadable files fail the load and
        // are skipped — never an error out of the hook.
        let Ok(content) = FileContent::load(&fs_path) else {
            continue;
        };
        let raw_lines = content.lines();
        let total_lines = if content.trailing_newline && !raw_lines.is_empty() {
            raw_lines.len() - 1
        } else {
            raw_lines.len()
        };
        files.push(PrefetchFile {
            display,
            content,
            total_lines,
        });
    }
    if files.is_empty() {
        return Vec::new();
    }

    // Share the line budget across the files still to come so one huge
    // first file cannot starve the others; unused share rolls forward.
    let mut remaining_lines = MAX_PREFETCH_LINES;
    let mut remaining_bytes = MAX_PREFETCH_BYTES;
    let mut listings = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let share = remaining_lines.div_ceil(files.len() - i);
        let mut listing = format!(
            "[{}#{}]",
            crate::output::escape_compact_field(&file.display),
            file.content.hash
        );
        let mut shown = 0usize;
        for (idx, line) in file.content.lines().iter().enumerate() {
            if shown >= share || shown >= file.total_lines {
                break;
            }
            let row = format!(
                "{}:{}|{}",
                idx + 1,
                format_short_hash16(short_hash_value16_indexed(line, idx + 1)),
                line
            );
            if row.len() + 1 > remaining_bytes {
                break;
            }
            remaining_bytes -= row.len() + 1;
            listing.push('\n');
            listing.push_str(&row);
            shown += 1;
        }
        remaining_lines = remaining_lines.saturating_sub(shown);
        if shown < file.total_lines {
            listing.push_str(&format!(
                "\n[prefetch truncated: showing {shown} of {} lines — run `hashline read {}` for the rest]",
                file.total_lines, file.display
            ));
        }
        listings.push(listing);
    }
    listings
}

/// Extract path candidates from prompt text, in mention order:
/// quoted spans (which may contain spaces) and whitespace tokens with
/// surrounding punctuation, `@file` mentions, `file://` URLs,
/// markdown-link targets, `path=value`, and `:line[:col]` suffixes
/// normalized away. Existence on disk is the real filter — this only
/// needs to not miss plausible spellings.
fn candidate_paths(prompt: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |cand: &str, out: &mut Vec<String>| {
        let cand = cand.trim();
        if !cand.is_empty() && cand.len() <= 4096 && !out.iter().any(|c| c == cand) {
            out.push(cand.to_string());
        }
    };

    // Quoted spans first (backtick / double / single), so a path with
    // spaces survives as one candidate.
    for quote in ['`', '"', '\''] {
        let mut rest = prompt;
        while let Some(start) = rest.find(quote) {
            let after = &rest[start + quote.len_utf8()..];
            let Some(end) = after.find(quote) else { break };
            push(&after[..end], &mut out);
            rest = &after[end + quote.len_utf8()..];
        }
    }

    for token in prompt.split_whitespace() {
        let mut tok = token.trim_matches(|c| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '|' | ',' | ';'
            )
        });
        // Markdown link: [text](path)
        if let Some((_, target)) = tok.rsplit_once("](") {
            tok = target.trim_end_matches(')');
        }
        // path=value / --file=path spellings: keep the value side.
        if let Some((_, value)) = tok.rsplit_once('=') {
            if looks_like_path(value) {
                tok = value;
            }
        }
        tok = tok.trim_end_matches(['.', '!', '?']);
        // @file mention and file:// URL.
        let tok = tok.strip_prefix('@').unwrap_or(tok);
        let tok = tok.strip_prefix("file://").unwrap_or(tok);
        push(tok, &mut out);
        // path:line / path:line:col suffix (but not a Windows drive).
        if let Some(stripped) = strip_line_suffix(tok) {
            push(stripped, &mut out);
        }
    }
    out
}

/// `src/main.rs:42` / `src/main.rs:42:7` -> `src/main.rs`. A bare
/// drive letter (`C:`) is not a line suffix.
fn strip_line_suffix(tok: &str) -> Option<&str> {
    let (head, tail) = tok.rsplit_once(':')?;
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if head.len() == 1 && head.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    // One more level for :line:col.
    match head.rsplit_once(':') {
        Some((h2, t2))
            if !t2.is_empty()
                && t2.bytes().all(|b| b.is_ascii_digit())
                && !(h2.len() == 1 && h2.bytes().all(|b| b.is_ascii_alphabetic())) =>
        {
            Some(h2)
        }
        _ => Some(head),
    }
}

/// Cheap plausibility gate before touching the filesystem: a separator,
/// a file extension, or a well-known extensionless filename. Plain
/// words from prose (`fix`, `the`) never reach `stat`, even if a file
/// by that name happens to sit in the cwd.
fn looks_like_path(cand: &str) -> bool {
    if cand.is_empty()
        || cand.contains("://")
        || cand.contains('*')
        || cand.contains('?')
        || cand.chars().any(|c| c.is_control())
    {
        return false;
    }
    if cand.contains('/') || cand.contains('\\') {
        return true;
    }
    const BARE_NAMES: &[&str] = &[
        "Makefile",
        "Dockerfile",
        "README",
        "LICENSE",
        "CHANGELOG",
        "Gemfile",
        "Rakefile",
        "justfile",
        "Vagrantfile",
        "Brewfile",
        "Podfile",
    ];
    if BARE_NAMES.contains(&cand) {
        return true;
    }
    match cand.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty()
                && (1..=12).contains(&ext.len())
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        }
        None => false,
    }
}

/// Resolve a candidate to (display path, filesystem path). Relative
/// candidates resolve against the hook cwd and keep their as-named
/// spelling for display, so the agent patches the same relative path.
fn resolve_candidate(candidate: &str, base: &Path) -> (String, PathBuf) {
    if let Some(rest) = candidate
        .strip_prefix("~/")
        .or_else(|| candidate.strip_prefix("~\\"))
    {
        if let Some(home) = crate::config::hashline_home_dir() {
            let fs_path = home.join(rest);
            return (fs_path.display().to_string(), fs_path);
        }
    }
    let path = Path::new(candidate);
    if path.is_absolute() {
        (candidate.to_string(), path.to_path_buf())
    } else {
        (candidate.to_string(), base.join(path))
    }
}

/// Filenames whose contents must never be injected into a prompt,
/// however explicitly the prompt names them. Name-based only — the
/// prefetch is a convenience, so false positives (skipping a harmless
/// `secret.rs`) cost one read round-trip, while a false negative
/// leaks credentials into the transcript.
fn is_sensitive_path(path: &Path) -> bool {
    for component in path.components() {
        let part = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        if matches!(part.as_str(), ".ssh" | ".aws" | ".gnupg" | ".kube") {
            return true;
        }
    }
    let Some(name) = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    name == ".env"
        || name.starts_with(".env.")
        || name.contains("credential")
        || name.contains("secret")
        || name.contains("password")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || name.starts_with("id_dsa")
        || matches!(
            name.as_str(),
            ".netrc" | ".npmrc" | ".pypirc" | ".git-credentials"
        )
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::OutputMode;

    fn run_cmd(cmd: AgentInstructionsCmd) -> String {
        run_cmd_input(cmd, b"")
    }

    fn run_cmd_input(cmd: AgentInstructionsCmd, input: &[u8]) -> String {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut ctx = CommandContext::new(&mut out, &mut err, OutputMode::Compact);
        run_with_hook_input(&mut ctx, cmd, input).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn hook_json(prompt: &str, cwd: &Path) -> Vec<u8> {
        serde_json::json!({
            "session_id": "s1",
            "cwd": cwd.display().to_string(),
            "hook_event_name": "UserPromptSubmit",
            "prompt": prompt,
        })
        .to_string()
        .into_bytes()
    }

    fn additional_context(out: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn instruction_text_is_pinned() {
        assert_eq!(
            INSTRUCTION,
            "Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file."
        );
    }

    #[test]
    fn plain_is_the_bare_line() {
        let out = run_cmd(AgentInstructionsCmd {
            format: AgentHookFormat::Plain,
            json: false,
        });
        assert_eq!(out.trim(), INSTRUCTION);
    }

    #[test]
    fn claude_shape_carries_additional_context() {
        let out = run_cmd(AgentInstructionsCmd {
            format: AgentHookFormat::Claude,
            json: false,
        });
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], INSTRUCTION);
    }

    #[test]
    fn gemini_shape_uses_before_agent() {
        let out = run_cmd(AgentInstructionsCmd {
            format: AgentHookFormat::Gemini,
            json: false,
        });
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "BeforeAgent");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], INSTRUCTION);
    }

    #[test]
    fn json_flag_keeps_instruction_and_adds_format() {
        let out = run_cmd(AgentInstructionsCmd {
            format: AgentHookFormat::Claude,
            json: true,
        });
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["instruction"], INSTRUCTION);
        assert_eq!(v["format"], "claude");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], INSTRUCTION);
    }

    #[test]
    fn droid_shape_carries_additional_context() {
        let out = run_cmd(AgentInstructionsCmd {
            format: AgentHookFormat::Droid,
            json: false,
        });
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], INSTRUCTION);
    }

    #[test]
    fn prefetch_includes_anchors_for_named_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "fn main() {\n    println!(\"hi\");\n}\n",
        )
        .unwrap();
        let input = hook_json("fix the bug in src/main.rs please", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Claude,
                json: false,
            },
            &input,
        );
        let ctx = additional_context(&out);
        assert!(ctx.starts_with(INSTRUCTION), "{ctx}");
        assert!(ctx.contains("[src/main.rs#"), "{ctx}");
        assert!(ctx.contains("|fn main() {"), "{ctx}");
        // Anchors are the real read anchors: N:hhhh|content rows.
        assert!(
            ctx.lines()
                .any(|l| l.starts_with("2:") && l.contains("|    println!")),
            "{ctx}"
        );
    }

    #[test]
    fn prefetch_no_path_is_one_liner_only() {
        let dir = tempfile::tempdir().unwrap();
        let input = hook_json("explain how the daemon cache works", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Claude,
                json: false,
            },
            &input,
        );
        assert_eq!(additional_context(&out), INSTRUCTION);
    }

    #[test]
    fn prefetch_nonexistent_path_is_one_liner_only() {
        let dir = tempfile::tempdir().unwrap();
        let input = hook_json("edit src/does-not-exist.rs and missing.txt", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Gemini,
                json: false,
            },
            &input,
        );
        assert_eq!(additional_context(&out), INSTRUCTION);
    }

    #[test]
    fn prefetch_huge_file_is_capped_with_marker() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=1000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.path().join("big.txt"), body).unwrap();
        let input = hook_json("look at big.txt", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Claude,
                json: false,
            },
            &input,
        );
        let ctx = additional_context(&out);
        let anchored = ctx.lines().filter(|l| l.contains("|line ")).count();
        assert_eq!(anchored, MAX_PREFETCH_LINES, "{ctx}");
        assert!(
            ctx.contains(&format!(
                "[prefetch truncated: showing {MAX_PREFETCH_LINES} of 1000 lines"
            )),
            "{ctx}"
        );
        assert!(!ctx.contains("|line 1000"), "tail must not leak: {ctx}");
    }

    #[test]
    fn prefetch_sensitive_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        for name in [".env", "credentials.json", "server.pem", "id_rsa"] {
            std::fs::write(dir.path().join(name), "TOP-SECRET-VALUE\n").unwrap();
        }
        std::fs::write(dir.path().join("ok.txt"), "visible\n").unwrap();
        let input = hook_json(
            "check .env credentials.json server.pem id_rsa and ok.txt",
            dir.path(),
        );
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Claude,
                json: false,
            },
            &input,
        );
        let ctx = additional_context(&out);
        assert!(!ctx.contains("TOP-SECRET-VALUE"), "{ctx}");
        assert!(ctx.contains("[ok.txt#"), "{ctx}");
        assert!(ctx.contains("|visible"), "{ctx}");
    }

    #[test]
    fn prefetch_malformed_stdin_is_one_liner() {
        for input in [
            &b"not json at all"[..],
            &b"{\"prompt\": 42}"[..],
            &b"{\"prompt\": \"unterminated"[..],
            &b""[..],
        ] {
            let out = run_cmd_input(
                AgentInstructionsCmd {
                    format: AgentHookFormat::Claude,
                    json: false,
                },
                input,
            );
            assert_eq!(additional_context(&out), INSTRUCTION, "input: {input:?}");
        }
    }

    #[test]
    fn prefetch_binary_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 0, 3]).unwrap();
        let input = hook_json("inspect blob.bin", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Plain,
                json: false,
            },
            &input,
        );
        assert_eq!(out.trim(), INSTRUCTION);
    }

    #[test]
    fn prefetch_caps_file_count_and_shares_budget() {
        let dir = tempfile::tempdir().unwrap();
        for i in 1..=5 {
            let body: String = (1..=200).map(|n| format!("f{i} line {n}\n")).collect();
            std::fs::write(dir.path().join(format!("f{i}.txt")), body).unwrap();
        }
        let input = hook_json("edit f1.txt f2.txt f3.txt f4.txt f5.txt", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Claude,
                json: false,
            },
            &input,
        );
        let ctx = additional_context(&out);
        // Only the first three named files, budget shared so each of
        // the three gets anchors instead of the first eating all 300.
        for i in 1..=3 {
            assert!(ctx.contains(&format!("[f{i}.txt#")), "{ctx}");
            assert!(ctx.contains(&format!("|f{i} line 1")), "{ctx}");
        }
        assert!(!ctx.contains("[f4.txt#"), "{ctx}");
        assert!(!ctx.contains("[f5.txt#"), "{ctx}");
        let anchored = ctx.lines().filter(|l| l.contains(" line ")).count();
        assert!(anchored <= MAX_PREFETCH_LINES, "{anchored} rows: {ctx}");
    }

    #[test]
    fn prefetch_dedupes_spellings_and_strips_line_suffix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        let input = hook_json("see src/a.rs:1 and ./src/a.rs and @src/a.rs", dir.path());
        let out = run_cmd_input(
            AgentInstructionsCmd {
                format: AgentHookFormat::Claude,
                json: false,
            },
            &input,
        );
        let ctx = additional_context(&out);
        assert_eq!(ctx.matches("|fn a() {}").count(), 1, "{ctx}");
    }
}
