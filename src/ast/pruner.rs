//! AST token pruning: shrink a file's source to fit a token budget while
//! keeping as much structure as possible.
//!
//! Strategies are tried in order, stopping at the first that fits. When a
//! requested `keep` symbol matches, full source is returned rather than falling
//! back to an outline that would discard it, even if this exceeds the budget:
//! 1. `Full` — the source as-is.
//! 2. `ElidedBodies` — function/method bodies replaced by placeholders,
//!    largest first, only as many as needed.
//! 3. `Outline` — one line per symbol (signature + line range).
//! 4. `TopLevelOutline` — outline restricted to top-level symbols.
//! 5. `Truncated` — top-level outline cut off at the budget.

use serde::Serialize;

use super::parser::{Lang, Symbol};

/// Rough token estimate (~4 bytes per token for source code).
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    Full,
    ElidedBodies,
    Outline,
    TopLevelOutline,
    Truncated,
}

#[derive(Debug, Clone, Default)]
pub struct PruneOptions {
    /// Target token budget. Matched `keep` symbols take priority if no
    /// body-elided source fits; in that case the full source is returned.
    pub max_tokens: usize,
    /// Symbols (plain or qualified names) whose bodies must never be elided.
    pub keep: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PruneResult {
    pub text: String,
    pub estimated_tokens: usize,
    pub strategy: Strategy,
    /// Number of bodies elided (strategy `ElidedBodies`).
    pub elided_bodies: usize,
}

impl PruneResult {
    fn new(text: String, strategy: Strategy, elided_bodies: usize) -> Self {
        PruneResult {
            estimated_tokens: estimate_tokens(&text),
            text,
            strategy,
            elided_bodies,
        }
    }
}

pub fn prune(lang: Lang, source: &str, symbols: &[Symbol], opts: &PruneOptions) -> PruneResult {
    let budget = opts.max_tokens;
    if estimate_tokens(source) <= budget {
        return PruneResult::new(source.to_string(), Strategy::Full, 0);
    }

    if let Some(result) = elide_bodies(lang, source, symbols, opts) {
        return result;
    }

    // Outlines cannot preserve kept bodies. Prefer the full source over
    // silently dropping a matched keep request when elision cannot fit.
    if symbols.iter().any(|s| {
        opts.keep
            .iter()
            .any(|k| *k == s.name || *k == s.qualified_name())
    }) {
        return PruneResult::new(source.to_string(), Strategy::Full, 0);
    }

    // No symbols means an empty outline, so show the start of the file instead.
    if symbols.is_empty() {
        return PruneResult::new(truncate_lines(source, budget), Strategy::Truncated, 0);
    }

    let outline = render_outline(symbols, usize::MAX);
    if estimate_tokens(&outline) <= budget {
        return PruneResult::new(outline, Strategy::Outline, 0);
    }

    let top = render_outline(symbols, 0);
    if estimate_tokens(&top) <= budget {
        return PruneResult::new(top, Strategy::TopLevelOutline, 0);
    }

    PruneResult::new(truncate_lines(&top, budget), Strategy::Truncated, 0)
}

/// [`prune`] for a file in no supported language: the text as-is, or its
/// first lines when it does not fit.
pub fn prune_plain(source: &str, max_tokens: usize) -> PruneResult {
    if estimate_tokens(source) <= max_tokens {
        return PruneResult::new(source.to_string(), Strategy::Full, 0);
    }
    PruneResult::new(truncate_lines(source, max_tokens), Strategy::Truncated, 0)
}

struct Candidate {
    start: usize,
    end: usize,
    placeholder: String,
    saved: usize,
}

fn elide_bodies(
    lang: Lang,
    source: &str,
    symbols: &[Symbol],
    opts: &PruneOptions,
) -> Option<PruneResult> {
    let is_kept = |s: &Symbol| {
        opts.keep
            .iter()
            .any(|k| *k == s.name || *k == s.qualified_name())
    };

    // Outermost callable bodies only: anything nested inside a body (or a
    // kept symbol) disappears with it or must stay intact.
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut covered_until = 0usize;
    for sym in symbols {
        if sym.start_byte < covered_until {
            continue;
        }
        if is_kept(sym) {
            covered_until = sym.end_byte;
            continue;
        }
        if !sym.kind.is_callable() {
            continue;
        }
        let Some((start, end)) = sym.body else {
            continue;
        };
        if symbols
            .iter()
            .any(|s| s.start_byte >= start && s.end_byte <= end && is_kept(s))
        {
            continue;
        }
        covered_until = end;
        let body = &source[start..end];
        let placeholder = placeholder(lang, body, &source[end..]);
        let saved = estimate_tokens(body).saturating_sub(estimate_tokens(&placeholder));
        if saved > 0 {
            candidates.push(Candidate {
                start,
                end,
                placeholder,
                saved,
            });
        }
    }

    let needed = estimate_tokens(source).saturating_sub(opts.max_tokens);
    let total: usize = candidates.iter().map(|c| c.saved).sum();
    if candidates.is_empty() || total < needed {
        return None;
    }
    // Eliding every body may still leave the text over the budget, and the
    // full and outline texts below would be built for nothing.
    let floor = estimate_tokens(source) - total;
    if floor > opts.max_tokens {
        return None;
    }

    // Elide the largest bodies first so small helpers stay readable.
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| candidates[b].saved.cmp(&candidates[a].saved));
    let mut chosen = vec![false; candidates.len()];
    let mut saved = 0;
    for i in order {
        if saved >= needed {
            break;
        }
        chosen[i] = true;
        saved += candidates[i].saved;
    }

