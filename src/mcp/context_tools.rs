//! Bounded context reads. The response is an explicit set of AST snapshots,
//! not a transactional workspace snapshot or a semantic resolution.
use super::*;
use crate::index::cache::CachedFile;
use crate::index::worktree::WorktreeRoot;
#[path = "context_related.rs"]
mod related;
#[path = "context_task.rs"]
mod task;
use task::{
    MAX_TASK_SCAN_BYTES, MAX_TERMS, TASK_ITEM_BYTES, TaskHit, TaskIndex, TaskQuery, TaskStats,
};
const TASK_POOL: usize = 96;
const TASK_FILE_POOL: usize = 16;
const MAX_CANDIDATE_IDENTITY_BYTES: usize = 1024;
// Text context searches group matches within verified AST spans, but never
// parse an unbounded corpus solely to group results.
const MAX_TEXT_GROUP_FILES: usize = 128;
const MAX_TEXT_GROUP_BYTES: usize = 16 * 1024 * 1024;
const MAX_TEXT_GROUP_LINES: usize = 16;
const MAX_TEXT_HIT_LINES: usize = 4;
const MAX_TEXT_SYMBOL_VISITS: usize = 200_000;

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
    seen: Vec<CoveredSpan>,
}

struct CoveredSpan {
    path: PathBuf,
    digest: [u8; 32],
    start: usize,
    end: usize,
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
            seen: Vec::new(),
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

    // Reuse exact bytes already returned, not merely equal path/line
    // numbers: another query may have observed a newer file generation.
    fn covered(&self, path: &Path, digest: &[u8; 32], start: usize, end: usize) -> bool {
        self.seen.iter().any(|span| {
            span.path == path && &span.digest == digest && span.start <= start && end <= span.end
        })
    }

    fn mark(&mut self, path: &Path, digest: [u8; 32], start: usize, end: usize) {
        self.seen.push(CoveredSpan {
            path: path.to_owned(),
            digest,
            start,
            end,
        });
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
        let digest = content_digest(source.as_bytes());
        let locator = format!(
            "{display}:{}-{} [{}] {}",
            sym.start_line,
            sym.end_line,
            sym.kind.as_str(),
            sym.qualified_name(),
        );
        // Explicit symbol reads preserve each requested definition's exact
        // body even if it is nested in another requested definition. Only
        // discovered text/task context may reuse a containing span.
        let included = if task_limit.is_some() {
            self.covered(path, &digest, start, sym.end_byte)
        } else {
            self.seen.iter().any(|span| {
                span.path == path
                    && span.digest == digest
                    && span.start == start
                    && span.end == sym.end_byte
            })
        };
        if included {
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
                self.note(format!("… body omitted by budget: {locator}; batch this exact definition only if needed\n"));
            }
            return false;
        }
        self.text.push_str(&section);
        self.mark(path, digest, start, sym.end_byte);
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
    /// Include a bounded same-file neighbourhood of selected definitions.
    /// Defaults on for a unique exact (including case-insensitive exact)
    /// symbol match. Set false for primary matches only, or true to extend
    /// text/regex/task context too. No cross-file search or semantic resolution.
    #[serde(default)]
    pub include_related: Option<bool>,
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
    text: Option<TextEvidence>,
}

#[derive(Clone, Debug)]
struct TextEvidence {
    // None for plain text or where no suitable AST definition was found.
    symbol_span: Option<(usize, usize)>,
    first: usize,
    last: usize,
    lines: Vec<usize>,
    total_lines: usize,
    last_match_line: usize,
    is_test: bool,
}

impl TextEvidence {
    fn add_line(&mut self, line: usize) {
        if line == self.last_match_line {
            return;
        }
        self.last_match_line = line;
        self.total_lines += 1;
        if self.lines.len() < MAX_TEXT_HIT_LINES {
            self.lines.push(line);
        }
        if self.symbol_span.is_none() {
            self.last = self.last.max(line.saturating_add(3));
        }
    }

    fn locators(&self) -> String {
        let mut lines = self
            .lines
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        if self.total_lines > self.lines.len() {
            let _ = write!(lines, ", +{} more", self.total_lines - self.lines.len());
        }
        lines
    }
}

