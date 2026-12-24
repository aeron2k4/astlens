//! Ground-truth fixture for ranking quality; selection order is distinct from
//! the rendered map, which groups symbols by path rather than by score.
use super::*;
use std::fs;

const FIXTURE: &[(&str, &str)] = &[
    (
        "src/main.rs",
        include_str!("../../tests/fixtures/semantic_map/src/main.rs"),
    ),
    (
        "src/app.rs",
        include_str!("../../tests/fixtures/semantic_map/src/app.rs"),
    ),
    (
        "src/storage.rs",
        include_str!("../../tests/fixtures/semantic_map/src/storage.rs"),
    ),
    (
        "src/decoy.rs",
        include_str!("../../tests/fixtures/semantic_map/src/decoy.rs"),
    ),
    (
        "src/deep/mod.rs",
        include_str!("../../tests/fixtures/semantic_map/src/deep/mod.rs"),
    ),
    (
        "src/deep/pipeline.rs",
        include_str!("../../tests/fixtures/semantic_map/src/deep/pipeline.rs"),
    ),
];

// Manually labelled ground truth for the app entrypoint flow. Distinguish same
// names by path and line, not by string match elsewhere in the map. Graded
// labels let a later hybrid ranker improve without freezing its output.
const RELEVANCE: &[(&str, u32, u32)] = &[
    ("src/app.rs", 4, 3),           // run
    ("src/storage.rs", 1, 3),       // load via alias
    ("src/storage.rs", 3, 2),       // Loader trait
    ("src/storage.rs", 4, 2),       // Loader::load declaration
    ("src/storage.rs", 7, 2),       // Store
    ("src/storage.rs", 10, 3),      // Store's trait implementation method
    ("src/deep/pipeline.rs", 1, 3), // execute
    ("src/deep/pipeline.rs", 2, 1), // nested scale
    ("src/main.rs", 6, 2),          // entrypoint
];

fn grade(path: &str, line: u32) -> u32 {
    RELEVANCE
        .iter()
        .find(|&&(p, l, _)| p == path && l == line)
        .map_or(0, |entry| entry.2)
}

fn ndcg(grades: &[u32], k: usize) -> f64 {
    let dcg = |items: &[u32]| {
        items
            .iter()
            .take(k)
            .enumerate()
            .map(|(i, &g)| (f64::from(2u32.pow(g) - 1)) / ((i + 2) as f64).log2())
            .sum::<f64>()
    };
    let mut ideal: Vec<_> = RELEVANCE.iter().map(|entry| entry.2).collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    dcg(grades) / dcg(&ideal)
}

#[test]
fn semantic_map_ast_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for &(relative, source) in FIXTURE {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    let cache = ParseCache::default();
    let (paths, truncated) = files_under(root, root, 100);
    assert!(!truncated);
    let slashed: Vec<_> = paths.iter().map(|path| slash_path(path)).collect();
    let names: Vec<_> = paths
        .iter()
        .map(|path| cache.symbol_names(&root.join(path)).unwrap())
        .collect();
    for &(relative, line, _) in RELEVANCE {
        let f = slashed.iter().position(|p| p == relative).unwrap();
        assert!(
            (0..names[f].len()).any(|s| names[f]
                .kind_and_line(s)
                .is_some_and(|(_, l)| l == line as usize)),
            "missing labelled symbol: {relative}:{line}"
        );
    }
    let focus = Focus::resolve(&["src/app.rs".into()], &slashed);
    let ranked = || build_rank_plan(&names, &slashed, &focus, &[], String::new(), 2000);
    let first = ranked();
    let order = |plan: &RankPlan| {
        plan.candidates
            .iter()
            .map(|c| (c.file, c.symbol, c.line))
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&first), order(&ranked()));
    let grades: Vec<_> = first
        .candidates
        .iter()
        .map(|c| grade(&slashed[c.file as usize], c.line))
        .collect();
    let n = 10.min(grades.len());
    let score = ndcg(&grades, n);
    let positives = grades.iter().take(n).filter(|&&g| g > 0).count();
    println!(
        "AST-only NDCG@{n}: {score:.6}; precision: {:.3}; recall: {:.3}",
        positives as f64 / n as f64,
        positives as f64 / RELEVANCE.len() as f64
    );
    for c in first.candidates.iter().take(20) {
        let f = c.file as usize;
        println!(
            "{}:{} {} relevance={}",
            slashed[f],
            c.line,
            names[f].name(c.symbol as usize).unwrap_or("?"),
            grade(&slashed[f], c.line)
        );
    }
    assert!((0.0..=1.0 + f64::EPSILON).contains(&score));
    let opts = MapOptions {
        max_tokens: 160,
        focus: vec!["src/app.rs".into()],
        ..MapOptions::default()
    };
    let map = codebase_map(root, root, &cache, &opts);
    assert_eq!(map, codebase_map(root, root, &cache, &opts));
    assert!(estimate_tokens(&map) <= opts.max_tokens);
    assert_eq!(
        map,
        include_str!("../../tests/fixtures/semantic_map/ast-baseline.txt").replace("\r\n", "\n"),
        "AST-only compatibility baseline"
    );
    println!("AST-only map at 160 tokens:\n{map}");
}

