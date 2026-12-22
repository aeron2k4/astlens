//! Regex search over workspace files, annotated with the enclosing symbol.

use std::path::Path;
use std::sync::Arc;

use regex::Regex;
use serde::Serialize;

use super::cache::ParseCache;
use super::{
    DEFAULT_MAX_FILES, MAX_EXCERPT_CHARS, enclosing_symbol, files_under_cached, line_excerpt,
    slash_path,
};
use crate::ast::parser::Lang;

/// Maximum size for in-memory text reads outside text search.
pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Hard memory bound for a whole-file text search, independent of line length.
const MAX_SEARCH_BYTES: u64 = 32 * 1024 * 1024;
/// Bytes inspected for a NUL to detect binary files.
pub(super) const BINARY_SNIFF_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct TextHit {
    pub path: String,
    pub line: usize,
    /// Trimmed source line.
    pub text: String,
    /// Qualified name of the innermost enclosing symbol (source files only).
    pub enclosing: Option<String>,
    /// With [`TextOptions::context`], the numbered lines around the hit and
    /// the hit's own line, indentation kept, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<(usize, String)>,
}

#[derive(Debug, Clone)]
pub struct TextOptions {
    /// Upper bound on files walked, to keep huge repositories responsive.
    pub max_files: usize,
    /// Number of hits to keep; the others are only counted.
    pub limit: usize,
    /// Lines to return before and after each kept hit.
    pub context: usize,
}

impl Default for TextOptions {
    fn default() -> Self {
        TextOptions {
            max_files: DEFAULT_MAX_FILES,
            limit: usize::MAX,
            context: 0,
        }
    }
}

/// Result of [`search_text`].
#[derive(Debug, Clone)]
pub struct TextHits {
    /// The first `limit` hits.
    pub hits: Vec<TextHit>,
    /// Matching lines in all files, kept or not.
    pub total: usize,
    /// The walk stopped at `max_files`, so later files were not searched.
    pub truncated: bool,
    /// Files skipped for not being valid UTF-8.
    pub not_utf8: usize,
    /// Files skipped for exceeding the whole-file search memory bound.
    pub oversized: usize,
}

/// Lines matching `re` in text files under `dir`, one hit per line, sorted by
/// path and line. Binary and non-UTF-8 files are skipped. Large files are
/// searched with whole-file regex semantics up to [`MAX_SEARCH_BYTES`]; files
/// above that bound are counted in [`TextHits::oversized`]. Only the first
/// `limit` hits are kept and annotated; the rest are just counted.
pub fn search_text(
    root: &Path,
    dir: &Path,
    cache: &ParseCache,
    re: &Regex,
    opts: &TextOptions,
) -> TextHits {
    let (mut files, truncated) = files_under_cached(root, dir, opts.max_files, cache);
    files.sort();
    let mut hits = Vec::new();
    let mut total = 0;
    let mut not_utf8 = 0;
    let mut oversized = 0;
    for rel in files {
        let abs = root.join(&rel);
        let source = match read_text_bounded(&abs, MAX_SEARCH_BYTES) {
            Ok(source) => source,
            Err(Unread::NotUtf8) => {
                not_utf8 += 1;
                continue;
            }
            Err(Unread::Oversized) => {
                oversized += 1;
                continue;
            }
            Err(Unread::Other) => continue,
        };
        let path: Arc<str> = slash_path(&rel).into();
        let remaining = TextOptions {
            limit: opts.limit.saturating_sub(hits.len()),
            ..opts.clone()
        };
        let result = find_in_source(path, &source, re, &remaining);
        total += result.matched;

        // Text and symbols only for the hits returned, so the walk stays cheap.
        let parsed = if result.found.is_empty() {
            None
        } else {
            Lang::from_path(&abs).and_then(|_| cache.get(&abs).ok())
        };
        for candidate in result.found {
            // Not valid here means the file changed since the search read it.
            let Some(text) = Some(source.as_str()).filter(|s| s.is_char_boundary(candidate.byte))
            else {
                continue;
            };
            hits.push(TextHit {
                path: candidate.path.to_string(),
                line: candidate.line,
                text: line_excerpt(text, candidate.byte),
                enclosing: parsed
                    .as_ref()
                    .and_then(|f| enclosing_symbol(&f.parsed.symbols, candidate.byte))
                    .map(|s| s.qualified_name()),
                context: context_lines(text, candidate.byte, candidate.line, opts.context),
            });
        }
    }
    TextHits {
        hits,
        total,
        truncated,
        not_utf8,
        oversized,
    }
}

