//! `hashline session start|status|release|gc` — agent-aware session leases
//! for shared cache/daemon reuse across coding agents.
//!
//! One-shot CLI invocations cannot keep an in-memory cache, but they can
//! share a long-lived daemon (`hashline serve`) whose process-global
//! file-content cache (`crate::cache`) is reused by every routed call. A
//! session is just a small lease file under `~/.hashline/sessions/` that ties
//! a coding-agent session id to a workspace and to the shared daemon.
//! SessionStart hooks register the lease (idempotently); SessionEnd hooks
//! release it; a TTL + `session gc` cleans up leases whose owner died
//! without running SessionEnd (crash, SIGKILL, shutdown).
//!
//! Correctness invariant: the session lease never replaces content
//! validation. Every daemon request still validates the file stat before a
//! cache hit, and the patch drift-check still re-reads disk bytes before
//! writing — a stale lease can only lose cache hits, never apply an edit
//! against the wrong content.

use std::fs;
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::cli::{
    DaemonMode, SessionCmd, SessionGcCmd, SessionReleaseCmd, SessionStartCmd, SessionStatusCmd,
    SessionSubcommand,
};
use crate::config::hashline_home_dir;
use crate::context::CommandContext;
use crate::error::HashlineError;

/// Default lease TTL: 6 hours. Long sessions stay warm; crashed sessions
/// self-heal within a workday via gc / the next `session start`.
pub const DEFAULT_SESSION_TTL_SECS: u64 = 6 * 60 * 60;
/// Minimum accepted TTL. Guards against `--ttl 0` making every lease
/// instantly expired and defeating the warm-cache purpose.
pub const MIN_SESSION_TTL_SECS: u64 = 60;
/// Default shared-daemon HTTP port (same default `HASHLINE_URL` assumes
/// in the docs).
pub const DEFAULT_HTTP_PORT: u16 = 17300;
/// Seconds to wait for a freshly spawned daemon to accept connections
/// before giving up and reporting `daemon_started=false` with the lease
/// still registered (the agent can retry; nothing correctness-critical
/// was lost).
const DAEMON_READY_TIMEOUT_SECS: u64 = 5;
/// Poll interval while waiting for the spawned daemon to come up.
const DAEMON_READY_POLL_MS: u64 = 100;

/// Environment variable overriding the session-lease directory.
pub const SESSION_DIR_ENV: &str = "HASHLINE_SESSION_DIR";
/// Environment variable carrying the current coding-agent session id.
/// Agents that already expose one (Claude Code / Codex `session_id`,
/// Gemini `GEMINI_SESSION_ID`) let `session start` adopt it instead of
/// minting a fresh id on every hook invocation.
pub const SESSION_ID_ENV: &str = "HASHLINE_SESSION_ID";
/// Environment variable carrying the workspace path for `session start`
/// when `--workspace` is omitted (hooks commonly already know the cwd).
pub const WORKSPACE_ENV: &str = "HASHLINE_WORKSPACE";

/// One live coding-agent session's claim on a workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionLease {
    /// Namespaced session id (see [`sanitize_session_id`]).
    pub id: String,
    /// Workspace directory the session is attached to (absolute, lossy).
    pub workspace: String,
    /// PID that most recently started/refreshed the lease.
    pub pid: u32,
    /// When the lease was first created (unix secs).
    pub started_at_unix_secs: u64,
    /// When the lease was last started/refreshed (unix secs). TTL is
    /// measured from here, so a long-lived agent that keeps calling
    /// `session start` (resume/compact hooks) never expires spuriously.
    pub last_seen_unix_secs: u64,
    /// Seconds after `last_seen_unix_secs` before the lease is expired.
    pub ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_pid: Option<u32>,
}

impl SessionLease {
    /// True when `now` is more than `ttl_secs` past the last refresh.
    fn is_expired_at(&self, now: u64) -> bool {
        now.saturating_sub(self.last_seen_unix_secs) > self.ttl_secs.max(MIN_SESSION_TTL_SECS)
    }

