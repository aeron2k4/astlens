# astlens

A small, fast MCP server in Rust for AST-aware code navigation. It uses
tree-sitter to find symbols and trims file contents to fit a token budget, so
AI coding agents can explore large codebases without reading whole files.

Landing page: <https://aeron2k4.github.io/astlens/>

Supported languages: Rust, Python, JavaScript, TypeScript/TSX, Go, C, C++, Java,
C#, GDScript, Ruby, Lua (`.lua`), PHP (`.php`), Kotlin (`.kt`, `.kts`), Swift
(`.swift`), Dart (`.dart`). `.h` headers are parsed as C, or as C++ when C fails.

## Performance

Historical baseline: on the Go 1.27.3 standard library (8,236 source files, 82 MB), with a warm cache:

- `search_symbols`: 15 ms; after a restart, 96 ms from the on-disk store
  versus 2.4 s cold.
- `find_references`: 13 ms. It skips 49% of the lines a whole-word
  `grep -w` matches: comments, strings, docs, and files in languages it does
  not parse (assembly, ...), which can hold real uses.
- `search_text` over every text file: 37 ms median for a whole-word query,
  32 ms for the regex `TODO|FIXME|XXX`.
- Outlines use 81% fewer tokens than full source; reading one function costs
  a median 0.9% of its file.
- `codebase_map` of the whole library: 240 ms, 120 symbols in 58 files within
  its default 2,000 tokens, 2,051 times fewer than every file's outline.
- The server answers `initialize` in ~3 ms. After searches over the whole
  corpus it holds ~240 MB resident with the on-disk store (~410 MB without).

Historical baseline: on the Linux kernel (66,075 files, 1 GB), a warm `search_symbols` over the
whole tree takes 179 ms, `find_references` 281 ms and `codebase_map` 3.5 s.
The server walks 20,000 files by default; raise `ASTLENS_MAX_FILES` for a tree
that large.

Capped walks keep a deterministic path-ordered prefix. On supported local
Linux filesystems, unchanged directory inventories may be reused briefly
across tool calls, invalidated by inotify events and reconciled every five
seconds. Unsupported filesystems, watch failures, gitdir indirections and
uncertain ignore rules fall back to a fresh scan. This is a path-list
optimization, not a transactional filesystem snapshot; source content is
validated separately by the parse cache.

Pre-fix development MCP measurements for the v0.10 cache work on Go 1.27.5
showed warm p50 search 15.05 → 6.03 ms, references 13.14 → 4.97 ms,
and map 247.62 → 19.63 ms. First search after restart slowed from
116.31 to 170.11 ms. See the benchmark methodology and limitations below.
The v0.10.1 patch verifies source bytes before any parse-cache reuse;
these historical latency figures do not describe the patched build.
The corrected Go measurements are 16.76 ms search, 14.90 ms references,
and 19.93 ms repeat map (about 12x faster than the earlier baseline map).

Full results for Go, CPython, tokio, the Linux kernel and VS Code are in
[`BENCHMARKS.md`](BENCHMARKS.md).

## Installation

There are four ways to get the binary. Whichever you use, the last step is
`astlens install`, which sets the server up in Claude Code, OpenCode and/or
Antigravity.

| Way                          | Binary lands in | Upgrade with                          |
| ---------------------------- | --------------- | ------------------------------------- |
| `scripts/install.sh`         | `~/.local/bin`  | `astlens update`                      |
| `cargo install astlens`      | `~/.cargo/bin`  | `cargo install astlens`               |
| `cargo install --git ...`    | `~/.cargo/bin`  | `cargo install --force --git ...`     |
| `cargo install --path .`     | `~/.cargo/bin`  | `cargo install --force --path .`      |

The first needs only `curl`; the three cargo ways need Rust 1.90 or later.
Prebuilt binaries exist for Linux x86_64, macOS (Apple silicon and Intel) and
Windows x86_64, which the script downloads; elsewhere it builds from source.
Linux and Windows assets are published together; macOS is added after its
own tests and build. If the macOS binary is pending, retry later or install
with Cargo.

