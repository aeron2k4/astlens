//! Opt-in ranking benchmark observing the actual production RankPlan before
//! rendering. Run only on explicitly selected, pinned, labelled corpora.
use super::*;
use serde::Deserialize;
use std::cell::RefCell;

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize)]
struct RankHit {
    path: String,
    line: u32,
    name: String,
}

thread_local! {
    static TRACE: RefCell<Option<Vec<RankHit>>> = const { RefCell::new(None) };
}

pub(super) fn capture(plan: &RankPlan, slashed: &[String], names: &[Arc<SymbolNames>]) {
    TRACE.with_borrow_mut(|slot| {
        if let Some(out) = slot {
            *out = plan
                .candidates
                .iter()
                .take(20)
                .map(|c| RankHit {
                    path: slashed[c.file as usize].clone(),
                    line: c.line,
                    name: names[c.file as usize]
                        .name(c.symbol as usize)
                        .unwrap_or("")
                        .to_owned(),
                })
                .collect();
        }
    });
}

#[derive(Deserialize)]
struct Labels {
    corpus: String,
    question: String,
    focus: Vec<String>,
    labels: Vec<(String, usize, String, u32)>,
}

#[test]
#[ignore = "requires pinned external corpus and predeclared labels"]
fn external_rank_benchmark() {
    let root = std::fs::canonicalize(
        std::env::var("ASTLENS_RANK_CORPUS").expect("set ASTLENS_RANK_CORPUS"),
    )
    .unwrap();
    let labels: Labels = serde_json::from_slice(
        &std::fs::read(std::env::var("ASTLENS_RANK_LABELS").expect("set ASTLENS_RANK_LABELS"))
            .unwrap(),
    )
    .unwrap();
    assert!(!labels.labels.is_empty());
    let max_files = std::env::var("ASTLENS_RANK_MAX_FILES")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(DEFAULT_MAX_FILES);
    let max_tokens = std::env::var("ASTLENS_RANK_MAX_TOKENS")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(2000);
    // Associate predeclared source declaration lines with parser symbols,
    // including declarations whose attributes precede the signature. Missing
    // or ambiguous declarations stay in the ideal denominator.
    let label_cache = ParseCache::default();
    let mut resolved = HashMap::new();
    let mut unparsed = Vec::new();
    for (path, line, name, grade) in &labels.labels {
        let parsed = label_cache.get(&root.join(path)).ok();
        let hits: Vec<_> = parsed
            .as_ref()
            .map(|f| {
                f.parsed
                    .symbols
                    .iter()
                    .filter(|s| {
                        &s.name == name
                            && s.start_line <= *line
                            && *line <= s.end_line
                            && *line - s.start_line <= 12
                    })
                    .collect()
            })
            .unwrap_or_default();
        if hits.len() == 1 {
            let hit = RankHit {
                path: path.clone(),
                line: hits[0].start_line as u32,
                name: name.clone(),
            };
            assert!(resolved.insert(hit, *grade).is_none(), "duplicate label");
        } else {
            unparsed.push((path, line, name));
        }
        assert!((1..=3).contains(grade), "unsupported label grade");
    }
    let cache = ParseCache::default();
    TRACE.with_borrow_mut(|slot| *slot = Some(Vec::new()));
    let _body = codebase_map(
        &root,
        &root,
        &cache,
        &MapOptions {
            focus: labels.focus.clone(),
            max_files,
            max_tokens,
        },
    );
    let trace = TRACE.with_borrow_mut(|slot| slot.take().unwrap());
    let mut seen = std::collections::HashSet::new();
    let actual: Vec<_> = trace
        .iter()
        .map(|hit| {
            if seen.insert(hit) {
                resolved.get(hit).copied().unwrap_or(0)
            } else {
                0
            }
        })
        .collect();
    let mut ideal: Vec<_> = labels.labels.iter().map(|x| x.3).collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let dcg = |gr: &[u32]| {
        gr.iter()
            .take(20)
            .enumerate()
            .map(|(i, &g)| (f64::from(2u32.pow(g) - 1)) / ((i + 2) as f64).log2())
            .sum::<f64>()
    };
    let positives = actual.iter().filter(|&&x| x > 0).count();
    println!(
        "RANK_BENCH {}",
        serde_json::json!({
            "corpus":labels.corpus, "question":labels.question, "focus":labels.focus,
            "max_files":max_files, "max_tokens":max_tokens, "label_count":labels.labels.len(),
            "unparsed_labels":unparsed, "ndcg20":dcg(&actual)/dcg(&ideal),
            "recall20":positives as f64 / labels.labels.len() as f64,
            "labeled_hits":positives, "ranked":trace, "grades":actual,
        })
    );
}
