use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::config::{MODULE_FILE, WorkspaceFile};
use crate::diag::{Diagnostic, Diagnostics, slash_path};

/// Module directories, relative to the root, in a stable order. Unreadable directories
/// encountered during a glob walk are skipped with a warning in `warnings`; a `modules:` entry
/// that names an unreadable directory directly is reported as a diagnostic error in `diags`.
pub(super) fn discover_modules(
    root: &Path,
    config: &WorkspaceFile,
    ws_file: Option<&Path>,
    diags: &mut Diagnostics,
    warnings: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    if root.join(MODULE_FILE).is_file() {
        dirs.insert(PathBuf::new());
    }
    if config.modules.is_empty() {
        return dirs.into_iter().collect();
    }
    let ws_diag = |d: Diagnostic| match ws_file {
        Some(f) => d.in_file(f),
        None => d,
    };
    let mut include = GlobSetBuilder::new();
    let mut exclude = GlobSetBuilder::new();
    // The part before `/**` of each `!…/**` exclusion: everything under a match is excluded.
    let mut recursive = GlobSetBuilder::new();
    let mut exclude_all = false;
    // Only the literal prefix of each glob include is walked (`modules/*` walks `modules/`), so
    // large trees elsewhere in the workspace are never traversed.
    let mut walk_roots = BTreeSet::new();
    // Explicit literal directory entries (no glob metacharacters), checked directly so an
    // unreadable entry fails clearly even when a broader glob also covers its parent.
    let mut literal_dirs = BTreeSet::new();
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
                    if is_literal_pattern(pat) {
                        if let Some(lit) = literal_prefix(pat)
                            && !lit.as_os_str().is_empty()
                        {
                            literal_dirs.insert(lit);
                        }
                    } else {
                        walk_roots.extend(literal_prefix(pat));
                    }
                }
            }
            Err(e) => {
                diags.push(ws_diag(Diagnostic::new(format!("invalid glob `{pattern}`: {e}")).at_key("modules")));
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

    let errored_literals = check_literal_dirs(root, &literal_dirs, &include, &exclude, ws_file, &mut dirs, diags);

    // A root nested in another is walked as part of it.
    let mut pending: VecDeque<(PathBuf, PathBuf, BTreeSet<PathBuf>)> = VecDeque::new();
    for r in walk_roots.iter().filter(|r| !walk_roots.iter().any(|other| other != *r && r.starts_with(other))) {
        if !r.as_os_str().is_empty() && fully_excluded(r) {
            continue;
        }
        let abs = root.join(r);
        match fs::metadata(&abs).and_then(
            |meta| {
                if meta.is_dir() { fs::canonicalize(&abs).map(Some) } else { Ok(None) }
            },
        ) {
            Ok(Some(canon)) => {
                let mut ancestors = BTreeSet::new();
                ancestors.insert(canon.clone());
                pending.push_back((canon, r.clone(), ancestors));
            }
            Ok(None) => {}
            Err(e) if is_skippable_io_error(&e) => {}
            Err(e) => warn_unreadable_dir(warnings, Some(r), e),
        }
    }
    while let Some((walk_real, walk_rel, ancestors)) = pending.pop_front() {
        // Ignore files don't hide modules, and symlinked module directories count (followed via
        // `pending` so symlink loops, dangling symlinks, and unreadable targets always keep the
        // workspace-relative path). Dot-directories are skipped, as `*` and `**` skip them in
        // pnpm's workspace globs.
        let walker = ignore::WalkBuilder::new(&walk_real)
            .hidden(true)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false)
            .ignore(false)
            .parents(false)
            .follow_links(false)
            .filter_entry(|e| !matches!(e.file_name().to_str(), Some(".git" | "target" | "node_modules" | ".scpm")))
            .build();
        for entry in walker {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if is_skippable_walk_error(&e) => continue,
                Err(e) => {
                    let (path, reason) = walk_error_detail(&e);
                    let rel_p = path.map(|p| rel_in_walk(&walk_real, &walk_rel, p));
                    // Errors inside a fully excluded subtree or on a literal entry that already
                    // produced an error don't need a warning.
                    if rel_p.as_ref().is_some_and(|r| r.ancestors().any(fully_excluded) || errored_literals.contains(r))
                    {
                        continue;
                    }
                    warn_unreadable_dir(warnings, rel_p.as_deref(), reason);
                    continue;
                }
            };
            let rel_entry = rel_in_walk(&walk_real, &walk_rel, entry.path());
            if entry.file_type().is_some_and(|ft| ft.is_symlink()) {
                if rel_entry.ancestors().any(fully_excluded) {
                    continue;
                }
                match fs::metadata(entry.path()) {
                    Ok(meta) if meta.is_dir() => match fs::canonicalize(entry.path()) {
                        Ok(canon) => {
                            let parent = entry.path().parent();
                            let is_loop = parent.is_some_and(|p| p.starts_with(&canon))
                                || ancestors.iter().any(|a| a.starts_with(&canon));
                            if !is_loop {
                                let mut next = ancestors.clone();
                                if let Some(p) = parent {
                                    next.insert(p.to_path_buf());
                                }
                                next.insert(canon.clone());
                                pending.push_back((canon, rel_entry, next));
                            }
                        }
                        Err(e) if is_skippable_io_error(&e) => {}
                        Err(e) if !errored_literals.contains(&rel_entry) => {
                            warn_unreadable_dir(warnings, Some(&rel_entry), e);
                        }
                        Err(_) => {}
                    },
                    Ok(meta) if meta.is_file() && entry.file_name() == MODULE_FILE => {
                        record_module(&rel_entry, &include, &exclude, &mut dirs);
                    }
                    Ok(_) => {}
                    Err(e) if is_skippable_io_error(&e) => {}
                    Err(e) if !errored_literals.contains(&rel_entry) => {
                        warn_unreadable_dir(warnings, Some(&rel_entry), e);
                    }
                    Err(_) => {}
                }
                continue;
            }
            if entry.file_name() != MODULE_FILE {
                continue;
            }
            let Some(rel_dir) = rel_entry.parent() else { continue };
            if rel_dir.as_os_str().is_empty() {
                continue;
            }
            match fs::metadata(entry.path()) {
                Ok(meta) if meta.is_file() => record_module(&rel_entry, &include, &exclude, &mut dirs),
                Ok(_) => {}
                Err(e) if is_skippable_io_error(&e) => {}
                Err(e) => {
                    if !exclude.is_match(rel_dir)
                        && !rel_dir.ancestors().any(fully_excluded)
                        && !errored_literals.contains(rel_dir)
                    {
                        push_warning(
                            warnings,
                            format!(
                                "skipping unreadable module manifest `{}` during module discovery: {e}",
                                slash_path(&rel_dir.join(MODULE_FILE))
                            ),
                        );
                    }
                }
            }
        }
    }
    dirs.into_iter().collect()
}