### With the install script

```sh
curl -fsSL https://raw.githubusercontent.com/aeron2k4/astlens/main/scripts/install.sh | bash
```

It checks the release against `SHA256SUMS`, saves the binary as
`~/.local/bin/astlens` (`ASTLENS_BIN_DIR` to change) and adds that directory to
`PATH` if missing, through a marked block in the rc file of `$SHELL`. On
Windows, run it in Git Bash. It needs no `sudo`.

A specific release, or a build from source instead of a download:

```sh
curl -fsSL https://raw.githubusercontent.com/aeron2k4/astlens/main/scripts/install.sh | bash -s -- --version v0.9.0
curl -fsSL https://raw.githubusercontent.com/aeron2k4/astlens/main/scripts/install.sh | bash -s -- --from-source
```

`--from-source` needs `cargo`, and so does a platform with no prebuilt binary,
which the script builds for on its own. A build goes to
`~/.cargo/bin/astlens`, since cargo keeps it.

### With cargo, from crates.io

```sh
cargo install astlens
```

This puts the binary in `~/.cargo/bin`, which cargo does not add to `PATH` for
you.

### With cargo, from git

```sh
cargo install --git https://github.com/aeron2k4/astlens --tag v0.9.0 --locked
```

Same destination, `~/.cargo/bin`. Without `--tag`, cargo builds the tip of
`main`.

### From a clone

```sh
git clone https://github.com/aeron2k4/astlens.git
cd astlens
cargo build --release
./target/release/astlens --serve /path/to/project
```

To install that build instead of running it from `target`, use
`cargo install --path . --locked --force`, or run `scripts/install.sh
--from-source` inside the clone.

### Set up the client

Any of the above leaves an `astlens` on `PATH`. Then set up the client. Calling
`install` for Claude Code or OpenCode needs `jq` and `bash` for their guards;
Antigravity uses the `astlens` binary directly (on Windows, `winget install
jqlang.jq`):

```sh
astlens install
```

It detects Claude Code, OpenCode and Antigravity, setting up each one it finds.
Pass `--client claude`, `--client opencode`, `--client antigravity`, or
`--client all` to choose yourself. Restart the client afterwards.

### Updating

```sh
astlens update          # download the latest release over this binary
astlens update --check  # only report whether a newer one exists
```

`update` asks GitHub for the latest release, compares its tag with the
version running, downloads the asset for your platform and replaces the binary
that is running, after checking the download against the release's
`SHA256SUMS`. A checksum mismatch, a failed download or an unwritable directory
leaves the old binary in place. The asset has no version in its name, so the
command works the same whatever release is current.

A binary in `~/.local/bin` (installed by `scripts/install.sh`) is replaced. A
binary cargo installed, in `~/.cargo/bin`, is not: `update` prints the version
and the command to run instead, so cargo's record of what is installed stays
right. For a crates.io install, `cargo install astlens` again is enough to move
to a newer version; `--force` only redoes a build that has no newer version to
fetch, such as one from `--git` or `--path`, or rebuilds the version already
installed. A binary in `/usr` or `/opt` belongs to a package manager, and
`update` leaves it to that.

If both locations hold a copy, only the one running is updated, and the other
is named. Remove it with `cargo uninstall astlens` (a cargo copy) or by hand (a
`~/.local/bin` copy); `uninstall` removes only the binary it runs from.

`astlens doctor` reports the same facts without changing anything: the running
binary, its installer, the other copy, and whether `update` would replace it.

### What `install` changes

All of it is at user scope, so it applies to every project.

Claude Code:

- Registers the MCP server as `astlens`, with its tools always loaded.
- Writes the hook `~/.claude/hooks/astlens-guard.sh` and wires it in
  `~/.claude/settings.json`.
- Adds a short instruction block to `~/.claude/CLAUDE.md`.

OpenCode (v2):

