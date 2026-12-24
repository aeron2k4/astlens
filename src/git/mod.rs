//! Git integration: `.gitignore`-aware file walking and working-tree status.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use ignore::{DirEntry, WalkBuilder};
use serde::Serialize;

pub mod inventory;

const MAX_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// List files under `root`, honouring `.gitignore`, `.ignore` and git
/// excludes. Paths are relative to `root`, ordered by path components.
/// Walk once in that order and stop at the limit, rather than cutting a
/// parallel walk at an arbitrary point and walking the same tree again.
pub fn list_files(root: &Path, limit: usize) -> Vec<PathBuf> {
    ordered_walk(root, limit, |_| {}).0
}

/// Find bounded, explicitly focused paths without walking unrelated branches.
/// Use exactly the ordinary walk's ignore/hidden/exclude rules, never resolve
/// a focus by opening its user-supplied path directly. A target may be a
/// directory; exact-only mode visits its ancestors but not its descendants.
/// The boolean reports whether the targeted inventory was incomplete.
pub(crate) fn list_focus_files(
    root: &Path,
    targets: &[PathBuf],
    descendants: bool,
    limit: usize,
    max_entries: usize,
    accept: impl Fn(&Path) -> bool,
) -> (Vec<PathBuf>, bool) {
    use std::collections::BTreeSet;
    use std::path::Component;

    if targets.is_empty() {
        return (Vec::new(), false);
    }
    if limit == 0 || max_entries == 0 {
        return (Vec::new(), true);
    }
    let targets: BTreeSet<PathBuf> = targets
        .iter()
        .filter(|p| p.components().all(|c| matches!(c, Component::Normal(_))))
        .cloned()
        .collect();
    if targets.is_empty() {
        return (Vec::new(), false);
    }
    let ancestors: BTreeSet<PathBuf> = targets
        .iter()
        .flat_map(|p| p.ancestors().skip(1).map(Path::to_path_buf))
        .collect();
    let filter_root = root.to_path_buf();
    let mut builder = walker(root);
    let filter_targets = targets.clone();
    builder.follow_links(false).filter_entry(move |entry| {
        let Ok(path) = entry.path().strip_prefix(&filter_root) else {
            return false;
        };
        if entry.depth() == 0 {
            return true;
        }
        if ancestors.contains(path) {
            return true;
        }
        if filter_targets.contains(path) {
            return descendants || entry.file_type().is_some_and(|ty| ty.is_file());
        }
        descendants && path.ancestors().skip(1).any(|p| filter_targets.contains(p))
    });
    let mut files = Vec::new();
    let mut incomplete = false;
    for (examined, entry) in builder
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
        .enumerate()
    {
        if examined >= max_entries {
            incomplete = true;
            break;
        }
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        incomplete |= entry.error().is_some();
        if !entry.file_type().is_some_and(|ty| ty.is_file()) {
            continue;
        }
        let Ok(path) = entry.path().strip_prefix(root) else {
            incomplete = true;
            continue;
        };
        if (targets.contains(path)
            || descendants && path.ancestors().skip(1).any(|p| targets.contains(p)))
            && accept(path)
        {
            if files.len() >= limit {
                incomplete = true;
                break;
            }
            files.push(path.to_path_buf());
        }
    }
    (files, incomplete)
}

/// Walk in deterministic depth-first path order. An observer records reached
/// directories for inventory validation. Errors must not seed an inventory.
fn ordered_walk(
    root: &Path,
    limit: usize,
    mut observe: impl FnMut(&DirEntry),
) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut reliable = true;
    if limit == 0 {
        return (files, reliable);
    }
    for entry in walker(root).sort_by_file_path(|a, b| a.cmp(b)).build() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::debug!(%err, "skipping unreadable entry");
                reliable = false;
                continue;
            }
        };
        reliable &= entry.error().is_none();
        observe(&entry);
        if entry.file_type().is_some_and(|t| t.is_file())
            && let Ok(path) = entry.path().strip_prefix(root)
        {
            files.push(path.to_path_buf());
            if files.len() == limit {
                break;
            }
        }
    }
    (files, reliable)
}

fn walker(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        // Respect .gitignore even outside a git repository.
        .require_git(false);
    builder
}