    let mut out = String::with_capacity(source.len());
    let mut pos = 0;
    let mut elided = 0;
    for (c, _) in candidates.iter().zip(&chosen).filter(|(_, on)| **on) {
        out.push_str(&source[pos..c.start]);
        out.push_str(&c.placeholder);
        pos = c.end;
        elided += 1;
    }
    out.push_str(&source[pos..]);

    // The estimate is additive per byte range, but verify rather than trust.
    let result = PruneResult::new(out, Strategy::ElidedBodies, elided);
    (result.estimated_tokens <= opts.max_tokens).then_some(result)
}

/// `after` is the source following the body.
fn placeholder(lang: Lang, body: &str, after: &str) -> String {
    let lines = body.lines().count().max(1);
    match lang {
        Lang::Lua => format!("--[[ {lines} lines elided ]]"),
        Lang::Python => format!("...  # {lines} lines elided"),
        Lang::GdScript => format!("pass  # {lines} lines elided"),
        Lang::Php => format!("{{ /* {lines} lines elided */ }}"),
        // Dart function_body includes async/sync modifiers and an arrow body's
        // semicolon. Keep modifiers when replacing the whole node with a block.
        Lang::Dart => {
            let modifier = ["async*", "async", "sync*"]
                .into_iter()
                .find(|prefix| body.starts_with(prefix))
                .unwrap_or("");
            format!("{modifier} {{ /* {lines} lines elided */ }}")
        }
        // A comment would also hide the `end` of `def f; x; end` and of
        // `a\n  b; end`: it is written only when the line ends with the body.
        Lang::Ruby
            if !body.contains('\n')
                || !after.split('\n').next().unwrap_or("").trim().is_empty() =>
        {
            "nil".to_string()
        }
        Lang::Ruby => format!("nil  # {lines} lines elided"),
        _ => format!("{{ /* {lines} lines elided */ }}"),
    }
}

/// One line per symbol, indented by nesting depth, including symbols up to
/// `max_depth` (0 = top-level only).
pub fn render_outline(symbols: &[Symbol], max_depth: usize) -> String {
    let mut out = String::new();
    for sym in symbols.iter().filter(|s| s.depth <= max_depth) {
        let indent = "  ".repeat(sym.depth);
        out.push_str(&format!(
            "{indent}{} [{}] L{}-{}\n",
            sym.signature,
            sym.kind.as_str(),
            sym.start_line,
            sym.end_line
        ));
    }
    out
}

const TRUNCATION_MARKER: &str = "… (truncated to fit token budget)\n";