    fn touch(&mut self, now: u64) {
        self.last_seen_unix_secs = now;
    }
}

#[derive(Clone, Debug, Serialize)]
struct SessionStartReport {
    ok: bool,
    action: &'static str,
    session: SessionLease,
    lease_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_started: Option<bool>,
    env: SessionEnv,
    gc_removed: usize,
}

#[derive(Clone, Debug, Serialize)]
struct SessionEnv {
    #[serde(skip_serializing_if = "Option::is_none")]
    hashline_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hashline_socket: Option<String>,
    hashline_session_id: String,
    hashline_workspace: String,
}

#[derive(Clone, Debug, Serialize)]
struct SessionStatusReport {
    /// Live (non-expired) leases, oldest `last_seen` first.
    sessions: Vec<SessionWithPath>,
    /// Leases present on disk but past TTL (removed only by `gc`, and
    /// already being ignored by `status`'s callers that pass-through).
    expired: Vec<SessionWithPath>,
    count: usize,
    expired_count: usize,
    sessions_dir: String,
}

#[derive(Clone, Debug, Serialize)]
struct SessionWithPath {
    path: String,
    #[serde(flatten)]
    session: SessionLease,
}

#[derive(Clone, Debug, Serialize)]
struct SessionReleaseReport {
    ok: bool,
    action: &'static str,
    session_id: String,
    lease_path: String,
}

#[derive(Clone, Debug, Serialize)]
struct SessionGcReport {
    ok: bool,
    removed: Vec<String>,
    removed_count: usize,
    sessions_dir: String,
}

/// Dispatch `hashline session <subcommand>`.
pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SessionCmd,
) -> Result<(), HashlineError> {
    match cmd.command {
        SessionSubcommand::Start(mut c) => {
            if c.stdin {
                let hook = read_hook_input();
                if c.id.is_none() {
                    c.id = hook.session_id;
                }
                if c.workspace.is_none() {
                    c.workspace = hook.cwd;
                }
                // Hook contract: never fail or break the host agent.
                let _ = run_start(ctx, c);
                return Ok(());
            }
            run_start(ctx, c)
        }
        SessionSubcommand::Status(c) => run_status(ctx, c),
        SessionSubcommand::Release(mut c) => {
            if c.stdin {
                if c.id.is_none() {
                    c.id = read_hook_input().session_id;
                }
                let _ = run_release(ctx, c);
                return Ok(());
            }
            run_release(ctx, c)
        }
        SessionSubcommand::Gc(c) => run_gc(ctx, c),
    }
}

/// Fields a coding-agent lifecycle hook passes as JSON on stdin
/// (Claude Code, Codex: `session_id`, `cwd`; Gemini also exports
/// `GEMINI_SESSION_ID`, handled by `resolve_session_id`).
#[derive(Default)]
struct HookInput {
    session_id: Option<String>,
    cwd: Option<String>,
}

/// Parse hook JSON from stdin without ever failing: empty, invalid, or
/// unreadable input yields an empty [`HookInput`]. A bounded read keeps a
/// misbehaving host from making the hook hang or balloon memory.
fn read_hook_input() -> HookInput {
    use std::io::Read;
    let mut buf = String::new();
    let _ = std::io::stdin().take(1 << 20).read_to_string(&mut buf);
    parse_hook_input(&buf)
}

fn parse_hook_input(text: &str) -> HookInput {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return HookInput::default();
    };
    let pick = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    HookInput {
        session_id: pick("session_id"),
        cwd: pick("cwd"),
    }
}

