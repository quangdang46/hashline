use std::io::Write;

use tracing::debug;

use crate::cli::Commands;
use crate::commands;
use crate::context::{CommandContext, json_pretty_for, output_mode_for};
use crate::error::HashlineError;

pub fn command_name(command: &Commands) -> &'static str {
    match command {
        Commands::Read(_) => "read",
        Commands::Search(_) => "search",
        Commands::Verify(_) => "verify",
        Commands::Outline(_) => "outline",
        Commands::Patch(_) => "patch",
        Commands::Write(_) => "write",
        Commands::FindBlock(_) => "find-block",
        Commands::Guide(_) => "guide",
        Commands::Serve(_) => "serve",
        Commands::Mcp(_) => "mcp",
        Commands::Remove(_) => "remove",
        Commands::Rename(_) => "rename",
        Commands::Update(_) => "update",
        Commands::Snapshot(_) => "snapshot",
        Commands::Snapshots(_) => "snapshots",
        Commands::SnapshotRestore(_) => "snapshot-restore",
        Commands::Session(cmd) => match &cmd.command {
            crate::cli::SessionSubcommand::Start(_) => "session start",
            crate::cli::SessionSubcommand::Status(_) => "session status",
            crate::cli::SessionSubcommand::Release(_) => "session release",
            crate::cli::SessionSubcommand::Gc(_) => "session gc",
        },
        Commands::AgentInstructions(_) => "agent-instructions",
    }
}

use crate::cli::Cli;

pub fn run<W: Write, E: Write>(
    cli: Cli,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<i32, HashlineError> {
    run_command(cli.command, stdout, stderr).map(|(code, _)| code)
}

/// Execute `command` and return `(exit_code, _modified_doc)`.
pub fn run_command<W: Write, E: Write>(
    command: Commands,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<(i32, Option<Vec<u8>>), HashlineError> {
    let output_mode = output_mode_for(&command);
    let json_pretty = json_pretty_for(&command);
    debug!(
        command = command_name(&command),
        ?output_mode,
        "dispatching command"
    );
    let mut context =
        CommandContext::new(stdout, stderr, output_mode).with_json_pretty(json_pretty);

    let exit_code = match command {
        Commands::Read(cmd) => commands::read::run(&mut context, cmd).map(|_| 0),
        Commands::Search(cmd) => commands::search::run(&mut context, cmd).map(|_| 0),
        Commands::Verify(cmd) => commands::verify::run(&mut context, cmd).map(|_| 0),
        Commands::Outline(cmd) => commands::outline::run(&mut context, cmd).map(|_| 0),
        Commands::Patch(cmd) => commands::patch::run(&mut context, cmd).map(|_| 0),
        Commands::Write(cmd) => commands::write::run(&mut context, cmd).map(|_| 0),
        Commands::FindBlock(cmd) => commands::find_block::run(&mut context, cmd).map(|_| 0),
        Commands::Guide(cmd) => commands::guide::run(&mut context, cmd).map(|_| 0),
        Commands::Serve(cmd) => commands::serve::run(&mut context, cmd).map(|_| 0),
        Commands::Mcp(_) => unreachable!("mcp mode is handled before command dispatch"),
        Commands::Remove(cmd) => commands::remove::run(&mut context, cmd).map(|_| 0),
        Commands::Rename(cmd) => commands::rename::run(&mut context, cmd).map(|_| 0),
        Commands::Update(cmd) => commands::update::run(&mut context, cmd).map(|_| 0),
        Commands::Snapshot(cmd) => commands::snapshots::run_snapshot(&mut context, cmd).map(|_| 0),
        Commands::Snapshots(cmd) => {
            commands::snapshots::run_snapshots(&mut context, cmd).map(|_| 0)
        }
        Commands::SnapshotRestore(cmd) => {
            commands::snapshots::run_snapshot_restore(&mut context, cmd).map(|_| 0)
        }
        Commands::Session(cmd) => commands::session::run(&mut context, cmd).map(|_| 0),
        Commands::AgentInstructions(cmd) => {
            commands::agent_instructions::run(&mut context, cmd).map(|_| 0)
        }
    }?;

    Ok((exit_code, None))
}

#[cfg(test)]
mod tests {
    use super::command_name;
    use crate::cli::{Commands, PatchCmd, ReadCmd};
    use std::path::PathBuf;

    #[test]
    fn command_name_returns_read() {
        let cmd = Commands::Read(ReadCmd {
            file: PathBuf::from("demo.txt"),
            json: false,
            no_cache: false,

            range: None,

            offset: None,

            limit: None,
        });
        assert_eq!(command_name(&cmd), "read");
    }

    #[test]
    fn command_name_returns_patch() {
        let cmd = Commands::Patch(PatchCmd {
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
        assert_eq!(command_name(&cmd), "patch");
    }
}
