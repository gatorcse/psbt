//! Scala `versionScheme` binary-compatibility checks for dependency evictions (design §5.5).
//!
//! Checks evictions in a resolved dependency graph against each evicted library's declared
//! `info.versionScheme` POM property (`early-semver`, `semver-spec`, `pvp`, `strict`, `always`),
//! failing or warning according to `policy.versionConflicts` (`error`, `warn`, or `off`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::cache;
use crate::config::VersionScheme;
use crate::repo::{self, Repo};
use crate::resolver::{DependencyGraph, ResolveRequest};
use crate::semver::MavenVersion;

/// Workspace conflict policy (`policy.versionConflicts` in `scpm-workspace.yaml` / `scpm.yaml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// Fail locking on incompatible evictions (default).
    #[default]
    Error,
    /// Emit warnings on incompatible evictions and proceed.
    Warn,
    /// Skip eviction compatibility checks.
    Off,
}

impl ConflictPolicy {
    pub fn from_config(value: Option<&str>) -> Self {
        match value {
            Some("warn") => Self::Warn,
            Some("off") => Self::Off,
            _ => Self::Error,
        }
    }
}

/// Parses a `versionScheme` string from a POM `info.versionScheme` property.
pub fn parse_scheme(s: &str) -> Option<VersionScheme> {
    match s.trim() {
        "early-semver" => Some(VersionScheme::EarlySemver),
        "semver-spec" => Some(VersionScheme::SemverSpec),
        "pvp" => Some(VersionScheme::Pvp),
        "strict" => Some(VersionScheme::Strict),
        "always" => Some(VersionScheme::Always),
        _ => None,
    }
}

/// Canonical kebab-case name of a [`VersionScheme`].
pub fn scheme_name(scheme: VersionScheme) -> &'static str {
    match scheme {
        VersionScheme::EarlySemver => "early-semver",
        VersionScheme::SemverSpec => "semver-spec",
        VersionScheme::Pvp => "pvp",
        VersionScheme::Strict => "strict",
        VersionScheme::Always => "always",
    }
}

/// Result of checking whether `resolved` is binary-compatible with `requested` under a scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compatibility {
    Compatible,
    Incompatible(String),
}

impl Compatibility {
    pub fn is_compatible(&self) -> bool {
        matches!(self, Self::Compatible)
    }
}

