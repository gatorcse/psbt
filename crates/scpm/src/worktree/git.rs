//! Git CLI wrappers and `worktree list --porcelain` parsing.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{WorktreeError, canonical_clean};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitWorktree {
    pub(super) path: PathBuf,
    pub(super) head: Option<String>,
    pub(super) branch: Option<String>,
    pub(super) bare: bool,
    pub(super) prunable: bool,
}

pub(super) struct CapturedGit {
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn run_git_capture(dir: &Path, args: &[std::ffi::OsString]) -> Result<CapturedGit, WorktreeError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| WorktreeError::Command(format!("failed to run `git`: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let msg = stderr.trim();
        let fallback = stdout.trim();
        let detail = if !msg.is_empty() { msg } else { fallback };
        return Err(WorktreeError::Command(format!("git failed: {detail}")));
    }
    Ok(CapturedGit { stdout, stderr })
}

pub(super) fn run_git(dir: &Path, args: &[std::ffi::OsString]) -> Result<String, WorktreeError> {
    Ok(run_git_capture(dir, args)?.stdout)
}

pub(super) fn git_output(dir: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let os_args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
    run_git(dir, &os_args)
}

pub(super) fn git_toplevel(dir: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = git_output(dir, &["rev-parse", "--show-toplevel"])?;
    let path = PathBuf::from(raw.trim());
    Ok(canonical_clean(&path).unwrap_or(path))
}

pub(super) fn git_common_dir(dir: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = git_output(dir, &["rev-parse", "--git-common-dir"])?;
    let p = PathBuf::from(raw.trim());
    let resolved = if p.is_absolute() { p } else { dir.join(p) };
    Ok(canonical_clean(&resolved).unwrap_or(resolved))
}

pub(super) fn git_current_branch(dir: &Path) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(["symbolic-ref", "--short", "HEAD"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

pub(super) fn git_worktrees(dir: &Path) -> Result<Vec<GitWorktree>, WorktreeError> {
    let raw = git_output(dir, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktree_porcelain(&raw))
}

/// Parses `git worktree list --porcelain` output into structured entries.
pub(super) fn parse_worktree_porcelain(text: &str) -> Vec<GitWorktree> {
    let mut out = Vec::new();
    let mut current: Option<GitWorktree> = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(wt) = current.take() {
                out.push(wt);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(wt) = current.take() {
                out.push(wt);
            }
            current =
                Some(GitWorktree { path: PathBuf::from(path), head: None, branch: None, bare: false, prunable: false });
        } else if let Some(wt) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                wt.head = Some(head.trim().to_string());
            } else if let Some(branch) = line.strip_prefix("branch ") {
                let short = branch.trim().strip_prefix("refs/heads/").unwrap_or(branch.trim());
                wt.branch = Some(short.to_string());
            } else if line == "bare" {
                wt.bare = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                wt.prunable = true;
            }
        }
    }
    if let Some(wt) = current {
        out.push(wt);
    }
    out
}

/// Symmetric commit distance between `a` and `b` via their merge-base.
pub(super) fn git_commit_distance(repo_dir: &Path, a: &str, b: &str) -> Option<u64> {
    if a == b {
        return Some(0);
    }
    let base = git_output(repo_dir, &["merge-base", a, b]).ok()?;
    let base = base.trim();
    if base.is_empty() {
        return None;
    }
    let left: u64 =
        git_output(repo_dir, &["rev-list", "--count", &format!("{base}..{a}")]).ok()?.trim().parse().ok()?;
    let right: u64 =
        git_output(repo_dir, &["rev-list", "--count", &format!("{base}..{b}")]).ok()?.trim().parse().ok()?;
    Some(left.saturating_add(right))
}
