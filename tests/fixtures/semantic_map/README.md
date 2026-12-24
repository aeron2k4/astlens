# Semantic map quality fixture

A standalone Rust workspace, designed to exercise alias resolution (`read_record` → `storage::load`), same-name decoys (`decoy::load`, `Record::load`), trait method calls, nested functions and a deeper module that is part of the real entrypoint path.

The architectural focus is `src/app.rs`. Ground truth: the main → app → storage + pipeline flow. The decoy module belongs to the separate noise flow and is not a dependency of `app::run`. `Loader::load` and `Store`'s implementation are related but have distinct identities; a resolver must not silently conflate the trait declaration with every same-named method. The nested `scale` and tests are implementation details. The baseline test records the AST-only ranked candidates and graded relevance rather than treating the path-sorted printed map as ranking order. This is a synthetic corpus, not a measurement of large real repositories.

## Baseline (v0.11.0 ranking, focus `src/app.rs`)

Executed on the cloud Linux machine using the pinned v0.11.0 code and Rust 1.100.1. At K=10: NDCG 0.859957, precision 0.700, recall 0.778 (7 of 9 labelled symbols). The decoy `load`, `Record` and `noise` occupy three of the ten highest-ranked candidate slots. At 160 tokens, the rendered map shows two decoy symbols and omits the entrypoint and nested helper. See `ast-baseline.txt`; AST-only output is a compatibility snapshot. Run `cargo test --lib semantic_map_ast_baseline -- --nocapture` to reproduce ranked candidates, metric and rendered map. The test does not define an acceptance threshold for a future hybrid ranker: compare it on the same labels plus broader corpora.
