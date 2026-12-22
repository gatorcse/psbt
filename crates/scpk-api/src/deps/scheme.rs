//! Compatibility belongs to the published artifact at the declared version.
//! A classpath's retained version may have a different scheme or none at all.

use std::collections::HashMap;
use std::fmt;

use scpk_model::config::VersionScheme;
use scpk_model::version_scheme::{self, CandidateVersions};
use scpk_model::workspace::Workspace;
use scpk_resolve::resolver::{ResolveRequest, RootDependency};
use serde::Serialize;

use super::ownership::DepGroup;
use super::{DepsError, MetadataContext, fetch_common_versions, metadata_jdk};

#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Scheme {
    pub version_scheme: Option<VersionScheme>,
    pub scheme_source: &'static str,
}

impl Scheme {
    pub const PIN: Self = Self { version_scheme: None, scheme_source: "pin" };
    const UNAVAILABLE: Self = Self { version_scheme: None, scheme_source: "unavailable" };

    fn choose(published: Option<VersionScheme>, fallback: Option<VersionScheme>) -> Self {
        let (scheme, source) = match (published, fallback) {
            (Some(s), _) => (s, "pom"),
            (None, Some(s)) => (s, "flag"),
            (None, None) => (VersionScheme::EarlySemver, "default"),
        };
        Self { version_scheme: Some(scheme), scheme_source: source }
    }