fn truncate_lines(text: &str, budget: usize) -> String {
    let marker_tokens = estimate_tokens(TRUNCATION_MARKER);
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        if estimate_tokens(&out) + estimate_tokens(line) + marker_tokens > budget {
            break;
        }
        out.push_str(line);
    }
    // A first line over budget would leave nothing: keep what fits of it.
    if out.is_empty() {
        let tokens = if budget > marker_tokens {
            budget - marker_tokens
        } else {
            budget
        };
        let line = text.lines().next().unwrap_or("");
        // One byte of the room goes to the line break.
        let mut cut = (tokens * 4).saturating_sub(1).min(line.len());
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut > 0 {
            out.push_str(&line[..cut]);
            out.push('\n');
        }
    }
    if estimate_tokens(&out) + marker_tokens <= budget {
        out.push_str(TRUNCATION_MARKER);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::parser::parse_source;

    const SRC: &str = r#"use std::fmt;

pub struct Big;

impl Big {
    pub fn large(&self) -> u32 {
        let a = 1;
        let b = 2;
        let c = 3;
        let d = 4;
        let e = 5;
        let f = 6;
        a + b + c + d + e + f
    }

    pub fn small(&self) -> u32 {
        let x = 10;
        let y = 20;
        x + y
    }
}

fn other() {
    println!("one");
    println!("two");
    println!("three");
}
"#;

    fn run(max_tokens: usize, keep: &[&str]) -> PruneResult {
        let parsed = parse_source(Lang::Rust, SRC).unwrap();
        let opts = PruneOptions {
            max_tokens,
            keep: keep.iter().map(|s| s.to_string()).collect(),
        };
        prune(Lang::Rust, SRC, &parsed.symbols, &opts)
    }

    #[test]
    fn fits_returns_full_source() {
        let r = run(10_000, &[]);
        assert_eq!(r.strategy, Strategy::Full);
        assert_eq!(r.text, SRC);
    }

    #[test]
    fn elides_largest_body_first() {
        let full = estimate_tokens(SRC);
        let r = run(full - 20, &[]);
        assert_eq!(r.strategy, Strategy::ElidedBodies);
        assert_eq!(r.elided_bodies, 1);
        assert!(
            r.text
                .contains("pub fn large(&self) -> u32 { /* 9 lines elided */ }")
        );
        assert!(r.text.contains("let y = 20;"), "small body kept");
        assert!(r.estimated_tokens <= full - 20);
    }

    #[test]
    fn keep_protects_named_symbol() {
        let full = estimate_tokens(SRC);
        let r = run(full - 20, &["Big::large"]);
        assert_eq!(r.strategy, Strategy::ElidedBodies);
        assert!(r.text.contains("let f = 6;"));
        assert!(!r.text.contains("let y = 20;"));
    }

    #[test]
    fn keep_survives_outline_fallback_even_when_over_budget() {
        let parsed = parse_source(Lang::Rust, SRC).unwrap();
        let symbol = parsed
            .symbols
            .iter()
            .find(|s| s.qualified_name() == "Big::large")
            .unwrap();
        let (start, end) = symbol.body.unwrap();
        let body = &SRC[start..end];
        for keep in ["large", "Big::large", "Big"] {
            for budget in [0, 12, 30, 45] {
                let r = run(budget, &[keep]);
                assert!(
                    r.text.contains(body),
                    "keep {keep}, budget {budget}: {}",
                    r.text
                );
                assert_eq!(r.strategy, Strategy::Full);
                assert_eq!(r.text, SRC);
                assert_eq!(r.estimated_tokens, estimate_tokens(SRC));
                assert_eq!(r.elided_bodies, 0);
            }
        }
    }

    #[test]
    fn unmatched_keep_does_not_prevent_outline_fallback() {
        for budget in [0, 12, 30, 45] {
            let expected = run(budget, &[]);
            let actual = run(budget, &["missing"]);
            assert_eq!(actual.strategy, expected.strategy);
            assert_eq!(actual.text, expected.text);
            assert!(actual.estimated_tokens <= budget);
        }
    }

    #[test]
    fn falls_back_to_outline() {
        let r = run(45, &[]);
        assert_eq!(r.strategy, Strategy::Outline);
        assert!(
            r.text
                .contains("  pub fn small(&self) -> u32 [method] L16-20")
        );
        assert!(r.estimated_tokens <= 45);
    }

    #[test]
    fn top_level_outline_then_truncation() {
        let r = run(30, &[]);
        assert_eq!(r.strategy, Strategy::TopLevelOutline);
        assert!(!r.text.contains("small"));

        let r = run(12, &[]);
        assert_eq!(r.strategy, Strategy::Truncated);
        assert!(r.text.ends_with(TRUNCATION_MARKER));
        assert!(r.estimated_tokens <= 12);
    }

    #[test]
    fn never_exceeds_budget() {
        for budget in 0..=estimate_tokens(SRC) + 5 {
            let r = run(budget, &[]);
            assert!(
                r.estimated_tokens <= budget,
                "budget {budget}: got {} via {:?}",
                r.estimated_tokens,
                r.strategy
            );
        }
    }

    #[test]
    fn long_first_line_still_shows_something() {
        let src =
            "def run(argument_one, argument_two, argument_three, argument_four):\n    return 1\n";
        let parsed = parse_source(Lang::Python, src).unwrap();
        for budget in 1..=20 {
            let opts = PruneOptions {
                max_tokens: budget,
                keep: vec![],
            };
            let r = prune(Lang::Python, src, &parsed.symbols, &opts);
            assert!(!r.text.is_empty(), "budget {budget}");
            assert!(r.estimated_tokens <= budget, "budget {budget}: {}", r.text);
        }
    }

    #[test]
    fn multibyte_first_line_is_cut_on_a_character() {
        let top = "é".repeat(100);
        let text = truncate_lines(&top, 5);
        assert!(text.starts_with('é'));
        assert!(estimate_tokens(&text) <= 5);
    }

    #[test]
    fn file_without_symbols_shows_its_start() {
        let src = "const data = [\n1,\n2,\n];\n".repeat(50);
        let opts = PruneOptions {
            max_tokens: 30,
            keep: vec![],
        };
        let r = prune(Lang::JavaScript, &src, &[], &opts);
        assert_eq!(r.strategy, Strategy::Truncated);
        assert!(r.text.starts_with("const data = ["), "{}", r.text);
        assert!(r.estimated_tokens <= 30);
    }

    #[test]
    fn python_placeholder() {
        let src = "def f():\n    a = 1\n    b = 2\n    c = 3\n    return a + b + c\n";
        let parsed = parse_source(Lang::Python, src).unwrap();
        let opts = PruneOptions {
            max_tokens: estimate_tokens(src) - 5,
            keep: vec![],
        };
        let r = prune(Lang::Python, src, &parsed.symbols, &opts);
        assert_eq!(r.strategy, Strategy::ElidedBodies);
        assert_eq!(r.text, "def f():\n    ...  # 4 lines elided\n");
    }

    #[test]
    fn gdscript_placeholder_still_parses() {
        let src = "func f():\n\tvar a = 1\n\tvar b = 2\n\tvar c = 3\n\treturn a + b + c\n";
        let parsed = parse_source(Lang::GdScript, src).unwrap();
        let opts = PruneOptions {
            max_tokens: estimate_tokens(src) - 5,
            keep: vec![],
        };
        let r = prune(Lang::GdScript, src, &parsed.symbols, &opts);
        assert_eq!(r.strategy, Strategy::ElidedBodies);
        assert_eq!(r.text, "func f():\n\tpass  # 4 lines elided\n");
        assert!(!parse_source(Lang::GdScript, &r.text).unwrap().has_errors);
    }

    #[test]
    fn ruby_placeholder_still_parses() {
        let src = "def f(a)\n  b = a * 2\n  c = b + 3\n  d = c - 4\n  d\nend\ndef g; [1, 2, 3, 4, 5, 6, 7, 8].map { |x| x * 2 }.sum; end\n";
        let parsed = parse_source(Lang::Ruby, src).unwrap();
        let expected = "def f(a)\n  nil  # 4 lines elided\nend\ndef g; nil end\n";
        let opts = PruneOptions {
            max_tokens: estimate_tokens(expected),
            keep: vec![],
        };
        let r = prune(Lang::Ruby, src, &parsed.symbols, &opts);
        assert_eq!(r.strategy, Strategy::ElidedBodies, "{}", r.text);
        assert_eq!(r.text, expected);
        assert!(!parse_source(Lang::Ruby, &r.text).unwrap().has_errors);
    }

    #[test]
    fn ruby_placeholder_keeps_an_end_on_the_last_line_of_the_body() {
        let src = "def f\n  a = 1\n  b = 2\n  c = 3\n  b; end\ndef g\n  x\nend\n";
        let parsed = parse_source(Lang::Ruby, src).unwrap();
        let opts = PruneOptions {
            max_tokens: 6,
            keep: vec![],
        };
        let r = prune(Lang::Ruby, src, &parsed.symbols, &opts);
        if r.strategy == Strategy::ElidedBodies {
            assert!(
                !parse_source(Lang::Ruby, &r.text).unwrap().has_errors,
                "{}",
                r.text
            );
        }
    }

    #[test]
    fn keep_protects_nested_function_inside_outer_callable() {
        let src = "\
function outer() {
    function inner() {
        return 1 + 2;
    }
    function sibling() {
        const a = 1;
        const b = 2;
        const c = 3;
        const d = 4;
        const e = 5;
        const f = 6;
        return a + b + c + d + e + f;
    }
    return inner() + sibling();
}
";
        let parsed = parse_source(Lang::JavaScript, src).unwrap();
        let opts = PruneOptions {
            max_tokens: estimate_tokens(src) - 10,
            keep: vec!["inner".into()],
        };
        let r = prune(Lang::JavaScript, src, &parsed.symbols, &opts);
        assert_eq!(r.strategy, Strategy::ElidedBodies, "{}", r.text);
        assert_eq!(r.elided_bodies, 1, "{}", r.text);
        assert!(r.text.contains("return 1 + 2;"), "{}", r.text);
        assert!(!r.text.contains("const f = 6;"), "{}", r.text);

        let opts = PruneOptions {
            max_tokens: 0,
            ..opts
        };
        let r = prune(Lang::JavaScript, src, &parsed.symbols, &opts);
        assert_eq!(r.strategy, Strategy::Full);
        assert_eq!(r.text, src);
        assert_eq!(r.estimated_tokens, estimate_tokens(src));
    }
}