fn check_literal_dirs(
    root: &Path,
    literal_dirs: &BTreeSet<PathBuf>,
    include: &GlobSet,
    exclude: &GlobSet,
    ws_file: Option<&Path>,
    dirs: &mut BTreeSet<PathBuf>,
    diags: &mut Diagnostics,
) -> BTreeSet<PathBuf> {
    let mut errored = BTreeSet::new();
    let push_err = |diags: &mut Diagnostics, msg: String, help: &str| {
        let d = Diagnostic::new(msg).at_key("modules").with_help(help);
        diags.push(match ws_file {
            Some(f) => d.in_file(f),
            None => d,
        });
    };
    for lit in literal_dirs {
        if exclude.is_match(lit) {
            continue;
        }
        let abs = root.join(lit);
        match fs::metadata(&abs) {
            Ok(meta) if meta.is_dir() => {
                if let Err(e) = fs::read_dir(&abs) {
                    if !is_skippable_io_error(&e) {
                        errored.insert(lit.clone());
                        push_err(
                            diags,
                            format!("cannot read module directory `{}`: {e}", slash_path(lit)),
                            "make the directory readable, or exclude it with a `!` pattern",
                        );
                    }
                    continue;
                }
                match fs::metadata(abs.join(MODULE_FILE)) {
                    Ok(m) if m.is_file() && include.is_match(lit) => {
                        dirs.insert(lit.clone());
                    }
                    Ok(_) => {}
                    Err(e) if is_skippable_io_error(&e) => {}
                    Err(e) => {
                        errored.insert(lit.clone());
                        push_err(
                            diags,
                            format!("cannot access `{}`: {e}", slash_path(&lit.join(MODULE_FILE))),
                            "make the module manifest accessible, or exclude it with a `!` pattern",
                        );
                    }
                }
            }
            Ok(_) => {}
            Err(e) if is_skippable_io_error(&e) => {}
            Err(e) => {
                errored.insert(lit.clone());
                push_err(
                    diags,
                    format!("cannot access module directory `{}`: {e}", slash_path(lit)),
                    "make the directory accessible, or exclude it with a `!` pattern",
                );
            }
        }
    }
    errored
}

