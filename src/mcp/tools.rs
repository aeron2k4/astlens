//! MCP tool definitions.
//!
//! [`Workspace`] holds the synchronous, directly testable logic; [`AstLens`]
//! exposes it as `#[tool]` functions and runs each call on a blocking thread
//! so file I/O and parsing never stall the async runtime.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, Result, anyhow, bail};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;

use crate::ast::parser::{
    self, ParseError, ParsedFile, Symbol, SymbolKind, line_number, symbol_start,
};
use crate::ast::pruner::{self, PruneOptions};
use crate::atomic::write_atomic;
use crate::git;
use crate::index::cache::{ParseCache, PersistentStore};
use crate::index::changes::{self, Change, DiffSpec};
use crate::index::map::{self, MapOptions};
use crate::index::navigation::{self, GraphOptions};
use crate::index::refs::{self, RefOptions};
use crate::index::text::{self, TextHit, TextOptions};
use crate::index::{self, SearchOptions};
use crate::libraries;

#[path = "context_tools.rs"]
mod context_tools;
pub use context_tools::{GetContextParams, ReadSymbolsParams};

const DEFAULT_MAX_TOKENS: usize = 4000;
const DEFAULT_MAP_TOKENS: usize = 2000;
const DEFAULT_SEARCH_LIMIT: usize = 50;
const DEFAULT_LIST_LIMIT: usize = 500;
const DEFAULT_HIT_LIMIT: usize = 100;
/// Compiled-regex size cap, so a pathological pattern fails fast.
const MAX_REGEX_BYTES: usize = 1 << 20;
const MAX_SYMBOL_MATCHES: usize = 5;
/// Most distinct symbols one batch `read_symbol` call returns.
const MAX_READ_SYMBOLS: usize = 20;
/// Hard ceiling for exact source output, excluding small response headers.
const MAX_EXACT_READ_BYTES: usize = 1024 * 1024;
/// Most lines one `read_lines` call returns.
const MAX_READ_LINES: usize = 400;
/// Most context lines `search_text` shows on each side of a match.
const MAX_CONTEXT_LINES: usize = 20;
/// Most hits any one call returns, whatever limit the client asks for.
const MAX_HIT_LIMIT: usize = 5000;
/// Most files one `list_files` call returns.
const MAX_LIST_LIMIT: usize = 20000;
/// Most tokens a budget-based call (`read_file_pruned`, `codebase_map`) accepts.
const MAX_BUDGET_TOKENS: usize = 100_000;
/// Largest plain-text (non-AST) file an edit tool reads into memory.
const MAX_PLAIN_EDIT_BYTES: u64 = 16 * 1024 * 1024;
/// Says what an empty result of a symbol search did not cover.
const UNSEARCHED_NOTE: &str = "… not searched: hidden files, non-UTF-8 files, files over 2 MB\n";

#[derive(Clone)]
struct RootState {
    path: PathBuf,
    revision: u64,
    /// False only when defaulted to `current_dir()` without CLI arg,
    /// `ASTLENS_ROOT`, or MCP `roots/list`.
    explicit: bool,
}

impl RootState {
    fn update(&mut self, path: PathBuf, explicit: bool) -> bool {
        let changed = self.path != path || self.explicit != explicit;
        if changed {
            // Publish revocation before exposing the new root under its
            // write lock. Lazy service creation must not miss this change.
            crate::lsp::rust::invalidate_workspace_epoch();
            self.revision = self
                .revision
                .checked_add(1)
                .expect("workspace root revision exhausted");
            self.path = path;
            self.explicit = explicit;
        }
        changed
    }
}

struct WatchedRootFile {
    path: PathBuf,
    initial_root: PathBuf,
    last_raw: std::sync::Mutex<String>,
}

pub struct Workspace {
    root: std::sync::RwLock<RootState>,
    allows_client_roots: bool,
    root_file: Option<WatchedRootFile>,
    client_roots_applied: std::sync::atomic::AtomicBool,
    cache: ParseCache,
    max_files: usize,
    /// Canonical directories of dependency sources outside the current root,
    /// which the read-only tools may open too.
    libraries: Vec<PathBuf>,
    /// All valid canonical dependency directories, recomputed against `root`
    /// when MCP `roots/list` narrows an implicit root.
    all_libraries: Vec<PathBuf>,
}