- Adds the server to `mcp.servers.astlens` in `opencode.json` or
  `opencode.jsonc` in the OpenCode config directory, usually `~/.config/opencode`.
  Comments and other settings stay as they are; the file is copied to
  `opencode.json.bak` first. Its tools are exposed directly, not through Code
  Mode, as `astlens_<tool>`.
- OpenCode reads a global `opencode.json`, then `opencode.jsonc`, and a file's
  non-empty `mcp.servers` map replaces the earlier one entirely. The entry
  therefore goes into `opencode.jsonc` when that file lists servers, and
  otherwise into whichever file exists (`opencode.json` first). An astlens
  entry left in the other file by an earlier install is removed.
- Writes the plugin `~/.config/opencode/plugins/astlens-guard/` with the shared
  guard script.
- Adds a short instruction block to `~/.config/opencode/AGENTS.md`.

Antigravity:

- Registers `mcpServers.astlens` (`astlens --serve` with
  `ASTLENS_CLIENT=antigravity`) directly in `~/.gemini/config/mcp_config.json`
  (backing it up to `.json.bak`), using the native `antigravity_root` cache
  file so a single server process tracks the active workspace automatically.
- Writes the plugin `~/.gemini/config/plugins/astlens/` (`plugin.json`,
  `hooks.json` running `astlens guard --client antigravity`, and
  `rules/AGENTS.md`) with no Python, `jq`, or shell dependencies.

The hook and plugin block the model from reading or searching source files in
the session's workspace the usual way, and point it to the astlens tools
instead. They deny whole-file `Read`/`read`, the `Grep`/`grep` tool, and
commands such as `cat`, `grep` and `rg` on those files. A read or command
output limited to 300 lines (`ASTLENS_MAX_READ_LINES`) is still allowed, as are
non-code files and paths outside the workspace.

`astlens install --no-enforce` registers the MCP server only, with no hook,
plugin or instruction block.

## Usage

Once installed, the client starts the server itself, using the session's working
directory as the workspace root.

| Command                     | Effect                                                       |
| --------------------------- | ------------------------------------------------------------ |
| `astlens install`           | Set up Claude Code, OpenCode and/or Antigravity              |
| `astlens install --client antigravity` | Set up one client (`claude`, `opencode`, `antigravity`, `all`) |
| `astlens install --no-enforce` | Register the MCP server only                              |
| `astlens uninstall`         | Undo `install`, remove the `PATH` entry and the binary       |
| `astlens update`            | Replace this binary with the latest release                  |
| `astlens update --check`    | Only report whether a newer release exists                   |
| `astlens doctor`            | Report the running binary and how `update` treats it         |
| `astlens guard [--client ...]` | Run the PreToolUse guard hook over stdin                  |
| `astlens -s`, `--serve [ROOT]` | Run the server over stdio                                 |
| `astlens -h`, `--help`      | Show the help                                                |
| `astlens -v`, `--version`   | Show the version                                             |

A bare word names a command. `--serve` and the two display flags stay options
because the MCP client starts the server itself, and because `--help` and
`--version` are what every program's user already types. An older install
spelled `install`, `uninstall` and `update` as flags too; those spellings are
gone. A directory named after a command is served with `--serve <name>` or
`$ASTLENS_ROOT`.

`uninstall` keeps the parse cache in `~/.cache/astlens`. `update` is the
one command that uses the network.

## Tools

