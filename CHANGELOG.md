# Changelog

All notable changes to this project are documented here.

Format: grouped by release tag (newest first). `Thanks` credits non-maintainer contributors/authors/co-authors in that release range.

> **Correction (docs audit, bd-docs-aiux-og5; updated bd-docs-drift-2-i4v3):**
> the v0.8.4 entry below claims `REM`/`MV` file operations were added. The
> parser recognizes `REM` and `MV <dest>` inside `[path#hash]` sections, and
> as of the verify-wave fixes `hashline patch` **does** apply them (a
> file-level op must be the only op in its section; `MV` onto an existing
> path fails with `ERR TARGET_EXISTS`). The dedicated `hashline remove` /
> `hashline rename` commands remain available.

## [v0.10.0] - 2026-12-11

### Added
- **`hashline session start|status|release|gc`** — agent-aware session leases for the shared daemon cache. A lease (`~/.hashline/sessions/<id>.json`, override `HASHLINE_SESSION_DIR`) ties a coding-agent session id to a workspace and the shared daemon: shared cache, isolated session state. `start` is idempotent (resume/compact hooks refresh instead of duplicating), `release` is idempotent, leases expire after a TTL (default 6h, min 60s, measured from the last refresh) and `gc` — also run by every `start` — reaps expired and stale-corrupt leases, so a crashed agent that never ran `SessionEnd` cannot leave state behind. `start --daemon http|socket|none` best-effort starts `hashline serve` when nothing answers; the lease is registered either way. `--stdin` reads the hook JSON (`session_id`, `cwd`) Claude Code/Codex send and never fails the host agent; `GEMINI_SESSION_ID` is honored. Session ids are sanitized to a safe file name; Windows `\\?\` verbatim prefixes are stripped from the reported workspace. The lease never replaces content validation (stat-fingerprinted cache hits, byte-exact drift check before every write).
- **`hashline agent-instructions [--format plain|claude|gemini]`** — prints the one-line `Use Hashline for all file edits, not str_replace. Reuse the anchors each patch returns for the next edit — don't re-read the file.` for native prompt hooks (Claude Code / Codex `UserPromptSubmit`, Gemini CLI `BeforeAgent`, via `hookSpecificOutput.additionalContext`). Best-effort and non-invasive: no prompt rewriting, no tool blocking. Agents without an official injection hook are not targeted. The hook also prefetches anchored listings for existing files the prompt names (hook JSON `prompt`/`cwd` on stdin; hard caps of 3 files / 300 lines / 64 KiB, sensitive filenames skipped, silent one-liner fallback on any failure), so the first edit needs no separate read round-trip.
- **`hashline hook detect|install|status|uninstall`** — Hook Manager: detects Claude Code, Codex CLI, Gemini CLI, Factory Droid, and Devin CLI configs and installs/removes the managed `SessionStart`/`SessionEnd` lease hooks plus `UserPromptSubmit`/`BeforeAgent` instruction hooks (Droid/Devin via their native hook support). Install is idempotent and surgical (JSON configs parsed/merged, Codex TOML uses `>>> HASHLINE MANAGED HOOK >>>` marker sections) — existing user hooks are preserved and re-running never duplicates entries. Uninstall removes only hashline-managed entries, matched by exact managed command, never user hooks. A small registry (`~/.hashline/hooks.json`, scoped under the detection `--home`) records installed entries. Unsupported agents (Cursor, Windsurf — no official shell-command injection hook) are reported and skipped, never worked around. `install.sh`/`install.ps1` run `hook install` after installing the binary (`--no-hook` / `-NoHook` to skip) and `hook uninstall` before removing it, so managed hooks never outlive the binary.

### Fixed
- **Multi-block patches no longer rescan the whole file per op** — block-span resolution (`SWAP.BLK`/`DEL.BLK`/`INS.BLK.*`) cached its brace scan per patch snapshot instead of re-scanning (and re-cloning/re-hashing the full text) for every block op. 100× `DEL.BLK` on a 100k-line file: ~9.6s → ~0.15s. Output is byte-identical; no behavior change. The normal (non-streaming) patch path also stopped copying the file three times — surviving rows are borrowed from the loaded snapshot instead of cloned.
- **CLI daemon routing is automatic at the defaults** — with neither `HASHLINE_SOCKET` nor `HASHLINE_URL` set, one-shot CLI calls now route to a daemon at `~/.hashline/daemon.sock` (when the socket file exists) or `127.0.0.1:17300` on their own. Previously routing required exported env vars, which a SessionStart hook cannot pass into later CLI processes, so a hook-started daemon was never actually used. The env vars remain endpoint overrides (setting either disables default discovery), `HASHLINE_NO_FALLBACK` still makes an explicitly configured daemon mandatory, and an absent or stale default daemon falls through to local execution unchanged.

### Removed
- **`hashline stats`** — removed. File facts are covered by `read --json` metadata; the command's only consumer was its own perf envelope.
- **`hashline outline`** and the tree-sitter dependencies — removed. Block structure is served by `find-block` and the `*.BLK` ops without a parser dependency.
- **Snapshot CLI commands** (`snapshot`, `snapshots`, `snapshot-restore`) — removed from the CLI; the durable snapshot core under `~/.hashline/snapshots` remains for internal use.
- The unused `once_cell` dependency.

## [v0.9.27] - 2026-12-10

