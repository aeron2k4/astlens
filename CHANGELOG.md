# Changelog

All notable changes to astlens. Versions follow [Semantic Versioning](https://semver.org/).
Each entry ends with the commits that made it.

## 0.13.0 (2026-12-25)

### Added

- Add AST-only, read-only `read_symbols` for exact multi-file batched symbol reads under a shared token budget, and `get_context` for search plus source retrieval (precise symbol, text, regex, and optional lexical task modes).
- Group repeated literal/regex matches by verified declaration or bounded nearby range. Deduplicate source across queries, favor diverse files and matching test evidence, and label partial excerpts and incomplete coverage.
- For unique exact symbol queries, include bounded same-file related types, owner declarations, callable references and consumers; opt out with `include_related: false`. These are syntax-only candidates, not semantic bindings. No additional analyzer starts.
- Add a task-first agent workflow across MCP instructions, installer and guards: retrieve enough exact source, reassess after 2–3 retrieval calls, use a single small-file read or targeted batch when necessary, and edit/test once enough evidence is available. No hard read cap.
- Add independent agent repair benchmarks and explicit tool-call trace tooling. On the second frozen three-task synthetic corpus, both arms passed all acceptance tests; pre-edit reads 13→8, total calls 27→21, time to first edit 72.2→66.1 s and elapsed 109.5→99.6 s. Tool-output byte/4 estimate excluding tool discovery decreased 34%; including larger tool schema discovery increased 8%. Small descriptive sample, not a general speed/token guarantee.

### Changed

- Preserve the AST-first default and the existing explicit experimental Rust LSP profiles. Semantic references, semantic rename and change impact remain future work.
- Keep developer benchmark fixtures and harnesses in the source repository rather than the published crate.

## 0.12.0 (2026-12-25)

### Added

- Keep AST-first navigation fast and independent of a language server. Reserve explicit file/directory focus before map limits, honor scope and ignore rules, report omitted focus and add bounded module/entrypoint ranking hints.
- Add experimental, read-only Rust `find_definition` for exact one-based source positions on explicitly trusted Linux workspaces. Validate source and target declaration ranges, exact bytes, SHA-256, workspace generation and document version. Distinguish ambiguous, unresolved, unsupported, stale and other bounded failures from verified results.
- Add a common managed Rust analyzer lifecycle with offline, bounded Cargo workspace resolution, explicit executable/environment trust, one owned analyzer at a time, readiness and freshness fences, document version checks, process cleanup and cooldown.
- Add explicit `off` (default), `managed-low` (640 MiB sampled RSS goal, 20 s idle TTL, one worker) and `managed-full` (2048 MiB, 90 s, two workers) profiles. Linux process-group RSS sampling, idle reclamation and per-workspace 60 s resource cooldown are cooperative safeguards, not an OS-enforced RAM cap or sandbox.

### Changed

- Keep the existing experimental `codebase_map` hybrid mode opt-in; require explicit Rust file/directory focus. Return AST fallback promptly while cold, busy or indexing, and bound ready semantic enrichment. Never present stale/incomplete evidence as resolved or cache semantic answers.
- Restart by default after workspace changes. Experimental `ASTLENS_LSP_INCREMENTAL_EDITS=1` for direct lookup retains a peer only after exact version acknowledgement and fresh readiness; the tested real rust-analyzer did not supply that ACK, so no retained-edit speedup is claimed.
- Retain default AST output compatibility. Linux/cloud benchmarks on pinned corpora resolved 170/170 predeclared warm Rust targets, with P95 46.35 ms (small fixture), 49.65 ms (astlens) and 81.96 ms (Tokio). Paired AST P95 stayed within 110% of baseline and the separate AST resource pass sampled under 39 MiB RSS, no analyzer spawned. Tokio hybrid fallback P95 added 42.92 ms against AST; managed-low reached its resource limit on Tokio and backed off, while the small fixture resolved 12/12 warm requests.
- These results concern the tested workloads and Linux runtime; see [BENCHMARKS.md](https://github.com/aeron2k4/astlens/blob/v0.12.0/BENCHMARKS.md) for reproducible measurements, sampling limits, cold starts and failure coverage. Semantic references, stable Rust navigation and broader focused hybrid ranking remain future gates. On other platforms AST remains available without managed LSP.

### Fixed

- Package the semantic map fixture source, expected output and manifest/lock templates so the published crate can run its own fixture tests without a nested package being omitted by Cargo.

## 0.11.0 (2026-12-24)

### Added

- Add the bounded, read-only `symbol_call_graph` MCP tool for Rust, JavaScript, TypeScript/TSX and Go. Return syntactic callers and callees with call-expression locations and candidate definitions; ambiguous calls are not presented as resolved semantic bindings.
- Return snapshot-specific symbol identities with source fingerprints and reject stale targets. Confine source reads to the selected workspace, bound read attempts, and reject files that change during a read.
- Limit traversal depth, file count, edge count, analysis time and output size. Guarded multi-file edits and semantic rename remain future work.

## 0.10.1 (2026-12-22)

### Fixed

- Verify source bytes before reusing parsed files or compact symbol names on every platform. A rapid same-length rewrite with restored mtime can collide even with Unix ctime/inode stamps.
- Keep the deterministic collision regression and retry incomplete map parses.

## 0.10.0 (2026-12-22)

### Changed

- Walk capped file lists once while preserving deterministic ordering and ignore rules.
- Reuse bounded, watched path inventories on supported local Linux filesystems; rescan when freshness is uncertain.
- Cache map ranks by verified contents, scope, limits and focus; retry omitted reads and report incomplete results.
- Validate source identity for parse-cache reuse, including same-length edits restoring mtime on ordinary Unix filesystems.
- Add a real MCP stdio benchmark with mutation probes, median/p95 and restart timings. See BENCHMARKS.md for measured warm improvements and restart tradeoffs.

Call graphs and guarded multi-file editing remain future milestones.

## 0.9.1 (2026-12-22)

### Fixed

- Refuse working-tree symlinks and paths outside the selected workspace in changed-symbol reports, including untracked files. Bound line counting and preserve Git blob reads for staged changes.
- Keep `update --check` read-only; reject overlapping exact-text replacements and preserve mixed line endings (PR #6).
- Update serde_json, serde and pin-project-lite to supported versions (PR #6).

## 0.9.0 (2026-12-06)

### Added

- Hỗ trợ Lua (`.lua`) cho điều hướng AST, references, codebase map, đọc rút gọn
  và chỉnh sửa symbol; đồng bộ guard shell/native (`b20adb1`, `94a4773`, `b5a543e`).
- Hỗ trợ PHP (`.php`) cho symbols, namespaces, references, pruning và chỉnh sửa
  trong file xen HTML; đồng bộ guard shell/native (`864663f`, `a905a16`, `a25b292`).
- Hỗ trợ Kotlin (`.kt`, `.kts`) cho symbols, references, đọc rút gọn và chỉnh sửa
  an toàn; đồng bộ guard shell/native (`0fcb1b2`, `870109c`, `9b02530`).
- Hỗ trợ Swift (`.swift`) cho symbols, references, pruning, codebase map và chỉnh
  sửa an toàn; đồng bộ guard shell/native (`7a0bbed`, `dc05d8c`, `967e25f`).
- Hỗ trợ Dart (`.dart`) cho symbols, references, pruning, codebase map và chỉnh
  sửa an toàn; đồng bộ guard shell/native (`d003736`, `fc48f7c`, `3c92962`).

### Fixed

- Tách phạm vi property và constant khai báo chung của PHP/Swift để chỉnh sửa
  symbol không làm mất khai báo bên cạnh; chuẩn hóa namespace PHP, bổ sung
  Swift `init`/`deinit`/`subscript`, ownership của Kotlin companion object và
  references cho identifier có backtick (`ccf75c3`).
- Chỉ nhận modifier `private` ở đầu khai báo PHP, giữ khả năng tìm protected
  member qua file và không xem namespace function là type member; nối graph
  Kotlin–Java và chia sẻ private symbol giữa các Dart part đã xác thực quan hệ
  hai chiều với library (`aad5e74`).

## 0.8.3 (2026-12-05)

### Fixed

- Keep guard fixtures distinct on case-insensitive filesystems so macOS CI
  checks uppercase non-code paths correctly (`a4493c0`).
- Update `url` to 2.5.9 to fix the nested `blob:` URL stack overflow reported
  in RUSTSEC-2026-0592 (`a4493c0`).

## 0.8.2 (2026-12-05)

### Changed

- Exact symbol and line reads refuse source output above 1 MiB. Pruned reads
  report when preserved bodies exceed the soft token budget, and tool descriptions
  clarify the limits of syntax validation (`1e7fa0c`).

### Fixed

- Reference searches report unreadable and incompletely parsed files and retain
  method callback references (`1e7fa0c`, `6ac4762`).
- Symbol replacements accept optional `expected_source` to reject stale edits
  (`1e7fa0c`).
- Serialize edit transactions across workspaces and symlink aliases within a
  server process, detect external changes before writing, and distinguish
  removed, added and modified overloads (`d215960`).
- Bound large-file text-search memory, pending parse retention and revision blob
  reads, and decode quoted Git diff paths (`10bdf5c`, `0389d4b`, `090ea8e`,
  `30f3b5b`).
- Preserve requested symbol bodies when pruning files, even when they exceed
  the soft budget (`d4bbb8f`).
- Restore the installed binary after an update failure and align Windows backup
  naming with replacement behavior (`8ae9c4e`, `8e2b239`).

## 0.8.1 (2026-11-25)

### Fixed

- Both source-read guards resolve symlink aliases, including chains and aliases
  outside the workspace, before checking workspace source files (`5c993bb`).
- Full source reads redirected to files are blocked, including redirects without
  spaces and redirects followed by counting or limiting pipelines. Redirects to
  `/dev/null` and bounded reads remain allowed (`6939291`).
- `git grep` checks recognize Git global options such as `-C` and `--no-pager`
  and resolve repeated `-C` paths from the preceding directory (`7eec76e`).
- Shell directory tracking parses `cd` options such as `-P` and `--`, and keeps
  the previous directory when the target is missing or arguments are invalid
  (`2147d73`).
- Command wrappers such as `time -p`, `nice -n`, `sudo -u`, and `env -i` preserve
  source-read checks. Unsupported options that change directories or split
  commands are blocked (`ef9bc39`).

## 0.8.0 (2026-11-18)

### Added

- `astlens install`, `astlens uninstall`, and `astlens doctor` now support
  Google Antigravity (`--client antigravity`, plus auto-detection under
  `--client all`), configuring `~/.gemini/config/mcp_config.json` and the
  `~/.gemini/config/plugins/astlens` guard and rules bundle with zero Python,
  `bash`, or `jq` runtime dependencies (`84b8238`, `9e448c0`, `613f6c2`).
- Native `astlens guard [--client claude|opencode|antigravity]` subcommand
  porting `PreToolUse` source-read and shell-pipeline enforcement into compiled
  Rust, plus dynamic workspace-root tracking (`ASTLENS_CLIENT=antigravity` and
  `ASTLENS_ROOT_FILE`) for MCP clients without `roots/list` (`9e448c0`,
  `c221548`).
- `read_symbol` accepts `names` (`string[]`, up to 20 symbols) to fetch multiple
  definitions from one file in a single MCP call (`361e366`).
- `search_symbols`, `changed_symbols`, and `git_status` accept an optional `dir`
  parameter to scope operations to a subdirectory (`5146135`).

### Changed

- Redesigned the GitHub Pages documentation site with an interactive tool
  inspector, `JetBrains Mono` typography, and Antigravity installation guides
  (`e77d1c6`, `755c145`, `44bf826`, `2860b9b`).

## 0.7.1 (2026-11-18)

### Added

- When started without an explicit workspace root, the server queries the MCP
  client's `roots/list`, updates the root on `notifications/roots/list_changed`,
  and refuses edits or unscoped walks when an implicit default lands on `/` or
  `$HOME` (`04b71ec`).
- C++ `.inl` and `.tcc` header implementation files are parsed as C++ and
  covered by the guard hook (`dfe2051`).

### Changed

- `doctor` and `update` recommend `cargo install astlens` without `--force` when
  upgrading a cargo-installed binary (`b6a957b`).
- Landing page on GitHub Pages and expanded installation documentation
  (`5967ee2`, `6c79b62`, `7a5d740`).

### Fixed

- `astlens update` downloads release binaries and `SHA256SUMS` from
  `/releases/download/<tag>/` instead of `/releases/<tag>/`, which returned 404
  (`e3e51c3`).
- Binary installer detection canonicalizes file and directory paths the same way
  even when the target file does not exist yet (`a2e8916`).
- `search_text` counts newlines inside multiline regex matches and ignores the
  empty tail after a trailing newline at EOF (`26a4a08`).
- `PersistentStore::prune_missing` strips trailing separators and scans both `/`
  and `\` key prefixes on every platform, and `ParseCache::get` reads uncached
  files from a single bounded file handle (`8f80178`, `9c3ddb0`).
- `read_file_pruned` keeps an outer callable's body when a nested definition
  inside it is listed in `keep` (`14815fe`).
- Go `package` clauses are ignored by `find_references` past 256-byte license
  headers and extracted from parsed AST identifier tokens rather than comment
  lines (`b2da9b0`, `4ac35df`).
- `git::diff` and `git::show` reject empty or `-`-prefixed revision arguments
  (`4cc5353`).
- `read_file_pruned` and `codebase_map` cap `max_tokens` at 100,000, and
  plain-text edits reject files above 16 MiB before reading (`50d628f`).
- `astlens-guard.sh` guards `i == 0` before slicing the previous byte on a
  leading `|` (`1217cc8`).

## 0.7.0 (2026-11-17)

### Added

- `astlens doctor` reports the binary that is running, the installer it came
  from, the copy in the other directory, and what `update` would do with it.
  It only reads: no file written, no request sent.
- `astlens update [--check]` downloads the latest GitHub release over the
  binary that is running, after checking it against the release's
  `SHA256SUMS`. A binary cargo installed is left alone with the
  `cargo install --force astlens` command printed instead, so cargo's record
  stays right; one in `/usr` or `/opt` is left to its package manager.
  `--check` only reports whether a newer release exists.
- A second copy of the binary, in cargo's directory or the script's, is named
  after `install`, `uninstall` and `update`, and left alone otherwise.
- `uninstall` tells a binary installed by `scripts/install.sh` from one the
  user placed elsewhere, since `Paths` now knows `ASTLENS_BIN_DIR` and its
  `~/.local/bin` default.

### Changed

- `install`, `uninstall` and `update` are commands, not flags: `astlens install`
  replaces `--install` and `-i`, and the same for `--uninstall`/`-u` and
  `--update`. A command word is read even where an older registration passes a
  bare word as the workspace root, so a directory named after a command is
  served with `--serve <name>` or `$ASTLENS_ROOT`.

## 0.6.3 (2026-11-17)

### Added

- A `PRIVACY.md` policy stating that astlens runs locally, sends no data and
  keeps its parse cache in `~/.cache/astlens`, linked from the README.

### Changed

- `Cargo.toml` names the repository as the package `homepage`.

### Fixed

- A hook and a binary directory are matched by path, not by a mention of the
  name, so another project's hook is left alone (`5a21a6c`, `7c8e08a`).
- A damaged cache blob is rejected instead of decoding a wrong offset
  (`cc6e948`).
- Cache entries are pruned under whichever separator built their keys, and the
  prune sweep finishes before the cache's last flush (`d8441f0`, `7dfb3e4`).
- A `.h` file is retried as C++ only when it may be C++ (`290ed75`).
- Line numbers count from the end of the previous identifier or match, so a
  long line is not rescanned for each hit (`b1d7333`, `51b23d6`).
- The pruner keeps a file whole when eliding its bodies still would not fit the
  budget (`726c074`).
- The temporary file of an atomic write has its owner's mode alone (`155fc6d`).
- `list_files` and the other tools cap the limit a client asks for, and
  `find_references` keeps only the hits asked for (`fade128`, `f35f285`,
  `756d3a1`).
- A diff keeps the file of a rename with no change, and of an added or deleted
  empty file, and a hunk's line count no longer overflows (`a760a4a`,
  `a4f9ed7`).
- `--install` keeps the first backup of an edited config (`3632ca0`), and the
  old `serve` command with a root works at a terminal too (`dec02b8`).

## 0.6.2 (2026-11-17)

### Added

- Every tool now declares the four MCP annotations as explicit booleans:
  `readOnlyHint`, `destructiveHint`, `idempotentHint` and `openWorldHint`.
  Reads are read-only and idempotent; `replace_symbol`, `replace_text` and
  `replace_lines` are destructive; `insert_symbol` only adds. All tools stay
  inside the local filesystem (`openWorldHint: false`). The README names each
  tool's access, and the JSON-RPC test asserts the hints.

## 0.6.1 (2026-11-17)

### Changed

- Add the M8ven score badge to the README.

## 0.6.0 (2026-11-11)

### Added

- Ruby support: methods, singleton methods, classes, modules and constants
  in `.rb`, `.rbw`, `.rake`, `.gemspec`, `.ru`, `.jbuilder` and `.thor` files.
  `find_references` treats a bare name inside the owner and `x.name` as calls,
  except a local variable or parameter, a constant path and a `name=` setter
  matched through `name`; `private`, `protected`, `private_constant` and
  `private_class_method` lower a symbol's weight in `codebase_map`; `class
  A::B` is qualified `A::B`; `=begin`/`=end` comments and one-line Sorbet
  `sig { }` stay attached to their definition. Extensionless files such as
  `Rakefile` and `Gemfile` are still plain text (5920650, 6c0823d, 6dcc5ca).

### Security

- Updated `rmcp` to 3.9.0, which fixes RUSTSEC-2026-0462 (unbounded response
  body buffering in its Streamable HTTP clients; astlens serves over stdio
  only) (2b25093).

## 0.5.3 (2026-11-10)

### Fixed

- `read_symbol`, `replace_symbol` and `insert_symbol` no longer take code above
  a nested symbol for part of it: a line ending in `)` or `]` below a decorated
  class or function, or a line starting with `*` or `[`. Replacing a method
  could delete its class's decorator, header and fields (1371285).
- `changed_symbols` counts the lines of an untracked file in pieces instead of
  reading it whole, so a large untracked data file no longer takes its size in
  memory (3e7a9d9).
- `read_lines` keeps only the lines it returns in memory, and reads a range of
  a file that is not UTF-8 elsewhere. `read_file_pruned` reads only the start
  of a plain file far over its budget (df64fd3).
- In a file that mixes `\r\n` and `\n`, `replace_text` finds `old_text` over
  either line break, and new text takes the break of what it replaces instead
  of `\r\n` everywhere. `list_files` no longer reports its limit reached for a
  tree of exactly that many files (4c83b10).
- `search_text` with `context` no longer fails on a file that is rewritten
  during the search (401151b).
- An edit keeps the other names of a hard-linked file up to date instead of
  leaving them with the old contents (1a25775).
- Functions the tools did not see are symbols now: in C and C++, a prototype
  returning a pointer, a function returning a pointer to a pointer, and a
  member returning a pointer or a reference; in JavaScript and TypeScript, a
  class field holding a function (`handle = () => {}`) and a function assigned
  to a member at the top level (`exports.f = function () {}`); in C#,
  properties. A C++ member that is a pointer to a function is no longer listed
  as a function named `(*cb)` (a0b400d).
- A C or C++ function is found under any number of `*` and `&` of what it
  returns, `char*& f()` included, and a variable built from arguments in a
  function body, `Buf b(s);`, is no longer listed as a function (1600b4b).
- `codebase_map` ranks an exported JavaScript name that is part of the word
  `export`, such as `e` or `port`, as exported, and a C# member with no access
  modifier as private (dc7007f).
- `find_references` never reports the name in a Go `package` clause, where it
  did only for a file that used the name elsewhere too (4c7d562).
- `codebase_map` no longer ranks a module by a name that a file uses from
  other modules defining it too, and treats `.H` and `.HPP` files as headers
  (aef9542).
- Two versions of astlens running at once no longer remove each other's stored
  parse results. Each version keeps them in its own directory of the cache
  directory, removed after 14 days without a write once another version
  starts (5352ea2).

### Changed

- `replace_symbol`, `replace_text`, `replace_lines` and `insert_symbol` refuse
  a source file over 2 MB, the size the other tools parse (df64fd3).
- A release is published only once it has the Linux, macOS and Windows
  binaries, so `install.sh` no longer fails on macOS and Windows while a new
  release is being built. Each binary has a build provenance, checked with
  `gh attestation verify` (7e60da3).

## 0.5.2 (2026-11-10)

### Changed

- Release notes come from this changelog, and a release stops when its
  version has no section here (16727e6).

### Removed

- Dependabot no longer opens update pull requests (b4e192e).

### Fixed

- `--install` names only the clients it set up in its closing message
  (8244657).

## 0.5.1 (2026-11-08)

### Changed

- `codebase_map`: a private symbol nothing else uses no longer fills a small
  repository's map from its file's own rank. Only a focus file's symbols count
  in full (fb04299).

### Added

- The read tools open the Go standard library: `GOROOT/src`, else
  `/usr/local/go`, `/usr/lib/go`, `/usr/lib/go-*`, Homebrew's or `~/sdk/go*`
  (fb04299).

## 0.5.0 (2026-11-08)

### Added

- `codebase_map`: the symbols the rest of the code uses most, grouped by file,
  within a token budget. Files are ranked by PageRank over the names they
  mention and the files defining them. `focus` ranks around given files or
  identifiers; `dir` limits the map to a directory (e10a618).
- It maps trees larger than the file limit (the shallowest files first), C tags
  and headers, and links a mention to the nearest definition when several
  exist (1b244a5).
- A private symbol (a Go lower-case name, a Python `_name`, a Rust item without
  `pub`) counts 0.4 of its uses, so public symbols lead. C and C++ are left as
  they are, since including files use their header definitions (9ae8b21).

### Fixed

- A Go use of a name from another package counts only when qualified by that
  package, aliases included. A Python use needs the module imported and the
  name taken from it (705cb27).
- A Go method belongs to its receiver type, so a method named `byte` or
  `string` no longer collects every mention of the builtin (705cb27).
- A name built once per platform in one directory (Go build constraints, Rust
  `cfg`) counts once, for its most common build (705cb27).
- JavaScript and TypeScript imports are told apart by path, package and
  declared module (68de958).

## 0.4.0 (2026-11-08)

### Added

- GDScript support (e1876c8).
- Top-level constants and variables are indexed as symbols (b70e232).
- Files in other languages are handled as plain text by `read_lines`,
  `read_file_pruned`, `replace_text`, `replace_lines` and `insert_symbol` at the
  end of the file, without the syntax check (1e6230a).
- `search_text` takes `context` to show lines around each hit (ce4100a).
- `dir` may name a single file (8098096).
- A refused edit reports where its first syntax error is (9a98878).

### Changed

- Warm symbol search keeps names apart from the rest of a parse, so it fits
  trees as large as the Linux kernel in memory (fb878c3).

## 0.3.1 (2026-11-08)

### Changed

- macOS gets one universal binary for Apple silicon and Intel (823db74).

### Fixed

- Windows paths are shown without the `\\?\` prefix (88ffc18).

## 0.3.0 (2026-11-08)

### Added

- `read_lines`: a line range of a file, at most 400 lines per call (91ec3c7).
- `replace_text`: exact-text edits, each matching once, applied all or none
  (91ec3c7).
- The read tools open dependency sources by absolute or `~/` path: the cargo
  registry, rustup toolchains, the Go module cache, system headers,
  `node_modules` and Python's library directories. `ASTLENS_LIBRARY_PATHS` adds
  more (11fd15a).

## 0.2.2 (2026-11-08)

### Fixed

- OpenCode: the guard runs without blocking and times out on its own
  (169de65), and denies whatever the user's permission rules say (77f0349).
  The server entry goes into the config file whose `mcp.servers` takes effect
  (96a5ce4), and the workspace root is kept when OpenCode's shell starts
  elsewhere (15bf452).
- `replace_lines` keeps blank lines as written in `expect` and in the new text
  (52db9fb).
- The on-disk store checks the blob hash before copying an entry (3af599c),
  and stores strings length-first instead of NUL-terminated (2d9ab20).

## 0.2.1 (2026-11-07)

### Added

- `replace_lines`: replace or delete a line range, guarded by the lines as they
  are now (10e7e66).

### Changed

- Parses are stored in a compact binary form (f6351dd), and files are parsed in
  chunks per worker (9d0b925): a faster cold search and restart.

### Fixed

- `search_symbols` returns the best matches, not the first files to match
  (1d5945b).
- Text and file searches stay inside the workspace cache (e23b39b).

## 0.2.0 (2026-11-06)

### Added

- OpenCode support: `astlens --install` registers the server in OpenCode
  (743a056), reusing its existing config file (247e61e), and installs a guard
  plugin (2f37efa, 2f5d959). `--client` picks Claude Code, OpenCode or both.

## 0.1.1 (2026-11-03)

### Fixed

- A `.h` file that fails to parse as C is parsed as C++ (de3d5e2).
- Symbol queries stop when they run out of time (48df26c) and say the list is
  cut off (2cdb3dc).
- `read_symbol`, `replace_symbol` and `insert_symbol` keep other code on the
  symbol's first and last lines (06c9ecb).
- Functions sharing one declaration are separate symbols (9e0c145).
- `search_text` uses bounded memory, matches CRLF line ends and reports skipped
  files (b5c9561). `changed_symbols` stops at 2 MB of diff (0406de5).
- `read_file_pruned` never returns nothing (c2e5232).
- Edits refuse read-only files and FIFOs, and a delete drops the blank lines it
  leaves (cb96c22).
- `git_status` is correct in subdirectories (3121d59), and diff paths with
  spaces are read correctly (930606a).
- A panic in a search worker becomes a tool error instead of a crash (7358f5f).
- A failed install leaves the client registration and user files as they were
  (951a414); `--install --no-enforce` removes an earlier hook (856afee).
- The hook treats the same file extensions as source as the parser does
  (e0d8c00).

## 0.1.0 (2026-11-03)

First release.

- Tools: `get_file_outline`, `search_symbols`, `read_symbol`,
  `read_file_pruned`, `list_files` and `git_status` (cc43fb3),
  `find_references` and `search_text` (80c0f9e), `replace_symbol` (767d814),
  `insert_symbol` (982aa06) and `changed_symbols` (e8ef1c6).
- Languages: Rust, Python, JavaScript, TypeScript/TSX and Go (198c31d); C, C++,
  Java and C# (1f19b56).
- Lazy parsing (48dc98f) with an in-memory cache bounded by memory (9e4d1e1),
  and an LMDB store on disk validated by git blob hash, so a restart does not
  re-parse (d714b18, 13735f8).
- `ASTLENS_MAX_FILES` sets how many files are walked, and the tools say when
  the limit is hit (35db98a).
- `astlens --install` registers the server with Claude Code (e63651d) and
  installs a guard hook that sends source reads and searches to the astlens
  tools (1719ff0, 722c605, 9ffc9f3).
- Prebuilt binaries for Linux, macOS and Windows with `SHA256SUMS` (9a959bd,
  185ba85), and `scripts/install.sh` to install them (b15218b).
