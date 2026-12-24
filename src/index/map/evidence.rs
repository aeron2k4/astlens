//! A separate, bounded graph containing only LSP-verified definition edges.
//! Do not add its raw votes to AST mention counts: normalize the two ranking
//! channels, blend by observed coverage, and leave unqueried edges unknown.

use super::ranking::{Candidate, RankPlan, candidate_order};
use crate::ast::parser::SymbolKind;
use crate::ast::pruner::estimate_tokens;
use crate::index::names::SymbolNames;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(super) const MAX_QUERIES: usize = 64;
const MAX_BLEND: f64 = 0.65;
const DAMPING: f64 = 0.85;
const ITERATIONS: usize = 20;

/// Local corpus indices, after matching the response URI and selection range
/// to a symbol in a content-verified source snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct DefinitionEdge {
    pub(super) from: usize,
    /// Callable lexically containing the measured call site, if unique.
    pub(super) from_symbol: Option<usize>,
    pub(super) file: usize,
    pub(super) symbol: usize,
}

#[derive(Debug, Default)]
pub(super) struct Evidence {
    pub(super) attempted: usize,
    pub(super) resolved: usize,
    pub(super) cross_file_resolved: usize,
    pub(super) edges: BTreeSet<DefinitionEdge>,
}

impl Evidence {
    pub(super) fn record(&mut self, edge: Option<DefinitionEdge>) {
        if self.attempted >= MAX_QUERIES {
            return;
        }
        self.attempted += 1;
        if let Some(edge) = edge {
            self.resolved += 1;
            self.cross_file_resolved += usize::from(edge.from != edge.file);
            self.edges.insert(edge);
        }
    }
}

/// Compact source-level definition relationships for a larger output budget.
/// The renderer includes this header in its existing token-budget fitting.
pub(super) fn summarize(
    plan: &RankPlan,
    names: &[Arc<SymbolNames>],
    paths: &[String],
    evidence: &Evidence,
    max_tokens: usize,
) -> String {
    if max_tokens < 400 {
        return String::new();
    }
    let budget = (max_tokens / 8).min(150);
    let mut edges: Vec<_> = evidence.edges.iter().filter(|e| e.from != e.file).collect();
    // Map input indices are verified by the collector; nevertheless treat
    // malformed or absent labels conservatively and never emit them.
    edges.retain(|e| {
        e.from < paths.len()
            && e.file < paths.len()
            && e.from < plan.ranks.len()
            && e.file < names.len()
            && e.from < names.len()
    });
    edges.sort_by(|a, b| {
        plan.ranks[b.from]
            .total_cmp(&plan.ranks[a.from])
            .then(a.cmp(b))
    });
    let label = |f: usize, symbol: usize| -> Option<String> {
        let (_, line) = names.get(f)?.kind_and_line(symbol)?;
        let name = names[f].name(symbol)?;
        let path = paths.get(f)?;
        if path.len() > 120
            || name.len() > 80
            || path.chars().any(char::is_control)
            || name.chars().any(char::is_control)
        {
            return None;
        }
        Some(format!("{path}:{line} {name}"))
    };
    let mut summary = String::new();
    for edge in edges.into_iter().take(6) {
        let (Some(from), Some(to)) = (
            edge.from_symbol.and_then(|s| label(edge.from, s)),
            label(edge.file, edge.symbol),
        ) else {
            continue;
        };
        let line = format!("definition: {from} -> {to}\n");
        if estimate_tokens(&summary) + estimate_tokens(&line) > budget {
            break;
        }
        summary.push_str(&line);
    }
    summary
}

/// For an architecture-sized hybrid map, reserve a small prefix for one
/// representative from each highly ranked, semantically connected file.
/// Preserve the underlying scores and order of the rest. A tiny or AST-only
/// map keeps its original ordering and does not promote unrelated decoys.
pub(super) fn diversify(plan: &mut RankPlan, evidence: &Evidence, max_tokens: usize) {
    if max_tokens < 400 || evidence.cross_file_resolved == 0 {
        return;
    }
    let connected: BTreeSet<_> = evidence
        .edges
        .iter()
        .filter(|e| e.from != e.file)
        .flat_map(|e| [e.from, e.file])
        .collect();
    let limit = (max_tokens / 160).clamp(3, 12);
    let mut selected = BTreeSet::new();
    let mut prefix = Vec::with_capacity(limit);
    let mut remainder = Vec::with_capacity(plan.candidates.len());
    for candidate in std::mem::take(&mut plan.candidates) {
        let file = candidate.file as usize;
        if prefix.len() < limit && connected.contains(&file) && selected.insert(file) {
            prefix.push(candidate);
        } else {
            remainder.push(candidate);
        }
    }
    prefix.extend(remainder);
    plan.candidates = prefix;
}

