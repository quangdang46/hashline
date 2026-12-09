# hashline CLI Contract (for thin-wrapper integrations)

The single source of truth for hashes, staleness, and recovery is the **hashline Rust binary**
(`crates/core`). The `integration/pi-hashline` and `integration/opencode-plugin` packages are
pure subprocess glue — they spawn this binary and translate arguments/output. This document
pins the exact contract both wrappers depend on. Golden fixtures live in `integration/fixtures/`.

**Minimum binary version: `0.9.12`** (const `MIN_HASHLINE_VERSION` in both wrappers).

---

## 1. `read`

### Text mode (default)
```
[<path>#<4hex>]
N:hhhh|content
...
```
- `[path#HASH]` header: 4-hex file-content hash (top 16 bits of xxh3-64).
- Each line: `LINE:4hex|content`. `4hex` is the per-line short hash (xxh32 low 16 bits,
  position-seeded for symbol-only lines — see `crates/core/src/hash.rs`).
- Lines are 1-based.

### `--json`
```json
{ "hash": "5db5", "path": "/abs/or/rel", "lines": [{"n":1,"hash":"9b12","content":"..."}, ...] }
```
`lines` omit the trailing empty line of a newline-terminated file. `hash` is the file tag.

### Errors
- Missing file → exit 1, stderr `Error: I/O error: ...` / `Hint: ...`.
- Binary file → exit 1, `Error: file '...' appears to be binary ...`.
- Non-UTF-8 → exit 1, `InvalidUtf8`.

---

## 2. `patch`

### Invocation
```bash
hashline patch <file> <patch-string>
hashline patch <file> -                # patch string from stdin
hashline patch <file> '<patch>' --dry-run
hashline patch <file> '<patch>' --json
hashline patch <file> '<patch>' --emit-anchors   # opt-in (issue #119): append full fresh anchors
HASHLINE_RETURN_ANCHORS=1 hashline patch <file> '<patch>'  # same via env (MCP: return_updated_anchors=true)
```

### Op syntax (anchor format `N:hhhh`; v1 `N:hh` still accepted)
| Op | Meaning |
|----|---------|
| `SWAP N:hhhh:` +body | Replace line N (hash-validated) with body |
| `SWAP N..M:hhhh:` +body | Replace range N..M with body |
| `DEL N:hhhh` | Delete line N |
| `DEL N..M` | Delete range |
| `INS.PRE N:hhhh:` / `INS.POST N:hhhh:` / `INS.HEAD:` / `INS.TAIL:` +body | Insert body |
| `SWAP.BLK N:hhhh:` / `DEL.BLK N:hhhh` / `INS.BLK.POST N:hhhh:` | Block ops (language-aware) |
| `CUT N..M [@name]` / `PUT [@name] <N:` | Named-register move (0.9.1+) |
| `*** Begin Patch` / `*** End Patch` envelope | stdin multi-op (ignored if present) |

Body rows are `+TEXT`; `+` alone = blank; `++`→`+`, `+-`→`-` escapes.

### Structured JSON patch (`--input-format json`; MCP `operations`)
Same operations as the text DSL, as a JSON document — no `+`-prefix
escaping, schema-validated per operation (a bad field rejects the patch
and names the 1-based operation index):
```bash
hashline patch <file> --input-format json - <<'JSON'
{"operations": [
  {"op": "swap", "line": 5, "hash": "abcd", "lines": ["new line"]},
  {"op": "delete", "line": 10, "hash": "1234"},
  {"op": "insert", "at": "after", "line": 3, "hash": "5678", "lines": ["x"]},
  {"op": "insert", "at": "bof", "lines": ["header"]}
]}
JSON
```
Ops: `swap` {line, hash?, lines}, `swap_range` {from, to, hash?,
`end_hash`?, lines}, `delete` {line, hash?}, `delete_range` {from, to,
hash?, `end_hash`?}, `insert` {at: before|after|bof|eof, line?, hash?,
lines}, `replace_block` {line, hash?, lines}, `delete_block` {line,
hash?}, `insert_block_after` / `insert_block_before` {line, hash?,
lines}. `hash`/`end_hash` are 2-hex (v1) or 4-hex (v2) anchors; an op
without `hash` anchors by bare line number and warns like the DSL
(`--strict` rejects it). `swap` with `lines: []` deletes the line; an
empty `insert` payload is ignored. CUT/PUT register moves are text-DSL
only. MCP: pass `operations` (the array) instead of `patch`; exactly one
of the two is required. MCP `request_id` (client-chosen, e.g. a UUID)
makes a retry safe: repeating the same `request_id` with the same
arguments returns the first result without re-applying; reusing it with
different arguments is an error.

