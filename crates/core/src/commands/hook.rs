//! `hashline hook detect|install|uninstall|status` — Hook Manager.
//!
//! Detects installed coding agents and installs hashline's managed hooks
//! (SessionStart/SessionEnd lease registration + UserPromptSubmit/
//! BeforeAgent instruction injection) into their native config files.
//! Only agents with a native official injection hook are targeted:
//! Claude Code, Codex CLI, Gemini CLI, Factory Droid, Devin CLI. Others
//! (Cursor, Windsurf) are reported as unsupported and skipped — no workarounds.
//!
//! Install is idempotent and surgical: existing user config is preserved
//! (JSON via parse/modify, Codex TOML via marker sections). Uninstall
//! removes only hashline-managed entries, never user entries. A small
//! registry (`~/.hashline/hooks.json`, override via `home`) records what
//! was installed where so uninstall never guesses.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli::{
    HookCmd, HookDetectCmd, HookInstallCmd, HookStatusCmd, HookSubcommand, HookUninstallCmd,
};
use crate::config::hashline_home_dir;
use crate::context::CommandContext;
use crate::error::HashlineError;

/// Marker identity for hashline-managed entries (exact command match).
pub const MANAGED_COMMAND: &str = "hashline session start --stdin";
/// Codex config section markers.
pub const CODEX_SECTION: &str = "[hooks.state.'hashline::session-start']";
pub const CODEX_SECTION_END: &str = "[hooks.state.'hashline::session-end']";
pub const CODEX_SECTION_PROMPT: &str = "[hooks.state.'hashline::user-prompt-submit']";

const MARKER_START: &str = ">>> HASHLINE MANAGED HOOK >>>";
const MARKER_END: &str = "<<< HASHLINE MANAGED HOOK <<<";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentKind {
    ClaudeCode,
    Codex,
    Gemini,
    Droid,
    Devin,
    Unsupported,
}

impl AgentKind {
    pub fn name(self) -> &'static str {
        match self {
            AgentKind::ClaudeCode => "claude-code",
            AgentKind::Codex => "codex",
            AgentKind::Gemini => "gemini",
            AgentKind::Droid => "droid",
            AgentKind::Devin => "devin",
            AgentKind::Unsupported => "unsupported",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectedAgent {
    pub agent: String,
    pub kind: AgentKind,
    pub supported: bool,
    pub config_path: String,
    pub present: bool,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct HookRegistry {
    #[serde(default)]
    entries: Vec<RegistryEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RegistryEntry {
    agent: String,
    config_path: String,
    kind: String,
}

#[derive(Clone, Debug, Serialize)]
struct HookReport {
    ok: bool,
    action: &'static str,
    agents: Vec<DetectedAgent>,
    results: Vec<HookResult>,
}

#[derive(Clone, Debug, Serialize)]
struct HookResult {
    agent: String,
    config_path: String,
    status: String,
}

pub fn run<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: HookCmd,
) -> Result<(), HashlineError> {
    match cmd.command {
        HookSubcommand::Detect(c) => run_detect(ctx, c),
        HookSubcommand::Install(c) => run_install(ctx, c),
        HookSubcommand::Uninstall(c) => run_uninstall(ctx, c),
        HookSubcommand::Status(c) => run_status(ctx, c),
    }
}

fn run_detect<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: HookDetectCmd,
) -> Result<(), HashlineError> {
    let home = hashline_home_dir().unwrap_or_else(std::env::temp_dir);
    let agents = detect_agents(&home);
    let report = HookReport {
        ok: true,
        action: "detect",
        agents,
        results: Vec::new(),
    };
    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        for a in &report.agents {
            writeln!(
                ctx.stdout(),
                "{} supported={} present={} config={} reason={}",
                a.agent,
                a.supported,
                a.present,
                a.config_path,
                a.reason
            )?;
        }
    }
    Ok(())
}

fn run_install<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: HookInstallCmd,
) -> Result<(), HashlineError> {
    let home = cmd
        .home
        .clone()
        .unwrap_or_else(|| hashline_home_dir().unwrap_or_else(std::env::temp_dir));
    let agents = detect_agents(&home);
    let mut results = Vec::new();
    let mut registry = load_registry(&home);

    for agent in &agents {
        if let Some(want) = cmd.agent.as_deref() {
            if !agent.agent.eq_ignore_ascii_case(want) {
                continue;
            }
        }
        if !agent.supported {
            results.push(HookResult {
                agent: agent.agent.clone(),
                config_path: agent.config_path.clone(),
                status: "skipped-unsupported".into(),
            });
            continue;
        }
        if !agent.present {
            results.push(HookResult {
                agent: agent.agent.clone(),
                config_path: agent.config_path.clone(),
                status: "skipped-not-present".into(),
            });
            continue;
        }
        let status = match install_for(agent) {
            Ok(s) => s,
            Err(e) => {
                results.push(HookResult {
                    agent: agent.agent.clone(),
                    config_path: agent.config_path.clone(),
                    status: format!("error: {e}"),
                });
                continue;
            }
        };
        // Track in registry (dedupe by agent+path).
        registry
            .entries
            .retain(|e| !(e.agent == agent.agent && e.config_path == agent.config_path));
        registry.entries.push(RegistryEntry {
            agent: agent.agent.clone(),
            config_path: agent.config_path.clone(),
            kind: format!("{:?}", agent.kind).to_ascii_lowercase(),
        });
        results.push(HookResult {
            agent: agent.agent.clone(),
            config_path: agent.config_path.clone(),
            status,
        });
    }
    save_registry(&home, &registry)?;

    let report = HookReport {
        ok: true,
        action: "install",
        agents,
        results,
    };
    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        for r in &report.results {
            writeln!(
                ctx.stdout(),
                "agent={} status={} config={}",
                r.agent,
                r.status,
                r.config_path
            )?;
        }
    }
    Ok(())
}