| Tool               | Purpose                                                                          | Access |
| ------------------ | -------------------------------------------------------------------------------- | ------ |
| `codebase_map`     | The symbols the rest of the code uses most, by file, within `max_tokens`         | read   |
| `get_file_outline` | Symbols in a file with signatures and line ranges                                | read   |
| `search_symbols`   | Ranked name search across the workspace (exact > prefix > substring)             | read   |
| `get_context`      | Rank task symptoms or search symbol/text clues and read relevant definitions in one budgeted response | read   |
| `read_symbol`      | Exact source of one or more definitions in a file, line-numbered                 | read   |
| `read_symbols`     | Batch exact definition reads across files with one shared token budget         | read   |
| `read_lines`       | A line range of a file, line-numbered, at most 400 lines per call                | read   |
| `replace_symbol`   | Rewrite or delete one definition without reading the file; rejects syntax errors | write  |
| `replace_text`     | Exact-text edits, each matching once, applied all or none; rejects syntax errors | write  |
| `replace_lines`    | Replace/delete a line range, guarded by the lines as they are now                | write  |
| `insert_symbol`    | Add code after/before a symbol or at the end of a file; rejects syntax errors    | write  |
| `read_file_pruned` | File text within `max_tokens`: full → bodies elided → outline → truncated        | read   |
| `find_definition`  | Experimental exact-position Rust definitions via a trusted local analyzer        | read   |
| `find_references`  | Uses of a symbol from identifier tokens (comments and strings skipped)           | read   |
| `symbol_call_graph`| Syntactic callers/callees with call expression locations and possible targets     | read   |
| `search_text`      | Literal or regex search over files, honouring `.gitignore`, skipping hidden ones | read   |
| `list_files`       | Files under a directory, honouring `.gitignore`                                  | read   |
| `changed_symbols`  | Symbols added/modified/removed by uncommitted changes or since a revision        | read   |
| `git_status`       | Working-tree status                                                              | read   |

Every tool carries all four MCP annotations as explicit booleans. `read`
means `readOnlyHint: true`. `write` means `readOnlyHint: false`, and
`destructiveHint: true` for the three that can delete code (`replace_symbol`,
`replace_text`, `replace_lines`). `insert_symbol` only adds, so
`destructiveHint: false`. No tool reaches the network: `openWorldHint: false`
throughout. `update` is a command, not a tool, and is the only thing that
does.

### Task-first workflow for coding agents

Choose the smallest operation that returns enough exact source to act on,
not an inventory of everything:

- When a known small file contains several relevant definitions, use
  `read_file_pruned` once with a token budget (full text if it fits). For
  known path/name pairs, batch `read_symbols`, or `read_symbol` for one.
- For precise names, use `get_context` mode `symbol`; for an exact error
  message or literal, use `text`; for a pattern, use `regex`. Use
  `text`/`regex` first for config/docs and other non-AST data: group distinctive
  key/value variants rather than passing a vague symptom.
- Use `get_context` mode `task` for vague **code** symptoms without precise
  clues. Pass distinctive technical keywords. If results identify the file
  but omit needed type/method bodies, switch to one small-file read or an
  exact symbol batch rather than repeatedly guessing names.
- After 2–3 retrieval calls, reassess. If the exact edit site and necessary
  context are clear, edit and test. Otherwise identify the specific missing
  fact and switch to focused retrieval. This is a checkpoint, not a call cap;
  changes spanning many modules may need more investigation.

Task mode ranks AST definitions using
lexical term rarity within the scanned scope, compound identifier anchors,
path/name affinity and co-occurrence in signatures and bodies. Invalid directory,
kind or regex errors are reported individually; valid sibling queries continue,
while unauthorized scopes or root changes fail closed. This is heuristic, not semantic binding or root-cause proof.
Literal/regex hits inside the same verified definition are grouped, with bounded match-line evidence. Distinct files and matching test-like regions can share the result budget rather than crowding each other out. Plain-text windows are merged where they overlap.
Unique exact symbol queries also return bounded same-file related definitions: referenced local callables and types, owner declarations, and callables mentioning a selected type. This is syntax-only evidence, not semantic resolution. Disable with `include_related: false` or request it in other modes with `include_related: true`.
Candidates are bounded and large definitions return **explicitly labeled
partial excerpts** with exact numbered source, signature and full declaration
range. Reuse an exact excerpt for `replace_text` or batch any missing exact
definitions with `read_symbols`; do not reread returned bodies.

Group related implementation and test clues into one request scoped with `dir`.
Start with `max_tokens` 2000–4000 and `limit` 2–3; increase only when the
missing evidence matters (the default budget is 4000). Task candidates use at most
about 700 tokens each. The default query mode is `symbol`; choose `text` for a
literal or `regex` for a regular expression.
Task lookup is bounded by file count, scan bytes and a cooperative deadline;
narrow the scope when search coverage is incomplete.