impl Workspace {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let root = root
            .canonicalize()
            .with_context(|| format!("invalid workspace root {}", root.display()))?;
        Ok(Workspace {
            root: std::sync::RwLock::new(RootState {
                path: root,
                revision: 0,
                explicit: true,
            }),
            allows_client_roots: false,
            root_file: None,
            client_roots_applied: std::sync::atomic::AtomicBool::new(false),
            cache: ParseCache::default(),
            max_files: index::DEFAULT_MAX_FILES,
            libraries: Vec::new(),
            all_libraries: Vec::new(),
        })
    }

    /// Mark the initial root as an implicit default (`current_dir()`), so
    /// MCP client `roots/list` may replace it and overly broad directories such
    /// as `$HOME` or `/` require explicit scoping.
    pub fn with_implicit_root(mut self) -> Self {
        self.root
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .explicit = false;
        self.allows_client_roots = true;
        self
    }

    /// Follow a dynamic root file (such as Antigravity's `antigravity_root`)
    /// when the MCP client does not supply workspace roots via `roots/list`.
    pub fn with_root_file(mut self, path: impl Into<PathBuf>) -> Self {
        let initial_root = self.root();
        self.root_file = Some(WatchedRootFile {
            path: path.into(),
            initial_root,
            last_raw: std::sync::Mutex::new(String::new()),
        });
        self.sync_root_file();
        self
    }

    /// Let the read-only tools open files under `dirs` as well, by absolute
    /// or `~/` path. Missing directories and those inside the root are left
    /// out.
    pub fn with_libraries(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        let root = self.root();
        let all = libraries::existing(dirs);
        self.libraries = all
            .iter()
            .filter(|dir| !dir.starts_with(&root))
            .cloned()
            .collect();
        self.all_libraries = all;
        self
    }

    /// Walk at most `max_files` files per workspace-wide search.
    pub fn with_max_files(mut self, max_files: usize) -> Self {
        self.max_files = max_files.max(1);
        self
    }

    /// Note for output when a search stopped at the file limit.
    fn truncation_note(&self, truncated: bool) -> String {
        if truncated {
            format!(
                "… searched only the first {} files; narrow with `dir` or raise \
                 ASTLENS_MAX_FILES\n",
                self.max_files
            )
        } else {
            String::new()
        }
    }

    /// Persist parse results across restarts in `store`.
    pub fn with_store(mut self, store: PersistentStore) -> Self {
        self.cache = std::mem::take(&mut self.cache).with_store(store);
        self
    }

    /// Keep parsed files and their symbol names within about `max_bytes` of
    /// memory.
    pub fn with_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.cache = std::mem::take(&mut self.cache).with_max_bytes(max_bytes);
        self
    }

    fn sync_root_file(&self) {
        if self
            .client_roots_applied
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let Some(wf) = &self.root_file else {
            return;
        };
        let raw = match std::fs::read_to_string(&wf.path) {
            Ok(text) => text.trim().to_string(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => return,
        };
        let mut last = wf
            .last_raw
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if raw == *last {
            return;
        }
        if raw.is_empty() {
            *last = raw;
            let mut state = self
                .root
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = state.update(wf.initial_root.clone(), false);
            drop(state);
            if changed {
                crate::lsp::rust::clear_idle_session();
            }
            return;
        }
        let Ok(canonical) = PathBuf::from(&raw).canonicalize() else {
            return;
        };
        if !canonical.is_dir() || is_broad_root(&canonical) {
            return;
        }
        *last = raw;
        let mut state = self
            .root
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = state.update(canonical.clone(), true);
        drop(state);
        if changed {
            crate::lsp::rust::clear_idle_session();
        }
        tracing::debug!(root = %canonical.display(), "workspace root synced from root file");
    }

    fn root_state(&self) -> RootState {
        self.sync_root_file();
        self.root
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn root(&self) -> PathBuf {
        self.root_state().path
    }

    pub fn allows_client_roots(&self) -> bool {
        self.allows_client_roots
    }

    pub fn has_broad_implicit_root(&self) -> bool {
        let state = self.root_state();
        !state.explicit && is_broad_root(&state.path)
    }

    /// Update the workspace root from MCP client `roots/list` or
    /// `notifications/roots/list_changed`, marking it explicit.
    pub fn set_client_root(&self, root: impl Into<PathBuf>) -> Result<PathBuf> {
        let raw = root.into();
        let canonical = raw
            .canonicalize()
            .with_context(|| format!("invalid workspace root {}", raw.display()))?;
        if !canonical.is_dir() {
            bail!("workspace root is not a directory: {}", canonical.display());
        }
        self.client_roots_applied
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let mut state = self
            .root
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = state.update(canonical.clone(), true);
        drop(state);
        if changed {
            crate::lsp::rust::clear_idle_session();
        }
        tracing::info!(root = %canonical.display(), "workspace root updated from MCP client");
        Ok(canonical)
    }

    fn require_scoped_root(&self, state: &RootState) -> Result<()> {
        if !state.explicit && is_broad_root(&state.path) {
            bail!(
                "workspace root defaulted to {}; pass `dir` to narrow the scope, or start \
                 astlens with --serve <ROOT> / ASTLENS_ROOT",
                index::slash_path(&state.path)
            );
        }
        Ok(())
    }

    /// Resolve a user-supplied path for a write, refusing anything outside
    /// the root or inside an implicit broad root (`$HOME` / `/`).
    fn resolve_write(&self, rel: &str) -> Result<(PathBuf, PathBuf)> {
        let state = self.root_state();
        if !state.explicit && is_broad_root(&state.path) {
            bail!(
                "refusing to edit files because workspace root defaulted to {}; pass --serve \
                 <ROOT> or set ASTLENS_ROOT",
                index::slash_path(&state.path)
            );
        }
        let path = canonical_in(&state.path, rel)?;
        if !path.starts_with(&state.path) {
            if self.in_library(&state.path, &path) {
                bail!("{rel} is a library source: it can be read, not edited");
            }
            bail!("path escapes the workspace root: {rel}");
        }
        Ok((state.path, path))
    }

    fn resolve_read_in(&self, root: &Path, rel: &str) -> Result<PathBuf> {
        let path = canonical_in(root, rel)?;
        if path.starts_with(root) || self.in_library(root, &path) {
            return Ok(path);
        }
        let libs = self.external_libraries(root);
        if libs.is_empty() {
            bail!("path escapes the workspace root: {rel}");
        }
        let dirs: Vec<String> = libs.iter().map(|d| index::slash_path(d)).collect();
        bail!(
            "path escapes the workspace root: {rel}; outside it only library sources can be \
             read, under {}",
            dirs.join(", ")
        )
    }

    /// Resolve a user-supplied path for a read: inside the root, or inside
    /// one of the library directories.
    fn resolve_read(&self, rel: &str) -> Result<(PathBuf, PathBuf)> {
        let root = self.root();
        let path = self.resolve_read_in(&root, rel)?;
        Ok((root, path))
    }

    fn external_libraries(&self, root: &Path) -> Vec<PathBuf> {
        let source = if self.all_libraries.is_empty() {
            &self.libraries
        } else {
            &self.all_libraries
        };
        source
            .iter()
            .filter(|dir| !dir.starts_with(root))
            .cloned()
            .collect()
    }

    fn in_library(&self, root: &Path, path: &Path) -> bool {
        let source = if self.all_libraries.is_empty() {
            &self.libraries
        } else {
            &self.all_libraries
        };
        source
            .iter()
            .any(|dir| !dir.starts_with(root) && path.starts_with(dir))
    }

    fn display_in(&self, root: &Path, path: &Path) -> String {
        index::slash_path(path.strip_prefix(root).unwrap_or(path))
    }

    fn display(&self, path: &Path) -> String {
        self.display_in(&self.root(), path)
    }

    pub fn outline(&self, rel: &str, max_depth: Option<usize>) -> Result<String> {
        let (root, path) = self.resolve_read(rel)?;
        let file = self.cache.get(&path)?;
        let parsed = &file.parsed;
        let mut out = format!(
            "{} ({}, {} lines, {} symbols{}{})\n",
            self.display_in(&root, &path),
            parsed.lang.name(),
            file.source.lines().count(),
            parsed.symbols.len(),
            if parsed.has_errors {
                ", has syntax errors"
            } else {
                ""
            },
            if parsed.incomplete {
                ", symbol search timed out, list incomplete"
            } else {
                ""
            }
        );
        out.push_str(&pruner::render_outline(
            &parsed.symbols,
            max_depth.unwrap_or(usize::MAX),
        ));
        Ok(out)
    }

    pub fn search(&self, query: &str, kind: Option<SymbolKind>, limit: usize) -> String {
        self.search_checked(query, None, kind, limit)
            .unwrap_or_else(|err| format!("{err}\n"))
    }

    fn search_checked(
        &self,
        query: &str,
        dir: Option<&str>,
        kind: Option<SymbolKind>,
        limit: usize,
    ) -> Result<String> {
        let (root, base) = self.resolve_dir(dir)?;
        Ok(self.search_in(&root, &base, query, kind, limit))
    }

    fn search_in(
        &self,
        root: &Path,
        base: &Path,
        query: &str,
        kind: Option<SymbolKind>,
        limit: usize,
    ) -> String {
        let opts = SearchOptions {
            kind,
            limit: limit.min(MAX_HIT_LIMIT),
            max_files: self.max_files,
        };
        let hits = index::search_symbols(root, base, &self.cache, query, &opts);
        let mut note = self.truncation_note(hits.truncated);
        if hits.incomplete > 0 {
            let _ = writeln!(
                note,
                "… symbol search timed out, some symbols are missing (files: {})",
                hits.incomplete
            );
        }
        if hits.is_empty() {
            return format!("no symbols matching {query:?}\n{note}{UNSEARCHED_NOTE}");
        }
        let mut out = String::new();
        for h in hits.iter() {
            let _ = writeln!(
                out,
                "{}:{}-{} [{}] {} — {}",
                h.path,
                h.start_line,
                h.end_line,
                h.kind.as_str(),
                h.qualified_name,
                h.signature
            );
        }
        out.push_str(&note);
        out
    }

    fn matching_symbols<'a>(parsed: &'a ParsedFile, name: &str) -> Vec<&'a Symbol> {
        parsed
            .symbols
            .iter()
            .filter(|s| s.name == name || s.qualified_name() == name)
            .collect()
    }

    fn known_symbols(parsed: &ParsedFile) -> String {
        let mut known: Vec<_> = parsed.symbols.iter().map(|s| s.qualified_name()).collect();
        known.truncate(30);
        known.join(", ")
    }

    fn append_symbol_source(
        out: &mut String,
        display_path: &str,
        source: &str,
        sym: &Symbol,
        start: usize,
    ) {
        let first_line = line_number(source, start);
        let _ = writeln!(
            out,
            "// {display_path}:{first_line}-{} [{}] {}",
            sym.end_line,
            sym.kind.as_str(),
            sym.qualified_name()
        );
        for (i, line) in source[start..sym.end_byte].lines().enumerate() {
            let _ = writeln!(out, "{}\t{line}", first_line + i);
        }
    }

    pub fn read_symbol(&self, rel: &str, name: &str) -> Result<String> {
        let (root, path) = self.resolve_read(rel)?;
        let file = self.cache.get(&path)?;
        let name = name.trim();
        let matches = Self::matching_symbols(&file.parsed, name);
        if matches.is_empty() {
            return Err(anyhow!(
                "symbol {name:?} not found in {rel}; available: {}",
                Self::known_symbols(&file.parsed)
            ));
        }
        let display_path = self.display_in(&root, &path);
        let mut out = String::new();
        let bytes: usize = matches
            .iter()
            .take(MAX_SYMBOL_MATCHES)
            .map(|sym| sym.end_byte - symbol_start(&file.parsed, &file.source, sym))
            .sum();
        if bytes > MAX_EXACT_READ_BYTES {
            bail!(
                "symbol source exceeds the 1 MiB output limit; use read_lines or read_file_pruned"
            );
        }
        for sym in matches.iter().take(MAX_SYMBOL_MATCHES) {
            let start = symbol_start(&file.parsed, &file.source, sym);
            Self::append_symbol_source(&mut out, &display_path, &file.source, sym, start);
        }
        if matches.len() > MAX_SYMBOL_MATCHES {
            let _ = writeln!(
                out,
                "… {} more matches; use a qualified name to narrow down",
                matches.len() - MAX_SYMBOL_MATCHES
            );
        }
        Ok(out)
    }

    /// Return the exact source of several symbols from `rel` in one lookup.
    pub fn read_symbols<S: AsRef<str>>(&self, rel: &str, names: &[S]) -> Result<String> {
        let mut wanted: Vec<&str> = Vec::new();
        for item in names {
            let name = item.as_ref().trim();
            if !name.is_empty() && !wanted.contains(&name) {
                wanted.push(name);
            }
        }
        if wanted.is_empty() {
            bail!("pass `name` or `names`");
        }
        if wanted.len() > MAX_READ_SYMBOLS {
            bail!(
                "too many symbols requested ({}); pass at most {MAX_READ_SYMBOLS}",
                wanted.len()
            );
        }
        if wanted.len() == 1 {
            return self.read_symbol(rel, wanted[0]);
        }

        let (root, path) = self.resolve_read(rel)?;
        let file = self.cache.get(&path)?;
        let display_path = self.display_in(&root, &path);
        let mut out = String::new();
        let mut seen_spans: Vec<(usize, usize)> = Vec::new();
        let mut missing: Vec<&str> = Vec::new();
        let mut any_found = false;

        for q in wanted {
            let matches = Self::matching_symbols(&file.parsed, q);
            if matches.is_empty() {
                missing.push(q);
                continue;
            }
            any_found = true;
            for sym in matches.iter().take(MAX_SYMBOL_MATCHES) {
                let start = symbol_start(&file.parsed, &file.source, sym);
                let span = (start, sym.end_byte);
                if !seen_spans.contains(&span) {
                    let bytes: usize = seen_spans.iter().map(|(start, end)| end - start).sum();
                    if bytes + span.1 - span.0 > MAX_EXACT_READ_BYTES {
                        bail!(
                            "symbol source exceeds the 1 MiB output limit; request fewer symbols or use read_lines"
                        );
                    }
                    seen_spans.push(span);
                    Self::append_symbol_source(&mut out, &display_path, &file.source, sym, start);
                }
            }
            if matches.len() > MAX_SYMBOL_MATCHES {
                let _ = writeln!(
                    out,
                    "… {} more matches for {q:?}; use a qualified name to narrow down",
                    matches.len() - MAX_SYMBOL_MATCHES
                );
            }
        }

        if !missing.is_empty() {
            let available = Self::known_symbols(&file.parsed);
            if !any_found {
                bail!("symbols {missing:?} not found in {rel}; available: {available}");
            }
            for m in missing {
                let _ = writeln!(
                    out,
                    "// symbol {m:?} not found in {rel}; available: {available}"
                );
            }
        }
        Ok(out)
    }

    /// Replace the source of one symbol with `new_source`, which covers the
    /// same lines `read_symbol` shows (from the start of the first line, with
    /// doc comments, attributes and decorators directly above and indentation
    /// included; empty deletes the symbol). Other code sharing those lines is
    /// left alone. `line` picks one of
    /// several symbols sharing the name. The file is re-read rather than
    /// taken from the cache, and the write is refused if it would introduce
    /// syntax errors.
    pub fn replace_symbol(
        &self,
        rel: &str,
        name: &str,
        line: Option<usize>,
        new_source: &str,
    ) -> Result<String> {
        self.replace_symbol_checked(rel, name, line, new_source, None)
    }

    /// Optionally reject a symbol whose exact source changed since the caller read it.
    pub fn replace_symbol_checked(
        &self,
        rel: &str,
        name: &str,
        line: Option<usize>,
        new_source: &str,
        expected_source: Option<&str>,
    ) -> Result<String> {
        let (root, path) = self.resolve_write(rel)?;
        let edit_lock = edit_lock(&path);
        let _edit_guard = edit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (source, parsed) = self.read_fresh(&path)?;
        let parsed = self.symbols_needed(&path, parsed)?;
        let sym = unique_symbol(&parsed, rel, name, line)?;

        let start = symbol_start(&parsed, &source, sym);
        if let Some(expected) = expected_source
            && source[start..sym.end_byte] != *expected
        {
            bail!("not written: symbol changed since it was read; read it again and retry");
        }
        let first_line = line_number(&source, start);
        let replacement = with_line_ending(
            new_source.trim_end_matches(['\n', '\r']),
            line_ending(&source),
        );
        let updated = if replacement.is_empty() {
            without_span(&source, start, sym.end_byte)
        } else {
            format!(
                "{}{replacement}{}",
                &source[..start],
                &source[sym.end_byte..]
            )
        };
        self.write_checked(&path, &source, Some(&parsed), &updated, || {
            format!("the new source of {}", sym.qualified_name())
        })?;

        let new_lines = if replacement.is_empty() {
            0
        } else {
            replacement.lines().count()
        };
        Ok(format!(
            "replaced {} [{}] in {}: lines {}-{} are now {} lines starting at line {}\n",
            sym.qualified_name(),
            sym.kind.as_str(),
            self.display_in(&root, &path),
            first_line,
            sym.end_line,
            new_lines,
            first_line
        ))
    }

    /// Replace or delete the lines `start..=end` (1-based, as they are on
    /// disk) and leave everything else alone. `expect` holds those lines as
    /// they are now, without line numbers: the write is refused unless they
    /// still match, so a stale line number cannot cut the wrong code. An
    /// empty `new_source` deletes the lines. The file is re-read rather than
    /// taken from the cache, and the write is refused if it would introduce
    /// syntax errors.
    pub fn replace_lines(
        &self,
        rel: &str,
        start: usize,
        end: usize,
        expect: &str,
        new_source: &str,
    ) -> Result<String> {
        let (root, path) = self.resolve_write(rel)?;
        let edit_lock = edit_lock(&path);
        let _edit_guard = edit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (source, parsed) = self.read_fresh(&path)?;
        let starts = line_starts(&source);
        if start == 0 || end < start {
            bail!("{start}-{end} is not a range of lines; they start at 1");
        }
        if end > starts.len() {
            bail!(
                "{} has {} lines; asked for {start}-{end}",
                self.display_in(&root, &path),
                starts.len()
            );
        }
        let after = starts.get(end).copied().unwrap_or(source.len());
        let offset = starts[start - 1];
        let current = &source[offset..after];
        if !lines_match(current, expect) {
            bail!(
                "not written: {} lines {start}-{end} are not what `expect` says; they are:\n{}",
                self.display_in(&root, &path),
                excerpt(current, start)
            );
        }

        let kept = starts.len() - (end - start + 1);
        if new_source.is_empty() {
            let updated = format!("{}{}", &source[..offset], &source[after..]);
            self.write_checked(&path, &source, parsed.as_ref(), &updated, || {
                format!("deleting lines {start}-{end}")
            })?;
            return Ok(format!(
                "{}: deleted lines {start}-{end}; {kept} lines left\n",
                self.display_in(&root, &path)
            ));
        }

        // Only the final break is dropped, so "\n" is one blank line and
        // trailing blank lines stay.
        let body = without_final_break(new_source);
        let eol = first_break(current).unwrap_or_else(|| line_ending(&source));
        let mut replacement = with_line_ending(body, eol);
        // A break is needed before the next line, and kept at the end of a
        // file that already ended with one.
        if after < source.len() || source.ends_with('\n') {
            replacement.push_str(eol);
        }
        let updated = format!("{}{replacement}{}", &source[..offset], &source[after..]);
        self.write_checked(&path, &source, parsed.as_ref(), &updated, || {
            format!("the new lines {start}-{end}")
        })?;

        let added = body.split('\n').count();
        let counted = if added == 1 { "line" } else { "lines" };
        Ok(format!(
            "{}: lines {start}-{end} are now {added} {counted}\n",
            self.display_in(&root, &path)
        ))
    }

    /// Apply exact text replacements to one file, in order: each `old_text`
    /// must occur exactly once in the file as the earlier edits left it.
    /// Line breaks in the edits follow the file's. All or nothing: an edit
    /// that does not apply leaves the file as it was, and so does a result
    /// with syntax errors the file did not have. The file is re-read rather
    /// than taken from the cache.
    pub fn replace_text(&self, rel: &str, edits: &[TextEdit]) -> Result<String> {
        let (root, path) = self.resolve_write(rel)?;
        if edits.is_empty() {
            bail!("no edits given");
        }
        let edit_lock = edit_lock(&path);
        let _edit_guard = edit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (source, parsed) = self.read_fresh(&path)?;
        let eol = line_ending(&source);
        let mut updated = source.clone();
        // Where each edit's new text starts, kept current as later edits
        // shift the text after them.
        let mut placed: Vec<usize> = Vec::with_capacity(edits.len());
        for (i, edit) in edits.iter().enumerate() {
            let n = i + 1;
            // Compared with `\n` breaks: `find_text` matches either kind.
            let old = with_line_ending(&edit.old_text, "\n");
            let new = with_line_ending(&edit.new_text, "\n");
            if old.is_empty() {
                bail!(
                    "not written: edit {n} has an empty old_text; add code with insert_symbol \
                     or replace_lines"
                );
            }
            if old == new {
                bail!("not written: edit {n} has the same old_text and new_text");
            }
            let found = find_text(&updated, &old);
            let (at, len) = match found[..] {
                [found] => found,
                [] => bail!(
                    "not written: edit {n}: old_text is not in {}{}",
                    self.display_in(&root, &path),
                    near_miss(&updated, &old)
                ),
                _ => {
                    let lines: Vec<String> = found
                        .iter()
                        .take(MAX_SYMBOL_MATCHES)
                        .map(|&(at, _)| line_number(&updated, at).to_string())
                        .collect();
                    let more = if found.len() > MAX_SYMBOL_MATCHES {
                        ", …"
                    } else {
                        ""
                    };
                    bail!(
                        "not written: edit {n}: old_text occurs {} times in {}, at lines {}{more}; \
                         include surrounding text to pick one",
                        found.len(),
                        self.display_in(&root, &path),
                        lines.join(", ")
                    )
                }
            };
            // The new text takes the breaks of the text it replaces, which in
            // a file that mixes them may not be the file's usual ones.
            let new = with_line_ending(&new, first_break(&updated[at..at + len]).unwrap_or(eol));
            updated.replace_range(at..at + len, &new);
            for start in &mut placed {
                if *start > at {
                    // An edit inside an earlier one's text moves it to `at`.
                    *start = (*start + new.len()).saturating_sub(len).max(at);
                }
            }
            placed.push(at);
        }
        self.write_checked(&path, &source, parsed.as_ref(), &updated, || {
            match edits.len() {
                1 => "the edit".to_string(),
                n => format!("the {n} edits"),
            }
        })?;

        let lines: Vec<String> = placed
            .iter()
            .map(|&at| line_number(&updated, at).to_string())
            .collect();
        let (edited, at) = match edits.len() {
            1 => ("1 edit".to_string(), "line"),
            n => (format!("{n} edits"), "lines"),
        };
        Ok(format!(
            "{}: applied {edited}, at {at} {}\n",
            self.display_in(&root, &path),
            lines.join(", ")
        ))
    }

    /// Lines `start..=end` of a file, numbered: at most [`MAX_READ_LINES`],
    /// which is also how many come when `end` is not given. The file is read
    /// line by line, so only the lines returned are held in memory, whatever
    /// its size.
    pub fn read_lines(&self, rel: &str, start: usize, end: Option<usize>) -> Result<String> {
        use std::io::{BufRead as _, Read as _};

        let (root, path) = self.resolve_read(rel)?;
        if !path.is_file() {
            bail!("{} is not a regular file", self.display_in(&root, &path));
        }
        if start == 0 || end.is_some_and(|end| end < start) {
            bail!(
                "{start}-{} is not a range of lines; they start at 1",
                end.unwrap_or(start)
            );
        }
        let cannot_read = || format!("cannot read {}", self.display_in(&root, &path));
        let file = std::fs::File::open(&path).with_context(cannot_read)?;
        let mut reader = std::io::BufReader::new(file);
        // The last line kept; `total` may turn out lower.
        let kept_until = end
            .unwrap_or(usize::MAX)
            .min(start.saturating_add(MAX_READ_LINES - 1));
        let mut kept: Vec<String> = Vec::new();
        let mut buf = Vec::new();
        let mut total = 0;
        let mut kept_bytes = 0;
        loop {
            if total + 1 < start || total >= kept_until {
                if reader.skip_until(b'\n').with_context(cannot_read)? == 0 {
                    break;
                }
                total += 1;
                continue;
            }
            buf.clear();
            if (&mut reader)
                .take((MAX_EXACT_READ_BYTES - kept_bytes + 1) as u64)
                .read_until(b'\n', &mut buf)
                .with_context(cannot_read)?
                == 0
            {
                break;
            }
            kept_bytes += buf.len();
            if kept_bytes > MAX_EXACT_READ_BYTES {
                bail!(
                    "requested lines exceed the 1 MiB output limit; use read_file_pruned or request fewer lines"
                );
            }
            total += 1;
            if buf.ends_with(b"\n") {
                buf.pop();
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
            }
            let Ok(line) = std::str::from_utf8(&buf) else {
                bail!(
                    "{} line {total} is not valid UTF-8",
                    self.display_in(&root, &path)
                );
            };
            kept.push(line.to_string());
        }
        if start > total {
            bail!(
                "{} has {total} lines; asked for line {start}",
                self.display_in(&root, &path)
            );
        }
        let wanted = end.unwrap_or(usize::MAX).min(total);
        let last = wanted.min(kept_until);
        let mut out = format!(
            "// {}:{start}-{last} of {total} lines\n",
            self.display_in(&root, &path)
        );
        for (i, line) in kept.iter().enumerate() {
            let _ = writeln!(out, "{}\t{line}", start + i);
        }
        if last < wanted {
            let _ = writeln!(
                out,
                "… {} more lines; at most {MAX_READ_LINES} per call, continue from line {}",
                wanted - last,
                last + 1
            );
        }
        Ok(out)
    }

    /// Insert `new_source` as a new definition after or before an existing
    /// symbol, separated by a blank line, or at the end of the file when no
    /// anchor is given. Inserting before a symbol keeps its doc comments,
    /// attributes and decorators attached to it. Like `replace_symbol`, the
    /// write is refused if it would introduce syntax errors.
    pub fn insert_symbol(
        &self,
        rel: &str,
        new_source: &str,
        anchor: Option<Anchor<'_>>,
        line: Option<usize>,
    ) -> Result<String> {
        let (root, path) = self.resolve_write(rel)?;
        let edit_lock = edit_lock(&path);
        let _edit_guard = edit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (source, parsed) = self.read_fresh(&path)?;
        let body = new_source
            .trim_start_matches(['\n', '\r'])
            .trim_end_matches(['\n', '\r']);
        if body.trim().is_empty() {
            bail!("new_source must not be empty");
        }

        let (pos, text, place) = match anchor {
            Some(Anchor::After(name)) => {
                let parsed = self.symbols_needed(&path, parsed.clone())?;
                let sym = unique_symbol(&parsed, rel, name, line)?;
                // A symbol that follows, or the closing of its parent, keeps
                // the rest of the line from being part of this symbol.
                let line_end = source[sym.end_byte..].find('\n').map(|i| sym.end_byte + i);
                let until = line_end.unwrap_or(source.len());
                let code_follows = parsed.symbols.iter().any(|s| {
                    (s.start_byte >= sym.end_byte && s.start_byte < until)
                        || (s.start_byte < sym.start_byte
                            && s.end_byte > sym.end_byte
                            && s.end_byte <= until)
                });
                let (pos, text) = match line_end {
                    _ if code_follows => (sym.end_byte, format!("\n{body}\n")),
                    Some(end) => (end + 1, format!("\n{body}\n")),
                    None => (source.len(), format!("\n\n{body}\n")),
                };
                (pos, text, format!("after {}", sym.qualified_name()))
            }
            Some(Anchor::Before(name)) => {
                let parsed = self.symbols_needed(&path, parsed.clone())?;
                let sym = unique_symbol(&parsed, rel, name, line)?;
                let pos = symbol_start(&parsed, &source, sym);
                // Other code precedes the symbol on its line: start a new one.
                let sep = if pos == 0 || source[..pos].ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                (
                    pos,
                    format!("{sep}{body}\n\n"),
                    format!("before {}", sym.qualified_name()),
                )
            }
            None => {
                let sep = match source.as_str() {
                    "" => "",
                    s if s.ends_with('\n') => "\n",
                    _ => "\n\n",
                };
                (
                    source.len(),
                    format!("{sep}{body}\n"),
                    "at the end".to_string(),
                )
            }
        };
        let text = with_line_ending(&text, line_ending(&source));
        let updated = format!("{}{text}{}", &source[..pos], &source[pos..]);
        self.write_checked(&path, &source, parsed.as_ref(), &updated, || {
            "the inserted source".to_string()
        })?;

        // Leading newlines of `text` are separators, not inserted code.
        let code = text.trim_start_matches(['\r', '\n']);
        let blank = text[..text.len() - code.len()].matches('\n').count();
        let first_line = line_number(&source, pos) + blank;
        Ok(format!(
            "inserted {} lines {place} in {}, starting at line {first_line}\n",
            body.lines().count(),
            self.display_in(&root, &path),
        ))
    }

    /// Read and parse a file from disk, bypassing the cache, before a write.
    /// A file in no supported language comes back unparsed. A source file
    /// over the size the other tools parse is refused, as parsing it twice
    /// for the syntax check costs too much.
    fn read_fresh(&self, path: &Path) -> Result<(String, Option<ParsedFile>)> {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("cannot read {}", self.display(path)))?;
        if !meta.is_file() {
            bail!("{} is not a regular file", self.display(path));
        }
        let is_source = parser::Lang::from_path(path).is_some();
        let limit = if is_source {
            text::MAX_FILE_BYTES
        } else {
            MAX_PLAIN_EDIT_BYTES
        };
        if meta.len() > limit {
            bail!(
                "not written: {} is {} bytes, above the {} byte limit for edits{}",
                self.display(path),
                meta.len(),
                limit,
                if is_source { " to source files" } else { "" }
            );
        }
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", self.display(path)))?;
        let parsed = match parser::parse_path(path, &source) {
            Ok(parsed) => Some(parsed),
            Err(ParseError::UnsupportedLanguage(_)) => None,
            Err(err) => return Err(err.into()),
        };
        Ok((source, parsed))
    }

    /// The parse of a file whose symbols an edit needs: an error for a file
    /// in no supported language.
    fn symbols_needed(&self, path: &Path, parsed: Option<ParsedFile>) -> Result<ParsedFile> {
        parsed.ok_or_else(|| ParseError::UnsupportedLanguage(self.display(path)).into())
    }

    /// Write `updated` unless it has syntax errors and the original had none.
    /// A file that already has syntax errors is not checked, since tree-sitter
    /// cannot tell an edit that repairs it from one that breaks it further;
    /// neither is a file in no supported language (`original` None).
    fn write_checked(
        &self,
        path: &Path,
        source: &str,
        original: Option<&ParsedFile>,
        updated: &str,
        what: impl FnOnce() -> String,
    ) -> Result<()> {
        let reparsed = match original {
            Some(original) if !original.has_errors => Some(parser::parse_path(path, updated)?),
            _ => None,
        };
        if let Some(reparsed) = reparsed.filter(|r| r.has_errors) {
            let mut msg = format!("not written: {} has syntax errors", what());
            if let Some(err) = parser::first_syntax_error(reparsed.lang, updated) {
                let _ = write!(msg, ", the first at line {}", err.line);
                if let Some(token) = err.missing {
                    let _ = write!(msg, " (missing `{token}`)");
                }
                if let Some(text) = updated.lines().nth(err.line - 1) {
                    let _ = write!(msg, ": {}", index::line_excerpt(text, 0));
                }
            }
            bail!(msg);
        }
        if !file_matches(path, source)
            .with_context(|| format!("cannot check {} before writing", self.display(path)))?
        {
            bail!(
                "not written: {} changed since the edit began; read it again and retry",
                self.display(path)
            );
        }
        write_atomic(path, updated)
            .with_context(|| format!("cannot write {}", self.display(path)))?;
        self.cache.invalidate(path);
        Ok(())
    }

    pub fn read_pruned(&self, rel: &str, max_tokens: usize, keep: Vec<String>) -> Result<String> {
        let (root, path) = self.resolve_read(rel)?;
        let max_tokens = max_tokens.min(MAX_BUDGET_TOKENS);
        let result = if parser::Lang::from_path(&path).is_some() {
            let file = self.cache.get(&path)?;
            let opts = PruneOptions { max_tokens, keep };
            pruner::prune(file.parsed.lang, &file.source, &file.parsed.symbols, &opts)
        } else {
            if !path.is_file() {
                bail!("{} is not a regular file", self.display_in(&root, &path));
            }
            let source = read_start(&path, max_tokens)
                .with_context(|| format!("cannot read {}", self.display_in(&root, &path)))?;
            pruner::prune_plain(&source, max_tokens)
        };
        let mut out = format!(
            "// {} | strategy={} | ~{}/{} tokens",
            self.display_in(&root, &path),
            serde_json::to_value(result.strategy)?
                .as_str()
                .unwrap_or_default(),
            result.estimated_tokens,
            max_tokens
        );
        if result.elided_bodies > 0 {
            let _ = write!(out, " | {} bodies elided", result.elided_bodies);
        }
        if result.estimated_tokens > max_tokens {
            out.push_str(" | soft budget exceeded to preserve requested bodies");
        }
        out.push('\n');
        out.push_str(&result.text);
        Ok(out)
    }

    /// Resolve an optional sub-directory or file, defaulting to the root.
    fn resolve_dir(&self, dir: Option<&str>) -> Result<(PathBuf, PathBuf)> {
        let state = self.root_state();
        let (root, base) = match dir {
            Some(d) if !d.trim().is_empty() => {
                let path = self.resolve_read_in(&state.path, d)?;
                (state.path, path)
            }
            _ => {
                self.require_scoped_root(&state)?;
                (state.path.clone(), state.path)
            }
        };
        if !base.exists() {
            bail!(
                "no such file or directory: {}",
                self.display_in(&root, &base)
            );
        }
        Ok((root, base))
    }

    pub fn find_definition(&self, params: &crate::lsp::rust::DefinitionParams) -> Result<String> {
        let state = self.root_state();
        self.require_scoped_root(&state)?;
        Ok(crate::lsp::rust::find_definition(
            &state.path,
            params,
            || {
                let now = self.root_state();
                now.path == state.path && now.revision == state.revision
            },
        ))
    }

    pub fn find_references(
        &self,
        name: &str,
        dir: Option<&str>,
        include_definitions: bool,
        limit: usize,
    ) -> Result<String> {
        let (root, base) = self.resolve_dir(dir)?;
        let limit = limit.min(MAX_HIT_LIMIT);
        let opts = RefOptions {
            include_definitions,
            max_files: self.max_files,
            limit,
        };
        let hits = refs::find_references(&root, &base, &self.cache, name, &opts);
        let mut note = self.truncation_note(hits.truncated);
        if hits.incomplete > 0 {
            let _ = writeln!(
                note,
                "… reference search incomplete: {} files could not be fully searched",
                hits.incomplete
            );
        }
        if hits.is_empty() {
            return Ok(format!(
                "no references to {name:?}\n{note}{UNSEARCHED_NOTE}"
            ));
        }
        let mut out = String::new();
        for h in &hits.hits {
            let _ = write!(out, "{}:{}:{}: {}", h.path, h.line, h.column + 1, h.text);
            if h.is_definition {
                out.push_str("  [definition]");
            }
            if let Some(sym) = &h.enclosing {
                let _ = write!(out, "  [in {sym}]");
            }
            out.push('\n');
        }
        if hits.total > hits.hits.len() {
            let _ = writeln!(out, "… {} more references", hits.total - hits.hits.len());
        }
        out.push_str(&note);
        Ok(out)
    }

    /// Read-only, syntactic call evidence for the selected callable inside a workspace.
    pub fn symbol_call_graph(
        &self,
        path: &str,
        dir: Option<&str>,
        opts: &GraphOptions<'_>,
    ) -> Result<String> {
        let (root, scope) = self.resolve_dir(dir)?;
        if !scope.starts_with(&root) {
            bail!("call graph scope must be inside the workspace, not a library");
        }
        let path = canonical_in(&root, path)?;
        if !path.starts_with(&scope) {
            bail!("call graph target must be inside the selected workspace scope");
        }
        navigation::call_graph(
            &root,
            &scope,
            &path,
            &GraphOptions {
                max_files: opts.max_files.min(self.max_files),
                ..opts.clone()
            },
        )
    }

    /// The symbols under `dir` that the rest of the code uses most, by file,
    /// within `max_tokens`; see [`map::codebase_map`].
    pub fn codebase_map(
        &self,
        dir: Option<&str>,
        max_tokens: usize,
        focus: Vec<String>,
    ) -> Result<String> {
        self.codebase_map_mode(dir, max_tokens, focus, map::MapMode::Ast)
    }

    pub fn codebase_map_mode(
        &self,
        dir: Option<&str>,
        max_tokens: usize,
        focus: Vec<String>,
        mode: map::MapMode,
    ) -> Result<String> {
        let state = (mode == map::MapMode::Hybrid).then(|| self.root_state());
        let epoch = crate::lsp::rust::semantic_epoch();
        let (root, base) = self.resolve_dir(dir)?;
        let opts = MapOptions {
            max_tokens: max_tokens.clamp(1, MAX_BUDGET_TOKENS),
            focus,
            max_files: self.max_files,
        };
        Ok(map::codebase_map_mode_guarded(
            &root,
            &base,
            &self.cache,
            &opts,
            mode,
            epoch,
            || {
                state.as_ref().is_none_or(|state| {
                    let now = self.root_state();
                    now.path == state.path && now.revision == state.revision && root == state.path
                })
            },
        ))
    }

    pub fn search_text(
        &self,
        pattern: &str,
        regex: bool,
        case_insensitive: bool,
        dir: Option<&str>,
        limit: usize,
    ) -> Result<String> {
        self.search_text_around(pattern, regex, case_insensitive, dir, limit, 0)
    }

    /// [`Self::search_text`] showing `context` lines on each side of every
    /// match, like `grep -C`.
    pub fn search_text_around(
        &self,
        pattern: &str,
        regex: bool,
        case_insensitive: bool,
        dir: Option<&str>,
        limit: usize,
        context: usize,
    ) -> Result<String> {
        if pattern.is_empty() {
            bail!("pattern must not be empty");
        }
        let (root, base) = self.resolve_dir(dir)?;
        let source = if regex {
            pattern.to_string()
        } else {
            regex::escape(pattern)
        };
        let re = regex::RegexBuilder::new(&source)
            .case_insensitive(case_insensitive)
            .multi_line(true)
            .crlf(true)
            .size_limit(MAX_REGEX_BYTES)
            .build()
            .with_context(|| format!("invalid pattern {pattern:?}"))?;
        let opts = TextOptions {
            max_files: self.max_files,
            limit: limit.min(MAX_HIT_LIMIT),
            context: context.min(MAX_CONTEXT_LINES),
        };
        let found = text::search_text(&root, &base, &self.cache, &re, &opts);
        let mut note = self.truncation_note(found.truncated);
        if found.not_utf8 > 0 {
            let _ = writeln!(note, "… skipped {} not UTF-8 files", found.not_utf8);
        }
        if found.oversized > 0 {
            let _ = writeln!(note, "… skipped {} files over 32 MiB", found.oversized);
        }
        if found.total == 0 {
            return Ok(format!(
                "no matches for {pattern:?}\n{note}… hidden files were not searched; \
                 `dir` can name a hidden directory\n"
            ));
        }
        let mut out = String::new();
        if opts.context > 0 {
            write_with_context(&mut out, &found.hits);
        } else {
            for h in &found.hits {
                let _ = write!(out, "{}:{}: {}", h.path, h.line, h.text);
                if let Some(sym) = &h.enclosing {
                    let _ = write!(out, "  [in {sym}]");
                }
                out.push('\n');
            }
        }
        if found.total > found.hits.len() {
            let _ = writeln!(
                out,
                "… {} more matching lines",
                found.total - found.hits.len()
            );
        }
        out.push_str(&note);
        Ok(out)
    }

    pub fn list_files(&self, dir: Option<&str>, limit: usize) -> Result<String> {
        let limit = limit.min(MAX_LIST_LIMIT);
        let (root, base) = self.resolve_dir(dir)?;
        if base.is_file() {
            return Ok(format!("{}\n", self.display_in(&root, &base)));
        }
        // One more than asked for, to tell a tree of exactly `limit` files
        // from a longer one.
        let mut files = self.cache.list_inventory(&base, limit.saturating_add(1));
        let more = files.len() > limit;
        files.truncate(limit);
        let mut out = String::new();
        for f in &files {
            let _ = writeln!(out, "{}", self.display_in(&root, &base.join(f)));
        }
        if more {
            let _ = writeln!(out, "… limit of {limit} files reached");
        }
        if out.is_empty() {
            out.push_str("no files\n");
        }
        Ok(out)
    }

    fn resolve_git_dir(&self, dir: Option<&str>) -> Result<(PathBuf, PathBuf)> {
        let state = self.root_state();
        let (root, base) = match dir {
            Some(d) if !d.trim().is_empty() => {
                let path = canonical_in(&state.path, d)?;
                if !path.starts_with(&state.path) {
                    if self.in_library(&state.path, &path) {
                        bail!("{d} is a library source, outside the workspace repository");
                    }
                    bail!("path escapes the workspace root: {d}");
                }
                (state.path, path)
            }
            _ => {
                self.require_scoped_root(&state)?;
                (state.path.clone(), state.path)
            }
        };
        if !base.is_dir() {
            bail!("not a directory: {}", self.display_in(&root, &base));
        }
        Ok((root, base))
    }

    /// Symbols added, modified or removed between `base` and the working
    /// tree (or the index when `staged`), grouped by file.
    pub fn changed_symbols(&self, base: &str, staged: bool) -> Result<String> {
        self.changed_symbols_in(base, staged, None)
    }

    pub fn changed_symbols_in(
        &self,
        base: &str,
        staged: bool,
        dir: Option<&str>,
    ) -> Result<String> {
        let base = base.trim();
        if base.is_empty() || base.starts_with('-') {
            bail!("invalid base revision {base:?}");
        }
        let (root, dir_path) = self.resolve_git_dir(dir)?;
        let files = changes::changed_symbols(&dir_path, DiffSpec { base, staged })?;
        let side = if staged {
            "the index"
        } else {
            "the working tree"
        };
        if files.is_empty() {
            return Ok(format!("no changes between {base} and {side}\n"));
        }
        let mut out = String::new();
        for f in &files {
            let shown = self.display_in(&root, &dir_path.join(&f.path));
            if !f.parsed {
                if f.skipped_worktree {
                    let _ = writeln!(
                        out,
                        "{shown} (not parsed): working-tree read skipped (unsafe path, unreadable or oversized)"
                    );
                    continue;
                }
                let _ = writeln!(out, "{shown} (not parsed): {} changed lines", f.other_lines);
                continue;
            }
            let _ = writeln!(out, "{shown}");
            for c in &f.symbols {
                let range = format!("L{}-{}", c.start_line, c.end_line);
                let range = if c.change == Change::Removed {
                    format!("(was {range})")
                } else {
                    range
                };
                let _ = writeln!(
                    out,
                    "  {:<8}  [{}] {}  {range}",
                    c.change.as_str(),
                    c.kind.as_str(),
                    c.qualified_name
                );
            }
            if f.other_lines > 0 {
                let _ = writeln!(out, "  {} changed lines outside symbols", f.other_lines);
            }
        }
        Ok(out)
    }

    pub fn git_status(&self) -> Result<String> {
        self.git_status_in(None)
    }

    pub fn git_status_in(&self, dir: Option<&str>) -> Result<String> {
        let (root, dir_path) = self.resolve_git_dir(dir)?;
        let entries = git::status(&dir_path)?;
        if entries.is_empty() {
            return Ok("working tree clean\n".into());
        }
        let mut out = String::new();
        for e in entries {
            let path = self.display_in(&root, &dir_path.join(&e.path));
            match e.renamed_from {
                Some(from) => {
                    let from = self.display_in(&root, &dir_path.join(&from));
                    let _ = writeln!(out, "{} {from} -> {path}", e.code);
                }
                None => {
                    let _ = writeln!(out, "{} {path}", e.code);
                }
            }
        }
        Ok(out)
    }
}

