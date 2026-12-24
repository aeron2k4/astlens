//! Select the bounded map corpus before parsing or ranking. File/directory
//! focus must be represented even if it lies beyond the ordinary walk prefix.

use super::{MapOptions, architecture::Layout, shallowest};
use crate::ast::parser::Lang;
use crate::git;
use crate::index::slash_path;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

const MAX_FOCUS_TARGETS: usize = 256;
const MAX_FOCUS_WALK_ENTRIES: usize = 200_000;

pub(super) fn normalize_focus(raw: &str) -> &str {
    let f = raw.trim();
    f.strip_prefix("./").unwrap_or(f).trim_end_matches('/')
}

/// Convert only a normalized, in-scope map-relative spelling into a relative
/// traversal target. Never use a focus to change the approved scope or to
/// bypass ignore rules. For a library map prefix may be absolute (as shown
/// in the previous map output).
fn scope_target(prefix: &Path, raw: &str) -> Option<PathBuf> {
    let focus = normalize_focus(raw);
    if focus.is_empty() {
        return None;
    }
    let prefix = slash_path(prefix);
    let relative = if prefix.is_empty() {
        focus
    } else if focus == prefix {
        ""
    } else {
        focus.strip_prefix(prefix.as_str())?.strip_prefix('/')?
    };
    let path = PathBuf::from(relative);
    // Reject internal dot components as well as traversal. Normalized
    // spellings still match the existing Focus::resolve path semantics.
    if relative.split('/').any(|part| part == "." || part == "..")
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(path)
}

pub(super) struct Selection {
    pub(super) files: Vec<PathBuf>,
    /// Empty only when the entire ordinary inventory was represented.
    pub(super) truncated_note: String,
    pub(super) focus_note: String,
    pub(super) layout: Layout,
}

pub(super) fn select(
    dir: &Path,
    prefix: &Path,
    listed: Vec<PathBuf>,
    unlisted: bool,
    opts: &MapOptions,
) -> Selection {
    let keep = opts.max_files;
    // Common focused request: the whole ordinary inventory already fits.
    // No package prior applies to a caller's explicit focus, and no extra
    // walk or path-target allocation can improve this complete coverage.
    if !unlisted
        && listed.len() <= keep
        && opts
            .focus
            .iter()
            .any(|raw| !normalize_focus(raw).is_empty())
    {
        return Selection {
            files: listed
                .into_iter()
                .filter(|p| Lang::from_path(p).is_some())
                .collect(),
            truncated_note: String::new(),
            focus_note: String::new(),
            layout: Layout::default(),
        };
    }
    let layout = Layout::from_inventory(&listed);
    let mut files: Vec<PathBuf> = listed
        .into_iter()
        .filter(|p| Lang::from_path(p).is_some())
        .collect();
    let targets: BTreeSet<_> = opts
        .focus
        .iter()
        .filter_map(|raw| scope_target(prefix, raw))
        .collect();
    let mut incomplete_focus = false;
    let mut focus_note = String::new();

    // Do not change the normal no-focus/complete-inventory hot path.
    // If truncated by the ordinary listing cap, search exact paths first
    // using a targeted ignore-aware walk rooted at the same scope.
    if unlisted && dir.is_dir() && !targets.is_empty() && keep > 0 {
        let bounded: Vec<_> = targets.iter().take(MAX_FOCUS_TARGETS).cloned().collect();
        incomplete_focus |= bounded.len() < targets.len();
        let (exact, cut) = git::list_focus_files(
            dir,
            &bounded,
            false,
            bounded.len(),
            MAX_FOCUS_WALK_ENTRIES,
            |p| Lang::from_path(p).is_some(),
        );
        incomplete_focus |= cut;
        let exact: BTreeSet<_> = exact.into_iter().collect();
        files.extend(exact.iter().map(|p| prefix.join(p)));
        // A directory cannot crowd out explicit files. Scan only remaining
        // targets and enough additional sources to detect a focus overflow.
        if exact.len() < keep {
            let directories: Vec<_> = bounded.into_iter().filter(|p| !exact.contains(p)).collect();
            let remaining = keep - exact.len();
            let (focused, cut) = git::list_focus_files(
                dir,
                &directories,
                true,
                remaining.saturating_add(1),
                MAX_FOCUS_WALK_ENTRIES,
                |p| Lang::from_path(p).is_some(),
            );
            incomplete_focus |= cut;
            files.extend(focused.into_iter().map(|p| prefix.join(p)));
        } else if bounded.iter().any(|p| !exact.contains(p)) {
            incomplete_focus = true;
        }
        files.sort_unstable();
        files.dedup();
    }
    let sources = files.len();
    let mut prioritized = 0usize;
    let mut architecture_count = 0usize;
    let fill = |mut rest: Vec<PathBuf>, remaining: usize, architecture_count: &mut usize| {
        if rest.len() <= remaining {
            return rest;
        }
        let representatives = layout.representatives(&rest, remaining / 4);
        *architecture_count = representatives.len();
        if representatives.is_empty() {
            return shallowest(rest, prefix, remaining);
        }
        let reserved: BTreeSet<_> = representatives.iter().cloned().collect();
        rest.retain(|p| !reserved.contains(p));
        let mut result = representatives;
        result.extend(shallowest(rest, prefix, remaining - *architecture_count));
        result.sort_unstable();
        result
    };
    let files = if files.len() > keep && !targets.is_empty() {
        let mut exact = Vec::new();
        let mut directory = Vec::new();
        let mut rest = Vec::new();
        for path in files {
            let relative = path.strip_prefix(prefix).unwrap_or(&path);
            if targets.contains(relative) {
                exact.push(path);
            } else if relative.ancestors().skip(1).any(|p| targets.contains(p)) {
                directory.push(path);
            } else {
                rest.push(path);
            }
        }
        let requested = exact.len().saturating_add(directory.len());
        let mut selected: Vec<_> = exact.into_iter().chain(directory).take(keep).collect();
        prioritized = selected.len();
        if requested > prioritized {
            let _ = writeln!(
                focus_note,
                "… {} focused source files omitted by ASTLENS_MAX_FILES; narrow focus",
                requested - prioritized
            );
        }
        selected.extend(fill(rest, keep - prioritized, &mut architecture_count));
        selected.sort_unstable();
        selected
    } else {
        fill(files, keep, &mut architecture_count)
    };

    if incomplete_focus {
        let _ = writeln!(
            focus_note,
            "… focused inventory incomplete; additional focused paths may be omitted"
        );
    }

    let truncated_note = if files.len() < sources || unlisted {
        if prioritized > 0 || architecture_count > 0 {
            let mut reserved = Vec::new();
            if prioritized > 0 {
                reserved.push(format!("{prioritized} reserved for focus"));
            }
            if architecture_count > 0 {
                reserved.push(format!(
                    "{architecture_count} package/module representatives"
                ));
            }
            format!(
                "… mapped {} of {}{} source files ({}); narrow with dir or raise ASTLENS_MAX_FILES\n",
                files.len(),
                sources,
                if unlisted { "+" } else { "" },
                reserved.join(", "),
            )
        } else {
            format!(
                "… mapped the {} shallowest of {}{} source files; narrow with `dir` or raise ASTLENS_MAX_FILES\n",
                files.len(),
                sources,
                if unlisted { "+" } else { "" },
            )
        }
    } else {
        String::new()
    };
    Selection {
        files,
        truncated_note,
        focus_note,
        layout,
    }
}