/// Git blob object id of `content`, identical to `git hash-object`.
pub fn blob_hash(content: &[u8]) -> String {
    let mut hasher = sha1_smol::Sha1::new();
    hasher.update(format!("blob {}\0", content.len()).as_bytes());
    hasher.update(content);
    hasher.digest().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileStatus {
    pub path: String,
    /// Two-letter porcelain code, e.g. `M `, ` M`, `??`, `R `.
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
}

/// Working-tree status of the files under `root`, with paths relative to it,
/// via `git status --porcelain`. Errors when `root` is not inside a git
/// repository or git is unavailable.
pub fn status(root: &Path) -> Result<Vec<FileStatus>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ])
        .output()
        .context("failed to run git")?;
    if !output.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // Porcelain paths start at the top of the repository, wherever git runs.
    let prefix = repo_prefix(root)?;
    let mut entries = parse_porcelain(&String::from_utf8_lossy(&output.stdout));
    for entry in &mut entries {
        entry.path = strip_repo_prefix(&entry.path, &prefix);
        entry.renamed_from = entry
            .renamed_from
            .as_deref()
            .map(|from| strip_repo_prefix(from, &prefix));
    }
    Ok(entries)
}

/// The path of `root` inside its repository: empty at the top, else `sub/dir/`.
fn repo_prefix(root: &Path) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .context("failed to run git")?;
    if !output.status.success() {
        bail!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\n', '\r'])
        .to_string())
}

fn strip_repo_prefix(path: &str, prefix: &str) -> String {
    path.strip_prefix(prefix).unwrap_or(path).to_string()
}

/// Whether `root` is in a repository whose current branch has no commit yet.
fn lacks_commits(root: &Path) -> bool {
    let succeeds = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .is_ok_and(|output| output.status.success())
    };
    succeeds(&["rev-parse", "--git-dir"])
        && !succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"])
}

fn parse_porcelain(raw: &str) -> Vec<FileStatus> {
    let mut out = Vec::new();
    let mut fields = raw.split('\0').filter(|f| !f.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (code, path) = entry.split_at(2);
        let path = path[1..].to_string();
        // Renames and copies carry the original path as the next field.
        let renamed_from = if code.contains('R') || code.contains('C') {
            fields.next().map(str::to_string)
        } else {
            None
        };
        out.push(FileStatus {
            path,
            code: code.to_string(),
            renamed_from,
        });
    }
    out
}

/// Changed line ranges of one file in a diff, as `(start, count)` pairs on
/// each side; a count of 0 marks a pure insertion or deletion point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Path on the new side relative to `root`, or the old path when deleted.
    pub path: String,
    pub old: Vec<(usize, usize)>,
    pub new: Vec<(usize, usize)>,
    pub added: bool,
    pub deleted: bool,
}