/// Checks whether an eviction from `requested` to `resolved` is binary-compatible under `scheme`.
pub fn check_compatibility(requested: &str, resolved: &str, scheme: VersionScheme) -> Compatibility {
    let req_raw = requested.trim();
    let res_raw = resolved.trim();
    if req_raw == res_raw {
        return Compatibility::Compatible;
    }

    // Transitive POMs may declare Maven version intervals such as `[1.0,2.0)` or exact pins `[1.2.3]`.
    if (req_raw.starts_with('[') || req_raw.starts_with('(')) && (req_raw.ends_with(']') || req_raw.ends_with(')')) {
        let inner = &req_raw[1..req_raw.len() - 1];
        if !inner.contains(',') {
            // Exact pin `[1.2.3]`: unwrap and apply scheme rules.
            let pinned = inner.trim();
            if pinned == res_raw {
                return Compatibility::Compatible;
            }
            return check_compatibility(pinned, res_raw, scheme);
        }
        if maven_interval_contains(req_raw, res_raw) {
            return Compatibility::Compatible;
        }
        return match scheme {
            VersionScheme::Always => Compatibility::Compatible,
            _ => Compatibility::Incompatible(format!("resolved `{res_raw}` is outside requested interval `{req_raw}`")),
        };
    }

    match scheme {
        VersionScheme::Always => Compatibility::Compatible,
        VersionScheme::Strict => {
            Compatibility::Incompatible(format!("strict scheme requires exact version `{req_raw}`, got `{res_raw}`"))
        }
        VersionScheme::EarlySemver | VersionScheme::SemverSpec | VersionScheme::Pvp => {
            let req = MavenVersion::parse(req_raw);
            let res = MavenVersion::parse(res_raw);
            if req == res {
                return Compatibility::Compatible;
            }
            if req.flavour() != res.flavour() {
                return Compatibility::Incompatible(format!(
                    "qualifier flavour changed from `{}` to `{}`",
                    req.flavour().as_deref().unwrap_or("plain"),
                    res.flavour().as_deref().unwrap_or("plain"),
                ));
            }
            if res < req {
                return Compatibility::Incompatible(format!("downgraded from `{req_raw}` to `{res_raw}`"));
            }
            if req.is_prerelease() || res.is_prerelease() {
                return Compatibility::Incompatible(format!(
                    "pre-release versions have no binary compatibility guarantee (`{req_raw}` → `{res_raw}`)"
                ));
            }
            if !req_raw.starts_with(|c: char| c.is_ascii_digit()) || !res_raw.starts_with(|c: char| c.is_ascii_digit())
            {
                return Compatibility::Incompatible(format!(
                    "non-numeric version changed from `{req_raw}` to `{res_raw}`"
                ));
            }
            let (Some([req_maj, req_min, _]), Some([res_maj, res_min, _])) =
                (req.numeric_prefix(), res.numeric_prefix())
            else {
                return Compatibility::Incompatible(format!("version changed from `{req_raw}` to `{res_raw}`"));
            };

            match scheme {
                VersionScheme::EarlySemver => {
                    if req_maj >= 1 {
                        if res_maj == req_maj {
                            Compatibility::Compatible
                        } else {
                            Compatibility::Incompatible(format!("major version changed from {req_maj} to {res_maj}"))
                        }
                    } else if res_maj == 0 && res_min == req_min {
                        Compatibility::Compatible
                    } else if res_maj != 0 {
                        Compatibility::Incompatible(format!("major version changed from 0 to {res_maj}"))
                    } else {
                        Compatibility::Incompatible(format!(
                            "0.x minor version changed from 0.{req_min} to 0.{res_min}"
                        ))
                    }
                }
                VersionScheme::SemverSpec => {
                    if req_maj >= 1 {
                        if res_maj == req_maj {
                            Compatibility::Compatible
                        } else {
                            Compatibility::Incompatible(format!("major version changed from {req_maj} to {res_maj}"))
                        }
                    } else {
                        Compatibility::Incompatible(format!(
                            "semver-spec provides no binary compatibility guarantee for 0.x versions (`{req_raw}` → `{res_raw}`)"
                        ))
                    }
                }
                VersionScheme::Pvp => {
                    if res_maj == req_maj && res_min == req_min {
                        Compatibility::Compatible
                    } else {
                        Compatibility::Incompatible(format!(
                            "PVP major version changed from {req_maj}.{req_min} to {res_maj}.{res_min}"
                        ))
                    }
                }
                VersionScheme::Always | VersionScheme::Strict => unreachable!(),
            }
        }
    }
}

/// Checks whether a Maven interval (`[1.0,2.0)`, `(,2.0]`, `[1.0,)`, or comma-separated union)
/// contains `version`.
fn maven_interval_contains(interval: &str, version: &str) -> bool {
    let v = MavenVersion::parse(version);
    // Maven supports comma-separated unions like `[1.0,2.0),[3.0,4.0)`.
    let mut rest = interval.trim();
    while !rest.is_empty() {
        let Some(open) = rest.chars().next().filter(|c| *c == '[' || *c == '(') else {
            return false;
        };
        let Some(close_idx) = rest.find([']', ')']) else {
            return false;
        };
        let close = rest.as_bytes()[close_idx] as char;
        let inner = &rest[1..close_idx];
        let matched = if let Some((lo, hi)) = inner.split_once(',') {
            let lo_ok = lo.trim().is_empty() || {
                let b = MavenVersion::parse(lo.trim());
                if open == '[' { v >= b } else { v > b }
            };
            let hi_ok = hi.trim().is_empty() || {
                let b = MavenVersion::parse(hi.trim());
                if close == ']' { v <= b } else { v < b }
            };
            lo_ok && hi_ok
        } else {
            v == MavenVersion::parse(inner.trim())
        };
        if matched {
            return true;
        }
        rest = rest[close_idx + 1..].trim_start();
        if let Some(after) = rest.strip_prefix(',') {
            rest = after.trim_start();
        }
    }
    false
}

/// Extracts `<info.versionScheme>` from a POM's top-level `<project><properties>` section,
/// handling XML comments, CDATA sections, and strict tag nesting without external entity expansion.
pub fn extract_pom_version_scheme(pom_xml: &str) -> Option<VersionScheme> {
    let values = extract_xml_texts_at_path(pom_xml, &["project", "properties", "info.versionScheme"]).ok()?;
    values.into_iter().find_map(|raw| parse_scheme(&raw))
}

