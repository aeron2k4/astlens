//! Lexical task ranking for bounded AST context. Scores are heuristic, not
//! semantic bindings or claims that a candidate is the root cause of a bug.
use super::*;
use std::collections::BTreeSet;

pub(super) const MAX_TERMS: usize = 16;
const MAX_ANCHORS: usize = 8;
const MAX_TERM_BYTES: usize = 48;
pub(super) const MAX_TASK_SCAN_BYTES: usize = 48 * 1024 * 1024;
const MAX_SYMBOL_LINE_VISITS: usize = 200_000;
const MAX_BOUNDARY_BYTES: usize = 4 * 1024 * 1024;
pub(super) const TASK_ITEM_BYTES: usize = 2800;

#[derive(Debug)]
pub(super) struct TaskQuery {
    terms: Vec<String>,
    technical: u16,
    anchors: Vec<String>,
}

fn stem(word: &str) -> &str {
    if !word.is_ascii() {
        return word;
    }
    let mut base = word;
    for suffix in ["ing", "ed", "s"] {
        if let Some(stem) = word.strip_suffix(suffix)
            && stem.len() >= 4
            && !(suffix == "s"
                && (word.ends_with("us") || word.ends_with("ss") || word.ends_with("is")))
        {
            base = stem;
            break;
        }
    }
    // A light suffix heuristic; do not plural-strip words like focus.
    if let Some(stem) = base.strip_suffix("ion")
        && stem.len() >= 4
    {
        base = stem;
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
            | "regression"
            | "smallest"
            | "production"
            | "modify"
            | "modification"
            | "behavior"
            | "identify"
            | "cause"
            | "continues"
            | "appear"
            | "appears"
            | "report"
            | "reports"
            | "preserve"
            | "preserv"
            | "relevant"
            | "unrelated"
            | "explicit"
            | "requested"
            | "request"
            | "both"
            | "another"
            | "same"
            | "different"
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

fn identifiers(text: &str, mut visit: impl FnMut(&str)) {
    for token in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if !token.is_empty() && token.len() <= MAX_TERM_BYTES {
            visit(token);
        }
    }
}

fn code_like(token: &str) -> bool {
    token.contains('_')
        || token
            .chars()
            .zip(token.chars().skip(1))
            .any(|(a, b)| a.is_lowercase() && b.is_uppercase())
}

fn similar_term(word: &str, term: &str) -> bool {
    word == term
        || (word.is_ascii()
            && term.is_ascii()
            && word.len().min(term.len()) >= 5
            && word.len().abs_diff(term.len()) <= 3
            && (word.starts_with(term) || term.starts_with(word)))
}

impl TaskQuery {
    pub(super) fn new(query: &str) -> Result<Self> {
        let mut technical = BTreeSet::new();
        let mut anchors = Vec::new();
        // Keep explicitly spelled identifiers (including compounds) and path
        // components. A full compound is independent evidence from its words.
        identifiers(query, |token| {
            if code_like(token) && token.len() >= 3 {
                let lower = token.to_lowercase();
                if anchors.len() < MAX_ANCHORS && !anchors.contains(&lower) {
                    anchors.push(lower);
                }
                words(token, |word| {
                    technical.insert(stem(word).to_owned());
                });
            }
        });
        for token in query.split_whitespace() {
            if token.contains('/') || token.contains("::") || token.starts_with('`') {
                words(token, |word| {
                    technical.insert(stem(word).to_owned());
                });
                identifiers(token, |word| {
                    let lower = word.to_lowercase();
                    if word.len() >= 3 && anchors.len() < MAX_ANCHORS && !anchors.contains(&lower) {
                        anchors.push(lower);
                    }
                });
            }
        }
        let mut seen = BTreeSet::new();
        let mut terms = Vec::new();
        words(query, |word| {
            let word = stem(word);
            let is_technical = technical.contains(word);
            let min = if word.is_ascii() && !is_technical {
                3
            } else {
                2
            };
            if word.chars().count() >= min
                && (is_technical || !stopword(word))
                && seen.insert(word.to_owned())
            {
                terms.push((word.to_owned(), is_technical));
            }
        });
        // Prefer technical spelling, retain original order for prose and short
        // words rather than discarding map/io/etc in favor of long generic prose.
        terms.sort_by_key(|(_, technical)| !*technical);
        terms.truncate(MAX_TERMS);
        if terms.is_empty() {
            bail!("task query needs at least one nontrivial keyword");
        }
        let technical =
            terms.iter().enumerate().fold(
                0,
                |mask, (i, (_, technical))| if *technical { mask | (1 << i) } else { mask },
            );
        Ok(Self {
            terms: terms.into_iter().map(|(word, _)| word).collect(),
            technical,
            anchors,
        })
    }

    pub(super) fn mask(&self, text: &str) -> u16 {
        let mut mask = 0;
        words(text, |word| {
            let word = stem(word);
            for (i, term) in self.terms.iter().enumerate() {
                if similar_term(word, term) {
                    mask |= 1 << i;
                }
            }
        });
        mask
    }

    pub(super) fn anchor_mask(&self, text: &str) -> u8 {
        if self.anchors.is_empty() {
            return 0;
        }
        let mut mask = 0;
        identifiers(text, |token| {
            let token = token.to_lowercase();
            for (i, anchor) in self.anchors.iter().enumerate() {
                if token == *anchor {
                    mask |= 1 << i;
                }
            }
        });
        mask
    }

    pub(super) fn priors(&self) -> [u8; MAX_TERMS] {
        std::array::from_fn(|i| if self.technical & (1 << i) != 0 { 4 } else { 2 })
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

/// Corpus statistics apply only to the verified, bounded scope actually read.
#[derive(Debug, Default)]
pub(super) struct TaskStats {
    files: usize,
    freq: [usize; MAX_TERMS],
}

impl TaskStats {
    pub(super) fn observe(&mut self, mask: u16) {
        self.files += 1;
        for (i, count) in self.freq.iter_mut().enumerate() {
            *count += usize::from(mask & (1 << i) != 0);
        }
    }

    pub(super) fn weights(&self, query: &TaskQuery) -> [u8; MAX_TERMS] {
        let prior = query.priors();
        std::array::from_fn(|i| {
            let ratio = ((self.files + 1) / (self.freq[i] + 1)).max(1);
            prior[i] + (ratio.ilog2().min(5) as u8) * 2
        })
    }
}

fn weight(mask: u16, weights: &[u8; MAX_TERMS]) -> u32 {
    weights
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, &w)| u32::from(w))
        .sum()
}

#[derive(Clone, Copy, Debug, Default)]
struct LexEvidence {
    name: u16,
    signature: u16,
    parent: u16,
    body: u16,
    path: u16,
    local: u16,
    center: u16,
    name_anchor: u8,
    body_anchor: u8,
    file_anchor: u8,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TaskHit {
    pub(super) score: u32,
    pub(super) line: usize,
    pub(super) mask: u16,
    pub(super) is_test: bool,
    evidence: LexEvidence,
    kind: SymbolKind,
    kind_explicit: bool,
}

impl TaskHit {
    pub(super) fn rerank(&mut self, weights: &[u8; MAX_TERMS]) {
        let e = self.evidence;
        let direct = e.name | e.signature | e.body;
        let mut relevance = weight(direct, weights) * 18
            + weight(e.name, weights) * 20
            + weight(e.signature, weights) * 8
            + weight(e.body, weights) * 4
            + weight(e.parent, weights) * 4
            // Directory and file-name affinity remains meaningful even when
            // the term occurs in body code; not a semantic relationship.
            + weight(e.path, weights) * 13
            + weight(e.local, weights) * 8
            + weight(e.center, weights) * 6
            + e.name_anchor.count_ones() * 80
            + e.body_anchor.count_ones() * 30
            + e.file_anchor.count_ones() * 12;
        if self.kind.is_callable() {
            relevance += 30;
        } else if !self.kind_explicit && e.name_anchor == 0 {
            // Declaration bodies and prose constants collect many unrelated
            // words. Prefer callable evidence unless a type is explicitly named.
            relevance = match self.kind {
                SymbolKind::Constant | SymbolKind::Variable | SymbolKind::Module => relevance / 8,
                SymbolKind::Impl
                | SymbolKind::Class
                | SymbolKind::Trait
                | SymbolKind::Interface => relevance / 4,
                _ => relevance / 2,
            };
        }
        if self.is_test {
            relevance = relevance * 3 / 4;
        }
        self.score = u32::MAX - relevance;
    }
}

pub(super) fn test_path(path: &Path) -> bool {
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

pub(super) fn test_symbol(sym: &Symbol) -> bool {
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
    lines: Vec<(u16, u8)>,
    file_anchor: u8,
    kind_explicit: bool,
    source: &'a str,
    path_mask: u16,
    test_path: bool,
    visits: usize,
    boundary_bytes: usize,
    pub(super) partial: bool,
}

impl<'a> TaskIndex<'a> {
    pub(super) fn new(query: &'a TaskQuery, path: &Path, source: &'a str) -> Self {
        let lines: Vec<_> = source
            .lines()
            .map(|line| (query.mask(line), query.anchor_mask(line)))
            .collect();
        let file_anchor =
            lines.iter().fold(0, |a, (_, b)| a | b) | query.anchor_mask(&path.to_string_lossy());
        Self {
            query,
            lines,
            file_anchor,
            kind_explicit: false,
            source,
            path_mask: query.mask(&path.to_string_lossy()),
            test_path: test_path(path),
            visits: 0,
            boundary_bytes: 0,
            partial: false,
        }
    }

    pub(super) fn with_kind(mut self, explicit: bool) -> Self {
        self.kind_explicit = explicit;
        self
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
        // Explicit compound anchors require a second identifier pass.
        let cost = if self.query.anchors.is_empty() {
            cost
        } else {
            cost.saturating_mul(2)
        };
        if cost > MAX_BOUNDARY_BYTES.saturating_sub(self.boundary_bytes) {
            self.boundary_bytes = MAX_BOUNDARY_BYTES;
            self.partial = true;
            return None;
        }
        self.boundary_bytes += cost;
        let name = self.query.mask(&sym.name);
        let parent = sym.parent.as_ref().map_or(0, |p| self.query.mask(p));
        let signature = self.query.mask(&sym.signature);
        let first_mask = (
            self.query.mask(first_text),
            self.query.anchor_mask(first_text),
        );
        let last_mask = (
            self.query.mask(last_text),
            self.query.anchor_mask(last_text),
        );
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
        let mut body_anchor = 0;
        let (mut local_best, mut best_line) = (0u32, sym.start_line);
        let (mut best_near, mut best_center) = (0u16, 0u16);
        let priors = self.query.priors();
        let mut previous = 0;
        for i in 0..lines.len() {
            let (line, anchor) = line_mask(i);
            body |= line;
            body_anchor |= anchor;
            let nearby = previous
                | line
                | if i + 1 < lines.len() {
                    line_mask(i + 1).0
                } else {
                    0
                };
            // Exact code-like spelling and nearby distinct terms select useful
            // evidence; repeating a common term doesn't increase the score.
            let local =
                weight(nearby, &priors) * 3 + weight(line, &priors) * 2 + anchor.count_ones() * 12;
            if line != 0 && local > local_best {
                local_best = local;
                best_line = first + i + 1;
                best_near = nearby;
                best_center = line;
            }
            previous = line;
        }
        let direct = name | signature | body;
        if direct == 0 {
            return None;
        }
        let mask = direct | parent | self.path_mask;
        let is_test = self.test_path || test_symbol(sym);
        let evidence = LexEvidence {
            name,
            signature,
            parent,
            body,
            path: self.path_mask,
            local: best_near,
            center: best_center,
            name_anchor: self.query.anchor_mask(&sym.name),
            body_anchor,
            file_anchor: self.file_anchor,
        };
        let mut hit = TaskHit {
            score: 0,
            line: best_line,
            mask,
            is_test,
            evidence,
            kind: sym.kind,
            kind_explicit: self.kind_explicit,
        };
        hit.rerank(&priors);
        Some(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_terms_normalize_bound_and_preserve_unicode() {
        let q = TaskQuery::new("stale cache restored timestamp café cache").unwrap();
        assert_eq!(q.mask("staleCache restore_timestamp CAFÉ").count_ones(), 5);
        let q = TaskQuery::new("alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango").unwrap();
        assert_eq!(q.mask("alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango").count_ones(), MAX_TERMS as u32);
        assert!(TaskQuery::new("the and the").is_err());
    }
    #[test]
    fn short_technical_terms_compounds_rarity_and_focus_stem_survive() {
        let q = TaskQuery::new("A long task description concerning inconsistent behavior and changing results with a specific io_queue build_map focus after cache reuse").unwrap();
        assert_ne!(q.anchor_mask("io_queue build_map"), 0);
        assert_eq!(q.mask("io queue map"), q.mask("io_queue map"));
        assert!(q.mask("io queue map").count_ones() >= 3);
        let q = TaskQuery::new("focus timestamp").unwrap();
        assert_eq!(q.mask("focus"), q.mask("focused"));
        let mut stats = TaskStats::default();
        for _ in 0..9 {
            stats.observe(q.mask("focus"));
        }
        stats.observe(q.mask("focus timestamp"));
        assert!(stats.weights(&q)[1] > stats.weights(&q)[0]);
    }
}