fn record_module(rel_entry: &Path, include: &GlobSet, exclude: &GlobSet, dirs: &mut BTreeSet<PathBuf>) {
    let Some(rel_dir) = rel_entry.parent() else { return };
    if !rel_dir.as_os_str().is_empty() && include.is_match(rel_dir) && !exclude.is_match(rel_dir) {
        dirs.insert(rel_dir.to_path_buf());
    }
}

fn warn_unreadable_dir(warnings: &mut Vec<String>, rel_path: Option<&Path>, reason: impl std::fmt::Display) {
    let msg = match rel_path {
        Some(p) => {
            let shown = if p.as_os_str().is_empty() { ".".to_string() } else { slash_path(p) };
            format!("skipping unreadable directory `{shown}` during module discovery: {reason}")
        }
        None => format!("skipping unreadable directory during module discovery: {reason}"),
    };
    push_warning(warnings, msg);
}

fn rel_in_walk(walk_real: &Path, walk_rel: &Path, p: &Path) -> PathBuf {
    let suffix = p.strip_prefix(walk_real).unwrap_or(Path::new(""));
    if suffix.as_os_str().is_empty() { walk_rel.to_path_buf() } else { walk_rel.join(suffix) }
}

fn push_warning(warnings: &mut Vec<String>, msg: String) {
    if !warnings.contains(&msg) {
        warnings.push(msg);
    }
}

fn is_literal_pattern(pat: &str) -> bool {
    !pat.contains(['*', '?', '[', ']', '{', '}', '\\'])
}

fn is_skippable_io_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) {
        return true;
    }
    false
}

/// Walk errors that don't mean part of the tree went unsearched: symlink loops, and dangling
/// symlinks or files removed mid-walk.
fn is_skippable_walk_error(err: &ignore::Error) -> bool {
    match err {
        ignore::Error::Loop { .. } => true,
        ignore::Error::WithPath { err, .. }
        | ignore::Error::WithDepth { err, .. }
        | ignore::Error::WithLineNumber { err, .. } => is_skippable_walk_error(err),
        ignore::Error::Io(e) => is_skippable_io_error(e),
        _ => false,
    }
}

/// The path and underlying reason of a walk error.
fn walk_error_detail(err: &ignore::Error) -> (Option<&Path>, String) {
    let mut path = None;
    let mut cur = err;
    loop {
        match cur {
            ignore::Error::WithPath { path: p, err: inner } => {
                path.get_or_insert(p.as_path());
                cur = inner;
            }
            ignore::Error::WithDepth { err: inner, .. } | ignore::Error::WithLineNumber { err: inner, .. } => {
                cur = inner
            }
            ignore::Error::Io(io_err) => {
                let msg = io_err.to_string();
                let clean = msg
                    .strip_prefix("IO error for operation on ")
                    .and_then(|s| s.split_once(": "))
                    .map_or(msg.as_str(), |(_, rest)| rest)
                    .to_string();
                return (path, clean);
            }
            other => return (path, other.to_string()),
        }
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
