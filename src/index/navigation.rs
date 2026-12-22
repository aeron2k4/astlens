//! Bounded, syntax-only call graph. A call expression supplies evidence of a
//! call site, not evidence of which definition dispatch actually selects.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tree_sitter::Node;

use super::{files_under, slash_path, text, worktree::WorktreeRoot};
use crate::ast::parser::{self, Lang, Symbol, SymbolKind};

const MAX_FILES: usize = 2_000;
const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const MAX_DEFS: usize = 20_000;
const MAX_CALLS: usize = 50_000;
const MAX_CANDIDATES: usize = 8;
const MAX_NAME_BYTES: usize = 512;
const MAX_QUERY_BYTES: usize = 1_024;
const MAX_PATH_BYTES: usize = 1_024;
const MAX_WORK: Duration = Duration::from_secs(6);

/// Snapshot-specific identity, not a globally stable compiler symbol ID.
/// A move or source edit changes the location or fingerprint. The caller
/// supplies a canonical workspace-relative path and the matching source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolIdentity {
    pub path: String,
    pub language: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub start_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub fingerprint: String,
}

pub fn symbol_identity(
    relative: &Path,
    lang: Lang,
    symbol: &Symbol,
    source: &str,
) -> Option<SymbolIdentity> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let bytes = source.get(symbol.start_byte..symbol.end_byte)?;
    let fingerprint = Sha256::digest(bytes.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in fingerprint {
        let _ = write!(hex, "{b:02x}");
    }
    Some(SymbolIdentity {
        path: slash_path(relative),
        language: lang.name().into(),
        qualified_name: symbol.qualified_name(),
        kind: symbol.kind,
        start_line: symbol.start_line,
        start_byte: symbol.start_byte,
        end_byte: symbol.end_byte,
        fingerprint: hex,
    })
}

#[derive(Debug, Clone)]
pub struct GraphOptions<'a> {
    pub name: &'a str,
    pub line: Option<usize>,
    pub start_byte: Option<usize>,
    pub fingerprint: Option<&'a str>,
    pub depth: usize,
    pub limit: usize,
    pub max_tokens: usize,
    pub max_files: usize,
}

fn family(lang: Lang) -> Option<u8> {
    Some(match lang {
        Lang::Rust => 0,
        Lang::JavaScript | Lang::TypeScript | Lang::Tsx => 1,
        Lang::Go => 2,
        _ => return None,
    })
}

#[derive(Debug, Clone)]
struct Definition {
    path: String,
    lang: Lang,
    symbol: Symbol,
}

impl Definition {
    fn location(&self) -> String {
        format!(
            "{}:{} {} [bytes {}..{}]",
            self.path,
            self.symbol.start_line,
            self.symbol.qualified_name(),
            self.symbol.start_byte,
            self.symbol.end_byte
        )
    }
}

#[derive(Debug)]
struct Site {
    path: String,
    line: usize,
    column: usize,
    owner: Option<usize>,
    /// The terminal name of the function expression, if it has a static
    /// spelling. Member dispatch and imports remain uncertain.
    name: Option<String>,
    /// Explicit Rust path qualifier; different named owners are not candidates.
    qualifier: Option<String>,
    spelling: String,
}

fn bounded_text(source: &str, node: Node<'_>) -> Option<String> {
    let value = source.get(node.byte_range())?;
    (value.len() <= MAX_NAME_BYTES).then(|| value.to_owned())
}

fn call_name(source: &str, mut callee: Node<'_>) -> Option<String> {
    // Rust foo::<T>() wraps the actual function in a generic_function node.
    while callee.kind() == "generic_function" {
        callee = callee.child_by_field_name("function")?;
    }
    let terminal = match callee.kind() {
        "identifier" => callee,
        "scoped_identifier" => callee.child_by_field_name("name")?,
        "field_expression" | "selector_expression" => callee.child_by_field_name("field")?,
        "member_expression" => callee.child_by_field_name("property")?,
        // Computed members, calls of call results, closures, etc. cannot
        // usefully be paired by terminal name alone.
        _ => return None,
    };
    match terminal.kind() {
        "identifier"
        | "field_identifier"
        | "property_identifier"
        | "private_property_identifier" => bounded_text(source, terminal),
        _ => None,
    }
}

