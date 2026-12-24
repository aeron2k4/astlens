//! Lexical task ranking for bounded AST context. Scores are heuristic, not
//! semantic bindings or claims that a candidate is the root cause of a bug.
use super::*;
use std::collections::BTreeSet;

const MAX_TERMS: usize = 12;
const MAX_TERM_BYTES: usize = 48;
pub(super) const MAX_TASK_SCAN_BYTES: usize = 48 * 1024 * 1024;
const MAX_SYMBOL_LINE_VISITS: usize = 200_000;
const MAX_BOUNDARY_BYTES: usize = 4 * 1024 * 1024;
pub(super) const TASK_ITEM_BYTES: usize = 2800;

#[derive(Debug)]
pub(super) struct TaskQuery {
    terms: Vec<String>,
}

fn stem(word: &str) -> &str {
    if !word.is_ascii() {
        return word;
    }
    let mut base = word;
    for suffix in ["ing", "ed", "s"] {
        if let Some(stem) = word.strip_suffix(suffix)
            && stem.len() >= 4
        {
            base = stem;
            break;
        }
    }
    // restore/restored, cache/caches; this is a lexical heuristic.
    if let Some(stem) = base.strip_suffix('e')
        && stem.len() >= 4
    {
        base = stem;
    }
    base
}

fn stopword(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "and"
            | "for"
            | "how"
            | "from"
            | "with"
            | "when"
            | "what"
            | "where"
            | "which"
            | "while"
            | "this"
            | "that"
            | "these"
            | "those"
            | "are"
            | "was"
            | "were"
            | "has"
            | "have"
            | "had"
            | "can"
            | "could"
            | "should"
            | "would"
            | "will"
            | "into"
            | "not"
            | "but"
            | "then"
            | "than"
            | "after"
            | "before"
            | "there"
            | "their"
            | "its"
            | "our"
            | "your"
            | "please"
            | "need"
            | "want"
            | "make"
            | "find"
            | "fix"
            | "issue"
            | "bug"
            | "code"
            | "task"
            | "currently"
            | "also"
            | "function"
            | "method"
            | "file"
            | "using"
            | "use"
            | "used"
            | "ensure"
            | "expected"
            | "actual"
            | "instead"
            | "return"
            | "returns"
    )
}

/// Split punctuation, snake_case and camelCase. Lowercase Unicode safely.
/// Bound individual words to avoid allocating text-sized strings.
fn words(text: &str, mut visit: impl FnMut(&str)) {
    let mut word = String::new();
    let mut too_long = false;
    let mut previous_lower = false;
    let flush = |word: &mut String, too_long: &mut bool, visit: &mut dyn FnMut(&str)| {
        if !*too_long && !word.is_empty() {
            visit(word);
        }
        word.clear();
        *too_long = false;
    };
    for c in text.chars() {
        if !c.is_alphanumeric() {
            flush(&mut word, &mut too_long, &mut visit);
            previous_lower = false;
            continue;
        }
        if c.is_uppercase() && previous_lower {
            flush(&mut word, &mut too_long, &mut visit);
        }
        previous_lower = c.is_lowercase() || c.is_numeric();
        if !too_long {
            for lower in c.to_lowercase() {
                if word.len() + lower.len_utf8() > MAX_TERM_BYTES {
                    too_long = true;
                    break;
                }
                word.push(lower);
            }
        }
    }
    flush(&mut word, &mut too_long, &mut visit);
}

impl TaskQuery {
    pub(super) fn new(query: &str) -> Result<Self> {
        let mut seen = BTreeSet::new();
        let mut terms = Vec::new();
        words(query, |word| {
            let word = stem(word);
            let min = if word.is_ascii() { 3 } else { 2 };
            if word.chars().count() >= min && !stopword(word) && seen.insert(word.to_owned()) {
                terms.push(word.to_owned());
            }
        });
        if terms.len() > MAX_TERMS {
            // Prefer longer distinctive words, with original order as the tie-break.
            terms.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
            terms.truncate(MAX_TERMS);
        }
        if terms.is_empty() {
            bail!("task query needs at least one nontrivial keyword");
        }
        Ok(Self { terms })
    }

    pub(super) fn mask(&self, text: &str) -> u16 {
        let mut mask = 0;
        words(text, |word| {
            let word = stem(word);
            for (i, term) in self.terms.iter().enumerate() {
                if word == term {
                    mask |= 1 << i;
                }
            }
        });
        mask
    }

    pub(super) fn label(&self, mask: u16) -> String {
        self.terms
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, word)| word.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TaskHit {
    pub(super) score: u32,
    pub(super) line: usize,
    pub(super) mask: u16,
    pub(super) is_test: bool,
}

fn test_path(path: &Path) -> bool {
    path.components().any(|part| {
        let part = part.as_os_str().to_string_lossy().to_lowercase();
        matches!(
            part.as_str(),
            "test" | "tests" | "spec" | "specs" | "__tests__"
        ) || part.starts_with("test_")
            || part.contains("_test.")
            || part.contains(".test.")
            || part.contains(".spec.")
    })
}

fn test_symbol(sym: &Symbol) -> bool {
    sym.name.starts_with("test_")
        || sym.name.ends_with("_test")
        || sym.parent.as_ref().is_some_and(|p| {
            p.split("::")
                .any(|s| matches!(s, "test" | "tests" | "spec" | "specs"))
        })
}

/// Per-file line masks allow nested symbol scoring without re-tokenizing
/// source. Whole-file byte bounds are enforced by the caller.
pub(super) struct TaskIndex<'a> {
    query: &'a TaskQuery,
    lines: Vec<u16>,
    source: &'a str,
    path_mask: u16,
    test_path: bool,
    visits: usize,
    boundary_bytes: usize,
    pub(super) partial: bool,
}