/// Strict, dependency-free XML parser that extracts text (including CDATA) of all elements matching
/// `target_path` (compared by local element name, ignoring XML namespace prefixes).
///
/// Validates tag nesting, comments, CDATA, processing instructions, and DOCTYPE syntax without
/// expanding external or custom entities. Returns `Err` on malformed XML.
pub(crate) fn extract_xml_texts_at_path(xml: &str, target_path: &[&str]) -> Result<Vec<String>, String> {
    struct XmlElem {
        raw: String,
        local: String,
    }

    let s = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut stack: Vec<XmlElem> = Vec::new();
    let mut current_text: Option<String> = None;
    let mut results: Vec<String> = Vec::new();
    let mut saw_root = false;

    let path_matches = |stack: &[XmlElem]| -> bool {
        stack.len() == target_path.len() && stack.iter().zip(target_path).all(|(e, b)| e.local == *b)
    };

    while i < len {
        if bytes[i] == b'<' {
            if s[i..].starts_with("<!--") {
                let Some(end) = s[i + 4..].find("-->") else {
                    return Err("unclosed XML comment".into());
                };
                i += 4 + end + 3;
            } else if s[i..].starts_with("<![CDATA[") {
                if stack.is_empty() {
                    return Err("CDATA section outside root XML element".into());
                }
                let Some(end) = s[i + 9..].find("]]>") else {
                    return Err("unclosed XML CDATA section".into());
                };
                if let Some(buf) = current_text.as_mut()
                    && path_matches(&stack)
                {
                    buf.push_str(&s[i + 9..i + 9 + end]);
                }
                i += 9 + end + 3;
            } else if s[i..].starts_with("<?") {
                let Some(end) = s[i + 2..].find("?>") else {
                    return Err("unclosed XML processing instruction".into());
                };
                i += 2 + end + 2;
            } else if s[i..].starts_with("<!") {
                // Skip <!DOCTYPE ...> or other declarations safely without resolving entities.
                i = skip_xml_declaration(s, i)?;
            } else if s[i..].starts_with("</") {
                i += 2;
                let name_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'<' {
                    i += 1;
                }
                let raw_name = &s[name_start..i];
                if raw_name.is_empty() {
                    return Err("empty XML closing tag".into());
                }
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= len || bytes[i] != b'>' {
                    return Err(format!("unclosed XML closing tag `</{raw_name}>`"));
                }
                i += 1;
                let is_target = path_matches(&stack);
                match stack.pop() {
                    Some(open) if open.raw == raw_name => {
                        if is_target && let Some(text) = current_text.take() {
                            results.push(text);
                        }
                    }
                    Some(open) => {
                        return Err(format!("mismatched XML closing tag `</{raw_name}>` (expected `</{}>`)", open.raw));
                    }
                    None => return Err(format!("unexpected XML closing tag `</{raw_name}>`")),
                }
            } else {
                // Start tag `<name ...>` or self-closing `<name .../>`.
                i += 1;
                let name_start = i;
                while i < len
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'>'
                    && bytes[i] != b'/'
                    && bytes[i] != b'<'
                {
                    i += 1;
                }
                let raw_name = &s[name_start..i];
                if raw_name.is_empty() || raw_name.starts_with(['-', '.', ':']) || raw_name.ends_with(':') {
                    return Err("invalid XML start tag name".into());
                }
                let (next_i, self_closing) = scan_xml_tag_end(s, i, raw_name)?;
                i = next_i;
                if stack.is_empty() {
                    if saw_root {
                        return Err(format!("multiple root XML elements (`<{raw_name}>`)"));
                    }
                    saw_root = true;
                }
                let local = xml_local_name(raw_name).to_string();
                if self_closing {
                    // Self-closing element contributes empty text if it matches `target_path`.
                    if stack.len() + 1 == target_path.len()
                        && stack.iter().zip(target_path).all(|(e, b)| e.local == *b)
                        && target_path[stack.len()] == local
                    {
                        results.push(String::new());
                    }
                } else {
                    stack.push(XmlElem { raw: raw_name.to_string(), local });
                    if path_matches(&stack) {
                        current_text = Some(String::new());
                    }
                }
            }
        } else {
            let text_start = i;
            while i < len && bytes[i] != b'<' {
                i += 1;
            }
            if stack.is_empty() && !s[text_start..i].trim().is_empty() {
                return Err("unexpected character data outside root XML element".into());
            }
            if let Some(buf) = current_text.as_mut()
                && path_matches(&stack)
            {
                buf.push_str(&unescape_xml_text(&s[text_start..i]));
            }
        }
    }

    if let Some(unclosed) = stack.last() {
        return Err(format!("unclosed XML element `<{}>`", unclosed.raw));
    }
    if !saw_root {
        return Err("empty XML document".into());
    }
    Ok(results)
}