/// Compare current contents to the source read at transaction start.
/// Bounded by the original size, including one extra byte for growth.
fn file_matches(path: &Path, expected: &str) -> Result<bool> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)?;
    let mut current = Vec::new();
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut current)?;
    Ok(current == expected.as_bytes())
}

/// Serialize complete edit transactions across workspaces and path aliases.
/// Weak entries keep the registry bounded by active paths, not edit history.
fn edit_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// `rel` joined to `root`, or taken as given when absolute, with a
/// leading `~/` standing for the home directory; then canonicalized.
fn canonical_in(root: &Path, rel: &str) -> Result<PathBuf> {
    let rel = rel.trim();
    let home = rel.strip_prefix("~/").and_then(|rest| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home| PathBuf::from(home).join(rest))
    });
    let joined = home.unwrap_or_else(|| root.join(rel));
    joined
        .canonicalize()
        .with_context(|| format!("no such path: {rel}"))
}

pub(crate) fn is_broad_root(path: &Path) -> bool {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .and_then(|p| p.canonicalize().ok().or(Some(p)));
    is_broad_root_with_home(path, home.as_deref())
}

fn is_broad_root_with_home(path: &Path, home: Option<&Path>) -> bool {
    path.parent().is_none() || home.is_some_and(|h| h == path)
}

pub(crate) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    file_uri_to_path_for(uri, cfg!(windows))
}

fn file_uri_to_path_for(uri: &str, windows: bool) -> Option<PathBuf> {
    let uri = uri.trim();
    let rest = uri
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file://"))
        .map(|_| &uri[7..])?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (raw_path, unc) = if rest.starts_with('/') {
        (rest, false)
    } else if let Some(after) = rest
        .get(..9)
        .filter(|host| host.eq_ignore_ascii_case("localhost"))
        .map(|_| &rest[9..])
        .filter(|after| after.is_empty() || after.starts_with('/'))
    {
        (after, false)
    } else if windows && !rest.is_empty() {
        (rest, true)
    } else {
        return None;
    };
    if raw_path.is_empty() {
        return None;
    }
    let decoded = percent_decode(raw_path)?;
    if unc {
        return Some(PathBuf::from(format!("\\\\{}", decoded.replace('/', "\\"))));
    }
    if windows {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Some(PathBuf::from(decoded[1..].replace('/', "\\")));
        }
        return Some(PathBuf::from(decoded.replace('/', "\\")));
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = (*bytes.get(i + 1)? as char).to_digit(16)?;
            let lo = (*bytes.get(i + 2)? as char).to_digit(16)?;
            let byte = ((hi << 4) | lo) as u8;
            if byte == 0 {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The text of `path` for a read within `max_tokens`: all of it, or only its
/// start when it holds well over what the budget can show, so a huge log or
/// data file is not read whole to be cut down to a page.
fn read_start(path: &Path, max_tokens: usize) -> std::io::Result<String> {
    use std::io::Read as _;

    // More than the budget shows, so the cut text still reads as too long.
    let limit = (max_tokens as u64).saturating_mul(4).saturating_add(4096);
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        // The cut fell inside a character: drop its first bytes.
        Err(err) if err.utf8_error().error_len().is_none() => {
            let valid = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
        }
        Err(err) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
    }
}

/// Where `insert_symbol` puts new code, relative to a named symbol.
#[derive(Debug, Clone, Copy)]
pub enum Anchor<'a> {
    After(&'a str),
    Before(&'a str),
}

/// Hits with the lines around them, grouped under their file's path: `12: `
/// before a matching line, `11- ` before the others, and `--` between groups
/// of lines that do not touch.
fn write_with_context(out: &mut String, hits: &[TextHit]) {
    for file in hits.chunk_by(|a, b| a.path == b.path) {
        let mut lines: std::collections::BTreeMap<usize, (&str, Option<&TextHit>)> =
            std::collections::BTreeMap::new();
        for hit in file {
            for (n, text) in &hit.context {
                lines.entry(*n).or_insert((text, None));
            }
        }
        for hit in file {
            if let Some(line) = lines.get_mut(&hit.line) {
                line.1 = Some(hit);
            }
        }
        let _ = writeln!(out, "{}", file[0].path);
        let mut prev: Option<usize> = None;
        for (n, (text, hit)) in lines {
            if prev.is_some_and(|p| n > p + 1) {
                out.push_str("--\n");
            }
            prev = Some(n);
            match hit {
                Some(hit) => {
                    let _ = write!(out, "{n}: {text}");
                    if let Some(sym) = &hit.enclosing {
                        let _ = write!(out, "  [in {sym}]");
                    }
                }
                None => {
                    let _ = write!(out, "{n}- {text}");
                }
            }
            out.push('\n');
        }
    }
}

/// The one symbol called `name` (plain or qualified), optionally starting at
/// `line`; errors name the candidates when there are several.
fn unique_symbol<'p>(
    parsed: &'p ParsedFile,
    rel: &str,
    name: &str,
    line: Option<usize>,
) -> Result<&'p Symbol> {
    let name = name.trim();
    let matches: Vec<_> = parsed
        .symbols
        .iter()
        .filter(|s| s.name == name || s.qualified_name() == name)
        .filter(|s| line.is_none_or(|l| s.start_line == l))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => bail!(
            "symbol {name:?}{} not found in {rel}",
            line.map(|l| format!(" starting at line {l}"))
                .unwrap_or_default()
        ),
        many => {
            let at: Vec<_> = many
                .iter()
                .map(|s| format!("{} (line {})", s.qualified_name(), s.start_line))
                .collect();
            bail!(
                "{name:?} matches {} symbols: {}; pass `line` or a qualified name",
                many.len(),
                at.join(", ")
            )
        }
    }
}

/// The line break most lines of the file end with, so edits keep its line
/// endings: `\r\n` only when it ends more lines than a bare `\n` does.
fn line_ending(source: &str) -> &'static str {
    let crlf = source.matches("\r\n").count();
    let lf = source.matches('\n').count() - crlf;
    if crlf > lf { "\r\n" } else { "\n" }
}

/// The first line break in `text`, if it has one.
fn first_break(text: &str) -> Option<&'static str> {
    let at = text.find('\n')?;
    Some(if text[..at].ends_with('\r') {
        "\r\n"
    } else {
        "\n"
    })
}

/// Where a nonempty `old`, written with `\n` line breaks, occurs in `hay`.
/// Include overlapping matches: every matching start makes an edit ambiguous.
/// A line break of `old` matches `\n` and `\r\n` alike.
fn find_text(hay: &str, old: &str) -> Vec<(usize, usize)> {
    let mut parts = old.split('\n');
    let first = parts.next().unwrap_or_default();
    let rest: Vec<&str> = parts.collect();
    let match_at = |at: usize| {
        let mut pos = at + first.len();
        for part in &rest {
            let after = &hay[pos..];
            pos += if after.starts_with("\r\n") {
                2
            } else if after.starts_with('\n') {
                1
            } else {
                return None;
            };
            if !hay[pos..].starts_with(part) {
                return None;
            }
            pos += part.len();
        }
        Some((at, pos - at))
    };

    // A leading break starts wherever a break does, including at the CR.
    let Some(first_char) = first.chars().next() else {
        return hay
            .match_indices('\n')
            .map(|(at, _)| at - usize::from(hay[..at].ends_with('\r')))
            .filter_map(match_at)
            .collect();
    };

    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = hay[from..].find(first).map(|i| from + i) {
        if let Some(hit) = match_at(at) {
            found.push(hit);
        }
        // Advance one character, not the length of the match.
        from = at + first_char.len_utf8();
    }
    found
}

/// Byte offset where each 1-based line starts. An empty file has none.
fn line_starts(source: &str) -> Vec<usize> {
    if source.is_empty() {
        return Vec::new();
    }
    let mut starts = vec![0];
    for (i, byte) in source.bytes().enumerate() {
        if byte == b'\n' && i + 1 < source.len() {
            starts.push(i + 1);
        }
    }
    starts
}

/// Numbered lines of a refused write, so the caller can copy the range it
/// meant into the next call.
fn excerpt(text: &str, first_line: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    for (i, line) in lines.iter().take(10).enumerate() {
        let _ = writeln!(out, "{}\t{line}", first_line + i);
    }
    if lines.len() > 10 {
        let _ = writeln!(out, "… {} more lines", lines.len() - 10);
    }
    out
}

