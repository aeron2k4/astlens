//! Bounded Rust definition sampling for map ranking. A valid response is
//! evidence of a source-level definition location, not concrete runtime
//! dispatch. Never read a location supplied by a server outside the map's
//! selected, content-verified corpus.

use super::evidence::{DefinitionEdge, Evidence, MAX_QUERIES};
use super::{Focus, MapAccess, RankPlan};
use crate::ast::parser::{self, Lang, Symbol, SymbolKind, is_ident_char};
use crate::index::cache::{CachedFile, ParseCache, content_digest};
use crate::lsp::rust::RustLease;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tree_sitter::Node;

const MAX_SOURCE_FILES: usize = 8;
const MAX_QUERIES_PER_FILE: usize = 8;
const MAX_CALL_CANDIDATES: usize = 512;
const MAX_FILE_BYTES: u64 = 512 * 1024;
// Unready/busy/cold fallback must not block the AST map. Ready-only
// enrichment has a small end-to-end semantic budget; final validation
// retains a distinct reserve.
const MAX_WORK: Duration = Duration::from_millis(90);
const VALIDATE_RESERVE: Duration = Duration::from_millis(30);

pub(super) struct SemanticResult {
    pub(super) evidence: Evidence,
    pub(super) status: String,
}

pub(super) fn fallback(reason: &str) -> SemanticResult {
    SemanticResult {
        evidence: Evidence::default(),
        status: format!("mode: AST fallback ({reason}); no semantic edges verified\n"),
    }
}

/// The terminal token of a Rust call target, rather than its starting
/// qualifier/receiver. Dynamic call expressions without a terminal token are
/// intentionally unqueried. This also skips comments/string lookalikes.
fn terminal(mut callee: Node<'_>) -> Option<Node<'_>> {
    while callee.kind() == "generic_function" {
        callee = callee.child_by_field_name("function")?;
    }
    let token = match callee.kind() {
        "identifier" => callee,
        "scoped_identifier" => callee.child_by_field_name("name")?,
        "field_expression" => callee.child_by_field_name("field")?,
        _ => return None,
    };
    matches!(token.kind(), "identifier" | "field_identifier").then_some(token)
}

fn call_offsets(source: &str, limit: usize, deadline: Instant) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(budget) = deadline.checked_duration_since(Instant::now()) else {
        return Vec::new();
    };
    let Ok((tree, _, incomplete)) = parser::navigation_tree(Lang::Rust, source, budget) else {
        return Vec::new();
    };
    if incomplete || tree.root_node().has_error() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut cursor = tree.walk();
    loop {
        if result.len() >= MAX_CALL_CANDIDATES || Instant::now() >= deadline {
            break;
        }
        let node = cursor.node();
        if node.kind() == "call_expression"
            && let Some(token) = node.child_by_field_name("function").and_then(terminal)
        {
            result.push(token.start_byte());
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return spread_offsets(result, limit);
            }
        }
    }
    spread_offsets(result, limit)
}

/// A large focus file must not consume every request. Sample across the
/// discovered syntax locations rather than just its first helper calls.
fn spread_offsets(offsets: Vec<usize>, limit: usize) -> Vec<usize> {
    if offsets.len() <= limit {
        return offsets;
    }
    if limit <= 1 {
        return offsets.into_iter().take(limit).collect();
    }
    (0..limit)
        .map(|i| offsets[i * (offsets.len() - 1) / (limit - 1)])
        .collect()
}

/// Match the *selection range*, not a coincidental name elsewhere in a
/// definition's body. Refuse ambiguous/inexact locations and impl blocks.
fn match_definition(
    source: &str,
    symbols: &[Symbol],
    range: Range<usize>,
    deadline: Instant,
) -> Option<usize> {
    let text = source.get(range.clone())?;
    if text.is_empty() {
        return None;
    }
    let name = text.strip_prefix("r#").unwrap_or(text);
    if !name.chars().all(is_ident_char) {
        return None;
    }
    let budget = deadline.checked_duration_since(Instant::now())?;
    let (tree, _, incomplete) = parser::navigation_tree(Lang::Rust, source, budget).ok()?;
    if incomplete || Instant::now() >= deadline {
        return None;
    }
    // Exact declaration owner, not merely a matching token in the
    // declaration's signature/body. Same strict rule as find_definition.
    let owner = crate::lsp::rust::declaration_owner(&tree, &range)?;
    let mut found = symbols.iter().enumerate().filter(|(_, symbol)| {
        symbol.kind != SymbolKind::Impl
            && symbol.name == name
            && symbol.start_byte == owner.start
            && symbol.end_byte == owner.end
    });
    let (index, _) = found.next()?;
    found.next().is_none().then_some(index)
}