#[test]
fn verified_definition_sampling_improves_focused_fixture() {
    use super::evidence::{DefinitionEdge, Evidence, rerank};
    let mut files = FIXTURE.to_vec();
    files.sort_by_key(|(path, _)| *path);
    let paths: Vec<_> = files.iter().map(|(path, _)| (*path).to_owned()).collect();
    let names: Vec<_> = files
        .iter()
        .map(|(_, source)| {
            let parsed = crate::ast::parser::parse_source(Lang::Rust, source).unwrap();
            Arc::new(SymbolNames::new(&parsed, source))
        })
        .collect();
    let find = |path: &str, line: usize| {
        let f = paths.iter().position(|p| p == path).unwrap();
        let s = (0..names[f].len())
            .find(|&i| names[f].kind_and_line(i).is_some_and(|(_, l)| l == line))
            .unwrap();
        (f, s)
    };
    let focus = Focus::resolve(&["src/app.rs".into()], &paths);
    let ast = build_rank_plan(&names, &paths, &focus, &[], String::new(), 2000);
    let mut evidence = Evidence::default();
    let (entry, entry_symbol) = find("src/main.rs", 6);
    let (app, app_symbol) = find("src/app.rs", 4);
    evidence.record(Some(DefinitionEdge {
        from: entry,
        from_symbol: Some(entry_symbol),
        file: app,
        symbol: app_symbol,
    }));
    // Manually supplied expected LSP evidence. This tests ranking separately
    // from the actual server adapter; it is not a live rust-analyzer result.
    for (path, line) in [
        ("src/storage.rs", 1),
        ("src/storage.rs", 4),
        ("src/deep/pipeline.rs", 1),
    ] {
        let (file, symbol) = find(path, line);
        evidence.record(Some(DefinitionEdge {
            from: app,
            from_symbol: Some(app_symbol),
            file,
            symbol,
        }));
    }
    evidence.record(None); // unmatched candidate must remain unknown
    let hybrid = rerank(&ast, &names, &paths, &evidence);
    let grades = |plan: &RankPlan| {
        plan.candidates
            .iter()
            .map(|c| grade(&paths[c.file as usize], c.line))
            .collect::<Vec<_>>()
    };
    let baseline_score = ndcg(&grades(&ast), 10);
    let hybrid_score = ndcg(&grades(&hybrid), 10);
    println!("synthetic verified-evidence NDCG@10: {baseline_score:.6} → {hybrid_score:.6}");
    assert!(
        hybrid_score > baseline_score,
        "{baseline_score} → {hybrid_score}"
    );
    let relevant_count = |plan: &RankPlan| grades(plan).iter().take(10).filter(|&&g| g > 0).count();
    assert!(relevant_count(&hybrid) >= relevant_count(&ast));
}