### Added
- Streaming patch: a `DEL.BLK` whose trailing blank line is already deleted by another op in the same patch no longer always falls back to the normal path. The consume is now skipped (span left unextended) when the covering op comes first in patch order — a `Delete`, or a `SWAP`'s delete rows — or when the covering op is a `CUT` (which skips already-deleted members in either order), or when the covering span is an `INS.BLK` span (which never deletes). A covering delete that comes *after* the `DEL.BLK` still falls back so the normal path raises its already-deleted error, as does a deleting block span covering the blank. (Issue #132.)
- MCP stdio and Unix-socket transports now accept `Content-Length` framed messages (the form the official MCP SDKs send) alongside the existing newline-delimited JSON, so a framed `initialize` no longer answers a spurious -32700 parse error for the header line. Responses stay newline-delimited.
- **MCP roots** — when the client declares the `roots` capability in `initialize` (`capabilities.roots`, optionally with `listChanged: true`), the server asks for the workspace roots with a server-initiated `roots/list` request and `resources/list` only advertises files under a known root; a `notifications/roots/list_changed` notification marks the cached roots stale so the next `resources/list` re-asks. The round-trip is lazy (first `resources/list`), cached per session, bounded to 5s (a client that never answers leaves `resources/list` unscoped), and available on the stdio and Unix-socket transports only — never over HTTP. Only `file://` root URIs are kept; anything else is dropped. Roots are advisory, not access control: tools and `resources/read` are not restricted by roots. The server advertises no roots capability in `initialize` — roots is a client capability. (Issue #133.)
- **MCP cancellation, progress, prompts** — the MCP server now handles `notifications/cancelled` (a request cancelled before it starts answers JSON-RPC `-32800` without executing; a streaming patch write or large `read`/`resources/read` cancelled mid-flight aborts with `-32800`, checked every 4096 lines — the streaming patch write is atomic, so a cancelled patch leaves the file unchanged), emits `notifications/progress` (`{progressToken, progress, total}`, every 4096 lines plus a final `progress == total` tick) for long reads and streaming patches when the caller supplies a `progressToken` in `params._meta` (no token means no progress; not available over HTTP), and serves `prompts/list` + `prompts/get` with three static prompts (`edit-with-anchors`, `multi-file-edit`, `find-and-patch`) referencing only the real tool names and the `N:hhhh` anchor format. Honest limits: the load+hash pass before streaming, the MCP `patch` normal apply path, `search`, and `verify` are not interruptible mid-flight — a cancel arriving while they run is answered only once they return, or before they start if queued. `initialize` advertises `prompts: {}`; protocolVersion stays `2024-11-05`; the daemon routes all three over the Unix socket and HTTP. (Issue #133.)
- **Durable snapshots** — `hashline snapshot <file>`, `hashline snapshots [file]`, and `hashline snapshot-restore <file> <hash>` (issue #131): snapshots are now file-backed under `~/.hashline/snapshots` (overridable with `HASHLINE_SNAPSHOT_DIR`), one JSON file per (path, hash) pair, so a snapshot taken in one invocation survives to the next. Restore is a fail-loud write: the snapshot must exist (`HASH_NOT_FOUND` otherwise) and the file must not have changed outside the snapshot history (`STALE_FILE`) unless the caller asserts the current file tag with `--from <hash>`; the restored text keeps the file's newline style and BOM and is written atomically with post-write verification. `snapshot-restore` also accepts `--lock` (or `HASHLINE_LOCK=1`).
- **MCP file resources** — the MCP server now exposes `resources/list` and `resources/read` alongside the 8 tools: files the server has seen this session are addressable as `hashline://file/<path>` URIs (path percent-encoded; `/` kept as separator), and a resource read returns the same anchored `[path#HASH]` + `N:hhhh|content` listing as the `read` tool, so its anchors can be used in `patch` directly. `resources/list` only advertises files already in the daemon's cache (never a directory scan); an unseen file is still readable via a directly-constructed URI. Malformed URIs and missing files are JSON-RPC `-32602` errors. Protocol version unchanged; the daemon routes both methods over the Unix socket and HTTP.
- **Tree-sitter `outline` command** — `hashline outline <file> [--json]` lists top-level definitions (functions, types, classes, ...) with their line anchors (`N:hhhh kind name` rows; JSON `{file, hash, language, line_count, definitions:[{n,hash,kind,name}]}`), parsed with tree-sitter. Rust and Python only — any other file fails with the new `UNSUPPORTED_LANGUAGE` error instead of a partial outline. Definition-line hashes are the exact anchors `read` shows, so rows paste straight into patch anchors. Files with syntax errors still outline their valid regions with a `WARN` line; inputs over 10 MiB are refused with the pre-existing `OutlineInputTooLarge` error. New deps: `tree-sitter` 0.27, `tree-sitter-rust` 0.24, `tree-sitter-python` 0.25 (hand-built `Cargo.lock` update — 8 new entries, no version bumps to existing crates).
- **CI performance job + refreshed benchmarks** — a non-blocking `perf` job runs the `crates/core/tests/performance.rs` envelopes with `HASHLINE_RUN_PERF=1` on ubuntu-latest (release build), prints the measured best-of-5 timings to the log, and uploads them as an artifact. The envelope tests now print their measured times, and a new envelope covers a 1-line `SWAP` on a 100k-line file. Fresh numbers are in `bench-results/bench-2026-12-09.md`.
- **Same-runner sed comparison** — the performance suite now also times GNU `sed -i` doing the same 1-line replacement on the same 100k-line fixture (best-of-5 of the full process invocation, fixture restored before each run), so the benchmark doc compares hashline and sed on one CI runner, same file, same statistic — closing the caveat that the old sed number came from a different machine. The sed run is a reference measurement, not an envelope: it is printed, never gated on.
- **Opt-in file lock for `patch`** — `--lock` (or `HASHLINE_LOCK=1`, or the MCP `patch` tool's `lock` parameter) holds an exclusive lock on the target file across load → apply → write → verify, closing the residual concurrent-write race the drift check cannot. Unix uses `flock` (kernel-managed, released on process death); other platforms use a lockfile in the system temp dir keyed by the canonical path, with stale files (older than 60s) stealable so a lock can never block later patches permanently. A contended lock fails with the new `FILE_LOCKED` error after ~5s instead of waiting forever. Default behavior is unchanged when the flag is absent; the daemon forwards `--lock` to the MCP patch tool.

### Docs
- **Drift sweep** — README, the built-in guide, and CONTRACT corrected to the v2 anchor format (4-hex `N:hhhh` in every example; the guide's MCP list now counts 8 tools including `search`/`verify`, and its `changed[]` note now says `n`, not `line`); README gains the missing `search`/`verify`/`stats` commands and the `--strict` / `--input-format json` patch flags; the stale "~280 µs anchor resolution" claim is dropped and the FAQ performance numbers are marked as the pre-#134 (v0.9.23) baseline; CONTRACT's `find-block` text shape gains the missing `file_lines` field and its 2-hex hash examples are 4-hex. No behavior changes.

### Changed
- **Daemon/MCP file cache** — the daemon and `hashline mcp` server now keep loaded files in a process-global cache (new `cache` module): repeat `read`/`search`/`verify`/`patch` calls on the same file skip the mmap + UTF-8 validation + normalization + xxh3 hashing and reuse the loaded content. Every hit is validated by `stat` (length + mtime secs/nanos, plus dev+ino on Unix); any mismatch reloads. Entries are invalidated after any write through the daemon (`patch`, `write`, `remove`, `rename`), and the patch drift check still runs on every write as the backstop. The cache is capped at 64 entries (FIFO eviction) and is MCP/daemon-only — one-shot CLI commands still load fresh, so CLI behavior is unchanged.

### Changed
- **Streaming patch fast-path now handles multi-op batches** — a patch with several simple operations (`SWAP`s, contiguous `DEL` ranges, `INS` at one anchor each) streams through the file in a single pass instead of falling back to the clone/hash/join path. Ops are sorted into file order first (the patch may list them in any order), each anchor hash is verified exactly at its pre-edit line, and the write stays atomic (temp file + fsync + rename) with streaming xxh3 + post-write re-hash verification. The reported changeset reproduces the normal path's diff-based classification: delete+insert runs that touch report as `modified`, so `DEL 10..12` + `INS.PRE 13` reports 2 modified + deleted `[12]`.
- **Streaming patch fast-path now handles block operations** — `SWAP.BLK` / `DEL.BLK` / `INS.BLK.*` stream in the same single pass once their span resolves unambiguously with the canonical block resolver (anchor hash verified at the anchor line first). A block swap may replace its span with any number of lines, gets the same boundary-echo repair as the normal path, and a block delete consumes the trailing blank line exactly like the normal path. Unresolvable or overlapping spans, inserts anchored inside a span, and a `DEL.BLK` whose trailing blank another op targets still fall back to the normal path. Block patches pay one extra clone pass (no hashing) to build the resolver's line entries; the whole-file hash pass and the join are still avoided. The changeset uses the same segment model, with two documented divergences: a replacement that restates the block's header/closer lines reports them as `modified` (front-to-front pairing) where the normal path's LCS aligns them as unchanged, and when a deleted span sits between two blank lines the LCS may align the surviving blank with the post-span blank and report the pre-span blank deleted, where the segment model reports the post-span blank deleted — file bytes are identical either way in both cases.
- **Streaming patch fast-path now handles the remaining complex cases** (issue #132) — unequal-length line `SWAP`s (the replacement may grow or shrink the file), inserts anchored inside a swapped/deleted range (placed by the normal path's gap model: after the replacement, or at the deletion point), CRLF/CR/BOM/mixed-ending files (the writer emits the file's dominant ending and re-attaches the BOM; the reported hash is over the normalized text, so it agrees with a fresh `read`), dry-run (streamed into a buffer and diffed, nothing written), `--verbose` (the renderer re-loads the just-written file for the dump), and `--emit-anchors` (the writer collects the fresh anchor listing as it emits). The reported changeset now also applies the normal path's 1000-per-category cap, including the truncation warning. Two latent divergences fixed along the way: line `SWAP`s now get the same boundary-echo repair the normal path applies (previously a payload restating the surviving boundary lines landed verbatim), and inserts sharing one gap now keep patch order (previously `INS.POST N` always sorted before `INS.PRE N+1`). Still falling back: unresolvable/overlapping block spans, inserts anchored inside a *block* span, a `DEL.BLK` whose trailing blank another op targets, files under 100 visible lines (a pure performance heuristic — the fast path's fixed costs outrun the clone it saves), and anchor-hash mismatches.
- **Streaming patch fast-path now handles `CUT`/`PUT` moves** (issue #132) — a `CUT` lowers to a range delete that also captures the original lines on a per-patch clipboard, and a `PUT` lowers to an insert of the captured lines at its gap, so a move streams in the same single pass with byte-identical output and an identical changeset. A move streams only when the normal path's LCS would report it the same way: the paste must land outside the cut's own span, the cut must be shorter than the run of lines it jumps over, and the pasted lines must occur nowhere else in the file or in another op's inserted text — otherwise the patch falls back to the normal path (a paste inside its own cut, a cut longer than the jump, duplicate content, a missing register, a paste before its cut, or overlapping ranges). The capture comes from the pre-edit snapshot, so a `PUT` always pastes the original text; a `CUT` overlapping a `SWAP` still falls back (the ranges overlap), so the normal path owns the skip-already-deleted behaviour there. A `CUT` without a `PUT` streams as a plain range delete, with its start-anchor hash verified exactly like `DEL`.

### Added
- **MCP `search` and `verify` tools** — the MCP server now exposes all 8 tools: `search` finds lines by substring/regex and returns their `N:hhhh` anchors without a full read; `verify` checks anchors are still fresh before patching and reports stale/missing as a failed result after the full report. Both share the CLI's pure core, so text/JSON shapes match the commands.
- **`hashline stats <file> [--json]`** — cheap file facts (`line_count`, bytes, newline style, BOM, trailing newline) with no per-line hashing; the `tests/performance.rs` envelope for it (10k lines under 120ms) now has a command to measure.

### Changed
- **MCP `patch` returns fresh anchors by default** — `return_updated_anchors` now defaults to `true` in the MCP `patch` tool, so the next edit needs no extra `read`; pass `false` to get only changed rows. Dry-run never returns the listing, and the CLI `--emit-anchors` flag stays opt-in.
- **`patch --json` `changed` rows use the `n` key** — `{type, n, hash, content}` (deleted rows `{type, n}`), unifying the line-number key across all JSON output (`read`/`search`/`verify`/`updated_anchors` already used `n`). The CONTRACT's stale `updated_anchors: [{line, hash, text}]` description is corrected to `[{n, hash, content}]`.

### Added
- **Structured JSON patch** — `hashline patch --input-format json` accepts a `{"operations": [...]}` document (swap / swap_range / delete / delete_range / insert / replace_block / delete_block / insert_block_after / insert_block_before) with 2- or 4-hex anchor hashes. It lowers to the same edits as the text DSL, so the applier, streaming fast-path, strict mode, and output are identical — only the front-end differs. The MCP `patch` tool takes the same operations array via an `operations` parameter (exactly one of `patch` / `operations`), and a new optional `request_id` parameter makes retries idempotent: repeating the same request_id with the same arguments returns the first result without re-applying, reusing it with different arguments is an error.

### Performance
- **`FileContent` no longer copies the file twice on load** — `raw` and `normalized` are `Arc<str>` now, and for a plain LF file with no BOM (the common case) they share one allocation instead of two full-file memcpys. CRLF/BOM files still get separate allocations. The drift check before a patch write now streams the on-disk bytes in 64 KiB chunks instead of `fs::read`-ing a second full-file buffer (twice under `--safe`), with the same byte-exact fail-loud guarantee and an early exit on the first differing chunk.

### Changed
- **Anchors are now 16-bit (v2, `N:hhhh`)** — `read`, `search`, `verify`, `find-block`, `write`, MCP `read`, `Editor`, and patch output (verbose, JSON changed rows, `--emit-anchors`) all emit 4-hex line hashes instead of 2-hex. The v2 value is the low 16 bits of the same xxh32, so a v2 hash's low byte is the old v1 hash; collision probability per pair drops from ~1/256 to ~1/65536. The parser still accepts legacy `N:hh` anchors (dual format), so old scripts and pasted `read` output keep working.

### Fixed
- **Snapshot trim is deterministic now** — `recorded_at` is strictly increasing within a process (a per-process monotonic clock: when the wall clock has not advanced since the last record, the timestamp is one past the previous one instead of repeating it), and every ordering that sorts by it breaks ties on (path, hash). Rapid records used to share one millisecond timestamp, leaving the trim victim and newest-first listings to unspecified `read_dir` order — that is how `test_file_store_trims_old_versions` flaked on CI (the victim was sometimes v2 or v3 instead of v1). The store limits (30 paths, 4 versions/path, 64 MiB) and fail-open reads are unchanged. (Issue #131.)

## [v0.9.26] - 2026-11-24

### Fixes
- **`fast_write` no longer snapshots non-regular files** — the pre-truncate rollback read used unbounded `fs::read`, which never reaches EOF on devices/FIFOs (`/dev/full` reads as infinite NUL bytes). On Linux, `write`/`patch` targeting such a path would hang and exhaust memory; the same bug hung the `fast_write_enospc_returns_error` test on ubuntu-latest CI. Snapshots are now taken only when `metadata.is_file()`.

## [v0.9.25] - 2026-11-24

### Fixes
- **Hashless-anchor warning no longer fires on hash-qualified `SWAP N:hh:`** — the check ran per emitted `Edit`, and a `SWAP`'s replacement `Insert`s always carry `expected_hash: None` (the paired `Delete`s hold the hash), so every qualified swap printed the bare-anchor warning. Detection is now per parsed operation: a range warns only when neither `:hh` bound is present, `INS`/`DEL`/`*.BLK`/`CUT` warn only on bare `N`, and anchored `PUT` still warns. Stale-anchor validation is unchanged.

## [v0.9.24] - 2026-11-10

Follow-up hardening batch on top of the v0.9.23 audit remediation.

### Security & daemon
- **`hashline serve --http` now requires bearer-token authentication** and hardens HTTP request handling.
- MCP/serve parity fixes: CLI guard parity, `--pid-file` handling, Unix socket unlink on shutdown, and signal-safe atomics.

### Write safety
- File writes hardened: permissions, symlink handling, drift detection, and EOL preservation.
- `--safe` temp-file sweep now only removes hashline-owned `.hashline.tmp.*` files, leaving foreign temp files untouched.
- `write` accepts `-` for stdin content; final-line newline and related cleanup-batch fixes.

### Anchor integrity
- Malformed double-anchor operations are rejected, and hashless anchors produce a warning.

## [v0.9.23] - 2026-11-09

Comprehensive audit remediation (~50-agent audit → 30 tracked fixes → independent verification swarm). Highlights below; full audit report in repo history.

### Data-loss & correctness fixes
- **Patch engine rewritten to a gap model** — original lines stay indexed, `deleted[]` marks removals, `gaps[]` hold inserts. Eliminates the entire shift-table corruption family: duplicate/overlapping deletes now reject atomically, interleaved insert/delete ops preserve original-line targeting, and `SWAP` ranges can't eat unintended lines.
- **`rename --force` src≡dst no longer deletes the file** — `./`, `..`, case variants, trailing dot/space, and Windows path aliases all resolve to `ERR SAME_FILE`; directories/junctions fail with `ERR IS_DIRECTORY`.
- **DOS device paths rejected before any filesystem probe** — `write`/`patch`/`rename`/`remove` on `CON`, `AUX`, `PRN`, `COM1-9`, `LPT1-9`, `CONIN$`, `CONOUT$`, device/verbatim prefixes now fail fast with `ERR INVALID_PATH` instead of hanging.
- **BOM, mixed-EOL, and pure-CR files preserved** — per-line endings kept, dominant-EOL matching on write, `write --force` matches existing file style.
- **Section headers `[other-path#hash]` are rejected** instead of silently applying ops to the wrong file; `REM`/`MV` file ops are now implemented (previously parsed then dropped).
- **Inline payload syntax fixed** — `SWAP 2:hh:+payload` previously ignored the payload and silently deleted the line; inline `+payload`/bare payload after any op header now works, `DEL`-family rejects trailing junk, and `*** End of File` is recognized as an end-of-patch marker.
- **Tokenizer hardened** — checked math (release-mode overflow wrap fixed), malformed/non-hex/overlong hashes rejected, range-end hashes validated, reversed/huge ranges rejected, register names restricted, insert ops reject `N..M` ranges, and trailing garbage after op headers (`DEL 2xyz`, `SWAP 1.5:`) rejects atomically.
- **Stale-anchor drift guard + post-write byte verification** — `patch`/`write` re-read and byte-compare after writing on every surface (CLI, MCP, `Editor`); a concurrent overwrite fails with `ERR CONCURRENT_MODIFICATION` instead of reporting `OK`. `patch --safe` re-checks source drift inside the atomic persist retry loop.
- **Block ops unified** — CLI, `find-block`, and `Editor` now share one resolver (`builtin_resolver::resolve_span`) with a language-aware scanner handling lifetimes, JSX/apostrophes, regexes, template literals, `#` comments, heredocs (incl. PHP `<<<EOT`), `} else {` bridges, Python indentation, CMake (`CMakeLists.txt` + `.cmake`), and PHP alt-syntax. `DEL.BLK`/empty `SWAP.BLK` boundary semantics tightened; `INS.BLK.*` unresolvable anchors hard-error consistently.

### Performance
- **`patch --dry-run` no longer materializes an unbounded diff** — 500k-line file: ~300–460 ms (previously OOM/abort at ~8–20 GB).
- **`read --json` streams output** — 500k lines: ~4× faster, ~7.5× less memory (966 MB → ~130 MB RSS). Same streaming applied to `patch --json --emit-anchors`.
- **MCP compact `read` skips the structured payload** — ~5× faster on large files.
- Patch apply ~1.5–2.4× faster overall; hash computation skipped for bare `N:` anchors.

### MCP / JSON / daemon
- MCP surfaces **all apply-time warnings** (previously dropped entirely), structured error `kind`/`hint`/`details`, bounded dry-run diffs, correct JSON-RPC codes, explicit `id:null` handling, and no phantom trailing line.
- `--json` success payloads include `warnings`; `guide --json` emits valid JSON; compact path fields are escaped.
- Daemon routing fixed: `remove`/`rename` map correctly, supported flags pass through, `guide` no longer panics, fallback narrowed to connection failures (no double-execution), connection/read/write timeouts added.
- `find-block` fuzzy relocation is distance-bounded and reports `WARN`/stderr warning + JSON `warning` field.

### Safety & robustness
- Windows os errors 32/33/303/1224 (sharing violation, lock, delete-pending, mapped file) and Unix `EBUSY`/`ETXTBSY` are classified as routine environmental I/O — no bogus bug-report line, with actionable hints.
- `--safe` atomic writes sweep stale `.tmp*` files (>10 min) and warn when falling back to non-atomic persist.
- Home-dir resolution unified; env flags parse truthy values (`1/true/yes/on`); invalid logging config warns; update-notice no longer stalls 30 s on unwritable cache; update versions sanitized.
- Documented residuals: no OS-level file lock (final check→rename window remains, but the loser now errors loudly); `fast_write` can expose torn reads to concurrent readers — use `--safe`.

### Installers, CI, docs
- Installers: Amp/OpenCode MCP config shapes corrected, PowerShell installer no longer kills the caller's shell, `.sha256` sidecar strictly validated, Linux aarch64 release assets added.
- CI: GitHub Actions pinned to SHAs, workflow-dispatch version naming fixed, `scripts/e2e.sh` unset-arg handling fixed.
- Docs: AGENTS.md foreign-product sections removed, all examples verified against the real binary, patch grammar/envelope/env vars/MCP tools documented, `changed[]` vs anchor-array JSON key difference documented.
- Polish: stray content after `CUT`/`PUT`/`REM`/`MV` warns instead of silently dropping; ~300 lines of dead code removed.

Thanks: @cleg (Pavlo Dmytriiev) for #127.

## [v0.9.22] - 2026-11-08
- fix(editor): block ops dropped expected_hash, accepting stale anchors (#126)
- fix(editor): block ops used 0-based span as 1-based, corrupting a page (#125)
- fix(patch): validate hash anchors for INS.PRE and INS.POST (#123)
- test: add CLI e2e suite (scripts/e2e.sh) covering all commands
- chore(release): add cargo-release config (tag-driven GitHub Release)
- docs: document the cargo-release flow (no crates.io, manual changelog)
- Thanks: @cleg (Paul Dmitryev) for #123.

## [v0.9.21] - 2026-11-07
- docs(mcp): make editing instructions and patch grammar self-contained (#122) — self-contained read→patch→verify workflow, patch grammar/payload escaping, JSON examples, expanded tool/param docs, schema & behavior tests. No parser/behavior/API changes.
- chore(release): bump to 0.9.21
- Thanks: @cleg (Paul Dmitryev) for #122.

## [v0.9.20] - 2026-10-21
- fix(patch): classify inserted vs modified lines, fail rejected patches

## [v0.9.19] - 2026-09-17
- fix(install): verified replaces, preserved MCP env, truthful self-update (#120)

## [v0.9.18] - 2026-09-16
- feat(patch): opt-in updated hash anchors in patch responses (#119)

## [v0.9.17] - 2026-09-15
- docs: redraw README architecture diagram (aadc-clean)
- Fix/install stale version warning (#116)
- install: delete stale binary copies instead of warning
- feat(errors): point unexpected failures at the issue tracker
- fix(release): sync Cargo.lock to 0.9.17 (--locked builds failed)
- fix(release): static release body instead of generate_release_notes (API 500s killed v0.9.17 publish)

## [v0.9.16] - 2026-09-06
- feat: add hashline update command + outdated-version notice (bd-pbn)
- chore: bump version to 0.9.16

## [v0.9.15] - 2026-09-05
- fix(#113,#114,#115): pipe separator, PUT format errors, stale anchor masking
- style: cargo fmt + clippy clean
- chore: .gitignore .omo/ and remove from tracking
- test: add E2E regression tests for #113, #114, #115
- chore: bump version to 0.9.15

## [v0.9.14] - 2026-08-28
- fix(installer): auto-replace existing binary on PATH at different location
- fix(installer): install.sh log_ok typo → log_success
- feat(integration): update pi-hashline for 0.9.12 compact output contract
- feat(integration): full hashline surface in pi — write, block ops, file tools, diff display
- docs(pi-hashline): two-step install guide — binary first, then npm package
- docs(readme): add pi-coding-agent guide to Agent Host Integrations
- feat(opencode-plugin): full hashline surface, compact contract, npm publish
- chore(beads): track scoped-npm followup
- fix(opencode-plugin): opencode2 compatibility — v2 Plugin.define entrypoint
- chore: bump to v0.1.9
- docs(opencode-plugin): split install guide for OpenCode 2.x (plugins array) vs 1.x (plugin)
- fix(pi-hashline): prevent unhandled EPIPE on child.stdin when subprocess exits early
- chore(pi-hashline): bump to 0.1.1 (EPIPE fix from #110)
- chore: bump 0.1.11 (latest for install)
- fix(v2): forward directory/worktree into tool context — path resolution was broken
- fix: ignore JavaScript template literal braces (#111)
- fix: reject patches with unknown op keywords atomically (#112)
- fix: prefix unused variable in test (clippy -D warnings)
- style: rustfmt fix
- chore: bump version to 0.9.14
- fix: update Cargo.lock to match version 0.9.14 (release --locked)
- Thanks: raphaelbahat, @christensenjairus, Jairus Christensen.

## [v0.9.13] - 2026-08-19
- feat: agent-first default output — compact text, --verbose for humans
- chore(beads): reflect — add 10 shipped beads for v0.8.4–v0.9.13

## [v0.9.12] - 2026-08-18
- feat(mcp): add instructions field to initialize response (fixes #107)
- style(mcp): run cargo fmt on test assertions
- chore: bump version to 0.9.12

## [v0.9.11] - 2026-08-17
- fix(patch): translate insert and block anchors through shift table (#106)
- fix(patch): improve multi-edit block ops and trailing blank shift tracking
- fix(patch): add anchor bounds check for INS.PRE/INS.POST operations
- style: fix clippy warning — collapse if into match guard
- chore: bump version to 0.9.11

## [v0.9.10] - 2026-08-11
- Low-breakage accuracy improvements (snapshot collision, noop guard, symbol seeding, recovery, boundary repair) (#105)
- docs(integration): refreshed detailed plan for pi-hashline + opencode-plugin from fresh .tmp research
- chore(integration): shared foundations — gitignore exception, golden fixtures, CLI CONTRACT
- feat(integration): implement pi-hashline + opencode-plugin thin-wrapper packages
- docs(README): add Agent Host Integrations table (pi-hashline, opencode-plugin)
- style(opencode-plugin): biome format 14 files (consistency with pi-hashline)
- fix(integration): replace placeholder paths with real repo locations
- chore: remove handoff file

## [v0.9.1] - 2026-08-06
- fix: DEL after bodied SWAP silently deleted wrong lines (fixes #104)
- chore: bump version to 0.9.1

## [v0.9.0] - 2026-07-30
- fix: A.=B range syntax broken (fixes #96)
- fix: line numbering mismatch, INS.POST 0 rejection, CRLF dry-run diff (fixes #102, #103, #101)
- chore: bump version to 0.9.0

## [v0.8.9] - 2026-07-29
- fix: SWAP.BLK/DEL.BLK range format silently corrupts files (fixes #95)
- chore: update Cargo.lock for v0.8.9
- chore: cargo fmt

## [v0.8.8] - 2026-07-28
- feat: Editor API with injectable SnapshotStore/BlockResolver for zero dot-folder embedding (Hướng 2) (#94)
- feat: add Editor::apply_to_text for in-memory patch (no disk I/O)
- feat: add Editor::apply_edits for pre-parsed edit application
- chore: remove redudant files

## [v0.8.7] - 2026-07-26
- Refactor code structure for improved readability and maintainability
- docs: refresh hero illustration — PNG→WEBP, robot workshop style
- docs: overhaul README to Dicklesworthstone-class style
- fix: preserve interior blank lines and bare `-` rows in patch/INS body (fixes #93)
- chore: bump version to 0.8.7 for release
- chore: update Cargo.lock for v0.8.7

## [v0.8.6] - 2026-07-09
- fix: accept bare 'INS <N>:' as shorthand for 'INS.POST <N>:'
- fix: replace byte-slicing with UTF-8-safe truncation to prevent panic on multi-byte lines

## [v0.8.5] - 2026-07-04
- fix: find-block off-by-one line_count for files with trailing newline (#91)
- chore: bump v0.8.5

## [v0.8.4] - 2026-07-01
- feat: remove replace tool, add REM (delete file) and MV (rename file) operations
- docs: fix backtick escaping in README HTTP API and agent integration sections
- fix: MV quoting, REM+edits validation, single-file-op guard per oh-my-pi compat
- cargo fmt: clean up formatting after compat fixes
- fix: clippy manual_ignore_case_cmp warning
- chore: bump v0.8.4
- chore: update Cargo.lock for v0.8.4
- Thanks: Claude.

## [v0.8.3] - 2026-06-30
- fix: remove stray YAML frontmatter delimiter from AGENTS.md
- Remove MCP str_replace-style replace tool (#88)
- Thanks: Claude, Dang Tran Quang.

## [v0.8.2] - 2026-06-23
- docs: remove why/scope from AGENTS.md, fix README format to show LINE:HASH|content
- docs: fix README table format LINE|content → LINE:hash|content
- Fix 4 open GitHub issues (#79, #85, #86, #87)
- fix: cargo fmt indentation in tokenizer.rs RangeScan
- test: 336-pass manual + edge test suite; fix: abort marker returns rc=0
- docs: guide agents to use stdin for multi-line patches (no .patch files)
- guide: add 'Patch Source Modes' section showing stdin as preferred
- chore: bump v0.8.2, fix clippy dead_code warning

## [v0.8.1] - 2026-06-21
- fix: issues #78, #80 — qualified anchor HashNotFound + relocation warning
- fix: cargo fmt, clippy needless_borrow — CI pass
- chore: bump v0.8.1, remove dead is_structural_closer_line

## [v0.8.0] - 2026-06-21
- chore: clean up stale worktree artifacts (.jcode, .ntm, release tarballs)
- feat: align with oh-my-pi hashline — all gap features
- fix: issues #66, #67, #68 + docs + clippy cleanup
- fix: issues #71, #72, #74 — DEL.BLK, Python find-block, generic errors
- chore: bump v0.8.0 — full oh-my-pi alignment + bug fixes

## [v0.7.8] - 2026-06-19
- feat: resolve all 12 open GitHub issues + v0.7.6 release
- fix: fast write is now default — no more temp files, no fsync
- fix: replace now never errors on ambiguity — warns and replaces first
- fix: hash suffix in SWAP/DEL/INS headers now validated against line content
- remove: replace command
- chore: bump to v0.7.8, remove replace command, clean up references
- Thanks: Claude.

## [v0.7.5] - 2026-06-18
- chore: update beads for v0.7.4 release
- test: comprehensive UTF-8 edge case tests for normalize_to_lf
- docs: document hashline guide command in README
- chore: bump to v0.7.5

## [v0.7.4] - 2026-06-18
- fix: normalize_to_lf corrupts multi-byte UTF-8 characters (#53)
- chore: bump to v0.7.4, fix Cargo.lock staleness

## [v0.7.3] - 2026-06-17
- fix: filter trailing empty line from read JSON output
- chore: bump to v0.7.3

## [v0.7.2] - 2026-06-17
- ci: update actions to latest versions for Node.js 24 support
- fix: show per-line hashes in read output, fix find-block hash display
- fix: cargo fmt
- chore: bump to v0.7.2

## [v0.7.1] - 2026-06-17
- feat: add hashline guide command
- docs: add Agent Integration section to README
- fix: HASHLINE_URL silent output with structuredContent.content[].text

## [v0.7.0] - 2026-06-16
- chore: bump to v0.7.0, fix CI checks
- chore: update Cargo.lock for v0.7.0

## [v0.6.0] - 2026-06-16
- feat: complete hashline migration to oh-my-pi compatible architecture
- fix: address clippy warnings and format issues
- fix: INS.TAIL trailing newline issue and normalize split/join everywhere
- fix: empty file handling in join_lines and MCP path
- docs: update README with comparison table, ASCII workflow, and current benchmarks
- docs: simplify comparison table to hashline vs str_replace only
- docs: simplify benchmark tables (remove throughput column)
- docs: benchmark table to 3-column feature-hashline-str_replace
- docs: fill benchmark table with hashline vs str_replace measurements
- chore: fix formatting, bump version to 0.6.0 for release
- cleanup: remove all oh-my-pi references; fill micro benchmark str_replace column
- fix: resolve clippy nonminimal_bool lint in prefixes.rs
- fix: apply cargo fmt to satisfy CI formatting check
- fix: restore handle_index, handle_annotate, handle_grep functions removed by rustfmt bug
- mcp: reduce tools to match CLI commands (read, patch, find_block only)
- fix: remove extra blank lines to satisfy CI rustfmt check
- Thanks: Claude.

## [v0.5.0] - 2026-06-14
- docs: simplify benchmark table in README
- docs: rewrite benchmarks in English with ASCII flow diagrams
- feat: add stale anchor recovery and repair heuristics inspired by oh-my-pi
- fix: cargo fmt after ultracode workflow changes
- chore: bump version to v0.5.0
- refactor: remove broken hashline_watch, hashline_watch_capabilities, hashline_merge_patches
- Thanks: Claude.

## [v0.4.0] - 2026-06-14
- test(perf): #37 verify after_mutation seeds cache across sequential edits
- perf: #38 wire load_with_hash_cache into all mutation commands
- perf: #41 add xxh3 64-bit hash alongside xxh32
- feat: #43 stale-anchor auto-refresh — invalidate cache and retry once
- feat(api): #45 sticky Document in session cache
- feat(api): #40 streaming edit for large files
- feat(api): #44 range/region edit by content query
- feat(api): #46 diff-first workflow (hashline_apply_diff)
- feat(api): #39 batch mutation API
- feat(api): #42 compact output mode for hashline_read
- Fix PR #48 review issues + add fast paths to reach str_replace speed
- Add fast_edit benchmark to edit_comparison
- Add fast paths for range edits and content-query edits
- Add fast paths for indent range and patch single-edit
- Add indent range fast path for negative amounts (dedent)
- Add multi-op patch fast path and indent dedent fast path
- Cleanup: fix all clippy warnings and unused imports
- Add fast_from_hash and fast_fuzzy_resolve to fast_edit.rs
- run_fast_edit: add dry_run, guard mtime/inode support
- run_fast_insert: add dry_run, guard mtime/inode support
- Complete fast_* migration: all commands support guards, dry-run, raw hash, fuzzy, mixed indent
- Remove restrictive conditions from fast paths - all commands use fast_* as default
- Move fast_edit.rs to crate::fast module
- Remove dry_run/guard conditions from fast path - handled by run_fast_edit internally
- feat(fast): add interpret_escapes, receipt, audit_log to fast path
- fix review findings: remove fast path guards, fix receipt ordering, complete move receipt, align interpret_escapes
- fix: gate unix-specific MetadataExt behind #[cfg(unix)] for Windows build
- refactor: merge fast path into unified hashline with Document pipeline fallback
- feat: all operations use fast path as default, remove feature guards
- chore: bump version to v0.4.0 for fast path migration
- style: cargo fmt --all to fix CI formatting check
- fix: cargo fmt after merge resolution
- Thanks: Claude.

## [v0.3.11] - 2026-06-11
- fix: harden release.yml for Windows CI resilience (#36)

## [v0.3.10] - 2026-06-11
- fix: hashline_symbol scope returning empty results; find-block failing on Verse files (#36)
- chore: bump version to 0.3.10
- Thanks: Claude.

## [v0.3.9] - 2026-06-11
- fix: handle in-use binary on Windows upgrade (#34)
- Thanks: Claude.

## [v0.3.8] - 2026-06-11
- fix: handle in-use binary on Windows upgrade (#34)
- Thanks: Claude.

## [v0.3.7] - 2026-06-11
- fix: update line-shift benchmark to respect fuzzy relocation radius
- Thanks: Claude.

## [v0.3.6] - 2026-06-10
- fix: upgrade path on Windows (#33) + missing MCP dispatch (#32)

## [v0.3.5] - 2026-06-10
- chore: bump to v0.3.5 (include Cargo.lock)
- chore: bump to v0.3.5 (with Cargo.lock)

## [v0.3.4] - 2026-06-10
- fix: robust error handling and diagnostics in install.ps1
- chore: bump to v0.3.4

## [v0.3.3] - 2026-06-10
- fix: Windows .sha256 upload - use Out-File and single glob pattern
- chore: bump to v0.3.3

## [v0.3.2] - 2026-06-10
- fix: use unambiguous ${var}.suffix syntax in PowerShell scripts
- fix: resolve version scoping in install.ps1, add Intel Mac to release matrix
- chore: bump to v0.3.2

## [v0.3.1] - 2026-06-10
- Maintenance release.

## [v0.3.0] - 2026-06-10
- feat: implement hashline_grep CLI + MCP tool
- feat: implement hashline_annotate CLI + MCP tool
- chore: remove stray sidecar temp files from commit
- feat: implement hashline_explode, hashline_implode, hashline_watch MCP tools
- feat: implement hashline_find_block CLI + MCP tool
- feat: implement remaining Phase 1 MCP tools (map, symbol, callees, from_diff, merge_patches)
- feat(phase2): extract SessionState into public session_cache module with LRU + stats
- fix: remove stray sidecar temp files
- feat(phases3-5): daemon mode + HASHLINE_SOCKET routing + MCP proxy
- fix CI/CD: resolve clippy lints, formatting drift, and rustc nightly breakage
- fix: cfg(unix) guards for Windows cross-compile CI
- fix: suppress unused lock_file warning on Windows (clippy -D warnings)
- fix: cfg(unix) guard get_socket_env (dead on Windows clippy -D warnings)
- chore: bump to v0.3.1, update README tool counts
- Thanks: Claude Opus 4.8.

## [v0.2.2] - 2026-06-07
- remove .hashline/skills workflow pack logic (unused)
- remove broken submodule benchmark/fixtures/repo (no URL configured)
- delete LICENSE-APACHE (MIT only)
- fix: cargo fmt --all to fix CI formatting issue in error.rs
- chore: bump version to 0.2.2
- fix: regenerate Cargo.lock after version bump (fixes --locked CI failures)

## [v0.2.1] - 2026-05-24
- feat: AI-friendly output, fuzzy relocation, port install-mcp to shell
- feat(cli): trim 17 commands; focus on read/edit core (ffs handles search)
- feat: rename linehash → hashline (binary, crate, MCP, configs, docs)
- chore: remove dead code (SearchDocCache), drop unused deps
- bench: rewrite bench-features.sh for 13 current commands; add fresh results
- fix: clippy + rustfmt (CI)
- chore: delete stale plan docs; refresh benchmark results
- chore: publishable metadata + LICENSE files (v0.1.11)
- feat: split into library + binary (v0.2.0)
- fix(orchestration): move run_command block above test mod
- feat: SHA-256 backward-compat anchors behind feature flag (v0.2.1)
- bench: add feature benchmark results for v0.2.1
- bench: add hashline vs sed (str-replace) comparison
- bench: integrate sed/str-replace comparison into bench script
- fix(install.ps1): strip UTF-8 BOM so `irm | iex` parses on Windows PowerShell 5.1
- fix(install.ps1): unblock Windows install end-to-end (TLS 1.2, $home, ASCII)

## [v0.1.10] - 2026-05-23
- Add full-feature benchmark table and reproducible bench script
- bench: upgrade benchmark suite with throughput, scaling, and search_bench
- perf: zero-copy edit, streaming grep, faster trigram lookups
- perf: streaming grep --json/--ndjson, FxHashMap for trigram index
- perf(grep): batch ndjson writes via per-line scratch buffer
- perf(load): wire up Document::load_with_hash_cache in read-only commands
- perf(document): swap LineRecord.content from Arc<str> to Box<str>
- perf(output): fast-path JSON string serializer via memchr3
- fmt: rustfmt fixture vec literal
- feat(install): add Windows install.ps1 for `irm | iex` install
- ci(release): fix macOS runner labels for GitHub Actions (#18)
- chore: bump version to v0.1.10
- chore: update Cargo.lock after version bump
- fix(release): set fail-fast true to cancel all jobs when any fails
- fix(release): remove linux-aarch64 from build matrix
- fix(release): restore fail-fast: false to allow all builds to complete
- fix(release): add 'if: always()' to release job so it runs even when builds fail
- fix(release): add concurrency control and remove if:always() to fix stuck workflow runs
- fix(release): add workflow_dispatch for manual trigger
- fix(release): remove macos-x86_64 from build matrix due to stuck runner
- Thanks: Devin AI, Claude Opus 4.7.

## [v0.1.9] - 2026-05-17
- Fix release/UX issues found during v0.1.8 smoke test

## [v0.1.8] - 2026-05-16
- feat: support multi-line content in linehash_insert
- fix: use sort_by_key instead of sort_by for clippy
- refactor: remove obsolete optimization plans and project metadata files
- chore: remove obsolete skill documentation and file write hook
- feat: add benchmark framework for linehash performance evaluation
- feat: enhance benchmark framework with repository configuration and task definitions
- fix: unblock build by importing index helpers and accepting &Document in resolve_read_anchors
- chore(clippy): clean up workspace warnings to gate CI with -D warnings
- perf(stats): compute collision_pair_count in closed form, cap pairs sample
- feat(outline): guard input size before invoking tree-sitter
- Resolve outline merge conflicts
- feat(output): compact JSON default, --pretty opt-in, dry-run receipts, NDJSON
- fix(atomic_write): handle bare relative paths without parent dir
- perf(lang): thread-local tree-sitter Parser cache + consolidate language map
- perf: parallel line hashing + buffered stdout/stderr
- perf(read): zero-clone streaming JSON / NDJSON output
- perf: split parse_document_content into sequential/parallel paths
- bench: add 2026-05-16 local feature + benchmark report
- Add latency roadmap beads
- feat: latency roadmap Tier 1 & Tier 2 implementation with validation
- Close all 7 open beads: zero-copy LineRecord, SIMD grep, hash sidecar cache
- Fix compiler warnings: remove unused content_len, allow dead_code on invalidate
- Fix CI: add hash_cache mod to benches, fix clippy useless_conversion, apply rustfmt
- Fix Windows CI: add retry loop for file persist (ACCESS_DENIED race)
- Fix Windows CI: exponential backoff + direct-write fallback for persist race
- Fix Windows CI: use SeekFrom instead of rewind for Windows compat
- Fix Windows CI: import Seek trait for Windows persist fallback
- Fix Windows CI: suppress unused variable in fallback match arm
- Fix Windows CI: drop mmap before atomic_write to prevent error 1224
- Thanks: Claude Opus 4.6, @Copilot.

## [v0.1.7] - 2026-04-12
- chore(readme): adjust section README
- chore(benchmark): add new benchmark
- polish: add explicit AC, test obligations, and failure modes to all instant-grep beads
- fix: Add T9/T10→T11 explicit blockers, add edge case comments to search beads
- docs: add instant-grep plan and polished beads (21 tasks)
- feat(search): T7 - IndexStore persistence layer
- feat(search): T8 - Auto-index on read
- T9: Regex to Trigram Decomposition
- T10: Candidate Filtering Using Masks
- T11: Full Regex Verification on Candidates
- T12: CLI grep Auto-Uses Index + --no-index Flag
- T13: MCP tool_grep Uses Index Automatically
- T14-T17: Incremental cache, stats, benchmarks, docs for trigram search
- Close trigram search beads T9-T17
- Close remaining T-beads
- Close F-beads: plan compliance, code quality, scope fidelity all verified
- cleanup: fix _Dot variable name, remove verify_line (unused), add #[allow(unused)] for API re-exports
- Optimize render() loop: eliminate index check per iteration
- edit: pre-build index before single-line resolve to avoid double-build
- perf: benchmark refresh - 100k mutate_render improved 50%, edit 55% gap closed vs naive
- style: run cargo fmt for CI consistency
- style: add allow(unused) to suppress pre-existing clippy warnings in search module
- fix clippy: add allow(unused) to search module, fix redundant closure, rename _Dot
- revert: use linear grep by default
- perf: optimize linear grep with fast path for simple patterns
- perf: add SearchDocument fast-path for grep (skip hash computation)
- feat: add server mode for persistent document cache
- Integrate auto-start daemon into MCP server
- Fix ensure_daemon_running to use shell for proper backgrounding
- Fix dead_code warnings in server.rs
- style: apply rustfmt to all files
- fix: use std::io::Error::other instead of Error::new
- fix: make server module Unix-only and guard cfg usage
- fix: unblock cross-platform clippy and bench builds
- fix: remove windows-only dead import in grep command
- fix: strip CR from grep JSON output on CRLF files

## [v0.1.6] - 2026-04-01
- Downgrade recoverable linehash rejections in logs
- linehash-5s0 tighten MCP read workflow and mutation guidance
- Fix dashed range hint routing
- linehash: share CLI and MCP orchestration for linehash-261.3
- linehash-261.2 Centralize destructive risk assessment
- linehash-128 Close implemented MCP cache bead
- linehash-261.1 Package markdown workflow packs
- linehash-261 Close Claude Code integration epic
- linehash-3qi Codify MCP watch streaming limits
- linehash-2lk Reduce test-only UBS warning inventory
- ci: stabilize release target runners
- fix: resolve clippy regressions
- fix: normalize workflow source paths
- fix: harden macOS install and release

## [v0.1.5] - 2026-03-30
- Add tracing and harden find-block brace scan
- Log installed linehash runs to a file
- Harden MCP install path and cover ranged edits
- fix: gate unix-only test imports for windows clippy
- fix: normalize symlink test path on macos

## [v0.1.4] - 2026-03-29
- Support ranged delete and multiline range edits
- Handle timestamped unified diff headers

## [v0.1.3] - 2026-03-29
- feat: auto-install MCP providers from installer
- fix: satisfy clippy in install host loop
- Thanks: Claude Opus 4.6.

## [v0.1.2] - 2026-03-29
- fix: use GitHub release version in install summary instead of binary version
- feat: optimize linehash IO and add auto-installing MCP server
- Thanks: Claude Opus 4.6.

## [v0.1.1] - 2026-03-26
- chore(docs): init docs
- docs(agent): added `AGENT.md`
- docs(agent): update `AGENT.md` with additional details
- docs(agent): enhance `AGENT.md` with new sections and clarifications
- docs(PLAN): add comprehensive module implementation specifications and detailed algorithms for line hashing and document loading
- docs(agent): introduce commit discipline guidelines in `AGENTS.md`
- feat: add .gitignore for local config and caches; create initial issues.jsonl with linehash v1 implementation tasks
- chore: remove obsolete implementation plans for linehash from `plan-claude.md` and `plan-codex.md`
- feat: bootstrap linehash workspace and command framework
- chore: add core crate manifest
- feat: add linehash foundation modules
- feat: add test harness and fixtures
- feat: add anchor parsing and resolution
- feat: add shared read and index formatters
- feat: implement read-side CLI commands
- feat: add shared mutation primitives
- feat: implement edit command
- feat: implement insert/delete commands and strengthen error hints
- test: validate optimistic concurrency guards
- feat: implement patch command
- chore: remove commit discipline section from AGENTS.md
- fix: harden atomic writeback safety
- feat: implement stats command
- feat: add mutation receipts and audit logging
- feat: implement from-diff compiler
- feat: implement indent command
- feat: implement find-block command
- feat: implement explode workflow support
- feat: implement watch command and validate README UX
- feat: add move command and hash benchmark target
- feat: implement swap and improve stale-anchor diagnostics
- feat: implement implode command for reconstructing exploded files
- feat: add snapshot coverage for stable CLI output
- fix: update watch test expectation
- chore: format core modules and sync bead state
- chore: close release hardening epic
- test: add acceptance coverage for swap and newline preservation
- test: cover stale and ambiguous edit anchors
- test: format ambiguous edit anchor assertion
- docs: clarify hash computation details in README
- docs: validate README workflows and fix patch dry-run wording
- fix: format patch dry-run message
- test: snapshot stale and ambiguous edit errors
- docs: improve README SEO positioning
- docs: restore and document node poc
- test: add comprehensive performance benchmarks
- perf: optimize core operations and refresh benchmarks
- refactor: enhance performance metrics and update benchmark results
- test: add edit benchmark matrix and reports
- test: enhance benchmark scenarios and reporting
- refactor: streamline document line management and rendering
- refactor: enhance receipt handling in document commands
- refactor: simplify line management and update benchmarks
- add release workflows and installer
- fix: resolve CI lint failures
- test: update newline detection in JSON parsing test
- test: format newline fixture assertion
- test: stabilize watch and snapshot CI checks
- fix: update file watching to use the parent directory
- refactor: update file watcher to use PollWatcher
- Revert "refactor: update file watcher to use PollWatcher"
- test: ignore flaky tests on macOS for file watch functionality
- docs: add linehash editing guidelines to AGENTS.md
- perf: add incremental short-hash index maintenance
- Revert "perf: add incremental short-hash index maintenance"
- docs(AGENTS.md): rewrite linehash section with comprehensive documentation
- docs(AGENTS.md): add why CLI documentation and commit discipline
- chore: update AGENTS.md to use scope
- feat: add workflow guidance and benchmark reporting
- perf: isolate 100k benchmark hotspots
- chore: cargo fmt and update benchmark results
- fix: resolve clippy warnings (if_same_then_else, iter_cloned_collect)
- Thanks: Claude Opus 4.6.

## Thanks

Thanks to everyone who contributed across releases: @quangdang46, Claude Opus 4.6, @Copilot, Devin AI, Claude Opus 4.7, Claude Opus 4.8, Claude, Dang Tran Quang, raphaelbahat, @christensenjairus, Jairus Christensen, Paul Dmitryev.
