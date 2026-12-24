//! Bounded context reads. The response is an explicit set of AST snapshots,
//! not a transactional workspace snapshot or a semantic resolution.
use super::*;
use crate::index::cache::CachedFile;
use crate::index::worktree::WorktreeRoot;
use std::collections::HashSet;

const MIN_CONTEXT_TOKENS: usize = 256;
const MAX_CONTEXT_TOKENS: usize = 16_000;
const CONTEXT_TAIL_BYTES: usize = 128;
const MAX_CONTEXT_PATH_BYTES: usize = 4096;
const MAX_CONTEXT_QUERY_BYTES: usize = 512;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadSymbolItem {
    /// File inside the workspace, or an explicitly configured library file.
    pub path: String,
    /// Exact simple or qualified symbol name.
    pub name: String,
    /// Declaration's 1-based start line (not the attached doc comment).
    #[serde(default)]
    pub line: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadSymbolsParams {
    /// 1–20 requests, possibly from different files, in desired order.
    pub items: Vec<ReadSymbolItem>,
    /// Shared estimated token budget including headers and status notices.
    /// Default 4000, clamped to 256–16000.
    #[serde(default)]
    pub max_tokens: Option<usize>,
}

/// Reserve enough space to always report that less than requested fit.
/// Never cut a definition/UTF-8 sequence to satisfy the budget.
struct ContextOutput {
    text: String,
    max_bytes: usize,
    omitted: usize,
    seen: HashSet<(PathBuf, usize, usize)>,
}

impl ContextOutput {
    fn new(tokens: Option<usize>) -> Self {
        Self {
            text: String::new(),
            max_bytes: tokens
                .unwrap_or(DEFAULT_MAX_TOKENS)
                .clamp(MIN_CONTEXT_TOKENS, MAX_CONTEXT_TOKENS)
                * 4,
            omitted: 0,
            seen: HashSet::new(),
        }
    }

    fn remaining(&self) -> usize {
        self.max_bytes
            .saturating_sub(CONTEXT_TAIL_BYTES + self.text.len())
    }

    fn note(&mut self, note: String) -> bool {
        if note.len() <= self.remaining() {
            self.text.push_str(&note);
            true
        } else {
            self.omitted += 1;
            false
        }
    }

    fn body(&mut self, path: &Path, display: &str, file: &CachedFile, sym: &Symbol) -> bool {
        let source = &file.source;
        let start = symbol_start(&file.parsed, source, sym);
        let span = (path.to_owned(), start, sym.end_byte);
        let locator = format!(
            "{display}:{}-{} [{}] {}",
            sym.start_line,
            sym.end_line,
            sym.kind.as_str(),
            sym.qualified_name(),
        );
        if self.seen.contains(&span) {
            self.note(format!("… already included: {locator}\n"));
            return true;
        }
        let first_line = line_number(source, start);
        let mut section = format!(
            "// {display}:{first_line}-{} [{}] {}\n",
            sym.end_line,
            sym.kind.as_str(),
            sym.qualified_name()
        );
        let capacity = self.remaining();
        // Account for line prefixes too, not just raw bytes. If the exact
        // body does not fit, return its declaration locator instead.
        let body = source.get(start..sym.end_byte);
        let fits = body.is_some_and(|body| {
            if section.len().saturating_add(body.len()) > capacity {
                return false;
            }
            for (i, line) in body.lines().enumerate() {
                let _ = writeln!(section, "{}\t{line}", first_line + i);
                if section.len() > capacity {
                    return false;
                }
            }
            true
        });
        if !fits {
            self.note(format!("… body omitted by budget: {locator}\n"));
            return false;
        }
        self.text.push_str(&section);
        self.seen.insert(span);
        true
    }

    fn finish(mut self) -> String {
        if self.omitted > 0 {
            let _ = writeln!(
                self.text,
                "… {} items/notices omitted by budget; narrow the request or increase max_tokens",
                self.omitted
            );
        }
        debug_assert!(self.text.len() <= self.max_bytes);
        self.text
    }
}

impl Workspace {
    fn ensure_context_root(&self, state: &RootState) -> Result<()> {
        let now = self.root_state();
        if now.revision != state.revision || now.path != state.path {
            bail!("workspace root changed during context request; retry");
        }
        Ok(())
    }

    /// For explicit paths, preserve the existing canonical read grants
    /// (workspace or configured library). For discovered paths, callers
    /// additionally require the canonical path to equal the listed path.
    fn context_anchor(&self, state: &RootState, path: &Path) -> Result<PathBuf> {
        self.ensure_context_root(state)?;
        Ok(if path.starts_with(&state.path) {
            state.path.clone()
        } else {
            self.external_libraries(&state.path)
                .into_iter()
                .filter(|dir| path.starts_with(dir))
                .max_by_key(|dir| dir.components().count())
                .context("path escapes the context read scope")?
        })
    }

    fn context_open(&self, state: &RootState, path: &Path) -> Result<std::fs::File> {
        let anchor = self.context_anchor(state, path)?;
        let relative = path.strip_prefix(&anchor)?;
        let tree = WorktreeRoot::new_canonical(&anchor)
            .context("context read scope moved or cannot be pinned")?;
        tree.open_for_verified_read(relative)
            .context("cannot open a confined context file")
    }

    fn context_snapshot(&self, state: &RootState, path: &Path) -> Result<Arc<CachedFile>> {
        let handle = self.context_open(state, path)?;
        let file = self.cache.get_verified(path, handle)?;
        self.ensure_context_root(state)?;
        Ok(file)
    }

    pub fn read_symbols_batch(&self, params: &ReadSymbolsParams) -> Result<String> {
        if params.items.is_empty() || params.items.len() > MAX_READ_SYMBOLS {
            bail!("pass 1–{MAX_READ_SYMBOLS} items");
        }
        let state = self.root_state();
        let mut out = ContextOutput::new(params.max_tokens);
        let mut snapshots: HashMap<PathBuf, Arc<CachedFile>> = HashMap::new();

        let deadline = Instant::now() + Duration::from_secs(5);
        for (i, item) in params.items.iter().enumerate() {
            if Instant::now() >= deadline {
                out.note(format!(
                    "… {} items omitted by time limit; narrow the batch\n",
                    params.items.len() - i
                ));
                break;
            }
            if out.remaining() == 0 {
                out.omitted += params.items.len() - i;
                break;
            }
            self.ensure_context_root(&state)?;
            if item.path.trim().is_empty()
                || item.path.len() > MAX_CONTEXT_PATH_BYTES
                || item.name.trim().is_empty()
                || item.name.len() > MAX_CONTEXT_QUERY_BYTES
                || item.line == Some(0)
            {
                out.note(format!(
                    "… item {}: invalid path, name or declaration line\n",
                    i + 1
                ));
                continue;
            }
            let path = match self.resolve_read_in(&state.path, &item.path) {
                Ok(path) => path,
                Err(_) => {
                    out.note(format!(
                        "… item {} {:?}: path missing or outside readable scope\n",
                        i + 1,
                        item.path
                    ));
                    continue;
                }
            };
            let display = self.display_in(&state.path, &path);
            let file = match snapshots.get(&path).cloned() {
                Some(file) => file,
                None => match self.context_snapshot(&state, &path) {
                    Ok(file) => {
                        snapshots.insert(path.clone(), Arc::clone(&file));
                        file
                    }
                    Err(_) => {
                        out.note(format!(
                            "… item {} {display}: unreadable, unsupported or changed file\n",
                            i + 1
                        ));
                        continue;
                    }
                },
            };
            let name = item.name.trim();
            let mut matches = Workspace::matching_symbols(&file.parsed, name);
            if let Some(line) = item.line {
                matches.retain(|sym| sym.start_line == line);
            }
            if (file.parsed.incomplete || file.parsed.has_errors)
                && !out.note(format!(
                    "… {display}: partial/error-recovered AST; matches may be incomplete\n"
                ))
            {
                continue;
            }
            if matches.is_empty() {
                out.note(format!(
                    "… item {} {display}: symbol {name:?} not found\n",
                    i + 1
                ));
                continue;
            }
            if matches.len() > 1
                && !out.note(format!("… {display}: {name:?} has {} candidates (ambiguous); use a qualified name and declaration line\n", matches.len()))
            { continue; }
            for sym in matches.iter().take(MAX_SYMBOL_MATCHES) {
                out.body(&path, &display, &file, sym);
            }
            if matches.len() > MAX_SYMBOL_MATCHES {
                out.note(format!(
                    "… {} more candidates omitted\n",
                    matches.len() - MAX_SYMBOL_MATCHES
                ));
            }
        }
        self.ensure_context_root(&state)?;
        Ok(out.finish())
    }
}

use crate::ast::parser::Lang;
use crate::index::{
    cache::content_digest,
    names::{Query, SymbolNames},
    stamp::FileStamp,
};
use std::io::Read;
use std::time::{Duration, Instant};

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextQueryMode {
    #[default]
    Symbol,
    Text,
    Regex,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ContextQuery {
    /// Symbol name/fragment or text pattern.
    pub query: String,
    /// Optional readable directory or file.
    pub dir: Option<String>,
    /// Symbol kind restriction, for symbol mode only.
    pub kind: Option<SymbolKind>,
    #[serde(default)]
    pub mode: ContextQueryMode,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetContextParams {
    /// 1–8 queries, in desired order.
    pub queries: Vec<ContextQuery>,
    /// Candidates per query (default 3, maximum 5).
    pub limit: Option<usize>,
    /// Shared estimated token budget (default 4000, 256–16000).
    pub max_tokens: Option<usize>,
    /// Include bounded syntax-only identifier evidence in selected files.
    #[serde(default)]
    pub include_references: bool,
}

enum Matcher {
    Symbol(Box<Query>),
    Text(regex::Regex),
}

#[derive(Clone)]
struct Candidate {
    path: PathBuf,
    digest: [u8; 32],
    score: u8,
    line: usize,
    offset: usize, // symbol index or text byte location
    identity: Option<(String, Option<String>, SymbolKind)>,
}

fn verify_symbol_candidate<'a>(
    file: &'a CachedFile,
    candidate: &Candidate,
    query: &Query,
) -> Option<&'a Symbol> {
    if content_digest(file.source.as_bytes()) != candidate.digest {
        return None;
    }
    let names = SymbolNames::new(&file.parsed, &file.source);
    let index = candidate.offset;
    let (name, parent, kind) = candidate.identity.as_ref()?;
    let matched = names.name(index) == Some(name.as_str())
        && names.parent(index) == parent.as_deref()
        && names.kind_and_line(index) == Some((*kind, candidate.line))
        && query.score(name, parent.as_deref()) == Some(candidate.score);
    file.parsed.symbols.get(index).filter(|_| matched)
}

struct Search {
    matcher: Matcher,
    kind: Option<SymbolKind>,
    best: Vec<Candidate>,
    matches: usize,
    exact: usize,
    skipped: usize,
    partial: bool,
}

impl Search {
    fn record(&mut self, candidate: Candidate, limit: usize) {
        self.matches += 1;
        self.exact +=
            usize::from(candidate.score == 0 && matches!(self.matcher, Matcher::Symbol(_)));
        let idx = self.best.partition_point(|c| {
            (c.score, &c.path, c.line, c.offset)
                <= (
                    candidate.score,
                    &candidate.path,
                    candidate.line,
                    candidate.offset,
                )
        });
        if idx < limit {
            self.best.insert(idx, candidate);
            self.best.truncate(limit);
        }
    }
}

fn context_text(mut handle: std::fs::File) -> Result<String> {
    let before = handle.metadata()?;
    let stamp = FileStamp::from_metadata(&before)?;
    if !before.is_file() || stamp.len > text::MAX_FILE_BYTES {
        bail!("not a bounded regular file");
    }
    let mut bytes = Vec::new();
    (&mut handle)
        .take(text::MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != stamp.len
        || FileStamp::from_metadata(&handle.metadata()?)? != stamp
        || bytes.iter().take(8192).any(|b| *b == 0)
    {
        bail!("file changed or binary");
    }
    Ok(String::from_utf8(bytes)?)
}

impl ContextOutput {
    fn nearby(&mut self, path: &Path, display: &str, source: &str, line: usize) {
        let first = line.saturating_sub(3).max(1);
        let last = line.saturating_add(3);
        let mut section = format!("// {display}:{line} [text hit; nearby lines]\n");
        let mut end = first;
        for (i, text) in source
            .lines()
            .enumerate()
            .skip(first - 1)
            .take(last - first + 1)
        {
            end = i + 1;
            if text.len().saturating_add(section.len()) > self.remaining() {
                self.note(format!(
                    "… nearby lines omitted by budget: {display}:{line}\n"
                ));
                return;
            }
            let _ = writeln!(section, "{}\t{text}", i + 1);
        }
        let span = (path.to_owned(), usize::MAX - first, usize::MAX - end);
        if !self.seen.contains(&span) {
            if self.note(section) {
                self.seen.insert(span);
            }
        } else {
            self.note(format!(
                "… nearby lines already included: {display}:{line}\n"
            ));
        }
    }

    fn references(&mut self, file: &CachedFile, sym: &Symbol, display: &str) {
        // Only note syntax in the selected file. Do not claim binding.
        let hits = parser::identifier_occurrences(&file.parsed, &file.source, &sym.name);
        let locators: Vec<_> = hits
            .iter()
            .filter(|hit| hit.line != sym.start_line)
            .take(3)
            .map(|hit| format!("{display}:{}:{}", hit.line, hit.column + 1))
            .collect();
        if !locators.is_empty() {
            self.note(format!(
                "… identifier candidates (selected file only; not resolved references): {}\n",
                locators.join(", ")
            ));
        }
    }
}

impl Workspace {
    pub fn get_context(&self, params: &GetContextParams) -> Result<String> {
        if params.queries.is_empty() || params.queries.len() > 8 {
            bail!("pass 1–8 queries");
        }
        let state = self.root_state();
        let mut groups: Vec<(PathBuf, Vec<usize>)> = Vec::new();
        let mut searches = Vec::new();
        for (i, query) in params.queries.iter().enumerate() {
            if query.query.trim().is_empty() || query.query.len() > MAX_CONTEXT_QUERY_BYTES {
                bail!("query {} must contain 1–512 bytes of nonblank text", i + 1);
            }
            let scope = if let Some(dir) = &query.dir {
                if dir.len() > MAX_CONTEXT_PATH_BYTES || dir.trim().is_empty() {
                    bail!("invalid directory in query {}", i + 1);
                }
                self.resolve_read_in(&state.path, dir)?
            } else {
                self.require_scoped_root(&state)?;
                state.path.clone()
            };
            if let Some((_, indexes)) = groups.iter_mut().find(|(path, _)| path == &scope) {
                indexes.push(i);
            } else {
                groups.push((scope, vec![i]));
            }
            let matcher = match query.mode {
                ContextQueryMode::Symbol => {
                    Matcher::Symbol(Box::new(Query::new(query.query.trim())))
                }
                ContextQueryMode::Text | ContextQueryMode::Regex => {
                    if query.kind.is_some() {
                        bail!("kind applies only to symbol queries");
                    }
                    let pattern = match query.mode {
                        ContextQueryMode::Text => regex::escape(&query.query),
                        _ => query.query.clone(),
                    };
                    Matcher::Text(
                        regex::RegexBuilder::new(&pattern)
                            .multi_line(true)
                            .crlf(true)
                            .size_limit(MAX_REGEX_BYTES)
                            .build()?,
                    )
                }
            };
            searches.push(Search {
                matcher,
                kind: query.kind,
                best: Vec::new(),
                matches: 0,
                exact: 0,
                skipped: 0,
                partial: false,
            });
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let limit = params.limit.unwrap_or(3).clamp(1, 5);
        let mut remaining_files = self.max_files.min(20_000);

        for (scope, indexes) in groups {
            self.ensure_context_root(&state)?;
            if remaining_files == 0 || Instant::now() >= deadline - Duration::from_secs(1) {
                for i in indexes {
                    searches[i].partial = true;
                }
                continue;
            }
            let anchor = self.context_anchor(&state, &scope)?;
            let Some(tree) = WorktreeRoot::new_canonical(&anchor) else {
                for i in indexes {
                    searches[i].partial = true;
                }
                continue;
            };
            let open = |path: &Path| -> Result<std::fs::File> {
                self.ensure_context_root(&state)?;
                tree.open_for_verified_read(path.strip_prefix(&anchor)?)
                    .context("cannot open a confined context file")
            };
            let mut files = if scope.is_file() {
                vec![scope.clone()]
            } else {
                self.cache
                    .list_inventory(&scope, remaining_files.saturating_add(1))
                    .into_iter()
                    .map(|p| scope.join(p))
                    .collect()
            };
            files.sort();
            let mut partial = files.len() > remaining_files;
            files.truncate(remaining_files);
            for path in files {
                if Instant::now() >= deadline - Duration::from_secs(1) {
                    partial = true;
                    break;
                }
                remaining_files -= 1;
                if !path.starts_with(&scope) {
                    partial = true;
                    continue;
                }
                let supported = Lang::from_path(&path).is_some();
                if supported
                    && indexes
                        .iter()
                        .any(|&i| matches!(searches[i].matcher, Matcher::Symbol(_)))
                {
                    let names = open(&path)
                        .and_then(|handle| Ok(self.cache.verified_symbol_names(&path, handle)?));
                    for &i in &indexes {
                        let search = &mut searches[i];
                        let Matcher::Symbol(query) = &search.matcher else {
                            continue;
                        };
                        let Ok((names, digest)) = &names else {
                            search.skipped += 1;
                            continue;
                        };
                        search.partial |= names.incomplete();
                        // Only retain the best limit hits, not all names in the file.
                        let mut candidates = Vec::new();
                        let (mut total, mut exact) = (0, 0);
                        for (offset, score, line) in names.matches(query, search.kind) {
                            total += 1;
                            exact += usize::from(score == 0);
                            let key = (score, line, offset);
                            let at = candidates.partition_point(|c| *c <= key);
                            if at < limit {
                                candidates.insert(at, key);
                                candidates.truncate(limit);
                            }
                        }
                        search.matches += total - candidates.len();
                        search.exact += exact - candidates.iter().filter(|c| c.0 == 0).count();
                        for (score, line, offset) in candidates {
                            search.record(
                                Candidate {
                                    path: path.clone(),
                                    digest: *digest,
                                    score,
                                    line,
                                    offset,
                                    identity: Some((
                                        names.name(offset).unwrap_or_default().to_owned(),
                                        names.parent(offset).map(str::to_owned),
                                        names.kind_and_line(offset).expect("matching symbol").0,
                                    )),
                                },
                                limit,
                            );
                        }
                    }
                }
                if indexes
                    .iter()
                    .any(|&i| matches!(searches[i].matcher, Matcher::Text(_)))
                {
                    let raw = open(&path).and_then(context_text);
                    for &i in &indexes {
                        let search = &mut searches[i];
                        let Matcher::Text(pattern) = &search.matcher else {
                            continue;
                        };
                        let Ok(raw) = &raw else {
                            search.skipped += 1;
                            continue;
                        };
                        // Bound per-file match enumeration, including zero-width regexes.
                        let digest = content_digest(raw.as_bytes());
                        let hits: Vec<_> =
                            pattern.find_iter(raw).take(65).map(|m| m.start()).collect();
                        search.partial |= hits.len() > 64;
                        let (mut last_line, mut counted_line, mut last_offset) = (0, 1, 0);
                        for offset in hits.into_iter().take(64) {
                            counted_line +=
                                memchr::memchr_iter(b'\n', &raw.as_bytes()[last_offset..offset])
                                    .count();
                            last_offset = offset;
                            let line = counted_line;
                            if line == last_line {
                                continue;
                            }
                            last_line = line;
                            search.record(
                                Candidate {
                                    path: path.clone(),
                                    digest,
                                    score: u8::from(!supported),
                                    line,
                                    offset,
                                    identity: None,
                                },
                                limit,
                            );
                        }
                    }
                }
            }
            for i in indexes {
                searches[i].partial |= partial;
            }
        }

        let mut out = ContextOutput::new(params.max_tokens);
        for (query, mut search) in params.queries.iter().zip(searches) {
            if search.exact > 0 {
                search.best.retain(|c| c.score == 0);
                search.matches = search.exact;
            }
            self.ensure_context_root(&state)?;
            if !out.note(format!(
                "// query {:?}: {}{} candidate(s){}\n",
                query.query,
                if search.partial { "at least " } else { "" },
                search.matches,
                if search.matches > 1 {
                    " (ambiguous; not resolved)"
                } else {
                    ""
                }
            )) {
                continue;
            }
            if (search.partial || search.skipped > 0)
                && !out.note(format!("… incomplete search (file/time/match/AST bounds; {} unreadable/oversized files); narrow scope before relying on absence\n", search.skipped))
            { continue; }
            if search.matches > search.best.len() {
                out.note(format!(
                    "… {} additional candidates omitted by limit\n",
                    search.matches - search.best.len()
                ));
            }
            for candidate in search.best {
                if Instant::now() >= deadline {
                    out.note("… candidate body omitted by time limit; narrow scope\n".to_owned());
                    continue;
                }
                if out.remaining() == 0 {
                    out.omitted += 1;
                    continue;
                }
                let display = self.display_in(&state.path, &candidate.path);
                let snapshot = Lang::from_path(&candidate.path)
                    .and_then(|_| self.context_snapshot(&state, &candidate.path).ok());
                if let Some(file) = snapshot
                    .as_ref()
                    .filter(|f| content_digest(f.source.as_bytes()) == candidate.digest)
                {
                    let selected = match search.matcher {
                        Matcher::Symbol(ref query) => {
                            verify_symbol_candidate(file, &candidate, query)
                        }
                        Matcher::Text(_) => file
                            .parsed
                            .symbols
                            .iter()
                            .filter(|s| {
                                s.kind.is_callable()
                                    && s.start_byte <= candidate.offset
                                    && candidate.offset < s.end_byte
                            })
                            .min_by_key(|s| s.end_byte - s.start_byte),
                    };
                    if let Some(sym) = selected {
                        if (file.parsed.incomplete || file.parsed.has_errors)
                            && !out.note(format!("… {display}: partial/error-recovered AST\n"))
                        {
                            continue;
                        }
                        let included = out.body(&candidate.path, &display, file, sym);
                        if params.include_references && included {
                            out.references(file, sym, &display);
                        }
                        if included || matches!(search.matcher, Matcher::Symbol(_)) {
                            continue;
                        }
                    }
                }
                if matches!(search.matcher, Matcher::Text(_)) {
                    let raw = self
                        .context_open(&state, &candidate.path)
                        .and_then(context_text);
                    if let Ok(raw) = raw
                        && content_digest(raw.as_bytes()) == candidate.digest
                    {
                        out.nearby(&candidate.path, &display, &raw, candidate.line);
                        continue;
                    }
                }
                out.note(format!(
                    "… candidate changed or unreadable: {display}:{}; retry\n",
                    candidate.line
                ));
            }
        }
        self.ensure_context_root(&state)?;
        Ok(out.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, Workspace) {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.rs"), "fn exact() { println!(\"café marker\"); }\nfn exact_extra() {}\nstruct A;\nimpl A { fn common() {} }\nstruct B;\nimpl B { fn common() {} }\n").unwrap();
        fs::write(
            root.path().join("b.rs"),
            "fn helper() { exact(); }\nfn other() {}\n",
        )
        .unwrap();
        fs::write(
            root.path().join("readme.txt"),
            "one\ntwo\nplain marker\nfour\n",
        )
        .unwrap();
        fs::write(root.path().join(".hidden.rs"), "fn exact() {}\n").unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        (root, ws)
    }

    fn batch(ws: &Workspace, args: serde_json::Value) -> String {
        ws.read_symbols_batch(&serde_json::from_value(args).unwrap())
            .unwrap()
    }

    fn search(ws: &Workspace, args: serde_json::Value) -> String {
        ws.get_context(&serde_json::from_value(args).unwrap())
            .unwrap()
    }

    #[test]
    fn batch_order_duplicate_missing_ambiguous_and_utf8() {
        let (_root, ws) = fixture();
        let out = batch(
            &ws,
            serde_json::json!({"items":[
                {"path":"b.rs","name":"helper"},
                {"path":"a.rs","name":"exact"},
                {"path":"a.rs","name":"exact","line":1},
                {"path":"a.rs","name":"missing"},
                {"path":"a.rs","name":"common"},
                {"path":"a.rs","name":"A::common","line":4}
            ]}),
        );
        assert!(
            out.find("// b.rs:").unwrap() < out.find("// a.rs:").unwrap(),
            "{out}"
        );
        assert_eq!(out.matches("fn exact()").count(), 1, "{out}");
        assert!(
            out.contains("café marker") && out.contains("already included"),
            "{out}"
        );
        assert!(
            out.contains("not found") && out.contains("ambiguous"),
            "{out}"
        );
        assert!(
            out.contains("A::common") && out.contains("B::common"),
            "{out}"
        );
    }

    #[test]
    fn batch_budget_and_scope_are_explicit() {
        let (root, ws) = fixture();
        fs::write(
            root.path().join("huge.rs"),
            format!("fn huge() {{ let _s = \"{}\"; }}", "é".repeat(2000)),
        )
        .unwrap();
        let out = batch(
            &ws,
            serde_json::json!({"max_tokens":1,"items":[
                {"path":"huge.rs","name":"huge"},
                {"path":"../forbidden.rs","name":"hidden"}
            ]}),
        );
        assert!(out.len() <= 1024, "{out}");
        assert!(
            out.contains("body omitted by budget") && !out.contains("let _s"),
            "{out}"
        );
        assert!(out.contains("outside readable scope"), "{out}");
    }

    #[test]
    fn context_exact_name_precedes_fragments_and_honors_scope() {
        let (_root, ws) = fixture();
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"query":"exact"},{"query":"helper","dir":"b.rs"}]}),
        );
        assert!(
            out.contains("fn exact()") && out.contains("fn helper()"),
            "{out}"
        );
        assert!(
            !out.contains("fn exact_extra") && !out.contains(".hidden.rs"),
            "{out}"
        );
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"query":"common"}],"limit":1}),
        );
        assert!(
            out.contains("ambiguous") && out.contains("additional candidates omitted"),
            "{out}"
        );
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"query":"exact","dir":"b.rs"}]}),
        );
        assert!(out.contains("0 candidate(s)"), "{out}");
    }

    #[test]
    fn context_text_and_regex_return_verified_body_or_nearby_lines() {
        let (_root, ws) = fixture();
        let out = search(
            &ws,
            serde_json::json!({"queries":[
                {"query":"café marker","mode":"text","dir":"a.rs"},
                {"query":"plain m.rker","mode":"regex","dir":"readme.txt"}
            ]}),
        );
        assert!(
            out.contains("fn exact()") && out.contains("café marker"),
            "{out}"
        );
        assert!(
            out.contains("3\tplain marker") && out.contains("nearby lines"),
            "{out}"
        );
        assert!(
            ws.get_context(
                &serde_json::from_value(
                    serde_json::json!({"queries":[{"query":"[","mode":"regex"}]})
                )
                .unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn context_root_revision_and_truncation_are_explicit() {
        let (root, mut ws) = fixture();
        ws.max_files = 1;
        let out = search(&ws, serde_json::json!({"queries":[{"query":"absent"}]}));
        assert!(out.contains("incomplete search"), "{out}");
        let old = ws.root_state();
        let other = tempfile::tempdir().unwrap();
        ws.set_client_root(other.path()).unwrap();
        ws.set_client_root(root.path()).unwrap();
        assert!(ws.ensure_context_root(&old).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn context_rejects_external_symlink_without_library_permission() {
        let (root, ws) = fixture();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.rs"), "fn secret() {}").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.rs"),
            root.path().join("alias.rs"),
        )
        .unwrap();
        let batch = batch(
            &ws,
            serde_json::json!({"items":[{"path":"alias.rs","name":"secret"}]}),
        );
        assert!(!batch.contains("fn secret()"), "{batch}");
        let result = search(&ws, serde_json::json!({"queries":[{"query":"secret"}]}));
        assert!(!result.contains("fn secret()"), "{result}");
    }
    #[test]
    fn same_byte_same_line_candidate_revalidation_rejects_wrong_identity() {
        let (root, ws) = fixture();
        let path = root.path().join("same.rs");
        fs::write(&path, "fn first() {} fn second() {}").unwrap();
        let state = ws.root_state();
        let path = path.canonicalize().unwrap();
        let file = ws.context_snapshot(&state, &path).unwrap();
        let query = Query::new("first");
        let mut candidate = Candidate {
            path,
            digest: content_digest(file.source.as_bytes()),
            score: 0,
            line: 1,
            offset: 0,
            identity: Some(("first".to_owned(), None, SymbolKind::Function)),
        };
        assert!(verify_symbol_candidate(&file, &candidate, &query).is_some());
        candidate.offset = 1;
        assert!(verify_symbol_candidate(&file, &candidate, &query).is_none());
        candidate.offset = 0;
        candidate.digest = [0; 32];
        assert!(verify_symbol_candidate(&file, &candidate, &query).is_none());
    }

    #[test]
    fn nearby_omission_never_becomes_seen_and_body_remains_whole() {
        let mut out = ContextOutput::new(Some(256));
        let path = Path::new("test.rs");
        let raw = "x".repeat(860);
        out.nearby(path, "test.rs", &raw, 1);
        assert!(out.seen.is_empty());
        assert!(!out.finish().contains(&raw));
    }
}
