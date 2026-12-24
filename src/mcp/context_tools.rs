//! Bounded context reads. The response is an explicit set of AST snapshots,
//! not a transactional workspace snapshot or a semantic resolution.
use super::*;
use crate::index::cache::CachedFile;
use crate::index::worktree::WorktreeRoot;
use std::collections::HashSet;
#[path = "context_task.rs"]
mod task;
use task::{
    MAX_TASK_SCAN_BYTES, MAX_TERMS, TASK_ITEM_BYTES, TaskHit, TaskIndex, TaskQuery, TaskStats,
};
const TASK_POOL: usize = 96;
const TASK_FILE_POOL: usize = 16;
const MAX_CANDIDATE_IDENTITY_BYTES: usize = 1024;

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
        self.body_with_limit(path, display, file, sym, None)
    }

    fn body_with_limit(
        &mut self,
        path: &Path,
        display: &str,
        file: &CachedFile,
        sym: &Symbol,
        task_limit: Option<usize>,
    ) -> bool {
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
        let capacity = self.remaining().min(task_limit.unwrap_or(usize::MAX));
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
            if task_limit.is_none() {
                self.note(format!("… body omitted by budget: {locator}\n"));
            }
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
    /// Rank lexical task/symptom clues against AST definitions and their bodies.
    Task,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ContextQuery {
    /// Symbol name/fragment, text pattern, or a task description with concrete keywords.
    pub query: String,
    /// Optional readable directory or file.
    pub dir: Option<String>,
    /// Optional symbol kind (function, method, struct, class, etc.); for symbol/task only.
    /// Invalid names are reported per query so valid siblings still run.
    pub kind: Option<String>,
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
    Invalid(&'static str),
    Symbol(Box<Query>),
    Text(regex::Regex),
    Task(Box<TaskQuery>),
}

type CandidateIdentity = (String, Option<String>, SymbolKind);

#[derive(Clone)]
struct Candidate {
    path: PathBuf,
    digest: [u8; 32],
    score: u32,
    line: usize,
    offset: usize, // symbol index or text byte location
    identity: Option<Arc<CandidateIdentity>>,
    task: Option<(TaskHit, (usize, usize))>,
}

fn candidate_identity(
    name: &str,
    parent: Option<&str>,
    kind: SymbolKind,
) -> Option<Arc<CandidateIdentity>> {
    if name.len().saturating_add(parent.map_or(0, str::len)) > MAX_CANDIDATE_IDENTITY_BYTES {
        return None;
    }
    Some(Arc::new((name.to_owned(), parent.map(str::to_owned), kind)))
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
    let (name, parent, kind) = candidate.identity.as_deref()?;
    let matched = names.name(index) == Some(name.as_str())
        && names.parent(index) == parent.as_deref()
        && names.kind_and_line(index) == Some((*kind, candidate.line))
        && query.score(name, parent.as_deref()).map(u32::from) == Some(candidate.score);
    file.parsed.symbols.get(index).filter(|_| matched)
}

fn verify_task_candidate<'a>(file: &'a CachedFile, candidate: &Candidate) -> Option<&'a Symbol> {
    if content_digest(file.source.as_bytes()) != candidate.digest {
        return None;
    }
    let (_, span) = candidate.task?;
    let (name, parent, kind) = candidate.identity.as_deref()?;
    let sym = file.parsed.symbols.get(candidate.offset)?;
    (sym.name == *name
        && &sym.parent == parent
        && sym.kind == *kind
        && sym.start_line == candidate.line
        && (sym.start_byte, sym.end_byte) == span)
        .then_some(sym)
}

struct Search {
    matcher: Matcher,
    kind: Option<SymbolKind>,
    best: Vec<Candidate>,
    best_test: Option<Candidate>,
    term_best: [Option<Candidate>; MAX_TERMS],
    task_stats: TaskStats,
    matches: usize,
    exact: usize,
    skipped: usize,
    partial: bool,
}

