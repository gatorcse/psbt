use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::config::{MODULE_FILE, WorkspaceFile};
use crate::diag::{Diagnostic, Diagnostics};

use super::rel;

/// Module directories, relative to the root, in a stable order.
pub(super) fn discover_modules(
    root: &Path,
    config: &WorkspaceFile,
    ws_file: Option<&Path>,
    diags: &mut Diagnostics,
) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    if root.join(MODULE_FILE).is_file() {
        dirs.insert(PathBuf::new());
    }
    if config.modules.is_empty() {
        return dirs.into_iter().collect();
    }
    let mut include = GlobSetBuilder::new();
    let mut exclude = GlobSetBuilder::new();
    // The part before `/**` of each `!…/**` exclusion: everything under a match is excluded.
    let mut recursive = GlobSetBuilder::new();
    let mut exclude_all = false;
    // Only the literal prefix of each include glob is walked (`modules/*` walks `modules/`), so
    // large trees elsewhere in the workspace are never traversed.
    let mut walk_roots = BTreeSet::new();
    for pattern in &config.modules {
        let (negated, pat) = match pattern.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, pattern.as_str()),
        };
        let pat = pat.trim_start_matches("./").trim_end_matches('/');
        match GlobBuilder::new(pat).literal_separator(true).build() {
            Ok(glob) => {
                if negated {
                    exclude.add(glob);
                    if pat == "**" {
                        exclude_all = true;
                    } else if let Some(prefix) = pat.strip_suffix("/**")
                        && let Ok(g) = GlobBuilder::new(prefix).literal_separator(true).build()
                    {
                        recursive.add(g);
                    }
                } else {
                    include.add(glob);
                    walk_roots.extend(literal_prefix(pat));
                }
            }
            Err(e) => {
                let d = Diagnostic::new(format!("invalid glob `{pattern}`: {e}")).at_key("modules");
                diags.push(match ws_file {
                    Some(f) => d.in_file(f),
                    None => d,
                });
            }
        }
    }
    let (include, exclude): (GlobSet, GlobSet) =
        (include.build().unwrap_or_default(), exclude.build().unwrap_or_default());
    let recursive = recursive.build().unwrap_or_default();
    // Whether `dir` and everything beneath it is excluded: `dir` itself is, and a `!…/**`
    // exclusion covers it (its prefix matches `dir` or an ancestor). `!modules/b` alone leaves
    // `modules/b/c` included, and finite-depth patterns (`!modules/b/*/*`) never cover a subtree.
    let fully_excluded = |dir: &Path| {
        !dir.as_os_str().is_empty()
            && exclude.is_match(dir)
            && (exclude_all || dir.ancestors().any(|a| !a.as_os_str().is_empty() && recursive.is_match(a)))
    };
    // A root nested in another is walked as part of it.
    let walk_roots: Vec<PathBuf> = walk_roots
        .iter()
        .filter(|r| !walk_roots.iter().any(|other| other != *r && r.starts_with(other)))
        .map(|r| root.join(r))
        .filter(|r| r.is_dir())
        .collect();
    let Some((first, rest)) = walk_roots.split_first() else { return dirs.into_iter().collect() };
    let mut builder = ignore::WalkBuilder::new(first);
    for r in rest {
        builder.add(r);
    }
    // Ignore files don't hide modules, and symlinked module directories count (symlink loops
    // and dangling symlinks are skipped; other walk errors are reported). Dot-directories are
    // skipped, as `*` and `**` skip them in pnpm's workspace globs.
    let walker = builder
        .hidden(true)
        .git_ignore(false)
        .git_exclude(false)
        .git_global(false)
        .ignore(false)
        .parents(false)
        .follow_links(true)
        .filter_entry(|e| !matches!(e.file_name().to_str(), Some(".git" | "target" | "node_modules" | ".scpm")))
        .build();
    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if is_skippable_walk_error(&e) => continue,
            // Errors inside a fully excluded subtree don't matter.
            Err(e) if walk_error_path(&e).is_some_and(|p| rel(root, p).ancestors().any(fully_excluded)) => {
                continue;
            }
            Err(e) => {
                let d = Diagnostic::new(format!("cannot search for modules: {e}"))
                    .at_key("modules")
                    .with_help("make the directory readable, or exclude it with a `!` pattern");
                diags.push(match ws_file {
                    Some(f) => d.in_file(f),
                    None => d,
                });
                continue;
            }
        };
        if entry.file_name() != MODULE_FILE || !entry.path().is_file() {
            continue;
        }
        let Some(dir) = entry.path().parent() else { continue };
        let rel_dir = rel(root, dir);
        if rel_dir.as_os_str().is_empty() {
            continue;
        }
        if include.is_match(&rel_dir) && !exclude.is_match(&rel_dir) {
            dirs.insert(rel_dir);
        }
    }
    dirs.into_iter().collect()
}

/// Walk errors that don't mean part of the tree went unsearched: symlink loops, and dangling
/// symlinks or files removed mid-walk.
fn is_skippable_walk_error(err: &ignore::Error) -> bool {
    match err {
        ignore::Error::Loop { .. } => true,
        ignore::Error::WithPath { err, .. }
        | ignore::Error::WithDepth { err, .. }
        | ignore::Error::WithLineNumber { err, .. } => is_skippable_walk_error(err),
        ignore::Error::Io(e) => e.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

/// The path a walk error is about, if it names one.
fn walk_error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => walk_error_path(err),
        _ => None,
    }
}

/// The directory a `modules` glob can only match inside: its leading components without glob
/// characters (`modules/*` → `modules`, `*` → the root). `None` for globs that climb out of the
/// root, which can't match a module directory.
pub(super) fn literal_prefix(pattern: &str) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    for part in pattern.split('/') {
        if part.contains(['*', '?', '[', ']', '{', '}', '\\']) {
            break;
        }
        match part {
            "" | "." => {}
            ".." => return None,
            _ => prefix.push(part),
        }
    }
    Some(prefix)
}
