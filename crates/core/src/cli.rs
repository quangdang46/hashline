use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(
    name = "hashline",
    version,
    about = "Hash-anchored file editing for agents",
    long_about = "Hash-anchored file editing for agents. Typical workflow: read to inspect, then patch to apply edits."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    Read(ReadCmd),
    Search(SearchCmd),
    Verify(VerifyCmd),
    Patch(PatchCmd),
    Write(WriteCmd),
    FindBlock(FindBlockCmd),
    Guide(GuideCmd),
    Serve(ServeCmd),
    Mcp(McpCmd),
    Remove(RemoveCmd),
    Rename(RenameCmd),
    Update(UpdateCmd),
    Session(SessionCmd),
    /// Emit the Hashline instruction for agent hooks (UserPromptSubmit/BeforeAgent),
    /// prefetched with anchored listings for files the prompt names.
    AgentInstructions(AgentInstructionsCmd),
    Hook(HookCmd),
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Detect coding agents and install/uninstall hashline hooks")]
pub struct HookCmd {
    #[command(subcommand)]
    pub command: HookSubcommand,
}

#[derive(Clone, Debug, Deserialize, Serialize, Subcommand)]
pub enum HookSubcommand {
    /// Detect supported agents on this machine (no writes).
    Detect(HookDetectCmd),
    /// Install hashline hooks for detected agents.
    Install(HookInstallCmd),
    /// Remove hashline-managed hooks.
    Uninstall(HookUninstallCmd),
    /// Show install status per agent.
    Status(HookStatusCmd),
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Detect coding agents on this machine (no writes)")]
pub struct HookDetectCmd {
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Install hashline hooks for detected agents")]
pub struct HookInstallCmd {
    /// Only install for this agent (claude-code|codex|gemini|droid|devin).
    #[arg(long)]
    pub agent: Option<String>,
    /// Coding-agent home directory root to scan instead of ~.
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Remove hashline-managed hooks")]
pub struct HookUninstallCmd {
    /// Only uninstall from this agent (claude-code|codex|gemini|droid|devin).
    #[arg(long)]
    pub agent: Option<String>,
    /// Coding-agent home directory root to scan instead of ~.
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Show hook install status per agent")]
pub struct HookStatusCmd {
    /// Coding-agent home directory root to scan instead of ~.
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long)]
    pub json: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(
    about = "Agent session lifecycle for shared cache/daemon reuse (start/status/release/gc)"
)]
pub struct SessionCmd {
    #[command(subcommand)]
    pub command: SessionSubcommand,
}

#[derive(Clone, Debug, Deserialize, Serialize, Subcommand)]
pub enum SessionSubcommand {
    /// Register (or refresh) a session lease and ensure the shared daemon.
    Start(SessionStartCmd),
    /// List live session leases (and expired ones pending gc).
    Status(SessionStatusCmd),
    /// Release a session lease (SessionEnd). Idempotent.
    Release(SessionReleaseCmd),
    /// Remove expired session leases (crash-safe cleanup).
    Gc(SessionGcCmd),
}

/// How `session start` brings up the shared daemon.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum DaemonMode {
    /// Shared HTTP daemon on `--port` (default 17300). Works everywhere.
    #[default]
    #[value(name = "http")]
    Http,
    /// Shared Unix-socket daemon. Unix only.
    #[value(name = "socket")]
    Socket,
    /// Lease only; do not start or probe a daemon.
    #[value(name = "none")]
    None,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Register or refresh a session lease and ensure the shared daemon is up")]
pub struct SessionStartCmd {
    /// Session id. Defaults to `HASHLINE_SESSION_ID`, then
    /// `GEMINI_SESSION_ID`, then a minted `hashline-<pid>-<time>`.
    #[arg(long)]
    pub id: Option<String>,
    /// Workspace directory. Defaults to `HASHLINE_WORKSPACE`, then cwd.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Lease TTL in seconds (default 21600 = 6h; minimum 60).
    #[arg(long, default_value_t = 6 * 60 * 60)]
    #[serde(default)]
    pub ttl_secs: u64,
    /// Which shared daemon to ensure (default http).
    #[arg(long, value_enum, default_value_t = DaemonMode::Http)]
    #[serde(default)]
    pub daemon: DaemonMode,
    /// HTTP port for `--daemon http` (default 17300).
    #[arg(long)]
    pub port: Option<u16>,
    /// Read hook JSON from stdin (Claude/Codex/Gemini) to get `session_id`/`cwd`.
    /// Best-effort: on parse error this command exits 0 and prints nothing.
    #[arg(long)]
    #[serde(default)]
    pub stdin: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "List live session leases and expired leases pending gc")]
pub struct SessionStatusCmd {
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Release a session lease (SessionEnd hook target; idempotent)")]
pub struct SessionReleaseCmd {
    /// Session id. Defaults to `HASHLINE_SESSION_ID` / `GEMINI_SESSION_ID`.
    #[arg(long)]
    pub id: Option<String>,
    /// Read hook JSON from stdin to get `session_id`. Best-effort.
    #[arg(long)]
    #[serde(default)]
    pub stdin: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Remove expired session leases (crash-safe cleanup)")]
pub struct SessionGcCmd {
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(
    about = "Print the Hashline instruction for coding-agent hooks (prefetches anchored listings for files named in the prompt)"
)]
pub struct AgentInstructionsCmd {
    /// Target agent hook format (default: plain).
    #[arg(long, value_enum, default_value_t = AgentHookFormat::Plain)]
    #[serde(default)]
    pub format: AgentHookFormat,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum AgentHookFormat {
    /// Print the instruction line as-is.
    #[default]
    #[value(name = "plain")]
    Plain,
    /// Claude Code / Codex hook JSON (hookSpecificOutput.additionalContext).
    #[value(name = "claude")]
    Claude,
    /// Gemini CLI BeforeAgent hook JSON (hookSpecificOutput.additionalContext).
    #[value(name = "gemini")]
    Gemini,
    /// Factory Droid / Devin CLI hook JSON (`hookSpecificOutput.additionalContext` on `UserPromptSubmit`).
    #[value(name = "droid")]
    Droid,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Read a file with [path#HASH] header + numbered lines")]
pub struct ReadCmd {
    pub file: PathBuf,
    #[arg(long)]
    pub json: bool,
    /// Read only lines START..END (1-based, inclusive), e.g. `--range 10..20`.
    /// Takes precedence over `--offset`/`--limit`. The `[path#hash]` header
    /// still reports the full-file hash.
    #[arg(long, value_name = "START..END")]
    pub range: Option<String>,
    /// First line to return (1-based). Used with `--limit`; ignored when `--range` is set.
    #[arg(long)]
    pub offset: Option<usize>,
    /// Maximum number of lines to return. Used with `--offset`; ignored when `--range` is set.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Retired flag: `read` never consults the snapshot cache, so there is
    /// nothing to skip. Kept (skipped by clap) for struct-literal callers.
    #[arg(skip)]
    pub no_cache: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Search a file and return matching lines as anchors (N:hh|content)")]
pub struct SearchCmd {
    pub file: PathBuf,
    pub pattern: String,
    /// Treat the pattern as a regex instead of a plain substring.
    #[arg(long)]
    pub regex: bool,
    /// Case-insensitive matching.
    #[arg(long)]
    pub ignore_case: bool,
    /// Maximum number of matches to report.
    #[arg(long)]
    pub limit: Option<usize>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Verify that anchors (N:hh) still match the file content")]
pub struct VerifyCmd {
    pub file: PathBuf,
    pub anchors: Vec<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Apply a hashline patch string to a file")]
pub struct PatchCmd {
    pub file: PathBuf,
    pub patch: String,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long, conflicts_with = "verbose")]
    pub json: bool,
    #[arg(long, conflicts_with = "json")]
    pub verbose: bool,
    #[arg(
        long,
        help = "Use atomic temp-file + fsync (crash-safe but slower; default is fast direct write)"
    )]
    pub safe: bool,
    /// Opt-in (issue #119): append a fresh `read`-compatible anchor listing
    /// (`[path#HASH]` + `N:hh|content` for every line) after the patch
    /// summary so agents can chain edits without an extra `read` call.
    /// Also enabled via `HASHLINE_RETURN_ANCHORS=1`. In `--json` mode this
    /// adds an `updated_anchors` array instead.
    #[arg(long)]
    #[serde(default)]
    pub emit_anchors: bool,
    /// Strict mode (issue #131): reject patches that anchor existing lines
    /// by bare line number (`N`) with no content hash. Also enabled via
    /// `HASHLINE_STRICT=1`. Qualified `N:hh` anchors are unaffected.
    #[arg(long)]
    #[serde(default)]
    pub strict: bool,
    /// Opt-in file lock (issue #131): hold an exclusive lock on the
    /// target file across load → apply → write → verify, closing the
    /// residual concurrent-write race the drift check cannot. Also
    /// enabled via `HASHLINE_LOCK=1`. Unix uses `flock`; other
    /// platforms use a lockfile in the system temp dir. A contended
    /// lock fails with `FILE_LOCKED` after ~5s instead of waiting
    /// forever.
    #[arg(long)]
    #[serde(default)]
    pub lock: bool,
    /// Input format of the patch argument: `text` (the DSL, default) or
    /// `json` (structured `{"operations": [...]}` — see `json_patch`).
    #[arg(long, value_enum, default_value_t = InputFormat::Text)]
    #[serde(default)]
    pub input_format: InputFormat,
}

/// Patch input format: the text DSL (default) or structured JSON.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum InputFormat {
    #[default]
    #[value(name = "text")]
    Text,
    #[value(name = "json")]
    Json,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Find a structural block around an anchor")]
pub struct FindBlockCmd {
    pub file: PathBuf,
    pub anchor: String,
    #[arg(long, conflicts_with = "verbose")]
    pub json: bool,
    #[arg(long, conflicts_with = "json")]
    pub verbose: bool,
    #[arg(long)]
    pub pretty: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Write content to a file (creates new file or overwrites with --force)")]
pub struct WriteCmd {
    pub file: PathBuf,
    pub content: String,
    #[arg(long, help = "Overwrite existing file if it already exists")]
    pub force: bool,
    #[arg(long, conflicts_with = "verbose")]
    pub json: bool,
    #[arg(long, conflicts_with = "json")]
    pub verbose: bool,
    #[arg(
        long,
        help = "Use atomic temp-file + fsync (crash-safe but slower; default is fast direct write)"
    )]
    pub safe: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Show interactive user guide")]
pub struct GuideCmd {
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Run as a daemon over Unix socket or HTTP")]
pub struct ServeCmd {
    #[arg(long)]
    pub socket: Option<PathBuf>,
    #[arg(long)]
    pub http: Option<u16>,
    #[arg(long)]
    pub detach: bool,
    #[arg(long)]
    pub pid_file: Option<PathBuf>,
    /// Bearer token required on `serve --http` requests. When omitted the
    /// `HASHLINE_TOKEN` env var is used, then the persisted token at
    /// `~/.hashline/http.token` (generated once on first HTTP serve).
    #[arg(long)]
    pub token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Run as an MCP server over stdio")]
pub struct McpCmd {}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Delete a file")]
pub struct RemoveCmd {
    pub file: PathBuf,
    #[arg(long, conflicts_with = "verbose")]
    pub json: bool,
    #[arg(long, conflicts_with = "json")]
    pub verbose: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Rename (move) a file")]
pub struct RenameCmd {
    pub src: PathBuf,
    pub dst: PathBuf,
    #[arg(long, conflicts_with = "verbose")]
    pub json: bool,
    #[arg(long, conflicts_with = "json")]
    pub verbose: bool,
    #[arg(long, help = "Overwrite destination file if it already exists")]
    pub force: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Parser)]
#[command(about = "Check for a new release and update the hashline binary")]
pub struct UpdateCmd {
    #[arg(
        long,
        help = "Only check whether an update is available; do not install"
    )]
    pub check: bool,
    #[arg(
        long,
        help = "Install a specific release version (e.g. 0.9.16) instead of the latest"
    )]
    pub version: Option<String>,
    #[arg(long)]
    pub json: bool,
}