For example, discover a config parser, an exact error message and relevant
tests in one request (adjust paths and test names to the repository):

```json
{
  "queries": [
    {"query": "parse_config", "mode": "symbol", "dir": "src"},
    {"query": "invalid configuration", "mode": "text", "dir": "src"},
    {"query": "parse_config", "mode": "text", "dir": "tests"}
  ],
  "max_tokens": 2000,
  "limit": 2
}
```

For configuration or documentation, use literal/regex variants in one call
rather than task mode. For example, a timeout key may appear in several forms:

```json
{
  "queries": [
    {"query": "(?i)connect[._-]?timeout|CONNECT_TIMEOUT", "mode": "regex"},
    {"query": "connect timeout", "mode": "text"}
  ],
  "max_tokens": 2000,
  "limit": 3
}
```

When discovery points to a small file with several definitions or missing
type/method context, one `read_file_pruned` with a suitable budget is often
cheaper than another search. Inspect any elision/overflow notices before edits.
When the relevant files and names are already known, use `read_symbols`
instead of separate reads in each file:

```json
{
  "items": [
    {"path": "src/config.rs", "name": "parse_config"},
    {"path": "src/runtime.rs", "name": "start", "line": 42}
  ],
  "max_tokens": 2000
}
```

Omit `line` unless needed to identify the declaration by its starting line.
For both tools, inspect candidate, missing, ambiguity and budget notices.
Search candidates and optional syntax references are not proof of semantic
binding. Narrow an ambiguous query or request an exact path/name/line; do
not assume omitted results mean no matches. Neither tool invokes LSP.

Use `codebase_map` only when the architecture is unfamiliar (with `focus`).
Use `search_symbols` or `get_file_outline` for inventory, `search_text` for
raw matches, and `read_lines` for known missing ranges or snippets outside a
symbol. These are fallbacks, not steps required before editing. Reuse exact
source for edits; reread only changed source or specific missing evidence.
Use `replace_symbol` with a complete body and `expected_source`, or
`replace_text` with a unique exact snippet from the returned source. Test
the change. Keep scope and stale-write checks; use ordinary tools when
needed for non-code or unsupported files.

`replace_symbol` accepts optional `expected_source`: the exact source from
`read_symbol` (or a complete exact definition returned by a batched/context
lookup), without headers or line numbers, including indentation and attached
comments. A mismatch refuses the write, protecting edits made since that read.
Without it, the symbol is replaced using its current name and optional start line.
Edit locks serialize calls within one server process; the pre-write content check
is not an atomic compare-and-swap against external writers.

Syntax checks reject new parse errors only when the original file parses cleanly
in a supported language. They do not check types or compilation, and are skipped
for files that already have syntax errors.

`read_symbol` and `read_lines` refuse source output over 1 MiB instead of silently
truncating it. Request fewer symbols/lines or use `read_file_pruned`.
`max_tokens` is a soft estimate at roughly four bytes per token; `keep` preserves
requested bodies even above that budget, with an explicit overflow notice.

Files in other languages are plain text: `read_lines`, `read_file_pruned` (the
text, cut at `max_tokens`), `replace_text`, `replace_lines` and `insert_symbol`
at the end of the file work on them, without the syntax check.

`codebase_map` ranks files by PageRank over the names they mention and the
files defining them, then prints the best symbols of the best files, each under
the symbols enclosing it. A mention only counts where the language lets it
reach the definition: another file of the same language family, outside the
definition's function, past its `static`, `private` or unexported scope, and
qualified or imported the way the language needs (a Go package, a Python
module, a JavaScript import path, the owner of a method). A name defined once
per platform in one directory (Go build constraints, Rust `cfg`) counts once,
for its most common build. Private symbols (a Go lower-case name, a Python
`_name`, a Rust item without `pub`) score below public ones used as much, so
the map leads with what the rest of the code can call. `focus` takes files or
identifiers and ranks around them; `dir` limits the map to a directory. Explicit file/directory focus is selected before the file budget, even when a deep path lies outside the ordinary inventory prefix. Ignore rules and scope still apply; omitted focused paths are reported. Multi-package maps use bounded manifest-path entrypoint/module hints when the file budget is tight, and a small ranking prior for unfocused architecture maps. These hints are heuristic: AST mode never invokes Cargo or a language server.