fn owner_at(symbols: &[Symbol], byte: usize) -> Option<usize> {
    symbols
        .iter()
        .enumerate()
        .filter(|(_, symbol)| {
            symbol.kind.is_callable()
                && symbol
                    .body
                    .is_some_and(|(start, end)| start <= byte && byte < end)
        })
        .min_by_key(|(_, symbol)| symbol.end_byte.saturating_sub(symbol.start_byte))
        .map(|(i, _)| i)
}

fn checked_file(
    root: &Path,
    path: &Path,
    access: &MapAccess<'_>,
    cache: &ParseCache,
    digest: &[u8; 32],
) -> Option<Arc<CachedFile>> {
    let path = root.join(path);
    let file = access.open(&path)?;
    if file.metadata().ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let cached = cache.get_verified(&path, file).ok()?;
    (cached.parsed.lang == Lang::Rust
        && !cached.parsed.incomplete
        && !cached.parsed.has_errors
        && content_digest(cached.source.as_bytes()) == *digest)
        .then_some(cached)
}

pub(super) struct SampleCorpus<'a> {
    pub(super) root: &'a Path,
    pub(super) dir: &'a Path,
    pub(super) paths: &'a [PathBuf],
    pub(super) digests: &'a [[u8; 32]],
    pub(super) access: &'a MapAccess<'a>,
    pub(super) cache: &'a ParseCache,
}