fn run_start<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SessionStartCmd,
) -> Result<(), HashlineError> {
    let now = now_unix_secs();
    // Opportunistic cleanup: every start first reaps expired leases so a
    // machine whose agents all crashed eventually converges back to just
    // the live sessions. Best-effort — a reap failure must not block the
    // new lease.
    let gc_removed = gc_expired_sessions(now).unwrap_or_default().len();

    let id = resolve_session_id(cmd.id.as_deref())?;
    let workspace = resolve_workspace(cmd.workspace.as_deref())?;
    let ttl_secs = cmd.ttl_secs.max(MIN_SESSION_TTL_SECS);
    let lease_path = session_lease_path(&id)?;

    let existing = read_lease(&lease_path).ok();
    let mut lease = existing.clone().unwrap_or(SessionLease {
        id: id.clone(),
        workspace: workspace.clone(),
        pid: std::process::id(),
        started_at_unix_secs: now,
        last_seen_unix_secs: now,
        ttl_secs,
        daemon_url: None,
        daemon_socket: None,
        daemon_pid: None,
    });
    // Refresh: a resume/compact/fork hook re-running `start` with the
    // same id extends the lease instead of minting a second one.
    lease.id = id.clone();
    lease.workspace = workspace.clone();
    lease.pid = std::process::id();
    lease.ttl_secs = ttl_secs;
    lease.touch(now);
    if existing.is_none() {
        lease.started_at_unix_secs = now;
    }

    let mut daemon_started = None;
    match cmd.daemon {
        DaemonMode::Http => {
            let port = cmd.port.unwrap_or(DEFAULT_HTTP_PORT);
            let url = format!("http://127.0.0.1:{port}");
            let started = ensure_http_daemon(&url, port)?;
            lease.daemon_url = Some(url);
            lease.daemon_socket = None;
            daemon_started = Some(started);
        }
        DaemonMode::Socket => {
            let socket = crate::commands::serve::default_daemon_socket();
            let started = ensure_socket_daemon(&socket)?;
            lease.daemon_socket = Some(socket.to_string_lossy().into_owned());
            lease.daemon_url = None;
            daemon_started = Some(started);
        }
        DaemonMode::None => {}
    }

    write_lease(&lease_path, &lease)?;

    let env = SessionEnv {
        hashline_url: lease.daemon_url.clone(),
        hashline_socket: lease.daemon_socket.clone(),
        hashline_session_id: lease.id.clone(),
        hashline_workspace: lease.workspace.clone(),
    };
    let action = if existing.is_some() {
        "refreshed"
    } else {
        "started"
    };
    let report = SessionStartReport {
        ok: true,
        action,
        session: lease,
        lease_path: lease_path.to_string_lossy().into_owned(),
        daemon_started,
        env,
        gc_removed,
    };

    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK session={} action={action} workspace={}",
            report.session.id,
            report.session.workspace
        )?;
        writeln!(ctx.stdout(), "lease={}", report.lease_path)?;
        if let Some(url) = &report.session.daemon_url {
            writeln!(ctx.stdout(), "daemon_url={url}")?;
        }
        if let Some(sock) = &report.session.daemon_socket {
            writeln!(ctx.stdout(), "daemon_socket={sock}")?;
        }
        if let Some(started) = daemon_started {
            writeln!(ctx.stdout(), "daemon_started={started}")?;
        }
        if gc_removed > 0 {
            writeln!(ctx.stdout(), "gc_removed={gc_removed}")?;
        }
        // Shell-friendly exports for harnesses that parse them. Routing
        // to a default daemon is automatic (bd-4knw), so the socket/URL
        // exports are only needed for a non-default endpoint (e.g.
        // `session start --port`); the session/workspace exports let a
        // later hook adopt the same lease.
        writeln!(
            ctx.stdout(),
            "export HASHLINE_SESSION_ID={}",
            shell_escape(&report.env.hashline_session_id)
        )?;
        writeln!(
            ctx.stdout(),
            "export HASHLINE_WORKSPACE={}",
            shell_escape(&report.env.hashline_workspace)
        )?;
        if let Some(url) = &report.env.hashline_url {
            writeln!(ctx.stdout(), "export HASHLINE_URL={}", shell_escape(url))?;
        }
        if let Some(sock) = &report.env.hashline_socket {
            writeln!(
                ctx.stdout(),
                "export HASHLINE_SOCKET={}",
                shell_escape(sock)
            )?;
        }
    }
    Ok(())
}

