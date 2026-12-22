# Contributing

## Development

```sh
cargo test
cargo fmt
cargo clippy --all-targets -- -D warnings
scripts/test-guard.sh   # table test for the hook; needs jq
```

`cargo bench --bench report` measures this crate's own `src/`. To regenerate
[`BENCHMARKS.md`](BENCHMARKS.md), set `BENCH_CORPORA` to comma-separated
`name=directory` pairs; the bench stops if a directory does not exist. Paths
vary by system, for example:

```sh
BENCH_CORPORA="Go stdlib=$(go env GOROOT)/src,\
CPython stdlib=$(python3 -c 'import sysconfig; print(sysconfig.get_path("stdlib"))'),\
tokio (Rust)=/path/to/tokio" \
BENCH_OUT=BENCHMARKS.md cargo bench --bench report
```

## Releasing

Bump `version` in `Cargo.toml`, rename the `Unreleased` section of
[`CHANGELOG.md`](CHANGELOG.md) to `X.Y.Z (date)`, commit, then push a matching
tag:

```sh
git tag -a v0.1.0 -m "astlens 0.1.0"
git push origin v0.1.0
```

The release workflow checks that the tag matches `Cargo.toml` and that
`CHANGELOG.md` has a section for it, runs the tests on Linux and drafts a
GitHub Release with the Linux binary, `SHA256SUMS` and that section as its
notes (`scripts/release-notes.sh vX.Y.Z` prints them). The Windows and macOS
binaries are then built and added to the draft, and only a release with all
three is published, so `scripts/install.sh` never finds the latest release
without the binary it needs. When one of those builds fails the release stays a
draft: fix the build, then run the workflow by hand with the tag. Each binary
has a build provenance, checked with
`gh attestation verify astlens-linux --repo aeron2k4/astlens`.

### Automated crates.io publishing

Pushing a version tag on the default branch starts both the binary release and
`publish-crate.yml`. The crate workflow tests and verifies the exact tagged
source before authenticating with crates.io using a short-lived OIDC token.
Already-published versions are skipped rather than uploaded again.

One-time setup by a crate owner: on crates.io, open astlens Settings → Trusted
Publishing and add the GitHub repository owner `aeron2k4`, repository
`astlens`, workflow filename `publish-crate.yml`, environment `crates-io`.
See [Trusted Publishing](https://crates.io/docs/trusted-publishing). No permanent
registry token belongs in GitHub secrets. Restrict who can push release tags
and configure deployment protections for the GitHub `crates-io` environment
as appropriate. To retry an existing tag, dispatch the Publish crate workflow
with the exact tag; the workflow will refuse a tag outside main.
