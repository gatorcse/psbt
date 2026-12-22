//! Workspace release-age policy. A single clock sample governs a whole selection.
use std::time::{Duration, SystemTime};

use globset::{Glob, GlobMatcher};
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339, macros::format_description};

use crate::config::{Policy, ReleaseAgeExclude};
use crate::diag::Diagnostic;
use crate::version::VersionSpec;

#[derive(Clone, Debug)]
pub struct ReleaseAge {
    now: SystemTime,
    minimum: Duration,
    label: String,
    exclusions: Vec<Exclusion>,
}

#[derive(Clone, Debug)]
struct Exclusion {
    module: GlobMatcher,
    version: Option<String>,
    expires: Option<Date>,
}

fn duration(value: &str) -> Option<Duration> {
    let (count, unit) = value.split_at_checked(value.len().checked_sub(1)?)?;
    let seconds = match unit {
        "d" => 86400,
        "h" => 3600,
        "m" => 60,
        _ => return None,
    };
    if !count.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = count.parse::<u64>().ok()?.checked_mul(seconds)?;
    (n > 0).then(|| Duration::from_secs(n))
}

fn exclusion(rule: &ReleaseAgeExclude) -> Result<Exclusion, &'static str> {
    let (raw, expires) = match rule {
        ReleaseAgeExclude::Pattern(raw) => (raw, None),
        ReleaseAgeExclude::Entry { coord, expires, .. } => (coord, expires.as_deref()),
    };
    let (module, version) = match raw.split_once('@') {
        Some((m, v))
            if !v.is_empty()
                && !v.contains(['@', ':', '?', '[', ']'])
                && v.trim() == v
                && matches!(VersionSpec::parse(v), Ok(VersionSpec::Exact { .. })) =>
        {
            (m, Some(v.to_owned()))
        }
        Some(_) => return Err("expected an exact version after `@`"),
        None => (raw.as_str(), None),
    };
    if module.split(':').count() != 2
        || module.split(':').any(str::is_empty)
        || module.contains(['?', '[', ']', '{', '}', '/', '\\'])
        || module.chars().any(char::is_whitespace)
    {
        return Err("expected a concrete Maven `group:artifact` or pattern such as `com.acme:*`");
    }
    if matches!(rule, ReleaseAgeExclude::Entry { .. }) && (version.is_none() || module.contains('*')) {
        return Err("an exclusion entry requires an exact `group:artifact@version`");
    }
    let module = Glob::new(module).map_err(|_| "invalid Maven module pattern")?.compile_matcher();
    let expires = expires
        .map(|raw| Date::parse(raw, format_description!("[year]-[month]-[day]")))
        .transpose()
        .map_err(|_| "expected a valid YYYY-MM-DD expiry date")?;
    Ok(Exclusion { module, version, expires })
}

impl ReleaseAge {
    pub fn parse(policy: &Policy) -> Result<Option<Self>, Diagnostic> {
        let exclusions = policy
            .minimum_release_age_exclude
            .iter()
            .enumerate()
            .map(|(i, rule)| {
                exclusion(rule)
                    .map_err(|msg| Diagnostic::new(msg).at_key(format!("policy.minimumReleaseAgeExclude[{i}]")))
            })
            .collect::<Result<_, _>>()?;
        let Some(label) = &policy.minimum_release_age else { return Ok(None) };
        let minimum = duration(label).ok_or_else(|| {
            Diagnostic::new("expected a positive duration such as `30m`, `12h` or `1d`")
                .at_key("policy.minimumReleaseAge")
        })?;
        Ok(Some(Self { now: SystemTime::now(), minimum, label: label.clone(), exclusions }))
    }

    pub fn exempt(&self, module: &str, version: &str) -> bool {
        self.exclusions.iter().any(|e| {
            e.module.is_match(module)
                && e.version.as_deref().is_none_or(|v| v == version)
                && e.expires.is_none_or(|d| OffsetDateTime::from(self.now).date() < d)
        })
    }

    /// Call only for a non-exempt concrete module.
    pub fn check(&self, module: &str, version: &str, timestamp: Option<SystemTime>) -> Result<(), String> {
        let reason = match timestamp {
            Some(t) if self.now.duration_since(t).is_ok_and(|age| age >= self.minimum) => return Ok(()),
            Some(t) => format!("POM Last-Modified {} is too recent", timestamp_utc(t)),
            None => "no usable POM Last-Modified timestamp".to_owned(),
        };
        Err(format!("{module}:{version} does not meet policy.minimumReleaseAge ({}): {reason}", self.label))
    }
}

/// Format a validated HTTP timestamp for the candidates contract and diagnostics.
pub fn timestamp_utc(t: SystemTime) -> String {
    OffsetDateTime::from(t).format(&Rfc3339).expect("HTTP dates fit RFC 3339")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_inclusive_and_future_or_unknown_dates_are_rejected() {
        for raw in ["", "0h", "-1m", "1.5d", "3", "30s", "18446744073709551615d", "é"] {
            assert!(duration(raw).is_none(), "{raw}");
        }
        let p = Policy { minimum_release_age: Some("24h".into()), ..Default::default() };
        let age = ReleaseAge::parse(&p).unwrap().unwrap();
        let cutoff = age.now - duration("1d").unwrap();
        assert!(age.check("a:b", "1", Some(cutoff)).is_ok());
        for t in [None, Some(cutoff + Duration::from_secs(1)), Some(age.now + Duration::from_secs(1))] {
            assert!(age.check("a:b", "1", t).is_err());
        }
    }

    #[test]
    fn exact_exemptions_expire_at_the_start_of_the_utc_day() {
        let p:Policy=serde_yaml_ng::from_str("minimumReleaseAge: 30m\nminimumReleaseAgeExclude:\n  - com.acme:*\n  - coord: a:b_3@1\n    expires: 1970-01-02\n").unwrap();
        let mut age = ReleaseAge::parse(&p).unwrap().unwrap();
        age.now = SystemTime::UNIX_EPOCH;
        assert!(age.exempt("com.acme:internal", "2"));
        assert!(!age.exempt("com.acme.other:internal", "2"));
        assert!(age.exempt("a:b_3", "1"));
        assert!(!age.exempt("a:b_3", "2"));
        age.now += Duration::from_secs(86400);
        assert!(!age.exempt("a:b_3", "1"));
    }
}
