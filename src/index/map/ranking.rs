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
    let personal = personalization(names.len(), &focus_files);
    let ranks = graph.rank(&personal);
    let mut candidates = graph.score_symbols(names, &ranks, &tests, &focus_files);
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
