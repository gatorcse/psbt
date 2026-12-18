//! Coursier v1 cache directory layout, Maven artifact key/path math (design §5.2, §5.3),
//! and `scpm`'s own cache root (`SCPM_CACHE_DIR`).

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Overrides the root directory for `scpm`'s own caches (`helpers/`, `aot/`, `daemons/`).
pub(crate) const SCPM_CACHE_DIR_ENV: &str = "SCPM_CACHE_DIR";

/// `scpm`'s own cache root: `SCPM_CACHE_DIR` if non-empty (made absolute), else `<cache>/scpm`.
pub fn scpm_cache_dir() -> Option<PathBuf> {
    scpm_cache_dir_from(env::var_os(SCPM_CACHE_DIR_ENV).as_deref(), dirs::cache_dir())
}

pub(crate) fn scpm_cache_dir_from(override_dir: Option<&OsStr>, platform_cache: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|d| !d.is_empty()) {
        let p = PathBuf::from(dir);
        return Some(std::path::absolute(&p).unwrap_or(p));
    }
    platform_cache.map(|c| c.join("scpm"))
}

/// The coursier cache directory: `COURSIER_CACHE`, the legacy `~/.coursier/cache/v1` if it
/// exists, then the platform default.
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = env::var_os("COURSIER_CACHE").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = dirs::home_dir() {
        let legacy = home.join(".coursier/cache/v1");
        if legacy.is_dir() {
            return legacy;
        }
    }
    let base = dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".cache"));
    if cfg!(target_os = "macos") {
        base.join("Coursier/v1")
    } else if cfg!(windows) {
        base.join("Coursier/Cache/v1")
    } else {
        base.join("coursier/v1")
    }
}

/// Where coursier stores the file for `url` (mirrors `coursier.paths.CachePath.localFile`).
/// `None` if the path would leave the cache (`.`/`..` or empty segments, or an absolute path).
pub fn cache_path(cache: &Path, url: &str, user: Option<&str>) -> Option<PathBuf> {
    let (protocol, rest) = url.split_once("://")?;
    let user_part = user.map(|u| format!("{u}@")).unwrap_or_default();
    let rel = escape(&format!("{protocol}/{user_part}{rest}"));
    // A `\\` (the high escape character of U+0250..U+025F) is a separator only on Windows.
    let contained = rel
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != ".." && !(cfg!(windows) && seg.contains('\\')))
        && Path::new(&rel).is_relative();
    contained.then(|| cache.join(rel))
}

/// The cached file for `url` downloaded with *some* user (`<protocol>/<user>@<host>/…`), for
/// when the user isn't known (its environment variable is unset) but the file may be cached.
pub fn cached_with_any_user(cache: &Path, url: &str) -> Option<PathBuf> {
    let (protocol, rest) = url.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    let suffix = escape(&format!("@{host}"));
    let rel_path = escape(path);
    std::fs::read_dir(cache.join(protocol))
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(&suffix)))
        .map(|e| e.path().join(&rel_path))
        .find(|p| p.is_file())
}

/// Coursier's escaping: unsafe characters become `%XX`; `/` is kept.
fn escape(input: &str) -> String {
    let to_hex =
        |n: u16| char::from_u32(if n < 10 { '0' as u32 + n as u32 } else { 'A' as u32 + n as u32 - 10 }).unwrap_or('?');
    let mut out = String::with_capacity(input.len());
    for unit in input.encode_utf16() {
        let unsafe_char = unit > 128 || char::from_u32(unit as u32).is_some_and(|c| " %$&+,:;=?@<>#".contains(c));
        if unsafe_char {
            out.push('%');
            out.push(to_hex(unit / 16));
            out.push(to_hex(unit % 16));
        } else {
            out.push(char::from_u32(unit as u32).unwrap_or('?'));
        }
    }
    out
}

/// Builds a lock key from coursier's report coordinate (`g:a:v` or `g:a:type:classifier:v`)
/// and the file's extension.
pub fn artifact_key(coord: &str, file: &Path) -> Option<String> {
    let parts: Vec<&str> = coord.split(':').collect();
    let (group, artifact, classifier, version) = match parts.as_slice() {
        [g, a, v] | [g, a, _, v] => (*g, *a, None, *v),
        [g, a, _ty, c, v] => (*g, *a, (!c.is_empty()).then_some(*c), *v),
        _ => return None,
    };
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("jar");
    let mut key = format!("{group}:{artifact}:{version}");
    if let Some(c) = classifier {
        key.push(':');
        key.push_str(c);
    }
    if ext != "jar" {
        key.push('@');
        key.push_str(ext);
    }
    Some(key)
}

/// The Maven repository path for a lock key: `g/r/o/u/p/artifact/version/artifact-version[-classifier].ext`.
/// `None` for a malformed key, including components that would navigate paths (empty, `.`,
/// `..`, or containing `/` or `\`), since lock keys become cache paths.
pub fn maven_path(key: &str) -> Option<String> {
    let MavenParts { group, artifact, version, classifier, ext } = maven_parts(key)?;
    let suffix = classifier.map(|c| format!("-{c}")).unwrap_or_default();
    Some(format!("{}/{artifact}/{version}/{artifact}-{version}{suffix}.{ext}", group.replace('.', "/")))
}

