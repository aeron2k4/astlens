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

    fn note(&mut self, note: String) {
        if note.len() <= self.remaining() {
            self.text.push_str(&note);
        } else {
            self.omitted += 1;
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
    fn context_open(&self, state: &RootState, path: &Path) -> Result<std::fs::File> {
        self.ensure_context_root(state)?;
        let anchor = if path.starts_with(&state.path) {
            &state.path
        } else {
            self.external_libraries(&state.path)
                .into_iter()
                .filter(|dir| path.starts_with(dir))
                .max_by_key(|dir| dir.components().count())
                .context("path escapes the context read scope")?
        };
        let relative = path.strip_prefix(anchor)?;
        let tree = WorktreeRoot::new_canonical(anchor)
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

        for (i, item) in params.items.iter().enumerate() {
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
            if file.parsed.incomplete || file.parsed.has_errors {
                out.note(format!(
                    "… {display}: partial/error-recovered AST; matches may be incomplete\n"
                ));
            }
            if matches.is_empty() {
                out.note(format!(
                    "… item {} {display}: symbol {name:?} not found\n",
                    i + 1
                ));
                continue;
            }
            if matches.len() > 1 {
                out.note(format!("… {display}: {name:?} has {} candidates (ambiguous); use a qualified name and declaration line\n", matches.len()));
            }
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