impl<'a> TaskIndex<'a> {
    pub(super) fn new(query: &'a TaskQuery, path: &Path, source: &'a str) -> Self {
        Self {
            query,
            lines: source.lines().map(|line| query.mask(line)).collect(),
            source,
            path_mask: query.mask(&path.to_string_lossy()),
            test_path: test_path(path),
            visits: 0,
            boundary_bytes: 0,
            partial: false,
        }
    }

    pub(super) fn rank(&mut self, sym: &Symbol) -> Option<TaskHit> {
        let first = sym.start_line.checked_sub(1)?;
        let last = sym.end_line.min(self.lines.len());
        let lines = self.lines.get(first..last)?;
        let remaining = MAX_SYMBOL_LINE_VISITS.saturating_sub(self.visits);
        if remaining == 0 || self.boundary_bytes >= MAX_BOUNDARY_BYTES {
            self.partial = true;
            return None;
        }
        let inspected = lines.len().min(remaining);
        self.visits += inspected;
        self.partial |= inspected < lines.len();
        let lines = &lines[..inspected];
        let exact = self.source.get(sym.start_byte..sym.end_byte)?;
        let first_text = exact.split_once('\n').map_or(exact, |(line, _)| line);
        let last_text = exact.rsplit_once('\n').map_or(exact, |(_, line)| line);
        // Signature and boundary re-tokenization are separately bounded. A
        // minified file may contain many nested symbols on a single line.
        let cost = sym
            .name
            .len()
            .saturating_add(sym.parent.as_ref().map_or(0, String::len))
            .saturating_add(sym.signature.len())
            .saturating_add(first_text.len())
            .saturating_add(last_text.len());
        if cost > MAX_BOUNDARY_BYTES.saturating_sub(self.boundary_bytes) {
            self.boundary_bytes = MAX_BOUNDARY_BYTES;
            self.partial = true;
            return None;
        }
        self.boundary_bytes += cost;
        let name = self.query.mask(&sym.name);
        let parent = sym.parent.as_ref().map_or(0, |p| self.query.mask(p));
        let signature = self.query.mask(&sym.signature);
        let first_mask = self.query.mask(first_text);
        let last_mask = self.query.mask(last_text);
        let line_mask = |i: usize| {
            if i == 0 {
                first_mask
            } else if first + i + 1 == sym.end_line {
                last_mask
            } else {
                lines.get(i).copied().unwrap_or_default()
            }
        };
        let mut body = 0;
        let (mut local_best, mut best_line) = (0u32, sym.start_line);
        let mut previous = 0;
        for i in 0..lines.len() {
            let line = line_mask(i);
            body |= line;
            let nearby = previous
                | line
                | if i + 1 < lines.len() {
                    line_mask(i + 1)
                } else {
                    0
                };
            // Distinct terms matter, not repeated occurrences or sheer body size.
            let local = nearby.count_ones() * 3 + line.count_ones() * 2;
            if line != 0 && local > local_best {
                local_best = local;
                best_line = first + i + 1;
            }
            previous = line;
        }
        let direct = name | signature | body;
        if direct == 0 {
            return None;
        }
        let mask = direct | parent | self.path_mask;
        let is_test = self.test_path || test_symbol(sym);
        let distinct = direct.count_ones();
        let mut relevance = distinct * 18
            + name.count_ones() * 25
            + signature.count_ones() * 10
            + body.count_ones() * 4
            + parent.count_ones() * 4
            + (self.path_mask & !direct).count_ones() * 3
            + local_best * 8;
        if sym.kind.is_callable() {
            relevance += 12;
        } else if matches!(
            sym.kind,
            SymbolKind::Impl
                | SymbolKind::Module
                | SymbolKind::Class
                | SymbolKind::Trait
                | SymbolKind::Interface
        ) {
            // Containers inherit their children's terms. Don't let them drown
            // the narrower executable definitions unless directly named.
            relevance = if name == 0 {
                relevance / 4
            } else {
                relevance / 2
            };
        }
        if is_test {
            relevance = relevance * 3 / 4;
        }
        Some(TaskHit {
            score: u32::MAX - relevance,
            line: best_line,
            mask,
            is_test,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_terms_normalize_bound_and_preserve_unicode() {
        let q = TaskQuery::new("stale cache restored timestamp café cache").unwrap();
        assert_eq!(q.mask("staleCache restore_timestamp CAFÉ").count_ones(), 5);
        let q = TaskQuery::new("alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar").unwrap();
        assert_eq!(q.mask("alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar").count_ones(), MAX_TERMS as u32);
        assert!(TaskQuery::new("the and the").is_err());
    }
}
