//! `file:` URI conversion and normalization helpers shared by IDE generators and the BSP server.

use std::path::{Path, PathBuf};

/// A `file:` URI for an absolute path (`file:///a/b%20c.jar`), percent-encoding everything but
/// unreserved characters and `/`. Coursier's cache paths can contain `%` (escaped `:` in
/// `host%3Aport`), which must itself be encoded.
pub fn file_uri(path: &Path) -> String {
    // A relative path (e.g. under `COURSIER_CACHE=./cache`) is resolved against the current
    // directory first; encoded as is, `./cache` would read as `/./cache`.
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    // Only Windows uses `\\` as a separator; on Unix it is an ordinary (percent-encoded) byte.
    let text =
        if cfg!(windows) { path.to_string_lossy().replace('\\', "/") } else { path.to_string_lossy().into_owned() };
    let mut out = String::from("file://");
    let drive = !text.starts_with('/');
    if drive {
        out.push('/'); // Windows: `file:///C:/…`
    }
    for (i, b) in text.bytes().enumerate() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) || (drive && i == 1 && b == b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A `file:` URI guaranteed to end with `/`, for directory targets such as source roots.
pub fn dir_uri(path: &Path) -> String {
    let mut uri = file_uri(path);
    if !uri.ends_with('/') {
        uri.push('/');
    }
    uri
}

/// A classpath entry: jars as files, anything else (classes directories) as a directory.
pub fn classpath_uri(path: &Path) -> String {
    if path.extension().is_some_and(|e| e == "jar") { file_uri(path) } else { dir_uri(path) }
}

/// The path of a `file:` URI (`file:///a%20b`, `file:/a`); `None` for other schemes.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://").or_else(|| uri.strip_prefix("file:"))?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) =
                bytes.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok())
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    Some(PathBuf::from(if cfg!(windows) { strip_drive_slash(&text) } else { &text }))
}

/// `/C:/x` → `C:/x`: on Windows, `file:///C:/x` names a drive path (on Unix `/C:/x` is a
/// path of its own).
pub(crate) fn strip_drive_slash(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' { &path[1..] } else { path }
}

/// A path given as a `file:` URI or as a plain path.
pub fn uri_or_path(s: &str) -> PathBuf {
    uri_to_path(s).unwrap_or_else(|| PathBuf::from(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_are_encoded() {
        assert_eq!(file_uri(Path::new("/a/b c/x%3A1.jar")), "file:///a/b%20c/x%253A1.jar");
        assert_eq!(file_uri(Path::new("/c/~user/a-b_c.jar")), "file:///c/~user/a-b_c.jar");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(file_uri(Path::new("cache/x.jar")), file_uri(&cwd.join("cache/x.jar")));
    }

    #[test]
    fn uri_round_trips_and_helpers() {
        let p = if cfg!(windows) { Path::new("C:/a b/c%d") } else { Path::new("/a b/c%d") };
        assert_eq!(uri_to_path(&file_uri(p)).unwrap(), p);
        #[cfg(windows)]
        assert_eq!(uri_to_path("file:/C:/x/y").unwrap(), Path::new("C:/x/y"));
        #[cfg(not(windows))]
        assert_eq!(uri_to_path("file:/x/y").unwrap(), Path::new("/x/y"));
        assert_eq!(strip_drive_slash("/C:/x/y"), "C:/x/y", "Windows drive");
        assert_eq!(strip_drive_slash("/x/C:"), "/x/C:");
        #[cfg(windows)]
        assert_eq!(uri_to_path("file:///c%3A/x").unwrap(), Path::new("c:/x"));
        let (a, prefix) = if cfg!(windows) { ("C:/a", "file:///C:/a") } else { ("/a", "file:///a") };
        assert_eq!(dir_uri(Path::new(a)), format!("{prefix}/"));
        assert_eq!(classpath_uri(&Path::new(a).join("b.jar")), format!("{prefix}/b.jar"));
        assert_eq!(classpath_uri(&Path::new(a).join("classes")), format!("{prefix}/classes/"));
        assert_eq!(uri_or_path("/plain"), Path::new("/plain"));
    }
}