fn run_uninstall<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: HookUninstallCmd,
) -> Result<(), HashlineError> {
    let home = cmd
        .home
        .clone()
        .unwrap_or_else(|| hashline_home_dir().unwrap_or_else(std::env::temp_dir));
    let agents = detect_agents(&home);
    let mut results = Vec::new();
    let mut registry = load_registry(&home);
    for agent in &agents {
        if let Some(want) = cmd.agent.as_deref() {
            if !agent.agent.eq_ignore_ascii_case(want) {
                continue;
            }
        }
        if !agent.supported || !agent.present {
            results.push(HookResult {
                agent: agent.agent.clone(),
                config_path: agent.config_path.clone(),
                status: "skipped".into(),
            });
            continue;
        }
        let status = match uninstall_for(agent) {
            Ok(s) => s,
            Err(e) => {
                results.push(HookResult {
                    agent: agent.agent.clone(),
                    config_path: agent.config_path.clone(),
                    status: format!("error: {e}"),
                });
                continue;
            }
        };
        if status == "uninstalled" || status == "unchanged" {
            registry
                .entries
                .retain(|e| !(e.agent == agent.agent && e.config_path == agent.config_path));
        }
        results.push(HookResult {
            agent: agent.agent.clone(),
            config_path: agent.config_path.clone(),
            status,
        });
    }
    save_registry(&home, &registry)?;
    let report = HookReport {
        ok: true,
        action: "uninstall",
        agents,
        results,
    };
    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        for r in &report.results {
            writeln!(
                ctx.stdout(),
                "agent={} status={} config={}",
                r.agent,
                r.status,
                r.config_path
            )?;
        }
    }
    Ok(())
}

fn run_status<W: Write, E: Write>(
    ctx: &mut CommandContext<'_, W, E>,
    cmd: HookStatusCmd,
) -> Result<(), HashlineError> {
    let home = cmd
        .home
        .clone()
        .unwrap_or_else(|| hashline_home_dir().unwrap_or_else(std::env::temp_dir));
    let agents = detect_agents(&home);
    let mut results = Vec::new();
    for agent in &agents {
        let status = if !agent.supported {
            "unsupported"
        } else if !agent.present {
            "not-present"
        } else if is_installed(agent) {
            "installed"
        } else {
            "not-installed"
        };
        results.push(HookResult {
            agent: agent.agent.clone(),
            config_path: agent.config_path.clone(),
            status: status.into(),
        });
    }
    let report = HookReport {
        ok: true,
        action: "status",
        agents,
        results,
    };
    if cmd.json {
        writeln!(ctx.stdout(), "{}", serde_json::to_string(&report)?)?;
    } else {
        for r in &report.results {
            writeln!(
                ctx.stdout(),
                "agent={} status={} config={}",
                r.agent,
                r.status,
                r.config_path
            )?;
        }
    }
    Ok(())
}