impl Search {
    fn new(matcher: Matcher, kind: Option<SymbolKind>) -> Self {
        Self {
            matcher,
            kind,
            best: Vec::new(),
            best_test: None,
            term_best: std::array::from_fn(|_| None),
            task_stats: TaskStats::default(),
            matches: 0,
            exact: 0,
            skipped: 0,
            partial: false,
        }
    }

    fn finalize_task(&mut self, limit: usize) {
        let Matcher::Task(query) = &self.matcher else {
            return;
        };
        let weights = self.task_stats.weights(query);
        for candidate in self.term_best.iter_mut().filter_map(Option::take) {
            if !self
                .best
                .iter()
                .any(|c| c.path == candidate.path && c.offset == candidate.offset)
            {
                self.best.push(candidate);
            }
        }
        if let Some(test) = self.best_test.take()
            && !self
                .best
                .iter()
                .any(|c| c.path == test.path && c.offset == test.offset)
        {
            self.best.push(test);
        }
        for c in &mut self.best {
            if let Some((ref mut hit, _)) = c.task {
                hit.rerank(&weights);
                c.score = hit.score;
            }
        }
        self.best.sort_by(|a, b| {
            (a.score, &a.path, a.line, a.offset).cmp(&(b.score, &b.path, b.line, b.offset))
        });
        let best_test = self
            .best
            .iter()
            .find(|c| {
                c.task
                    .is_some_and(|(h, _)| h.is_test && h.mask.count_ones() >= 2)
            })
            .cloned();
        self.best.truncate(limit);
        if limit >= 3
            && self.best.len() >= 3
            && !self
                .best
                .iter()
                .any(|c| c.task.is_some_and(|(h, _)| h.is_test))
            && let Some(test) = best_test
            && self
                .best
                .last()
                .is_some_and(|last| (u32::MAX - test.score) * 3 >= (u32::MAX - last.score) * 2)
        {
            self.best.pop();
            self.best.push(test);
        }
    }

