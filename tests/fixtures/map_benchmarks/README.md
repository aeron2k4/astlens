# Predeclared AST map ranking tasks

Pin the external corpus to the commit in the corresponding JSON. Labels use
path relative to that corpus, source declaration line, declaration symbol
name, and grade (1–3). Start-line attributes are matched to the containing
parser symbol of the same name. Unparsed/ambiguous labels remain in the ideal
denominator. Do not update labels after seeing the ranking.

Run the actual production rank observation in a release-independent library
test (no LSP process):

    ASTLENS_RANK_CORPUS=/path/to/pinned/corpus \
    ASTLENS_RANK_LABELS=tests/fixtures/map_benchmarks/tokio-builder.json \
    cargo test --locked --lib external_rank_benchmark -- --ignored --nocapture

Optionally set ASTLENS_RANK_MAX_FILES and ASTLENS_RANK_MAX_TOKENS. This prints
RankPlan NDCG@20 and label recall@20; rendered token-budget coverage is a
separate measurement, because the renderer groups by file/source order.
For the baseline, copy only the test module and cfg(test) capture hook to a
disposable checkout of its pinned commit.