fn run_status<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SessionStatusCmd,
) -> Result<(), HashlineError> {
    let dir = sessions_dir();
    let now = now_unix_secs();
    let mut live: Vec<SessionWithPath> = Vec::new();
    let mut expired: Vec<SessionWithPath> = Vec::new();
    for lease in list_leases(&dir)? {
        let entry = SessionWithPath {
            path: session_lease_path(&lease.id)
                .map_or_else(|_| String::new(), |p| p.to_string_lossy().into_owned()),
            session: lease,
        };
        if entry.session.is_expired_at(now) {
            expired.push(entry);
        } else {
            live.push(entry);
        }
    }
    live.sort_by_key(|e| e.session.last_seen_unix_secs);
    expired.sort_by_key(|e| e.session.last_seen_unix_secs);

    let report = SessionStatusReport {
        count: live.len(),
        expired_count: expired.len(),
        sessions: live,
        expired,
        sessions_dir: dir.to_string_lossy().into_owned(),
    };

    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK sessions={} expired={} dir={}",
            report.count,
            report.expired_count,
            report.sessions_dir
        )?;
        for entry in &report.sessions {
            writeln!(
                ctx.stdout(),
                "session={} workspace={} pid={} last_seen={} ttl={}",
                entry.session.id,
                entry.session.workspace,
                entry.session.pid,
                entry.session.last_seen_unix_secs,
                entry.session.ttl_secs
            )?;
            if let Some(url) = &entry.session.daemon_url {
                writeln!(ctx.stdout(), "  daemon_url={url}")?;
            }
            if let Some(sock) = &entry.session.daemon_socket {
                writeln!(ctx.stdout(), "  daemon_socket={sock}")?;
            }
        }
        for entry in &report.expired {
            writeln!(
                ctx.stdout(),
                "expired session={} workspace={} last_seen={} ttl={} (run `hashline session gc` to remove)",
                entry.session.id,
                entry.session.workspace,
                entry.session.last_seen_unix_secs,
                entry.session.ttl_secs
            )?;
        }
    }
    Ok(())
}

fn run_release<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SessionReleaseCmd,
) -> Result<(), HashlineError> {
    let id = resolve_session_id(cmd.id.as_deref())?;
    let lease_path = session_lease_path(&id)?;
    // Idempotent: releasing a session that is already gone (double
    // SessionEnd, crash-then-cleanup) is a success, not an error.
    let removed = match fs::remove_file(&lease_path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(HashlineError::Io(e)),
    };
    let report = SessionReleaseReport {
        ok: true,
        action: if removed {
            "released"
        } else {
            "already_released"
        },
        session_id: id,
        lease_path: lease_path.to_string_lossy().into_owned(),
    };
    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK session={} action={}",
            report.session_id,
            report.action
        )?;
    }
    Ok(())
}

