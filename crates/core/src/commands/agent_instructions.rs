//! `hashline agent-instructions [--format plain|claude|gemini]` — emit the
//! one-line instruction coding-agent hooks inject before each prompt:
//!
//! `Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file.`
//!
//! Claude Code and Codex (`UserPromptSubmit`) and Gemini CLI
//! (`BeforeAgent`) accept `hookSpecificOutput.additionalContext` JSON;
//! every other agent either cannot inject context from a shell hook
//! (Cursor `beforeSubmitPrompt`, Copilot CLI command hooks) or has no
//! verified official equivalent (Windsurf), so they are intentionally
//! not targeted — best-effort native integration only. The command never
//! blocks, never rewrites the user's prompt, and never fails a hook: on
//! any internal error it still prints the line.

use std::io::Write;

use crate::cli::{AgentHookFormat, AgentInstructionsCmd};
use crate::context::CommandContext;
use crate::error::HashlineError;

/// The single instruction injected by every supported agent hook.
pub const INSTRUCTION: &str = "Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file.";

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

fn render(format: AgentHookFormat) -> serde_json::Value {
    match format {
        AgentHookFormat::Plain => serde_json::json!({
            "instruction": INSTRUCTION,
        }),
        AgentHookFormat::Claude | AgentHookFormat::Gemini | AgentHookFormat::Droid => {
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": hook_event_name(format),
                    "additionalContext": INSTRUCTION,
                }
            })
        }
    }
}

pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: AgentInstructionsCmd,
) -> Result<(), HashlineError> {
    // Hook contract: stdout is data. Never fail the host agent because
    // of an instruction print — fall back to the plain line.
    let payload = render(cmd.format);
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
                writeln!(ctx.stdout(), "{INSTRUCTION}")?;
            }
            AgentHookFormat::Claude | AgentHookFormat::Gemini | AgentHookFormat::Droid => {
                writeln!(ctx.stdout(), "{}", serde_json::to_string(&payload)?)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::OutputMode;

    fn run_cmd(cmd: AgentInstructionsCmd) -> String {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut ctx = CommandContext::new(&mut out, &mut err, OutputMode::Compact);
        run(&mut ctx, cmd).unwrap();
        String::from_utf8(out).unwrap()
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
}