struct FileSearch {
    matched: usize,
    found: Vec<HitCandidate>,
}

struct HitCandidate {
    path: Arc<str>,
    line: usize,
    byte: usize,
}

fn find_in_source(path: Arc<str>, source: &str, re: &Regex, opts: &TextOptions) -> FileSearch {
    if source.is_empty() {
        return FileSearch {
            matched: 0,
            found: Vec::new(),
        };
    }
    let mut found = Vec::new();
    let mut matched = 0;
    let mut last_line = 0;
    let mut line = 1;
    let mut counted = 0;
    for m in re.find_iter(source) {
        if m.start() == source.len() && source.ends_with('\n') {
            break;
        }
        // Carried on from the end of the previous match, so a run of
        // matches inside one line does not rescan that line each time.
        if m.start() > counted {
            line += source[counted..m.start()].matches('\n').count();
        }
        if last_line != line {
            last_line = line;
            matched += 1;
            if found.len() < opts.limit {
                found.push(HitCandidate {
                    path: Arc::clone(&path),
                    line,
                    byte: m.start(),
                });
            }
        }
        if m.end() > m.start() {
            let from = counted.max(m.start());
            if m.end() > from {
                line += source[from..m.end()].matches('\n').count();
            }
        }
        counted = counted.max(m.end());
    }
    FileSearch { matched, found }
}

/// The lines from `n` before the one holding `byte` (number `line`) to `n`
/// after it, without their line breaks and cut to [`MAX_EXCERPT_CHARS`].
fn context_lines(source: &str, byte: usize, line: usize, n: usize) -> Vec<(usize, String)> {
    if n == 0 {
        return Vec::new();
    }
    let start = source[..byte].rfind('\n').map_or(0, |i| i + 1);
    let mut first = start;
    let mut first_line = line;
    // `first > 0` only fails when the file changed since `line` was counted.
    while first_line > 1 && first > 0 && line - first_line < n {
        first = source[..first - 1].rfind('\n').map_or(0, |i| i + 1);
        first_line -= 1;
    }
    source[first..]
        .split_inclusive('\n')
        .take(line - first_line + n + 1)
        .enumerate()
        .map(|(i, text)| {
            let text = text.trim_end_matches(['\n', '\r']);
            let text = match text.char_indices().nth(MAX_EXCERPT_CHARS) {
                Some((cut, _)) => format!("{}…", &text[..cut]),
                None => text.to_string(),
            };
            (first_line + i, text)
        })
        .collect()
}

/// Why a file was left out of a search. Binary files are not worth reporting,
/// so they count as `Other`, like files that cannot be read.
pub(super) enum Unread {
    NotUtf8,
    Oversized,
    Other,
}

#[cfg(test)]
fn read_text(path: &Path) -> Result<String, Unread> {
    read_text_bounded(path, MAX_FILE_BYTES)
}

fn read_text_bounded(path: &Path, max_bytes: u64) -> Result<String, Unread> {
    let meta = std::fs::metadata(path).map_err(|_| Unread::Other)?;
    if !meta.is_file() {
        return Err(Unread::Other);
    }
    if meta.len() > max_bytes {
        return Err(Unread::Oversized);
    }
    let file = std::fs::File::open(path).map_err(|_| Unread::Other)?;
    read_text_file(file, max_bytes)
}