#[cfg(test)]
mod php_tests {
    use super::*;
    use crate::ast::parser::Lang;

    #[test]
    fn php_elided_bodies_preserve_mixed_html_and_parse() {
        let source = format!(
            "<h1>Trang</h1><?php function answer() {{ {} }} ?><footer>Cuối</footer>",
            "echo 1;\n".repeat(80)
        );
        let parsed = crate::ast::parser::parse_source(Lang::Php, &source).unwrap();
        assert!(!parsed.has_errors);
        let result = prune(
            Lang::Php,
            &source,
            &parsed.symbols,
            &PruneOptions {
                max_tokens: 80,
                keep: Vec::new(),
            },
        );
        assert_eq!(result.strategy, Strategy::ElidedBodies);
        assert!(result.text.contains("<h1>Trang</h1>"));
        assert!(result.text.contains("<footer>Cuối</footer>"));
        assert!(
            !crate::ast::parser::parse_source(Lang::Php, &result.text)
                .unwrap()
                .has_errors,
            "{}",
            result.text
        );
    }
}

#[cfg(test)]
mod lua_tests {
    use super::*;
    use crate::ast::parser::parse_source;

    #[test]
    fn lua_elided_bodies_keep_end_and_table_syntax() {
        for template in [
            "function f() BODY end",
            "local f = function() BODY end",
            "local M = { f = function() BODY end }",
        ] {
            let source = template.replace("BODY", &"print('hello')\n".repeat(60));
            let parsed = parse_source(Lang::Lua, &source).unwrap();
            assert!(!parsed.has_errors);
            let result = prune(
                Lang::Lua,
                &source,
                &parsed.symbols,
                &PruneOptions {
                    max_tokens: 80,
                    keep: Vec::new(),
                },
            );
            assert_eq!(result.strategy, Strategy::ElidedBodies);
            assert!(
                !parse_source(Lang::Lua, &result.text).unwrap().has_errors,
                "{}",
                result.text
            );
        }
    }
}

