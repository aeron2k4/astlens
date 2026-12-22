//! Symbols touched by a git diff: which definitions were added, modified or
//! removed, instead of raw hunks.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use super::{text, worktree::WorktreeRoot};
use crate::ast::parser::{self, Lang, ParsedFile, SymbolKind};
use crate::git;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Added,
    Modified,
    Removed,
}

impl Change {
    pub fn as_str(self) -> &'static str {
        match self {
            Change::Added => "added",
            Change::Modified => "modified",
            Change::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolChange {
    pub change: Change,
    pub kind: SymbolKind,
    pub qualified_name: String,
    /// Line range on the new side, or on the old side for removed symbols.
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChanges {
    pub path: String,
    pub symbols: Vec<SymbolChange>,
    /// Changed lines that lie outside every symbol (imports, top-level code,
    /// comments), or every changed line when the file is not parsed.
    pub other_lines: usize,
    /// False when the language is unsupported or a side could not be read.
    pub parsed: bool,
    /// The working-tree read was skipped for an unsafe path or an unavailable count.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped_worktree: bool,
}

/// Where the two sides of the comparison come from.
#[derive(Debug, Clone, Copy)]
pub struct DiffSpec<'a> {
    /// Revision of the old side, e.g. `HEAD` or `main`.
    pub base: &'a str,
    /// Compare the index instead of the working tree with `base`.
    pub staged: bool,
}

/// Symbols added, modified or removed under `root` between `spec.base` and
/// the working tree (or index), one entry per changed file, sorted by path.
/// Untracked files count as added when comparing the working tree.
pub fn changed_symbols(root: &Path, spec: DiffSpec<'_>) -> Result<Vec<FileChanges>> {
    let diffs = git::diff(root, spec.base, spec.staged)?;
    // Stage-only and historical comparisons use Git blobs, not worktree paths.
    let worktree = (!spec.staged).then(|| WorktreeRoot::new(root)).flatten();
    let mut out: Vec<FileChanges> = diffs
        .iter()
        .map(|d| file_changes(root, spec, d, worktree.as_ref(), None))
        .collect::<Result<_>>()?;
    if !spec.staged {
        for path in git::untracked(root)? {
            let Some(mut file) = worktree
                .as_ref()
                .and_then(|tree| tree.open(Path::new(&path)))
            else {
                out.push(skipped_untracked(path));
                continue;
            };
            let Some(lines) = count_lines(&mut file) else {
                out.push(skipped_untracked(path));
                continue;
            };
            if file.seek(SeekFrom::Start(0)).is_err() {
                out.push(skipped_untracked(path));
                continue;
            }
            let diff = git::FileDiff {
                path,
                old: Vec::new(),
                new: vec![(1, lines)],
                added: true,
                deleted: false,
            };
            // The same handle is used for the line count and parsing, so a
            // rename between the two cannot substitute a different file.
            out.push(file_changes(
                root,
                spec,
                &diff,
                worktree.as_ref(),
                Some(file),
            )?);
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn skipped_untracked(path: String) -> FileChanges {
    FileChanges {
        path,
        symbols: Vec::new(),
        other_lines: 0,
        parsed: false,
        skipped_worktree: true,
    }
}

// Bound line counting as well as parsing, including sparse or concurrently
// growing untracked files. Files exceeding this budget have an unknown count.
const MAX_COUNT_BYTES: u64 = 32 * 1024 * 1024;

/// Count a regular, already opened file in bounded pieces. A binary file has
/// zero text lines; a failed or oversized read has an unknown count.
fn count_lines(file: &mut File) -> Option<usize> {
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_COUNT_BYTES {
        return None;
    }
    let mut buf = vec![0u8; 64 * 1024];
    let (mut lines, mut first, mut ends_in_break) = (0, true, true);
    let mut bounded = file.take(MAX_COUNT_BYTES + 1);
    loop {
        let n = match bounded.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if bounded.limit() == 0 {
            return None;
        }
        let chunk = &buf[..n];
        // The same sniff as a text search: a NUL near the start is a binary.
        if std::mem::take(&mut first) && chunk[..n.min(text::BINARY_SNIFF_BYTES)].contains(&0) {
            return Some(0);
        }
        lines += memchr::memchr_iter(b'\n', chunk).count();
        ends_in_break = chunk.ends_with(b"\n");
    }
    // A last line without a line break is a line too.
    Some(lines + usize::from(!ends_in_break))
}

fn file_changes(
    root: &Path,
    spec: DiffSpec<'_>,
    diff: &git::FileDiff,
    worktree: Option<&WorktreeRoot>,
    untracked: Option<File>,
) -> Result<FileChanges> {
    let changed_lines: usize = diff.old.iter().chain(&diff.new).map(|&(_, n)| n).sum();
    let unparsed = FileChanges {
        path: diff.path.clone(),
        symbols: Vec::new(),
        other_lines: changed_lines,
        parsed: false,
        skipped_worktree: false,
    };
    let path = Path::new(&diff.path);
    if Lang::from_path(path).is_none() {
        return Ok(unparsed);
    }
    let old = if diff.added {
        Some(String::new())
    } else {
        git::show(root, spec.base, &diff.path)?
    };
    let new = if diff.deleted {
        Some(String::new())
    } else if spec.staged {
        git::show(root, "", &diff.path)?
    } else {
        let Some(file) = untracked.or_else(|| worktree.and_then(|tree| tree.open(path))) else {
            return Ok(FileChanges {
                skipped_worktree: true,
                ..unparsed
            });
        };
        text::read_text_file(file, text::MAX_FILE_BYTES).ok()
    };
    let (Some(old), Some(new)) = (old, new) else {
        return Ok(unparsed);
    };
    // The same bound as every other tool: past it parsing costs too much.
    if old.len().max(new.len()) as u64 > text::MAX_FILE_BYTES {
        return Ok(unparsed);
    }
    let (old_source, new_source) = (old, new);
    let (Ok(old), Ok(new)) = (
        parser::parse_path(path, &old_source),
        parser::parse_path(path, &new_source),
    ) else {
        return Ok(unparsed);
    };
    // A symbol missing from a cut-off list would read as removed or added.
    if old.incomplete || new.incomplete {
        return Ok(unparsed);
    }

    let (old_touched, old_other) = touched(&old, &old_source, &diff.old);
    let (new_touched, new_other) = touched(&new, &new_source, &diff.new);
    let key =
        |p: &ParsedFile, i: usize| (p.symbols[i].qualified_name(), p.symbols[i].kind.as_str());
    let mut old_matches = vec![None; old.symbols.len()];
    let mut new_matches = vec![None; new.symbols.len()];
    let mut groups: BTreeMap<_, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for i in 0..old.symbols.len() {
        groups.entry(key(&old, i)).or_default().0.push(i);
    }
    for j in 0..new.symbols.len() {
        groups.entry(key(&new, j)).or_default().1.push(j);
    }
    // Match unchanged signatures first so removing an overload cannot steal
    // another overload's identity. Then pair remaining definitions one-to-one
    // by name and kind, preserving modifications to the signature itself.
    for (old_indices, new_indices) in groups.values() {
        for exact_signature in [true, false] {
            for &j in new_indices {
                if new_matches[j].is_some() {
                    continue;
                }
                if let Some(&i) = old_indices.iter().find(|&&i| {
                    old_matches[i].is_none()
                        && (!exact_signature
                            || old.symbols[i].signature == new.symbols[j].signature)
                }) {
                    old_matches[i] = Some(j);
                    new_matches[j] = Some(i);
                }
            }
        }
    }

    // A matched pair shares its old index; additions have separate identities.
    let mut found: BTreeMap<(String, &str, usize), SymbolChange> = BTreeMap::new();
    for i in new_touched {
        let (name, kind) = key(&new, i);
        let k = (name, kind, new_matches[i].unwrap_or(old.symbols.len() + i));
        let change = if new_matches[i].is_some() {
            Change::Modified
        } else {
            Change::Added
        };
        let s = &new.symbols[i];
        found.entry(k.clone()).or_insert(SymbolChange {
            change,
            kind: s.kind,
            qualified_name: k.0,
            start_line: s.start_line,
            end_line: s.end_line,
        });
    }
    for i in old_touched {
        let (name, kind) = key(&old, i);
        let k = (name, kind, i);
        if found.contains_key(&k) {
            continue;
        }
        let (change, s) = match old_matches[i] {
            Some(j) => (Change::Modified, &new.symbols[j]),
            None => (Change::Removed, &old.symbols[i]),
        };
        found.insert(
            k.clone(),
            SymbolChange {
                change,
                kind: s.kind,
                qualified_name: k.0,
                start_line: s.start_line,
                end_line: s.end_line,
            },
        );
    }
    // A symbol added or removed as a whole implies its members were too.
    let whole: Vec<String> = found
        .values()
        .filter(|c| c.change != Change::Modified)
        .map(|c| format!("{}::", c.qualified_name))
        .collect();
    let mut symbols: Vec<SymbolChange> = found
        .into_values()
        .filter(|c| {
            !whole
                .iter()
                .any(|w| c.qualified_name.starts_with(w.as_str()))
        })
        .collect();
    symbols.sort_by(|a, b| {
        a.change
            .cmp(&b.change)
            .then(a.start_line.cmp(&b.start_line))
    });
    Ok(FileChanges {
        path: diff.path.clone(),
        symbols,
        other_lines: old_other + new_other,
        parsed: true,
        skipped_worktree: false,
    })
}

/// Indices of the innermost symbols holding a changed line, and the number
/// of changed lines outside every symbol. A symbol's lines include the doc
/// comments and attributes directly above it; blank and closing-delimiter
/// lines are ignored.
fn touched(parsed: &ParsedFile, source: &str, ranges: &[(usize, usize)]) -> (Vec<usize>, usize) {
    let lines: Vec<&str> = source.lines().collect();
    let first_lines: Vec<usize> = parsed
        .symbols
        .iter()
        .map(|s| parser::line_number(source, parser::symbol_start(parsed, source, s)))
        .collect();
    let mut hit = vec![false; parsed.symbols.len()];
    let mut other = 0;
    for &(start, count) in ranges {
        for line in start..start.saturating_add(count) {
            if lines
                .get(line.wrapping_sub(1))
                .is_none_or(|l| insignificant(l))
            {
                continue;
            }
            let innermost = parsed
                .symbols
                .iter()
                .enumerate()
                .filter(|&(i, s)| first_lines[i] <= line && line <= s.end_line)
                .max_by_key(|(_, s)| s.depth);
            match innermost {
                Some((i, _)) => hit[i] = true,
                None => other += 1,
            }
        }
    }
    let indices = hit
        .iter()
        .enumerate()
        .filter_map(|(i, &h)| h.then_some(i))
        .collect();
    (indices, other)
}

/// Blank lines and lines of closing delimiters only (`}`, `});`, `]`).
/// Diffs often match such a line from one block with an identical line of
/// another, which would mark the wrong symbol as changed.
fn insignificant(line: &str) -> bool {
    line.trim()
        .chars()
        .all(|c| matches!(c, '}' | ')' | ']' | ';' | ','))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn count_lines_matches_str_lines_and_skips_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        // More than one piece, so a count across their boundary is covered.
        let long = "line\n".repeat(40_000);
        for text in ["", "a", "a\n", "a\n\nb", "a\r\nb\r\n", long.as_str()] {
            fs::write(&path, text).unwrap();
            assert_eq!(
                count_lines(&mut File::open(&path).unwrap()),
                Some(text.lines().count()),
                "{text:?}"
            );
        }
        fs::write(&path, b"\x7fELF\0\0\n\n\n").unwrap();
        assert_eq!(count_lines(&mut File::open(&path).unwrap()), Some(0));
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_COUNT_BYTES + 1)
            .unwrap();
        assert_eq!(count_lines(&mut File::open(&path).unwrap()), None);
    }

    fn summary(files: &[FileChanges]) -> Vec<(String, String, String, usize)> {
        files
            .iter()
            .flat_map(|f| {
                f.symbols.iter().map(|s| {
                    (
                        f.path.clone(),
                        s.change.as_str().to_string(),
                        s.qualified_name.clone(),
                        s.start_line,
                    )
                })
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn skips_worktree_symlinks_but_preserves_staged_blob_reads() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        let outside = dir.path().join("outside.rs");
        fs::write(&outside, "fn external_secret() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("src/tracked.rs"), "fn original() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        fs::write(root.join("src/tracked.rs"), "fn staged_only() {}\n").unwrap();
        git(&root, &["add", "src/tracked.rs"]);
        fs::remove_file(root.join("src/tracked.rs")).unwrap();
        symlink(&outside, root.join("src/tracked.rs")).unwrap();
        symlink(&outside, root.join("leak.rs")).unwrap();
        fs::write(root.join("legit.rs"), "fn valid_untracked() {}\n").unwrap();
        symlink(root.join("legit.rs"), root.join("alias.rs")).unwrap();
        let big = File::create(root.join("huge.rs")).unwrap();
        big.set_len(MAX_COUNT_BYTES + 1).unwrap();
        drop(big);

        let files = changed_symbols(
            &root,
            DiffSpec {
                base: "HEAD",
                staged: false,
            },
        )
        .unwrap();
        assert!(
            files
                .iter()
                .any(|f| f.path == "src/tracked.rs" && f.skipped_worktree)
        );
        for name in ["leak.rs", "alias.rs", "huge.rs"] {
            let file = files.iter().find(|f| f.path == name).unwrap();
            assert!(file.skipped_worktree && !file.parsed);
            assert!(file.symbols.is_empty());
        }
        let all = summary(&files);
        assert!(all.iter().any(|s| s.2 == "valid_untracked"));
        assert!(!all.iter().any(|s| s.2 == "external_secret"));
        assert!(!all.iter().any(|s| s.0 == "alias.rs"));

        let staged = changed_symbols(
            &root,
            DiffSpec {
                base: "HEAD",
                staged: true,
            },
        )
        .unwrap();
        assert_eq!(staged.len(), 1);
        assert!(staged[0].parsed && !staged[0].skipped_worktree);
        assert!(summary(&staged).iter().any(|s| s.2 == "staged_only"));
        assert!(!summary(&staged).iter().any(|s| s.2 == "external_secret"));

        // Verify the MCP Workspace formatter marks paths skipped rather than
        // reporting zero fake line counts or hiding them.
        let ws = crate::mcp::Workspace::new(&root).unwrap();
        let result = ws.changed_symbols("HEAD", false).unwrap();
        for name in ["leak.rs", "alias.rs", "huge.rs"] {
            assert!(
                result.contains(&format!("{name} (not parsed): working-tree read skipped")),
                "{result}"
            );
        }
        assert!(!result.contains("external_secret"), "{result}");
    }

    #[test]
    fn reports_added_modified_and_removed_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "use std::fmt;\n\nfn keep() {}\n\nfn edit() {\n    1;\n}\n\nfn gone() {}\n",
        )
        .unwrap();
        fs::write(root.join("notes.md"), "a\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        fs::write(
            root.join("src/lib.rs"),
            "use std::io;\n\nfn keep() {}\n\nfn edit() {\n    2;\n}\n\nfn fresh() {}\n",
        )
        .unwrap();
        fs::write(root.join("notes.md"), "b\n").unwrap();
        fs::write(root.join("src/new.py"), "def hello():\n    pass\n").unwrap();

        let spec = DiffSpec {
            base: "HEAD",
            staged: false,
        };
        let files = changed_symbols(root, spec).unwrap();
        assert_eq!(
            summary(&files),
            [
                ("src/lib.rs".into(), "added".into(), "fresh".into(), 9),
                ("src/lib.rs".into(), "modified".into(), "edit".into(), 5),
                ("src/lib.rs".into(), "removed".into(), "gone".into(), 9),
                ("src/new.py".into(), "added".into(), "hello".into(), 1),
            ]
        );
        let notes = files.iter().find(|f| f.path == "notes.md").unwrap();
        assert!(!notes.parsed);
        assert_eq!(notes.other_lines, 2);
        let lib = files.iter().find(|f| f.path == "src/lib.rs").unwrap();
        assert_eq!(lib.other_lines, 2); // the `use` line on each side

        // Only staged changes: nothing staged yet.
        let staged = DiffSpec {
            base: "HEAD",
            staged: true,
        };
        assert!(changed_symbols(root, staged).unwrap().is_empty());
        git(root, &["add", "src/new.py"]);
        assert_eq!(
            summary(&changed_symbols(root, staged).unwrap()),
            [("src/new.py".into(), "added".into(), "hello".into(), 1)]
        );

        let bad = DiffSpec {
            base: "no-such-ref",
            staged: false,
        };
        assert!(changed_symbols(root, bad).is_err());
    }

    #[test]
    fn ignores_blank_lines_and_members_of_added_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(
            root.join("lib.rs"),
            "struct S;\n\nimpl S {\n    fn a(&self) {}\n}\n",
        )
        .unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        // A documented method added after a blank line inside `impl S`, and a
        // new function whose nested constant is new by definition.
        fs::write(
            root.join("lib.rs"),
            "struct S;\n\nimpl S {\n    fn a(&self) {}\n\n    /// Docs.\n    #[inline]\n    fn b(&self) {}\n}\n\nfn c() {\n    const N: u8 = 1;\n}\n",
        )
        .unwrap();
        let spec = DiffSpec {
            base: "HEAD",
            staged: false,
        };
        let files = changed_symbols(root, spec).unwrap();
        assert_eq!(
            summary(&files),
            [
                ("lib.rs".into(), "added".into(), "S::b".into(), 8),
                ("lib.rs".into(), "added".into(), "c".into(), 11),
            ]
        );
        assert_eq!(files[0].other_lines, 0);
    }

    #[test]
    fn distinguishes_removed_and_modified_overloads() {
        let original = "int f(int value) { return 1; }\nint f(const char* value) { return 2; }\n";
        for (replacement, expected) in [
            (
                "int f(int value) { return 1; }\n",
                vec![(Change::Removed, 2)],
            ),
            (
                "int f(const char* value) { return 2; }\n",
                vec![(Change::Removed, 1)],
            ),
            (
                "int f(int value) { return 1; }\nint f(const char* value) { return 3; }\n",
                vec![(Change::Modified, 2)],
            ),
            (
                "int f(int value) { return 3; }\nint f(const char* value) { return 4; }\n",
                vec![(Change::Modified, 1), (Change::Modified, 2)],
            ),
            (
                "int f(int value) { return 1; }\nint f(double value) { return 2; }\n",
                vec![(Change::Modified, 2)],
            ),
            (
                "int f(double value) { return 3; }\nint f(int value) { return 1; }\nint f(const char* value) { return 2; }\n",
                vec![(Change::Added, 1)],
            ),
            (
                "int f(int value) { return 3; }\n",
                vec![(Change::Modified, 1), (Change::Removed, 2)],
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            git(root, &["init", "-q"]);
            fs::write(root.join("lib.cpp"), original).unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "init"]);
            fs::write(root.join("lib.cpp"), replacement).unwrap();

            let files = changed_symbols(
                root,
                DiffSpec {
                    base: "HEAD",
                    staged: false,
                },
            )
            .unwrap();
            assert_eq!(files.len(), 1);
            assert!(files[0].parsed);
            assert_eq!(
                files[0]
                    .symbols
                    .iter()
                    .map(|s| (s.change, s.start_line))
                    .collect::<Vec<_>>(),
                expected,
                "{replacement}"
            );
            assert!(files[0].symbols.iter().all(|s| s.qualified_name == "f"));
        }
    }
}