pub(super) fn collect(
    corpus: SampleCorpus<'_>,
    focus: &Focus,
    plan: &RankPlan,
    epoch: u64,
) -> SemanticResult {
    let SampleCorpus {
        root,
        dir,
        paths,
        digests,
        access,
        cache,
    } = corpus;
    if !dir.starts_with(root) || paths.len() != digests.len() {
        return fallback("workspace scope required");
    }
    if !paths.iter().any(|p| Lang::from_path(p) == Some(Lang::Rust)) {
        return fallback("no sampled Rust files");
    }
    let Some(source) = focus
        .files
        .iter()
        .map(|&f| &paths[f])
        .find(|p| Lang::from_path(p) == Some(Lang::Rust))
    else {
        return fallback("explicit Rust file or directory focus required");
    };
    let deadline = Instant::now() + MAX_WORK;
    let Some(query_deadline) = deadline.checked_sub(VALIDATE_RESERVE) else {
        return fallback("time budget unavailable");
    };
    let mut session =
        match RustLease::checkout_hybrid(root, dir, &root.join(source), query_deadline, epoch) {
            Ok(session) => session,
            Err(error) => return fallback(error.code()),
        };
    let startup = if session.synchronized_edit() {
        "retained LSP (version-confirmed edit)"
    } else if session.resumed_warming() {
        "resumed LSP indexing"
    } else if session.reused() {
        "warm LSP"
    } else {
        "cold LSP"
    };

    // Build the index entirely from already selected paths, without walking
    // or opening any path returned from the server.
    let index: BTreeMap<_, _> = paths
        .iter()
        .enumerate()
        .filter(|(_, p)| Lang::from_path(p) == Some(Lang::Rust))
        .map(|(f, p)| (root.join(p), f))
        .collect();
    let mut queue = VecDeque::new();
    let mut scheduled = BTreeSet::new();
    let enqueue = |f: usize, queue: &mut VecDeque<usize>, scheduled: &mut BTreeSet<usize>| {
        if scheduled.len() < MAX_SOURCE_FILES
            && Lang::from_path(&paths[f]) == Some(Lang::Rust)
            && scheduled.insert(f)
        {
            queue.push_back(f);
        }
    };
    for &f in &focus.files {
        enqueue(f, &mut queue, &mut scheduled);
    }
    // Reserve some visibility for reachable entrypoints, not just common names.
    for (f, p) in paths.iter().enumerate() {
        if p.file_name()
            .is_some_and(|name| name == "main.rs" || name == "lib.rs")
        {
            enqueue(f, &mut queue, &mut scheduled);
        }
    }
    // With an explicit file focus, expand through verified targets. For a
    // broad/identifier-only request, seed additional highly ranked files.
    if focus.files.is_empty() {
        for c in &plan.candidates {
            enqueue(c.file as usize, &mut queue, &mut scheduled);
        }
    }

    let mut loaded = BTreeMap::<usize, Arc<CachedFile>>::new();
    let mut records = Vec::<Option<DefinitionEdge>>::new();
    let mut reason = None;
    let mut snapshot_ok = true;
    'sample: while let Some(from) = queue.pop_front() {
        if Instant::now() >= query_deadline || records.len() == MAX_QUERIES {
            reason = Some("sampling budget reached");
            break;
        }
        let Some(source) = checked_file(root, &paths[from], access, cache, &digests[from]) else {
            reason.get_or_insert("source snapshot unavailable");
            snapshot_ok = false;
            continue;
        };
        loaded.insert(from, Arc::clone(&source));
        let offsets = call_offsets(
            &source.source,
            (MAX_QUERIES - records.len()).min(MAX_QUERIES_PER_FILE),
            query_deadline,
        );
        for byte in offsets {
            if Instant::now() >= query_deadline {
                reason = Some("sampling budget reached");
                break 'sample;
            }
            let result = session.definition(
                &root.join(&paths[from]),
                &source.source,
                byte,
                query_deadline,
            );
            let mut edge = None;
            match result {
                Ok(Some(location)) => {
                    if location.origin_matches(&source.source, byte)
                        && session.covers_target(&location.path)
                        && let Some(&target) = index.get(&location.path)
                        && let Some(target_source) = loaded.get(&target).cloned().or_else(|| {
                            checked_file(root, &paths[target], access, cache, &digests[target])
                        })
                        && let Some(range) = location.byte_range(&target_source.source)
                        && let Some(symbol) = match_definition(
                            &target_source.source,
                            &target_source.parsed.symbols,
                            range,
                            query_deadline,
                        )
                    {
                        edge = Some(DefinitionEdge {
                            from,
                            from_symbol: owner_at(&source.parsed.symbols, byte),
                            file: target,
                            symbol,
                        });
                        enqueue(target, &mut queue, &mut scheduled);
                        loaded.insert(target, target_source);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let code = error.code();
                    if code != "warming" {
                        records.push(None);
                    }
                    reason = Some(code);
                    break 'sample;
                }
            }
            records.push(edge);
            if records.len() == MAX_QUERIES {
                reason = Some("sampling budget reached");
                break 'sample;
            }
        }
    }

    // Revalidate both endpoints against the exact map input fingerprints
    // after querying. If the deadline runs out, unvalidated edges are dropped.
    let mut endpoint_ids: BTreeSet<_> = records
        .iter()
        .flatten()
        .flat_map(|e| [e.from, e.file])
        .collect();
    // The source document can already be synchronized during a pending
    // warm-up even though no new definition request was sent. Verify it too.
    if reason == Some("warming") {
        endpoint_ids.extend(loaded.keys().copied());
    }
    let mut fresh = BTreeSet::new();
    for f in endpoint_ids {
        if Instant::now() >= deadline {
            reason = Some("snapshot validation budget reached");
            snapshot_ok = false;
            break;
        }
        if checked_file(root, &paths[f], access, cache, &digests[f]).is_some() {
            fresh.insert(f);
        } else {
            reason.get_or_insert("source snapshot changed");
            snapshot_ok = false;
        }
    }
    let healthy = snapshot_ok
        && reason.is_none_or(|r| r == "sampling budget reached" || r == "warming")
        && Instant::now() < deadline;
    if let Err(error) = session.finish(healthy, deadline) {
        return fallback(error.code());
    }
    if reason == Some("warming") {
        // Earlier evidence must not straddle a later observed pending state.
        // The warming peer is retained for another explicit request.
        return fallback("warming");
    }
    let mut evidence = Evidence::default();
    for edge in records {
        evidence.record(edge.filter(|e| fresh.contains(&e.from) && fresh.contains(&e.file)));
    }
    let status = if evidence.cross_file_resolved == 0 {
        format!(
            "mode: AST fallback ({}); {}/{} call sites verified, no verified cross-file edges\n",
            reason.unwrap_or("no unique in-scope cross-file definitions"),
            evidence.resolved,
            evidence.attempted
        )
    } else {
        format!(
            "mode: hybrid Rust definition sampling ({}); {}/{} call sites verified, {} distinct edges; other relations remain candidates{}\n",
            startup,
            evidence.resolved,
            evidence.attempted,
            evidence.edges.len(),
            reason.map_or_else(String::new, |r| format!(" ({r})"))
        )
    };
    SemanticResult { evidence, status }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn call_positions_use_terminal_tokens_and_ignore_comments() {
        let source = "fn run() { alias(); crate::x::load(); s.get::<u8>(); let _= \"fake()\"; /* nope(); */ }";
        let offsets = call_offsets(source, 20, Instant::now() + Duration::from_secs(1));
        let tokens: Vec<_> = offsets
            .iter()
            .map(|&byte| {
                source[byte..]
                    .split(|c: char| !is_ident_char(c))
                    .next()
                    .unwrap()
            })
            .collect();
        assert_eq!(tokens, ["alias", "load", "get"]);
        assert_eq!(spread_offsets((0..10).collect(), 3), vec![0, 4, 9]);
    }
    fn match_test(source: &str, symbols: &[Symbol], range: Range<usize>) -> Option<usize> {
        match_definition(
            source,
            symbols,
            range,
            Instant::now() + Duration::from_secs(1),
        )
    }
    #[test]
    fn definition_location_is_exact_not_a_body_mention() {
        let source = "pub fn load() { load(); }\nfn next() {}";
        let parsed = parser::parse_source(Lang::Rust, source).unwrap();
        assert_eq!(match_test(source, &parsed.symbols, 7..11), Some(0));
        let body = source.find("{ load").unwrap() + 2;
        assert_eq!(match_test(source, &parsed.symbols, body..body + 4), None);
        assert_eq!(match_test(source, &parsed.symbols, 8..11), None);
    }

    #[test]
    fn definition_location_rejects_same_named_parameter_or_signature_reference() {
        let source = "fn foo(foo: Foo) { }";
        let parsed = parser::parse_source(Lang::Rust, source).unwrap();
        assert!(match_test(source, &parsed.symbols, 3..6).is_some());
        assert!(match_test(source, &parsed.symbols, 7..10).is_none());
    }

    #[test]
    fn definition_location_distinguishes_duplicate_names_and_owners() {
        let source = "mod a { pub fn load() {} } mod b { pub fn load() {} }";
        let parsed = parser::parse_source(Lang::Rust, source).unwrap();
        let first = source.find("load").unwrap();
        let second = source.rfind("load").unwrap();
        let a = match_test(source, &parsed.symbols, first..first + 4).unwrap();
        let b = match_test(source, &parsed.symbols, second..second + 4).unwrap();
        assert_ne!(a, b);
        assert_eq!(parsed.symbols[a].qualified_name(), "a::load");
        assert_eq!(parsed.symbols[b].qualified_name(), "b::load");
    }

    #[test]
    fn semantic_endpoint_rejects_changed_snapshot_even_with_same_size_and_mtime() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let relative = Path::new("target.rs");
        let path = root.join(relative);
        let before = "pub fn alpha() {}\n";
        let after = "pub fn bravo() {}\n";
        assert_eq!(before.len(), after.len());
        std::fs::write(&path, before).unwrap();
        let access = MapAccess::new(&root, &root).unwrap();
        let digest = content_digest(before.as_bytes());
        let cache = ParseCache::default();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(checked_file(&root, relative, &access, &cache, &digest).is_some());
        std::fs::write(&path, after).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(checked_file(&root, relative, &access, &cache, &digest).is_none());
    }
}