#[cfg(test)]
mod kotlin_tests {
    use super::*;

    #[test]
    fn kotlin_pruned_block_and_expression_bodies_parse() {
        for source in [
            format!(
                "fun answer(): Int {{ {} return 1\n}}",
                "println(1)\n".repeat(100)
            ),
            format!("fun answer(): Int = {}1", "1 + ".repeat(100)),
        ] {
            let parsed = crate::ast::parser::parse_source(Lang::Kotlin, &source).unwrap();
            assert!(!parsed.has_errors);
            let result = prune(
                Lang::Kotlin,
                &source,
                &parsed.symbols,
                &PruneOptions {
                    max_tokens: 80,
                    ..Default::default()
                },
            );
            assert_eq!(result.strategy, Strategy::ElidedBodies);
            assert!(
                !crate::ast::parser::parse_source(Lang::Kotlin, &result.text)
                    .unwrap()
                    .has_errors,
                "{}",
                result.text
            );
        }
    }
}

#[cfg(test)]
mod swift_tests {
    use super::*;

    #[test]
    fn swift_pruned_function_and_method_bodies_parse() {
        for source in [
            format!(
                "/// Documentation\n@discardableResult\nfunc answer() -> Int {{ {} return 1\n}}",
                "print(1)\n".repeat(100)
            ),
            format!(
                "struct Counter {{ var count: Int {{ return 1 }}; func answer() -> Int {{ {} return count\n}} }}",
                "print(1)\n".repeat(100)
            ),
            format!(
                "class Counter {{ init() {{ {} }} }}",
                "print(1)\n".repeat(100)
            ),
            format!(
                "class Counter {{ deinit {{ {} }} }}",
                "print(1)\n".repeat(100)
            ),
            format!(
                "struct Counter {{ subscript(i: Int) -> Int {{ {} return i\n}} }}",
                "print(1)\n".repeat(100)
            ),
        ] {
            let parsed = crate::ast::parser::parse_source(Lang::Swift, &source).unwrap();
            assert!(!parsed.has_errors);
            let result = prune(
                Lang::Swift,
                &source,
                &parsed.symbols,
                &PruneOptions {
                    max_tokens: 80,
                    ..Default::default()
                },
            );
            assert_eq!(result.strategy, Strategy::ElidedBodies);
            assert!(
                !crate::ast::parser::parse_source(Lang::Swift, &result.text)
                    .unwrap()
                    .has_errors,
                "{}",
                result.text
            );
        }
    }
}

