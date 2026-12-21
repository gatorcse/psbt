//! Project initialization, workspace conversion, testkit extraction, and sbt import for `scpk`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod convert;
pub mod import;
pub mod init;
pub mod testkit;

use scpk_fs::journal::{WriteError, Writer};
use scpk_model::diag::{Diagnostic, Diagnostics};

// Preserve the original error kind and keep rollback failures visible in JSON.
fn rollback_details(writer: &mut Writer) -> impl Iterator<Item = String> {
    writer.undo_checked().into_iter().map(|WriteError(reason)| format!("incomplete rollback: {reason}"))
}

fn rollback_diagnostics(writer: &mut Writer, diags: &mut Diagnostics) {
    for detail in rollback_details(writer) {
        diags.push(Diagnostic::new(detail));
    }
}

fn rollback_message(writer: &mut Writer, message: &mut String) {
    for detail in rollback_details(writer) {
        message.push('\n');
        message.push_str(&detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_message_keeps_the_original_error_and_all_file_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = Writer::default();
        for name in ["scpk.yaml", ".gitignore"] {
            let path = tmp.path().join(name);
            writer.write(&path, "initial").unwrap();
            std::fs::write(path, "saved").unwrap();
        }
        let mut message = "write failed".to_string();
        rollback_message(&mut writer, &mut message);
        assert!(message.starts_with("write failed\nincomplete rollback"), "{message}");
        assert!(message.contains("scpk.yaml") && message.contains(".gitignore"), "{message}");
    }
}