// Smallest enclosing callable or type/declaration, rather than a whole
// impl/module. Verify this span on the exact source generation before reading.
fn text_symbol(parsed: &ParsedFile, offset: usize) -> Option<&Symbol> {
    parsed
        .symbols
        .iter()
        .filter(|s| {
            (s.kind.is_callable()
                || matches!(
                    s.kind,
                    SymbolKind::Constant
                        | SymbolKind::Type
                        | SymbolKind::Struct
                        | SymbolKind::Enum
                        | SymbolKind::Variable
                ))
                && s.name
                    .len()
                    .saturating_add(s.parent.as_ref().map_or(0, String::len))
                    <= MAX_CANDIDATE_IDENTITY_BYTES
                && s.start_byte <= offset
                && offset < s.end_byte
        })
        .min_by_key(|s| (!s.kind.is_callable(), s.end_byte - s.start_byte))
}

fn group_text_hits(
    raw: &str,
    path: &Path,
    display_path: &Path,
    digest: [u8; 32],
    offsets: impl IntoIterator<Item = usize>,
    parsed: Option<&ParsedFile>,
    visits: &mut usize,
) -> (Vec<Candidate>, bool) {
    let mut groups: Vec<Candidate> = Vec::new();
    let mut partial = false;
    let (mut counted_line, mut last_offset) = (1, 0);
    let test_file = task::test_path(display_path);
    for offset in offsets {
        counted_line += memchr::memchr_iter(b'\n', &raw.as_bytes()[last_offset..offset]).count();
        last_offset = offset;
        let line = counted_line;
        let selected = parsed.and_then(|parsed| {
            let cost = parsed.symbols.len();
            if cost > MAX_TEXT_SYMBOL_VISITS.saturating_sub(*visits) {
                partial = true;
                return None;
            }
            *visits += cost;
            text_symbol(parsed, offset)
        });
        let symbol_span = selected.map(|s| (s.start_byte, s.end_byte));
        let group = groups.iter_mut().find(|c| {
            let evidence = c.text.as_ref().expect("text group");
            match symbol_span {
                Some(span) => evidence.symbol_span == Some(span),
                None => {
                    evidence.symbol_span.is_none()
                        && line.saturating_sub(3) <= evidence.last.saturating_add(1)
                        && line.saturating_add(3).saturating_sub(evidence.first)
                            < MAX_TEXT_GROUP_LINES
                }
            }
        });
        if let Some(group) = group {
            group.text.as_mut().expect("text group").add_line(line);
            continue;
        }
        let is_test = test_file || selected.is_some_and(task::test_symbol);
        let (first, last) = selected.map_or_else(
            || (line.saturating_sub(3).max(1), line.saturating_add(3)),
            |s| (s.start_line, s.end_line),
        );
        // Prefer the first distinct region in each file, then additional
        // regions. Parser-supported source wins ties, not every hit in a
        // single alphabetically early file.
        let score = (groups.len() as u32) * 4 + u32::from(selected.is_none()) * 2;
        groups.push(Candidate {
            path: path.to_owned(),
            digest,
            score,
            line,
            offset,
            identity: None,
            task: None,
            text: Some(TextEvidence {
                symbol_span,
                first,
                last,
                lines: vec![line],
                total_lines: 1,
                last_match_line: line,
                is_test,
            }),
        });
    }
    (groups, partial)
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

    fn finalize_text(&mut self, limit: usize) {
        if !matches!(self.matcher, Matcher::Text(_)) || limit < 2 {
            return;
        }
        // A literal/error often has both an implementation occurrence and
        // a regression test. Reserve a slot for a matching test-like region
        // without widening the exact match or repeating another region.
        if !self
            .best
            .iter()
            .any(|c| c.text.as_ref().is_some_and(|t| t.is_test))
            && let Some(test) = self.best_test.take()
            && !self.best.is_empty()
        {
            if self.best.len() >= limit {
                self.best.pop();
            }
            self.best.push(test);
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
        if limit >= 2
            && self.best.len() >= 2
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
        if candidate.text.as_ref().is_some_and(|t| t.is_test)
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
        query_hit: (&TaskQuery, TaskHit),
        shared_cap: usize,
    ) -> bool {
        let (query, hit) = query_hit;
        let label = format!(
            "… task candidate ({}) matched: {}\n",
            if hit.is_test { "test-like" } else { "non-test" },
            query.label(hit.mask)
        );
        // Leave a compact header and body budget for other candidates. Never
        // silently print a partial definition as a full one.
        let cap = self.remaining().min(TASK_ITEM_BYTES).min(shared_cap);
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
        self.symbol_excerpt(path, display, file, sym, hit.line, cap)
    }

    fn text_evidence(&mut self, display: &str, evidence: &TextEvidence) {
        self.note(format!(
            "… {}{display}: matched line(s) {}\n",
            if evidence.is_test { "test-like " } else { "" },
            evidence.locators()
        ));
    }

    fn text_body(
        &mut self,
        path: &Path,
        display: &str,
        file: &CachedFile,
        sym: &Symbol,
        line: usize,
        cap: usize,
    ) -> bool {
        if self.body_with_limit(path, display, file, sym, Some(cap)) {
            return true;
        }
        // Keep the actual matched source under a shared context budget even
        // when the full definition is too large. Never label this as a body.
        self.symbol_excerpt(path, display, file, sym, line, cap)
    }

    fn symbol_excerpt(
        &mut self,
        path: &Path,
        display: &str,
        file: &CachedFile,
        sym: &Symbol,
        focus: usize,
        cap: usize,
    ) -> bool {
        let cap = cap.min(self.remaining());
        let Some(body) = file.source.get(sym.start_byte..sym.end_byte) else {
            return false;
        };
        // Only inspect the exact definition span. In particular, do not
        // include unrelated code on the same physical line.
        let focus = focus.clamp(sym.start_line, sym.end_line);
        let signature = if sym.signature.len() <= 240 {
            sym.signature.as_str()
        } else {
            "[signature omitted: oversized]"
        };
        let digest = content_digest(file.source.as_bytes());
        // Compute line offsets once; subsequent radius attempts inspect at
        // most 29 lines rather than traversing the definition repeatedly.
        let (min_line, max_line) = (
            focus.saturating_sub(14).max(sym.start_line),
            focus.saturating_add(14).min(sym.end_line),
        );
        let mut cursor = sym.start_byte;
        let mut selected = Vec::new();
        for (i, raw_line) in body.split_inclusive('\n').enumerate() {
            let line_num = sym.start_line + i;
            let start = cursor;
            cursor += raw_line.len();
            if line_num < min_line {
                continue;
            }
            if line_num > max_line {
                break;
            }
            let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            selected.push((line_num, start, cursor, line));
        }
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
            let mut fits = section.len() <= cap;
            for &(line_num, start, end, line) in &selected {
                if line_num < first || line_num > last {
                    continue;
                }
                if section.len().saturating_add(line.len()).saturating_add(24) > cap {
                    fits = false;
                    break;
                }
                let _ = writeln!(section, "{line_num}\t{line}");
                let (initial, _) = span.unwrap_or((start, end));
                span = Some((initial, end));
            }
            if fits && let Some((start, end)) = span {
                if self.covered(path, &digest, start, end) {
                    self.note(format!(
                        "… excerpt already included: {display}:{first}-{last}\n"
                    ));
                    return true;
                }
                if self.note(section) {
                    self.mark(path, digest, start, end);
                    return true;
                }
                return false;
            }
        }
        self.note(format!(
            "… exact context excerpt omitted by budget: {display}:{}-{} [{}] {}; read_symbol or read_lines only if needed\n",
            sym.start_line,
            sym.end_line,
            sym.kind.as_str(),
            sym.qualified_name()
        ));
        false
    }

    fn nearby_range(
        &mut self,
        path: &Path,
        display: &str,
        source: &str,
        line: usize,
        first: usize,
        last: usize,
    ) {
        let mut section = format!("// {display}:{line} [text hit; nearby lines {first}-{last}]\n");
        let digest = content_digest(source.as_bytes());
        let mut cursor = 0;
        let mut spans = Vec::new();
        let mut found_lines = false;
        for (i, raw_line) in source.split_inclusive('\n').enumerate() {
            let start = cursor;
            cursor += raw_line.len();
            let number = i + 1;
            if number < first {
                continue;
            }
            if number > last {
                break;
            }
            found_lines = true;
            // Nearby windows can partially overlap across sibling queries.
            // Print only previously unseen exact lines, with line numbers.
            if self.covered(path, &digest, start, cursor) {
                continue;
            }
            let text = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            let text = text.strip_suffix('\r').unwrap_or(text);
            if text.len().saturating_add(section.len()).saturating_add(24) > self.remaining() {
                self.note(format!(
                    "… nearby lines omitted by budget: {display}:{line}\n"
                ));
                return;
            }
            let _ = writeln!(section, "{number}\t{text}");
            spans.push((start, cursor));
        }
        if !found_lines {
            self.note(format!("… text hit at EOF/empty file: {display}:{line}\n"));
        } else if spans.is_empty() {
            self.note(format!(
                "… nearby lines already included: {display}:{line}\n"
            ));
        } else if self.note(section) {
            for (start, end) in spans {
                self.mark(path, digest, start, end);
            }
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
        let mut text_group_bytes = MAX_TEXT_GROUP_BYTES;
        let mut text_group_files = MAX_TEXT_GROUP_FILES;
        let mut text_symbol_visits = 0;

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
                                    text: None,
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
                                                        text: None,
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
                    let mut snapshot: Option<Arc<CachedFile>> = None;
                    let mut tried_snapshot = false;
                    let digest = raw.as_ref().ok().map(|s| content_digest(s.as_bytes()));
                    for &i in &indexes {
                        let search = &mut searches[i];
                        let Matcher::Text(pattern) = &search.matcher else {
                            continue;
                        };
                        let (Ok(raw), Some(digest)) = (&raw, digest) else {
                            search.skipped += 1;
                            continue;
                        };
                        // Group exact hit locations by verified definition or
                        // nearby line range before filling the top-k pool.
                        let hits: Vec<_> =
                            pattern.find_iter(raw).take(65).map(|m| m.start()).collect();
                        search.partial |= hits.len() > 64;
                        if hits.is_empty() {
                            continue;
                        }
                        let deadline_ok = Instant::now() < deadline - Duration::from_secs(1);
                        if supported && !tried_snapshot {
                            tried_snapshot = true;
                            if deadline_ok && text_group_files > 0 && raw.len() <= text_group_bytes
                            {
                                text_group_files -= 1;
                                text_group_bytes -= raw.len();
                                snapshot = open(&path)
                                    .and_then(|h| Ok(self.cache.get_verified(&path, h)?))
                                    .ok()
                                    .filter(|f| content_digest(f.source.as_bytes()) == digest);
                            }
                        }
                        if supported {
                            search.partial |= snapshot
                                .as_ref()
                                .is_none_or(|f| f.parsed.incomplete || f.parsed.has_errors);
                        }
                        let (candidates, partial) = group_text_hits(
                            raw,
                            &path,
                            path.strip_prefix(&state.path).unwrap_or(&path),
                            digest,
                            hits.into_iter().take(64),
                            snapshot.as_ref().map(|f| &f.parsed),
                            &mut text_symbol_visits,
                        );
                        search.partial |= partial;
                        for candidate in candidates {
                            search.record(candidate, limit);
                        }
                    }
                }
            }
            for i in indexes {
                searches[i].partial |= partial;
            }
        }

        let mut out = ContextOutput::new(params.max_tokens);
        let mut related_groups = Vec::new();
        let mut related_limited = false;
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
            search.finalize_text(limit);
            let include_related = params.include_related.unwrap_or_else(|| {
                matches!(search.matcher, Matcher::Symbol(_))
                    && search.matches == 1
                    && search.best.first().is_some_and(|c| c.score <= 1)
            });
            self.ensure_context_root(&state)?;
            if !out.note(format!(
                "// query {:?}: {}{} candidate(s){}\n",
                query.query,
                if search.partial { "at least " } else { "" },
                search.matches,
                if matches!(search.matcher, Matcher::Task(_)) {
                    " (lexically ranked; not semantic or root-cause resolution)"
                } else if matches!(search.matcher, Matcher::Text(_)) {
                    " (grouped exact text hits; not semantic resolution)"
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
            if search.matches == 0 && !search.partial && search.skipped == 0 {
                out.note(
                    "… no candidates; only refine scope or clue if required for the task\n"
                        .to_owned(),
                );
            }
            if search.matches > search.best.len() {
                out.note(format!(
                    "… {} additional candidates omitted by limit\n",
                    search.matches - search.best.len()
                ));
            }
            let count = search.best.len();
            for (ordinal, candidate) in search.best.into_iter().enumerate() {
                if Instant::now() >= deadline {
                    out.note("… candidate body omitted by time limit; narrow scope\n".to_owned());
                    continue;
                }
                if out.remaining() == 0 {
                    out.omitted += 1;
                    continue;
                }
                let display = self.display_in(&state.path, &candidate.path);
                // Nearby text candidates already have a bounded exact
                // window. Don't parse unsupported/budget-limited files just
                // to reread that window.
                let symbol_read = candidate
                    .text
                    .as_ref()
                    .is_none_or(|t| t.symbol_span.is_some());
                let snapshot = symbol_read
                    .then(|| Lang::from_path(&candidate.path))
                    .flatten()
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
                        Matcher::Text(_) => {
                            let span = candidate.text.as_ref().and_then(|t| t.symbol_span);
                            text_symbol(&file.parsed, candidate.offset)
                                .filter(|s| span == Some((s.start_byte, s.end_byte)))
                        }
                    };
                    if let Some(sym) = selected {
                        if let Some(evidence) = &candidate.text {
                            out.text_evidence(&display, evidence);
                        }
                        if (file.parsed.incomplete || file.parsed.has_errors)
                            && !out.note(format!("… {display}: partial/error-recovered AST\n"))
                        {
                            continue;
                        }
                        let slots = count - ordinal + params.queries.len() - i - 1;
                        let cap = out.remaining() / slots.max(1);
                        let included = if let Matcher::Task(ref query) = search.matcher {
                            let Some((hit, _)) = candidate.task else {
                                continue;
                            };
                            out.task_body(&candidate.path, &display, file, sym, (query, hit), cap)
                        } else if matches!(search.matcher, Matcher::Text(_)) {
                            // Give other exact matching regions (and later
                            // queries) a chance to return source too.
                            out.text_body(&candidate.path, &display, file, sym, candidate.line, cap)
                        } else {
                            out.body(&candidate.path, &display, file, sym)
                        };
                        if params.include_references && included {
                            out.references(file, sym, &display);
                        }
                        // Collect only the top selected seed in each query,
                        // while its exact snapshot is available. Render
                        // related bodies after all primary evidence so that
                        // optional context cannot displace requested matches.
                        if included && include_related && ordinal == 0 {
                            if related_groups.len() < related::MAX_RELATED_SEEDS
                                && Instant::now() < deadline
                            {
                                related_groups.push(related::RelatedGroup::collect(
                                    &candidate.path,
                                    candidate.digest,
                                    file,
                                    sym,
                                    deadline,
                                ));
                            } else {
                                related_limited = true;
                            }
                        }
                        // A resolved exact symbol already had an explicit
                        // full-body/partial/omitted status; don't repeat it
                        // as a nearby line window when it exceeded budget.
                        continue;
                    }
                }
                if matches!(search.matcher, Matcher::Text(_)) {
                    let raw = self
                        .context_open(&state, &candidate.path)
                        .and_then(context_text);
                    if let Ok(raw) = raw
                        && content_digest(raw.as_bytes()) == candidate.digest
                    {
                        let evidence = candidate.text.as_ref().expect("text candidate");
                        out.text_evidence(&display, evidence);
                        let (first, last) = if evidence.symbol_span.is_some() {
                            // Same text digest but missing AST context: return
                            // only a short verified window, not a whole symbol.
                            (
                                candidate.line.saturating_sub(3).max(1),
                                candidate.line.saturating_add(3),
                            )
                        } else {
                            (evidence.first, evidence.last)
                        };
                        out.nearby_range(
                            &candidate.path,
                            &display,
                            &raw,
                            candidate.line,
                            first,
                            last,
                        );
                        continue;
                    }
                }
                out.note(format!(
                    "… candidate changed or unreadable: {display}:{}; retry\n",
                    candidate.line
                ));
            }
        }
        self.append_related(&mut out, &state, related_groups, deadline)?;
        if related_limited {
            out.note("… related seed/time limit reached; primary search is separate\n".to_owned());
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
    fn context_related_retry_and_summary_deliver_local_declarations_and_consumers() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("queue.rs"),
            r#"
enum State { Failed, Queued }
struct Job { state: State, attempt: usize }
struct Queue { jobs: Vec<Job> }
struct Other;
impl Other { fn transition(&self) { } }
fn transition() {}
impl Queue {
    fn retry(&mut self) { self.transition(State::Queued); }
    fn transition(&mut self, state: State) { self.jobs[0].state = state; }
    fn get(&self) -> Option<&Job> { self.jobs.first() }
}
fn decoy() { let _ = "retry State summary"; }
"#,
        )
        .unwrap();
        fs::write(
            root.path().join("report.rs"),
            r#"
struct Summary { failed: usize }
fn summarize(queue: &Queue) -> Summary { Summary { failed: queue.jobs.len() } }
fn decoy() { let _ = "Summary"; }
"#,
        )
        .unwrap();
        fs::write(root.path().join("external.rs"), "fn unrelated() { }").unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let args = serde_json::json!({"queries":[
            {"query":"retry"},
            {"query":"summary"},
            {"query":"JobStatus"}
        ],"limit":3,"max_tokens":1600});
        let out = search(&ws, args.clone());
        for needle in [
            "fn retry(&mut self)",
            "struct Queue",
            "struct Job",
            "enum State",
            "fn transition(&mut self",
            "struct Summary",
            "fn summarize(queue:",
            "get:",
            "syntax only, not resolved",
        ] {
            assert!(out.contains(needle), "missing {needle}: {out}");
        }
        for decoy in [
            "fn decoy()",
            "fn unrelated()",
            "fn transition() {}",
            "Other::transition",
        ] {
            assert!(!out.contains(decoy), "unrelated {decoy}: {out}");
        }
        assert_eq!(out.matches("struct Summary").count(), 1, "{out}");
        assert!(out.len() <= 6400, "{out}");
        let mut exact_only = args;
        exact_only["include_related"] = serde_json::json!(false);
        let lean = search(&ws, exact_only);
        assert!(
            lean.contains("fn retry(") && lean.contains("struct Summary"),
            "{lean}"
        );
        assert!(
            !lean.contains("struct Job") && !lean.contains("fn summarize("),
            "{lean}"
        );
    }

    #[test]
    fn context_related_scope_and_tight_budget_keep_primary_and_no_duplicate() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("a.rs"),
            "fn target() { helper(); }\nfn helper() { }",
        )
        .unwrap();
        fs::write(root.path().join("b.rs"), "fn helper() { secret(); }").unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let out = search(
            &ws,
            serde_json::json!({"queries":[
            {"query":"target","dir":"a.rs"},
            {"query":"helper","dir":"a.rs"}
        ],"max_tokens":256}),
        );
        assert!(out.contains("fn target()"), "{out}");
        assert_eq!(out.matches("fn helper()").count(), 1, "{out}");
        assert!(!out.contains("secret()"), "{out}");
        assert!(out.len() <= 1024, "{out}");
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
    fn context_literal_groups_repeated_hits_and_keeps_implementation_and_test() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::write(
            dir.join("a.rs"),
            "fn reject_request() {\n    let _ = \"request timed out\";\n    let _ = \"request timed out\";\n    let _ = \"request timed out\";\n}\nfn report_error() { let _ = \"request timed out\"; }",
        ).unwrap();
        fs::write(
            dir.join("b.rs"),
            "fn send_status() { let _ = \"request timed out\"; }",
        )
        .unwrap();
        fs::create_dir(dir.join("tests")).unwrap();
        fs::write(
            dir.join("tests/request.rs"),
            "fn test_timeout() { assert_eq!(message(), \"request timed out\"); }",
        )
        .unwrap();
        let ws = Workspace::new(dir).unwrap();
        let args = serde_json::json!({"queries":[{"mode":"text","query":"request timed out"}],"limit":3,"max_tokens":1200});
        let out = search(&ws, args.clone());
        assert_eq!(out.matches("fn reject_request()").count(), 1, "{out}");
        assert!(out.contains("matched line(s) 2, 3, 4"), "{out}");
        assert!(
            out.contains("fn send_status()") && out.contains("fn test_timeout()"),
            "{out}"
        );
        assert!(out.contains("test-like tests/request.rs"), "{out}");
        assert!(
            out.contains("4 candidate(s)") && out.contains("1 additional candidates omitted"),
            "{out}"
        );
        assert_eq!(out, search(&ws, args));
        let short = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"regex","query":"request timed o.t"}],"limit":2}),
        );
        assert!(
            short.contains("fn reject_request()") && short.contains("fn test_timeout()"),
            "{short}"
        );
    }

    #[test]
    fn context_text_candidates_on_same_physical_line_remain_distinct() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("same.rs"),
            "fn alpha() { marker(); } fn beta() { marker(); }",
        )
        .unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"text","query":"marker","dir":"same.rs"}],"limit":2}),
        );
        assert!(out.contains("2 candidate(s)"), "{out}");
        assert_eq!(out.matches("fn alpha()").count(), 1, "{out}");
        assert_eq!(out.matches("fn beta()").count(), 1, "{out}");
    }

    #[test]
    fn context_overlapping_plain_windows_do_not_repeat_numbered_lines() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("config.txt"),
            "one\ntwo\nthree\nfirst-marker\nfive\nsix\nsecond-marker\neight\nnine\nten\neleven\n",
        )
        .unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let out = search(
            &ws,
            serde_json::json!({"queries":[
                {"mode":"text","query":"first-marker"},
                {"mode":"text","query":"second-marker"}
            ]}),
        );
        assert_eq!(out.matches("4\tfirst-marker").count(), 1, "{out}");
        assert_eq!(out.matches("7\tsecond-marker").count(), 1, "{out}");
        assert!(out.contains("8\teight") && out.contains("10\tten"), "{out}");
        assert!(
            out.contains("matched line(s) 4") && out.contains("matched line(s) 7"),
            "{out}"
        );
    }

    #[test]
    fn context_text_large_definition_keeps_exact_match_excerpt_and_other_file() {
        let root = tempfile::tempdir().unwrap();
        let before = "    let filler = 1234567890;\n".repeat(100);
        fs::write(
            root.path().join("a.rs"),
            format!("fn massive() {{\n{before}    let _ = \"needle café\";\n{before}}}"),
        )
        .unwrap();
        fs::write(
            root.path().join("b.rs"),
            "fn helper() { let _ = \"needle café\"; }",
        )
        .unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let out = search(
            &ws,
            serde_json::json!({"queries":[{"mode":"text","query":"needle café"}],"limit":2,"max_tokens":500}),
        );
        assert!(
            out.contains("PARTIAL EXCERPT ONLY")
                && out.contains("102\t    let _ = \"needle café\";"),
            "{out}"
        );
        assert!(out.contains("fn helper()"), "{out}");
        assert!(out.len() <= 2000, "{out}");
    }

    #[test]
    fn context_coverage_is_containment_and_digest_aware() {
        let mut out = ContextOutput::new(Some(1000));
        let path = Path::new("context.rs");
        let first = content_digest(b"old generation");
        let second = content_digest(b"new generation");
        out.mark(path, first, 10, 80);
        assert!(out.covered(path, &first, 12, 60));
        assert!(!out.covered(path, &first, 9, 80));
        assert!(!out.covered(path, &first, 10, 81));
        assert!(!out.covered(path, &second, 10, 80));
        assert!(!out.covered(Path::new("different.rs"), &first, 12, 60));
    }

    #[test]
    fn context_text_symbol_grouping_work_cap_falls_back_to_lines() {
        let (root, ws) = fixture();
        let path = root.path().join("a.rs").canonicalize().unwrap();
        let file = ws.context_snapshot(&ws.root_state(), &path).unwrap();
        let mut visits = MAX_TEXT_SYMBOL_VISITS;
        let (groups, partial) = group_text_hits(
            &file.source,
            &path,
            Path::new("a.rs"),
            content_digest(file.source.as_bytes()),
            [file.source.find("café").unwrap()],
            Some(&file.parsed),
            &mut visits,
        );
        assert!(partial);
        assert_eq!(groups.len(), 1);
        assert_eq!(visits, MAX_TEXT_SYMBOL_VISITS);
        assert!(groups[0].text.as_ref().unwrap().symbol_span.is_none());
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
            text: None,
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
        out.nearby_range(path, "test.rs", &raw, 1, 1, 4);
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
            text: None,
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
        assert!(!out.task_body(&path, "a.rs", &file, sym, (&query, hit), 1024));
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