/// Line-level diff of the working tree (or the index when `staged`) against
/// `base`, limited to files under `root`, with paths relative to it.
pub fn diff(root: &Path, base: &str, staged: bool) -> Result<Vec<FileDiff>> {
    if base.trim().is_empty() || base.trim_start().starts_with('-') {
        bail!("invalid git revision: {base:?}");
    }
    let mut cmd = Command::new("git");
    // Fixed prefixes and literal non-ASCII bytes whatever the user's git config says.
    cmd.arg("-C").arg(root).args([
        "-c",
        "core.quotePath=false",
        "diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--unified=0",
        "--relative",
    ]);
    if staged {
        cmd.arg("--cached");
    }
    let output = cmd
        .arg(base)
        .arg("--")
        .output()
        .context("failed to run git")?;
    if !output.status.success() {
        if lacks_commits(root) {
            bail!("the repository has no commits yet, so there is nothing to compare {base} with");
        }
        bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(parse_diff(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_diff(raw: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut old_path = None;
    // What the `diff --git` header announced, so that a change whose body says
    // nothing about its kind, such as a rename of an unchanged file, still
    // reaches `files`. `header_old` is the same header's old side.
    let mut kind = None;
    let mut header_old = None;
    // Set once the file has its entry: the rest of its lines are content at
    // most, whatever they look like.
    let mut pushed = false;
    // Lines left in the current hunk. They are file content, so `--- x` among
    // them is a removed `-- x`, not a header.
    let mut content_lines = 0;
    for line in raw.lines() {
        if content_lines > 0 && line.starts_with(['-', '+']) {
            content_lines -= 1;
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            push_announced(&mut files, &mut header_old, kind);
            old_path = None;
            kind = None;
            header_old = diff_old_path(rest);
            pushed = false;
            content_lines = 0;
        } else if line.starts_with("@@ ") {
            // A hunk header, whose `@@` line of content a hunk would have
            // counted as content already.
        } else if pushed {
            // A `+++ b/x` once the file has its entry is content of its hunk.
        } else if line.starts_with("new file mode ") {
            kind = Some(Kind::Added);
        } else if line.starts_with("deleted file mode ") {
            kind = Some(Kind::Deleted);
        } else if let Some(_from) = line.strip_prefix("rename from ") {
            kind = Some(Kind::Moved);
        } else if let Some(path) = line.strip_prefix("rename to ") {
            if kind == Some(Kind::Moved) {
                header_old = Some(header_path(path, "").unwrap_or_else(|| path.to_string()));
            }
        } else if let Some(p) = line.strip_prefix("--- ") {
            old_path = header_path(p, "a/");
            if old_path.is_none() {
                kind = Some(Kind::Added);
            }
        } else if let Some(p) = line.strip_prefix("+++ ") {
            let new_path = header_path(p, "b/");
            let deleted = new_path.is_none();
            let Some(path) = new_path.or_else(|| old_path.take()) else {
                continue;
            };
            files.push(FileDiff {
                path,
                old: Vec::new(),
                new: Vec::new(),
                added: old_path.is_none() && !deleted || kind == Some(Kind::Added),
                deleted: deleted || kind == Some(Kind::Deleted),
            });
            pushed = true;
            kind = None;
        }
        if let Some(header) = line.strip_prefix("@@ ")
            && let Some(file) = files.last_mut()
        {
            // @@ -a[,b] +c[,d] @@ context
            let mut parts = header.split_whitespace();
            let range = |part: Option<&str>, sign: char| {
                let spec = part?.strip_prefix(sign)?;
                let (start, count) = spec.split_once(',').unwrap_or((spec, "1"));
                Some((start.parse().ok()?, count.parse().ok()?))
            };
            if let (Some(old), Some(new)) = (range(parts.next(), '-'), range(parts.next(), '+')) {
                file.old.push(old);
                file.new.push(new);
                content_lines = old.1 + new.1;
            }
        }
    }
    push_announced(&mut files, &mut header_old, kind);
    files
}

/// Push the file a `diff --git` header announced, when neither its rename line
/// nor its `+++` line did, and forget the header. `header_old` is the path the
/// entry takes: the old side, or a rename's new side.
fn push_announced(files: &mut Vec<FileDiff>, header_old: &mut Option<String>, kind: Option<Kind>) {
    let (added, deleted) = match kind {
        Some(Kind::Moved) => (false, false),
        Some(Kind::Added) => (true, false),
        Some(Kind::Deleted) => (false, true),
        None => return,
    };
    if let Some(path) = header_old.take() {
        // Only a change the body never recorded is missing here: a `+++` line
        // pushes the file itself, with its hunks. A rename with no change is
        // recorded by no other line, so this is where it lands.
        files.push(FileDiff {
            path,
            old: Vec::new(),
            new: Vec::new(),
            added,
            deleted,
        });
    }
}

fn diff_old_path(rest: &str) -> Option<String> {
    if rest.starts_with('"') {
        let (path, _) = quoted_path(rest)?;
        return path.strip_prefix("a/").map(str::to_string);
    }
    let rest = rest.strip_prefix("a/")?;
    // Without quoting, the two sides are equal or the second starts at ` b/`;
    // the first such split that names the same path wins is not knowable here,
    // so take the last one.
    rest.rfind(" b/").map(|at| rest[..at].to_string())
}

/// What the `diff --git` header says the change is, when it says it in a line
/// of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Added,
    Deleted,
    Moved,
}

fn header_path(text: &str, prefix: &str) -> Option<String> {
    if text.starts_with('"') {
        let (path, _) = quoted_path(text)?;
        return path.strip_prefix(prefix).map(str::to_string);
    }
    let path = text.strip_prefix(prefix)?;
    Some(path.strip_suffix('\t').unwrap_or(path).to_string())
}

/// Decode one Git C-quoted path, including octal-escaped UTF-8 bytes.
fn quoted_path(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut decoded = Vec::new();
    let mut at = 1;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        match byte {
            b'"' => return Some((String::from_utf8(decoded).ok()?, &text[at..])),
            b'\\' => {
                let escaped = *bytes.get(at)?;
                at += 1;
                let value = match escaped {
                    b'a' => 7,
                    b'b' => 8,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 11,
                    b'f' => 12,
                    b'r' => b'\r',
                    b'\\' | b'"' => escaped,
                    b'0'..=b'3' => {
                        let second = *bytes.get(at)?;
                        let third = *bytes.get(at + 1)?;
                        if !(b'0'..=b'7').contains(&second) || !(b'0'..=b'7').contains(&third) {
                            return None;
                        }
                        at += 2;
                        (escaped - b'0') * 64 + (second - b'0') * 8 + third - b'0'
                    }
                    _ => return None,
                };
                decoded.push(value);
            }
            _ => decoded.push(byte),
        }
    }
    None
}

/// Contents of `path` (relative to `root`) at `rev`, or in the index when
/// `rev` is empty; `None` when it does not exist there.
pub fn show(root: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let rev = rev.trim();
    if rev.starts_with('-') {
        bail!("invalid git revision: {rev:?}");
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("show")
        .arg(format!("{rev}:./{path}"))
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to run git")?;
    let stdout = child
        .stdout
        .take()
        .context("git show stdout was not piped")?;
    let mut contents = Vec::new();
    stdout
        .take(MAX_BLOB_BYTES as u64 + 1)
        .read_to_end(&mut contents)
        .context("failed to read git show output")?;
    if contents.len() > MAX_BLOB_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    }
    let status = child.wait().context("failed to wait for git")?;
    if !status.success() {
        return Ok(None);
    }
    Ok(String::from_utf8(contents).ok())
}

/// Untracked, non-ignored files under `root`, relative to it.
pub fn untracked(root: &Path) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()
        .context("failed to run git")?;
    if !output.status.success() {
        bail!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn walk_respects_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("target/out.rs"), "").unwrap();
        fs::write(root.join("debug.log"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();

        let files = list_files(root, 100);
        assert_eq!(
            files,
            vec![PathBuf::from("README.md"), PathBuf::from("src/main.rs")]
        );
        assert_eq!(list_files(root, 1).len(), 1);
    }

    #[test]
    fn a_limited_walk_keeps_the_first_files_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // `a/z` sorts before `a-b` by component, after it by bytes.
        for name in ["a-b", "a/z", "a/b/c", "b", "a.x", "ab"] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let all = list_files(root, 100);
        let mut expected = all.clone();
        expected.sort();
        assert_eq!(all, expected);
        assert_eq!(all[..2], [PathBuf::from("a/b/c"), PathBuf::from("a/z")]);
        // A capped walk keeps the ordered prefix, independent of file creation order.
        for limit in 1..all.len() {
            assert_eq!(list_files(root, limit), all[..limit], "limit {limit}");
        }
    }

    #[test]
    fn blob_hash_matches_git() {
        assert_eq!(blob_hash(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            blob_hash(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn parses_porcelain_entries() {
        let raw = " M src/a.rs\0?? new.txt\0R  b.rs\0old_b.rs\0";
        let parsed = parse_porcelain(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].code, " M");
        assert_eq!(parsed[0].path, "src/a.rs");
        assert_eq!(parsed[1].code, "??");
        assert_eq!(parsed[2].path, "b.rs");
        assert_eq!(parsed[2].renamed_from.as_deref(), Some("old_b.rs"));
    }

    #[test]
    fn parses_unified_zero_diff() {
        let raw = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -3 +3,2 @@ fn f() {\n-x\n+y\n+z\n@@ -10,2 +11,0 @@\n-a\n-b\ndiff --git a/new.py b/new.py\nnew file mode 100644\n--- /dev/null\n+++ b/new.py\n@@ -0,0 +1,2 @@\n+def f():\n+    pass\ndiff --git a/old.go b/old.go\ndeleted file mode 100644\n--- a/old.go\n+++ /dev/null\n@@ -1 +0,0 @@\n-package p\n";
        let files = parse_diff(raw);
        assert_eq!(
            files,
            vec![
                FileDiff {
                    path: "src/a.rs".into(),
                    old: vec![(3, 1), (10, 2)],
                    new: vec![(3, 2), (11, 0)],
                    added: false,
                    deleted: false,
                },
                FileDiff {
                    path: "new.py".into(),
                    old: vec![(0, 0)],
                    new: vec![(1, 2)],
                    added: true,
                    deleted: false,
                },
                FileDiff {
                    path: "old.go".into(),
                    old: vec![(1, 1)],
                    new: vec![(0, 0)],
                    added: false,
                    deleted: true,
                },
            ]
        );
    }

    #[test]
    fn diff_paths_with_spaces_lose_the_trailing_tab() {
        let raw = "diff --git a/my file.rs b/my file.rs\n\
                   --- a/my file.rs\t\n\
                   +++ b/my file.rs\t\n\
                   @@ -1 +1 @@\n";
        let files = parse_diff(raw);
        assert_eq!(files[0].path, "my file.rs");
        assert!(!files[0].added && !files[0].deleted);

        let raw = "diff --git a/my file.rs b/my file.rs\n\
                   --- a/my file.rs\t\n\
                   +++ /dev/null\n\
                   @@ -1 +0,0 @@\n";
        let files = parse_diff(raw);
        assert_eq!(files[0].path, "my file.rs");
        assert!(files[0].deleted);
    }

    #[test]
    fn decodes_git_c_quoted_paths() {
        assert_eq!(
            header_path(r#""b/a\tb\nc\r\"\\\303\251.rs""#, "b/"),
            Some("a\tb\nc\r\"\\é.rs".into())
        );
        assert_eq!(
            diff_old_path(r#""a/a\tb.rs" "b/a\tb.rs""#),
            Some("a\tb.rs".into())
        );
        assert_eq!(
            header_path(r#""b/\a\b\v\f.rs""#, "b/"),
            Some("\u{7}\u{8}\u{b}\u{c}.rs".into())
        );
        assert_eq!(header_path("/dev/null", "b/"), None);
    }

    #[cfg(unix)]
    #[test]
    fn diff_preserves_quoted_paths_and_empty_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let names = ["tab\t.rs", "line\n.rs", "quote\".rs", "slash\\.rs", "é.rs"];
        for name in names {
            fs::write(root.join(name), "fn before() {}\n").unwrap();
        }
        fs::write(root.join("deleted\t.rs"), "").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "base"]);
        for name in names {
            fs::write(root.join(name), "fn after() {}\n").unwrap();
        }
        fs::remove_file(root.join("deleted\t.rs")).unwrap();
        fs::write(root.join("added\n.rs"), "").unwrap();
        git(root, &["add", "."]);
        for staged in [false, true] {
            let files = diff(root, "HEAD", staged).unwrap();
            assert_eq!(files.len(), names.len() + 2, "{files:?}");
            for name in names {
                let file = files.iter().find(|file| file.path == name).unwrap();
                assert_eq!(file.old, [(1, 1)]);
                assert_eq!(file.new, [(1, 1)]);
                assert!(!file.added && !file.deleted);
                assert_eq!(
                    show(root, "HEAD", &file.path).unwrap().as_deref(),
                    Some("fn before() {}\n")
                );
            }
            assert!(
                files
                    .iter()
                    .any(|file| file.path == "added\n.rs" && file.added)
            );
            assert!(
                files
                    .iter()
                    .any(|file| file.path == "deleted\t.rs" && file.deleted)
            );
        }
    }

    #[test]
    fn diff_content_that_looks_like_a_header_stays_content() {
        let raw = "diff --git a/q.sql b/q.sql\n\
                   --- a/q.sql\n\
                   +++ b/q.sql\n\
                   @@ -2,2 +2,2 @@\n\
                   --- a/comment\n\
                   --- second\n\
                   +++ b/comment\n\
                   +++ second\n\
                   @@ -9 +9 @@\n\
                   -x\n\
                   \\ No newline at end of file\n\
                   +y\n\
                   diff --git a/z.sql b/z.sql\n\
                   --- a/z.sql\n\
                   +++ b/z.sql\n\
                   @@ -1 +1 @@\n\
                   -a\n\
                   +b\n";
        let files = parse_diff(raw);
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["q.sql", "z.sql"]);
        assert_eq!(files[0].old, [(2, 2), (9, 1)]);
        assert_eq!(files[0].new, [(2, 2), (9, 1)]);
    }

    #[test]
    fn a_rename_with_no_change_is_still_a_file() {
        let raw = "diff --git a/src/old.rs b/src/new.rs\n\
                   similarity index 100%\n\
                   rename from src/old.rs\n\
                   rename to src/new.rs\n";
        let files = parse_diff(raw);
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["src/new.rs"]);
        assert!(!files[0].added && !files[0].deleted);
    }

    #[test]
    fn a_rename_with_changes_is_one_file() {
        let raw = "diff --git a/a.rs b/b.rs\n\
                   similarity index 80%\n\
                   rename from a.rs\n\
                   rename to b.rs\n\
                   --- a/a.rs\n\
                   +++ b/b.rs\n\
                   @@ -1 +1 @@\n\
                   -x\n\
                   +y\n";
        let files = parse_diff(raw);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "b.rs");
        assert_eq!(files[0].old, [(1, 1)]);
    }

    #[test]
    fn an_added_empty_file_is_added_without_a_hunk() {
        let raw = "diff --git a/empty.rs b/empty.rs\n\
                   new file mode 100644\n\
                   index 0000000..e69de29\n";
        let files = parse_diff(raw);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "empty.rs");
        assert!(files[0].added);
        assert!(files[0].old.is_empty());
    }

    #[test]
    fn a_deleted_empty_file_is_deleted_without_a_hunk() {
        let raw = "diff --git a/gone.rs b/gone.rs\n\
                   deleted file mode 100644\n\
                   index e69de29..0000000\n";
        let files = parse_diff(raw);
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].deleted && !files[0].added);
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    #[test]
    fn status_in_a_subdirectory_is_scoped_and_relative() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        git(top, &["init", "-q"]);
        fs::create_dir_all(top.join("sub/in")).unwrap();
        fs::write(top.join("outside.rs"), "").unwrap();
        fs::write(top.join("sub/in/a.rs"), "").unwrap();
        fs::write(top.join("sub/old.rs"), "x\n").unwrap();
        git(top, &["add", "sub/old.rs"]);
        git(top, &["commit", "-qm", "x"]);
        git(top, &["mv", "sub/old.rs", "sub/new.rs"]);

        let sub = status(&top.join("sub")).unwrap();
        let paths: Vec<_> = sub.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["new.rs", "in/a.rs"]);
        assert_eq!(sub[0].renamed_from.as_deref(), Some("old.rs"));

        let all = status(top).unwrap();
        assert!(all.iter().any(|e| e.path == "outside.rs"));
    }

    #[test]
    fn diff_without_commits_says_so() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let err = diff(dir.path(), "HEAD", false).unwrap_err().to_string();
        assert!(err.contains("no commits yet"), "{err}");
    }

    #[test]
    fn status_outside_repo_is_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(status(dir.path()).is_err());
    }

    #[test]
    fn show_rejects_oversized_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join("large.rs"), vec![b'x'; MAX_BLOB_BYTES + 1]).unwrap();
        git(root, &["add", "large.rs"]);
        git(root, &["commit", "-qm", "large"]);
        assert_eq!(show(root, "HEAD", "large.rs").unwrap(), None);
    }

    #[test]
    fn rejects_option_like_revisions() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", "   ", "-p", "--output=/tmp/x", " -n"] {
            assert!(diff(dir.path(), bad, false).is_err(), "{bad:?}");
        }
        for bad in ["-p", "--format=raw", " -s"] {
            assert!(show(dir.path(), bad, "a.rs").is_err(), "{bad:?}");
        }
    }
}