### Experimental hybrid codebase map (Rust)

The default `codebase_map` is the fast, syntax-based map. For a trusted Rust
workspace, an experimental `mode: "hybrid"` samples call-expression definition
locations through an installed rust-analyzer, verifies source and target
snapshots, and blends a separate semantic ranking with the AST rank. This helps
distinguish same-named functions and aliases. It does not prove runtime trait
dispatch or resolve every relation; the first line reports coverage and fallback.
Larger hybrid maps reserve a bounded prefix for representative symbols in
verified connected files and show a few definition relationships within the
same token budget; small maps keep the ordinary score order.
No LSP process starts unless the request explicitly opts in and the user
provides a canonical trusted root, direct analyzer binary, Cargo and rustc
from the same approved toolchain, and a dedicated, configuration-free Cargo
home. The current freshness fence is Linux-only on supported local
filesystems; other platforms fall back to AST.

```sh
export ASTLENS_LSP_PROFILE=managed-full
export ASTLENS_LSP_TRUSTED_ROOT="$(pwd -P)"
export ASTLENS_LSP_RUST_ANALYZER="$(rustup which rust-analyzer)"
export ASTLENS_LSP_CARGO="$(rustup which cargo)"
export ASTLENS_LSP_RUSTC="$(rustup which rustc)"
export ASTLENS_LSP_CARGO_HOME="$(mktemp -d)"
```

Then call `codebase_map` with `{"mode":"hybrid","focus":["src/main.rs"]}`.

### Experimental exact Rust definitions

With the same explicit trust configuration, MCP `find_definition` accepts
an identifier position, not a symbol name. Example:
`{"path":"src/main.rs","line":12,"column":9,"encoding":"utf-8"}`.
Both coordinates are one-based, with UTF-8 byte columns by default; UTF-16
and UTF-32 are also accepted. The input must fall within an actual Rust
identifier token. Targets must be exact supported declaration names (or
an explicitly mutable simple binding); broad, generated or syntactically
ambiguous patterns remain unresolved. An optional `dir` narrows source and target scope, never
execution trust. Hidden, ignored, aliased and external targets are rejected.

The MCP text response contains JSON: provider, status, root-relative scope,
source and (only if resolved) target ranges, exact file SHA-256 and
snapshot-bound range identity, and workspace generation/document version
when available. Output ranges are zero-based half-open byte offsets; line
and UTF-8 byte-column values are one-based, with exclusive end. A matching
unique indexed declaration may include the structural symbol identity.
Ambiguous, unresolved, unsupported, out-of-scope, stale, disabled, warming,
busy, backoff, invalid position/response and other bounded failures are
explicit statuses; never choose a candidate just because it is first.
A unique validated source-level definition is not proof of runtime dispatch,
nor support for all generated, macro or virtual definitions.
A small bounded exact-byte syntax LRU (four entries, 16 MiB estimated
weight) avoids repeated parsing of unchanged files. It retains no semantic
answers or authority. Observed root/session retirement clears the cache; a
concurrent parse may retain bounded, non-authoritative syntax until a later
retirement.
Same-file source/target declarations share a syntax snapshot, then current
bytes, identity and workspace generation are rechecked after the RPC.
The direct tool uses the same single analyzer and trust/freshness checks as
hybrid map, with a five-second request deadline for startup, synchronization, one
query and validation; filesystem operations can exceed a deadline. The default AST tools do not start it.


The approved workspace is resolved using bounded offline Cargo metadata.
Workspace members/targets must remain inside the trusted root; unknown
nonmember local dependency graphs and custom configuration fail closed.
The dedicated Cargo home needs any dependencies required for offline tooling.
Registry contents and other trusted toolchain internals are not transactional.