    pub fn compatible(self, current: &str, target: &str) -> bool {
        self.version_scheme.is_some_and(|s| version_scheme::is_compatible(s, current, target))
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(s) = self.version_scheme {
            write!(f, "{} ({})", version_scheme::scheme_name(s), self.scheme_source)
        } else {
            f.write_str(self.scheme_source)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Suggestions {
    Compatible,
    Latest,
    Both,
}

pub(super) struct Metadata<'a> {
    ctx: &'a MetadataContext<'a>,
    jdk: String,
    fallback: Option<VersionScheme>,
    allow_unavailable: bool,
    schemes: HashMap<(String, String), Scheme>,
    versions: super::Listings,
}

impl<'a> Metadata<'a> {
    pub fn new(
        ws: &Workspace,
        ctx: &'a MetadataContext<'a>,
        fallback: Option<VersionScheme>,
        allow_unavailable: bool,
    ) -> Self {
        Self {
            ctx,
            jdk: metadata_jdk(ws),
            fallback,
            allow_unavailable,
            schemes: HashMap::new(),
            versions: HashMap::new(),
        }
    }

    fn lookup(&self, module: &str, version: &str) -> Result<Scheme, DepsError> {
        let root = format!("{module}:{version}");
        let request = ResolveRequest {
            roots: vec![RootDependency { transitive: false, ..RootDependency::new(module, version) }],
            ..Default::default()
        };
        let ctx = self.ctx;
        let graph = ctx
            .resolver
            .graph(&request, &scpk_jvm::jdk::host().system, &self.jdk)
            .map_err(|e| DepsError::from(scpk_resolve::install::InstallError::from(e)))?;
        let node = graph.nodes.iter().find(|n| n.module == module && n.version == version).ok_or_else(|| {
            let resolved = graph.nodes.iter().map(|n| format!("{}:{}", n.module, n.version)).collect::<Vec<_>>();
            let detail = if resolved.is_empty() { "no artifacts".to_string() } else { resolved.join(", ") };
            DepsError::Command(format!("cannot verify the POM for `{root}`: the resolver returned {detail}"))
        })?;
        let published = node
            .version_scheme
            .as_deref()
            .map(|raw| {
                // Rustier's VersionCompatibility::Default delegates to PackVer.
                // A literal POM value of "default" is distinct from an absent property.
                if raw.trim().eq_ignore_ascii_case("default") {
                    return Ok(VersionScheme::Pvp);
                }
                version_scheme::parse_scheme(raw).ok_or_else(|| {
                    DepsError::Command(format!(
                        "unsupported info.versionScheme `{raw}` in the POM for `{root}`. To bypass compatibility checks, use an exact pin, `update --latest` or `dedupe --force`."
                    ))
                })
            })
            .transpose()?;
        Ok(Scheme::choose(published, self.fallback))
    }

    pub fn scheme(&mut self, module: &str, version: &str, warnings: &mut Vec<String>) -> Result<Scheme, DepsError> {
        let key = (module.to_owned(), version.to_owned());
        if let Some(s) = self.schemes.get(&key) {
            return Ok(*s);
        }
        self.ctx.check_access()?;
        let scheme = match self.lookup(module, version) {
            Ok(s) => s,
            Err(e) if self.allow_unavailable => {
                warnings.push(format!("compatibility unavailable for `{module}:{version}`: {e}"));
                Scheme::UNAVAILABLE
            }
            Err(e) => return Err(e),
        };
        self.schemes.insert(key, scheme);
        Ok(scheme)
    }

    pub fn has_versions(&self, module: &str) -> bool {
        self.versions.get(module).is_some_and(|versions| !versions.versions.is_empty())
    }

    pub fn eligibility(&self, group: &DepGroup, version: &str, dates: bool) -> Result<super::Eligibility, DepsError> {
        self.ctx.eligibility(&self.versions, &group.maven_modules, version, dates)
    }

    pub fn versions(&mut self, group: &DepGroup) -> Result<Vec<String>, DepsError> {
        self.versions_with_context(group, |_, e| e)
    }

    pub fn versions_with_context(
        &mut self,
        group: &DepGroup,
        on_failure: impl Fn(&str, DepsError) -> DepsError,
    ) -> Result<Vec<String>, DepsError> {
        fetch_common_versions(self.ctx, &group.maven_modules, &mut self.versions, on_failure)
    }

    /// A shared declaration can cover several Scala artifacts. Require every
    /// POM to allow the bump and report the scheme that limited the selection.
    pub fn restrict(
        &mut self,
        group: &DepGroup,
        allowed: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) -> Result<Scheme, DepsError> {
        let mut limiting = None;
        for module in &group.maven_modules {
            let scheme = self.scheme(module, &group.current, warnings)?;
            let before = allowed.len();
            allowed.retain(|v| scheme.compatible(&group.current, v));
            if limiting.is_none() || allowed.len() < before || scheme.version_scheme.is_none() {
                limiting = Some(scheme);
            }
        }
        Ok(limiting.expect("selected dependency has an artifact"))
    }

    pub fn candidates(
        &mut self,
        group: &DepGroup,
        pre: bool,
        warnings: &mut Vec<String>,
        mode: Suggestions,
    ) -> Result<(CandidateVersions, Scheme), DepsError> {
        let available = self.versions(group)?;
        // Keep the single-module fast path for projects without an age policy.
        if self.ctx.age.is_none() && group.maven_modules.len() == 1 {
            let module = group.maven_modules.first().expect("one artifact");
            let scheme = self.scheme(module, &group.current, warnings)?;
            if let Some(s) = scheme.version_scheme {
                return Ok((version_scheme::pick_candidates(&available, &group.current, s, pre), scheme));
            }
        }
        let mut compatible = available.clone();
        let scheme = self.restrict(group, &mut compatible, warnings)?;
        if self.ctx.age.is_none() {
            let pick = |versions: &[String]| {
                version_scheme::pick_candidates(versions, &group.current, VersionScheme::Always, pre).latest
            };
            return Ok((CandidateVersions { latest: pick(&available), compatible: pick(&compatible) }, scheme));
        }

        // Only outdated needs both answers. update skips incompatible probes
        // unless --latest was requested. Stop once both answers are known.
        let mut result = CandidateVersions::default();
        let mut ordered: Vec<_> = version_scheme::upgrades(&available, &group.current, pre).collect();
        ordered.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.cmp(y)));
        let compatible: std::collections::HashSet<_> = compatible.iter().collect();
        for (_, version) in ordered {
            let allowed = compatible.contains(version);
            if !allowed && (mode == Suggestions::Compatible || result.latest.is_some()) {
                continue;
            }
            if let super::Eligibility::Blocked(reason) = self.eligibility(group, version, false)? {
                warnings.push(format!("skipping {reason}"));
                continue;
            }
            result.latest.get_or_insert_with(|| version.clone());
            if mode == Suggestions::Latest {
                break;
            }
            if allowed {
                result.compatible = Some(version.clone());
                break;
            }
        }
        Ok((result, scheme))
    }
}