fn run_gc<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: SessionGcCmd,
) -> Result<(), HashlineError> {
    let now = now_unix_secs();
    let dir = sessions_dir();
    let removed = gc_expired_sessions(now)?;
    let report = SessionGcReport {
        ok: true,
        removed_count: removed.len(),
        removed,
        sessions_dir: dir.to_string_lossy().into_owned(),
    };
    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        writeln!(
            ctx.stdout(),
            "OK gc_removed={} dir={}",
            report.removed_count,
            report.sessions_dir
        )?;
        for id in &report.removed {
            writeln!(ctx.stdout(), "removed session={id}")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lease storage
// ---------------------------------------------------------------------------

/// Directory holding session leases: `$HASHLINE_SESSION_DIR` when set and
/// non-empty, else `~/.hashline/sessions`, else `<temp>/.hashline/sessions`
/// when no home directory can be found. Lease files are never written
/// inside a target file's directory (same rule as the snapshot store).
pub fn sessions_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(SESSION_DIR_ENV) {
        let dir = dir.trim();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let base = hashline_home_dir().unwrap_or_else(std::env::temp_dir);
    base.join(".hashline").join("sessions")
}

/// Sanitize an arbitrary agent-supplied session id into a safe file-name
/// component: keep `[A-Za-z0-9._-]`, map everything else to `-`, and
/// collapse a leading `.`/`-` run so the result can never be `.`/`..` or a
/// hidden path traversal. An all-punctuation id falls back to `session`.
pub fn sanitize_session_id(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.starts_with('.') || out.starts_with('-') {
        out.remove(0);
    }
    if out.is_empty() {
        out.push_str("session");
    }
    // Bound the component so a pathological hook payload cannot create an
    // over-long file name on filesystems with a 255-byte limit.
    out.truncate(120);
    if out.is_empty() {
        out.push_str("session");
    }
    out
}

/// Resolve the session id for `start`/`release`: explicit `--id` wins,
/// then `HASHLINE_SESSION_ID`, then `GEMINI_SESSION_ID` (Gemini CLI
/// exports it), then a freshly minted `hashline-<pid>-<time>` id. Every
/// branch is sanitized so it is safe as a file name.
fn resolve_session_id(explicit: Option<&str>) -> Result<String, HashlineError> {
    if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(sanitize_session_id(id));
    }
    for var in [SESSION_ID_ENV, "GEMINI_SESSION_ID"] {
        if let Ok(v) = std::env::var(var) {
            let v = v.trim();
            if !v.is_empty() {
                return Ok(sanitize_session_id(v));
            }
        }
    }
    Ok(sanitize_session_id(&format!(
        "hashline-{}-{}",
        std::process::id(),
        now_unix_secs()
    )))
}

/// Resolve the workspace for `session start`: explicit `--workspace`
/// wins, then `HASHLINE_WORKSPACE`, then the current directory. The
/// result is made absolute (best-effort canonicalization) so leases from
/// different spellings of one workspace compare equal.
fn resolve_workspace(explicit: Option<&str>) -> Result<String, HashlineError> {
    let raw = explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(WORKSPACE_ENV)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| ".".to_owned());
    let path = PathBuf::from(&raw);
    let absolute = absolutize(&path);
    Ok(absolute.to_string_lossy().into_owned())
}

fn strip_windows_verbatim_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest.to_string());
        }
    }
    let _ = &p;
    p
}

fn absolutize(path: &Path) -> PathBuf {
    let resolved = if path.is_absolute() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let joined = cwd.join(path);
        fs::canonicalize(&joined).unwrap_or(joined)
    };
    strip_windows_verbatim_prefix(resolved)
}

fn session_lease_path(id: &str) -> Result<PathBuf, HashlineError> {
    let safe = sanitize_session_id(id);
    Ok(sessions_dir().join(format!("{safe}.json")))
}

fn write_lease(path: &Path, lease: &SessionLease) -> Result<(), HashlineError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(lease)?;
    // Write-then-rename so a concurrent `status`/`gc` never observes a
    // half-written lease. The temp name is unique to this process.
    let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
    fs::write(&tmp, json.as_bytes())?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_e) => {
            let _ = fs::remove_file(&tmp);
            // Rename-across / locked destination on Windows: fall back to
            // a direct write rather than failing the hook.
            fs::write(path, json.as_bytes()).map_err(HashlineError::Io)?;
            Ok(())
        }
    }
}

fn read_lease(path: &Path) -> Result<SessionLease, HashlineError> {
    let text = fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(HashlineError::from)
}

/// Every readable lease in `dir` (unreadable/corrupt files are skipped —
/// gc reaps them by name; status never fails on one bad lease).
fn list_leases(dir: &Path) -> Result<Vec<SessionLease>, HashlineError> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(HashlineError::Io(e)),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(lease) = read_lease(&path) {
            out.push(lease);
        }
    }
    Ok(out)
}