/// What the file holds where `old` was probably meant: the lines from the
/// first one containing the first non-blank line of `old`, ignoring
/// indentation, so a refused edit can be corrected without a read.
fn near_miss(source: &str, old: &str) -> String {
    let Some(first) = old.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    let lines: Vec<&str> = source.lines().collect();
    match lines.iter().position(|line| line.contains(first)) {
        Some(i) => {
            let end = (i + old.lines().count()).min(lines.len());
            format!(
                "; its first line is there, followed by:\n{}",
                excerpt(&lines[i..end].join("\n"), i + 1)
            )
        }
        None => format!("; no line contains {first:?}"),
    }
}

/// `text` without one final line break, `\n` or `\r\n`.
fn without_final_break(text: &str) -> &str {
    text.strip_suffix('\n')
        .map(|text| text.strip_suffix('\r').unwrap_or(text))
        .unwrap_or(text)
}

/// The lines of `text` without trailing whitespace. Unlike `str::lines`, ""
/// is one empty line, so a blank line compares equal to how it is written.
fn text_lines(text: &str) -> impl Iterator<Item = &str> {
    without_final_break(text).split('\n').map(str::trim_end)
}

/// Whether `expect` describes the lines `current`, ignoring trailing
/// whitespace. A final break in `expect` may end the last line or stand for
/// a blank line after it: "a\n" matches both `a` and `a` with a blank line.
fn lines_match(current: &str, expect: &str) -> bool {
    text_lines(current).eq(text_lines(expect))
        || (expect.ends_with('\n') && text_lines(current).eq(expect.split('\n').map(str::trim_end)))
}

fn with_line_ending(text: &str, eol: &str) -> String {
    let text = text.replace("\r\n", "\n");
    if eol == "\n" {
        text
    } else {
        text.replace('\n', eol)
    }
}

/// `source` without the bytes `start..end`. When they were all that was on
/// their lines, the line break goes too, and so does one blank line if that
/// would leave blank lines on both sides or at the end of the file.
fn without_span(source: &str, start: usize, end: usize) -> String {
    let before = &source[..start];
    let mut after = &source[end..];
    if before.is_empty() || before.ends_with('\n') {
        if let Some(rest) = strip_line_break(after) {
            after = rest;
        }
        let blank_before =
            before.is_empty() || before.ends_with("\n\n") || before.ends_with("\n\r\n");
        if blank_before && (after.is_empty() || strip_line_break(after).is_some()) {
            return match (strip_line_break(after), before.is_empty()) {
                (Some(rest), _) => format!("{before}{rest}"),
                // Nothing follows, so the blank line before is the one to drop.
                (None, false) => before[..before.len() - line_break_len(before)].to_string(),
                (None, true) => String::new(),
            };
        }
    }
    format!("{before}{after}")
}

fn strip_line_break(text: &str) -> Option<&str> {
    text.strip_prefix("\r\n")
        .or_else(|| text.strip_prefix('\n'))
}

