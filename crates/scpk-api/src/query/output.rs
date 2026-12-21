//! Output operations on an already loaded workspace (including a BSP server snapshot).
use std::sync::atomic::{AtomicBool, Ordering};

use scpk_build::{compile, output};
use scpk_model::out_layout::VariantOut;
use scpk_model::workspace::Workspace;

use crate::{CommandError, Diagnostic, compile_error};

#[derive(Debug, Clone, Copy)]
pub struct OutputTarget<'a> {
    pub variant: &'a str,
    pub test: bool,
}

pub fn cached_diagnostics(project: &crate::project::Project, target: OutputTarget<'_>) -> Vec<Diagnostic> {
    let ws = &project.ws;
    let Some(v) = ws.variant(target.variant) else { return Vec::new() };
    output::read_cached_diagnostics(&VariantOut::new(&ws.root, &v.id), target.test)
}

#[derive(Debug, PartialEq, Eq)]
pub enum CleanOutcome {
    CancelledBeforeStart,
    Cancelled { failures: Vec<String> },
    Finished { failures: Vec<String> },
}

/// Validate the complete request before removing anything. On I/O errors continue
/// with other targets, returning all failed paths to the client.
pub(crate) fn clean(
    ws: &Workspace,
    targets: &[OutputTarget<'_>],
    cancelled: &AtomicBool,
) -> Result<CleanOutcome, CommandError> {
    if cancelled.load(Ordering::SeqCst) {
        return Ok(CleanOutcome::CancelledBeforeStart);
    }
    for target in targets {
        if ws.variant(target.variant).is_none() {
            return Err(CommandError::usage(format!("unknown target `{}`", target.variant)));
        }
    }
    let Some(_lock) = compile::workspace_lock_unless(&ws.root, cancelled).map_err(compile_error)? else {
        return Ok(CleanOutcome::CancelledBeforeStart);
    };
    Ok(collect_results(targets.iter().map(|target| {
        let v = ws.variant(target.variant).expect("validated target");
        output::clean_variant(&ws.root, v, target.test, cancelled)
    })))
}

fn collect_results(results: impl IntoIterator<Item = output::CleanOutcome>) -> CleanOutcome {
    let mut failures = Vec::new();
    for outcome in results {
        match outcome {
            output::CleanOutcome::Cancelled(errors) => {
                failures.extend(errors);
                return CleanOutcome::Cancelled { failures };
            }
            output::CleanOutcome::Done(errors) => failures.extend(errors),
        }
    }
    CleanOutcome::Finished { failures }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cancellation_retains_failures_from_completed_and_partial_targets() {
        let outcomes = [
            output::CleanOutcome::Done(vec!["a/classes".into()]),
            output::CleanOutcome::Cancelled(vec!["b/fingerprint".into()]),
            output::CleanOutcome::Done(vec!["never reached".into()]),
        ];
        assert_eq!(
            collect_results(outcomes),
            CleanOutcome::Cancelled { failures: vec!["a/classes".into(), "b/fingerprint".into()] }
        );
    }

    #[test]
    fn cleanup_checks_every_target_before_deleting_any_outputs() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("scpk.yaml"), "name: demo\nscala: none\n").unwrap();
        let ws = scpk_model::workspace::load(dir.path()).unwrap();
        let good = OutputTarget { variant: "demo@jvm", test: false };
        let bad = OutputTarget { variant: "absent@jvm", test: false };
        let out = VariantOut::new(&ws.root, good.variant);
        fs::create_dir_all(out.dir()).unwrap();
        fs::write(out.fingerprint(), "keep").unwrap();
        assert_eq!(clean(&ws, &[good, bad], &AtomicBool::new(false)).unwrap_err().kind, crate::ErrorKind::Usage);
        assert_eq!(clean(&ws, &[good], &AtomicBool::new(true)).unwrap(), CleanOutcome::CancelledBeforeStart);
        assert!(out.fingerprint().exists());
        assert_eq!(clean(&ws, &[good], &AtomicBool::new(false)).unwrap(), CleanOutcome::Finished { failures: vec![] });
        assert!(!out.fingerprint().exists());
    }
}