fn rust_qualifier(source: &str, mut callee: Node<'_>) -> Option<String> {
    while callee.kind() == "generic_function" {
        callee = callee.child_by_field_name("function")?;
    }
    if callee.kind() != "scoped_identifier" {
        return None;
    }
    let path = bounded_text(source, callee.child_by_field_name("path")?)?;
    // Self is type dependent, and explicit module prefixes are not resolved.
    // An exact spelling for a named owner is evidence against other named owners.
    let path = path
        .trim_start_matches("crate::")
        .trim_start_matches("self::");
    if path.is_empty()
        || matches!(path, "Self" | "self" | "crate" | "super")
        || path.starts_with("super::")
        || path.contains(['<', '>', ' '])
    {
        return None;
    }
    Some(path.to_owned())
}

fn anonymous_callable(kind: &str) -> bool {
    matches!(
        kind,
        "closure_expression"
            | "arrow_function"
            | "function_expression"
            | "generator_function"
            | "func_literal"
    )
}

/// Collect call expressions in syntax order, with an innermost enclosing named
/// callable. An anonymous closure's calls are not ascribed to its enclosing
/// function unless the parser indexed that closure as a named definition.
fn collect_sites(
    tree: &tree_sitter::Tree,
    source: &str,
    definitions: &[Definition],
    from: usize,
    path: &str,
    cap: usize,
    deadline: Instant,
) -> (Vec<Site>, bool) {
    let mut ids: Vec<_> = (from..definitions.len())
        .filter(|&id| definitions[id].symbol.body.is_some())
        .collect();
    ids.sort_by_key(|&id| {
        let s = &definitions[id].symbol;
        (s.start_byte, std::cmp::Reverse(s.end_byte))
    });
    let mut next = 0;
    let mut active: Vec<usize> = Vec::new();
    let mut anonymous: Vec<(usize, usize)> = Vec::new();
    let mut sites = Vec::new();
    let mut cursor = tree.walk();
    'walk: loop {
        if Instant::now() >= deadline {
            return (sites, true);
        }
        let node = cursor.node();
        let byte = node.start_byte();
        while next < ids.len() && definitions[ids[next]].symbol.start_byte <= byte {
            active.push(ids[next]);
            next += 1;
        }
        active.retain(|&id| definitions[id].symbol.end_byte > byte);
        anonymous.retain(|&(_, end)| end > byte);
        if anonymous_callable(node.kind()) {
            anonymous.push((byte, node.end_byte()));
        }
        if node.kind() == "call_expression" && !node.is_error() && !node.is_missing() {
            if sites.len() >= cap {
                return (sites, true);
            }
            if let Some(callee) = node.child_by_field_name("function") {
                let owner = active.iter().rev().copied().find(|&id| {
                    let s = &definitions[id].symbol;
                    let in_body = s
                        .body
                        .is_some_and(|(start, end)| start <= byte && byte < end);
                    // A named arrow/function assigned to a variable has a
                    // symbol that starts before, and ends at/after, the closure.
                    // An inner anonymous closure instead has a narrower range.
                    let owns_closure = anonymous.last().is_none_or(|&(start, end)| {
                        s.start_byte >= start
                            || s.body.is_some_and(|(body_start, body_end)| {
                                body_start >= start && body_end <= end
                            })
                    });
                    in_body && owns_closure
                });
                let point = callee.start_position();
                sites.push(Site {
                    path: path.to_owned(),
                    line: point.row + 1,
                    column: point.column + 1,
                    owner,
                    name: call_name(source, callee),
                    qualifier: rust_qualifier(source, callee),
                    spelling: bounded_text(source, callee)
                        .unwrap_or_else(|| "<long expression>".into()),
                });
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    (sites, false)
}

fn eligible(symbol: &Symbol) -> bool {
    symbol.kind.is_callable()
        && symbol.name.len() <= MAX_NAME_BYTES
        && symbol.qualified_name().len() <= MAX_NAME_BYTES
}

/// Check the same opened descriptor before/after reading. This catches normal
/// concurrent edits (including Unix writes that restore mtime), not a global
/// snapshot of every file: the graph is still explicitly best-effort.
fn unchanged(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    if before.len() != after.len()
        || before
            .modified()
            .ok()
            .zip(after.modified().ok())
            .is_none_or(|(a, b)| a != b)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.ctime() != after.ctime() || before.ctime_nsec() != after.ctime_nsec() {
            return false;
        }
    }
    true
}

/// Read an already anchored regular file. Never follow workspace symlink
/// components, even if an entry is swapped between listing and opening.
/// Reserve the size plus the overflow-detection byte before decoding, so
/// invalid UTF-8 or concurrently growing files count against the scan budget.
fn read_source(
    tree: &WorktreeRoot,
    root: &Path,
    scope: &Path,
    path: &Path,
    bytes_used: &mut usize,
) -> Result<String> {
    if !path.starts_with(scope) {
        bail!("call graph file is outside the selected scope");
    }
    let relative = path.strip_prefix(root)?;
    let file = tree
        .open(relative)
        .context("cannot open confined call graph file")?;
    let before = file.metadata()?;
    let len = before.len();
    let reservation = len.saturating_add(1);
    let remaining = MAX_SOURCE_BYTES.saturating_sub(*bytes_used) as u64;
    if len > text::MAX_FILE_BYTES || reservation > remaining {
        bail!("call graph source file exceeds the remaining byte budget");
    }
    *bytes_used += reservation as usize;
    let source = text::read_text_file(file.try_clone()?, len)
        .map_err(|_| anyhow::anyhow!("cannot read bounded UTF-8 source snapshot"))?;
    if source.len() as u64 != len || !unchanged(&before, &file.metadata()?) {
        bail!("call graph source changed during read");
    }
    Ok(source)
}

#[derive(Default)]
struct Scan {
    definitions: Vec<Definition>,
    sites: Vec<(u8, Site)>,
    source_bytes: usize,
    scanned: usize,
    skipped: usize,
    truncated: bool,
}

impl Scan {
    fn file(
        &mut self,
        root: &Path,
        scope: &Path,
        path: &Path,
        lang: Lang,
        source: &str,
        deadline: Instant,
    ) -> Result<std::ops::Range<usize>> {
        let relative = path.strip_prefix(root)?;
        let display = slash_path(relative);
        if display.len() > MAX_PATH_BYTES || !path.starts_with(scope) {
            bail!("path too long or outside scope");
        }
        let (tree, symbols, incomplete) = parser::navigation_tree(
            lang,
            source,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if tree.root_node().has_error() || incomplete {
            bail!("syntax errors or incomplete symbol query");
        }
        let from = self.definitions.len();
        for symbol in symbols.into_iter().filter(eligible) {
            if self.definitions.len() >= MAX_DEFS {
                self.truncated = true;
                break;
            }
            self.definitions.push(Definition {
                path: display.clone(),
                lang,
                symbol,
            });
        }
        let (sites, cut) = collect_sites(
            &tree,
            source,
            &self.definitions,
            from,
            &display,
            MAX_CALLS - self.sites.len(),
            deadline,
        );
        self.scanned += 1;
        self.truncated |= cut;
        self.sites
            .extend(sites.into_iter().map(|site| (family(lang).unwrap(), site)));
        Ok(from..self.definitions.len())
    }
}

type Key = (u8, String);

fn candidate_key(def: &Definition) -> Key {
    (family(def.lang).unwrap(), def.symbol.name.clone())
}

/// Limit graph output by estimated bytes/token and a hard edge count. No
/// half-printed edge or source fragment. The root identity/header is exempt
/// from tiny budgets but itself bounded by the fixed path/name limits.
struct Output {
    text: String,
    budget: usize,
    limit: usize,
    edges: usize,
    cut: bool,
}

impl Output {
    fn edge(&mut self, line: &str) -> bool {
        if self.edges >= self.limit || self.text.len().saturating_add(line.len() + 1) > self.budget
        {
            self.cut = true;
            return false;
        }
        self.text.push_str(line);
        self.text.push('\n');
        self.edges += 1;
        true
    }
}

/// Candidate-only graph with real call-site evidence. An unambiguous spelling
/// is still only a candidate, never a proof of semantic binding. Recurse only
/// through unique-name candidates; ambiguous calls are shown but not expanded.
pub fn call_graph(
    root: &Path,
    scope: &Path,
    target: &Path,
    opts: &GraphOptions<'_>,
) -> Result<String> {
    if !scope.starts_with(root) || !target.starts_with(scope) || !target.is_file() {
        bail!("target must be a regular file under the selected workspace scope");
    }
    if opts.name.trim().is_empty() || opts.name.len() > MAX_QUERY_BYTES {
        bail!("invalid symbol name");
    }
    let lang = Lang::from_path(target).context("unsupported call graph language")?;
    let target_family =
        family(lang).context("call graph supports Rust, JavaScript, TypeScript/TSX and Go")?;
    let deadline = Instant::now() + MAX_WORK;
    if root.canonicalize()? != root {
        bail!("workspace root changed before the call graph scan");
    }
    let tree = WorktreeRoot::new(root).context("cannot anchor call graph workspace root")?;
    let mut scan = Scan::default();
    let source = read_source(&tree, root, scope, target, &mut scan.source_bytes)?;
    let target_ids = scan.file(root, scope, target, lang, &source, deadline)?;
    if scan.truncated {
        bail!("target file exceeds the call graph analysis budget");
    }
    let matches: Vec<_> = target_ids
        .filter(|&id| {
            let s = &scan.definitions[id].symbol;
            (s.name == opts.name || s.qualified_name() == opts.name)
                && opts.line.is_none_or(|line| s.start_line == line)
                && opts.start_byte.is_none_or(|byte| s.start_byte == byte)
        })
        .collect();
    let selected = match matches.as_slice() {
        [id] => *id,
        [] => bail!("callable symbol not found or unsupported in target file"),
        _ => {
            let examples = matches
                .iter()
                .take(5)
                .map(|&id| scan.definitions[id].location())
                .collect::<Vec<_>>();
            bail!(
                "ambiguous symbol: {} matches; pass line or start_byte: {}",
                matches.len(),
                examples.join("; ")
            );
        }
    };
    let identity = symbol_identity(
        target.strip_prefix(root)?,
        lang,
        &scan.definitions[selected].symbol,
        &source,
    )
    .context("invalid symbol source range")?;
    if opts
        .fingerprint
        .is_some_and(|hash| hash != identity.fingerprint)
    {
        bail!("symbol changed; inspect the current identity before following calls");
    }
    // The explicit target is included even if ignored, as with read_symbol.
    // The rest of the scope obeys ignore rules and file-count bounds.
    let max_files = opts.max_files.clamp(1, MAX_FILES);
    let (files, truncated) = files_under(root, scope, max_files);
    scan.truncated |= truncated;
    let mut inspected = 1;
    for relative in files {
        if Instant::now() >= deadline
            || scan.source_bytes >= MAX_SOURCE_BYTES
            || scan.definitions.len() >= MAX_DEFS
            || scan.sites.len() >= MAX_CALLS
        {
            scan.truncated = true;
            break;
        }
        let path = root.join(relative);
        if path == target {
            continue;
        }
        if inspected >= max_files {
            scan.truncated = true;
            break;
        }
        inspected += 1;
        let Some(lang) = Lang::from_path(&path).filter(|&l| family(l) == Some(target_family))
        else {
            continue;
        };
        let Ok(source) = read_source(&tree, root, scope, &path, &mut scan.source_bytes) else {
            scan.skipped += 1;
            continue;
        };
        if scan
            .file(root, scope, &path, lang, &source, deadline)
            .is_err()
        {
            scan.skipped += 1;
        }
    }

    let mut defs: BTreeMap<Key, Vec<usize>> = BTreeMap::new();
    for (id, def) in scan.definitions.iter().enumerate() {
        defs.entry(candidate_key(def)).or_default().push(id);
    }
    let mut incoming: BTreeMap<Key, Vec<usize>> = BTreeMap::new();
    let mut outgoing: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (site_id, (family, site)) in scan.sites.iter().enumerate() {
        if let Some(name) = &site.name {
            incoming
                .entry((*family, name.clone()))
                .or_default()
                .push(site_id);
        }
        if let Some(owner) = site.owner {
            outgoing.entry(owner).or_default().push(site_id);
        }
    }
    let mut out = Output {
        text: format!(
            "symbol_call_graph: {}\nidentity: {}\nSyntax-only candidates, binding unverified; macros, computed/indirect dispatch, imports and unindexed anonymous functions are not resolved. Go call expressions may also be conversions.\nScanned {} files in the language family ({} skipped; scan {})\n",
            scan.definitions[selected].location(),
            serde_json::to_string(&identity)?,
            scan.scanned,
            scan.skipped,
            if scan.truncated {
                "truncated"
            } else {
                "bounded"
            },
        ),
        budget: opts.max_tokens.clamp(128, 10_000).saturating_mul(4),
        limit: opts.limit.clamp(1, 200),
        edges: 0,
        cut: false,
    };
    let output_deadline = Instant::now() + Duration::from_secs(1);
    let depth = opts.depth.clamp(1, 3);
    let mut queue = VecDeque::from([(selected, 0)]);
    let mut visited = BTreeSet::from([selected]);
    let mut printed = BTreeSet::new();
    'graph: while let Some((id, level)) = queue.pop_front() {
        if level >= depth {
            continue;
        }
        let def = &scan.definitions[id];
        let key = candidate_key(def);
        let mut relationships = Vec::new();
        relationships.extend(outgoing.get(&id).into_iter().flatten().map(|&s| (false, s)));
        relationships.extend(incoming.get(&key).into_iter().flatten().map(|&s| (true, s)));
        for (reverse, site_id) in relationships {
            if Instant::now() >= output_deadline {
                out.cut = true;
                break 'graph;
            }
            if !printed.insert((id, reverse, site_id)) {
                continue;
            }
            let (family, site) = &scan.sites[site_id];
            let candidates = site
                .name
                .as_ref()
                .and_then(|name| defs.get(&(*family, name.clone())))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let candidates: Vec<_> = candidates
                .iter()
                .copied()
                .filter(|&candidate| {
                    let Some(qualifier) = site.qualifier.as_deref() else {
                        return true;
                    };
                    let qname = scan.definitions[candidate].symbol.qualified_name();
                    let expected =
                        format!("{qualifier}::{}", site.name.as_deref().unwrap_or_default());
                    qname == expected || qname.ends_with(&format!("::{expected}"))
                })
                .collect();
            if reverse && !candidates.contains(&id) {
                continue;
            }
            let status = match candidates.len() {
                0 => "unresolved",
                1 => "candidate",
                _ => "ambiguous",
            };
            let owner = site
                .owner
                .map(|o| scan.definitions[o].location())
                .unwrap_or_else(|| "<top-level/anonymous>".into());
            let evidence = format!(
                "{}:{}:{} {:?}",
                site.path, site.line, site.column, site.spelling
            );
            let line = if reverse {
                format!(
                    "L{} caller [{status}, {} name matches] {owner} -> {} | call {evidence}",
                    level + 1,
                    candidates.len(),
                    def.location(),
                )
            } else {
                let targets = candidates
                    .iter()
                    .take(MAX_CANDIDATES)
                    .map(|&c| scan.definitions[c].location())
                    .collect::<Vec<_>>()
                    .join("; ");
                let more = if candidates.len() > MAX_CANDIDATES {
                    format!("; … {} more", candidates.len() - MAX_CANDIDATES)
                } else {
                    String::new()
                };
                format!(
                    "L{} callee [{status}] {owner} -> {}{more} | call {evidence}",
                    level + 1,
                    if targets.is_empty() {
                        "<unresolved>"
                    } else {
                        &targets
                    },
                )
            };
            if !out.edge(&line) {
                break 'graph;
            }
            if candidates.len() == 1 {
                let next = if reverse {
                    site.owner
                } else {
                    candidates.first().copied()
                };
                if let Some(next) = next
                    && visited.insert(next)
                {
                    queue.push_back((next, level + 1));
                }
            }
        }
    }
    if out.edges == 0 && !out.cut {
        out.text
            .push_str("no candidate call sites in the searched scope\n");
    }
    if out.cut {
        out.text
            .push_str("… output truncated by the edge, time or token limit\n");
    }
    Ok(out.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn opts(name: &str) -> GraphOptions<'_> {
        GraphOptions {
            name,
            line: None,
            start_byte: None,
            fingerprint: None,
            depth: 1,
            limit: 50,
            max_tokens: 2_000,
            max_files: 100,
        }
    }

    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, source) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
        dir
    }

    fn graph(dir: &tempfile::TempDir, target: &str, name: &str) -> String {
        let root = dir.path().canonicalize().unwrap();
        call_graph(&root, &root, &root.join(target), &opts(name)).unwrap()
    }

    #[test]
    fn rust_calls_not_plain_references_and_cycle_is_bounded() {
        let dir = fixture(&[(
            "main.rs",
            "fn target() { helper(); target(); missing(); let _r = helper; let _s = \"fake_call()\"; /* nope(); */ }\nfn helper() { }\nfn entry() { target(); }\n",
        )]);
        let out = graph(&dir, "main.rs", "target");
        assert!(out.contains("callee [candidate]"), "{out}");
        assert!(out.contains("helper [bytes"), "{out}");
        assert!(out.contains("caller [candidate"), "{out}");
        assert!(out.contains("entry [bytes"), "{out}");
        assert!(out.contains("callee [unresolved]"), "{out}");
        assert!(out.contains("\"missing\""), "{out}");
        assert!(!out.contains("fake_call"), "{out}");
        assert!(!out.contains("nope"), "{out}");
        assert_eq!(
            out.lines()
                .filter(|l| l.contains("| call") && l.ends_with("\"helper\""))
                .count(),
            1
        );
        let root = dir.path().canonicalize().unwrap();
        let mut options = opts("target");
        options.depth = 99;
        let expanded = call_graph(&root, &root, &root.join("main.rs"), &options).unwrap();
        assert!(expanded.lines().filter(|l| l.contains("| call")).count() <= 10);
        options.limit = 1;
        let capped = call_graph(&root, &root, &root.join("main.rs"), &options).unwrap();
        assert_eq!(capped.lines().filter(|l| l.contains("| call")).count(), 1);
        assert!(capped.contains("output truncated"));
    }

    #[test]
    fn duplicate_methods_and_dynamic_dispatch_are_candidates_not_proof() {
        let dir = fixture(&[(
            "main.rs",
            "struct A; impl A { fn run(&self) {} }\nstruct B; impl B { fn run(&self) {} }\nfn caller(a: A) { a.run(); }",
        )]);
        let out = graph(&dir, "main.rs", "caller");
        assert!(out.contains("callee [ambiguous]"), "{out}");
        assert!(out.contains("A::run"), "{out}");
        assert!(out.contains("B::run"), "{out}");
        assert!(out.contains("binding unverified"), "{out}");
    }

    #[test]
    fn explicit_rust_path_qualifier_excludes_other_named_owners() {
        let dir = fixture(&[(
            "main.rs",
            "struct A; impl A { fn run() {} } struct B; impl B { fn run() {} } fn caller() { A::run(); }",
        )]);
        let out = graph(&dir, "main.rs", "caller");
        assert!(out.contains("A::run [bytes"), "{out}");
        assert!(!out.contains("B::run [bytes"), "{out}");
        let out = graph(&dir, "main.rs", "B::run");
        assert!(!out.contains("caller [candidate"), "{out}");
    }

    #[test]
    fn javascript_typescript_and_go_are_real_call_expressions() {
        let dir = fixture(&[
            (
                "main.js",
                "function caller() { helper(); obj[which](); let cb = helper; }",
            ),
            ("helper.ts", "export function helper() {}"),
            (
                "main.go",
                "package main\nfunc caller() { helper(); }\nfunc helper() {}",
            ),
        ]);
        let js = graph(&dir, "main.js", "caller");
        assert!(js.contains("helper.ts:1 helper"), "{js}");
        assert!(js.contains("callee [unresolved]"), "{js}");
        assert!(js.contains("obj[which]"), "{js}");
        assert!(!js.contains("main.go:"));
        let go = graph(&dir, "main.go", "caller");
        assert!(go.contains("main.go:3 helper"), "{go}");
        assert!(!go.contains("helper.ts:"));
    }

    #[test]
    fn nested_functions_and_anonymous_dispatch_have_separate_ownership() {
        let dir = fixture(&[(
            "main.rs",
            "fn target() { fn nested() { inside(); } nested(); let _ = || hidden(); visible(); }\nfn inside() {}\nfn hidden() {}\nfn visible() {}",
        )]);
        let out = graph(&dir, "main.rs", "target");
        assert!(out.contains("nested [bytes"), "{out}");
        assert!(out.contains("visible [bytes"), "{out}");
        assert!(!out.contains("\"inside\""), "{out}");
        assert!(!out.contains("\"hidden\""), "{out}");
        let dir = fixture(&[(
            "main.ts",
            "const named = () => { helper(); };\nfunction helper() {}",
        )]);
        let out = graph(&dir, "main.ts", "named");
        assert!(out.contains("\"helper\""), "{out}");
    }

    #[test]
    fn identity_distinguishes_same_line_and_rejects_stale_snapshot() {
        let dir = fixture(&[(
            "main.ts",
            "function same(x: number): number; function same(x: string): string; function same(x: unknown) { return x; }",
        )]);
        let root = dir.path().canonicalize().unwrap();
        let target = root.join("main.ts");
        let source = fs::read_to_string(&target).unwrap();
        let parsed = parser::parse_path(&target, &source).unwrap();
        let syms: Vec<_> = parsed.symbols.iter().filter(|s| s.name == "same").collect();
        assert_eq!(syms.len(), 3, "{syms:?}");
        let ids: Vec<_> = syms
            .iter()
            .map(|s| symbol_identity(Path::new("main.ts"), Lang::TypeScript, s, &source).unwrap())
            .collect();
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[0].fingerprint, ids[1].fingerprint);
        let mut options = opts("same");
        assert!(
            call_graph(&root, &root, &target, &options)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        options.start_byte = Some(ids[1].start_byte);
        options.fingerprint = Some(&ids[1].fingerprint);
        assert!(
            call_graph(&root, &root, &target, &options)
                .unwrap()
                .contains(&ids[1].fingerprint)
        );
        options.fingerprint = Some("old");
        assert!(
            call_graph(&root, &root, &target, &options)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
    }

    #[test]
    fn scope_and_file_cap_are_reported() {
        let dir = fixture(&[
            ("src/main.rs", "fn selected() { other(); }"),
            ("src/dependency.rs", "fn other() {}"),
            ("outside.rs", "fn forbidden() { selected(); }"),
        ]);
        let root = dir.path().canonicalize().unwrap();
        let scope = root.join("src");
        let target = scope.join("main.rs");
        let out = call_graph(&root, &scope, &target, &opts("selected")).unwrap();
        assert!(!out.contains("outside.rs"), "{out}");
        let mut options = opts("selected");
        options.max_files = 1;
        let out = call_graph(&root, &scope, &target, &options).unwrap();
        assert!(out.contains("scan truncated"), "{out}");
        assert!(call_graph(&root, &scope, &root.join("outside.rs"), &opts("forbidden")).is_err());
    }

    #[test]
    fn bounded_reads_account_for_failed_utf8_and_reject_over_budget() {
        let dir = fixture(&[("good.rs", "fn good() {}")]);
        let root = dir.path().canonicalize().unwrap();
        let tree = WorktreeRoot::new(&root).unwrap();
        let bad = root.join("bad.rs");
        fs::write(&bad, [0xff, 0xfc]).unwrap();
        let mut used = 0;
        assert!(read_source(&tree, &root, &root, &bad, &mut used).is_err());
        assert_eq!(used, 3);
        let good = root.join("good.rs");
        let source = read_source(&tree, &root, &root, &good, &mut used).unwrap();
        assert_eq!(source, "fn good() {}");
        assert_eq!(used, 3 + source.len() + 1);
        used = MAX_SOURCE_BYTES - 1;
        assert!(read_source(&tree, &root, &root, &good, &mut used).is_err());
        assert_eq!(used, MAX_SOURCE_BYTES - 1);
    }

    #[test]
    fn descriptor_metadata_detects_changed_size() {
        let dir = fixture(&[("main.rs", "fn good() {}")]);
        let path = dir.path().join("main.rs");
        let file = fs::File::open(&path).unwrap();
        let before = file.metadata().unwrap();
        fs::write(&path, "fn changed() { longer(); }").unwrap();
        assert!(!unchanged(&before, &file.metadata().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_alias_does_not_scan_outside_scope() {
        let dir = fixture(&[("src/main.rs", "fn selected() { external(); }")]);
        let outside = fixture(&[("outside.rs", "fn external() {}")]);
        let root = dir.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside.rs"), root.join("src/link.rs"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("src/alias")).unwrap();
        let out = graph(&dir, "src/main.rs", "selected");
        assert!(out.contains("callee [unresolved]"), "{out}");
        assert!(!out.contains("outside.rs"), "{out}");
        assert!(!out.contains("link.rs"), "{out}");
    }
}
