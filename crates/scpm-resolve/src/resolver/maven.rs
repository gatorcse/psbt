//! Maven artifact identity and repository-relative paths for v1 locks.
pub(super) fn key(group: &str, artifact: &str, version: &str, classifier: Option<&str>, extension: &str) -> String {
    let mut key = format!("{group}:{artifact}:{version}");
    if let Some(c) = classifier.filter(|c| !c.is_empty()) {
        key.push(':');
        key.push_str(c);
    }
    if extension != "jar" {
        key.push('@');
        key.push_str(extension);
    }
    key
}

/// The Maven repository path for a lock key: `g/r/o/u/p/artifact/version/artifact-version[-classifier].ext`.
/// `None` for a malformed key, including components that would navigate paths (empty, `.`,
/// `..`, or containing `/` or `\`), since lock keys become cache paths.
pub(crate) fn path(key: &str) -> Option<String> {
    let MavenParts { group, artifact, version, classifier, ext } = parts(key)?;
    let suffix = classifier.map(|c| format!("-{c}")).unwrap_or_default();
    Some(format!("{}/{artifact}/{version}/{artifact}-{version}{suffix}.{ext}", group.replace('.', "/")))
}

/// Validated components of a v1 Maven lock key.
pub(super) struct MavenParts<'a> {
    pub group: &'a str,
    pub artifact: &'a str,
    pub version: &'a str,
    pub classifier: Option<&'a str>,
    pub ext: &'a str,
}

pub(super) fn parts(key: &str) -> Option<MavenParts<'_>> {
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
    fn classifier_and_extension_are_independent() {
        let k = key("g.x", "a", "1", Some("docs"), "zip");
        assert_eq!(k, "g.x:a:1:docs@zip");
        assert_eq!(path(&k).unwrap(), "g/x/a/1/a-1-docs.zip");
        assert_eq!(key("g.x", "a", "1", Some(""), "jar"), "g.x:a:1");
    }

    #[test]
    fn keys_and_paths() {
        let native = key("io.netty", "netty-transport-native-epoll", "4.1.115.Final", Some("linux-x86_64"), "jar");
        assert_eq!(native, "io.netty:netty-transport-native-epoll:4.1.115.Final:linux-x86_64");
        assert_eq!(
            path(&native).unwrap(),
            "io/netty/netty-transport-native-epoll/4.1.115.Final/netty-transport-native-epoll-4.1.115.Final-linux-x86_64.jar"
        );
        let aar = key("g.x", "a", "1.0", None, "aar");
        assert_eq!(aar, "g.x:a:1.0@aar");
        assert_eq!(path(&aar).unwrap(), "g/x/a/1.0/a-1.0.aar");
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
            assert_eq!(path(key), None, "{key}");
        }
    }
}
