//! Terminal presentation of workspace health checks.
use scpk_api::doctor::{CheckStatus, DoctorReport};
use std::fmt::Write as _;

/// Renders a human-readable report for terminal output.
pub fn render(report: &DoctorReport) -> String {
    let mut out = String::new();
    for check in &report.checks {
        let tag = match check.status {
            CheckStatus::Ok => "ok   ",
            CheckStatus::Warn => "warn ",
            CheckStatus::Error => "error",
        };
        let _ = writeln!(out, "[{tag}] {}: {}", check.id, check.message);
        if let Some(detail) = &check.detail {
            for line in detail.lines() {
                let _ = writeln!(out, "        {line}");
            }
        }
        if let Some(help) = &check.help {
            let _ = writeln!(out, "        help: {help}");
        }
    }
    let _ = writeln!(
        out,
        "\nSummary: {} passed, {} warning{}, {} error{}",
        report.summary.passed,
        report.summary.warnings,
        if report.summary.warnings == 1 { "" } else { "s" },
        report.summary.errors,
        if report.summary.errors == 1 { "" } else { "s" },
    );
    out
}
