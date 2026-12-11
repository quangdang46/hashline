# hashline

<div align="center">
  <img src="hashline_illustration.webp" alt="hashline — Hash-anchored file editing for AI coding agents">
</div>

<div align="center">

![Release](https://img.shields.io/github/v/release/quangdang46/hashline?logo=github&label=release)
![CI](https://img.shields.io/github/actions/workflow/status/quangdang46/hashline/ci.yml?branch=main&logo=github&label=CI)
![License](https://img.shields.io/badge/License-MIT-green.svg)
![Rust](https://img.shields.io/badge/Rust-1.85+-blue?logo=rust)

</div>

**Hash-anchored file editing for Claude Code, AI coding agents, and patch-safe automation.**  
Every line gets a stable xxh32 hash (`42:a3f9`). Patch by anchor, not by fragile text match. Stale reads are caught and rejected before they corrupt your work.

<div align="center">

```bash
curl -fsSL "https://raw.githubusercontent.com/quangdang46/hashline/main/install.sh?$(date +%s)" | bash
```

</div>

---

## 🤖 Agent Quickstart (MCP / Robot Mode)

hashline ships an 8-tool MCP server (plus file resources, prompts, cancellation, progress, and roots) that works with Claude Code, Codex, Cursor, Windsurf, Gemini CLI, and OpenCode. The installer auto-configures it.

```bash
# MCP stdio server (auto-wired by installer)
hashline mcp

# Read a file with hashes — agents copy anchors, not lines
hashline read src/auth.js

# Patch by anchor — survives nearby edits (compact output)
hashline patch src/auth.js 'SWAP 2:b2c4:
+  const decoded = jwt.verify(token, env.SECRET)'
# OK src/auth.js#7f2a edits=1 changed=1
# ~2:f9a1|  const decoded = jwt.verify(token, env.SECRET)

# Dry-run before applying
hashline patch src/auth.js 'DEL 3' --dry-run
```

**Prompts, cancellation, progress** — `prompts/list` + `prompts/get` offer three agent prompts (`edit-with-anchors`, `multi-file-edit`, `find-and-patch`) that walk through read → patch with `N:hhhh` anchors. A client can cancel a request with a `notifications/cancelled` notification; a request cancelled before it starts answers `-32800` without executing, and a streaming patch or large read cancelled mid-flight aborts with `-32800` (the patch write is atomic, so a cancelled patch leaves the file unchanged — the load+hash pass, the normal patch apply path, `search`, and `verify` are not interruptible mid-flight). Supplying a `progressToken` in a request's `params._meta` makes long reads and streaming patches emit `notifications/progress` every 4096 lines; no token means no progress, and progress is not available over HTTP. **Roots** — when the client declares the `roots` capability in `initialize`, the server asks for the workspace roots (`roots/list`, lazily at the first `resources/list`) and `resources/list` only advertises files under a known root; a `notifications/roots/list_changed` notification makes the next `resources/list` re-ask. Roots are advisory, not access control: tools and `resources/read` are not restricted by roots, and roots are never fetched over HTTP.

**Output architecture** — agent-first, token-minimal by default:

| Mode | Flag | Description |
|------|------|-------------|
| **Compact** (default) | — | `OK path#hash edits=N changed=N` + changed lines only |
| **Verbose** | `--verbose` | Full file dump after mutation (human-readable) |
| **JSON** | `--json` | Structured JSON with changed lines array |

**Output conventions**
- stdout = data only (file content, patch result, JSON)
- stderr = diagnostics, warnings (`ERR KIND key=val` + `HINT ...` in compact mode)
- unexpected errors add `REPORT https://github.com/quangdang46/hashline/issues` — routine errors (stale anchor, missing file) deliberately don't
- exit 0 = success, exit 1 = any failure (stale-read rejection, rejected patch, missing file, …)

---

## TL;DR

### The Problem

AI coding agents (`str_replace`, `sed`, bespoke edit LLM tools) routinely botch file edits. The pattern is always the same: whitespace mismatch, stale context, a `}` that was supposed to close a block but grabbed the wrong one instead. Each failure costs 10–60 seconds in retry round-trips, and after the first successful edit, every remaining line number shifts — so targeting by number alone is fragile.

### The Solution

`hashline` replaces fragile text-matching with content-hashed line anchors (`42:a3`). Read a file once and every line comes with a stable xxh32 hash. Patch using those anchors — insertions, deletions, swaps, and block replacements all reference hashes, not line text or numbers. If the file changed between read and apply, hashline rejects the patch with a clear error. No silent corruption, no wasted retries.

### Why hashline?

| Feature | What it does |
|---------|--------------|
| **Agent-first output** | Compact, token-minimal by default — `OK path#hash edits=N` + changed lines only |
| **Stable anchors** | xxh32 hashes survive nearby edits; re-targeting is one anchor change |
| **Stale-read detection** | Hard error if file changed between read and patch |
| **Block-aware ops** | `SWAP.BLK` / `DEL.BLK` / `INS.BLK.POST` / `INS.BLK.PRE` for brace-delimited, indent-based, and Ruby `def…end` blocks (heuristic, best-effort) |
| **Crash-safe writes** | `--safe` = atomic temp file + fsync (default is a fast direct write; the streaming patch fast-path always writes atomically, even without `--safe`) |
| **Multi-op patches** | Several SWAP/DEL/INS in one pass via stdin pipe |
| **MCP server** | 8-tool stdio MCP + file resources for Claude Code, Codex, Cursor, and friends |
| **Daemon mode** | Background JSON-RPC over Unix socket or HTTP |
| **Dry-run preview** | `--dry-run` shows diff before applying |

### How hashline Compares

| Dimension | hashline | `str_replace` (built-in) | `sed` |
|-----------|----------|--------------------------|-------|
| **Stable anchors** | ✅ xxh32 hash `42:a3f9` | ❌ Exact text match | ❌ Fragile regex |
| **Stale-read detection** | ✅ Hard error on mismatch | ❌ Applies blindly | ❌ Applies blindly |
| **Block replacement** | ✅ SWAP.BLK / DEL.BLK / INS.BLK.* | ❌ Line-granularity | ❌ Line-granularity |
| **Crash-safe writes** | ✅ `--safe` opt-in (temp file + fsync); default is direct write | ✅ Temp file + rename | ❌ In-place (torn writes possible) |
| **Multi-op batches** | ✅ stdin `*** Begin Patch` | ❌ One replacement per call | ✅ `-e` flag chaining |
| **Dry-run preview** | ✅ `--dry-run` with diff | ❌ Not supported | ❌ Not supported |
| **MCP server** | ✅ `hashline mcp` (8 tools + file resources) | N/A | N/A |
| **Setup** | Single Rust binary | Built into agent | POSIX standard | |

---

## Quick Example

```bash
# 1. Read a file — every line gets a hash
hashline read src/app.ts
# [src/app.ts#1A2B]
# 1:a1b2|import { verify } from 'jwt'
# 2:b2c4|const token = req.headers.authorization
# 3:c3d8|if (!verify(token, SECRET)) throw 401
# 4:d4e5|return decode(token)

# 2. Build a patch using the anchor (compact output)
hashline patch src/app.ts 'SWAP 3:c3d8:
+  if (!token) throw new AuthError("missing token")'
# OK src/app.ts#7f2a edits=1 changed=1
# ~3:e5f6|  if (!token) throw new AuthError("missing token")

# 3. Human-readable mode (full file after patch)
hashline patch src/app.ts --verbose 'SWAP 4:d4e5:
+  return decode(token)'

# 4. Structured JSON output
hashline patch src/app.ts --json 'SWAP 3:c3d8:
+  if (!token) throw new AuthError("missing token")'
```

---

## Design Philosophy

| Principle | Rationale |
|---|---|
| **Agent-first output** | Default output is compact, token-minimal, machine-readable. `--verbose` for human debugging. |
| **Anchors over content matching** | xxh32 hashes are stable, short, and easy for agents to copy. Re-targeting after an edit is a single anchor change. |
| **Stale-read is a hard error** | If the file changed between `read` and `patch`, `hashline` refuses — the agent must re-read and re-anchor. Better fail-fast than corrupt. |
| **Block awareness** | Brace-delimited, indentation-based, and Ruby `def…end` block ops eliminate the "find the closing brace" problem that LLMs struggle with. |
| **Crash-safe writes opt-in** | Default is a fast direct write; `--safe` gives atomic temp-file + fsync for crash safety. Rejected patches never write at all. |

## Limitation vs Alternatives

Why hashline is not a drop-in for `sed` or `str_replace`:

| Edge case | Reality |
|-----------|---------|
| **Text-search edits** | hashline does **not** support `sed s/old/new/g` — use `sed` when you need regex replacement across non-hashable text |
| **Line-number targeting** | hashline accepts line-number targets as fallback, but the design is anchor-first |
| **Interactive editing** | hashline is batch-oriented (read → patch) — for interactive editing use your editor |

---

## Credit

hashline is developed based on the idea of hash-anchored line editing. Thanks to [can1357](https://github.com/can1357) for the original [oh-my-pi](https://github.com/can1357/oh-my-pi).

---

## Installation

```bash
# macOS / Linux — curl pipe
curl -fsSL "https://raw.githubusercontent.com/quangdang46/hashline/main/install.sh?$(date +%s)" | bash

# Windows PowerShell
irm "https://raw.githubusercontent.com/quangdang46/hashline/main/install.ps1" | iex

# From source
cargo install --path crates/core
```

The installers auto-detect your platform, fetch the matching binary from GitHub Releases, and install to `~/.local/bin/hashline`. The `.sha256` checksum is verified **when the checksum file downloads successfully** — verification is conditional on that fetch, not guaranteed. They also auto-detect supported MCP hosts (claude-code, codex, cursor, windsurf, vscode, gemini, opencode, amp, droid) and upsert a `hashline` MCP server entry for each.

An **update-available notice does not install anything**. `hashline update --check` only checks; `hashline update` downloads and installs a release, verifying the candidate's version and the installed executable's bytes and version before reporting success. Release archive checksums are verified when published.

Self-update replaces **only the invoked executable** (`current_exe`), whose exact path is reported; it does not update other PATH copies or edit MCP configuration. Restart/reconnect already-running MCP sessions to load the updated binary, and update other installations separately using their explicit executable paths. Interactive commands check for a notice at most once a day; disable notices with `HASHLINE_NO_UPDATE_CHECK=1`.

---

## Agent Host Integrations

Beyond the MCP server, hashline ships thin-wrapper packages for agent hosts that
prefer **native read/edit tools** over MCP. Both shell out to the `hashline` binary —
they never reimplement hashing, staleness detection, or merge recovery in TypeScript.

| Package | Host | Tools | Install |
|---|---|---|---|
| [`integration/pi-hashline`](integration/pi-hashline) | pi-coding-agent | `read`, `edit`, `write`, `find_block`, `remove_file`, `rename_file` | `pi install npm:hashline-pi` |
| [`integration/opencode-plugin`](integration/opencode-plugin) | OpenCode | `hashline_read`, `hashline_edit`, `hashline_write`, `hashline_find_block`, `hashline_remove_file`, `hashline_rename_file` | `npm i hashline-opencode-plugin` + `opencode.json` `"plugin": ["hashline-opencode-plugin"]`, disable native `edit` |

### pi-coding-agent guide

The [`hashline-pi`](https://www.npmjs.com/package/hashline-pi) extension replaces pi's built-in
file tools with the full hashline surface — anchors on every read, stale-safe batched edits,
block ops, and colored diffs in the TUI.

```bash
# 1. Install the binary first (the package is a thin wrapper — it does not bundle it)
curl -fsSL "https://raw.githubusercontent.com/quangdang46/hashline/main/install.sh" | bash   # macOS / Linux
irm "https://raw.githubusercontent.com/quangdang46/hashline/main/install.ps1" | iex          # Windows (PowerShell)

# 2. Install the extension (project-local: add -l; global: omit it)
pi install npm:hashline-pi
```

Then `/reload` in pi and check `/hashline-status`. Requires binary >= 0.9.12.
Binary off PATH? Set `HASHLINE_BIN` or `{ "binary": "..." }` in `~/.pi/agent/hashline.json`.
Full details: [`integration/pi-hashline/README.md`](integration/pi-hashline/README.md).

### OpenCode

| Package | Install |
|---|---|
| [`integration/opencode-plugin`](integration/opencode-plugin) | `opencode.json` `plugin: ["@scope/hashline-opencode-plugin"]` + disable native `edit` |
See [`integration/opencode-plugin/README.md`](integration/opencode-plugin/README.md) — published as [`hashline-opencode-plugin`](https://www.npmjs.com/package/hashline-opencode-plugin) on npm.

Both packages require the `hashline` binary on `PATH` (or `HASHLINE_BIN`). See each package's
`README.md` and [`integration/CONTRACT.md`](integration/CONTRACT.md) for the exact CLI contract.

---

## Quick Start

```bash
# 1. Read a file with anchored hashes
hashline read src/auth.js

# 2. Apply a single-line patch
hashline patch src/auth.js 'SWAP 2:
+  const decoded = jwt.verify(token, env.SECRET)'

# 3. Apply a range
hashline patch src/auth.js 'SWAP 2..4:
+  return decoded'

# 4. Delete a line
hashline patch src/auth.js 'DEL 3'

# 5. Dry-run first
hashline patch src/auth.js 'DEL 3' --dry-run

# 6. Block operations
hashline patch src/mod.rs 'SWAP.BLK 12:
+fn replaced() {
+    // new body
+}'

# 7. Multi-op via stdin (no intermediate file)
hashline patch src/auth.js - <<'EOF'
*** Begin Patch
SWAP 5:1a2b:
+  const decoded = jwt.verify(token, env.SECRET)
DEL 9
*** End Patch
EOF
```

---

## Commands

| Command | Description | See also |
|---|---|---|
| `read` | Read file with `[path#HASH]` + `LINE:hash|content` | `hashline guide` |
| `patch` | Apply SWAP/DEL/INS/BLK edits and file-level `REM`/`MV` ops (`--strict` rejects bare anchors, `--input-format json` takes structured ops) | `hashline guide` → _Patch Operations_ |
| `write` | Write content to a new file (`--force` overwrites) | |
| `search` | Find lines by substring/regex, returns `N:hhhh` anchors | |
| `verify` | Check anchors from an earlier read are still fresh | |
| `find-block` | Find enclosing brace/indent/Ruby block around anchor | |
| `remove` | Delete a file | |
| `rename` | Rename (move) a file (`--force` overwrites destination) | |
| `guide` | Interactive user guide — always matches your binary | built-in |
| `serve` | daemon over Unix socket or HTTP | `hashline guide` → _Daemon Mode_ |
| `mcp` | MCP stdio server (8 tools + file resources + prompts, cancellation, progress, roots) | `hashline guide` → _MCP Mode_ |
| `update` | Self-update the binary from GitHub Releases (SHA-256 verified) | `hashline update --check` |
| `session` | `start` / `status` / `release` / `gc` — agent session leases for the shared daemon cache (`--stdin` reads hook JSON; always exits 0 in that mode) | _Session lifecycle & agent hooks_ below |
| `agent-instructions` | Print the instruction for prompt hooks (`--format plain\|claude\|gemini\|droid`); prefetches anchored listings for files the prompt names | _Session lifecycle & agent hooks_ below |
| `hook` | `detect` / `install` / `status` / `uninstall` — installs/uninstalls the managed SessionStart/SessionEnd + prompt-injection hooks into Claude Code, Codex, and Gemini configs (idempotent; user config preserved; `--agent claude-code\|codex\|gemini`, `--home DIR`, `--json`) | _Session lifecycle & agent hooks_ below |

---

## Session lifecycle & agent hooks

One-shot CLI calls cannot keep an in-memory cache, but a long-lived daemon (`hashline serve`) can: every routed call reuses its process-global file-content cache (validated by a `stat` fingerprint on each hit; patches still re-compare on-disk bytes before writing). `hashline session` adds an agent-aware lifecycle on top, so the daemon is shared per machine while each coding-agent session keeps its **own** lease — shared cache, isolated session state.

```bash
hashline session start   [--id ID] [--workspace DIR] [--daemon http|socket|none] [--port 17300] [--ttl-secs 21600] [--stdin] [--json]
hashline session status  [--json]     # live leases + expired ones pending gc
hashline session release [--id ID] [--stdin] [--json]   # idempotent
hashline session gc      [--json]     # drop expired leases (also run by every `start`)
```

- **Idempotent start**: resume / compact / clear hooks may re-run `session start` with the same id; it refreshes the lease, never duplicates it.
- **Crash-safe**: `SessionEnd` is advisory, so each lease has a TTL (default 6h, min 60s) measured from the last refresh; `gc` and every `start` reap expired leases.
- **`--stdin`**: reads the hook JSON (`session_id`, `cwd`) that Claude Code and Codex pass on stdin; `GEMINI_SESSION_ID` is honored too. In this mode a failure never breaks the host agent.
- **Never a source of truth**: the filesystem is. A stale lease can only cost cache hits, never apply an edit against the wrong content. Worktrees do not share entries (cache keys are canonical absolute paths).
- Leases live in `~/.hashline/sessions/` (override: `HASHLINE_SESSION_DIR`). `--daemon http` (default) starts `hashline serve --http` if the port is not already answering; use `--daemon none` for lease-only.
- **Routing is automatic**: once a daemon is running at the default socket (`~/.hashline/daemon.sock`, when the file exists) or the default HTTP port (`127.0.0.1:17300`), later one-shot CLI calls (`read`, `patch`, …) route through it with no env vars to export — hooks cannot export into later processes, so nothing needs configuring. `HASHLINE_SOCKET` / `HASHLINE_URL` remain as overrides for non-default endpoints (setting either disables default discovery). If no daemon is running — or the default socket file is stale — commands simply run locally, unchanged.

Claude Code / Codex (`~/.claude/settings.json`, `.codex/hooks.json`):

```json
{
  "hooks": {
    "SessionStart":     [{ "hooks": [{ "type": "command", "command": "hashline session start --stdin" }] }],
    "SessionEnd":       [{ "hooks": [{ "type": "command", "command": "hashline session release --stdin" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "hashline agent-instructions --format claude" }] }]
  }
}
```

Gemini CLI uses `BeforeAgent` with `hashline agent-instructions --format gemini`. The injected line is exactly `Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file.` — it only reminds the agent; it never rewrites the prompt, blocks a tool, or overrides native editing. Agents without an official context-injection hook (Cursor, Copilot CLI command hooks, Windsurf) are intentionally not targeted.

The prompt hook also prefetches: it reads the hook JSON (`prompt`, `cwd`) on stdin, and for existing files the prompt names it appends their anchored listing (the same `[path#hash]` + `N:hhhh|content` shape as `hashline read`) to the injected context, so the agent's first edit needs no separate read round-trip. The prefetch is hard-capped (at most 3 files, 300 anchored lines total, 64 KiB, files over 1 MiB skipped; truncation is marked), sensitive-looking filenames (`.env*`, `*credential*`, `*secret*`, `*.pem`, `id_rsa*`, anything under `.ssh`/`.aws`/`.gnupg`, …) are never prefetched, and every failure (malformed JSON, missing/binary/unreadable file) degrades silently to the one-liner. Running the command by hand in a terminal never reads stdin.

`hashline hook install` detects those agents on this machine and installs the entries above for you (idempotent — re-running never duplicates; existing user hooks are preserved). `hashline hook status` reports `installed` / `not-installed` / `not-present` / `unsupported` per agent; `hashline hook uninstall` removes only hashline-managed entries. The installers run `hook install` after installing the binary (skip with `--no-hook` / `-NoHook`) and `hook uninstall` before removing it, so hooks never outlive the binary.

---

## Architecture

```
┌─────────────────────────────┐
│ 1. hashline read            │
│    [file#1A2B]              │
│    1:a1b2|content           │
└──────────────┬──────────────┘
               │ copy anchor
               ▼
┌─────────────────────────────┐
│ 2. Build patch string       │
│    SWAP 2:b2c4:             │
│    + new content            │
└──────────────┬──────────────┘
               │
               ▼
┌─────────────────────────────┐        ┌──────────────┐
│ 3. hashline patch file      ├───────>│ --dry-run    │
│    (stdin for multi-op)     │        │ preview only │
└──────────────┬──────────────┘        └──────────────┘
               │ apply
               ▼
┌─────────────────────────────┐
│ 4. File updated             │
│    (direct write; atomic    │
│     temp+rename under --safe │
│     or the streaming path)  │
└─────────────────────────────┘
```

Block-aware resolution by extension:
```
.rs .js .ts .go .java .c .cpp .h .cs → brace-balanced { }
.py .verse                         → brace pairs, then indentation
.rb                               → def … end matching
unknown extension                 → brace pairs, then indentation
```

---

## Payload Escapes

Payload lines starting with `+` have the `+` prefix consumed as a sigil marker. To produce a literal leading `+` or `-`, use the escapes:

| Input | Output | When to use |
|-------|--------|-------------|
| `++text` | `+text` | Content that literally starts with a `+` sign |
| `+-text` | `-text` | Content that literally starts with a `-` (e.g. Markdown list items). Without the escape, bare `-` lines emit a warning but are still preserved. |

A blank line inside a payload block is written as a bare empty line (no `+` prefix):

```
INS.POST 2:
+First paragraph.

+Second paragraph.
```

---

## Limitations

| Edge case | Reality |
|-----------|---------|
| **Not a sed replacement** | hashline does not support regex find-and-replace across text — use `sed` for that |
| **Anchor-first design** | Line-number targeting works as fallback, but the tool is optimized for hash-based edits |
| **Batch-oriented** | read → patch workflow, not interactive editing |
| **Parsers not used** | No AST parser — block resolution is syntactic (brace depth, indent, `end` keyword), best-effort |


| Error | Likely Cause | Fix |
|---|---|---|
| `I/O error: No such file or directory` | Path does not exist | Check path + permissions |
| `line 2 content changed since last read` | File modified after `read` | `hashline read <file>` retry patch |
| `hash 'ff12' not found in demo.txt` | Anchor copied from wrong/stale read | Re-read + copy fresh hash |
| `hash 'abcd' matches 2 lines` | 4-hex hash collides with another line (rare) | Use line-qualified `2:abcd` anchor |

---

## FAQ

**Does `hashline` work with Claude Code's built-in tools?** Yes — `hashline mcp` exposes a stdio MCP server (newline-delimited or `Content-Length` framed input; responses are newline-delimited) with 8 tools (`read`, `patch`, `write`, `find_block`, `search`, `verify`, `remove_file`, `rename_file`) and file resources (`hashline://file/<path>` URIs via `resources/list` + `resources/read`) that any MCP-capable agent can call, plus `prompts/list` + `prompts/get`, request cancellation (`notifications/cancelled`), progress notifications for long operations, and roots support (`roots/list`, scoping `resources/list` to the client's workspace roots). The install script auto-configures it.

**Can I use `hashline` as a daemon?** Yes — `hashline serve` runs a background daemon that accepts JSON-RPC over Unix socket (default: `~/.hashline/daemon.sock`) or HTTP (`--http 17300`). CLI calls route through a daemon at those defaults automatically; set `HASHLINE_SOCKET` / `HASHLINE_URL` only to point at a non-default endpoint.

**Is it fast?** Yes — measured on `hashline 0.9.23` (Windows, release build): startup ~8 ms, `read` of a 500k-line file ~170 ms, single-line `patch` ~400 ms, `patch --dry-run` on 500k lines ~355 ms with bounded memory (no diff blowup). Full numbers and reproduction steps: `bench-results/bench-2026-11-09.md` via `scripts/bench-features.sh`. These are pre-#134 baseline numbers (v0.9.23, Nov 2026) — the windowed-hashing, load, and streaming patch fast-paths landed since then change patch timings, and no fresh benchmark has been published yet. Anchor resolution itself is microseconds — file I/O dominates at scale, not hashing.

**What about parsing?** Block resolution (`find-block`, `SWAP.BLK`) is purely syntactic (brace depth, indentation, `end` keyword) — no AST/tree-sitter is involved.
