//! Token-budgeted rendering from a checked rank plan.

use super::{Candidate, FOOTER_GROUPS, MIN_LINE_TOKENS, MapAccess};
use crate::ast::{parser::Symbol, pruner::estimate_tokens};
use crate::index::{
    cache::{CachedFile, ParseCache, content_digest},
    par_ranges,
};
use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The first path component of `path` under `prefix`: a directory with a
/// trailing `/`, or the file itself.
pub(super) fn group_of(path: &Path, prefix: &Path) -> String {
    let rel = path.strip_prefix(prefix).unwrap_or(path);
    let mut parts = rel.components();
    let first = parts
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    if parts.next().is_some() {
        format!("{first}/")
    } else {
        first
    }
}

pub(super) struct Renderer<'a> {
    pub(super) root: &'a Path,
    pub(super) cache: &'a ParseCache,
    pub(super) slashed: &'a [String],
    pub(super) groups: &'a [String],
    pub(super) ranks: &'a [f64],
    pub(super) has_symbols: Vec<bool>,
    pub(super) shown_dir: &'a str,
    pub(super) header: Option<&'a str>,
    pub(super) notes: &'a str,
    pub(super) digests: &'a [[u8; 32]],
    pub(super) access: &'a MapAccess<'a>,
}

/// A candidate checked against its parsed file.
#[derive(Debug, Clone, Copy)]
struct Picked {
    file: u32,
    symbol: u32,
}