fn xml_local_name(raw: &str) -> &str {
    raw.rsplit_once(':').map_or(raw, |(_, local)| local)
}

/// Scans attributes of an XML start tag starting at `start` (right after tag name) until `>` or
/// `/>`, returning `(index_after_gt, self_closing)`.
fn scan_xml_tag_end(s: &str, start: usize, tag_name: &str) -> Result<(usize, bool), String> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut last_non_ws: Option<u8> = None;
    while i < len {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
                last_non_ws = Some(b);
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => {
                quote = Some(b);
            }
            b'<' => return Err(format!("unexpected `<` inside XML tag `<{tag_name}>`")),
            b'>' => return Ok((i + 1, last_non_ws == Some(b'/'))),
            b if b.is_ascii_whitespace() => {}
            other => last_non_ws = Some(other),
        }
        i += 1;
    }
    Err(format!("unclosed XML start tag `<{tag_name}>`"))
}

/// Skips an XML `<!...>` declaration (such as `<!DOCTYPE ... [...]>`), respecting quotes and
/// nested `[...]` brackets without expanding entities.
fn skip_xml_declaration(s: &str, start: usize) -> Result<usize, String> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = start + 2;
    let mut bracket_depth = 0usize;
    let mut quote: Option<u8> = None;
    while i < len {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'>' if bracket_depth == 0 => return Ok(i + 1),
            _ => {}
        }
        i += 1;
    }
    Err("unclosed XML declaration".into())
}

/// Unescapes standard XML predefined and numeric character entities only (never custom/external entities).
fn unescape_xml_text(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "apos" => Some('\''),
                "quot" => Some('"'),
                s if s.starts_with("#x") || s.starts_with("#X") => {
                    u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32)
                }
                s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Looks up `info.versionScheme` for `group:artifact:version` from its cached POM file.
pub fn cached_pom_version_scheme(
    cache: &Path,
    repos: &[Repo],
    group: &str,
    artifact: &str,
    version: &str,
    resolved_jar: Option<&Path>,
) -> Option<VersionScheme> {
    let pom_filename = format!("{artifact}-{version}.pom");
    // Fast path: check sibling `.pom` right next to the resolved jar in the coursier cache.
    if let Some(jar) = resolved_jar
        && let Some(dir) = jar.parent()
    {
        let sibling = dir.join(&pom_filename);
        if let Ok(text) = fs::read_to_string(&sibling)
            && let Some(scheme) = extract_pom_version_scheme(&text)
        {
            return Some(scheme);
        }
    }
    // Fallback: locate the POM in the coursier cache across allowed repositories.
    let rel = format!("{}/{artifact}/{version}/{pom_filename}", group.replace('.', "/"));
    for repo in repo::allowed_repos(repos, group) {
        let url = format!("{}{rel}", repo.fetch_url());
        if let Some(path) = cache::cache_path(cache, &url, None)
            && let Ok(text) = fs::read_to_string(&path)
            && let Some(scheme) = extract_pom_version_scheme(&text)
        {
            return Some(scheme);
        }
        if let Some(path) = cache::cached_with_any_user(cache, &url)
            && let Ok(text) = fs::read_to_string(&path)
            && let Some(scheme) = extract_pom_version_scheme(&text)
        {
            return Some(scheme);
        }
    }
    None
}

/// An incompatible eviction detected during dependency resolution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionConflict {
    pub variant: String,
    pub module: String,
    pub requested: String,
    pub resolved: String,
    pub scheme: VersionScheme,
    pub reason: String,
    pub requested_by: Vec<String>,
    pub resolved_by: Vec<String>,
}

/// Unwraps a Maven exact-pin range `[1.2.3]` to `1.2.3`; returns all other strings trimmed.
fn unwrap_exact_maven_pin(requested: &str) -> &str {
    let trimmed = requested.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') && !trimmed.contains(',') {
        trimmed[1..trimmed.len() - 1].trim()
    } else {
        trimmed
    }
}

