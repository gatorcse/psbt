use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const HELPERS: [(&str, &str); 3] = [
    ("COMPILE_WORKER", "scpm-compile-worker.jar"),
    ("TEST_RUNNER", "scpm-test-runner.jar"),
    ("RESOLVER", "scpm-resolver.jar"),
];

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn main() {
    println!("cargo:rerun-if-env-changed=SCPM_EMBED_HELPERS_DIR");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let dest = out_dir.join("embedded_helpers.rs");

    let mut code = String::new();
    match env::var_os("SCPM_EMBED_HELPERS_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => {
            let dir = Path::new(&dir);
            let abs_dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
            for (const_name, filename) in HELPERS {
                let path = abs_dir.join(filename);
                println!("cargo:rerun-if-changed={}", path.display());
                let bytes = fs::read(&path).unwrap_or_else(|e| {
                    panic!("SCPM_EMBED_HELPERS_DIR ({}) is missing or unreadable {}: {e}", abs_dir.display(), filename)
                });
                let sha256 = sha256_hex(&bytes);
                let size = bytes.len() as u64;
                let path_str = path
                    .to_str()
                    .unwrap_or_else(|| panic!("SCPM_EMBED_HELPERS_DIR path is not valid UTF-8: {}", path.display()));
                let _ = writeln!(
                    code,
                    "pub const {const_name}: Option<EmbeddedHelper> = Some(EmbeddedHelper {{\n    sha256: \
                     {sha256:?},\n    size: {size},\n    name: {filename:?},\n    bytes: \
                     include_bytes!({path_str:?}),\n}});"
                );
            }
        }
        None => {
            for (const_name, _) in HELPERS {
                let _ = writeln!(code, "pub const {const_name}: Option<EmbeddedHelper> = None;");
            }
        }
    }

    fs::write(&dest, code).unwrap_or_else(|e| panic!("cannot write {}: {e}", dest.display()));
}