### Exit codes (VERIFIED empirically against release binary >= 0.9.12)
### Default (compact) output — since 0.9.12 (BREAKING)
Success:
```text
OK <path>#<4hex> edits=<n> changed=<n>
~<line>:<hhhh>|content      # modified
+<line>:<hhhh>|content      # inserted
-<line>                   # deleted
```
Opt-in fresh anchors (issue #119) — `--emit-anchors`, `HASHLINE_RETURN_ANCHORS=1`,
or MCP `return_updated_anchors: true` appends the full `read`-compatible listing
after the summary (compact) or an `updated_anchors: [{n, hash, content}]` array
(`--json`), so follow-up edits reuse anchors without an extra `read`. The MCP
`patch` tool returns that listing by default; the CLI flag stays opt-in:
```text
OK <path>#<4hex> edits=<n> changed=<n>
~<line>:<hhhh>|content      # modified (as above)
[<path>#<4hex>]
N:hhhh|content              # every line, fresh anchors
...
```
`write`: `OK <path>#<hash> lines=<n>`. `remove`: `OK <path>`. `rename`: `OK <src>><dst>`.
`patch --json` `changed` rows are `{type, n, hash, content}` (`deleted` rows are `{type, n}`) — the line-number key is `n` everywhere in JSON output, matching `read`/`search`/`verify`/`updated_anchors`.
Opt-in file lock: `patch --lock` (or `HASHLINE_LOCK=1`, or MCP `patch` `lock: true`) holds an exclusive lock on the target file across load → apply → write → verify, closing the residual concurrent-write race the drift check cannot. A contended lock fails with `FILE_LOCKED` after ~5s instead of waiting forever. Unix uses `flock`; other platforms use a lockfile in the system temp dir keyed by the canonical path, with stale files (older than 60s) stealable so a lock can never block later patches permanently.
`find-block`: `OK file=<p> lang=<l> lines=<n> file_lines=<t>` + block lines. Use `--verbose` for the old full-file dumps.
Errors (stderr, exit 1):
```text
ERR KIND key=val...
HINT <teaching hint>
REPORT https://github.com/quangdang46/hashline/issues
```
`KIND` values match the `--json` kind list above (`STALE_ANCHOR file= line= expected= actual=`,
`EMPTY_PATCH reason=`, `HASH_NOT_FOUND hash= file=`, `AMBIGUOUS_HASH hash= count= lines= file=`,
`INVALID_ANCHOR anchor=`, `BINARY_FILE`, `IO`, ...). Legacy `Error:`/`Hint:` text is the
`--verbose` form; wrappers should accept both.

The `REPORT` line is **optional and only present for errors that look like a hashline defect**
(unexpected I/O kinds, serialization/parse failures, internal invariant breaches). Routine,
user-actionable errors — stale anchors, missing files, bad anchors, rejected patches — omit it
deliberately, so do not treat its absence as an error. It never appears on its own: an error has
`HINT` (or is a bare `ERR KIND`), and `REPORT` follows.
- `0` — success, no-op patch, or `*** Abort`. stdout = data; stderr = diagnostics.
- `1` — **any error**, including logical ones: stale anchor, empty patch, invalid anchor,
  ambiguous hash, infrastructure failure (I/O, invalid UTF-8, binary file).
  **Wrappers must treat exit 1 as "something failed" and classify stderr.** Accept both compact
  `ERR KIND ...`/`HINT ...` and verbose `Error:`/`Hint:` forms; do NOT assume exit 0 == recoverable.

### Stale anchor (the critical case — verbose form; compact is `ERR STALE_ANCHOR file= line= expected= actual=`)
```text
Error: line 2 content changed since last read in <path> (expected hash 5b12, got 38f9)
Hint: re-read the file with `hashline read <file>`; ...
```

### `--json` errors
```json
{ "kind": "STALE_ANCHOR", "error": "line 2 content changed ...", "hint": "...", "command": "patch", "report_url": null }
```
`report_url` is a string (the issues URL) only for errors that look like a hashline defect — the
same set that emits the compact `REPORT` line — and `null` otherwise.
`kind` values: `STALE_ANCHOR`, `STALE_FILE`, `NOOP_LOOP`, `EMPTY_PATCH`, `AMBIGUOUS_HASH`,
`HASH_NOT_FOUND`, `INVALID_ANCHOR`, `BLOCK_UNRESOLVED`, `BINARY_FILE`, `INVALID_UTF8`,
`FILE_NOT_FOUND`, `MISSING_SNAPSHOT_TAG`, `CANNOT_RECOVER`, `CLIPBOARD`, `IO`, `PATCH_FAILED`.

### `--dry-run`
Prints a unified-diff-like snippet to stdout (`@@ -- ++ @@` + `-old`/`+new` lines);
`--dry-run --json` emits `{success, file, dry_run, edits_applied, diff:[...]}`.

---

## 3. `write` / `remove` / `rename` / `find-block` / `search` / `verify` / `stats`

- `write <file> <content> [--force] [--json]` → JSON `{path, hash, lines:[...]}`.
- `remove <file> [--json]` → removes file.
- `rename <src> <dst> [--json]` → moves file.
- `find-block <file> <anchor> [--json]` → JSON `{file, line_count, language, block_lines:[{n,hash,content}]}`.
- `search <file> <pattern> [--regex] [--ignore-case] [--limit N] [--json]` → text `OK file=<p> matches=<n> file_lines=<t>` + `N:hhhh|content` rows; JSON `{file, hash, match_count, matches:[{n,hash,content}]}`.
- `verify <file> N:hhhh ... [--json]` → text `OK file=<p> checked=<n> ok=<n> stale=<n> missing=<n>` + one `N:hhhh OK|STALE actual=zzzz|MISSING` row per anchor; JSON `{file, hash, checked, ok, stale, missing, results:[{n,hash,status,actual}]}`. Prints the full report, then fails with `STALE_ANCHOR` (first stale) or `HASH_NOT_FOUND` (first missing).
- `stats <file> [--json]` → text `OK <path>#<hash> lines=<n> bytes=<b> newline=lf|crlf|cr bom=yes|no trailing_newline=yes|no`; JSON `{file, hash, line_count, bytes, newline, bom, trailing_newline}`. No per-line hashing.
- `outline <file> [--json]` → text `OK file=<p> lang=<rust|python> definitions=<n> file_lines=<t>` + one `N:hhhh kind name` row per definition (document order, nested definitions included); a `WARN ...` line follows the header when the file has syntax errors. JSON `{file, hash, language, line_count, definitions:[{n,hash,kind,name}], warning?}`. Rust and Python only — any other extension fails with `UNSUPPORTED_LANGUAGE`, never a partial outline.
- `snapshot <file> [--json]` → records the current content as a durable snapshot under `~/.hashline/snapshots` (`HASHLINE_SNAPSHOT_DIR` overrides); text `OK <path>#<hash> snapshot=<hash>`; JSON `{file, hash, snapshot, recorded_at}`.
- `snapshots [file] [--json]` → lists retained snapshots, newest first; text `OK snapshots=<n>` (or `OK file=<p> snapshots=<n>`) + one `  <hash> <path> recorded_at=<ms>` row per snapshot; JSON `{snapshots:[{file, hash, recorded_at}]}`.
- `snapshot-restore <file> <hash> [--from <hash>] [--lock] [--json]` → restores the file to the snapshot; text `OK <path>#<hash> restored=<hash>`; JSON `{file, hash, restored}`. Fails with `HASH_NOT_FOUND` when the snapshot does not exist for the file, and with `STALE_FILE` when the file changed outside the snapshot history (unless `--from` asserts the current file tag). The restored text keeps the file's newline style and BOM; the write is atomic with post-write verification.
- MCP exposes all of the above as tools (`read`, `patch`, `write`, `find_block`, `search`, `verify`, `remove_file`, `rename_file`). The MCP `patch` tool returns the full fresh anchor listing by default (pass `return_updated_anchors: false` to opt out; dry-run never returns it).
- MCP transport: JSON-RPC 2.0 over stdio and Unix sockets (newline-delimited or `Content-Length` framed input; responses are newline-delimited) and HTTP.
- MCP resources: `resources/list` returns the files this server has seen as `hashline://file/<path>` resources (`{uri, name, description, mimeType: "text/plain"}`); `resources/read` with `{"uri": "hashline://file/<path>"}` returns `{contents: [{uri, mimeType: "text/plain", text}]}` where `text` is the same anchored `[path#HASH]` + `N:hhhh|content` listing as `read`. The path in the URI is percent-encoded (`#`, `?`, spaces, non-ASCII as `%XX`; `/` kept as separator). A malformed URI or a missing file is a JSON-RPC `-32602` error.
- MCP roots: when the client declares the `roots` capability in `initialize` (`capabilities.roots`, optionally with `listChanged: true`), the server asks for the workspace roots with a server-initiated `roots/list` request (lazily, at the first `resources/list`; up to 5s, then it answers unscoped) and `resources/list` only advertises files under a known root; a `notifications/roots/list_changed` notification marks the cached roots stale so the next `resources/list` re-asks. Only `file://` root URIs are kept; anything else is dropped. Roots are advisory, not access control: tools and `resources/read` are not restricted by roots. Not available over HTTP (one request/response, no channel): roots are never fetched there and `resources/list` stays unscoped. The server does not advertise a roots capability in `initialize` — roots is a client capability.
- MCP prompts, cancellation, progress: `prompts/list` returns three static prompts (`edit-with-anchors`, `multi-file-edit`, `find-and-patch`) that reference only the real tool names and the `N:hhhh` anchor format; `prompts/get` fills `{arg}` placeholders (missing required argument or unknown name is `-32602`). A client may cancel a request with a `notifications/cancelled` notification (`{"params": {"requestId": <id>}}`); a request cancelled before it starts answers `-32800` without executing, and a request cancelled mid-flight in the streaming patch write loop or a large `read`/`resources/read` aborts with `-32800` — the streaming patch write is atomic, so a cancelled patch leaves the file unchanged. NOT interruptible mid-flight: the load+hash pass before streaming, the MCP `patch` normal apply path, `search`, and `verify` (a cancel arriving while they run is answered only once they return, or before they start if queued). A `progressToken` supplied in a request's `params._meta` makes long `read`/`resources/read` operations and streaming patches emit `notifications/progress` (`{progressToken, progress, total}`) every 4096 lines plus a final `progress == total` tick; no token means no progress notifications, and progress is not available over HTTP (one response per request). `initialize` advertises `prompts: {}`; protocolVersion stays `2024-11-05`.

---

## 4. stdout/stderr contract (all commands)

- **stdout = data only** (file content, JSON, diff).
- **stderr = diagnostics** (warnings, `Error:`/`Hint:` on failure).
- `--json` errors also go to **stderr** as a single JSON object.

---

## 5. Anchor format (must match across read + patch)

`LINE:4hex` — 4 lowercase hex chars, xxh32 (low 16 bits) of the line content
(`trim_end`), position-seeded (line number as xxh32 seed) **only for symbol-only lines**
(no alphanumerics). Content lines keep seed-0. See `crates/core/src/hash.rs`.

Wrappers must render `N:hhhh|content` / `N:hhhh` and parse both `N:hhhh` and legacy `N:hh` — never invent a different
anchor alphabet. A golden fixture (`integration/fixtures/read-json.json`) pins this.
