use std::io::Write;

use crate::cli::Commands;

/// Coarse output mode. JSON style (compact vs pretty) is tracked separately on
/// [`CommandContext`] via [`CommandContext::json_pretty`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputMode {
    /// Agent-native compact text — the default for hashline.
    Compact,
    /// Human-readable text output (full file dump after mutations).
    Verbose,
    /// Single JSON document (compact by default; pretty when `--pretty` is set).
    Json,
    /// Newline-delimited JSON stream (one JSON object per line, no wrapper).
    Ndjson,
}

pub struct CommandContext<'a, W: Write, E: Write> {
    stdout: &'a mut W,
    stderr: &'a mut E,
    output_mode: OutputMode,
    json_pretty: bool,
}

impl<'a, W: Write, E: Write> CommandContext<'a, W, E> {
    pub fn new(stdout: &'a mut W, stderr: &'a mut E, output_mode: OutputMode) -> Self {
        Self {
            stdout,
            stderr,
            output_mode,
            json_pretty: false,
        }
    }

    /// Builder helper: enable pretty-printing for JSON output.
    /// Has no effect on `OutputMode::Verbose` (text) or `OutputMode::Ndjson`.
    pub fn with_json_pretty(mut self, pretty: bool) -> Self {
        self.json_pretty = pretty;
        self
    }

    pub fn stdout(&mut self) -> &mut W {
        self.stdout
    }

    pub fn stderr(&mut self) -> &mut E {
        self.stderr
    }

    pub fn output_mode(&self) -> OutputMode {
        self.output_mode
    }

    /// Whether JSON output should be pretty-printed. Compact by default.
    pub fn json_pretty(&self) -> bool {
        self.json_pretty
    }
}

pub fn output_mode_for(command: &Commands) -> OutputMode {
    match command {
        Commands::Read(cmd) => flag_mode(cmd.json, false),
        Commands::Search(cmd) => flag_mode(cmd.json, false),
        Commands::Verify(cmd) => flag_mode(cmd.json, false),
        Commands::Patch(cmd) => flag_mode(cmd.json, cmd.verbose),
        Commands::Write(cmd) => flag_mode(cmd.json, cmd.verbose),
        Commands::FindBlock(cmd) => flag_mode(cmd.json, cmd.verbose),
        Commands::Guide(cmd) => flag_mode(cmd.json, false),
        Commands::Remove(cmd) => flag_mode(cmd.json, cmd.verbose),
        Commands::Rename(cmd) => flag_mode(cmd.json, cmd.verbose),
        Commands::Update(cmd) => flag_mode(cmd.json, false),
        Commands::Session(cmd) => match &cmd.command {
            crate::cli::SessionSubcommand::Start(c) => flag_mode(c.json, false),
            crate::cli::SessionSubcommand::Status(c) => flag_mode(c.json, false),
            crate::cli::SessionSubcommand::Release(c) => flag_mode(c.json, false),
            crate::cli::SessionSubcommand::Gc(c) => flag_mode(c.json, false),
        },
        Commands::AgentInstructions(cmd) => flag_mode(cmd.json, false),
        Commands::Hook(cmd) => match &cmd.command {
            crate::cli::HookSubcommand::Detect(c) => flag_mode(c.json, false),
            crate::cli::HookSubcommand::Install(c) => flag_mode(c.json, false),
            crate::cli::HookSubcommand::Uninstall(c) => flag_mode(c.json, false),
            crate::cli::HookSubcommand::Status(c) => flag_mode(c.json, false),
        },
        Commands::Serve(_) | Commands::Mcp(_) => OutputMode::Verbose,
    }
}

/// Returns whether JSON output for `command` should be pretty-printed.
pub fn json_pretty_for(command: &Commands) -> bool {
    match command {
        Commands::Read(_)
        | Commands::Search(_)
        | Commands::Verify(_)
        | Commands::Patch(_)
        | Commands::Write(_) => false,
        Commands::FindBlock(cmd) => cmd.pretty,
        Commands::Guide(_) | Commands::Remove(_) | Commands::Rename(_) => false,
        Commands::Update(_) => false,
        Commands::Session(_) | Commands::AgentInstructions(_) | Commands::Hook(_) => false,
        Commands::Serve(_) | Commands::Mcp(_) => false,
    }
}

fn flag_mode(json: bool, verbose: bool) -> OutputMode {
    if json {
        OutputMode::Json
    } else if verbose {
        OutputMode::Verbose
    } else {
        OutputMode::Compact
    }
}

#[cfg(test)]
mod tests {
    use super::{OutputMode, output_mode_for};
    use crate::cli::{Commands, FindBlockCmd, ReadCmd};
    use std::path::PathBuf;

    #[test]
    fn uses_json_mode_when_read_json_flag() {
        let command = Commands::Read(ReadCmd {
            file: PathBuf::from("demo.txt"),
            json: true,
            no_cache: false,

            range: None,

            offset: None,

            limit: None,
        });

        assert_eq!(output_mode_for(&command), OutputMode::Json);
    }

    #[test]
    fn uses_compact_mode_when_no_flags() {
        let command = Commands::Read(ReadCmd {
            file: PathBuf::from("demo.txt"),
            json: false,
            no_cache: false,

            range: None,

            offset: None,

            limit: None,
        });

        assert_eq!(output_mode_for(&command), OutputMode::Compact);
    }

    #[test]
    fn find_block_json_mode() {
        let command = Commands::FindBlock(FindBlockCmd {
            file: PathBuf::from("demo.txt"),
            anchor: "1:aa".into(),
            json: true,
            verbose: false,
            pretty: false,
        });

        assert_eq!(output_mode_for(&command), OutputMode::Json);
    }

    #[test]
    fn patch_defaults_to_compact() {
        let command = Commands::Patch(crate::cli::PatchCmd {
            file: PathBuf::from("demo.txt"),
            patch: "".into(),
            dry_run: false,
            safe: false,
            json: false,
            verbose: false,
            emit_anchors: false,
            strict: false,
            lock: false,
            input_format: crate::cli::InputFormat::Text,
        });

        assert_eq!(output_mode_for(&command), OutputMode::Compact);
    }

    #[test]
    fn serve_defaults_to_verbose() {
        let command = Commands::Serve(crate::cli::ServeCmd {
            socket: None,
            http: None,
            detach: false,
            pid_file: None,
            token: None,
        });

        assert_eq!(output_mode_for(&command), OutputMode::Verbose);
    }
}
