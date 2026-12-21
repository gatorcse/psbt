//! `versionScheme` compatibility rules and update candidate selection (design §5.5).

use crate::config::VersionScheme;
use crate::semver::MavenVersion;

/// Parses a POM `info.versionScheme` or CLI scheme name (`early-semver`, `semver-spec`, `pvp`,
/// `strict`, `always`).
pub fn parse_scheme(s: &str) -> Option<VersionScheme> {
    match s.trim().to_ascii_lowercase().as_str() {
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

/// Whether `v` carries a pre-release qualifier (`alpha`, `beta`, `milestone`/`M1`, `RC`, `CR`,
/// `SNAPSHOT`, `dev`, `ea`, `pre`, `preview`). Post-release or platform flavors (`-jre`, `-android`,
/// `.Final`, `-sp1`) return `false`.
pub fn is_prerelease(v: &str) -> bool {
    let lower = v.trim().to_ascii_lowercase();
    for token in lower.split(['.', '-', '+', '_']) {
        if token.is_empty() {
            continue;
        }
        let alpha: String = token.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
        let rest = &token[alpha.len()..];
        let has_digits = !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
        if matches!(
            alpha.as_str(),
            "alpha" | "beta" | "milestone" | "rc" | "cr" | "snapshot" | "dev" | "ea" | "pre" | "preview"
        ) {
            return true;
        }
        if has_digits && matches!(alpha.as_str(), "a" | "b" | "m") {
            return true;
        }
    }
    false
}

/// Leading dot-separated integer segments before any qualifier or `+` metadata.
fn numeric_segments(v: &str) -> Vec<u64> {
    let base = v.trim().split(['-', '+']).next().unwrap_or_default();
    let mut out = Vec::new();
    for part in base.split('.') {
        if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
            let Ok(n) = part.parse::<u64>() else { break };
            out.push(n);
        } else {
            break;
        }
    }
    out
}

/// Extracts a known platform/JDK flavor suffix (e.g. `-jre`, `-android`) if present, so updates
/// keep the same flavor.
fn flavor_suffix(v: &str) -> Option<&'static str> {
    let lower = v.trim().to_ascii_lowercase();
    if lower.ends_with("-jre") {
        Some("jre")
    } else if lower.ends_with("-android") {
        Some("android")
    } else {
        None
    }
}

/// Whether `candidate` is backward/binary compatible with `current` under `scheme`, following
/// sbt / Coursier `VersionCompatibility` semantics (always requiring `candidate >= current`).
pub fn is_compatible(scheme: VersionScheme, current: &str, candidate: &str) -> bool {
    if current == candidate {
        return true;
    }
    match scheme {
        VersionScheme::Always => return true,
        VersionScheme::Strict => return MavenVersion::parse(candidate) == MavenVersion::parse(current),
        VersionScheme::EarlySemver | VersionScheme::SemverSpec | VersionScheme::Pvp => {}
    }
    if MavenVersion::parse(candidate) < MavenVersion::parse(current) {
        return false;
    }
    let cur = numeric_segments(current);
    let cand = numeric_segments(candidate);
    if cur.is_empty() || cand.is_empty() {
        return false;
    }
    let prefix_len = match scheme {
        VersionScheme::EarlySemver => {
            if cur[0] == 0 {
                2
            } else {
                1
            }
        }
        VersionScheme::SemverSpec => {
            if cur[0] == 0 {
                return false;
            }
            1
        }
        VersionScheme::Pvp => 2,
        VersionScheme::Strict | VersionScheme::Always => unreachable!(),
    };
    if flavor_suffix(current) != flavor_suffix(candidate) {
        return false;
    }
    (0..prefix_len).all(|i| cur.get(i).copied().unwrap_or(0) == cand.get(i).copied().unwrap_or(0))
}

/// Selected upgrade candidates for a dependency version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateVersions {
    /// Highest version newer than `current` that is compatible under the active `versionScheme`.
    pub compatible: Option<String>,
    /// Highest version newer than `current` (even if incompatible / breaking).
    pub latest: Option<String>,
}

/// Newer same-flavor releases following the default prerelease policy.
pub fn upgrades<'a>(
    versions: &'a [String],
    current: &str,
    include_prerelease: bool,
) -> impl Iterator<Item = (MavenVersion, &'a String)> {
    let cur_mv = MavenVersion::parse(current);
    let allow_pre = include_prerelease || is_prerelease(current);
    let cur_flavor = flavor_suffix(current);

    versions.iter().filter_map(move |v| {
        if (!allow_pre && is_prerelease(v)) || cur_flavor != flavor_suffix(v) {
            return None;
        }
        let mv = MavenVersion::parse(v);
        (mv > cur_mv).then_some((mv, v))
    })
}