Profile `off` (also the default when omitted) denies LSP before workspace
resolution, even with trusted-root settings. Use `managed-low` (640 MiB RSS
goal, 20s idle TTL, one analysis/priming worker) or `managed-full` (2048 MiB, 90s TTL,
with priming); Linux only. Explicit `ASTLENS_LSP_MAX_RSS_MIB` and
`ASTLENS_LSP_IDLE_SECS` may lower or adjust these within bounded ranges
(low: 32–768 MiB, 1–30s; full: 32–8192 MiB, 1–120s).
Malformed profile/settings fail closed. The RSS watchdog is implemented
with sampled Linux process-group RSS (~100ms between bounded censuses);
it is not an OS-enforced hard memory limit. Excess or an unobservable
census kills the group and enters a 60-second per-workspace cooldown.
Detected descendants outside the owned group quarantine future launches
for this MCP process; escaped processes cannot safely be signaled by the
group supervisor. Use only trusted cooperative analyzers/toolchains.

Only one analyzer may run in the process, including while an old child awaits
reaping. Each map samples at most 64 call sites in up to eight selected Rust
files, bounded by its enrichment deadline. A healthy analyzer may stay warm
for the selected profile's idle TTL independently of AST inventory or selected file
scope. A bounded recursive inotify fence covers the trusted workspace before
metadata is captured. New directories, changes to even unsampled source
files, root switches, trust/config changes, event overflow and watch loss
retire the generation. Unsupported/incomplete coverage falls back to AST.
This fence is not a filesystem transaction: mmap and mount changes may not
generate ordinary file events.

Hybrid maps need explicit selected Rust file or directory focus. Cold,
busy or indexing peers return AST fallback immediately; one epoch-bound
background warmup can prepare a trusted, visible source without querying.
A ready peer receives a separate 90ms enrichment budget. Any pending
readiness invalidates partial evidence. Closing MCP revokes the session
and joins its background warmup; root switches also revoke old work.
A bounded startup lifetime can span subsequent calls. Requests
validate authority, synchronize exact bytes with increasing document versions,
and poll readiness before querying. At most eight source documents
(512 KiB each) stay open. Endpoints are revalidated against their exact AST
snapshot and all semantic evidence discarded if the generation is stale at
final validation. No semantic edges are cached across calls.

Ordinary disk edits still retire the analyzer immediately by default. The
strict experimental path for direct `find_definition` is separately enabled with
`ASTLENS_LSP_INCREMENTAL_EDITS=1`; hybrid maps never wait for this acknowledgement and restart conservatively; an idle analyzer may then retain its process
for a completed in-place edit to one already-open regular Rust source inode. Checkout exclusively advances
the generation, reads and verifies confined actual bytes, sends a monotonic
document version, and requires an exact versioned diagnostic notification
followed by a fresh ready status. Cached readiness alone is not sufficient.
A missing version acknowledgement/readiness, unexpected edit, multiple
changed files, atomic replacement, topology/config/trust change, watch
overflow, or any change during active work retires the generation. This
strict path is conditional on the trusted server supplying both signals;
not all rust-analyzer versions/workloads do, and it may fall back/restart.
In the actual tested rust-analyzer 1.101.0 fixture, the exact version
acknowledgement was missing, so the experimental path failed closed; there
is no claimed retained-edit speedup for that peer. The default avoids
the extra acknowledgement wait. A future version-bound barrier needs to tie
the accepted document bytes to the applied VFS contents and a fresh semantic
snapshot, rather than treating cached server status as an acknowledgment.
No transactional workspace-wide semantic snapshot is claimed.

Missing, busy, unsupported, timed-out or ambiguous LSP results fall back to
AST candidates; default AST output and caches are unchanged. No LSP edits or
arbitrary server commands are applied. Use only projects/toolchains you
trust: disabling build scripts, proc macros and check-on-save is not a
sandbox. Analyzer indexing/priming uses one worker in managed-low and two
in managed-full; sampled RSS is not a hard portable RAM cap.