/// Personalized PageRank over confirmed cross-file edges, with the original
/// AST ranks as the teleport distribution. Duplicate source-to-target-symbol
/// evidence contributes once. Empty evidence returns the AST plan unchanged.
/// This is deliberately a partial semantic graph, not a claim that AST-only
/// candidate edges are disproven.
pub(super) fn rerank(
    ast: &RankPlan,
    names: &[Arc<SymbolNames>],
    slashed: &[String],
    evidence: &Evidence,
) -> RankPlan {
    let result = || RankPlan {
        ranks: ast.ranks.clone(),
        candidates: ast.candidates.clone(),
        notes: ast.notes.clone(),
    };
    let n = names.len();
    if evidence.attempted == 0 || evidence.edges.is_empty() || n != ast.ranks.len() {
        return result();
    }

    let usable: Vec<_> = evidence
        .edges
        .iter()
        .copied()
        .filter(|e| {
            e.from < n
                && e.file < n
                && e.from != e.file
                && names[e.file]
                    .kind_and_line(e.symbol)
                    .is_some_and(|(kind, _)| kind != SymbolKind::Impl)
        })
        .collect();
    if usable.is_empty() {
        return result();
    }

    // Count the distinct file-to-file relationships, not every observed call
    // or symbol declaration. Keep per-target symbol evidence for the second
    // stage. The edge count (and thus temporary memory) is bounded by queries.
    let mut outgoing = BTreeMap::<usize, BTreeSet<usize>>::new();
    let mut targets = BTreeMap::<(usize, usize), BTreeSet<usize>>::new();
    let mut callers = BTreeMap::<(usize, usize), BTreeSet<usize>>::new();
    for e in usable {
        outgoing.entry(e.from).or_default().insert(e.file);
        targets
            .entry((e.from, e.file))
            .or_default()
            .insert(e.symbol);
        if let Some(owner) = e.from_symbol
            && names[e.from]
                .kind_and_line(owner)
                .is_some_and(|(kind, _)| kind.is_callable())
        {
            callers.entry((e.from, e.file)).or_default().insert(owner);
        }
    }
    let mut ranks = ast.ranks.clone();
    for _ in 0..ITERATIONS {
        let mass: f64 = outgoing.keys().map(|&f| ranks[f]).sum();
        let dangling = (1.0 - mass).clamp(0.0, 1.0);
        let mut next: Vec<_> = ast
            .ranks
            .iter()
            .map(|&v| (1.0 - DAMPING + DAMPING * dangling) * v)
            .collect();
        for (&from, to) in &outgoing {
            let share = DAMPING * ranks[from] / to.len() as f64;
            for &file in to {
                next[file] += share;
            }
        }
        ranks = next;
    }

    let mut semantic = BTreeMap::<(usize, usize), f64>::new();
    for ((from, file), symbols) in targets {
        let flow = ranks[from] / outgoing[&from].len() as f64;
        let owner_share = callers.get(&(from, file)).map_or(0.0, |owners| {
            // Keep an entrypoint/orchestrator visible when it actually owns
            // a verified cross-file call. Redistribute part of the same
            // evidence mass rather than counting it twice.
            for &owner in owners {
                *semantic.entry((from, owner)).or_default() += 0.2 * flow / owners.len() as f64;
            }
            0.2
        });
        let flow = (1.0 - owner_share) * flow / symbols.len() as f64;
        for symbol in symbols {
            *semantic.entry((file, symbol)).or_default() += flow;
        }
    }
    let total: f64 = semantic.values().sum();
    let ast_total: f64 = ast.candidates.iter().map(|c| c.score).sum();
    if total <= 0.0 || ast_total <= 0.0 {
        return result();
    }
    let blend = MAX_BLEND * evidence.cross_file_resolved.min(evidence.attempted) as f64
        / evidence.attempted as f64;
    let mut candidates: Vec<_> = ast
        .candidates
        .iter()
        .map(|c| {
            let verified = semantic
                .remove(&(c.file as usize, c.symbol as usize))
                .unwrap_or_default();
            Candidate {
                score: (1.0 - blend) * c.score / ast_total + blend * verified / total,
                ..*c
            }
        })
        .collect();
    // A verified target can be below the AST candidate prefix. Bring it in
    // without touching unknown candidates or increasing unbounded AST work.
    for ((file, symbol), flow) in semantic {
        let Some((_, line)) = names[file].kind_and_line(symbol) else {
            continue;
        };
        candidates.push(Candidate {
            score: blend * flow / total,
            file: file as u32,
            symbol: symbol as u32,
            line: line as u32,
        });
    }
    candidates.sort_by(|a, b| candidate_order(slashed, a, b));
    let ranks = ast
        .ranks
        .iter()
        .zip(ranks)
        .map(|(old, confirmed)| (1.0 - blend) * old + blend * confirmed)
        .collect();
    RankPlan {
        ranks,
        candidates,
        notes: ast.notes.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ast::parser::{self, Lang},
        index::names::SymbolNames,
    };

    fn names(source: &str) -> Arc<SymbolNames> {
        let parsed = parser::parse_source(Lang::Rust, source).unwrap();
        Arc::new(SymbolNames::new(&parsed, source))
    }

    #[test]
    fn verified_edges_promote_exact_target_and_empty_preserves_ast() {
        let names = vec![
            names("fn run() {}"),
            names("pub fn load() {}"),
            names("pub fn load() {}"),
        ];
        let paths = vec!["app.rs".into(), "decoy.rs".into(), "storage.rs".into()];
        let plan = RankPlan {
            ranks: vec![0.3, 0.4, 0.3],
            candidates: vec![
                Candidate {
                    file: 1,
                    symbol: 0,
                    line: 1,
                    score: 0.6,
                },
                Candidate {
                    file: 2,
                    symbol: 0,
                    line: 1,
                    score: 0.3,
                },
                Candidate {
                    file: 0,
                    symbol: 0,
                    line: 1,
                    score: 0.1,
                },
            ],
            notes: String::new(),
        };
        let empty = rerank(&plan, &names, &paths, &Evidence::default());
        assert_eq!(empty.ranks, plan.ranks);
        assert_eq!(empty.candidates[0].file, 1);
        let mut evidence = Evidence::default();
        let target = DefinitionEdge {
            from: 0,
            from_symbol: Some(0),
            file: 2,
            symbol: 0,
        };
        evidence.record(Some(target));
        evidence.record(Some(target));
        assert_eq!(evidence.edges.len(), 1);
        let resolved = rerank(&plan, &names, &paths, &evidence);
        assert_eq!(resolved.candidates[0].file, 2);
        assert!((resolved.ranks.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        assert!((resolved.candidates.iter().map(|c| c.score).sum::<f64>() - 1.0).abs() < 1e-9);
        evidence.record(None);
        let partial = rerank(&plan, &names, &paths, &evidence);
        assert!(
            partial
                .candidates
                .iter()
                .find(|c| c.file == 2)
                .unwrap()
                .score
                < resolved.candidates[0].score
        );
        assert_eq!(summarize(&resolved, &names, &paths, &evidence, 160), "");
        assert_eq!(
            summarize(&resolved, &names, &paths, &evidence, 1000),
            "definition: app.rs:1 run -> storage.rs:1 load\n"
        );
        let mut diverse = rerank(&plan, &names, &paths, &evidence);
        let n = diverse.candidates.len();
        diversify(&mut diverse, &evidence, 1000);
        assert_eq!(
            &diverse.candidates[..2]
                .iter()
                .map(|c| c.file)
                .collect::<BTreeSet<_>>(),
            &BTreeSet::from([0, 2])
        );
        assert_eq!(diverse.candidates.len(), n);
    }
}
