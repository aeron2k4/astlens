# astlens roadmap

Astlens is a local-first AST-aware MCP server for coding agents. The priorities are safe code edits, lower token use, and responsive navigation on large workspaces. The server remains a single Rust binary, with no required network service, account, embeddings, or LLM.

This roadmap replaces the v0.8.0 handoff. Version v0.9.1 is published on crates.io; Lua, PHP, Kotlin, Swift and Dart are already supported. Work is staged in small, independently reviewable changes. A milestone is not complete until its acceptance checks pass.

## v0.9.1 — patch and workspace safety

- Ship already-merged updater, exact-text overlap and dependency fixes.
- Confine changed-symbol working-tree reads (including untracked paths) to the selected workspace; skip unsafe aliases without claiming no changes. Bound file reads and leave staged/historical Git blob semantics intact.
- Check formatting, Clippy, tests, audit, release notes, binary version and installer/updater behavior. Tag only after the patch is approved and CI is green.

## v0.10.0 — incremental workspace performance

- Avoid redundant capped file walks while preserving deterministic ordering and ignore rules.
- Maintain a bounded file inventory; distinguish file-list changes from content changes. Detect unstaged edits, untracked files, renames, ignore changes, root switches and watcher overflow. Fall back to a fresh scan when freshness is uncertain rather than silently using stale results.
- Reuse parsed symbol/identifier information and invalidate changed content, including same-length/same-mtime edits. Benchmark actual MCP calls, not only internal function timings.
- Cache the map's graph/ranking/candidates by validated content identity, scope, limit and focus, respecting RAM limits; token-budget changes should only affect rendering when safe.
- Add local diagnostics and benchmark median/p95, restart and correctness probes; no telemetry.

The historical [BENCHMARKS.md](BENCHMARKS.md) reports 178.8 ms warm symbol search, 280.9 ms references and 3,461.1 ms repeat map on the Linux kernel (66,075 files). Re-measure with the same corpus, cache budget, file limit and hardware before claiming improvement. Proposed first targets: <=20 ms search, <=60 ms references and <=100 ms repeat map. Correctness takes precedence over latency; stretch targets are not guarantees.

## v0.11.0 — navigation relationships

- Stable symbol locations and source fingerprints; handle duplicate names, overloads and nested scopes.
- Bounded read-only call graph using call-expression syntax and source locations. Start with Rust, JS/TS and Go fixtures; distinguish candidates, ambiguous and unresolved calls. Do not claim compiler-grade resolution.
- Evaluate find-definition and change-impact read-only queries. Introduce cross-file context batches only when real agent tasks show fewer calls/token use without loss of accuracy.
- Preserve existing MCP contracts, explicit tool hints, and resource limits.

## v0.12.0 — guarded refactoring

- Multi-file preview with exact source spans, before hashes and bounded diff output.
- Apply only a matching preview, lock canonical paths deterministically, revalidate contents, validate syntax, stage writes and use atomic replacement per file. Roll back on failure when safe; report partial failure explicitly, never claim the filesystem provides atomic multi-file writes.
- Rename only references whose identities can be established conservatively. Start with a tightly scoped Rust subset and expose other cases as unresolved/candidate preview. Do not rewrite every same-name token or promise cross-file rename until robust coverage exists.
- Test stale previews, ambiguity, symlinks, external writers, failure recovery and concurrent editors. No automatic invocation of untrusted build scripts.

## Later: v1.0

- Verify Codex integration and improve installer/doctor compatibility without bypassing client sandbox/approvals.
- Add dependency source roots with explicit scoping, refactor hotspot modules incrementally, support future languages based on demand and regression corpora.
- Validate Linux/macOS/Windows release and update paths, audit dependencies, document MCP compatibility policy and publish benchmark methodology.

## Development gates

Each change needs reproducible tests and a small Conventional Commit. Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked --all-targets` and `scripts/test-guard.sh`; use audit for dependency changes. Verify hosted cross-platform CI before merging/releasing. Use `CARGO_BUILD_JOBS=2` and serialize compile/test runs on resource-constrained machines. Compare performance using the same pinned fixture/corpus; never infer cost savings from latency alone. See `examples/mcp_bench.rs` for the real stdio benchmark and mutation checks.