On a trusted fixture, compare the modes using the real MCP entry point rather
than only timing internal ranking:

```sh
BENCH_ROOT="$ASTLENS_LSP_TRUSTED_ROOT" BENCH_HYBRID_MAP=1 \
  BENCH_MAP_FOCUS=src/app.rs BENCH_MAP_TOKENS=160 BENCH_ROUNDS=3 \
  cargo run --release --locked --example mcp_bench -- target/release/astlens
```

Build the candidate binary first. The map-only benchmark reports cold/repeat
latency, successful hybrid requests vs fallback, output tokens, and sampled
parent/child RSS peaks on Linux. Reproducible ranking labels and the AST
baseline are in `tests/fixtures/semantic_map/`; its README describes how to
materialize the fixture as a separate Cargo workspace. Report cold analyzer startup
separately from warm-ready requests. RSS for descendants may be unavailable
if the platform/sandbox does not expose process metadata. The pinned
MCP navigation benchmark is in `scripts/bench-lsp.py`. See
[BENCHMARKS.md](BENCHMARKS.md) for the v0.12.0 Linux measurements:
170/170 predeclared warm definitions correct, P95 46.35–81.96 ms, paired
AST output compatibility and sampled RSS under 39 MiB on the tested Rust
corpora. These are bounded workload results, not universal latency or
resource guarantees. Full-size analyzers may still use more than 1 GiB.

### Syntactic call graph

`symbol_call_graph` takes a workspace-relative file `path` and exact callable
`name` (optionally a starting `line` or `start_byte` to disambiguate). It returns
call-expression locations, candidate definitions and a snapshot-specific
identity containing a source fingerprint; pass that fingerprint to reject a
stale target. Rust, JavaScript, TypeScript/TSX and Go are supported. This is
syntax-only analysis, not compiler symbol resolution: a matching name can be
shadowed or imported, and dynamic dispatch and macro expansion are not
resolved. Go call expressions can also denote type conversions. Use the
optional `dir` to restrict the search within the workspace (not libraries).
The traversal has a default depth of 1 (max 3), 50 edges (max 200), 500 files
(max 2000), bounded source and analysis time, and a soft output token
budget. Ambiguous candidates are shown but not recursively expanded.

Paths are relative to the workspace root. The tools that only read
(`get_file_outline`, `read_symbol`, `read_lines`, `read_file_pruned`, and
`codebase_map`, `search_symbols`, `search_text`, `list_files`, `find_references`
through `dir`) also take the absolute or `~/` path of a dependency source. They look under these
directories, when they exist:
- `~/.cargo/registry/src`, `~/.cargo/git/checkouts` (`CARGO_HOME`)
- `~/.rustup/toolchains` (`RUSTUP_HOME`)
- the Go module cache (`GOMODCACHE`, `GOPATH`) and standard library
  (`GOROOT/src`, else `/usr/local/go`, `/usr/lib/go`, Homebrew's or
  `~/sdk/go*`)
- `/usr/include`, `/usr/local/include`
- `node_modules` and the `python3*` directories in `/usr/lib` and
  `/usr/local/lib`, and the `python3*` directories in `~/.local/lib`

`ASTLENS_LIBRARY_PATHS` adds more directories, separated like `PATH`. The tools
that write stay inside the workspace.

## Build from source

Rust 1.90 or later. This is also the way on a platform without a prebuilt
binary, such as Linux ARM. The commands are under
[Installation](#installation): `cargo build --release` from a clone,
`cargo install --path .`, or `scripts/install.sh --from-source`. Run
`astlens install` afterwards.

To contribute, see [`CONTRIBUTING.md`](CONTRIBUTING.md).

## Privacy

astlens runs locally, sends no data anywhere and keeps no account. Its parse
cache lives in `~/.cache/astlens`. `update` is the only command that
contacts a server, and only to fetch a release. See [`PRIVACY.md`](PRIVACY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