/// Remove every expired lease under the sessions dir; returns the ids
/// removed. Corrupt lease files whose embedded id cannot be read are
/// removed too when their file mtime is older than the default TTL —
/// they can never be interpreted as a live session.
fn gc_expired_sessions(now: u64) -> Result<Vec<String>, HashlineError> {
    gc_expired_in(&sessions_dir(), now)
}

fn gc_expired_in(dir: &Path, now: u64) -> Result<Vec<String>, HashlineError> {
    let mut removed: Vec<String> = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => return Err(HashlineError::Io(e)),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match read_lease(&path) {
            Ok(lease) if lease.is_expired_at(now) => {
                if fs::remove_file(&path).is_ok() {
                    removed.push(lease.id);
                }
            }
            Ok(_) => {}
            Err(_) => {
                // Unparseable lease: reap only if the file itself is old
                // enough that no live writer could still be mid-rename.
                let stale = fs::metadata(&path)
                    .ok()
                    .and_then(|md| md.modified().ok())
                    .map(|mtime| {
                        let secs = mtime
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        now.saturating_sub(secs) > DEFAULT_SESSION_TTL_SECS
                    });
                if stale.unwrap_or(false) && fs::remove_file(&path).is_ok() {
                    let stem = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    removed.push(stem);
                }
            }
        }
    }
    Ok(removed)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Single-quote a value for POSIX shell `export` lines. Hooks on Windows
/// typically still parse the `KEY=value` part rather than evaluating, so
/// a deterministic `'…'` quoting with embedded `'` escaped as `'\''` is
/// the safe common denominator.
fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// Shared-daemon ensure (best-effort; never a correctness dependency)
// ---------------------------------------------------------------------------

