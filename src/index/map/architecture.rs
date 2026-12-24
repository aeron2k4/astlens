//! Low-cost architecture hints from the already listed inventory. These
//! are path conventions, not dependency resolution or Cargo metadata. Keep
//! the existing syntax graph authoritative; reserve a small budget for
//! package/module representatives only in a multi-package inventory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAX_REPRESENTATIVES: usize = 32;

#[derive(Default)]
pub(super) struct Layout {
    packages: BTreeSet<PathBuf>,
}

impl Layout {
    pub(super) fn from_inventory(paths: &[PathBuf]) -> Self {
        let packages = paths
            .iter()
            .filter_map(|path| {
                let file = path.file_name()?.to_str()?;
                matches!(
                    file,
                    "Cargo.toml" | "go.mod" | "package.json" | "pyproject.toml"
                )
                .then(|| path.parent().map(Path::to_path_buf))
                .flatten()
            })
            .collect();
        Self { packages }
    }

    fn package(&self, file: &Path) -> Option<&PathBuf> {
        file.ancestors()
            .skip(1)
            .find_map(|dir| self.packages.get(dir))
    }

    /// One representative per package before module representatives. The
    /// prefix is stable by convention score/depth/path, independent of
    /// directory creation order. Multi-package detection is conservative:
    /// never invent package boundaries absent from the bounded inventory.
    pub(super) fn representatives(&self, files: &[PathBuf], limit: usize) -> Vec<PathBuf> {
        if self.packages.len() < 2 || limit == 0 {
            return Vec::new();
        }
        let mut packages: BTreeMap<&PathBuf, Choice<'_>> = BTreeMap::new();
        let mut modules: BTreeMap<(&PathBuf, String), Choice<'_>> = BTreeMap::new();
        for file in files {
            let Some(root) = self.package(file) else {
                continue;
            };
            let Ok(rel) = file.strip_prefix(root) else {
                continue;
            };
            let Some((score, module)) = convention(rel) else {
                continue;
            };
            let choice = Choice {
                file,
                score,
                depth: rel.components().count(),
            };
            select(packages.entry(root).or_insert(choice), choice);
            if let Some(module) = module {
                select(modules.entry((root, module)).or_insert(choice), choice);
            }
        }
        let mut first: Vec<_> = packages.into_values().collect();
        let mut next: Vec<_> = modules.into_values().collect();
        first.sort_unstable_by_key(|v| (v.score, v.depth, v.file));
        next.sort_unstable_by_key(|v| (v.score, v.depth, v.file));
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        for candidate in first.into_iter().chain(next) {
            if seen.insert(candidate.file) {
                result.push(candidate.file.clone());
                if result.len() >= limit.min(MAX_REPRESENTATIVES) {
                    break;
                }
            }
        }
        result
    }
}

#[derive(Clone, Copy)]
struct Choice<'a> {
    file: &'a PathBuf,
    score: u8,
    depth: usize,
}

fn select<'a>(old: &mut Choice<'a>, new: Choice<'a>) {
    if (new.score, new.depth, new.file) < (old.score, old.depth, old.file) {
        *old = new;
    }
}

fn convention(relative: &Path) -> Option<(u8, Option<String>)> {
    let parts: Vec<_> = relative
        .components()
        .map(|p| p.as_os_str().to_str())
        .collect::<Option<_>>()?;
    let (file, dirs) = parts.split_last()?;
    // Don't turn a fixture/example/test module into an architecture anchor.
    if dirs.iter().any(|p| {
        matches!(
            *p,
            "test"
                | "tests"
                | "examples"
                | "benches"
                | "bench"
                | "fixtures"
                | "node_modules"
                | "target"
                | "vendor"
        )
    }) || file.starts_with("test_")
        || file.ends_with("_test.go")
        || file.contains(".test.")
    {
        return None;
    }
    let stem = Path::new(file).file_stem()?.to_str()?;
    let src_dir = dirs.first().is_some_and(|p| matches!(*p, "src" | "lib"));
    let module = if src_dir {
        dirs.get(1).copied().map(str::to_string).or_else(|| {
            (!matches!(
                stem,
                "main" | "lib" | "index" | "mod" | "__init__" | "__main__"
            ))
            .then(|| stem.to_string())
        })
    } else {
        dirs.first().copied().map(str::to_string)
    };
    // Prefer conventional package entrypoint names over ordinary modules.
    let conventional = matches!(
        *file,
        "main.rs"
            | "lib.rs"
            | "main.go"
            | "index.ts"
            | "index.tsx"
            | "index.js"
            | "main.ts"
            | "main.py"
            | "__main__.py"
            | "__init__.py"
            | "mod.rs"
    );
    let score = if conventional && dirs.len() <= usize::from(src_dir) {
        0
    } else if conventional {
        1
    } else if src_dir {
        2
    } else {
        3
    };
    Some((score, module))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_hints_choose_package_entries_before_modules() {
        let paths = [
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "crates/b/Cargo.toml",
            "crates/a/src/lib.rs",
            "crates/a/src/cache/mod.rs",
            "crates/a/src/cache/store.rs",
            "crates/a/tests/main.rs",
            "crates/b/src/main.rs",
            "crates/b/src/net/mod.rs",
        ]
        .map(PathBuf::from);
        let layout = Layout::from_inventory(&paths);
        let sources = paths
            .iter()
            .filter(|p| p.extension().is_some_and(|x| x == "rs"))
            .cloned()
            .collect::<Vec<_>>();
        let reps = layout.representatives(&sources, 3);
        assert_eq!(
            reps,
            [
                "crates/a/src/lib.rs",
                "crates/b/src/main.rs",
                "crates/a/src/cache/mod.rs"
            ]
            .map(PathBuf::from)
        );
        let mut reversed = sources;
        reversed.reverse();
        assert_eq!(reps, layout.representatives(&reversed, 3));
    }
}