impl Renderer<'_> {
    /// The most symbols, best first, whose rendering fits `max_tokens`.
    pub(super) fn fit(
        &self,
        paths: &[PathBuf],
        candidates: &[Candidate],
        max_tokens: usize,
    ) -> String {
        let most = (max_tokens / MIN_LINE_TOKENS + 1).min(candidates.len());
        let candidates = &candidates[..most];

        // Only the files of the best candidates are read, for signatures.
        let mut wanted: Vec<u32> = candidates.iter().map(|c| c.file).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let read: Vec<Option<Arc<CachedFile>>> = par_ranges(wanted.len(), 8, |range| {
            range
                .map(|i| {
                    let path = self.root.join(&paths[wanted[i] as usize]);
                    let source = self.access.open_for_verified_read(&path)?;
                    self.cache.get_verified(&path, source).ok().filter(|file| {
                        content_digest(file.source.as_bytes()) == self.digests[wanted[i] as usize]
                    })
                })
                .collect()
        });
        let files: HashMap<u32, Arc<CachedFile>> = wanted
            .into_iter()
            .zip(read)
            .filter_map(|(f, file)| file.map(|file| (f, file)))
            .collect();
        // A file changed since its names were read may no longer hold the
        // symbol at that index; it is left out rather than misreported.
        let picked: Vec<Picked> = candidates
            .iter()
            .filter(|c| {
                files
                    .get(&c.file)
                    .and_then(|f| f.parsed.symbols.get(c.symbol as usize))
                    .is_some_and(|s| s.start_line == c.line as usize)
            })
            .map(|c| Picked {
                file: c.file,
                symbol: c.symbol,
            })
            .collect();

        // Reuse the last fitting rendering instead of assembling the same
        // signatures/footer again once the search finishes.
        let render = |n: usize| self.render(&picked[..n], &files);
        let mut lo = 0;
        let mut hi = picked.len();
        let all = render(hi);
        let mut text = if estimate_tokens(&all) <= max_tokens {
            all
        } else {
            let mut best = None;
            // `lo` always fits (or is 0), `hi` never does.
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                let rendered = render(mid);
                if estimate_tokens(&rendered) <= max_tokens {
                    lo = mid;
                    best = Some(rendered);
                } else {
                    hi = mid;
                }
            }
            best.unwrap_or_else(|| render(0))
        };
        let max_bytes = max_tokens.saturating_mul(4);
        if text.len() > max_bytes {
            let mut cut = max_bytes;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        text
    }

    fn render(&self, picked: &[Picked], files: &HashMap<u32, Arc<CachedFile>>) -> String {
        let mut by_file: Vec<(u32, Vec<usize>)> = Vec::new();
        let mut sorted = picked.to_vec();
        sorted.sort_by(|a, b| {
            self.slashed[a.file as usize]
                .cmp(&self.slashed[b.file as usize])
                .then(a.symbol.cmp(&b.symbol))
        });
        for p in sorted {
            match by_file.last_mut() {
                Some((f, syms)) if *f == p.file => syms.push(p.symbol as usize),
                _ => by_file.push((p.file, vec![p.symbol as usize])),
            }
        }

        let mut body = String::new();
        for (f, syms) in &by_file {
            let Some(file) = files.get(f) else {
                continue;
            };
            let symbols = &file.parsed.symbols;
            let mut show = BTreeSet::new();
            for &s in syms {
                show.insert(s);
                ancestors(symbols, s, &mut show);
            }
            let _ = writeln!(body, "{}", self.slashed[*f as usize]);
            for s in show {
                let sym = &symbols[s];
                let indent = "  ".repeat(sym.depth + 1);
                let _ = writeln!(
                    body,
                    "{indent}{} [{}] L{}-{}",
                    sym.signature,
                    sym.kind.as_str(),
                    sym.start_line,
                    sym.end_line
                );
            }
        }

        let total = self.has_symbols.iter().filter(|&&s| s).count();
        let mut out = format!(
            "{}: {} in {} of {}, the ones other files use most\n",
            self.shown_dir,
            counted(picked.len(), "symbol"),
            by_file.len(),
            counted(total, "file"),
        );
        if let Some(header) = self.header {
            out.insert_str(0, header);
        }
        out.push_str(&body);
        out.push_str(&self.left_out(&by_file, total));
        out.push_str(self.notes);
        out
    }

    /// One line on the files with symbols that are not shown, by the top
    /// directories holding them, most important first.
    fn left_out(&self, by_file: &[(u32, Vec<usize>)], total: usize) -> String {
        let shown: BTreeSet<u32> = by_file.iter().map(|(f, _)| *f).collect();
        let hidden = total - shown.len();
        if hidden == 0 {
            return String::new();
        }
        let mut groups: HashMap<&str, (usize, f64)> = HashMap::new();
        for (f, has) in self.has_symbols.iter().enumerate() {
            if *has && !shown.contains(&(f as u32)) {
                let g = groups.entry(self.groups[f].as_str()).or_default();
                g.0 += 1;
                g.1 += self.ranks[f];
            }
        }
        let mut groups: Vec<(&str, usize, f64)> =
            groups.into_iter().map(|(g, (n, r))| (g, n, r)).collect();
        groups.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(b.0)));
        let mut line = format!("… {} not shown, most used first:", counted(hidden, "file"));
        for (i, (g, n, _)) in groups.iter().take(FOOTER_GROUPS).enumerate() {
            let sep = if i == 0 { " " } else { ", " };
            let _ = write!(line, "{sep}{g} ({n})");
        }
        if groups.len() > FOOTER_GROUPS {
            let _ = write!(line, " and {} more", groups.len() - FOOTER_GROUPS);
        }
        line.push_str("; narrow with dir or focus\n");
        line
    }
}

/// `n` and `word`, plural unless `n` is 1.
fn counted(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Add the symbols enclosing `symbols[at]` to `show`. Symbols are in source
/// order, so each encloser comes before what it encloses.
fn ancestors(symbols: &[Symbol], at: usize, show: &mut BTreeSet<usize>) {
    let target = &symbols[at];
    let mut depth = target.depth;
    for (i, s) in symbols[..at].iter().enumerate().rev() {
        if depth == 0 {
            break;
        }
        if s.depth < depth && s.start_byte <= target.start_byte && target.end_byte <= s.end_byte {
            show.insert(i);
            depth = s.depth;
        }
    }
}