/// Chooses the best `compatible` and `latest` candidate versions from `versions` for `current`.
pub fn pick_candidates(
    versions: &[String],
    current: &str,
    scheme: VersionScheme,
    include_prerelease: bool,
) -> CandidateVersions {
    let mut compatible: Option<(MavenVersion, &String)> = None;
    let mut latest: Option<(MavenVersion, &String)> = None;

    for (mv, v) in upgrades(versions, current, include_prerelease) {
        if latest.as_ref().is_none_or(|(best, _)| mv > *best) {
            latest = Some((mv.clone(), v));
        }
        if is_compatible(scheme, current, v) && compatible.as_ref().is_none_or(|(best, _)| mv > *best) {
            compatible = Some((mv, v));
        }
    }

    CandidateVersions { compatible: compatible.map(|(_, v)| v.clone()), latest: latest.map(|(_, v)| v.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prerelease_detection() {
        assert!(!is_prerelease("2.13.0"));
        assert!(!is_prerelease("33.4.0-jre"));
        assert!(!is_prerelease("4.1.115.Final"));
        assert!(!is_prerelease("1.0.0-sp1"));
        assert!(is_prerelease("3.8.0-RC1"));
        assert!(is_prerelease("2.0.0-M1"));
        assert!(is_prerelease("1.0.0-alpha.2"));
        assert!(is_prerelease("1.0.0-beta1"));
        assert!(is_prerelease("1.0.0-SNAPSHOT"));
        assert!(is_prerelease("1.0.0-a1"));
        assert!(is_prerelease("1.0.0-b2"));
        assert!(is_prerelease("1.0.0-m3"));
    }

    #[test]
    fn compatibility_across_all_five_schemes() {
        assert!(is_compatible(VersionScheme::EarlySemver, "1.0.0", "1.5.2"));
        assert!(!is_compatible(VersionScheme::EarlySemver, "1.0.0", "2.0.0"));
        assert!(is_compatible(VersionScheme::EarlySemver, "0.14.10", "0.14.14"));
        assert!(!is_compatible(VersionScheme::EarlySemver, "0.14.10", "0.15.0"));
        assert!(!is_compatible(VersionScheme::EarlySemver, "1.5.0", "1.4.0"));

        assert!(is_compatible(VersionScheme::SemverSpec, "2.1.0", "2.9.0"));
        assert!(!is_compatible(VersionScheme::SemverSpec, "2.1.0", "3.0.0"));
        assert!(!is_compatible(VersionScheme::SemverSpec, "0.14.10", "0.14.11"));
        assert!(is_compatible(VersionScheme::SemverSpec, "0.14.10", "0.14.10"));

        assert!(is_compatible(VersionScheme::Pvp, "1.2.0", "1.2.9"));
        assert!(!is_compatible(VersionScheme::Pvp, "1.2.0", "1.3.0"));
        assert!(is_compatible(VersionScheme::Pvp, "1", "1.0.5"));

        assert!(is_compatible(VersionScheme::Strict, "1.0.0", "1.0.0"));
        assert!(!is_compatible(VersionScheme::Strict, "1.0.0", "1.0.1"));

        assert!(is_compatible(VersionScheme::Always, "1.0.0", "9.0.0"));
    }

    #[test]
    fn picks_compatible_and_latest_respecting_prereleases_and_flavor() {
        let versions: Vec<String> = vec!["0.14.9", "0.14.10", "0.14.14", "0.15.0-M1", "0.15.0", "0.16.0-RC1"]
            .into_iter()
            .map(String::from)
            .collect();
        let c = pick_candidates(&versions, "0.14.10", VersionScheme::EarlySemver, false);
        assert_eq!(c.compatible.as_deref(), Some("0.14.14"));
        assert_eq!(c.latest.as_deref(), Some("0.15.0"));

        let c_pre = pick_candidates(&versions, "0.14.10", VersionScheme::EarlySemver, true);
        assert_eq!(c_pre.compatible.as_deref(), Some("0.14.14"));
        assert_eq!(c_pre.latest.as_deref(), Some("0.16.0-RC1"));

        let guava: Vec<String> =
            ["33.4.0-jre", "33.5.0-android", "33.5.0", "33.5.0-jre"].into_iter().map(String::from).collect();
        let g = pick_candidates(&guava, "33.4.0-jre", VersionScheme::EarlySemver, false);
        assert_eq!(g.compatible.as_deref(), Some("33.5.0-jre"));
        assert_eq!(g.latest.as_deref(), Some("33.5.0-jre"));
        assert!(!is_compatible(VersionScheme::EarlySemver, "33.4.0-jre", "33.5.0-android"));
        assert!(!is_compatible(VersionScheme::EarlySemver, "33.4.0-jre", "33.5.0"));
    }
}
