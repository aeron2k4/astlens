# astlens roadmap

Astlens is a local-first MCP server for coding agents. Keep the fast Tree-sitter
path available without an account, network service, embeddings, or external
language server. Optional, explicitly trusted LSP integration augments AST
navigation with checked semantic evidence; it must not weaken workspace
boundaries, cache freshness, or the safe edit contract. Each milestone is
independently reviewed and published only after its acceptance gates pass.

## Published milestones

- v0.9.1: workspace-confined changed-symbol reads, updater and edit collision
  fixes, dependency maintenance.
- v0.10.0 and v0.10.1: deterministic capped walks, bounded watched inventory
  on supported Linux filesystems, map ranking cache and content-verified
  parse reuse on every platform, even after same-size/mtime-restored edits.
  A full inverted symbol index is not implemented.
- v0.11.0: bounded syntax call graph and snapshot-specific symbol identity
  for Rust, JavaScript, TypeScript/TSX and Go. Calls with ambiguous bindings
  are candidates, not resolved semantic references. Crate and platform
  assets are published through the existing independent release workflows.

## v0.12.0 — hybrid codebase map

- M01: establish manually labelled ranking fixtures (aliases, duplicate
  names, trait methods, entrypoints, deep modules, nested scopes).
- M02: separate ranking from rendering without changing AST-only results.
- M03: bounded LSP stdio client, capability negotiation, readiness,
  deadlines, cancellation and child cleanup; no arbitrary server commands
  or server-initiated edits.
- M04: opt-in trusted Rust adapter, checked position encoding and URI
  containment, one process at a time, bounded idle reuse only for matching
  complete corpus/configuration; revalidate actual source bytes each request.
- M05: sample selected call-expression definitions, resolve unique in-corpus
  target symbols, rank a normalized evidence graph alongside the AST graph
  and fall back explicitly when sampling is incomplete or unavailable.
- M06: prioritize relevant module coverage and focus, show bounded verified
  definition relationships with clear coverage and uncertainty.
- M07: run actual MCP quality/latency/resource comparisons on pinned corpora.
  Keep hybrid experimental until measured; AST remains the default.

## v0.13.0 — semantic navigation and context

- Use a shared, stable source identity for definition, references and call
  graph. Add position-based find_definition and read-only change impact;
  distinguish verified locations from candidates and unresolved dispatch.
- Prefer server capabilities over assumptions; add Go and TypeScript
  adapters once Rust lifecycle and correctness are proven.
- Evaluate bounded, multi-file context bundles against the existing
  read_symbol(names) workflow. Add a tool only when it reduces real agent
  calls or tokens without reducing task success.

## v0.14.0 — guarded refactoring

- Integrate and review the earlier transaction work separately, retaining
  exact source spans, content hashes, bounded preview and syntax checks.
- Apply only matching previews, canonical-path locks, revalidation,
  per-file atomic replacement where supported and explicit rollback/error
  reporting. Add crash recovery and verify Linux/macOS/Windows behavior;
  never claim atomic multi-file filesystem transactions.
- Turn LSP prepareRename/rename WorkspaceEdit into a proposed transaction,
  not a direct server write. Reject stale or unverified identities,
  out-of-scope paths, unsupported file operations and conflicting edits.
- Test concurrent agents, external writers, partial failures, overlap,
  symlink paths, same-name ambiguity and recovery before widening support.

## v1.0.0 — reliable production use

- Verify Codex CLI integration and installer/doctor on supported clients,
  retaining their sandbox/approval constraints and optional guards.
- Expand read-only dependency discovery only by explicit scope; refactor
  large modules incrementally. Add languages when use cases and fixtures
  justify them, without reimplementing already supported grammars.
- Profile remaining warm/cold bottlenecks (Linux kernel and monorepos);
  implement incremental symbol indexing or other optimizations only with
  demonstrated benefit and content correctness.
- Test end-to-end agent tasks on pinned repos with the same model, prompt
  and budgets: task success, token estimates/actual usage, tool calls,
  latency and failures. Report regressions, not only improvements.
- Stabilize MCP/CLI compatibility, docs, installation/update/rollback,
  cross-platform CI, audit, binaries/checksums, trusted crate publishing
  and Pages. Do not declare v1.0 until correctness and quality are proven.

## Development gates

Use small Conventional Commits, isolated work branches, `cargo fmt --check`,
`cargo clippy --locked --all-targets -- -D warnings`,
`cargo test --locked --all-targets`, `scripts/test-guard.sh` and hosted CI.
Serialize builds/tests with `CARGO_BUILD_JOBS=2` on resource-constrained
machines. No untrusted project script execution; language server trust is
explicit and cooperative settings are not a sandbox.

Measure ranking quality (including focus recall and NDCG), cold/warm p50/p95,
peak/sampled RSS for the MCP process and language server, and token budgets.
The historical Linux kernel targets of <=20 ms search, <=60 ms references and
<=100 ms repeat map remain goals, not measured results. AST mode must retain
correctness and performance. See [BENCHMARKS.md](BENCHMARKS.md) and
`examples/mcp_bench.rs` for reproducible evidence. Publish a new version only
when its scope is ready; existing published tags and crates are immutable.
