//! Read-only, owner-wide release discovery for bots with their own ignore rules.
use std::collections::BTreeMap;
use std::path::Path;

use scpk_fs::cache;
use scpk_model::{graph::Graph, version::VersionSpec, version_scheme, workspace};
use scpk_resolve::{install, resolver::ResolverContext};
use serde::Serialize;

use super::{DepsError, MetadataContext, Scheme, ownership::collect_dep_groups, scheme::Metadata, update::exact_pin};

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CandidateReport {
    #[schemars(extend("const" = true))]
    pub ok: bool,
    #[schemars(extend("const" = 1))]
    pub schema_version: u32,
    pub id: String,
    pub coord: String,
    pub current: String,
    /// Compatibility of each required concrete Maven module at the current pin.
    pub modules: BTreeMap<String, Scheme>,
    /// Compatible upgrades common to all consumers, newest Maven version first.
    pub candidates: Vec<Candidate>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub version: String,
    /// UTC RFC 3339, newest publication across all consumers. Null when unknown.
    pub released_at: Option<String>,
}

pub fn candidates(start: &Path, id: &str, pre: bool) -> Result<CandidateReport, DepsError> {
    let ws = workspace::load(start)?;
    Graph::build(&ws)?;
    let selected = ws.variants().map(|v| v.id.clone()).collect();
    let groups = collect_dep_groups(&ws, &selected, &[]);
    let by_id = super::ownership::declaration_indices(&groups)?;
    let index = by_id
        .get(id)
        .ok_or_else(|| DepsError::Usage("unknown dependency owner. Refresh the ID with `scpk deps --json`".into()))?;
    let group = &groups[*index];

    let (repos, machine) = install::repositories(&ws)?;
    let cache = cache::cache_dir();
    let ctx = MetadataContext { resolver: ResolverContext::new(machine, &repos, &cache), cancel: None };
    // Do not expose raw repository failures (URLs, credentials or machine paths).
    let mut metadata = Metadata::new(&ws, &ctx, None, false);
    let common = metadata.versions_with_context(group, |module, err| diagnostic(err, "version metadata", module))?;
    let mut modules = BTreeMap::new();
    for module in &group.maven_modules {
        if !metadata.has_versions(module) {
            return Err(DepsError::Command(format!("no version metadata available for {module}")));
        }
        let scheme = metadata
            .scheme(module, &group.current, &mut Vec::new())
            .map_err(|e| diagnostic(e, "compatibility", module))?;
        modules.insert(module.clone(), scheme);
    }
    let mut eligible: Vec<_> = version_scheme::upgrades(&common, &group.current, pre)
        .filter(|(_, v)| modules.values().all(|s| s.compatible(&group.current, v)))
        .filter(|(_, v)| {
            VersionSpec::parse(v).ok().and_then(|spec| exact_pin(&group.coord, spec).ok()).as_ref() == Some(*v)
        })
        .collect();
    eligible.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.cmp(y)));
    // Rustier lists versions but does not yet expose per-release timestamps.
    // Neither the cache mtime nor the module metadata timestamp is a release date.
    let candidates =
        eligible.into_iter().map(|(_, version)| Candidate { version: version.clone(), released_at: None }).collect();
    Ok(CandidateReport {
        ok: true,
        schema_version: 1,
        id: id.to_owned(),
        coord: group.coord.to_string(),
        current: group.current.clone(),
        modules,
        candidates,
        warnings: ws.warnings,
    })
}

// Only rewrite resolver diagnostics that can contain repository URLs or paths.
// Preserve the error variant, especially configuration and cancellation errors.
fn diagnostic(mut error: DepsError, operation: &str, module: &str) -> DepsError {
    use scpk_resolve::resolver::ResolverError;
    match &mut error {
        DepsError::Install(crate::InstallError::Install(engine)) => {
            if let install::InstallError::Resolver(resolver) = engine.as_mut() {
                let (message, hint) = match resolver {
                    ResolverError::Setup(msg) => (msg, "check repository configuration"),
                    ResolverError::Failed(msg) => (msg, "check repository access, credentials and metadata"),
                };
                *message = format!("could not verify {operation} for {module}. {hint}");
            }
        }
        DepsError::Command(message) => {
            *message =
                format!("could not verify {operation} for {module}. Check the current POM and its info.versionScheme");
        }
        _ => {}
    }
    error
}
