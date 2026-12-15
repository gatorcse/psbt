use std::path::Path;

use scpm_build::output::read_cached_diagnostics;
use scpm_model::out_layout::VariantOut;
use scpm_model::workspace;

use crate::{CommandError, Diagnostic};

#[derive(Debug, Default)]
pub struct DiagnosticsRequest<'a> {
    /// Workspace-relative file or trailing path segments, using '/' separators.
    pub file: Option<&'a str>,
}

#[derive(Debug)]
pub struct DiagnosticsReport {
    pub diagnostics: Vec<Diagnostic>,
    pub warnings: Vec<String>,
}

/// Read the current workspace's main and test diagnostics without installing or compiling.
/// A frontend can page this order before applying its own message and action limits.
pub fn diagnostics(start: &Path, request: DiagnosticsRequest<'_>) -> Result<DiagnosticsReport, CommandError> {
    let ws = workspace::load(start)?;
    let matches_file = |d: &Diagnostic| {
        let Some(file) = request.file else { return true };
        let Some(path) = &d.file else { return false };
        // Diagnostic filenames always use '/' even on Windows.
        path.strip_suffix(file).is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
    };
    let mut diagnostics = Vec::new();
    for variant in ws.variants() {
        let out = VariantOut::new(&ws.root, &variant.id);
        for test in [false, true] {
            diagnostics.extend(read_cached_diagnostics(&out, test).into_iter().filter(matches_file));
        }
    }
    scpm_build::report::sort_diagnostics(&mut diagnostics);
    Ok(DiagnosticsReport { diagnostics, warnings: ws.warnings })
}
