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

## v0.12.0 — AST-first Rust navigation foundations

The adopted [AST-first semantic navigation roadmap](docs/lsp-roadmap.md)
replaces the previous hybrid-first plan. This release contains N01–N05a
and N07, while keeping optional Rust LSP features experimental.

- N01: reserve explicit focus files/directories; honor ignore and scope,
  report omissions and add bounded architecture ranking hints.
- N02–N03: trusted Rust workspace resolver and shared managed session
  lifecycle, explicit profiles, resource supervision, idle expiry and cooldown.
- N04: workspace invalidation and versioned documents; reject unseen edits
  before returning semantic evidence. Retained same-inode edits are
  separately opt-in; not every analyzer supports the required acknowledgement.
- N05a: experimental position-based, read-only Rust `find_definition`.
- N07: measured exact MCP navigation and AST regression, fallback and
  sampled process resource gates; see [BENCHMARKS.md](BENCHMARKS.md).

Default AST mode remains independent of language servers. LSP management
is Linux-only; profiles and trusted toolchain setup are explicit. The
existing focused hybrid API remains experimental and does not claim full
ranking quality or stable semantic navigation.

## v0.13.0 — task-first agent context

- Batched exact reads, combined discovery/retrieval, grouped literal evidence,
  bounded same-file related context, and instructions to switch retrieval
  strategies instead of repeating search/read loops.
- Measured agent time-to-first-edit, retrieval calls, output context and
  correctness on frozen paired repair tasks. Larger-repository evaluations
  remain a gate for broader performance claims.

## Next semantic-navigation milestones (version TBD)

- Use a shared, stable source identity for definition, references and call
  graph. Stabilize the experimental exact-position find_definition; add
  semantic references and call hierarchy by capability (N05b), and read-only
  change impact. Distinguish verified locations from candidates and unresolved dispatch.
- N06: verify focused hybrid ranking quality and end-to-end tool success
  before promoting it beyond experimental scope.
- N08: evaluate an explicitly trusted, snapshot-equivalent local editor
  bridge; no automatic attachment or extra analyzer by default.
- Prefer server capabilities over assumptions; add Go and TypeScript
  adapters once Rust lifecycle and correctness are proven.
- Continue measuring actual agent calls/output context and task completion on
  held-out real-repository workloads. Keep AST-only as the default.

## Subsequent milestone — guarded refactoring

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