fn config_dir(home: &Path, name: &str) -> PathBuf {
    home.join(name)
}

/// Detect the five supported agents under `home` plus unsupported ones
/// (reported, never installed). Droid/Devin configs:
/// `~/.factory/hooks.json` (unwrapped event map) and
/// `%APPDATA%\devin\config.json` on Windows / `~/.config/devin/config.json`
/// elsewhere (wrapped under `hooks`), both Claude-shaped
/// (`{matcher?, hooks:[{type,command}]}`).
pub fn detect_agents(home: &Path) -> Vec<DetectedAgent> {
    let mut out = Vec::new();
    // Claude Code: ~/.claude/settings.json (or ~/.claude.json exists)
    let claude_dir = config_dir(home, ".claude");
    let claude_cfg = claude_dir.join("settings.json");
    out.push(DetectedAgent {
        agent: "claude-code".into(),
        kind: AgentKind::ClaudeCode,
        supported: true,
        config_path: claude_cfg.to_string_lossy().into_owned(),
        present: claude_dir.exists() || home.join(".claude.json").exists(),
        reason: "native SessionStart/SessionEnd + UserPromptSubmit".into(),
    });
    // Codex: ~/.codex/hooks.json if present else config.toml hooks section
    let codex_dir = config_dir(home, ".codex");
    let codex_hooks = codex_dir.join("hooks.json");
    let codex_cfg_path = if codex_hooks.exists() {
        codex_hooks.clone()
    } else {
        codex_dir.join("config.toml")
    };
    out.push(DetectedAgent {
        agent: "codex".into(),
        kind: AgentKind::Codex,
        supported: true,
        config_path: codex_cfg_path.to_string_lossy().into_owned(),
        present: codex_dir.exists(),
        reason: "native SessionStart/SessionEnd + UserPromptSubmit".into(),
    });
    // Gemini: ~/.gemini/settings.json
    let gemini_dir = config_dir(home, ".gemini");
    out.push(DetectedAgent {
        agent: "gemini".into(),
        kind: AgentKind::Gemini,
        supported: true,
        config_path: gemini_dir
            .join("settings.json")
            .to_string_lossy()
            .into_owned(),
        present: gemini_dir.exists(),
        reason: "native SessionStart/SessionEnd + BeforeAgent".into(),
    });
    // Factory Droid: ~/.factory/hooks.json (unwrapped event map)
    let factory_dir = config_dir(home, ".factory");
    out.push(DetectedAgent {
        agent: "droid".into(),
        kind: AgentKind::Droid,
        supported: true,
        config_path: factory_dir
            .join("hooks.json")
            .to_string_lossy()
            .into_owned(),
        present: factory_dir.exists(),
        reason: "native SessionStart/SessionEnd + UserPromptSubmit".into(),
    });
    // Devin CLI: %APPDATA%/devin/config.json (Windows) or ~/.config/devin/config.json
    let devin_dir = devin_config_dir(home);
    out.push(DetectedAgent {
        agent: "devin".into(),
        kind: AgentKind::Devin,
        supported: true,
        config_path: devin_dir.join("config.json").to_string_lossy().into_owned(),
        present: devin_dir.exists(),
        reason: "native SessionStart/SessionEnd + UserPromptSubmit".into(),
    });
    // Unsupported (reported only)
    for (name, dir) in [("cursor", ".cursor"), ("windsurf", ".codeium")] {
        let d = config_dir(home, dir);
        if d.exists() {
            out.push(DetectedAgent {
                agent: name.into(),
                kind: AgentKind::Unsupported,
                supported: false,
                config_path: d.to_string_lossy().into_owned(),
                present: true,
                reason: "no official injection hook via shell command — skipped".into(),
            });
        }
    }
    out
}

/// Devin user-config directory under the detection `home`: `AppData/Roaming/devin`
/// on Windows (where `%APPDATA%` is `<home>/AppData/Roaming`), else `.config/devin`.
fn devin_config_dir(home: &Path) -> PathBuf {
    if cfg!(windows) {
        home.join("AppData").join("Roaming").join("devin")
    } else {
        home.join(".config").join("devin")
    }
}

fn is_installed(agent: &DetectedAgent) -> bool {
    let path = Path::new(&agent.config_path);
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.contains(MANAGED_COMMAND)
        || text.contains("hashline session release --stdin")
        || text.contains("hashline agent-instructions")
}