fn line_break_len(text: &str) -> usize {
    if text.ends_with("\r\n") { 2 } else { 1 }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OutlineParams {
    /// File path relative to the workspace root, or the absolute path of a
    /// dependency source (e.g. under ~/.cargo/registry/src).
    pub path: String,
    /// Maximum nesting depth to include (0 = top-level only). Default: all.
    #[serde(default)]
    pub max_depth: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchParams {
    /// Symbol name or fragment; case-insensitive, exact matches rank first.
    pub query: String,
    /// Sub-directory or file relative to the workspace root to search in, or
    /// the absolute path of a dependency source. Default: the root.
    #[serde(default)]
    pub dir: Option<String>,
    /// Restrict results to one symbol kind.
    #[serde(default)]
    pub kind: Option<SymbolKind>,
    /// Maximum number of results (default 50).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadSymbolParams {
    /// File path relative to the workspace root, or the absolute path of a
    /// dependency source (e.g. under ~/.cargo/registry/src).
    pub path: String,
    /// Symbol name, plain (`new`) or qualified (`Parser::new`). Pass `names`
    /// instead to read several symbols from `path` in one call.
    #[serde(default)]
    pub name: Option<String>,
    /// Symbol names to read from `path` in one call (at most 20).
    #[serde(default)]
    pub names: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReplaceSymbolParams {
    /// File path relative to the workspace root.
    pub path: String,
    /// Symbol name, plain (`new`) or qualified (`Parser::new`).
    pub name: String,
    /// Complete new source for the lines `read_symbol` shows, without line
    /// numbers and with indentation. Empty deletes the symbol.
    pub new_source: String,
    /// Start line of the symbol, to choose among several with the same name.
    #[serde(default)]
    pub line: Option<usize>,
    /// Optional exact source from read_symbol, without line numbers or headers.
    /// Includes indentation and attached comments; rejects stale replacements.
    #[serde(default)]
    pub expected_source: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReplaceLinesParams {
    /// File path relative to the workspace root.
    pub path: String,
    /// First line to replace, 1-based.
    pub start: usize,
    /// Last line to replace, 1-based and inclusive.
    pub end: usize,
    /// Those lines exactly as they are now, without line numbers. The write
    /// is refused if they differ, so a stale line number cannot cut the
    /// wrong code.
    pub expect: String,
    /// Replacement for those lines, without line numbers and with
    /// indentation. Empty deletes them.
    pub new_source: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TextEdit {
    /// Text exactly as it is in the file, indentation and line breaks
    /// included. It must occur exactly once.
    pub old_text: String,
    /// Replacement text. Empty deletes `old_text`.
    pub new_text: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReplaceTextParams {
    /// File path relative to the workspace root.
    pub path: String,
    /// Replacements applied in order, each to the text the earlier ones left.
    pub edits: Vec<TextEdit>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadLinesParams {
    /// File path relative to the workspace root, or the absolute path of a
    /// dependency source (e.g. under ~/.cargo/registry/src).
    pub path: String,
    /// First line to return, 1-based.
    pub start: usize,
    /// Last line to return, inclusive. Default and maximum: 400 lines from `start`.
    #[serde(default)]
    pub end: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InsertSymbolParams {
    /// File path relative to the workspace root.
    pub path: String,
    /// Source of the new definition(s), with indentation, without line numbers.
    pub new_source: String,
    /// Insert after this symbol (plain or qualified name).
    #[serde(default)]
    pub after: Option<String>,
    /// Insert before this symbol, above its doc comments and attributes.
    #[serde(default)]
    pub before: Option<String>,
    /// Start line of the anchor symbol, to choose among several with the same name.
    #[serde(default)]
    pub line: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ChangedSymbolsParams {
    /// Revision to compare against, e.g. `main` or `HEAD~3` (default `HEAD`).
    #[serde(default)]
    pub base: Option<String>,
    /// Compare the staged changes (the index) instead of the working tree.
    #[serde(default)]
    pub staged: Option<bool>,
    /// Sub-directory relative to the workspace root to inspect. Default:
    /// the root.
    #[serde(default)]
    pub dir: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GitStatusParams {
    /// Sub-directory relative to the workspace root to inspect. Default:
    /// the root.
    #[serde(default)]
    pub dir: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadPrunedParams {
    /// File path relative to the workspace root, or the absolute path of a
    /// dependency source (e.g. under ~/.cargo/registry/src).
    pub path: String,
    /// Soft token budget estimated at roughly 4 bytes/token (default 4000).
    /// Requested keep bodies may exceed it; the response reports overflow.
    #[serde(default)]
    pub max_tokens: Option<usize>,
    /// Symbol names whose bodies must be kept intact.
    #[serde(default)]
    pub keep: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListFilesParams {
    /// Sub-directory relative to the workspace root, or the absolute path of
    /// a dependency source directory. Default: the root.
    #[serde(default)]
    pub dir: Option<String>,
    /// Maximum number of files (default 500).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindReferencesParams {
    /// Symbol name, plain (`load`) or qualified (`Config::load`): the last segment is
    /// matched, and uses provably on another owner (`Other::load`) are dropped.
    pub name: String,
    /// Sub-directory or file relative to the workspace root to search in, or
    /// the absolute path of a dependency source. Default: the root.
    #[serde(default)]
    pub dir: Option<String>,
    /// Also list the definitions themselves (default false).
    #[serde(default)]
    pub include_definitions: Option<bool>,
    /// Maximum number of results (default 100).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CallGraphParams {
    /// Path relative to the workspace root of the callable definition.
    pub path: String,
    /// Exact simple or qualified callable name.
    pub name: String,
    /// Optional starting line, to select a definition with a duplicate name.
    pub line: Option<usize>,
    /// Optional starting byte, to distinguish same-line definitions.
    pub start_byte: Option<usize>,
    /// Optional symbol SHA-256 fingerprint from an earlier call; stale identities are rejected.
    pub fingerprint: Option<String>,
    /// Restrict the scan to a directory or file within the workspace.
    pub dir: Option<String>,
    /// Traversal depth (default 1, maximum 3); ambiguous edges are never expanded.
    pub depth: Option<usize>,
    /// Maximum printed call edges (default 50, maximum 200).
    pub limit: Option<usize>,
    /// Soft estimated output token budget (default 2000, maximum 10000).
    pub max_tokens: Option<usize>,
    /// Maximum files inspected (default 500, maximum 2000).
    pub max_files: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CodebaseMapParams {
    /// Sub-directory relative to the workspace root to map, or the absolute
    /// path of a dependency source. Default: the root.
    #[serde(default)]
    pub dir: Option<String>,
    /// Token budget for the map (default 2000).
    #[serde(default)]
    pub max_tokens: Option<usize>,
    /// Files, directories or identifiers to rank around, e.g. the files of
    /// the task at hand: they and what they use come first.
    #[serde(default)]
    pub focus: Option<Vec<String>>,
    /// AST (default) or experimental hybrid Rust definition sampling. Hybrid
    /// requires local configured executable and exact trusted workspace root.
    #[serde(default)]
    pub mode: Option<map::MapMode>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchTextParams {
    /// Text to find; a literal string unless `regex` is true.
    pub pattern: String,
    /// Treat `pattern` as a regular expression (Rust regex syntax). Default false.
    #[serde(default)]
    pub regex: Option<bool>,
    /// Ignore case (default false).
    #[serde(default)]
    pub case_insensitive: Option<bool>,
    /// Sub-directory or file relative to the workspace root to search in, or
    /// the absolute path of a dependency source. Default: the root.
    #[serde(default)]
    pub dir: Option<String>,
    /// Maximum number of matching lines (default 100).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Lines to show before and after each match, like grep -C (default 0,
    /// at most 20). Matches are then grouped by file.
    #[serde(default)]
    pub context: Option<usize>,
}

#[derive(Clone)]
pub struct AstLens {
    workspace: Arc<Workspace>,
    tool_router: ToolRouter<Self>,
    roots_sync: Arc<tokio::sync::Mutex<bool>>,
}

impl AstLens {
    /// Run `f` on the blocking pool, persist any new parse results, and
    /// flatten errors into tool error text.
    async fn run<F>(&self, f: F) -> Result<String, String>
    where
        F: FnOnce(&Workspace) -> Result<String> + Send + 'static,
    {
        let ws = Arc::clone(&self.workspace);
        let task = tokio::task::spawn_blocking(move || {
            let result = f(&ws);
            ws.cache.flush();
            tracing::debug!(stats = ?ws.cache.stats(), "tool call finished");
            result
        });
        match task.await {
            Ok(Ok(text)) => Ok(text),
            Ok(Err(err)) => Err(format!("{err:#}")),
            Err(join) => Err(format!("internal error: {join}")),
        }
    }

    #[allow(deprecated)]
    async fn sync_client_roots(&self, peer: &rmcp::Peer<rmcp::RoleServer>, force: bool) {
        if !self.workspace.allows_client_roots() {
            return;
        }
        let mut synced = self.roots_sync.lock().await;
        if *synced && !force {
            return;
        }
        let Some(info) = peer.peer_info() else {
            return;
        };
        *synced = true;
        if info.capabilities.roots.is_none()
            || info.protocol_version >= rmcp::model::ProtocolVersion::V_2026_07_28
        {
            return;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(2), peer.list_roots()).await {
            Ok(Ok(result)) => {
                for root in &result.roots {
                    if let Some(path) = file_uri_to_path(&root.uri)
                        && self.workspace.set_client_root(path).is_ok()
                    {
                        break;
                    }
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(%err, "failed to read MCP client roots");
            }
            Err(_) => {
                tracing::debug!("timed out waiting for MCP client roots/list");
            }
        }
    }
}

#[tool_router]
impl AstLens {
    pub fn new(workspace: Workspace) -> Self {
        AstLens {
            workspace: Arc::new(workspace),
            tool_router: Self::tool_router(),
            roots_sync: Arc::new(tokio::sync::Mutex::new(false)),
        }
    }

    #[tool(
        description = "Inventory only: list symbols defined in a file with signatures and line ranges. For code needed for an edit, prefer read_symbols or get_context rather than outline followed by reads.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_file_outline(
        &self,
        Parameters(p): Parameters<OutlineParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.outline(&p.path, p.max_depth)).await
    }

    #[tool(
        description = "Inventory only: search definitions by name across the workspace. Returns path:lines, kind, qualified name and signature. If you need bodies, get_context mode symbol searches and reads together.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn search_symbols(
        &self,
        Parameters(p): Parameters<SearchParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.search_checked(
                &p.query,
                p.dir.as_deref(),
                p.kind,
                p.limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
            )
        })
        .await
    }

    #[tool(
        description = "Map of unfamiliar architecture, not a prerequisite for targeted edits: symbols ranked by references between files, with signatures and line ranges, grouped by file, within a token budget. `focus` ranks around given files, directories or identifiers. `mode` defaults to ast; experimental hybrid requires an explicit Rust file or directory focus and only samples a ready, locally configured trusted LSP; it starts at most one bounded background warmup and returns AST immediately if unavailable.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn codebase_map(
        &self,
        Parameters(p): Parameters<CodebaseMapParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.codebase_map_mode(
                p.dir.as_deref(),
                p.max_tokens.unwrap_or(DEFAULT_MAP_TOKENS),
                p.focus.unwrap_or_default(),
                p.mode.unwrap_or_default(),
            )
        })
        .await
    }

    #[tool(
        description = "Return complete numbered source for one or more symbols in a file (1 MiB source limit). Pass name or names (up to 20). Batch known symbols across files with read_symbols. Reuse returned source for edits.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_symbol(
        &self,
        Parameters(p): Parameters<ReadSymbolParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            let single = p.name.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let has_multi = p
                .names
                .as_ref()
                .is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()));
            match (single, has_multi) {
                (Some(_), true) => bail!("pass `name` or `names`, not both"),
                (Some(name), false) => ws.read_symbol(&p.path, name),
                (None, true) => ws.read_symbols(&p.path, p.names.as_deref().unwrap_or(&[])),
                (None, false) => bail!("pass `name` or `names`"),
            }
        })
        .await
    }

    #[tool(
        description = "Locate and read relevant source in one call. Choose mode symbol for precise names (default), text for exact error strings/literals, regex for patterns, task for vague symptoms without precise clues. Group implementation and test clues with queries [{query,dir?,kind?,mode?}], narrow dir, max_tokens 2000–4000, limit 2–3. Reuse exact bodies/excerpts; edit when sufficient, or batch only missing definitions with read_symbols. 1–8 queries, default 3 candidates each (max 5). Invalid dir/kind/pattern statuses are per query; unauthorized scopes fail closed. Candidates are not semantic bindings; optional include_references adds syntax-only locators.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_context(
        &self,
        Parameters(p): Parameters<GetContextParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.get_context(&p)).await
    }

    #[tool(
        description = "Read exact numbered source for a batch of up to 20 symbols across files in one call. Pass items [{path,name,line?}] and a shared max_tokens budget (default 4000). Returns missing/ambiguous/budget statuses and complete bodies that fit. Prefer for known multi-file definitions. Start with max_tokens 2000–4000; reuse bodies and retrieve only missing evidence.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_symbols(
        &self,
        Parameters(p): Parameters<ReadSymbolsParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.read_symbols_batch(&p)).await
    }

    #[tool(
        description = "Replace a whole symbol; empty new_source deletes it. Covers the source read_symbol shows. Pass expected_source to reject stale replacements. Rejects new syntax errors only when the original parses cleanly; no type checking.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn replace_symbol(
        &self,
        Parameters(p): Parameters<ReplaceSymbolParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.replace_symbol_checked(
                &p.path,
                &p.name,
                p.line,
                &p.new_source,
                p.expected_source.as_deref(),
            )
        })
        .await
    }

    #[tool(
        description = "Replace or delete a range of lines in a file without reading it first. `expect` holds those lines as they are now, without line numbers; the write is refused if they no longer match. Rejects new syntax errors only when the original parses cleanly in a supported language; no type checking. Empty new_source deletes the lines.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn replace_lines(
        &self,
        Parameters(p): Parameters<ReplaceLinesParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.replace_lines(&p.path, p.start, p.end, &p.expect, &p.new_source))
            .await
    }

    #[tool(
        description = "Replace exact text in a file without reading it first, for changes that are not a whole definition: an import, a few lines, several spots in one file. Each edit's old_text must occur exactly once, whitespace included, in the file as the earlier edits left it. All edits apply or none. Rejects new syntax errors only when the original parses cleanly in a supported language; no type checking. Empty new_text deletes.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn replace_text(
        &self,
        Parameters(p): Parameters<ReplaceTextParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.replace_text(&p.path, &p.edits)).await
    }

    #[tool(
        description = "Fallback for a known line range outside a symbol, compiler-error location, or missing exact snippet. Numbered lines start..end, at most 400 lines and 1 MiB. For definitions prefer read_symbols; for search plus source use get_context. Avoid overlapping reads unless source changed.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_lines(
        &self,
        Parameters(p): Parameters<ReadLinesParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.read_lines(&p.path, p.start, p.end))
            .await
    }

    #[tool(
        description = "Insert a definition before/after a named symbol, or at file end without an anchor. Include indentation. Rejects new syntax errors only when the original parses cleanly in a supported language; no type checking.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn insert_symbol(
        &self,
        Parameters(p): Parameters<InsertSymbolParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            let anchor = match (p.after.as_deref(), p.before.as_deref()) {
                (Some(_), Some(_)) => bail!("pass `after` or `before`, not both"),
                (Some(a), None) => Some(Anchor::After(a)),
                (None, Some(b)) => Some(Anchor::Before(b)),
                (None, None) => None,
            };
            ws.insert_symbol(&p.path, &p.new_source, anchor, p.line)
        })
        .await
    }

    #[tool(
        description = "Read a file within a soft token estimate (roughly 4 bytes/token), eliding bodies then falling back to an outline or truncation. Requested keep bodies stay intact and may exceed the budget; overflow is reported.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_file_pruned(
        &self,
        Parameters(p): Parameters<ReadPrunedParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.read_pruned(&p.path, p.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS), p.keep)
        })
        .await
    }

    #[tool(
        description = "Experimental Rust definition lookup at an exact identifier position (line and column 1-based, UTF-8 byte columns by default). Requires explicitly trusted configured rust-analyzer and Cargo; returns structured JSON status and snapshot-bound source/target ranges. No name-only guessing or runtime dispatch claim.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_definition(
        &self,
        Parameters(p): Parameters<crate::lsp::rust::DefinitionParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.find_definition(&p)).await
    }

    #[tool(
        description = "Find where a symbol is used across the workspace: identifier tokens in the syntax tree, so mentions in comments and strings are skipped. Returns path:line:col, the line and the enclosing symbol.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_references(
        &self,
        Parameters(p): Parameters<FindReferencesParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.find_references(
                &p.name,
                p.dir.as_deref(),
                p.include_definitions.unwrap_or(false),
                p.limit.unwrap_or(DEFAULT_HIT_LIMIT),
            )
        })
        .await
    }

    #[tool(
        description = "Find syntactic callers and callees of a named callable in Rust, JavaScript, TypeScript/TSX or Go. Shows call-expression locations and possible definitions, not proven semantic bindings; ambiguous or dynamic dispatch stays uncertain. Scope, depth, files, edges and output are bounded.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn symbol_call_graph(
        &self,
        Parameters(p): Parameters<CallGraphParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.symbol_call_graph(
                &p.path,
                p.dir.as_deref(),
                &GraphOptions {
                    name: &p.name,
                    line: p.line,
                    start_byte: p.start_byte,
                    fingerprint: p.fingerprint.as_deref(),
                    depth: p.depth.unwrap_or(1),
                    limit: p.limit.unwrap_or(50),
                    max_tokens: p.max_tokens.unwrap_or(DEFAULT_MAP_TOKENS),
                    max_files: p.max_files.unwrap_or(500),
                },
            )
        })
        .await
    }

    #[tool(
        description = "Fallback for raw literal/regex matches when get_context is unsuitable, or when only match locations are needed. Respects .gitignore, skips hidden files unless dir names one. Returns path:line and enclosing symbol; context adds surrounding lines. Prefer get_context text/regex if you need source to edit.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn search_text(
        &self,
        Parameters(p): Parameters<SearchTextParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.search_text_around(
                &p.pattern,
                p.regex.unwrap_or(false),
                p.case_insensitive.unwrap_or(false),
                p.dir.as_deref(),
                p.limit.unwrap_or(DEFAULT_HIT_LIMIT),
                p.context.unwrap_or(0),
            )
        })
        .await
    }

    #[tool(
        description = "List files in the workspace, respecting .gitignore.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_files(
        &self,
        Parameters(p): Parameters<ListFilesParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.list_files(p.dir.as_deref(), p.limit.unwrap_or(DEFAULT_LIST_LIMIT)))
            .await
    }

    #[tool(
        description = "List the functions, classes, ... added, modified or removed by uncommitted changes (or since `base`, e.g. a branch), per file, instead of reading the raw diff. Untracked files count as added.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn changed_symbols(
        &self,
        Parameters(p): Parameters<ChangedSymbolsParams>,
    ) -> Result<String, String> {
        self.run(move |ws| {
            ws.changed_symbols_in(
                p.base.as_deref().unwrap_or("HEAD"),
                p.staged.unwrap_or(false),
                p.dir.as_deref(),
            )
        })
        .await
    }

    #[tool(
        description = "Show git working-tree status (modified, staged, untracked files).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn git_status(
        &self,
        Parameters(p): Parameters<GitStatusParams>,
    ) -> Result<String, String> {
        self.run(move |ws| ws.git_status_in(p.dir.as_deref())).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AstLens {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        self.sync_client_roots(&context.peer, false).await;
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn on_initialized(&self, context: rmcp::service::NotificationContext<rmcp::RoleServer>) {
        tracing::info!("client initialized");
        self.sync_client_roots(&context.peer, false).await;
    }

    async fn on_roots_list_changed(
        &self,
        context: rmcp::service::NotificationContext<rmcp::RoleServer>,
    ) {
        self.sync_client_roots(&context.peer, true).await;
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Task-first code navigation. For coding tasks, retrieve enough exact source to edit, not an inventory of everything. Known path/name pairs: batch read_symbols (read_symbol for one). Precise name, error string or pattern: get_context symbol/text/regex searches and reads together. Vague symptom without precise clues: get_context task. Group related implementation and test clues; narrow dir, start with max_tokens 2000–4000 and limit 2–3. \
                 After 2–3 retrieval calls, reassess: if evidence is sufficient, make the change and test it; otherwise identify the specific missing fact and batch a focused follow-up. This is a checkpoint, not a cap. Reuse exact returned bodies/excerpts; reread only changed source or a specific missing span. Avoid search_text/read_lines loops: use these for raw matches or known missing ranges only. \
                 Use codebase_map only for unfamiliar architecture, get_file_outline/search_symbols for inventory, read_file_pruned for a large file. find_definition offers experimental exact-position Rust definitions with configured trust; find_references reports symbol uses. \
                 Replace a whole definition with replace_symbol (expected_source rejects stale edits), add one with insert_symbol, or use replace_text/replace_lines with exact existing source. Never guess from partial or ambiguous results. changed_symbols summarizes git diffs. Read tools also open permitted absolute dependency paths (package caches, toolchain sources, system headers).",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn workspace_root_revision_rejects_aba() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let ws = Workspace::new(first.path()).unwrap();
        let original = ws.root_state();
        ws.set_client_root(second.path()).unwrap();
        ws.set_client_root(first.path()).unwrap();
        let current = ws.root_state();
        assert_eq!(current.path, original.path);
        assert_ne!(current.revision, original.revision);
    }

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub struct Cfg;\n\nimpl Cfg {\n    pub fn load() -> Self {\n        Cfg\n    }\n}\n",
        )
        .unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn symbol_precondition_rejects_stale_source() {
        let (dir, ws) = workspace();
        let path = dir.path().join("stale.rs");
        fs::write(&path, "fn value() { let external = 1; }\n").unwrap();
        let err = ws
            .replace_symbol_checked(
                "stale.rs",
                "value",
                None,
                "fn value() {}",
                Some("fn value() { let old = 1; }"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("symbol changed since it was read"));
        assert!(fs::read_to_string(&path).unwrap().contains("external"));
        ws.replace_symbol_checked(
            "stale.rs",
            "value",
            None,
            "fn value() {}",
            Some("fn value() { let external = 1; }"),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "fn value() {}\n");
    }

    #[test]
    fn lua_symbol_edits_preserve_comments_crlf_and_reject_stale_or_invalid_source() {
        let (dir, ws) = workspace();
        let path = dir.path().join("module.lua");
        let original = "--[=[\r\nTài liệu của hàm.\r\n]=]\r\nlocal function value()\r\n    return 1\r\nend\r\n\r\nfunction untouched()\r\n    return 9\r\nend\r\n";
        fs::write(&path, original).unwrap();
        let read = ws.read_symbol("module.lua", "value").unwrap();
        assert!(read.contains("Tài liệu của hàm."), "{read}");
        assert!(!read.contains("function untouched"), "{read}");

        let stale = ws.replace_symbol_checked(
            "module.lua",
            "value",
            None,
            "local function value()\n    return 2\nend",
            Some("local function value()\n    return 0\nend"),
        );
        assert!(stale.unwrap_err().to_string().contains("symbol changed"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let invalid = ws
            .replace_symbol("module.lua", "value", None, "local function value(")
            .unwrap_err();
        assert!(invalid.to_string().contains("syntax errors"), "{invalid}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        ws.replace_symbol(
            "module.lua",
            "value",
            None,
            "--[=[\nTài liệu của hàm.\n]=]\nlocal function value()\n    return 2\nend",
        )
        .unwrap();
        let edited = fs::read_to_string(&path).unwrap();
        assert_eq!(edited, original.replace("return 1", "return 2"));
        assert!(
            ws.read_symbol("module.lua", "value")
                .unwrap()
                .contains("return 2")
        );
    }

    #[test]
    fn php_symbol_edits_keep_attributes_comments_and_mixed_html() {
        let (dir, ws) = workspace();
        let path = dir.path().join("page.php");
        let old_symbol =
            "/** Tài liệu. */\r\n#[Example]\r\nfunction answer(): int {\r\n    return 1;\r\n}";
        let original =
            format!("<h1>Trang</h1>\r\n<?php\r\n{old_symbol}\r\n?>\r\n<footer>Cuối</footer>\r\n");
        fs::write(&path, &original).unwrap();
        let read = ws.read_symbol("page.php", "answer").unwrap();
        assert!(read.contains("/** Tài liệu. */"), "{read}");
        assert!(read.contains("#[Example]"), "{read}");
        assert!(!read.contains("<footer>"), "{read}");

        let replacement =
            "/** Tài liệu. */\n#[Example]\nfunction answer(): int {\n    return 2;\n}";
        let stale = ws
            .replace_symbol_checked(
                "page.php",
                "answer",
                None,
                replacement,
                Some("function answer(): int { return 0; }"),
            )
            .unwrap_err();
        assert!(stale.to_string().contains("symbol changed"), "{stale}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let invalid = ws
            .replace_symbol("page.php", "answer", None, "function answer( {")
            .unwrap_err();
        assert!(invalid.to_string().contains("syntax errors"), "{invalid}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        ws.replace_symbol_checked("page.php", "answer", None, replacement, Some(old_symbol))
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original.replace("return 1;", "return 2;")
        );
        assert!(
            ws.read_symbol("page.php", "answer")
                .unwrap()
                .contains("return 2;")
        );
    }

    #[test]
    fn kotlin_symbol_edits_preserve_annotations_comments_crlf_and_invalidate_cache() {
        for filename in ["Main.kt", "main.kts"] {
            let (dir, ws) = workspace();
            let path = dir.path().join(filename);
            let old_symbol = "/** Tài liệu. */\r\n@Suppress(\"unused\")\r\nfun answer(): Int {\r\n    return 1\r\n}";
            let original = format!("{old_symbol}\r\n\r\nfun untouched(): Int = 9\r\n");
            fs::write(&path, &original).unwrap();
            let read = ws.read_symbol(filename, "answer").unwrap();
            assert!(read.contains("/** Tài liệu. */"), "{read}");
            assert!(read.contains("@Suppress(\"unused\")"), "{read}");
            assert!(!read.contains("fun untouched"), "{read}");
            assert!(ws.outline(filename, None).unwrap().contains("answer"));

            let replacement =
                "/** Tài liệu. */\n@Suppress(\"unused\")\nfun updated(): Int {\n    return 2\n}";
            let stale = ws
                .replace_symbol_checked(
                    filename,
                    "answer",
                    None,
                    replacement,
                    Some("fun answer(): Int = 0"),
                )
                .unwrap_err();
            assert!(stale.to_string().contains("symbol changed"), "{stale}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original);

            let invalid = ws
                .replace_symbol(filename, "answer", None, "fun answer( {")
                .unwrap_err();
            assert!(invalid.to_string().contains("syntax errors"), "{invalid}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original);

            ws.replace_symbol_checked(filename, "answer", None, replacement, Some(old_symbol))
                .unwrap();
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                original
                    .replace("fun answer", "fun updated")
                    .replace("return 1", "return 2")
            );
            let outline = ws.outline(filename, None).unwrap();
            assert!(outline.contains("updated"), "{outline}");
            assert!(!outline.contains("answer"), "{outline}");
            let updated = ws.read_symbol(filename, "updated").unwrap();
            assert!(updated.contains("return 2"), "{updated}");
            assert!(ws.read_symbol(filename, "answer").is_err());
        }
    }

    #[test]
    fn swift_symbol_edits_preserve_attributes_comments_crlf_and_invalidate_cache() {
        let (dir, ws) = workspace();
        let filename = "main.swift";
        let path = dir.path().join(filename);
        let old_symbol =
            "/// Tài liệu.\r\n@discardableResult\r\nfunc answer() -> Int {\r\n    return 1\r\n}";
        let original = format!("{old_symbol}\r\n\r\nfunc untouched() -> Int {{ return 9 }}\r\n");
        fs::write(&path, &original).unwrap();
        let read = ws.read_symbol(filename, "answer").unwrap();
        assert!(read.contains("/// Tài liệu."), "{read}");
        assert!(read.contains("@discardableResult"), "{read}");
        assert!(!read.contains("func untouched"), "{read}");
        assert!(ws.outline(filename, None).unwrap().contains("answer"));

        let replacement =
            "/// Tài liệu.\n@discardableResult\nfunc updated() -> Int {\n    return 2\n}";
        let stale = ws
            .replace_symbol_checked(
                filename,
                "answer",
                None,
                replacement,
                Some("func answer() -> Int { return 0 }"),
            )
            .unwrap_err();
        assert!(stale.to_string().contains("symbol changed"), "{stale}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let invalid = ws
            .replace_symbol(filename, "answer", None, "func answer( {")
            .unwrap_err();
        assert!(invalid.to_string().contains("syntax errors"), "{invalid}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        ws.replace_symbol_checked(filename, "answer", None, replacement, Some(old_symbol))
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original
                .replace("func answer", "func updated")
                .replace("return 1", "return 2")
        );
        let outline = ws.outline(filename, None).unwrap();
        assert!(outline.contains("updated"), "{outline}");
        assert!(!outline.contains("answer"), "{outline}");
        let updated = ws.read_symbol(filename, "updated").unwrap();
        assert!(updated.contains("return 2"), "{updated}");
        assert!(ws.read_symbol(filename, "answer").is_err());
    }

    #[test]
    fn dart_symbol_edits_preserve_annotations_comments_crlf_and_invalidate_cache() {
        let (dir, ws) = workspace();
        let filename = "main.dart";
        let path = dir.path().join(filename);
        let old_symbol = "/// Tài liệu.\r\n@deprecated\r\nint answer() {\r\n  return 1;\r\n}";
        let original = format!("{old_symbol}\r\n\r\nint untouched() {{ return 9; }}\r\n");
        fs::write(&path, &original).unwrap();
        let read = ws.read_symbol(filename, "answer").unwrap();
        assert!(read.contains("/// Tài liệu."), "{read}");
        assert!(read.contains("@deprecated"), "{read}");
        assert!(!read.contains("int untouched"), "{read}");
        assert!(ws.outline(filename, None).unwrap().contains("answer"));

        let replacement = "/// Tài liệu.\n@deprecated\nint updated() {\n  return 2;\n}";
        let stale = ws
            .replace_symbol_checked(
                filename,
                "answer",
                None,
                replacement,
                Some("int answer() { return 0; }"),
            )
            .unwrap_err();
        assert!(stale.to_string().contains("symbol changed"), "{stale}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let invalid = ws
            .replace_symbol(filename, "answer", None, "int answer( {")
            .unwrap_err();
        assert!(invalid.to_string().contains("syntax errors"), "{invalid}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        ws.replace_symbol_checked(filename, "answer", None, replacement, Some(old_symbol))
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original
                .replace("int answer", "int updated")
                .replace("return 1", "return 2")
        );
        let outline = ws.outline(filename, None).unwrap();
        assert!(outline.contains("updated"), "{outline}");
        assert!(!outline.contains("answer"), "{outline}");
        let updated = ws.read_symbol(filename, "updated").unwrap();
        assert!(updated.contains("@deprecated"), "{updated}");
        assert!(updated.contains("return 2;"), "{updated}");
        assert!(ws.read_symbol(filename, "answer").is_err());
    }

    #[test]
    fn pruned_read_reports_keep_overflow() {
        let (dir, ws) = workspace();
        fs::write(
            dir.path().join("keep.rs"),
            "fn keep_me() { let value = 42; }\n",
        )
        .unwrap();
        let output = ws
            .read_pruned("keep.rs", 1, vec!["keep_me".to_string()])
            .unwrap();
        assert!(output.contains("soft budget exceeded"));
        assert!(output.contains("let value = 42;"));
    }

    #[test]
    fn references_report_unreadable_files_with_and_without_hits() {
        let (dir, ws) = workspace();
        fs::write(dir.path().join("valid.rs"), "fn target() {}\n").unwrap();
        fs::write(dir.path().join("invalid.rs"), [0xff, 0xfe]).unwrap();
        for name in ["target", "absent"] {
            let output = ws.find_references(name, None, true, 100).unwrap();
            assert!(
                output.contains("reference search incomplete: 1 files"),
                "{output}"
            );
        }
    }

    #[test]
    fn exact_reads_refuse_oversized_source_without_truncation() {
        let (dir, ws) = workspace();
        let source = format!(
            "fn huge() {{ /* {} */ }}\n",
            "x".repeat(MAX_EXACT_READ_BYTES)
        );
        fs::write(dir.path().join("huge.rs"), source).unwrap();
        assert!(
            ws.read_symbol("huge.rs", "huge")
                .unwrap_err()
                .to_string()
                .contains("1 MiB")
        );
        assert!(
            ws.read_lines("huge.rs", 1, Some(1))
                .unwrap_err()
                .to_string()
                .contains("1 MiB")
        );
    }

    #[test]
    fn outline_lists_symbols() {
        let (_dir, ws) = workspace();
        let out = ws.outline("src/lib.rs", None).unwrap();
        assert!(out.starts_with("src/lib.rs (rust, 7 lines, 3 symbols)"));
        assert!(out.contains("  pub fn load() -> Self [method] L4-6"));
    }

    #[test]
    fn read_symbol_returns_numbered_source() {
        let (_dir, ws) = workspace();
        let out = ws.read_symbol("src/lib.rs", "Cfg::load").unwrap();
        assert!(out.contains("4\t    pub fn load() -> Self {"));
        assert!(out.contains("6\t    }"));
        let err = ws.read_symbol("src/lib.rs", "nope").unwrap_err();
        assert!(err.to_string().contains("available: Cfg"));
    }

    #[test]
    fn read_symbols_reads_multiple_definitions_and_deduplicates_spans() {
        let (dir, ws) = workspace();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub struct Cfg;\n\nimpl Cfg {\n    pub fn load() -> Self {\n        Cfg\n    }\n    pub fn save(&self) {}\n}\n\npub fn helper() {}\n",
        )
        .unwrap();

        let out = ws
            .read_symbols("src/lib.rs", &["Cfg::load", "load", "helper"])
            .unwrap();
        assert_eq!(
            out.matches("// src/lib.rs:4-6 [method] Cfg::load").count(),
            1
        );
        assert!(out.contains("10\tpub fn helper() {}"));

        let partial = ws
            .read_symbols("src/lib.rs", &["Cfg::save", "missing_sym"])
            .unwrap();
        assert!(partial.contains("7\t    pub fn save(&self) {}"));
        assert!(partial.contains("// symbol \"missing_sym\" not found in src/lib.rs"));

        let all_missing = ws
            .read_symbols("src/lib.rs", &["nope1", "nope2"])
            .unwrap_err()
            .to_string();
        assert!(all_missing.contains("symbols [\"nope1\", \"nope2\"] not found"));

        let empty_err = ws.read_symbols("src/lib.rs", &["", "  "]).unwrap_err();
        assert!(empty_err.to_string().contains("pass `name` or `names`"));

        let too_many: Vec<String> = (0..=MAX_READ_SYMBOLS).map(|i| format!("s{i}")).collect();
        let cap_err = ws.read_symbols("src/lib.rs", &too_many).unwrap_err();
        assert!(cap_err.to_string().contains("too many symbols requested"));
    }

    #[test]
    fn search_and_list() {
        let (_dir, ws) = workspace();
        let out = ws.search("load", None, 10);
        assert!(out.starts_with("src/lib.rs:4-6 [method] Cfg::load"));
        assert_eq!(ws.list_files(None, 10).unwrap(), "src/lib.rs\n");
    }

    #[test]
    fn pruned_read_reports_strategy() {
        let (_dir, ws) = workspace();
        let out = ws.read_pruned("src/lib.rs", 1000, vec![]).unwrap();
        assert!(out.starts_with("// src/lib.rs | strategy=full |"));
    }

    #[test]
    fn find_references_reports_uses() {
        let (dir, ws) = workspace();
        fs::write(
            dir.path().join("src/main.rs"),
            "fn main() {\n    Cfg::load();\n}\n",
        )
        .unwrap();
        let out = ws.find_references("Cfg::load", None, false, 10).unwrap();
        assert_eq!(out, "src/main.rs:2:10: Cfg::load();  [in main]\n");
        let out = ws.find_references("load", Some("src"), true, 1).unwrap();
        assert!(
            out.starts_with("src/lib.rs:4:12: pub fn load() -> Self {  [definition]  [in Cfg]\n")
        );
        assert!(out.ends_with("… 1 more references\n"));
        assert!(
            ws.find_references("nope", None, false, 10)
                .unwrap()
                .starts_with("no references")
        );
    }

    #[test]
    fn search_text_matches_line_ends_of_crlf_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.py"), "x = bar\r\ny = 1\r\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let out = ws.search_text("bar$", true, false, None, 10).unwrap();
        assert_eq!(out, "a.py:1: x = bar  [in x]\n");
        let out = ws.search_text("^y", true, false, None, 10).unwrap();
        assert_eq!(out, "a.py:2: y = 1  [in y]\n");
    }

    #[test]
    fn text_searches_large_files_and_reports_unread_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".github")).unwrap();
        fs::write(dir.path().join(".github/h.py"), "def needle(): pass\n").unwrap();
        fs::write(dir.path().join("l.py"), b"# caf\xe9 needle\n").unwrap();
        let big = format!("# needle\n{}", "x".repeat(2 * 1024 * 1024 + 1));
        fs::write(dir.path().join("big.py"), big).unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        let out = ws.search_text("needle", false, false, None, 10).unwrap();
        assert!(out.contains("big.py:1: # needle"), "{out}");
        assert!(out.contains("skipped 1 not UTF-8 files"), "{out}");
        assert!(!out.contains("over 2 MB"), "{out}");
        let out = ws.search("needle", None, 10);
        assert!(out.contains("not searched: hidden files"), "{out}");
        let out = ws.find_references("needle", None, false, 10).unwrap();
        assert!(out.contains("not searched: hidden files"), "{out}");

        let out = ws
            .search_text("needle", false, false, Some(".github"), 10)
            .unwrap();
        assert!(out.starts_with(".github/h.py:1:"), "{out}");
    }

    #[test]
    fn text_search_reports_files_above_the_memory_bound() {
        let dir = tempfile::tempdir().unwrap();
        let file = fs::File::create(dir.path().join("huge.txt")).unwrap();
        file.set_len(32 * 1024 * 1024 + 1).unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let out = ws.search_text("needle", false, false, None, 10).unwrap();
        assert!(out.starts_with("no matches"), "{out}");
        assert!(out.contains("skipped 1 files over 32 MiB"), "{out}");
    }

    #[test]
    fn search_text_limit_counts_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.py"), "hit\nhit\nhit\n").unwrap();
        fs::write(dir.path().join("b.py"), "hit\nhit\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        assert_eq!(
            ws.search_text("hit", false, false, None, 4).unwrap(),
            "a.py:1: hit\na.py:2: hit\na.py:3: hit\nb.py:1: hit\n… 1 more matching lines\n"
        );
        assert_eq!(
            ws.search_text("hit", false, false, None, 0).unwrap(),
            "… 5 more matching lines\n"
        );
    }

    #[test]
    fn search_text_shows_context_around_matches() {
        let dir = tempfile::tempdir().unwrap();
        let src = "fn a() {\n    hit();\n    x();\n    hit();\n}\n\n\n\nfn b() {\n    hit();\n}\n";
        fs::write(dir.path().join("a.rs"), src).unwrap();
        fs::write(dir.path().join("b.py"), "hit = 1\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let out = ws
            .search_text_around("hit", false, false, None, 10, 1)
            .unwrap();
        assert_eq!(
            out,
            "a.rs\n\
             1- fn a() {\n\
             2:     hit();  [in a]\n\
             3-     x();\n\
             4:     hit();  [in a]\n\
             5- }\n\
             --\n\
             9- fn b() {\n\
             10:     hit();  [in b]\n\
             11- }\n\
             b.py\n\
             1: hit = 1  [in hit]\n"
        );
        // Capped, and none asked for keeps the one-line format.
        let out = ws
            .search_text_around("fn b", false, false, Some("a.rs"), 10, 1000)
            .unwrap();
        assert!(out.starts_with("a.rs\n1- fn a() {\n"), "{out}");
        assert!(out.ends_with("11- }\n"), "{out}");
        let out = ws
            .search_text_around("fn b", false, false, Some("a.rs"), 10, 0)
            .unwrap();
        assert_eq!(out, "a.rs:9: fn b() {  [in b]\n");
    }

    #[test]
    fn searches_under_a_subdirectory_keep_cache_hits() {
        let (dir, ws) = workspace();
        fs::write(dir.path().join("src/a.rs"), "fn run() {\n    load\n}\n").unwrap();
        for sub in [None, Some("src"), Some("src/")] {
            let out = ws.search_text("load", false, false, sub, 10).unwrap();
            assert_eq!(
                out.lines().find(|l| l.starts_with("src/a.rs")),
                Some("src/a.rs:2: load  [in run]"),
                "dir = {sub:?}"
            );
            let out = ws.find_references("load", sub, false, 10).unwrap();
            assert_eq!(out, "src/a.rs:2:5: load  [in run]\n", "dir = {sub:?}");
            assert!(ws.list_files(sub, 10).unwrap().starts_with("src/a.rs\n"));
        }
        // Every path went through the cache that holds them.
        assert_eq!(ws.cache.stats().parses, 2);
    }

    #[test]
    fn a_subdirectory_search_reports_paths_relative_to_the_root() {
        let (dir, ws) = workspace();
        fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        fs::write(
            dir.path().join("src/deep/a.rs"),
            "fn run() {\n    load;\n}\n",
        )
        .unwrap();
        // Nested, and written both ways a client may spell it.
        for sub in ["src/deep", "src/deep/", "./src/deep"] {
            let text = ws.search_text("load", false, false, Some(sub), 10).unwrap();
            assert_eq!(text, "src/deep/a.rs:2: load;  [in run]\n", "dir = {sub}");
            let refs = ws.find_references("load", Some(sub), false, 10).unwrap();
            assert_eq!(refs, "src/deep/a.rs:2:5: load;  [in run]\n", "dir = {sub}");
            let listed = ws.list_files(Some(sub), 10).unwrap();
            assert_eq!(listed, "src/deep/a.rs\n", "dir = {sub}");
        }
        // Parsed once: neither search re-reads or re-parses it.
        assert_eq!(ws.cache.stats().parses, 1);
    }

    #[test]
    fn a_file_can_be_searched_as_dir() {
        let (dir, ws) = workspace();
        fs::write(dir.path().join("src/a.rs"), "fn run() {\n    load;\n}\n").unwrap();
        fs::write(dir.path().join(".hidden.rs"), "fn h() { load; }\n").unwrap();
        for sub in ["src/a.rs", "./src/a.rs"] {
            let text = ws.search_text("load", false, false, Some(sub), 10).unwrap();
            assert_eq!(text, "src/a.rs:2: load;  [in run]\n", "dir = {sub}");
            let refs = ws.find_references("load", Some(sub), false, 10).unwrap();
            assert_eq!(refs, "src/a.rs:2:5: load;  [in run]\n", "dir = {sub}");
            assert_eq!(ws.list_files(Some(sub), 10).unwrap(), "src/a.rs\n");
        }
        // Named on its own, a hidden file is searched.
        let text = ws
            .search_text("load", false, false, Some(".hidden.rs"), 10)
            .unwrap();
        assert_eq!(text, ".hidden.rs:1: fn h() { load; }  [in h]\n");
        let err = ws
            .search_text("load", false, false, Some("src/nope.rs"), 10)
            .unwrap_err();
        assert!(err.to_string().contains("src/nope.rs"), "{err}");
    }

    #[test]
    fn search_text_literal_and_regex() {
        let (_dir, ws) = workspace();
        let out = ws.search_text("Cfg", false, false, None, 10).unwrap();
        assert!(out.contains("src/lib.rs:5: Cfg  [in Cfg::load]\n"));
        let out = ws.search_text(r"fn \w+\(", true, false, None, 10).unwrap();
        assert_eq!(
            out,
            "src/lib.rs:4: pub fn load() -> Self {  [in Cfg::load]\n"
        );
        let out = ws.search_text("CFG;", false, true, None, 10).unwrap();
        assert_eq!(out, "src/lib.rs:1: pub struct Cfg;  [in Cfg]\n");
        assert!(ws.search_text("(", true, false, None, 10).is_err());
        assert!(ws.search_text("(", false, false, Some("nope"), 10).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn edit_lock_uses_canonical_path_for_symlink_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit.rs");
        let alias = dir.path().join("alias.rs");
        std::fs::write(&path, "").unwrap();
        std::os::unix::fs::symlink("edit.rs", &alias).unwrap();
        assert!(Arc::ptr_eq(
            &edit_lock(&path.canonicalize().unwrap()),
            &edit_lock(&alias.canonicalize().unwrap()),
        ));
    }

    #[test]
    fn write_checked_refuses_external_changes_after_read() {
        let (dir, ws) = workspace();
        let path = dir.path().join("changed.rs");
        let original = "fn before() {}\n";
        std::fs::write(&path, original).unwrap();
        let (source, parsed) = ws.read_fresh(&path).unwrap();
        std::fs::write(&path, "fn external() {}\n").unwrap();

        let err = ws
            .write_checked(&path, &source, parsed.as_ref(), "fn after() {}\n", || {
                "the test edit".to_string()
            })
            .unwrap_err();
        assert!(err.to_string().contains("changed since the edit began"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "fn external() {}\n");
    }

    #[test]
    fn concurrent_edits_share_a_canonical_path_lock_across_workspaces() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit.rs");
        std::fs::write(&path, "fn first() {}\nfn second() {}\nfn third() {}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("edit.rs", dir.path().join("alias.rs")).unwrap();
        let path = path.canonicalize().unwrap();
        let lock = edit_lock(&path);
        let guard = lock.lock().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            for i in 0..4 {
                let ws = Workspace::new(dir.path()).unwrap();
                let started_tx = started_tx.clone();
                let done_tx = done_tx.clone();
                scope.spawn(move || {
                    #[cfg(unix)]
                    let rel = if i % 2 == 0 { "alias.rs" } else { "edit.rs" };
                    #[cfg(not(unix))]
                    let rel = "edit.rs";
                    started_tx.send(()).unwrap();
                    let result = match i {
                        0 => ws.replace_symbol(rel, "first", None, "fn first() { let a = 1; }"),
                        1 => ws.replace_lines(
                            rel,
                            2,
                            2,
                            "fn second() {}",
                            "fn second() { let b = 2; }",
                        ),
                        2 => ws.replace_text(
                            rel,
                            &[text_edit("fn third() {}", "fn third() { let c = 3; }")],
                        ),
                        _ => ws.insert_symbol(rel, "fn fourth() {}", None, None),
                    };
                    done_tx.send(result).unwrap();
                });
            }
            for _ in 0..4 {
                started_rx.recv().unwrap();
            }
            // Every API must wait before reading, even from another workspace
            // or through a symlink. No edit may overwrite another completed edit.
            assert!(matches!(
                done_rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            drop(guard);
            for _ in 0..4 {
                done_rx.recv().unwrap().unwrap();
            }
        });
        let source = std::fs::read_to_string(path).unwrap();
        for expected in ["let a = 1;", "let b = 2;", "let c = 3;", "fn fourth() {}"] {
            assert!(source.contains(expected), "missing {expected}: {source}");
        }
    }

    #[test]
    fn replace_symbol_rewrites_one_definition() {
        let (dir, ws) = workspace();
        let file = dir.path().join("src/lib.rs");
        // Warm the cache so the rewrite must invalidate it.
        ws.outline("src/lib.rs", None).unwrap();
        let out = ws
            .replace_symbol(
                "src/lib.rs",
                "Cfg::load",
                None,
                "    pub fn load() -> Self {\n        let c = Cfg;\n        c\n    }\n",
            )
            .unwrap();
        assert_eq!(
            out,
            "replaced Cfg::load [method] in src/lib.rs: lines 4-6 are now 4 lines starting at line 4\n"
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "pub struct Cfg;\n\nimpl Cfg {\n    pub fn load() -> Self {\n        let c = Cfg;\n        c\n    }\n}\n"
        );
        assert!(ws.outline("src/lib.rs", None).unwrap().contains("L4-7"));

        let err = ws
            .replace_symbol("src/lib.rs", "load", None, "    pub fn load( {\n")
            .unwrap_err();
        assert!(err.to_string().contains("syntax errors"), "{err}");
        let err = ws
            .replace_symbol("src/lib.rs", "load", Some(1), "")
            .unwrap_err();
        assert!(err.to_string().contains("starting at line 1"), "{err}");

        ws.replace_symbol("src/lib.rs", "load", None, "").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "pub struct Cfg;\n\nimpl Cfg {\n}\n"
        );
    }

    #[test]
    fn grouped_members_never_silently_delete_siblings() {
        let (dir, ws) = workspace();
        for (file, source, edits) in [
            (
                "group.php",
                "<?php class C { public int $x = 1, $y = 2; const A = 1, B = 2; }",
                vec![
                    ("C::x", "$x = 1", "$x = 3"),
                    ("C::y", "$y = 2", "$y = 4"),
                    ("C::A", "A = 1", "A = 3"),
                    ("C::B", "B = 2", "B = 4"),
                ],
            ),
            (
                "group.swift",
                "class C { var x = 1, y = 2\n}",
                vec![("C::x", "x = 1", "x = 3"), ("C::y", "y = 2", "y = 4")],
            ),
        ] {
            let path = dir.path().join(file);
            for (name, before, replacement) in edits {
                fs::write(&path, source).unwrap();
                ws.replace_symbol(file, name, None, replacement).unwrap();
                let updated = fs::read_to_string(&path).unwrap();
                assert_eq!(updated, source.replacen(before, replacement, 1));
                fs::write(&path, source).unwrap();
                let error = ws.replace_symbol(file, name, None, "").unwrap_err();
                assert!(error.to_string().contains("syntax errors"), "{error}");
                assert_eq!(fs::read_to_string(&path).unwrap(), source);
            }
        }
    }

    #[test]
    fn replace_lines_deletes_a_stray_brace() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("C0143p.java");
        // The shape a decompiler leaves behind: one closing brace too many
        // before `} catch`, which breaks the whole file below it.
        fs::write(
            &file,
            "class C {\n    void m() {\n        try {\n            run();\n        }\n        }\n        } catch (Exception e) {\n    }\n}\n",
        )
        .unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        let out = ws
            .replace_lines("C0143p.java", 6, 6, "        }", "")
            .unwrap();
        assert_eq!(out, "C0143p.java: deleted lines 6-6; 8 lines left\n");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "class C {\n    void m() {\n        try {\n            run();\n        }\n        } catch (Exception e) {\n    }\n}\n"
        );
    }

    #[test]
    fn replace_lines_handles_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        fs::write(&file, "fn a() {}\n\n\nfn b() {}\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        // A blank line is expected as "", just as it is written.
        ws.replace_lines("a.rs", 2, 2, "", "").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() {}\n\nfn b() {}\n"
        );
        // A range ending in a blank line, with and without the final break.
        ws.replace_lines("a.rs", 1, 2, "fn a() {}\n", "fn a() {}\n\n\n")
            .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() {}\n\n\nfn b() {}\n",
            "trailing blank lines of new_source are kept"
        );
        assert!(ws.replace_lines("a.rs", 1, 2, "fn a() {}", "x").is_err());
        // "\n" is one blank line, not a deletion.
        let out = ws.replace_lines("a.rs", 2, 3, "\n", "\n").unwrap();
        assert_eq!(out, "a.rs: lines 2-3 are now 1 line\n");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() {}\n\nfn b() {}\n"
        );
    }

    #[test]
    fn replace_lines_swaps_a_range_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.py");
        fs::write(&file, "def a():\n    pass\n\n\ndef b():\n    pass\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        let out = ws
            .replace_lines("a.py", 2, 3, "    pass\n\n", "    return 1\n")
            .unwrap();
        assert_eq!(out, "a.py: lines 2-3 are now 1 line\n");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "def a():\n    return 1\n\ndef b():\n    pass\n"
        );
    }

    #[test]
    fn replace_lines_refuses_a_stale_expect() {
        let (dir, ws) = workspace();
        let file = dir.path().join("src/lib.rs");
        let before = fs::read_to_string(&file).unwrap();

        let err = ws
            .replace_lines("src/lib.rs", 2, 2, "    Cfg", "")
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("lines 2-2 are not what `expect` says"),
            "{msg}"
        );
        // The real lines come back, numbered, so the next call can use them.
        assert!(msg.contains("\n2\t"), "{msg}");
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn replace_lines_refuses_new_syntax_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        fs::write(&file, "fn a() {}\nfn b() {}\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        let err = ws
            .replace_lines("a.rs", 1, 1, "fn a() {}", "fn a( {")
            .unwrap_err();
        assert!(err.to_string().contains("syntax errors"), "{err}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "fn a() {}\nfn b() {}\n");
    }

    #[test]
    fn syntax_errors_say_where_the_first_one_is() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {}\n\nfn b() {}\n").unwrap();
        fs::write(dir.path().join("b.py"), "x = 1\ny = 2\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        let err = ws
            .replace_lines("a.rs", 3, 3, "fn b() {}", "fn b() { let x = 1 }")
            .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("the first at line 3 (missing `;`): fn b() { let x = 1 }"),
            "{err}"
        );
        let err = ws
            .replace_lines("a.rs", 3, 3, "fn b() {}", "fn b() { let x = 1;")
            .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("the first at line 3: fn b() { let x = 1;"),
            "{err}"
        );
        let err = ws
            .replace_lines("b.py", 2, 2, "y = 2", "y = = 2")
            .unwrap_err();
        assert!(
            err.to_string().ends_with("the first at line 2: y = = 2"),
            "{err}"
        );
    }

    #[test]
    fn files_in_no_supported_language_are_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("run.sh");
        fs::write(&file, "echo a\necho b\n").unwrap();
        fs::write(dir.path().join("big.txt"), "word\n".repeat(400)).unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        let out = ws.read_pruned("run.sh", 100, Vec::new()).unwrap();
        assert!(out.starts_with("// run.sh | strategy=full |"), "{out}");
        assert!(out.ends_with("\necho a\necho b\n"), "{out}");
        let out = ws.read_pruned("big.txt", 50, Vec::new()).unwrap();
        assert!(
            out.starts_with("// big.txt | strategy=truncated |"),
            "{out}"
        );
        assert!(out.len() < 400, "{out}");

        // Edits that need no symbols apply, unchecked.
        let edit = TextEdit {
            old_text: "echo b".into(),
            new_text: "echo (".into(),
        };
        ws.replace_text("run.sh", &[edit]).unwrap();
        ws.replace_lines("run.sh", 1, 1, "echo a", "echo z")
            .unwrap();
        ws.insert_symbol("run.sh", "echo end", None, None).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "echo z\necho (\n\necho end\n"
        );
        let err = ws.replace_symbol("run.sh", "a", None, "x").unwrap_err();
        assert!(err.to_string().contains("unsupported language"), "{err}");
        let err = ws
            .insert_symbol("run.sh", "x", Some(Anchor::After("a")), None)
            .unwrap_err();
        assert!(err.to_string().contains("unsupported language"), "{err}");
    }

    #[test]
    fn replace_lines_keeps_crlf_and_rejects_bad_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.py");
        fs::write(&file, "a = 1\r\nb = 2\r\nc = 3\r\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        ws.replace_lines("a.py", 2, 2, "b = 2", "b = 20").unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "a = 1\r\nb = 20\r\nc = 3\r\n"
        );

        let err = ws.replace_lines("a.py", 0, 1, "a = 1", "").unwrap_err();
        assert!(err.to_string().contains("start at 1"), "{err}");
        let err = ws.replace_lines("a.py", 3, 9, "c = 3", "").unwrap_err();
        assert!(err.to_string().contains("has 3 lines"), "{err}");
    }

    #[test]
    fn replace_lines_invalidates_the_cache() {
        let (dir, ws) = workspace();
        // Warm the cache so the rewrite has to drop it.
        let warm = ws.cache.get(&dir.path().join("src/lib.rs")).unwrap();
        assert!(warm.source.contains("pub fn load"));

        ws.replace_lines(
            "src/lib.rs",
            4,
            4,
            "    pub fn load() -> Self {",
            "    pub fn load() -> Cfg {",
        )
        .unwrap();
        let after = ws.cache.get(&dir.path().join("src/lib.rs")).unwrap();
        assert!(after.source.contains("-> Cfg {"), "{}", after.source);
    }

    fn text_edit(old_text: &str, new_text: &str) -> TextEdit {
        TextEdit {
            old_text: old_text.into(),
            new_text: new_text.into(),
        }
    }

    #[test]
    fn replace_text_applies_edits_in_order() {
        let (dir, ws) = workspace();
        let path = dir.path().join("src/lib.rs");
        let warm = ws.cache.get(&path).unwrap();
        assert!(warm.source.contains("Self"));

        let out = ws
            .replace_text(
                "src/lib.rs",
                &[
                    text_edit("        Cfg\n", "        Cfg::default()\n"),
                    text_edit("pub struct Cfg;\n", "#[derive(Default)]\npub struct Cfg;\n"),
                    // Sees the text the first edit left.
                    text_edit("Cfg::default()", "Self::default()"),
                ],
            )
            .unwrap();
        // Lines in the file as written: the second edit added one above.
        assert_eq!(out, "src/lib.rs: applied 3 edits, at lines 6, 1, 6\n");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "#[derive(Default)]\npub struct Cfg;\n\nimpl Cfg {\n    pub fn load() -> Self {\n        Self::default()\n    }\n}\n"
        );
        assert!(
            ws.cache
                .get(&path)
                .unwrap()
                .source
                .contains("Self::default()")
        );

        let out = ws
            .replace_text("src/lib.rs", &[text_edit("#[derive(Default)]\n", "")])
            .unwrap();
        assert_eq!(out, "src/lib.rs: applied 1 edit, at line 1\n");
    }

    #[test]
    fn replace_text_refuses_and_leaves_the_file_alone() {
        let (dir, ws) = workspace();
        let path = dir.path().join("src/lib.rs");
        let before = fs::read_to_string(&path).unwrap();

        // The first edit applies, the second does not: nothing is written.
        let err = ws
            .replace_text(
                "src/lib.rs",
                &[
                    text_edit("pub struct Cfg;", "pub struct Config;"),
                    // Indented too little.
                    text_edit("  pub fn load() -> Self {\n      Cfg", "x"),
                ],
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("not written: edit 2: old_text is not in src/lib.rs"),
            "{err}"
        );
        // The near miss shows the line as it is, to copy into the next call.
        assert!(err.contains("4\t    pub fn load() -> Self {"), "{err}");

        let err = ws
            .replace_text("src/lib.rs", &[text_edit("Cfg", "Config")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("occurs 3 times in src/lib.rs, at lines 1, 3, 5"),
            "{err}"
        );

        let err = ws
            .replace_text("src/lib.rs", &[text_edit("missing()", "x")])
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("no line contains \"missing()\""), "{err}");

        for edits in [
            vec![],
            vec![text_edit("", "x")],
            vec![text_edit("Cfg;", "Cfg;")],
            vec![text_edit("    }\n}", "    }")],
        ] {
            assert!(ws.replace_text("src/lib.rs", &edits).is_err(), "{edits:?}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn replace_text_refuses_overlapping_matches_without_writing() {
        let (dir, ws) = workspace();
        let path = dir.path().join("overlap.txt");
        for (source, old, lines) in [("aéééb", "éé", "1, 1"), ("a\r\na\na", "a\na", "1, 2")] {
            fs::write(&path, source).unwrap();
            let err = ws
                .replace_text("overlap.txt", &[text_edit(old, "new")])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("occurs 2 times in overlap.txt, at lines {lines}")),
                "{err}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn replace_text_follows_crlf_line_endings() {
        let (dir, ws) = workspace();
        fs::write(dir.path().join("a.py"), "a = 1\r\nb = 2\r\n").unwrap();
        ws.replace_text("a.py", &[text_edit("a = 1\nb = 2\n", "a = 1\nb = 20\n")])
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("a.py")).unwrap(),
            "a = 1\r\nb = 20\r\n"
        );
    }

    #[test]
    fn edits_keep_the_breaks_of_a_file_that_mixes_them() {
        let (dir, ws) = workspace();
        let file = dir.path().join("mixed.txt");
        let read = || fs::read_to_string(&file).unwrap();
        // Mostly `\n`, with two `\r\n` lines.
        fs::write(&file, "a\nb\nc\r\nd\r\ne\nf\n").unwrap();
        // Text over `\n` breaks is found, and stays `\n`.
        ws.replace_text("mixed.txt", &[text_edit("a\nb\n", "a\nB\n")])
            .unwrap();
        assert_eq!(read(), "a\nB\nc\r\nd\r\ne\nf\n");
        // Text over both kinds is found; the new text takes the first.
        ws.replace_text("mixed.txt", &[text_edit("c\nd\ne\n", "c\nD\ne\n")])
            .unwrap();
        assert_eq!(read(), "a\nB\nc\r\nD\r\ne\r\nf\n");
        // New lines take the break of the lines they replace.
        ws.replace_lines("mixed.txt", 3, 3, "c", "c\nc2").unwrap();
        assert_eq!(read(), "a\nB\nc\r\nc2\r\nD\r\ne\r\nf\n");
        ws.replace_lines("mixed.txt", 1, 1, "a", "a\na2").unwrap();
        assert_eq!(read(), "a\na2\nB\nc\r\nc2\r\nD\r\ne\r\nf\n");
    }

    #[test]
    fn find_text_matches_either_line_break() {
        assert_eq!(find_text("a\r\nb\na\nb", "a\nb"), [(0, 4), (5, 3)]);
        assert_eq!(find_text("aaa\nb", "aa\nb"), [(1, 4)]);
        // A leading break is one break, whichever bytes it takes.
        assert_eq!(find_text("x\r\ny\nz", "\n"), [(1, 2), (4, 1)]);
        assert_eq!(find_text("abab", "ab"), [(0, 2), (2, 2)]);
        assert!(find_text("a\rb", "a\nb").is_empty());
    }

    #[test]
    fn read_lines_returns_a_numbered_range() {
        let (dir, ws) = workspace();
        assert_eq!(
            ws.read_lines("src/lib.rs", 3, Some(4)).unwrap(),
            "// src/lib.rs:3-4 of 7 lines\n3\timpl Cfg {\n4\t    pub fn load() -> Self {\n"
        );
        // Past the end stops at the last line.
        assert_eq!(
            ws.read_lines("src/lib.rs", 7, Some(99)).unwrap(),
            "// src/lib.rs:7-7 of 7 lines\n7\t}\n"
        );
        for (start, end) in [(0, None), (8, None), (4, Some(3))] {
            assert!(ws.read_lines("src/lib.rs", start, end).is_err());
        }

        let long: String = (1..=1000).map(|i| format!("x{i} = {i}\n")).collect();
        fs::write(dir.path().join("long.py"), long).unwrap();
        let out = ws.read_lines("long.py", 2, None).unwrap();
        assert!(
            out.starts_with("// long.py:2-401 of 1000 lines\n2\tx2 = 2\n"),
            "{out}"
        );
        assert!(
            out.ends_with(
                "401\tx401 = 401\n… 599 more lines; at most 400 per call, continue from line 402\n"
            ),
            "{out}"
        );
        let out = ws.read_lines("long.py", 990, Some(1000)).unwrap();
        assert!(out.ends_with("1000\tx1000 = 1000\n"), "{out}");
    }

    #[test]
    fn read_lines_holds_only_the_lines_it_returns() {
        let (dir, ws) = workspace();
        // Bytes that are not UTF-8 outside the range do not matter, and
        // neither does a last line without a line break.
        fs::write(dir.path().join("log.txt"), b"a\r\n\xff\xfe\nc\n\nlast").unwrap();
        assert_eq!(
            ws.read_lines("log.txt", 3, None).unwrap(),
            "// log.txt:3-5 of 5 lines\n3\tc\n4\t\n5\tlast\n"
        );
        assert_eq!(
            ws.read_lines("log.txt", 1, Some(1)).unwrap(),
            "// log.txt:1-1 of 5 lines\n1\ta\n"
        );
        let err = ws.read_lines("log.txt", 2, Some(2)).unwrap_err();
        assert!(
            err.to_string().contains("line 2 is not valid UTF-8"),
            "{err}"
        );

        let long = "x\n".repeat(MAX_READ_LINES + 10);
        fs::write(dir.path().join("long.txt"), long).unwrap();
        let out = ws.read_lines("long.txt", 5, None).unwrap();
        assert!(
            out.starts_with("// long.txt:5-404 of 410 lines\n5\tx\n"),
            "{out}"
        );
        assert!(out.ends_with("… 6 more lines; at most 400 per call, continue from line 405\n"));
    }

    #[test]
    fn read_pruned_reads_only_the_start_of_a_huge_plain_file() {
        let (dir, ws) = workspace();
        // The cut falls inside a three-byte character.
        fs::write(dir.path().join("data.txt"), "€uro\n".repeat(100_000)).unwrap();
        let out = ws.read_pruned("data.txt", 100, Vec::new()).unwrap();
        assert!(out.contains("strategy=truncated"), "{out}");
        assert!(out.len() < 1000, "{}", out.len());
        assert_eq!(
            read_start(&dir.path().join("data.txt"), 100).unwrap().len() % 7,
            0
        );
        // A file within the budget comes whole.
        fs::write(dir.path().join("small.txt"), "a\nb\n").unwrap();
        let out = ws.read_pruned("small.txt", 100, Vec::new()).unwrap();
        assert!(out.ends_with("\na\nb\n"), "{out}");
        let capped = ws.read_pruned("small.txt", usize::MAX, Vec::new()).unwrap();
        assert!(
            capped.contains(&format!("/{MAX_BUDGET_TOKENS} tokens")),
            "{capped}"
        );
    }

    #[test]
    fn edits_refuse_a_source_file_over_the_size_limit() {
        let (dir, ws) = workspace();
        let big = format!("fn a() {{}}\n{}", "// x\n".repeat(500_000));
        fs::write(dir.path().join("big.rs"), &big).unwrap();
        let err = ws
            .replace_text("big.rs", &[text_edit("fn a() {}", "fn b() {}")])
            .unwrap_err();
        assert!(err.to_string().contains("byte limit for edits"), "{err}");
        assert_eq!(fs::read_to_string(dir.path().join("big.rs")).unwrap(), big);
        // Plain text allows larger edits, up to `MAX_PLAIN_EDIT_BYTES`.
        fs::write(dir.path().join("big.txt"), &big).unwrap();
        ws.replace_text("big.txt", &[text_edit("fn a() {}", "fn b() {}")])
            .unwrap();
        let huge = fs::File::create(dir.path().join("huge.txt")).unwrap();
        huge.set_len(MAX_PLAIN_EDIT_BYTES + 1).unwrap();
        let err = ws
            .replace_text("huge.txt", &[text_edit("x", "y")])
            .unwrap_err();
        assert!(err.to_string().contains("byte limit for edits"), "{err}");
    }

    #[test]
    fn replace_symbol_needs_a_unique_match() {
        let (dir, ws) = workspace();
        fs::write(
            dir.path().join("src/two.py"),
            "class A:\n    def f(self):\n        pass\n\nclass B:\n    def f(self):\n        pass\n",
        )
        .unwrap();
        let err = ws.replace_symbol("src/two.py", "f", None, "").unwrap_err();
        assert!(err.to_string().contains("matches 2 symbols"), "{err}");
        ws.replace_symbol(
            "src/two.py",
            "f",
            Some(6),
            "    def g(self):\n        return 1\n",
        )
        .unwrap();
        ws.replace_symbol(
            "src/two.py",
            "A::f",
            None,
            "    def h(self):\n        pass\n",
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("src/two.py")).unwrap(),
            "class A:\n    def h(self):\n        pass\n\nclass B:\n    def g(self):\n        return 1\n"
        );
    }

    #[test]
    fn insert_symbol_after_before_and_at_end() {
        let (dir, ws) = workspace();
        let file = dir.path().join("src/lib.rs");
        let out = ws
            .insert_symbol(
                "src/lib.rs",
                "    pub fn save(&self) {}\n",
                Some(Anchor::After("Cfg::load")),
                None,
            )
            .unwrap();
        assert_eq!(
            out,
            "inserted 1 lines after Cfg::load in src/lib.rs, starting at line 8\n"
        );
        ws.insert_symbol(
            "src/lib.rs",
            "/// Marker.\npub struct Before;",
            Some(Anchor::Before("Cfg")),
            Some(1), // `impl Cfg` shares the name
        )
        .unwrap();
        ws.insert_symbol("src/lib.rs", "fn tail() {}", None, None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "/// Marker.\npub struct Before;\n\npub struct Cfg;\n\nimpl Cfg {\n    pub fn load() -> Self {\n        Cfg\n    }\n\n    pub fn save(&self) {}\n}\n\nfn tail() {}\n"
        );
        assert!(
            ws.outline("src/lib.rs", None)
                .unwrap()
                .contains("pub fn save(&self) [method] L11-11")
        );

        let err = ws
            .insert_symbol("src/lib.rs", "fn broken( {", None, None)
            .unwrap_err();
        assert!(err.to_string().contains("syntax errors"), "{err}");
        assert!(ws.insert_symbol("src/lib.rs", "\n", None, None).is_err());
        assert!(
            ws.insert_symbol("src/lib.rs", "fn x() {}", Some(Anchor::After("nope")), None)
                .is_err()
        );
    }

    #[test]
    fn insert_before_keeps_comments_and_decorators_attached() {
        let (dir, ws) = workspace();
        let path = dir.path().join("src/m.py");
        fs::write(
            &path,
            "import os\n\n# Loads things.\n@cache\ndef load():\n    pass\n",
        )
        .unwrap();
        ws.insert_symbol(
            "src/m.py",
            "def first():\n    pass\n",
            Some(Anchor::Before("load")),
            None,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "import os\n\ndef first():\n    pass\n\n# Loads things.\n@cache\ndef load():\n    pass\n"
        );
    }

    #[test]
    fn searches_report_the_file_limit() {
        let (dir, ws) = workspace();
        fs::write(
            dir.path().join("src/main.rs"),
            "fn main() { Cfg::load(); }\n",
        )
        .unwrap();
        let note =
            "… searched only the first 1 files; narrow with `dir` or raise ASTLENS_MAX_FILES\n";
        assert!(!ws.search("load", None, 10).contains("searched only"));

        let ws = ws.with_max_files(1);
        assert!(ws.search("load", None, 10).ends_with(note));
        let refs = ws.find_references("load", None, false, 10).unwrap();
        assert!(
            refs.starts_with("no references") && refs.contains(note),
            "{refs}"
        );
        assert!(
            ws.search_text("Cfg", false, false, None, 10)
                .unwrap()
                .ends_with(note)
        );
    }

    #[test]
    fn symbol_lines_include_doc_comments_and_attributes() {
        let (dir, ws) = workspace();
        let file = dir.path().join("src/attrs.rs");
        fs::write(
            &file,
            "#[inline] fn one() {}\n/// Two.\n#[derive(Debug)]\nstruct Two;\n\n// Three.\nfn three() {}\n",
        )
        .unwrap();
        // `one` is a one-line symbol with its attribute: it is not part of `Two`.
        assert_eq!(
            ws.read_symbol("src/attrs.rs", "Two").unwrap(),
            "// src/attrs.rs:2-4 [struct] Two\n2\t/// Two.\n3\t#[derive(Debug)]\n4\tstruct Two;\n"
        );
        let out = ws
            .replace_symbol(
                "src/attrs.rs",
                "Two",
                None,
                "#[derive(Clone)]\nstruct Two;\n",
            )
            .unwrap();
        assert!(out.contains("lines 2-4 are now 2 lines"), "{out}");
        ws.replace_symbol("src/attrs.rs", "three", None, "fn three() { one() }")
            .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "#[inline] fn one() {}\n#[derive(Clone)]\nstruct Two;\n\nfn three() { one() }\n"
        );
    }

    /// (file, source, symbol, new source, expected file)
    const SAME_LINE_REPLACES: &[(&str, &str, &str, &str, &str)] = &[
        (
            "a.js",
            "const keep = 1; function b() { return 1; }\n",
            "b",
            "function b() { return 2; }",
            "const keep = 1; function b() { return 2; }\n",
        ),
        (
            "del.js",
            "const keep = 1; function b() { return 1; }\n",
            "b",
            "",
            "const keep = 1; \n",
        ),
        (
            "a.rs",
            "use std::fs; fn b() {}\nfn c() {}\n",
            "b",
            "fn b() { 1; }",
            "use std::fs; fn b() { 1; }\nfn c() {}\n",
        ),
        (
            "a.go",
            "package p; func b() {}\n",
            "b",
            "func b() { _ = 1 }",
            "package p; func b() { _ = 1 }\n",
        ),
        (
            "sib.rs",
            "fn a() {} fn b() {}\nfn c() {}\n",
            "b",
            "fn b2() {}",
            "fn a() {} fn b2() {}\nfn c() {}\n",
        ),
        (
            "min.js",
            "function a(){}function b(){}\n",
            "b",
            "function b2(){}",
            "function a(){}function b2(){}\n",
        ),
        (
            "A.java",
            "class J { void f() {} }\n",
            "f",
            "void f() { int a; }",
            "class J { void f() { int a; } }\n",
        ),
        (
            "m.rs",
            "impl P { fn m1(&self) {} fn m2(&self) {} }\n",
            "m1",
            "fn m1(&self) { 1; }",
            "impl P { fn m1(&self) { 1; } fn m2(&self) {} }\n",
        ),
    ];

    /// Prefixes the grammar keeps outside the definition: `read_symbol` shows
    /// them, and `new_source` replaces them. (file, source, symbol, shown)
    const ATTACHED_PREFIXES: &[(&str, &str, &str, &str)] = &[
        (
            "e1.js",
            "export function foo() {}\n",
            "foo",
            "export function foo() {}",
        ),
        (
            "e2.js",
            "export const bar = () => 2;\n",
            "bar",
            "export const bar = () => 2;",
        ),
        (
            "e3.js",
            "export default class Baz {}\n",
            "Baz",
            "export default class Baz {}",
        ),
        (
            "e4.ts",
            "export declare function f(): void;\n",
            "f",
            "export declare function f(): void;",
        ),
        (
            "d.ts",
            "class C {\n  @Get() m() {}\n}\n",
            "m",
            "  @Get() m() {}",
        ),
        (
            "t.go",
            "package p\n\ntype T struct{}\n",
            "T",
            "type T struct{}",
        ),
        (
            "t.cpp",
            "template <typename T> class C {};\n",
            "C",
            "template <typename T> class C {}",
        ),
        (
            "l.cpp",
            "extern \"C\" void f() {}\n",
            "f",
            "extern \"C\" void f() {}",
        ),
        ("at.rs", "#[inline] fn a() {}\n", "a", "#[inline] fn a() {}"),
    ];

    #[test]
    fn replace_keeps_other_code_on_the_line() {
        let dir = tempfile::tempdir().unwrap();
        for (file, source, _, _, _) in SAME_LINE_REPLACES {
            fs::write(dir.path().join(file), source).unwrap();
        }
        let ws = Workspace::new(dir.path()).unwrap();
        for (file, _, name, new_source, expected) in SAME_LINE_REPLACES {
            ws.replace_symbol(file, name, None, new_source)
                .unwrap_or_else(|e| panic!("{file}: {e}"));
            let got = fs::read_to_string(dir.path().join(file)).unwrap();
            assert_eq!(&got, expected, "{file}");
        }
    }

    #[test]
    fn read_symbol_includes_prefixes_of_the_declaration() {
        let dir = tempfile::tempdir().unwrap();
        for (file, source, _, _) in ATTACHED_PREFIXES {
            fs::write(dir.path().join(file), source).unwrap();
        }
        let ws = Workspace::new(dir.path()).unwrap();
        for (file, source, name, shown) in ATTACHED_PREFIXES {
            let out = ws.read_symbol(file, name).unwrap();
            assert!(out.contains(shown), "{file}: {out}");
            // What was read can be written back unchanged.
            ws.replace_symbol(file, name, None, shown)
                .unwrap_or_else(|e| panic!("{file}: {e}"));
            let got = fs::read_to_string(dir.path().join(file)).unwrap();
            assert_eq!(&got, source, "{file}");
        }
    }

    #[test]
    fn read_symbol_of_a_second_symbol_on_a_line() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "struct A; struct B;\n").unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let out = ws.read_symbol("a.rs", "B").unwrap();
        assert!(out.ends_with("1\tstruct B;\n"), "{out}");
    }

    #[test]
    fn insert_lands_next_to_the_anchor_on_a_shared_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let ws = Workspace::new(dir.path()).unwrap();

        fs::write(&file, "struct A; struct B;\n").unwrap();
        let out = ws
            .insert_symbol("a.rs", "struct N;", Some(Anchor::Before("B")), None)
            .unwrap();
        assert!(out.contains("starting at line 2"), "{out}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "struct A; \nstruct N;\n\nstruct B;\n"
        );

        fs::write(&file, "struct A; struct B;\n").unwrap();
        let out = ws
            .insert_symbol("a.rs", "struct N;", Some(Anchor::After("A")), None)
            .unwrap();
        assert!(out.contains("starting at line 2"), "{out}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "struct A;\nstruct N;\n struct B;\n"
        );

        // Stays inside the parent that closes on the same line.
        fs::write(&file, "impl P { fn m(&self) {} }\n").unwrap();
        ws.insert_symbol("a.rs", "fn n(&self) {}", Some(Anchor::After("m")), None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "impl P { fn m(&self) {}\nfn n(&self) {}\n }\n"
        );

        // A trailing comment stays with the anchor.
        fs::write(&file, "fn a() {} // note\nfn b() {}\n").unwrap();
        ws.insert_symbol("a.rs", "fn n() {}", Some(Anchor::After("a")), None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() {} // note\n\nfn n() {}\nfn b() {}\n"
        );
    }

    #[test]
    fn deleting_a_symbol_leaves_no_blank_lines() {
        let cases = [
            (
                "fn a() {}\n\nfn b() {}\n\nfn c() {}\n",
                "b",
                "fn a() {}\n\nfn c() {}\n",
            ),
            ("fn a() {}\n\nfn b() {}\n", "b", "fn a() {}\n"),
            ("fn a() {}\n\nfn b() {}\n", "a", "fn b() {}\n"),
            (
                "fn a() {}\nfn b() {}\nfn c() {}\n",
                "b",
                "fn a() {}\nfn c() {}\n",
            ),
            (
                "fn a() {}\r\n\r\nfn b() {}\r\n\r\nfn c() {}\r\n",
                "b",
                "fn a() {}\r\n\r\nfn c() {}\r\n",
            ),
            ("fn a() {}\n", "a", ""),
            ("fn a() {} fn b() {}\n", "b", "fn a() {} \n"),
        ];
        let (dir, ws) = workspace();
        let file = dir.path().join("src/del.rs");
        for (source, name, expected) in cases {
            fs::write(&file, source).unwrap();
            ws.replace_symbol("src/del.rs", name, None, "").unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{source:?}");
        }
    }

    #[test]
    fn read_only_files_are_not_overwritten() {
        let (dir, ws) = workspace();
        let file = dir.path().join("src/ro.rs");
        fs::write(&file, "fn a() {}\n").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
        let err = ws
            .replace_symbol("src/ro.rs", "a", None, "fn a() { 1; }\n")
            .unwrap_err();
        assert!(format!("{err:#}").contains("read-only"), "{err:#}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "fn a() {}\n");
    }

    #[cfg(unix)]
    #[test]
    fn fifos_are_refused_without_blocking() {
        let (dir, ws) = workspace();
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("src/pipe.rs"))
            .status()
            .unwrap();
        assert!(status.success());
        let err = ws.outline("src/pipe.rs", None).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let err = ws.replace_symbol("src/pipe.rs", "a", None, "").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn edits_keep_crlf_line_endings() {
        let (dir, ws) = workspace();
        let file = dir.path().join("src/win.rs");
        fs::write(&file, "fn a() {\r\n}\r\n").unwrap();
        ws.replace_symbol("src/win.rs", "a", None, "fn a() {\n    b();\n}\n")
            .unwrap();
        ws.insert_symbol("src/win.rs", "fn b() {}\n", Some(Anchor::After("a")), None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn a() {\r\n    b();\r\n}\r\n\r\nfn b() {}\r\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn edits_replace_the_file_atomically_and_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, ws) = workspace();
        let file = dir.path().join("src/run.py");
        fs::write(&file, "def main():\n    pass\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        ws.replace_symbol("src/run.py", "main", None, "def main():\n    return 0\n")
            .unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let leftovers: Vec<_> = fs::read_dir(dir.path().join("src"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn changed_symbols_does_not_parse_huge_files() {
        let (dir, ws) = workspace();
        let root = dir.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        fs::write(root.join("big.js"), "function a() {}\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "x"]);
        let big = format!("function a() {{}}\n{}", "// x\n".repeat(500_000));
        fs::write(root.join("big.js"), big).unwrap();
        let out = ws.changed_symbols("HEAD", false).unwrap();
        assert!(out.contains("big.js (not parsed)"), "{out}");
    }

    #[test]
    fn changed_symbols_groups_a_diff_by_symbol() {
        let (dir, ws) = workspace();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        assert_eq!(
            ws.changed_symbols("HEAD", false).unwrap(),
            "no changes between HEAD and the working tree\n"
        );

        ws.replace_symbol(
            "src/lib.rs",
            "Cfg::load",
            None,
            "    pub fn load() -> Self {\n        Self\n    }",
        )
        .unwrap();
        fs::write(dir.path().join("TODO.txt"), "x\n").unwrap();
        assert_eq!(
            ws.changed_symbols("HEAD", false).unwrap(),
            "TODO.txt (not parsed): 1 changed lines\nsrc/lib.rs\n  modified  [method] Cfg::load  L4-6\n"
        );
        assert!(ws.changed_symbols("--output=x", false).is_err());
    }

    #[test]
    fn rejects_paths_outside_root() {
        let (dir, ws) = workspace();
        // A real file next to the workspace, so the path resolves on every OS.
        let outside = tempfile::NamedTempFile::new_in(dir.path().parent().unwrap()).unwrap();
        let name = outside.path().file_name().unwrap().to_string_lossy();
        let err = ws.outline(&format!("../{name}"), None).unwrap_err();
        assert!(
            err.to_string().contains("escapes the workspace root"),
            "{err}"
        );
        let err = ws.outline("../no-such-file.rs", None).unwrap_err();
        assert!(err.to_string().contains("no such path"), "{err}");
    }

    #[test]
    fn library_sources_can_be_read_but_not_edited() {
        let (dir, ws) = workspace();
        let lib = tempfile::tempdir().unwrap();
        let src = lib.path().join("dep-1.0/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            "/// Dep.\npub fn dep() -> u8 {\n    7\n}\n",
        )
        .unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("secret.rs"), "fn secret() {}\n").unwrap();
        let ws = ws.with_libraries([
            lib.path().to_path_buf(),
            dir.path().join("src"),
            lib.path().join("missing"),
        ]);
        // A directory inside the root needs no entry; a missing one is dropped.
        assert_eq!(ws.libraries, [lib.path().canonicalize().unwrap()]);

        let file = src.join("lib.rs").canonicalize().unwrap();
        let abs = file.to_string_lossy().into_owned();
        let shown = index::slash_path(&file);
        assert!(
            ws.outline(&abs, None)
                .unwrap()
                .contains("pub fn dep() -> u8")
        );
        assert!(ws.read_symbol(&abs, "dep").unwrap().contains("3\t    7"));
        assert!(
            ws.read_lines(&abs, 3, Some(3))
                .unwrap()
                .ends_with("3\t    7\n")
        );
        assert!(
            ws.read_pruned(&abs, 1000, vec![])
                .unwrap()
                .contains("pub fn dep")
        );

        // Searches under a library directory report absolute paths.
        let base = lib.path().canonicalize().unwrap();
        let base = base.to_string_lossy();
        let hits = ws.search_text("7", false, false, Some(&base), 10).unwrap();
        assert_eq!(hits, format!("{shown}:3: 7  [in dep]\n"));
        assert_eq!(
            ws.list_files(Some(&base), 10).unwrap(),
            format!("{shown}\n")
        );
        let refs = ws.find_references("dep", Some(&base), true, 10).unwrap();
        assert!(refs.contains(&format!("{shown}:2")), "{refs}");

        let err = ws
            .replace_text(&abs, &[text_edit("7", "8")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("is a library source: it can be read, not edited"),
            "{err}"
        );
        assert!(ws.replace_symbol(&abs, "dep", None, "").is_err());
        assert!(fs::read_to_string(&file).unwrap().contains("    7\n"));

        // Other directories outside the root stay closed, and the error says
        // which ones are open.
        let secret = other.path().join("secret.rs");
        let err = ws
            .read_lines(&secret.to_string_lossy(), 1, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("escapes the workspace root"), "{err}");
        let open = index::slash_path(&lib.path().canonicalize().unwrap());
        assert!(err.contains(&open), "{err}");
        // Paths are shown as a client can send them back, without the
        // verbatim prefix that canonicalize adds on Windows.
        assert!(
            !open.contains('?') && !shown.contains('?'),
            "{open} {shown}"
        );
        let again = ws.read_lines(&shown, 3, Some(3)).unwrap();
        assert!(again.ends_with("3\t    7\n"), "{again}");
    }

    #[test]
    fn parses_file_uris_across_platforms() {
        assert_eq!(
            file_uri_to_path_for("file:///home/user/repo", false),
            Some(PathBuf::from("/home/user/repo"))
        );
        assert_eq!(
            file_uri_to_path_for("file://localhost/home/user/my%20repo", false),
            Some(PathBuf::from("/home/user/my repo"))
        );
        assert_eq!(
            file_uri_to_path_for("file:///tmp/ti%E1%BA%BFng%20vi%E1%BB%87t?q=1#h", false),
            Some(PathBuf::from("/tmp/tiếng việt"))
        );
        assert_eq!(
            file_uri_to_path_for("file://other-host/home/user", false),
            None
        );
        assert_eq!(file_uri_to_path_for("https://example.com/a", false), None);
        assert_eq!(file_uri_to_path_for("file:///tmp/a%00b", false), None);

        assert_eq!(
            file_uri_to_path_for("file:///C:/Users/dev/repo", true),
            Some(PathBuf::from(r"C:\Users\dev\repo"))
        );
        assert_eq!(
            file_uri_to_path_for("file:///c%3A/Users/dev/repo", true),
            Some(PathBuf::from(r"c:\Users\dev\repo"))
        );
        assert_eq!(
            file_uri_to_path_for("file://server/share/repo", true),
            Some(PathBuf::from(r"\\server\share\repo"))
        );
    }

    #[test]
    fn broad_root_detection_covers_filesystem_root_and_home() {
        let root = PathBuf::from("/");
        assert!(is_broad_root_with_home(&root, None));
        let home = PathBuf::from("/home/alice");
        assert!(is_broad_root_with_home(&home, Some(&home)));
        assert!(!is_broad_root_with_home(&home.join("project"), Some(&home)));
    }

    #[test]
    fn broad_implicit_root_blocks_writes_and_unscoped_walks_until_client_sets_root() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("project");
        let lib = dir.path().join("dep");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&lib).unwrap();
        let file = sub.join("a.rs");
        let lib_file = lib.join("dep.rs");
        fs::write(&file, "pub fn a() {}\n").unwrap();
        fs::write(&lib_file, "pub fn dep() {}\n").unwrap();

        let fs_root = sub
            .canonicalize()
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();
        let ws = Workspace::new(&fs_root)
            .unwrap()
            .with_implicit_root()
            .with_libraries([lib.clone()]);
        assert!(ws.has_broad_implicit_root());

        let file_str = file.to_string_lossy().into_owned();
        let sub_str = sub.to_string_lossy().into_owned();
        let lib_file_str = lib_file.to_string_lossy().into_owned();

        // Unscoped workspace walks and writes are refused.
        assert!(ws.list_files(None, 10).is_err());
        assert!(ws.codebase_map(None, 500, vec![]).is_err());
        assert!(ws.search_text("a", false, false, None, 10).is_err());
        assert!(ws.find_references("a", None, false, 10).is_err());
        assert!(ws.search_checked("a", None, None, 10).is_err());
        assert!(ws.changed_symbols("HEAD", false).is_err());
        assert!(ws.git_status().is_err());
        let edit_err = ws
            .replace_text(&file_str, &[text_edit("fn a", "fn b")])
            .unwrap_err()
            .to_string();
        assert!(edit_err.contains("refusing to edit"), "{edit_err}");

        // Explicit dir-scoped reads and single-file reads stay allowed.
        assert!(ws.list_files(Some(&sub_str), 10).unwrap().contains("a.rs"));
        assert!(ws.outline(&file_str, None).unwrap().contains("fn a()"));
        assert!(
            ws.search_checked("a", Some(&sub_str), None, 10)
                .unwrap()
                .contains("fn a()")
        );
        let lib_dir_str = lib.to_string_lossy().into_owned();
        assert!(
            ws.search_checked("dep", Some(&lib_dir_str), None, 10)
                .unwrap()
                .contains("fn dep()")
        );

        // Setting an explicit client root lifts the guardrails and keeps external libraries usable.
        ws.set_client_root(&sub).unwrap();
        assert!(!ws.has_broad_implicit_root());
        assert_eq!(ws.list_files(None, 10).unwrap(), "a.rs\n");
        ws.replace_text("a.rs", &[text_edit("pub fn a() {}", "pub fn b() {}")])
            .unwrap();
        assert!(
            ws.read_lines(&lib_file_str, 1, None)
                .unwrap()
                .contains("pub fn dep()")
        );
    }

    #[test]
    fn git_and_symbol_tools_scope_to_dir() {
        let (dir, ws) = workspace();
        let root = dir.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/mod.rs"), "pub fn sub_fn() {}\n").unwrap();
        fs::write(root.join("outside.rs"), "pub fn outside_fn() {}\n").unwrap();

        let scoped = ws.search_checked("sub_fn", Some("sub"), None, 10).unwrap();
        assert!(
            scoped.contains("sub/mod.rs:1-1 [function] sub_fn"),
            "{scoped}"
        );
        assert!(
            ws.search_checked("outside_fn", Some("sub"), None, 10)
                .unwrap()
                .starts_with("no symbols matching")
        );

        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);

        fs::write(
            root.join("outside.rs"),
            "pub fn outside_fn() { let x = 1; }\n",
        )
        .unwrap();
        fs::write(
            root.join("sub/mod.rs"),
            "pub fn sub_fn() {}\npub fn added_fn() {}\n",
        )
        .unwrap();

        let status = ws.git_status_in(Some("sub")).unwrap();
        assert_eq!(status, " M sub/mod.rs\n");

        let changed = ws.changed_symbols_in("HEAD", false, Some("sub")).unwrap();
        assert_eq!(
            changed,
            "sub/mod.rs\n  added     [function] added_fn  L2-2\n"
        );

        let not_dir = ws.git_status_in(Some("sub/mod.rs")).unwrap_err();
        assert!(not_dir.to_string().contains("not a directory"), "{not_dir}");
    }

    #[test]
    fn root_file_switches_active_workspace_and_reverts_when_removed() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("proj-a");
        let proj_b = dir.path().join("proj-b");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();
        fs::write(proj_a.join("a.rs"), "pub fn a() {}\n").unwrap();
        fs::write(proj_b.join("b.rs"), "pub fn b() {}\n").unwrap();

        let root_file = dir.path().join("antigravity_root");
        let fs_root = proj_a
            .canonicalize()
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();

        let ws = Workspace::new(&fs_root)
            .unwrap()
            .with_implicit_root()
            .with_root_file(&root_file);
        assert!(ws.has_broad_implicit_root());
        assert!(ws.list_files(None, 10).is_err());

        fs::write(&root_file, format!("{}\n", proj_a.display())).unwrap();
        assert!(!ws.has_broad_implicit_root());
        assert_eq!(ws.list_files(None, 10).unwrap(), "a.rs\n");
        ws.replace_text("a.rs", &[text_edit("fn a()", "fn a2()")])
            .unwrap();

        fs::write(&root_file, format!("{}\n", proj_b.display())).unwrap();
        assert_eq!(ws.list_files(None, 10).unwrap(), "b.rs\n");

        fs::remove_file(&root_file).unwrap();
        assert!(ws.has_broad_implicit_root());
        assert!(ws.list_files(None, 10).is_err());
    }
}