/// Return `true` when a daemon was spawned by this call. If something
/// already accepts TCP on `port`, the shared daemon is assumed live and
/// nothing is spawned. Spawn failures degrade to `false`: the lease is
/// still written and routing env vars still point at the expected URL,
/// so a later manual `hashline serve` (or the next `session start`)
/// completes the warm-up.
fn ensure_http_daemon(url: &str, port: u16) -> Result<bool, HashlineError> {
    if tcp_reachable(port) {
        return Ok(false);
    }
    let exe = current_exe()?;
    // Detached child: stdin/stdout/stderr to null so the hook never
    // blocks on a daemon inheriting the agent's pipes. `serve --detach`
    // forks on Unix; on Windows the spawn itself backgrounds the process
    // because we do not wait on it.
    let spawned = Command::new(&exe)
        .args(["serve", "--http", &port.to_string(), "--detach"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let child = match spawned {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    let _ = url;
    // Best-effort readiness wait; timeout is not an error (the daemon
    // may just be slow to bind under load).
    let mut waited: u64 = 0;
    while waited < DAEMON_READY_TIMEOUT_SECS * 1000 {
        if tcp_reachable(port) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(DAEMON_READY_POLL_MS));
        waited += DAEMON_READY_POLL_MS;
    }
    // Daemon may still be starting; report started=true only when it
    // answered, else false (honest signal for the hook log).
    let _ = child;
    Ok(false)
}

fn tcp_reachable(port: u16) -> bool {
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

/// Unix-socket variant. On non-Unix platforms there is no socket daemon:
/// report `started=false` with the expected socket path still recorded
/// in the lease so the hook output stays informative.
fn ensure_socket_daemon(socket: &Path) -> Result<bool, HashlineError> {
    #[cfg(unix)]
    {
        if socket.exists() {
            // Something occupies the path; the daemon's own flock
            // arbitration decides liveness. Assume live.
            return Ok(false);
        }
        let exe = current_exe()?;
        let spawned = Command::new(&exe)
            .args(["serve", "--socket", &socket.to_string_lossy(), "--detach"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(_) => {
                let mut waited: u64 = 0;
                while waited < DAEMON_READY_TIMEOUT_SECS * 1000 {
                    if socket.exists() {
                        return Ok(true);
                    }
                    std::thread::sleep(Duration::from_millis(DAEMON_READY_POLL_MS));
                    waited += DAEMON_READY_POLL_MS;
                }
                Ok(false)
            }
            Err(_) => Ok(false),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        Ok(false)
    }
}

fn current_exe() -> Result<PathBuf, HashlineError> {
    std::env::current_exe().map_err(HashlineError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CommandContext, OutputMode};

    /// `HASHLINE_SESSION_DIR` / `HASHLINE_SESSION_ID` are process-global
    /// and tests run in parallel; serialize every test that touches them.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_env<R>(f: impl FnOnce(&tempfile::TempDir) -> R) -> R {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: serialized by ENV_LOCK above.
        unsafe {
            std::env::set_var(SESSION_DIR_ENV, dir.path());
            std::env::remove_var(SESSION_ID_ENV);
            std::env::remove_var("GEMINI_SESSION_ID");
        }
        let out = f(&dir);
        unsafe {
            std::env::remove_var(SESSION_DIR_ENV);
            std::env::remove_var(SESSION_ID_ENV);
        }
        out
    }

    fn run_sub(sub: SessionSubcommand) -> (String, Result<(), HashlineError>) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut ctx = CommandContext::new(&mut out, &mut err, OutputMode::Compact);
        let r = run(&mut ctx, SessionCmd { command: sub });
        (String::from_utf8(out).unwrap(), r)
    }

    fn start(id: &str, ttl: u64) -> SessionStartCmd {
        SessionStartCmd {
            id: Some(id.to_string()),
            workspace: Some(".".into()),
            ttl_secs: ttl,
            daemon: DaemonMode::None,
            port: None,
            json: true,
            stdin: false,
        }
    }

    #[test]
    fn sanitize_blocks_traversal_and_bad_chars() {
        assert_eq!(sanitize_session_id("../../etc/passwd"), "etc-passwd");
        assert_eq!(sanitize_session_id("..."), "session");
        assert_eq!(sanitize_session_id("a b/c\\d"), "a-b-c-d");
        assert_eq!(sanitize_session_id("abc-123_X.y"), "abc-123_X.y");
        assert!(sanitize_session_id(&"x".repeat(500)).len() <= 120);
    }

    #[test]
    fn start_is_idempotent_and_refreshes() {
        with_env(|dir| {
            let (out, r) = run_sub(SessionSubcommand::Start(start("sess-1", 3600)));
            r.unwrap();
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["action"], "started");
            let (out2, r2) = run_sub(SessionSubcommand::Start(start("sess-1", 3600)));
            r2.unwrap();
            let v2: serde_json::Value = serde_json::from_str(out2.trim()).unwrap();
            assert_eq!(v2["action"], "refreshed");
            // Exactly one lease file: resume/compact hooks never duplicate.
            let n = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(n, 1);
            assert_eq!(
                v["session"]["started_at_unix_secs"],
                v2["session"]["started_at_unix_secs"]
            );
        });
    }

    #[test]
    fn release_is_idempotent() {
        with_env(|dir| {
            run_sub(SessionSubcommand::Start(start("sess-r", 3600)))
                .1
                .unwrap();
            let rel = || SessionReleaseCmd {
                id: Some("sess-r".into()),
                json: true,
                stdin: false,
            };
            let (o1, r1) = run_sub(SessionSubcommand::Release(rel()));
            r1.unwrap();
            assert!(o1.contains("\"released\""), "{o1}");
            let (o2, r2) = run_sub(SessionSubcommand::Release(rel()));
            r2.unwrap();
            assert!(o2.contains("already_released"), "{o2}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        });
    }

    #[test]
    fn release_one_session_keeps_the_other() {
        // Shared workspace, isolated session state: A ending must not
        // disturb B.
        with_env(|dir| {
            run_sub(SessionSubcommand::Start(start("A", 3600)))
                .1
                .unwrap();
            run_sub(SessionSubcommand::Start(start("B", 3600)))
                .1
                .unwrap();
            run_sub(SessionSubcommand::Release(SessionReleaseCmd {
                id: Some("A".into()),
                json: true,
                stdin: false,
            }))
            .1
            .unwrap();
            let left = list_leases(dir.path()).unwrap();
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].id, "B");
        });
    }

    #[test]
    fn gc_removes_only_expired_leases() {
        with_env(|dir| {
            run_sub(SessionSubcommand::Start(start("live", 3600)))
                .1
                .unwrap();
            // Forge an expired lease directly on disk.
            let mut old = read_lease(&session_lease_path("live").unwrap()).unwrap();
            old.id = "dead".into();
            old.ttl_secs = MIN_SESSION_TTL_SECS;
            old.last_seen_unix_secs = now_unix_secs() - 10_000;
            write_lease(&session_lease_path("dead").unwrap(), &old).unwrap();

            let removed = gc_expired_in(dir.path(), now_unix_secs()).unwrap();
            assert_eq!(removed, vec!["dead".to_string()]);
            let ids: Vec<String> = list_leases(dir.path())
                .unwrap()
                .into_iter()
                .map(|l| l.id)
                .collect();
            assert_eq!(ids, vec!["live".to_string()]);
        });
    }

    #[test]
    fn status_separates_live_from_expired() {
        with_env(|_dir| {
            run_sub(SessionSubcommand::Start(start("live", 3600)))
                .1
                .unwrap();
            let mut old = read_lease(&session_lease_path("live").unwrap()).unwrap();
            old.id = "stale".into();
            old.ttl_secs = MIN_SESSION_TTL_SECS;
            old.last_seen_unix_secs = now_unix_secs() - 10_000;
            write_lease(&session_lease_path("stale").unwrap(), &old).unwrap();
            let (out, r) = run_sub(SessionSubcommand::Status(SessionStatusCmd { json: true }));
            r.unwrap();
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["count"], 1);
            assert_eq!(v["expired_count"], 1);
        });
    }

    #[test]
    fn id_falls_back_to_env_then_minted() {
        with_env(|_dir| {
            unsafe {
                std::env::set_var(SESSION_ID_ENV, "from-env");
            }
            assert_eq!(resolve_session_id(None).unwrap(), "from-env");
            assert_eq!(resolve_session_id(Some("explicit")).unwrap(), "explicit");
            unsafe {
                std::env::remove_var(SESSION_ID_ENV);
            }
            assert!(resolve_session_id(None).unwrap().starts_with("hashline-"));
        });
    }

    #[test]
    fn ttl_is_clamped_to_minimum() {
        with_env(|_dir| {
            let (out, r) = run_sub(SessionSubcommand::Start(start("clamp", 0)));
            r.unwrap();
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["session"]["ttl_secs"], MIN_SESSION_TTL_SECS);
        });
    }

    #[test]
    fn corrupt_lease_does_not_break_status_or_start() {
        with_env(|dir| {
            std::fs::write(dir.path().join("junk.json"), b"{not json").unwrap();
            run_sub(SessionSubcommand::Start(start("ok", 3600)))
                .1
                .unwrap();
            let (_, r) = run_sub(SessionSubcommand::Status(SessionStatusCmd { json: true }));
            r.unwrap();
        });
    }

    #[test]
    fn hook_json_parses_known_fields() {
        let h = parse_hook_input(
            r#"{"session_id":"abc","cwd":"C:/w","hook_event_name":"SessionStart"}"#,
        );
        assert_eq!(h.session_id.as_deref(), Some("abc"));
        assert_eq!(h.cwd.as_deref(), Some("C:/w"));
        let empty = parse_hook_input("not json");
        assert!(empty.session_id.is_none() && empty.cwd.is_none());
    }
}