fn install_for(agent: &DetectedAgent) -> Result<String, HashlineError> {
    match agent.kind {
        AgentKind::ClaudeCode | AgentKind::Gemini | AgentKind::Devin => install_json(agent),
        AgentKind::Droid => install_droid(agent),
        AgentKind::Codex => install_codex(agent),
        AgentKind::Unsupported => Ok("skipped-unsupported".into()),
    }
}

fn uninstall_for(agent: &DetectedAgent) -> Result<String, HashlineError> {
    match agent.kind {
        AgentKind::ClaudeCode | AgentKind::Gemini | AgentKind::Devin => uninstall_json(agent),
        AgentKind::Droid => uninstall_droid(agent),
        AgentKind::Codex => uninstall_codex(agent),
        AgentKind::Unsupported => Ok("skipped-unsupported".into()),
    }
}

// ---------------------------------------------------------------------------
// JSON agents (Claude settings.json, Gemini settings.json)
// ---------------------------------------------------------------------------

fn managed_hook_entry(command: &str) -> serde_json::Value {
    serde_json::json!({
        "hooks": [{ "type": "command", "command": command }]
    })
}

fn install_json(agent: &DetectedAgent) -> Result<String, HashlineError> {
    let path = Path::new(&agent.config_path);
    let mut root: serde_json::Value = if path.exists() {
        let text = std::fs::read_to_string(path)?;
        if text.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&text).map_err(HashlineError::from)?
        }
    } else {
        serde_json::json!({})
    };
    if !root.is_object() {
        return Err(HashlineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing to modify {}: top-level JSON is not an object (fix the file or remove it first)",
                path.display()
            ),
        )));
    }
    let hooks = root
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        return Err(HashlineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing to modify {}: `hooks` is not an object (fix the file or remove the key first)",
                path.display()
            ),
        )));
    }
    let hooks_obj = hooks.as_object_mut().unwrap();

    let session_cmd = "hashline session start --stdin";
    let release_cmd = "hashline session release --stdin";
    let prompt_cmd = if matches!(agent.kind, AgentKind::Gemini) {
        "hashline agent-instructions --format gemini"
    } else if matches!(agent.kind, AgentKind::Devin) {
        "hashline agent-instructions --format droid"
    } else {
        "hashline agent-instructions --format claude"
    };
    let prompt_event = if matches!(agent.kind, AgentKind::Gemini) {
        "BeforeAgent"
    } else {
        "UserPromptSubmit"
    };

    let mut changed = false;
    for (event, cmd) in [
        ("SessionStart", session_cmd),
        ("SessionEnd", release_cmd),
        (prompt_event, prompt_cmd),
    ] {
        let arr = hooks_obj
            .entry(event.to_string())
            .or_insert_with(|| serde_json::json!([]));
        if !arr.is_array() {
            return Err(HashlineError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "refusing to modify {}: `hooks.{event}` is not an array (fix the file first)",
                    path.display()
                ),
            )));
        }
        let arr = arr.as_array_mut().unwrap();
        let has = arr.iter().any(|entry| {
            entry
                .get("hooks")
                .and_then(|h| h.as_array())
                .map(|hs| {
                    hs.iter()
                        .any(|h| h.get("command").and_then(|c| c.as_str()) == Some(cmd))
                })
                .unwrap_or(false)
        });
        if !has {
            arr.push(managed_hook_entry(cmd));
            changed = true;
        }
    }
    if !changed {
        return Ok("unchanged".into());
    }
    write_json(path, &root)?;
    Ok("installed".into())
}

fn uninstall_json(agent: &DetectedAgent) -> Result<String, HashlineError> {
    let path = Path::new(&agent.config_path);
    if !path.exists() {
        return Ok("not-present".into());
    }
    let text = std::fs::read_to_string(path)?;
    let mut root: serde_json::Value = serde_json::from_str(&text).map_err(HashlineError::from)?;
    let Some(hooks) = root.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
        return Ok("unchanged".into());
    };
    let managed = [
        "hashline session start --stdin",
        "hashline session release --stdin",
        "hashline agent-instructions --format claude",
        "hashline agent-instructions --format gemini",
        "hashline agent-instructions --format droid",
    ];
    let mut changed = false;
    for event in [
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "BeforeAgent",
    ] {
        if let Some(arr) = hooks.get_mut(event).and_then(|a| a.as_array_mut()) {
            let before = arr.len();
            // CRITICAL safety: filter sub-hooks, never drop the whole entry —
            // a user may group their own command hooks in the same entry.
            arr.retain_mut(
                |entry| match entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    Some(hs) => {
                        let before_hs = hs.len();
                        hs.retain(|h| {
                            let cmd = h.get("command").and_then(|c| c.as_str());
                            !cmd.is_some_and(|c| managed.contains(&c))
                        });
                        if hs.len() != before_hs {
                            changed = true;
                        }
                        !hs.is_empty()
                    }
                    None => true,
                },
            );
            if arr.len() != before {
                changed = true;
            }
        }
    }
    if hooks.is_empty() {
        root.as_object_mut().map(|o| o.remove("hooks"));
    }
    if !changed {
        return Ok("unchanged".into());
    }
    write_json(path, &root)?;
    Ok("uninstalled".into())
}

