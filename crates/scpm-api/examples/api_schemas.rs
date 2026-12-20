//! Regenerate the checked-in CLI schemas via mise run schemas.
use std::{fs, io, path::Path};

fn main() -> io::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/api");
    for (name, schema) in scpm_api::contracts::schemas() {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, format!("{}\n", serde_json::to_string_pretty(&schema)?))?;
    }
    Ok(())
}
