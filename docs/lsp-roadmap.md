# AST-first semantic navigation roadmap

Approved 2026-12-24. Keep the fast AST `codebase_map` independent of language
servers. Use a trusted, common LSP session only for an explicit semantic request.
Do not enable hybrid by default. The existing experimental hybrid API remains
compatible until its focused replacement is verified.

## N00: checkpoint audit

Main is `031437576a5824c32a3489b81becaa846da76eb8` (PR #13). The unmerged
prototype `a236aa409c547e8190de302cbaeec42ffdc3670b` contains 11 commits
on top of main. Its Git bundle was verified (SHA-256
`dfa405a15a475eee7ed80cae08c85a0e40a451fd2e11690a4e449010913192ba`),
and archived logs record 435 library + 7 integration tests passing, Clippy
and guard success. This is verification of archived evidence, not an
independent rerun of that exact checkpoint. The full Tokio measurements are
from the earlier `02a5c6f` binary, not the later TTL-only checkpoint.

Retain the main transport, capability, document/position validation, and
source/target bound checks; reuse the prototype's sampled Linux RSS guard
(`7883c99`), bounded initialization ownership (`02a5c6f`), and configurable
ready TTL/resource backoff policy (`a236aa4`) when a common manager is built.
Do not cherry-pick the prototype pool wholesale:

- Session identity must be a trusted language/workspace/configuration
  identity, not the files selected by a map. Partial scopes must not destroy
  a healthy session. Background startup, busy and backoff are distinct.
- The prototype's bounded manifest/config scan helps detect changes but does
  not resolve Cargo workspace roots or enforce an OS sandbox. Resolve trust
  before offline bounded Cargo metadata and revalidate all returned paths.
- The prototype's endpoint revalidation can miss a changed intermediate
  re-export while a request is in flight. An epoch mismatch prevents
  parking a lease but does not by itself invalidate a response. Capture
  workspace generation at request and reject on return when it differs;
  test unopened file edits, overflow, rename, deletion and root switches.
- Document version must be distinct from workspace generation. Current
  close/reopen version 1 is not incremental synchronization. Verify source
  and target exact bytes and distinguish ambiguous/unsupported/unresolved
  before labeling a definition resolved.
- Linux watchdog is a sampled owned-process-group policy, not a hard
  cap or a guarantee of isolation or Windows/macOS cleanup. Test group
  cleanup on exit, resource failure cooldown keyed by workspace rather than
  map corpus, and duplicate analyzers across managed/editor clients.

Evidence: on Tokio 1.48.0 old AST was ~40 MiB; old hybrid returned 0/19 (RSS
peak 1.03 GiB at 2k tokens). Prototype returned 29/41, ready-warm p95 167 ms
and 13/20 labels vs 12/20 AST, RSS ~1.38 GiB. Direct LSP at known positions
returned 40/40 responses, not independently validated accuracy; ready in
~7 s, P95 5.66 ms per definition. Disabling priming reduced initial RSS but
deferred ~9 s to first query and used ~1.28 GiB afterward. Keep AST default;
do not claim LSP reduces active memory. Full raw evidence remains preserved.

## Implementation order

1. N01: reserve explicit focus files before the inventory/source cutoffs,
   honor ignores and scope, report truncation, improve package/module and
   entrypoint ranking while preserving compatible AST snapshots.
2. N02: workspace resolver, language/root/executable/environment trust;
   bounded metadata and invalidation.
3. N03: workspace SessionManager, one managed analyzer per MCP process;
   shared lifecycle, cancellation, cleanup, cooldown, generation.
4. N04: versioned document synchronization and workspace invalidation;
   change an unopened intermediate re-export while a request is in flight.
5. N05a: exact-position, experimental read-only Rust definition tool.
6. N07: measured cold/ready/fallback/idle/stop paths and RSS/PSS; report
   all responses, target accuracy, startup counts and process cleanup.
7. N05b: semantic references and call hierarchy capability by capability.
8. N06: explicit focused map enrichment, only after genuine ranking quality
   and end-to-end tool success are measured.
9. N08: optional local editor bridge to reuse an existing Neovim client,
   with explicit auth/trust and snapshot equivalence; no automatic attachment.

v0.12 scope is the AST map and Rust foundational navigation through N05a/N07;
stable Rust navigation, references and focused hybrid are subsequent gates.
No automatic release or default-mode change. Keep build/test sequential and
at most two Cargo jobs. Source-level changes may be parallel.

References: [Neovim LSP](https://neovim.io/doc/user/lsp.html),
[Tree-sitter](https://neovim.io/doc/user/treesitter.html),
[nvim-lspconfig Rust root resolver](https://github.com/neovim/nvim-lspconfig/blob/master/lsp/rust_analyzer.lua),
[LSP specification](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/),
[rust-analyzer security](https://rust-analyzer.github.io/book/security.html).