/// Extracts `(org:name, version)` from a coursier dependency string such as
/// `org.typelevel:cats-core_3:2.13.0,exclude=org%x`.
fn root_module_version(dep: &str) -> Option<(String, String)> {
    let coord = dep.split(',').next()?;
    let mut parts = coord.split(':');
    let (org, name, version) = (parts.next()?, parts.next()?, parts.next()?);
    if org.is_empty() || name.is_empty() || version.is_empty() {
        return None;
    }
    Some((format!("{org}:{name}"), version.to_string()))
}

/// Inspects `graph` for evictions that violate the evicted library's `info.versionScheme`.
///
/// Modules listed in `overrides` (`org:artifact_name`) are skipped because the workspace
/// explicitly pinned their version.
#[allow(clippy::too_many_arguments)]
pub fn find_conflicts(
    variant_id: &str,
    req: &ResolveRequest,
    graph: &DependencyGraph,
    resolved_files: &HashMap<String, PathBuf>,
    overrides: &HashSet<String>,
    cache: &Path,
    repos: &[Repo],
) -> Vec<VersionConflict> {
    let node_version: HashMap<&str, &str> =
        graph.nodes.iter().map(|n| (n.module.as_str(), n.version.as_str())).collect();

    // Collect every requester per (module, requested_version).
    let mut requesters: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for dep in req.dependencies.iter().chain(&req.intransitive) {
        if let Some((module, version)) = root_module_version(dep) {
            requesters.entry((module, version)).or_default().insert(format!("{variant_id} (direct)"));
        }
    }
    for edge in &graph.edges {
        let from_label = match node_version.get(edge.from.as_str()) {
            Some(v) => format!("{}:{v}", edge.from),
            None => edge.from.clone(),
        };
        requesters.entry((edge.to.clone(), edge.requested.clone())).or_default().insert(from_label);
    }

    // Cache scheme lookups per `org:name:version`.
    let mut scheme_cache: HashMap<(String, String), Option<VersionScheme>> = HashMap::new();
    let mut lookup_scheme = |module: &str,
                             version: &str,
                             fallback_jar_version: Option<&str>|
     -> Option<VersionScheme> {
        let key = (module.to_string(), version.to_string());
        if let Some(cached) = scheme_cache.get(&key) {
            return *cached;
        }
        let (group, artifact) = module.split_once(':')?;
        let jar_key = format!("{module}:{version}");
        let jar = resolved_files.get(&jar_key).map(PathBuf::as_path);
        let mut scheme = cached_pom_version_scheme(cache, repos, group, artifact, version, jar);
        // When checking an evicted version whose jar was not selected, also check sibling/cousin
        // directories of the resolved jar (e.g. local Maven cache `<artifact>/<evicted>/` or flat test dirs).
        if scheme.is_none()
            && let Some(res_ver) = fallback_jar_version
            && let Some(res_jar) = resolved_files.get(&format!("{module}:{res_ver}"))
            && let Some(dir) = res_jar.parent()
        {
            let pom_filename = format!("{artifact}-{version}.pom");
            let candidates =
                [Some(dir.join(&pom_filename)), dir.parent().map(|parent| parent.join(version).join(&pom_filename))];
            for candidate in candidates.into_iter().flatten() {
                if let Ok(text) = fs::read_to_string(&candidate)
                    && let Some(found) = extract_pom_version_scheme(&text)
                {
                    scheme = Some(found);
                    break;
                }
            }
        }
        scheme_cache.insert(key, scheme);
        scheme
    };

    let mut conflicts = Vec::new();
    for ((module, requested), req_by) in &requesters {
        if overrides.contains(module) {
            continue;
        }
        let Some(&resolved) = node_version.get(module.as_str()) else {
            continue;
        };
        if resolved == requested {
            continue;
        }
        // Match sbt's `EvictionError`: check the winning (selected) revision's `info.versionScheme`
        // first, falling back to the evicted revision when the selected POM declares none. Real
        // Maven Central artifacts (e.g. `scalajs-scalalib_2.13:3.9.0` evicting `2.13.18+1.22.0`)
        // publish `<info.versionScheme>always</info.versionScheme>` on the winning version because
        // older already-published POMs are immutable.
        let evicted_ver = unwrap_exact_maven_pin(requested);
        let scheme =
            lookup_scheme(module, resolved, None).or_else(|| lookup_scheme(module, evicted_ver, Some(resolved)));
        let Some(scheme) = scheme else {
            continue;
        };
        if let Compatibility::Incompatible(reason) = check_compatibility(requested, resolved, scheme) {
            let resolved_by: Vec<String> = requesters
                .get(&(module.clone(), resolved.to_string()))
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            conflicts.push(VersionConflict {
                variant: variant_id.to_string(),
                module: module.clone(),
                requested: requested.clone(),
                resolved: resolved.to_string(),
                scheme,
                reason,
                requested_by: req_by.iter().cloned().collect(),
                resolved_by,
            });
        }
    }
    conflicts
}