// ---------------------------------------------------------------------------
// Factory Droid (`~/.factory/hooks.json`, UNWRAPPED event map — no `hooks` key)
// ---------------------------------------------------------------------------

fn install_droid(agent: &DetectedAgent) -> Result<String, HashlineError> {
    let path = Path::new(&agent.config_path);
    let mut root: serde_json::Value = if path.exists() {
        let text = std::fs::read_to_string(path)?;
        if text.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&text).map_err(HashlineError::from)?
        }
    } else {
        serde_json::json!({})
    };
    if !root.is_object() {
        return Err(HashlineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "refusing to modify {}: top-level JSON is not an object (fix the file or remove it first)",
                path.display()
            ),
        )));
    }
    let hooks_obj = root.as_object_mut().unwrap();
    let mut changed = false;
    for (event, cmd) in [
        ("SessionStart", "hashline session start --stdin"),
        ("SessionEnd", "hashline session release --stdin"),
        (
            "UserPromptSubmit",
            "hashline agent-instructions --format droid",
        ),
    ] {
        let arr = hooks_obj
            .entry(event.to_string())
            .or_insert_with(|| serde_json::json!([]));
        if !arr.is_array() {
            return Err(HashlineError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "refusing to modify {}: `{event}` is not an array (fix the file first)",
                    path.display()
                ),
            )));
        }
        let arr = arr.as_array_mut().unwrap();
        let has = arr.iter().any(|entry| {
            entry
                .get("hooks")
                .and_then(|h| h.as_array())
                .map(|hs| {
                    hs.iter()
                        .any(|h| h.get("command").and_then(|c| c.as_str()) == Some(cmd))
                })
                .unwrap_or(false)
        });
        if !has {
            arr.push(managed_hook_entry(cmd));
            changed = true;
        }
    }
    if !changed {
        return Ok("unchanged".into());
    }
    write_json(path, &root)?;
    Ok("installed".into())
}

fn uninstall_droid(agent: &DetectedAgent) -> Result<String, HashlineError> {
    let path = Path::new(&agent.config_path);
    if !path.exists() {
        return Ok("not-present".into());
    }
    let text = std::fs::read_to_string(path)?;
    let mut root: serde_json::Value = serde_json::from_str(&text).map_err(HashlineError::from)?;
    let Some(hooks) = root.as_object_mut() else {
        return Ok("unchanged".into());
    };
    let managed = [
        "hashline session start --stdin",
        "hashline session release --stdin",
        "hashline agent-instructions --format claude",
        "hashline agent-instructions --format gemini",
        "hashline agent-instructions --format droid",
    ];
    let mut changed = false;
    for event in [
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "BeforeAgent",
    ] {
        if let Some(arr) = hooks.get_mut(event).and_then(|a| a.as_array_mut()) {
            let before = arr.len();
            arr.retain_mut(
                |entry| match entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    Some(hs) => {
                        hs.retain(|h| {
                            let cmd = h.get("command").and_then(|c| c.as_str());
                            !cmd.is_some_and(|c| managed.contains(&c))
                        });
                        !hs.is_empty()
                    }
                    None => true,
                },
            );
            if arr.len() != before {
                changed = true;
            }
            if arr.is_empty() {
                hooks.remove(event);
            }
        }
    }
    if !changed {
        return Ok("unchanged".into());
    }
    write_json(path, &root)?;
    Ok("uninstalled".into())
}