/// Read a file that was already opened and checked by the caller.
pub(super) fn read_text_file(file: std::fs::File, max_bytes: u64) -> Result<String, Unread> {
    use std::io::Read as _;
    let meta = file.metadata().map_err(|_| Unread::Other)?;
    if !meta.is_file() {
        return Err(Unread::Other);
    }
    if meta.len() > max_bytes {
        return Err(Unread::Oversized);
    }
    let limit = max_bytes + 1;
    let mut bytes = Vec::with_capacity(meta.len().min(limit) as usize);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| Unread::Other)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Unread::Oversized);
    }
    if bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0) {
        return Err(Unread::Other);
    }
    String::from_utf8(bytes).map_err(|_| Unread::NotUtf8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_lines_with_enclosing_symbol() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "// TODO: top\nfn run() {\n    // TODO inside TODO\n}\n",
        )
        .unwrap();
        fs::write(root.join("notes.md"), "intro\n- TODO docs\n").unwrap();
        fs::write(root.join("blob.bin"), b"TODO\0\0").unwrap();
        fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        fs::create_dir_all(root.join("ignored")).unwrap();
        fs::write(root.join("ignored/x.rs"), "// TODO\n").unwrap();

        let cache = ParseCache::default();
        let re = Regex::new("TODO").unwrap();
        let hits = search_text(root, root, &cache, &re, &TextOptions::default());
        let found: Vec<_> = hits
            .hits
            .iter()
            .map(|h| (h.path.as_str(), h.line, h.enclosing.as_deref()))
            .collect();
        assert_eq!(
            found,
            [
                ("notes.md", 2, None),
                ("src/lib.rs", 1, None),
                ("src/lib.rs", 3, Some("run")),
            ]
        );
        assert_eq!(hits.hits[2].text, "// TODO inside TODO");

        let only_src = search_text(
            root,
            &root.join("src"),
            &cache,
            &re,
            &TextOptions::default(),
        );
        assert_eq!(only_src.total, 2);
    }

    #[test]
    fn limit_keeps_the_first_hits_and_counts_all() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn x() {\n    // hit\n    // hit\n}\n").unwrap();
        fs::write(root.join("b.rs"), "// hit\n").unwrap();

        let opts = TextOptions {
            limit: 2,
            ..Default::default()
        };
        let cache = ParseCache::default();
        let found = search_text(root, root, &cache, &Regex::new("hit").unwrap(), &opts);
        assert_eq!(found.total, 3);
        let kept: Vec<_> = found
            .hits
            .iter()
            .map(|h| (h.path.as_str(), h.line, h.enclosing.as_deref()))
            .collect();
        assert_eq!(kept, [("a.rs", 2, Some("x")), ("a.rs", 3, Some("x"))]);
        // The file past the limit was not parsed.
        assert_eq!(cache.stats().parses, 1);
    }

    #[test]
    fn read_text_skips_files_over_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        fs::write(&path, vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();

        assert!(matches!(read_text(&path), Err(Unread::Oversized)));
    }

    #[test]
    fn large_files_preserve_whole_file_regex_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let source = format!(
            "header\n{}\nneedle\nfoo\nbar\nend",
            "x".repeat(MAX_FILE_BYTES as usize)
        );
        fs::write(&path, &source).unwrap();
        let cache = ParseCache::default();
        for pattern in [
            r"\Aneedle",
            r"\Aheader",
            r"needle\z",
            r"end\z",
            "foo\nbar",
            r"foo\s+bar",
        ] {
            let re = Regex::new(pattern).unwrap();
            let opts = TextOptions {
                context: 1,
                ..Default::default()
            };
            let expected = find_in_source(Arc::from("large.txt"), &source, &re, &opts);
            let actual = search_text(dir.path(), &path, &cache, &re, &opts);
            assert_eq!(actual.total, expected.matched, "{pattern}");
            assert_eq!(actual.oversized, 0);
            assert_eq!(
                actual.hits.iter().map(|h| h.line).collect::<Vec<_>>(),
                expected.found.iter().map(|h| h.line).collect::<Vec<_>>(),
                "{pattern}"
            );
        }
    }

    #[test]
    fn large_file_results_obey_the_global_limit_with_context() {
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            "before\nhit\nafter\nhit\n{}",
            "x".repeat(MAX_FILE_BYTES as usize)
        );
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(dir.path().join(name), &source).unwrap();
        }
        let cache = ParseCache::default();
        let re = Regex::new("hit").unwrap();
        let opts = TextOptions {
            limit: 1,
            context: 1,
            ..Default::default()
        };
        let result = search_text(dir.path(), dir.path(), &cache, &re, &opts);
        assert_eq!(result.total, 6);
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].path, "a.txt");
        assert_eq!(
            result.hits[0].context,
            [(1, "before".into()), (2, "hit".into()), (3, "after".into())]
        );
        let result = search_text(
            dir.path(),
            dir.path(),
            &cache,
            &re,
            &TextOptions { limit: 0, ..opts },
        );
        assert_eq!(result.total, 6);
        assert!(result.hits.is_empty());
    }

    #[test]
    fn oversized_newline_free_files_are_reported_without_reading_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.txt");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_SEARCH_BYTES + 1).unwrap();
        let result = search_text(
            dir.path(),
            &path,
            &ParseCache::default(),
            &Regex::new("needle").unwrap(),
            &TextOptions::default(),
        );
        assert_eq!(result.oversized, 1);
        assert_eq!(result.total, 0);
        assert!(result.hits.is_empty());
    }

    #[test]
    fn context_stops_at_the_ends_of_the_file() {
        let src = "one\r\ntwo\r\nthree";
        assert_eq!(
            context_lines(src, 0, 1, 3),
            [(1, "one".into()), (2, "two".into()), (3, "three".into())]
        );
        assert_eq!(
            context_lines(src, src.len() - 2, 3, 1),
            [(2, "two".into()), (3, "three".into())]
        );
        assert!(context_lines(src, 0, 1, 0).is_empty());
    }

    #[test]
    fn multiline_matches_keep_later_line_numbers_accurate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.rs"), "fn\nalpha() { target(); }\ntarget();\n").unwrap();
        fs::write(root.join("empty.rs"), "").unwrap();

        let cache = ParseCache::default();
        let re = Regex::new(r"fn\s+\w+|target").unwrap();
        let found = search_text(root, root, &cache, &re, &TextOptions::default());
        let lines: Vec<_> = found
            .hits
            .iter()
            .map(|h| (h.path.as_str(), h.line, h.enclosing.as_deref()))
            .collect();
        assert_eq!(
            lines,
            [
                ("a.rs", 1, Some("alpha")),
                ("a.rs", 2, Some("alpha")),
                ("a.rs", 3, None),
            ]
        );
        assert_eq!(found.total, 3);

        let empty_hits = search_text(
            root,
            &root.join("empty.rs"),
            &cache,
            &Regex::new("^|$").unwrap(),
            &TextOptions::default(),
        );
        assert_eq!(empty_hits.total, 0);
        assert!(empty_hits.hits.is_empty());
    }

    #[test]
    fn end_of_line_anchor_does_not_add_a_phantom_line_at_eof() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("with_nl.txt"), "a\nb\n").unwrap();
        fs::write(root.join("no_nl.txt"), "a\nb").unwrap();

        let cache = ParseCache::default();
        let opts = TextOptions {
            context: 1,
            ..Default::default()
        };
        for file in ["with_nl.txt", "no_nl.txt"] {
            for pat in ["(?m)$", r"\z"] {
                let found = search_text(
                    root,
                    &root.join(file),
                    &cache,
                    &Regex::new(pat).unwrap(),
                    &opts,
                );
                for hit in &found.hits {
                    assert!(
                        hit.context.iter().any(|(n, _)| *n == hit.line),
                        "{file} {pat}: missing line {} in {:?}",
                        hit.line,
                        hit.context
                    );
                }
                if pat == "(?m)$" {
                    assert_eq!(found.total, 2, "{file} {pat}");
                }
            }
        }
    }
}