/// Renders a readable conflict diff suggesting an `overrides:` pin in `settings_file`.
pub fn format_conflict(conflict: &VersionConflict, settings_file: &str) -> String {
    let req_by = if conflict.requested_by.is_empty() {
        String::new()
    } else {
        format!(" (by {})", conflict.requested_by.join(", "))
    };
    let res_by = if conflict.resolved_by.is_empty() {
        String::new()
    } else {
        format!(" (by {})", conflict.resolved_by.join(", "))
    };
    format!(
        "version conflict in {} for {} (versionScheme: {}):\n  \
         - requested: {}{req_by}\n  \
         + resolved:  {}{res_by}\n  \
         incompatible under `{}`: {}\n  \
         help: pin a compatible version in `overrides:` in {settings_file}:\n    \
           overrides:\n      \
             {}: {}\n    \
         or set `policy: {{ versionConflicts: warn }}` in {settings_file} to warn instead of failing",
        conflict.variant,
        conflict.module,
        scheme_name(conflict.scheme),
        conflict.requested,
        conflict.resolved,
        scheme_name(conflict.scheme),
        conflict.reason,
        conflict.module,
        conflict.resolved,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::{GraphEdge, GraphNode};

    #[test]
    fn early_semver_rules() {
        // 1.x+: same major is compatible on upgrade, breaking on major bump or downgrade.
        assert!(check_compatibility("1.0.0", "1.5.0", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("1.5.0", "2.0.0", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("1.5.0", "1.2.0", VersionScheme::EarlySemver).is_compatible());

        // 0.x: same 0.minor is compatible; 0.minor bump or 0.x -> 1.0 is breaking.
        assert!(check_compatibility("0.14.1", "0.14.10", VersionScheme::EarlySemver).is_compatible());
        assert!(check_compatibility("0.0.1", "0.0.2", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("0.14.10", "0.15.0", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("0.14.10", "1.0.0", VersionScheme::EarlySemver).is_compatible());

        // Pre-releases are not compatible with other versions.
        assert!(!check_compatibility("1.0.0-M1", "1.0.0-M2", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("1.0.0-RC1", "1.0.0", VersionScheme::EarlySemver).is_compatible());
        assert!(check_compatibility("1.0.0-RC1", "1.0.0-RC1", VersionScheme::EarlySemver).is_compatible());

        // Flavours must match.
        assert!(check_compatibility("33.0.0-jre", "33.4.0-jre", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("33.0.0-jre", "33.4.0-android", VersionScheme::EarlySemver).is_compatible());
    }

    #[test]
    fn semver_spec_rules() {
        assert!(check_compatibility("1.2.0", "1.9.0", VersionScheme::SemverSpec).is_compatible());
        assert!(!check_compatibility("1.2.0", "2.0.0", VersionScheme::SemverSpec).is_compatible());
        // SemVer 2.0.0 gives no guarantees for 0.x.
        assert!(!check_compatibility("0.14.1", "0.14.2", VersionScheme::SemverSpec).is_compatible());
        assert!(check_compatibility("0.14.1", "0.14.1", VersionScheme::SemverSpec).is_compatible());
    }

    #[test]
    fn pvp_rules() {
        assert!(check_compatibility("1.2.0", "1.2.5", VersionScheme::Pvp).is_compatible());
        assert!(!check_compatibility("1.2.0", "1.3.0", VersionScheme::Pvp).is_compatible());
        assert!(check_compatibility("0.14.1", "0.14.9", VersionScheme::Pvp).is_compatible());
        assert!(!check_compatibility("0.14.1", "0.15.0", VersionScheme::Pvp).is_compatible());
    }

    #[test]
    fn strict_and_always_rules() {
        assert!(check_compatibility("1.2.3", "1.2.3", VersionScheme::Strict).is_compatible());
        assert!(!check_compatibility("1.2.3", "1.2.4", VersionScheme::Strict).is_compatible());

        assert!(check_compatibility("1.0.0", "2.0.0", VersionScheme::Always).is_compatible());
        assert!(check_compatibility("2.0.0", "1.0.0", VersionScheme::Always).is_compatible());
    }

    #[test]
    fn maven_interval_requests() {
        assert!(check_compatibility("[1.0,2.0)", "1.5.0", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("[1.0,2.0)", "2.0.0", VersionScheme::EarlySemver).is_compatible());
        assert!(check_compatibility("[1.2.0]", "1.5.0", VersionScheme::EarlySemver).is_compatible());
        assert!(!check_compatibility("[1.2.0]", "2.0.0", VersionScheme::EarlySemver).is_compatible());
    }

    #[test]
    fn extracts_version_scheme_from_pom_xml() {
        let pom = r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example</groupId>
  <artifactId>lib_3</artifactId>
  <version>2.0.0</version>
  <!-- <properties><info.versionScheme>always</info.versionScheme></properties> -->
  <properties>
    <info.versionScheme> early-semver </info.versionScheme>
  </properties>
</project>"#;
        assert_eq!(extract_pom_version_scheme(pom), Some(VersionScheme::EarlySemver));
        assert_eq!(extract_pom_version_scheme("<project><properties/></project>"), None);
    }

    #[test]
    fn find_conflicts_detects_eviction_and_respects_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let jar_path = dir.path().join("lib-2.0.0.jar");
        let pom_path = dir.path().join("lib-2.0.0.pom");
        fs::write(&jar_path, b"jar").unwrap();
        fs::write(
            &pom_path,
            "<project><properties><info.versionScheme>early-semver</info.versionScheme></properties></project>",
        )
        .unwrap();

        let req = ResolveRequest {
            dependencies: vec!["org.example:dep-a:1.0.0".into(), "org.example:lib:2.0.0".into()],
            ..Default::default()
        };
        let graph = DependencyGraph {
            roots: vec!["org.example:dep-a".into(), "org.example:lib".into()],
            nodes: vec![
                GraphNode { module: "org.example:dep-a".into(), version: "1.0.0".into() },
                GraphNode { module: "org.example:lib".into(), version: "2.0.0".into() },
            ],
            edges: vec![GraphEdge {
                from: "org.example:dep-a".into(),
                to: "org.example:lib".into(),
                requested: "1.0.0".into(),
            }],
        };
        let files = HashMap::from([("org.example:lib:2.0.0".into(), jar_path)]);
        let conflicts = find_conflicts("app@jvm-3", &req, &graph, &files, &HashSet::new(), dir.path(), &[]);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].module, "org.example:lib");
        assert_eq!(conflicts[0].requested, "1.0.0");
        assert_eq!(conflicts[0].resolved, "2.0.0");
        assert_eq!(conflicts[0].requested_by, ["org.example:dep-a:1.0.0"]);
        assert_eq!(conflicts[0].resolved_by, ["app@jvm-3 (direct)"]);

        let rendered = format_conflict(&conflicts[0], "scpm.yaml");
        assert!(rendered.contains("overrides:") && rendered.contains("scpm.yaml"), "{rendered}");

        // With an override on `org.example:lib`, no conflict is reported.
        let overrides = HashSet::from(["org.example:lib".to_string()]);
        let after = find_conflicts("app@jvm-3", &req, &graph, &files, &overrides, dir.path(), &[]);
        assert!(after.is_empty());
    }

    #[test]
    fn extracts_version_scheme_with_cdata_nested_profiles_and_no_xxe() {
        // CDATA and ignored nested <profiles><profile><properties>.
        let pom = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE project [ <!ENTITY xxe SYSTEM "file:///etc/passwd"> ]>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <profiles>
    <profile>
      <properties>
        <info.versionScheme>always</info.versionScheme>
      </properties>
    </profile>
  </profiles>
  <properties>
    <info.versionScheme><![CDATA[ pvp ]]></info.versionScheme>
  </properties>
</project>"#;
        assert_eq!(extract_pom_version_scheme(pom), Some(VersionScheme::Pvp));

        // Only a profile-nested <properties> must NOT be treated as project/properties.
        let profile_only = r#"<project><profiles><profile><properties><info.versionScheme>strict</info.versionScheme></properties></profile></profiles></project>"#;
        assert_eq!(extract_pom_version_scheme(profile_only), None);

        // External entity reference is never expanded.
        let xxe = r#"<!DOCTYPE project [ <!ENTITY s "early-semver"> ]><project><properties><info.versionScheme>&s;</info.versionScheme></properties></project>"#;
        assert_eq!(extract_pom_version_scheme(xxe), None);
    }

    #[test]
    fn find_conflicts_prefers_selected_version_scheme_and_falls_back_to_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let jar_path = dir.path().join("lib-1.3.0.jar");
        let evicted_pom = dir.path().join("lib-1.2.0.pom");
        let selected_pom = dir.path().join("lib-1.3.0.pom");
        fs::write(&jar_path, b"jar").unwrap();
        // Evicted 1.2.0 declared `pvp`; winning 1.3.0 declares `always` (like scalajs-scalalib 3.9.0).
        fs::write(
            &evicted_pom,
            "<project><properties><info.versionScheme>pvp</info.versionScheme></properties></project>",
        )
        .unwrap();
        fs::write(
            &selected_pom,
            "<project><properties><info.versionScheme>always</info.versionScheme></properties></project>",
        )
        .unwrap();

        let req = ResolveRequest {
            dependencies: vec!["org.example:dep-a:1.0.0".into(), "org.example:lib:1.3.0".into()],
            ..Default::default()
        };
        let graph = DependencyGraph {
            roots: vec!["org.example:dep-a".into(), "org.example:lib".into()],
            nodes: vec![
                GraphNode { module: "org.example:dep-a".into(), version: "1.0.0".into() },
                GraphNode { module: "org.example:lib".into(), version: "1.3.0".into() },
            ],
            edges: vec![GraphEdge {
                from: "org.example:dep-a".into(),
                to: "org.example:lib".into(),
                requested: "1.2.0".into(),
            }],
        };
        let files = HashMap::from([("org.example:lib:1.3.0".into(), jar_path)]);
        let conflicts = find_conflicts("app@jvm-3", &req, &graph, &files, &HashSet::new(), dir.path(), &[]);
        assert!(conflicts.is_empty(), "winning revision's `always` scheme allows eviction: {conflicts:?}");

        // When the winning POM declares no versionScheme, fall back to the evicted revision's POM.
        fs::write(&selected_pom, "<project></project>").unwrap();
        let conflicts = find_conflicts("app@jvm-3", &req, &graph, &files, &HashSet::new(), dir.path(), &[]);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].scheme, VersionScheme::Pvp);
    }

    #[test]
    fn xml_parser_ignores_nested_cdata_and_enforces_strict_well_formedness() {
        // CDATA inside a nested child element must not be concatenated into the parent target element.
        let nested_cdata = "<project><properties><info.versionScheme><child><![CDATA[strict]]></child>early-semver</info.versionScheme></properties></project>";
        assert_eq!(extract_pom_version_scheme(nested_cdata), Some(VersionScheme::EarlySemver));

        // Multiple root elements must be rejected.
        let multi_root =
            "<project><properties><info.versionScheme>pvp</info.versionScheme></properties></project><extra/>";
        assert!(extract_xml_texts_at_path(multi_root, &["project", "properties", "info.versionScheme"]).is_err());

        // Mismatched namespace prefix on closing tag must be rejected.
        let bad_prefix =
            "<a:project><a:properties><a:info.versionScheme>pvp</a:info.versionScheme></a:properties></b:project>";
        assert!(extract_xml_texts_at_path(bad_prefix, &["project", "properties", "info.versionScheme"]).is_err());
        let dropped_prefix = "<a:project></project>";
        assert!(extract_xml_texts_at_path(dropped_prefix, &["project"]).is_err());

        // Matching namespace prefixes extract by local name.
        let good_prefix = "<p:project xmlns:p=\"http://maven.apache.org/POM/4.0.0\"><p:properties><p:info.versionScheme><![CDATA[pvp]]></p:info.versionScheme></p:properties></p:project>";
        assert_eq!(extract_pom_version_scheme(good_prefix), Some(VersionScheme::Pvp));
    }
}