    fn record(&mut self, candidate: Candidate, limit: usize) {
        self.matches += 1;
        self.exact +=
            usize::from(candidate.score == 0 && matches!(self.matcher, Matcher::Symbol(_)));
        if let Some((hit, _)) = candidate.task
            && hit.is_test
            && hit.mask.count_ones() >= 2
            && self.best_test.as_ref().is_none_or(|best| {
                (candidate.score, &candidate.path, candidate.line)
                    < (best.score, &best.path, best.line)
            })
        {
            self.best_test = Some(candidate.clone());
        }
        let limit = if let Some((hit, _)) = candidate.task {
            for (i, slot) in self.term_best.iter_mut().enumerate() {
                if hit.mask & (1 << i) != 0
                    && slot.as_ref().is_none_or(|prev| {
                        (
                            candidate.score,
                            &candidate.path,
                            candidate.line,
                            candidate.offset,
                        ) < (prev.score, &prev.path, prev.line, prev.offset)
                    })
                {
                    *slot = Some(candidate.clone());
                }
            }
            TASK_POOL
        } else {
            limit
        };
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

fn context_text(handle: std::fs::File) -> Result<String> {
    context_text_limit(handle, text::MAX_FILE_BYTES)
}

fn context_text_limit(mut handle: std::fs::File, max_bytes: u64) -> Result<String> {
    let before = handle.metadata()?;
    let stamp = FileStamp::from_metadata(&before)?;
    if !before.is_file() || stamp.len > max_bytes {
        bail!("not a bounded regular file");
    }
    let mut bytes = Vec::new();
    (&mut handle).take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != stamp.len
        || FileStamp::from_metadata(&handle.metadata()?)? != stamp
        || bytes.iter().take(8192).any(|b| *b == 0)
    {
        bail!("file changed or binary");
    }
    Ok(String::from_utf8(bytes)?)
}

impl ContextOutput {
    fn task_body(
        &mut self,
        path: &Path,
        display: &str,
        file: &CachedFile,
        sym: &Symbol,
        query: &TaskQuery,
        hit: TaskHit,
    ) -> bool {
        let label = format!(
            "… task candidate ({}) matched: {}\n",
            if hit.is_test { "test-like" } else { "non-test" },
            query.label(hit.mask)
        );
        // Leave a compact header and body budget for other candidates. Never
        // silently print a partial definition as a full one.
        let cap = self.remaining().min(TASK_ITEM_BYTES);
        let label_len = label.len();
        if label_len >= cap {
            self.omitted += 1;
            return false;
        }
        if !self.note(label) {
            return false;
        }
        let cap = cap - label_len;
        if self.body_with_limit(path, display, file, sym, Some(cap)) {
            return true;
        }
        let Some(body) = file.source.get(sym.start_byte..sym.end_byte) else {
            return false;
        };
        // Only inspect the exact definition span. In particular, do not
        // include unrelated code on the same physical line.
        let focus = hit.line.clamp(sym.start_line, sym.end_line);
        let signature = if sym.signature.len() <= 240 {
            sym.signature.as_str()
        } else {
            "[signature omitted: oversized]"
        };
        for radius in (0usize..=14).rev() {
            let first = focus.saturating_sub(radius).max(sym.start_line);
            let last = focus.saturating_add(radius).min(sym.end_line);
            let mut section = format!(
                "// {display}:{}-{} [{}] {} [PARTIAL EXCERPT ONLY; lines {first}-{last}; signature: {signature}]\n",
                sym.start_line,
                sym.end_line,
                sym.kind.as_str(),
                sym.qualified_name()
            );
            let mut span = None;
            let mut cursor = sym.start_byte;
            let mut fits = section.len() <= cap;
            for (i, raw_line) in body.split_inclusive('\n').enumerate() {
                let line_num = sym.start_line + i;
                let start = cursor;
                cursor += raw_line.len();
                if line_num < first {
                    continue;
                }
                if line_num > last {
                    break;
                }
                let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
                let line = line.strip_suffix('\r').unwrap_or(line);
                if section.len().saturating_add(line.len()).saturating_add(24) > cap {
                    fits = false;
                    break;
                }
                let _ = writeln!(section, "{line_num}\t{line}");
                let (initial, _) = span.unwrap_or((start, cursor));
                span = Some((initial, cursor));
            }
            if fits && let Some((start, end)) = span {
                let span = (path.to_owned(), start, end);
                if self.seen.contains(&span) {
                    self.note(format!(
                        "… excerpt already included: {display}:{first}-{last}\n"
                    ));
                    return true;
                }
                if self.note(section) {
                    self.seen.insert(span);
                    return true;
                }
                return false;
            }
        }
        self.note(format!(
            "… exact task excerpt omitted by budget: {display}:{}-{} [{}] {}\n",
            sym.start_line,
            sym.end_line,
            sym.kind.as_str(),
            sym.qualified_name()
        ));
        false
    }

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
            // Scope authorization is global and fail-closed. Missing/invalid
            // directories and malformed patterns are local query failures.
            let scope = if let Some(dir) = &query.dir {
                if dir.len() > MAX_CONTEXT_PATH_BYTES || dir.trim().is_empty() {
                    searches.push(Search::new(Matcher::Invalid("invalid dir"), None));
                    continue;
                }
                let path = match canonical_in(&state.path, dir) {
                    Ok(path) => path,
                    Err(_) => {
                        searches.push(Search::new(
                            Matcher::Invalid("dir missing or unreadable"),
                            None,
                        ));
                        continue;
                    }
                };
                if !path.starts_with(&state.path) && !self.in_library(&state.path, &path) {
                    bail!("query {} path escapes approved read scope", i + 1);
                }
                if !path.is_file() && !path.is_dir() {
                    searches.push(Search::new(
                        Matcher::Invalid("dir must be a file or directory"),
                        None,
                    ));
                    continue;
                }
                path
            } else {
                self.require_scoped_root(&state)?;
                state.path.clone()
            };
            if query.query.trim().is_empty() || query.query.len() > MAX_CONTEXT_QUERY_BYTES {
                searches.push(Search::new(
                    Matcher::Invalid("query must contain 1–512 bytes of nonblank text"),
                    None,
                ));
                continue;
            }
            let kind = if let Some(kind) = &query.kind {
                match serde_json::from_value::<SymbolKind>(serde_json::Value::String(kind.clone()))
                {
                    Ok(kind) => Some(kind),
                    Err(_) => {
                        searches.push(Search::new(Matcher::Invalid("unknown symbol kind"), None));
                        continue;
                    }
                }
            } else {
                None
            };
            let matcher = match query.mode {
                ContextQueryMode::Symbol => {
                    Matcher::Symbol(Box::new(Query::new(query.query.trim())))
                }
                ContextQueryMode::Task => match TaskQuery::new(&query.query) {
                    Ok(query) => Matcher::Task(Box::new(query)),
                    Err(_) => Matcher::Invalid("task query needs nontrivial technical keywords"),
                },
                ContextQueryMode::Text | ContextQueryMode::Regex => {
                    if kind.is_some() {
                        Matcher::Invalid("kind applies only to symbol or task queries")
                    } else {
                        let pattern = match query.mode {
                            ContextQueryMode::Text => regex::escape(&query.query),
                            _ => query.query.clone(),
                        };
                        match regex::RegexBuilder::new(&pattern)
                            .multi_line(true)
                            .crlf(true)
                            .size_limit(MAX_REGEX_BYTES)
                            .build()
                        {
                            Ok(pattern) => Matcher::Text(pattern),
                            Err(_) => Matcher::Invalid("invalid or oversized regex pattern"),
                        }
                    }
                }
            };
            if !matches!(matcher, Matcher::Invalid(_)) {
                if let Some((_, indexes)) = groups.iter_mut().find(|(path, _)| path == &scope) {
                    indexes.push(i);
                } else {
                    groups.push((scope, vec![i]));
                }
            }
            searches.push(Search::new(matcher, kind));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let limit = params.limit.unwrap_or(3).clamp(1, 5);
        let mut remaining_files = self.max_files.min(20_000);
        let mut task_bytes = MAX_TASK_SCAN_BYTES;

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
                if !path.starts_with(&scope) || path.as_os_str().len() > MAX_CONTEXT_PATH_BYTES {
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
                            let Some(identity) = candidate_identity(
                                names.name(offset).unwrap_or_default(),
                                names.parent(offset),
                                names.kind_and_line(offset).expect("matching symbol").0,
                            ) else {
                                search.partial = true;
                                continue;
                            };
                            search.record(
                                Candidate {
                                    path: path.clone(),
                                    digest: *digest,
                                    score: u32::from(score),
                                    line,
                                    offset,
                                    task: None,
                                    identity: Some(identity),
                                },
                                limit,
                            );
                        }
                    }
                }
                if supported
                    && indexes
                        .iter()
                        .any(|&i| matches!(searches[i].matcher, Matcher::Task(_)))
                {
                    if task_bytes == 0 {
                        for &i in &indexes {
                            if matches!(searches[i].matcher, Matcher::Task(_)) {
                                searches[i].partial = true;
                            }
                        }
                    } else {
                        let factor = 2 + 4 * indexes
                            .iter()
                            .filter(|&&i| matches!(searches[i].matcher, Matcher::Task(_)))
                            .count();
                        let read_limit = text::MAX_FILE_BYTES.min((task_bytes / factor) as u64);
                        let raw = open(&path).and_then(|h| context_text_limit(h, read_limit));
                        match raw {
                            Ok(raw) => {
                                // Include each task's tokenization and a verified AST reread in the
                                // total bounded work allowance. Never rank unverified text+AST pairs.
                                let cost = raw.len().saturating_mul(factor);
                                if cost > task_bytes {
                                    task_bytes = 0;
                                    for &i in &indexes {
                                        if matches!(searches[i].matcher, Matcher::Task(_)) {
                                            searches[i].partial = true;
                                        }
                                    }
                                } else {
                                    task_bytes -= cost;
                                    let digest = content_digest(raw.as_bytes());
                                    // Parse only files that actually contain task terms.
                                    let relative = path.strip_prefix(&state.path).unwrap_or(&path);
                                    let display_path = relative.to_string_lossy();
                                    let mut relevant = false;
                                    for &i in &indexes {
                                        let search = &mut searches[i];
                                        if let Matcher::Task(query) = &search.matcher {
                                            let mask = query.mask(&raw);
                                            search
                                                .task_stats
                                                .observe(mask | query.mask(&display_path));
                                            relevant |= mask != 0;
                                        }
                                    }
                                    if relevant {
                                        let snapshot = open(&path)
                                            .and_then(|h| Ok(self.cache.get_verified(&path, h)?));
                                        for &i in &indexes {
                                            let search = &mut searches[i];
                                            let Matcher::Task(query) = &search.matcher else {
                                                continue;
                                            };
                                            let Ok(file) = &snapshot else {
                                                search.skipped += 1;
                                                continue;
                                            };
                                            if content_digest(file.source.as_bytes()) != digest {
                                                search.skipped += 1;
                                                continue;
                                            }
                                            search.partial |=
                                                file.parsed.incomplete || file.parsed.has_errors;
                                            let mut index =
                                                TaskIndex::new(query, relative, &file.source)
                                                    .with_kind(search.kind.is_some());
                                            let mut hits = Vec::new();
                                            // Stream a bounded per-file top-k (and best test) instead of
                                            // retaining every candidate or source body.
                                            let mut best_test: Option<(TaskHit, usize)> = None;
                                            let mut term_best: [Option<(TaskHit, usize)>;
                                                MAX_TERMS] = [None; MAX_TERMS];
                                            let mut total: usize = 0;
                                            for (offset, sym) in
                                                file.parsed.symbols.iter().enumerate()
                                            {
                                                if Instant::now()
                                                    >= deadline - Duration::from_secs(1)
                                                {
                                                    search.partial = true;
                                                    break;
                                                }
                                                if search.kind.is_some_and(|kind| sym.kind != kind)
                                                {
                                                    continue;
                                                }
                                                if sym.name.len().saturating_add(
                                                    sym.parent.as_ref().map_or(0, String::len),
                                                ) > MAX_CANDIDATE_IDENTITY_BYTES
                                                {
                                                    search.partial = true;
                                                    continue;
                                                }
                                                let Some(hit) = index.rank(sym) else { continue };
                                                total += 1;
                                                for (i, slot) in term_best.iter_mut().enumerate() {
                                                    if hit.mask & (1 << i) != 0
                                                        && slot.as_ref().is_none_or(
                                                            |(prev, prev_offset)| {
                                                                (hit.score, offset)
                                                                    < (prev.score, *prev_offset)
                                                            },
                                                        )
                                                    {
                                                        *slot = Some((hit, offset));
                                                    }
                                                }
                                                if hit.is_test
                                                    && hit.mask.count_ones() >= 2
                                                    && best_test.as_ref().is_none_or(
                                                        |(prev, prev_offset)| {
                                                            (hit.score, offset)
                                                                < (prev.score, *prev_offset)
                                                        },
                                                    )
                                                {
                                                    best_test = Some((hit, offset));
                                                }
                                                let rank = (hit.score, sym.start_line, offset);
                                                let at = hits.partition_point(
                                                    |(h, n): &(TaskHit, usize)| {
                                                        (
                                                            h.score,
                                                            file.parsed.symbols[*n].start_line,
                                                            *n,
                                                        ) <= rank
                                                    },
                                                );
                                                if at < TASK_FILE_POOL {
                                                    hits.insert(at, (hit, offset));
                                                    hits.truncate(TASK_FILE_POOL);
                                                }
                                            }
                                            search.partial |= index.partial;
                                            if let Some(hit) = best_test
                                                && !hits.iter().any(|(_, offset)| *offset == hit.1)
                                            {
                                                hits.push(hit);
                                            }
                                            for hit in term_best.into_iter().flatten() {
                                                if !hits.iter().any(|(_, offset)| *offset == hit.1)
                                                {
                                                    hits.push(hit);
                                                }
                                            }
                                            search.matches += total.saturating_sub(hits.len());
                                            for (hit, offset) in hits {
                                                let sym = &file.parsed.symbols[offset];
                                                search.record(
                                                    Candidate {
                                                        path: path.clone(),
                                                        digest,
                                                        score: hit.score,
                                                        line: sym.start_line,
                                                        offset,
                                                        identity: candidate_identity(
                                                            &sym.name,
                                                            sym.parent.as_deref(),
                                                            sym.kind,
                                                        ),
                                                        task: Some((
                                                            hit,
                                                            (sym.start_byte, sym.end_byte),
                                                        )),
                                                    },
                                                    limit,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                for &i in &indexes {
                                    if matches!(searches[i].matcher, Matcher::Task(_)) {
                                        searches[i].skipped += 1;
                                    }
                                }
                            }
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
                                    score: u32::from(!supported),
                                    line,
                                    offset,
                                    identity: None,
                                    task: None,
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
        for (i, (query, mut search)) in params.queries.iter().zip(searches).enumerate() {
            self.ensure_context_root(&state)?;
            if let Matcher::Invalid(reason) = search.matcher {
                out.note(format!(
                    "… query {} invalid: {reason}; other queries processed independently\n",
                    i + 1
                ));
                continue;
            }
            if search.exact > 0 {
                search.best.retain(|c| c.score == 0);
                search.matches = search.exact;
            }
            search.finalize_task(limit);
            self.ensure_context_root(&state)?;
            if !out.note(format!(
                "// query {:?}: {}{} candidate(s){}\n",
                query.query,
                if search.partial { "at least " } else { "" },
                search.matches,
                if matches!(search.matcher, Matcher::Task(_)) {
                    " (lexically ranked; not semantic or root-cause resolution)"
                } else if search.matches > 1 {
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
                        Matcher::Task(_) => verify_task_candidate(file, &candidate),
                        Matcher::Invalid(_) => None,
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
                        let included = if let Matcher::Task(ref query) = search.matcher {
                            let Some((hit, _)) = candidate.task else {
                                continue;
                            };
                            out.task_body(&candidate.path, &display, file, sym, query, hit)
                        } else {
                            out.body(&candidate.path, &display, file, sym)
                        };
                        if params.include_references && included {
                            out.references(file, sym, &display);
                        }
                        if included
                            || matches!(search.matcher, Matcher::Symbol(_) | Matcher::Task(_))
                        {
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
        let bad = search(
            &ws,
            serde_json::json!({"queries":[{"query":"[","mode":"regex"}]}),
        );
        assert!(bad.contains("invalid or oversized regex pattern"), "{bad}");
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
            identity: candidate_identity("first", None, SymbolKind::Function),
            task: None,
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
    #[test]
    fn task_mode_ranks_distinct_nearby_terms_above_repetitive_decoys() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::write(
            dir.join("decoy.rs"),
            format!("fn cache() {{ let _s = \"{}\"; }}", "cache ".repeat(100)),
        )
        .unwrap();
        fs::write(dir.join("validation.rs"), "fn refresh_entry() { let stale_digest = restore_cache(); check_timestamp(stale_digest); }\nfn unrelated() {}\n").unwrap();
        fs::create_dir(dir.join("tests")).unwrap();
        fs::write(
            dir.join("tests/validation.rs"),
            "fn test_cache_timestamp() { assert_eq!(restore_cache(), stale_digest); }",
        )
        .unwrap();
        let ws = Workspace::new(dir).unwrap();
        let args = serde_json::json!({"queries":[{"mode":"task","query":"stale cache restored timestamp digest"}],"limit":3,"max_tokens":2000});
        let out = search(&ws, args.clone());
        assert!(out.contains("fn refresh_entry()"), "{out}");
        assert!(
            out.find("fn refresh_entry()").unwrap() < out.find("fn cache()").unwrap_or(usize::MAX),
            "{out}"
        );
        assert!(out.contains("test-like"), "{out}");
        assert!(
            out.contains("lexically ranked") && out.contains("not semantic"),
            "{out}"
        );
        assert_eq!(out, search(&ws, args));
    }

    #[test]
    fn task_mode_large_definition_returns_labeled_exact_utf8_excerpt() {
        let root = tempfile::tempdir().unwrap();
        let long = "    let filler = 1234567890;\n".repeat(160);
        let raw = format!(
            "fn oversized() {{\n{long}    let café = stale_digest;\n    let timestamp = refresh(café);\n{long}}}\n"
        );
        fs::write(root.path().join("large.rs"), &raw).unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"café stale digest timestamp refresh"}],"max_tokens":500, "limit":1}),
        );
        assert!(
            out.contains("PARTIAL EXCERPT ONLY") && out.contains("signature: fn oversized()"),
            "{out}"
        );
        assert!(out.contains("162\t    let café = stale_digest;"), "{out}");
        assert!(
            out.contains("163\t    let timestamp = refresh(café);"),
            "{out}"
        );
        assert!(!out.contains("1\tfn oversized()"), "{out}");
        assert!(out.len() <= 2000, "{out}");
    }

    #[test]
    fn task_mode_scope_ignore_same_line_and_kind_constraints() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::write(
            dir.join("same.rs"),
            "fn actual() { let _ = stale_digest; } fn decoy() {}",
        )
        .unwrap();
        fs::write(
            dir.join(".hidden.rs"),
            "fn hidden() { let _ = stale_digest; }",
        )
        .unwrap();
        fs::write(
            dir.join("ignore.rs"),
            "fn ignored() { let _ = stale_digest; }",
        )
        .unwrap();
        fs::write(dir.join(".gitignore"), "ignore.rs\n").unwrap();
        let ws = Workspace::new(dir).unwrap();
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"stale digest","dir":"same.rs","kind":"function"}]}),
        );
        assert!(
            out.contains("fn actual()") && !out.contains("fn decoy()"),
            "{out}"
        );
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"stale digest"}]}),
        );
        assert!(
            !out.contains("fn hidden()") && !out.contains("fn ignored()"),
            "{out}"
        );
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"stale digest","dir":"same.rs","kind":"struct"}]}),
        );
        assert!(out.contains("0 candidate(s)"), "{out}");
    }

    #[test]
    fn task_mode_query_and_scan_limits_fail_explicitly() {
        let (root, mut ws) = fixture();
        fs::write(
            root.path().join("too_big.rs"),
            format!(
                "fn target() {{ let _ = \"{}\"; }}",
                "stale ".repeat(400_000)
            ),
        )
        .unwrap();
        ws.max_files = 1;
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"stale exact"}]}),
        );
        assert!(out.contains("incomplete search"), "{out}");
        let bad = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"a the and"}]}),
        );
        assert!(
            bad.contains("task query needs nontrivial technical keywords"),
            "{bad}"
        );
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"stale","dir":"too_big.rs"}]}),
        );
        assert!(out.contains("incomplete search"), "{out}");
        assert!(!out.contains("fn target()"), "{out}");
    }
    #[test]
    fn task_candidate_same_digest_rejects_wrong_span_and_omission_is_visible() {
        let (root, ws) = fixture();
        let path = root.path().join("a.rs").canonicalize().unwrap();
        let file = ws.context_snapshot(&ws.root_state(), &path).unwrap();
        let sym = &file.parsed.symbols[0];
        let query = TaskQuery::new("exact café marker").unwrap();
        let hit = TaskIndex::new(&query, &path, &file.source)
            .rank(sym)
            .unwrap();
        let mut candidate = Candidate {
            path: path.clone(),
            digest: content_digest(file.source.as_bytes()),
            score: hit.score,
            line: sym.start_line,
            offset: 0,
            identity: candidate_identity(&sym.name, sym.parent.as_deref(), sym.kind),
            task: Some((hit, (sym.start_byte, sym.end_byte))),
        };
        assert!(verify_task_candidate(&file, &candidate).is_some());
        candidate.task = Some((hit, (sym.start_byte + 1, sym.end_byte)));
        assert!(verify_task_candidate(&file, &candidate).is_none());
        candidate.task = Some((hit, (sym.start_byte, sym.end_byte)));
        candidate.digest = [0; 32];
        assert!(verify_task_candidate(&file, &candidate).is_none());

        let mut out = ContextOutput::new(Some(256));
        let almost_full = "x".repeat(out.remaining() - 1);
        assert!(out.note(almost_full));
        assert!(!out.task_body(&path, "a.rs", &file, sym, &query, hit));
        assert!(out.finish().contains("omitted by budget"));
    }
    #[test]
    fn context_bad_siblings_do_not_discard_valid_queries_but_scope_escape_fails() {
        let (_root, ws) = fixture();
        let out = search(
            &ws,
            serde_json::json!({"queries":[
                {"query":"exact","dir":"a.rs"},
                {"query":"missing","dir":"nonexistent"},
                {"query":"[","mode":"regex"},
                {"query":"exact","kind":"made_up"},
                {"query":"marker","mode":"text","kind":"function"},
                {"query":"common","dir":"a.rs","kind":"method"},
                {"query":"helper","dir":"b.rs"}
            ]}),
        );
        assert!(
            out.contains("fn exact()") && out.contains("fn helper()"),
            "{out}"
        );
        assert!(
            out.contains("query 2 invalid: dir missing or unreadable"),
            "{out}"
        );
        assert!(
            out.contains("query 3 invalid: invalid or oversized regex pattern"),
            "{out}"
        );
        assert!(
            out.contains("query 4 invalid: unknown symbol kind"),
            "{out}"
        );
        assert!(out.contains("query 5 invalid: kind applies only"), "{out}");
        assert!(out.contains("ambiguous"), "{out}");
        let outside = tempfile::tempdir().unwrap();
        let params = serde_json::from_value(serde_json::json!({"queries":[
            {"query":"exact","dir":"a.rs"},
            {"query":"secret","dir":outside.path()}
        ]}))
        .unwrap();
        assert!(ws.get_context(&params).is_err());
    }

    #[test]
    fn task_affinity_keeps_code_compounds_and_downweights_prose_constants() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::create_dir(dir.join("queue")).unwrap();
        fs::write(dir.join("queue/worker.rs"), "fn reject_full() { let limit = io_queue.capacity(); let timeout = deadline(); if limit == 0 { cancel_pending(timeout); } }").unwrap();
        fs::write(dir.join("instructions.rs"), "const HELP: &str = \"io_queue capacity timeout deadline reject pending cancellation limit worker bounded\";").unwrap();
        for i in 0..5 {
            fs::write(
                dir.join(format!("common{i}.rs")),
                "fn ordinary() { let _ = capacity(); }",
            )
            .unwrap();
        }
        let ws = Workspace::new(dir).unwrap();
        let query = "Please identify and fix the task regression: io_queue full capacity timeout deadline cancellation pending worker reject";
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":query}],"limit":1}),
        );
        assert!(out.contains("fn reject_full()"), "{out}");
        assert!(!out.contains("const HELP"), "{out}");
        let constants = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":query,"kind":"constant"}],"limit":1}),
        );
        assert!(constants.contains("const HELP"), "{constants}");
    }
    #[test]
    fn task_pool_identity_cap_reports_incomplete_search() {
        let root = tempfile::tempdir().unwrap();
        let long_name = format!("needle_{}", "x".repeat(MAX_CANDIDATE_IDENTITY_BYTES + 10));
        fs::write(
            root.path().join("long.rs"),
            format!("fn {long_name}() {{ let _ = marker; }}"),
        )
        .unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        assert!(candidate_identity(&long_name, None, SymbolKind::Function).is_none());
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"task","query":"needle marker"}],"limit":1}),
        );
        assert!(out.contains("incomplete search"), "{out}");
        assert!(!out.contains(&long_name), "{out}");
    }
}