/// Validated components of a v1 Maven lock key.
pub struct MavenParts<'a> {
    pub group: &'a str,
    pub artifact: &'a str,
    pub version: &'a str,
    pub classifier: Option<&'a str>,
    pub ext: &'a str,
}

pub fn maven_parts(key: &str) -> Option<MavenParts<'_>> {
    let (coords, ext) = match key.split_once('@') {
        Some((c, e)) => (c, e),
        None => (key, "jar"),
    };
    let parts: Vec<&str> = coords.split(':').collect();
    let (group, artifact, version, classifier) = match parts.as_slice() {
        [g, a, v] => (*g, *a, *v, None),
        [g, a, v, c] => (*g, *a, *v, Some(*c)),
        _ => return None,
    };
    let safe = |s: &str| !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\']);
    if !(group.split('.').all(safe) && [artifact, version, ext].into_iter().chain(classifier).all(safe)) {
        return None;
    }
    Some(MavenParts { group, artifact, version, classifier, ext })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_paths_match_coursier_layout() {
        let cache = Path::new("/c");
        let url = "https://repo1.maven.org/maven2/org/typelevel/cats-core_3/2.13.0/cats-core_3-2.13.0.jar";
        let path = cache_path(cache, url, None).unwrap();
        assert_eq!(
            path,
            Path::new("/c/https/repo1.maven.org/maven2/org/typelevel/cats-core_3/2.13.0/cats-core_3-2.13.0.jar")
        );
    }

    #[test]
    fn escaping_matches_coursier() {
        assert_eq!(escape("https/host:8443/a b+c"), "https/host%3A8443/a%20b%2Bc");
        let path = cache_path(Path::new("/c"), "https://h.example/p/x.jar", Some("alice")).unwrap();
        assert_eq!(path, Path::new("/c/https/alice%40h.example/p/x.jar"));
    }

    #[test]
    fn keys_and_paths() {
        let key =
            artifact_key("io.netty:netty-transport-native-epoll:jar:linux-x86_64:4.1.115.Final", Path::new("x.jar"))
                .unwrap();
        assert_eq!(key, "io.netty:netty-transport-native-epoll:4.1.115.Final:linux-x86_64");
        assert_eq!(
            maven_path(&key).unwrap(),
            "io/netty/netty-transport-native-epoll/4.1.115.Final/netty-transport-native-epoll-4.1.115.Final-linux-x86_64.jar"
        );
        let aar = artifact_key("g.x:a:1.0", Path::new("a-1.0.aar")).unwrap();
        assert_eq!(aar, "g.x:a:1.0@aar");
        assert_eq!(maven_path(&aar).unwrap(), "g/x/a/1.0/a-1.0.aar");
    }

    #[test]
    fn lock_keys_cannot_leave_the_cache() {
        for key in [
            "g:a:..",
            "g:..:1",
            "..:a:1",
            "g..x:a:1",
            "g:a/b:1",
            "g:a:1:../../x",
            "g:a:1@../x",
            "g:a:1@",
            "g:a:1\\x",
            "g::1",
        ] {
            assert_eq!(maven_path(key), None, "{key}");
        }
        let cache = Path::new("/c");
        assert!(cache_path(cache, "https://h/a/../../../etc/passwd", None).is_none());
        assert!(cache_path(cache, "https://h/a//b", None).is_none());
        assert!(cache_path(cache, "https://h/./a", None).is_none());
        assert!(cache_path(cache, "https://h/a/b.jar", None).is_some());
    }

    #[test]
    fn non_ascii_cache_paths_escape_utf16_units() {
        let cache = Path::new("/c");
        let url = "https://h.example/dépôt/g/a/1/a-1.jar";
        let path = cache_path(cache, url, None).unwrap();
        assert_eq!(path, Path::new("/c/https/h.example/d%E9p%F4t/g/a/1/a-1.jar"));
        // Above U+00FF the high "digit" runs past `F`; astral characters are two units.
        let url = "https://h.example/Ā/日本/\u{1F600}/a-1.jar";
        let path = cache_path(cache, url, None).unwrap();
        assert!(path.starts_with("/c/https/h.example/%G0/"), "{}", path.display());
        // U+0250's high escape character is `\`, an ordinary filename character on Unix.
        if cfg!(unix) {
            let url = "https://h.example/\u{250}/a-1.jar";
            let path = cache_path(cache, url, None).unwrap();
            assert_eq!(path, Path::new("/c/https/h.example/%\\0/a-1.jar"));
        }
    }

    #[test]
    fn scpm_cache_dir_override_and_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom-scpm-cache");
        let fallback = tmp.path().join("platform-cache");

        assert_eq!(scpm_cache_dir_from(Some(custom.as_os_str()), Some(fallback.clone())), Some(custom));
        let expected_rel = std::path::absolute(Path::new("rel-scpm-cache")).unwrap();
        assert_eq!(scpm_cache_dir_from(Some(OsStr::new("rel-scpm-cache")), Some(fallback.clone())), Some(expected_rel));
        assert_eq!(scpm_cache_dir_from(Some(OsStr::new("")), Some(fallback.clone())), Some(fallback.join("scpm")));
        assert_eq!(scpm_cache_dir_from(None, Some(fallback.clone())), Some(fallback.join("scpm")));
        assert_eq!(scpm_cache_dir_from(None, None), None);
    }
}
