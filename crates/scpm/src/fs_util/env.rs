//! Process environment helpers shared across modules.

/// CI mode (implied `--frozen`) is `CI=true` (any case: AppVeyor sets `True`).
pub(crate) fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| v.eq_ignore_ascii_case("true"))
}