#[cfg(test)]
mod dart_tests {
    use super::*;
    use crate::ast::parser::{first_syntax_error, parse_source};

    #[test]
    fn dart_pruned_block_arrow_async_and_constructor_bodies_parse() {
        for source in [
            format!("int answer() {{ {} return 1; }}", "print(1);\n".repeat(100)),
            format!("int answer() => {};", "1 + ".repeat(100) + "1"),
            format!(
                "Future<int> answer() async {{ {} return 1; }}",
                "print(1);\n".repeat(100)
            ),
            format!(
                "class Vault {{ Vault() {{ {} }} }}",
                "print(1);\n".repeat(100)
            ),
            format!(
                "class Vault {{ int get answer => {}; }}",
                "1 + ".repeat(100) + "1"
            ),
        ] {
            let parsed = parse_source(Lang::Dart, &source).unwrap();
            assert!(
                !parsed.has_errors,
                "{:?}",
                first_syntax_error(Lang::Dart, &source)
            );
            let result = prune(
                Lang::Dart,
                &source,
                &parsed.symbols,
                &PruneOptions {
                    max_tokens: 80,
                    keep: vec![],
                },
            );
            assert_eq!(result.strategy, Strategy::ElidedBodies, "{}", result.text);
            assert!(
                !parse_source(Lang::Dart, &result.text).unwrap().has_errors,
                "{}",
                result.text
            );
        }
    }
}
