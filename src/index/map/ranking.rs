//! Ranking plans from the AST graph. Candidate ordering is independent of rendering.

use super::{Focus, Graph, MIN_LINE_TOKENS, TestCode, personalization};
use crate::index::{mentions, names::SymbolNames};
use std::fmt::Write as _;
use std::sync::Arc;

pub(super) struct RankPlan {
    pub(super) ranks: Vec<f64>,
    pub(super) candidates: Vec<Candidate>,
    pub(super) notes: String,
}

impl RankPlan {
    pub(super) fn weight(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.ranks.capacity() * std::mem::size_of::<f64>()
            + self.candidates.capacity() * std::mem::size_of::<Candidate>()
            + self.notes.capacity()
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Candidate {
    pub(super) score: f64,
    pub(super) file: u32,
    pub(super) symbol: u32,
    pub(super) line: u32,
}

pub(super) fn build_rank_plan(
    names: &[Arc<SymbolNames>],
    slashed: &[String],
    focus: &Focus,
    architecture: &[usize],
    mut notes: String,
    max_tokens: usize,
) -> RankPlan {
    let tests = TestCode::new(slashed);
    let graph = Graph::build(names, slashed, &tests, &focus.idents);
    let mut focus_files = focus.files.clone();
    for &h in &focus.idents {
        for id in graph.named(h) {
            focus_files.extend(graph.definers(id).iter().map(|&f| f as usize));
        }
    }
    for f in &focus.unmatched {
        if !(mentions::is_token(f) && graph.defines(f)) {
            let _ = writeln!(
                notes,
                "… focus {f:?} matched no file, directory or definition"
            );
        }
    }
    let mut personal = personalization(names.len(), &focus_files);
    // A small, normalized prior ensures package roots and entrypoint modules
    // have some ranking mass even when no other file references their names.
    // It is separate from the syntax graph and does not create call edges.
    if focus_files.is_empty() && !architecture.is_empty() {
        const ARCH_SHARE: f64 = 0.10;
        for p in &mut personal {
            *p *= 1.0 - ARCH_SHARE;
        }
        let each = ARCH_SHARE / architecture.len() as f64;
        for &f in architecture {
            personal[f] += each;
        }
    }
    let ranks = graph.rank(&personal);
    let mut candidates = graph.score_symbols(names, &ranks, &tests, &focus_files);
    if focus_files.is_empty() {
        for c in &mut candidates {
            let f = c.file as usize;
            let s = c.symbol as usize;
            if architecture.binary_search(&f).is_ok()
                && names[f].parent(s).is_none()
                && (names[f].reach(s) == crate::index::names::Reach::Public
                    || names[f].name(s) == Some("main"))
            {
                c.score += 0.02 * ranks[f];
            }
        }
    }
    let order = |a: &Candidate, b: &Candidate| candidate_order(slashed, a, b);
    let most = (max_tokens / MIN_LINE_TOKENS + 1).min(candidates.len());
    if candidates.len() > most && most > 0 {
        candidates.select_nth_unstable_by(most - 1, order);
    }
    candidates.truncate(most);
    candidates.sort_by(order);
    candidates.shrink_to_fit();
    RankPlan {
        ranks,
        candidates,
        notes,
    }
}

/// The symbol index breaks an otherwise unspecified tie between definitions
/// on the same line, so a wider cached candidate prefix renders identically
/// to one scored directly for a smaller budget.
pub(super) fn candidate_order(
    slashed: &[String],
    a: &Candidate,
    b: &Candidate,
) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| slashed[a.file as usize].cmp(&slashed[b.file as usize]))
        .then(a.line.cmp(&b.line))
        .then(a.symbol.cmp(&b.symbol))
}

#[cfg(test)]
mod architecture_tests {
    use super::*;
    use crate::ast::parser::{Lang, parse_source};

    #[test]
    fn architectural_prior_is_normalized_and_does_not_override_focus() {
        let paths = vec!["a/src/lib.rs".to_string(), "b/src/main.rs".to_string()];
        let names: Vec<_> = ["pub fn api() {}", "fn main() {}"]
            .into_iter()
            .map(|source| {
                Arc::new(SymbolNames::new(
                    &parse_source(Lang::Rust, source).unwrap(),
                    source,
                ))
            })
            .collect();
        let unfocused = Focus::resolve(&[], &paths);
        let base = build_rank_plan(&names, &paths, &unfocused, &[], String::new(), 1000);
        let biased = build_rank_plan(&names, &paths, &unfocused, &[1], String::new(), 1000);
        assert!(biased.ranks[1] > base.ranks[1]);
        assert!((biased.ranks.iter().sum::<f64>() - 1.0).abs() < 1e-8);
        let focus = Focus::resolve(&["a/src/lib.rs".into()], &paths);
        let base = build_rank_plan(&names, &paths, &focus, &[], String::new(), 1000);
        let biased = build_rank_plan(&names, &paths, &focus, &[1], String::new(), 1000);
        assert_eq!(base.ranks, biased.ranks);
        assert_eq!(
            base.candidates
                .iter()
                .map(|c| (c.file, c.symbol, c.score))
                .collect::<Vec<_>>(),
            biased
                .candidates
                .iter()
                .map(|c| (c.file, c.symbol, c.score))
                .collect::<Vec<_>>()
        );
    }
}