fn write_json(path: &Path, value: &serde_json::Value) -> Result<(), HashlineError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(path, format!("{text}\n"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Codex (hooks.json preferred; TOML marker sections fallback)
// ---------------------------------------------------------------------------

fn install_codex(agent: &DetectedAgent) -> Result<String, HashlineError> {
    let path = Path::new(&agent.config_path);
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        // Reuse JSON logic (hooks.json has same shape).
        let fake = DetectedAgent {
            kind: AgentKind::ClaudeCode,
            ..agent.clone()
        };
        return install_json(&fake);
    }
    // TOML: append marker sections if absent.
    let existing = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    if existing.contains(CODEX_SECTION) {
        return Ok("unchanged".into());
    }
    let block = format!(
        "\n# {MARKER_START}\n{CODEX_SECTION}\ncommand = \"hashline session start --stdin\"\n{CODEX_SECTION_END}\ncommand = \"hashline session release --stdin\"\n{CODEX_SECTION_PROMPT}\ncommand = \"hashline agent-instructions --format claude\"\n# {MARKER_END}\n"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{existing}{block}"))?;
    Ok("installed".into())
}

fn uninstall_codex(agent: &DetectedAgent) -> Result<String, HashlineError> {
    let path = Path::new(&agent.config_path);
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        let fake = DetectedAgent {
            kind: AgentKind::ClaudeCode,
            ..agent.clone()
        };
        return uninstall_json(&fake);
    }
    if !path.exists() {
        return Ok("not-present".into());
    }
    let text = std::fs::read_to_string(path)?;
    if !text.contains(MARKER_START) {
        return Ok("unchanged".into());
    }
    let mut out: Vec<String> = Vec::new();
    let mut skipping = false;
    for line in text.lines() {
        if line.contains(MARKER_START) {
            skipping = true;
            continue;
        }
        if line.contains(MARKER_END) {
            skipping = false;
            continue;
        }
        if !skipping {
            out.push(line.to_string());
        }
    }
    std::fs::write(path, out.join("\n"))?;
    Ok("uninstalled".into())
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Registry path is anchored under the *detection* `home` (the same
/// directory `detect_agents`/install/uninstall use), never the real
/// `hashline_home_dir()` — otherwise a test or an operator-supplied
/// `--home` would leak entries into the real user's
/// `~/.hashline/hooks.json` instead of the sandboxed location it asked
/// for (bd-hook-registry-home-leak).
fn registry_path(home: &Path) -> PathBuf {
    home.join(".hashline").join("hooks.json")
}

fn load_registry(home: &Path) -> HookRegistry {
    let path = registry_path(home);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HookRegistry::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_registry(home: &Path, registry: &HookRegistry) -> Result<(), HashlineError> {
    let path = registry_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(registry)?;
    std::fs::write(&path, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_home() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        (dir, home)
    }

    #[test]
    fn detect_marks_unsupported_without_installing() {
        let (_d, home) = tmp_home();
        let agents = detect_agents(&home);
        let cursor = agents.iter().find(|a| a.agent == "cursor").unwrap();
        assert!(!cursor.supported);
        let claude = agents.iter().find(|a| a.agent == "claude-code").unwrap();
        assert!(claude.supported && claude.present);
    }

    #[test]
    fn install_is_idempotent_and_preserves_user_hooks() {
        let (_d, home) = tmp_home();
        let cfg = home.join(".claude/settings.json");
        std::fs::write(
            &cfg,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo mine"}]}]}}"#,
        )
        .unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "claude-code")
            .unwrap();
        assert_eq!(install_for(&agent).unwrap(), "installed");
        assert_eq!(install_for(&agent).unwrap(), "unchanged");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("echo mine"), "user hook preserved:\n{text}");
        assert!(text.contains("hashline session start --stdin"));
        assert!(text.contains("UserPromptSubmit"));
        // Exactly one managed SessionStart entry despite double install.
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let n = v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| {
                serde_json::to_string(e)
                    .unwrap()
                    .contains("hashline session start")
            })
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn uninstall_removes_only_managed_entries() {
        let (_d, home) = tmp_home();
        let cfg = home.join(".claude/settings.json");
        std::fs::write(&cfg, "{}").unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "claude-code")
            .unwrap();
        install_for(&agent).unwrap();
        // User adds their own hook afterwards.
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        v["hooks"]["SessionStart"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"hooks":[{"type":"command","command":"echo keep"}]}));
        std::fs::write(&cfg, serde_json::to_string_pretty(&v).unwrap()).unwrap();

        assert_eq!(uninstall_for(&agent).unwrap(), "uninstalled");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            text.contains("echo keep"),
            "user entry must survive:\n{text}"
        );
        assert!(!text.contains("hashline session start --stdin"));
        assert!(!text.contains("agent-instructions"));
    }

    #[test]
    fn codex_toml_install_and_uninstall_by_marker() {
        let (_d, home) = tmp_home();
        let cfg = home.join(".codex/config.toml");
        std::fs::write(&cfg, "[user]\nkeep = true\n").unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "codex")
            .unwrap();
        assert_eq!(install_for(&agent).unwrap(), "installed");
        assert_eq!(install_for(&agent).unwrap(), "unchanged");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            text.contains("keep = true"),
            "user config preserved:\n{text}"
        );
        assert!(text.contains(CODEX_SECTION));
        assert_eq!(uninstall_for(&agent).unwrap(), "uninstalled");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("keep = true"));
        assert!(!text.contains(CODEX_SECTION));
    }

    #[test]
    fn gemini_install_uses_before_agent() {
        let (_d, home) = tmp_home();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "gemini")
            .unwrap();
        install_for(&agent).unwrap();
        let text = std::fs::read_to_string(&agent.config_path).unwrap();
        assert!(text.contains("BeforeAgent"), "{text}");
        assert!(
            text.contains("agent-instructions --format gemini"),
            "{text}"
        );
    }

    fn tmp_home_droid_devin() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".factory")).unwrap();
        std::fs::create_dir_all(devin_config_dir(&home)).unwrap();
        (dir, home)
    }

    #[test]
    fn droid_install_unwrapped_idempotent_and_uninstall_surgical() {
        let (_d, home) = tmp_home_droid_devin();
        let cfg = home.join(".factory/hooks.json");
        std::fs::write(
            &cfg,
            r#"{"SessionStart":[{"hooks":[{"type":"command","command":"echo mine"}]}]}"#,
        )
        .unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "droid")
            .unwrap();
        assert!(agent.supported && agent.present);
        assert_eq!(install_for(&agent).unwrap(), "installed");
        assert_eq!(install_for(&agent).unwrap(), "unchanged");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("echo mine"), "user hook preserved:\n{text}");
        assert!(text.contains("agent-instructions --format droid"), "{text}");
        assert_eq!(uninstall_for(&agent).unwrap(), "uninstalled");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            text.contains("echo mine"),
            "user hook must survive:\n{text}"
        );
        assert!(!text.contains("hashline session start --stdin"), "{text}");
    }

    #[test]
    fn devin_install_wrapped_under_hooks_key() {
        let (_d, home) = tmp_home_droid_devin();
        let cfg = devin_config_dir(&home).join("config.json");
        std::fs::write(&cfg, r#"{"theme":"dark"}"#).unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "devin")
            .unwrap();
        assert!(agent.supported && agent.present);
        assert_eq!(install_for(&agent).unwrap(), "installed");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            text.contains("\"theme\": \"dark\""),
            "user key preserved:\n{text}"
        );
        assert!(text.contains("agent-instructions --format droid"), "{text}");
        assert_eq!(uninstall_for(&agent).unwrap(), "uninstalled");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(!text.contains("hashline session start --stdin"), "{text}");
        assert!(text.contains("\"theme\": \"dark\""), "{text}");
    }

    #[test]
    fn uninstall_preserves_coresident_user_hook_in_same_entry() {
        let (_d, home) = tmp_home();
        let cfg = home.join(".claude/settings.json");
        std::fs::write(
            &cfg,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo mine"},{"type":"command","command":"hashline session start --stdin"}]}]}}"#,
        )
        .unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "claude-code")
            .unwrap();
        assert_eq!(uninstall_for(&agent).unwrap(), "uninstalled");
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            text.contains("echo mine"),
            "co-resident user hook must survive:\n{text}"
        );
        assert!(!text.contains("hashline session start --stdin"), "{text}");
    }

    #[test]
    fn install_refuses_wrong_typed_hooks_value() {
        let (_d, home) = tmp_home();
        let cfg = home.join(".claude/settings.json");
        std::fs::write(&cfg, r#"{"hooks":"user-string-not-object"}"#).unwrap();
        let agent = detect_agents(&home)
            .into_iter()
            .find(|a| a.agent == "claude-code")
            .unwrap();
        assert!(
            install_for(&agent).is_err(),
            "must refuse to clobber user value"
        );
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(text, r#"{"hooks":"user-string-not-object"}"#);
    }
}
