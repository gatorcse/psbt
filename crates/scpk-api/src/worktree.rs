//! Git worktree operations use the same error kinds as the other application commands.

use crate::CommandError;
use scpk_build::worktree::{self, WorktreeError};
pub use scpk_build::worktree::{
    AddOptions, AddReport, PruneOptions, PruneReport, SeedMode, SeedReport, render_add, render_prune,
};
use std::path::Path;

fn command_error(error: WorktreeError) -> CommandError {
    match error {
        WorktreeError::Usage(message) => CommandError::usage(message),
        WorktreeError::Command(message) => CommandError::new(message),
    }
}

pub fn add(start: &Path, options: &AddOptions) -> Result<AddReport, CommandError> {
    worktree::add(start, options).map_err(command_error)
}

pub fn prune(start: &Path, options: PruneOptions) -> Result<PruneReport, CommandError> {
    worktree::prune(start, options).map_err(command_error)
}
