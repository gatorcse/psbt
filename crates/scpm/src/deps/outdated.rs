//! `scpm outdated`: query configured repositories for newer dependency versions, reporting
//! current locked vs wanted (in-range) vs latest with `versionScheme` compatibility info.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use crate::cache;
use crate::config::VersionScheme;
use crate::coord::Coord;
use crate::filter;
use crate::graph::Graph;
use crate::install::{self, specifier_key};
use crate::lockfile::Lockfile;
use crate::semver::{MavenVersion, Range, latest_release};
use crate::version::VersionSpec;
use crate::version_scheme::{cached_pom_version_scheme, check_compatibility, scheme_name};
use crate::workspace::{self, Dependency, Variant, Workspace};

use super::DepsError;
use super::artifact_name_for;
use super::metadata::fetch_versions_batch;

#[derive(Debug, Clone, Default)]
pub struct OutdatedOptions {
    /// Workspace module/variant selectors (`-F` / positional targets).
    pub filters: Vec<String>,
    /// Include prerelease versions when computing `latest`.
    pub prerelease: bool,
    /// Include up-to-date dependencies in the report as well.
    pub all: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedEntry {
    pub coord: String,
    pub artifact: String,
    pub current: String,
    pub wanted: String,
    pub latest: String,
    pub spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    pub version_scheme: VersionScheme,
    pub compatible: bool,
    pub variants: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedReport {
    pub outdated: Vec<OutdatedEntry>,
    pub up_to_date: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Picks the newest version from `available`, matching `current`'s flavour when present and
/// filtering prereleases unless `include_prerelease` or `current` itself is a prerelease.
pub(crate) fn pick_latest_for(available: &[String], current: &str, include_prerelease: bool) -> Option<String> {
    let cur = MavenVersion::parse(current);
    let allow_pre = include_prerelease || cur.is_prerelease();
    let cur_flavour = cur.flavour();

    let candidates: Vec<&str> = available
        .iter()
        .map(String::as_str)
        .filter(|s| {
            let mv = MavenVersion::parse(s);
            if !allow_pre && mv.is_prerelease() {
                return false;
            }
            if cur_flavour.is_some() { mv.flavour() == cur_flavour } else { true }
        })
        .collect();

    if cur_flavour.is_none() {
        let plain: Vec<&str> =
            candidates.iter().copied().filter(|s| MavenVersion::parse(s).flavour().is_none()).collect();
        if let Some(best) = plain.into_iter().max_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b))) {
            return Some(best.to_string());
        }
    }
    if allow_pre {
        candidates.into_iter().max_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b))).map(str::to_string)
    } else {
        latest_release(candidates).map(str::to_string)
    }
}

/// Resolves the current locked (or declared exact) version for `dep` in `variant`.
pub(crate) fn current_version_of(lock: Option<&Lockfile>, variant: &Variant, dep: &Dependency) -> Option<String> {
    if let Some(l) = lock
        && let Some(vl) = l.variants.get(&variant.id)
        && let Some(spec) = vl.specifiers.get(&specifier_key(variant, dep))
        && let Some(ver) = &spec.version
    {
        return Some(ver.clone());
    }
    match &dep.version {
        VersionSpec::Exact { version } => Some(version.clone()),
        _ => None,
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct DepGroupKey {
    coord: String,
    artifact: String,
    effective: String,
    current: String,
}

struct GroupInfo {
    coord: Coord,
    artifact: String,
    spec_display: String,
    effective_version: VersionSpec,
    catalog: Option<String>,
}

pub fn outdated(start: &Path, opts: &OutdatedOptions) -> Result<OutdatedReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filters, &cwd)?;
    let (repos, machine) = install::repositories(&ws)?;
    let cache_dir = cache::cache_dir();

    let mut warnings = ws.warnings.clone();
    warnings.extend(machine.warnings.iter().cloned());

    let lock = match Lockfile::read(&ws.root) {
        Ok(Some(l)) => Some(l),
        Ok(None) => {
            warnings.push("no scpm-lock.yaml found; using declared manifest versions".into());
            None
        }
        Err(e) => {
            warnings.push(format!("cannot read scpm-lock.yaml ({e}); using declared manifest versions"));
            None
        }
    };

    // Group dependencies by `(coord_str, artifact, effective_spec, current)`.
    let mut grouped: BTreeMap<DepGroupKey, (GroupInfo, BTreeSet<String>)> = BTreeMap::new();
    let mut query_pairs: Vec<(String, String)> = Vec::new();

    for v in ws.variants().filter(|v| selected.contains(&v.id)) {
        for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms) {
            let Some(current) = current_version_of(lock.as_ref(), v, dep) else {
                continue;
            };
            let artifact = artifact_name_for(v, &dep.coord);
            let catalog = match VersionSpec::parse(&dep.spec) {
                VersionSpec::Catalog { catalog } => Some(catalog.unwrap_or_else(|| "default".to_string())),
                _ => None,
            };
            let effective_str = dep.version.to_string();
            let key = DepGroupKey {
                coord: dep.coord.to_string(),
                artifact: artifact.clone(),
                effective: effective_str.clone(),
                current,
            };
            let pair = (dep.coord.org.clone(), artifact.clone());
            if !query_pairs.contains(&pair) {
                query_pairs.push(pair);
            }
            grouped
                .entry(key)
                .or_insert_with(|| {
                    (
                        GroupInfo {
                            coord: dep.coord.clone(),
                            artifact,
                            spec_display: effective_str,
                            effective_version: dep.version.clone(),
                            catalog,
                        },
                        BTreeSet::new(),
                    )
                })
                .1
                .insert(v.id.clone());
        }
    }

    let fetched = fetch_versions_batch(&query_pairs, &repos, machine).map_err(DepsError::Command)?;

    let mut entries: Vec<OutdatedEntry> = Vec::new();
    let mut up_to_date = 0usize;

    for (DepGroupKey { coord: coord_str, current, .. }, (info, variants)) in grouped {
        let pair = (info.coord.org.clone(), info.artifact.clone());
        let available = match fetched.get(&pair) {
            Some(Ok(v)) => v.as_slice(),
            Some(Err(e)) => {
                warnings.push(format!("{}:{}: {e}", info.coord.org, info.artifact));
                continue;
            }
            None => continue,
        };
        if available.is_empty() {
            continue;
        }
        let cur_mv = MavenVersion::parse(&current);
        let wanted = match &info.effective_version {
            VersionSpec::Range { range } => Range::parse(range)
                .ok()
                .and_then(|r| r.select(available.iter().map(String::as_str)))
                .map(str::to_string)
                .unwrap_or_else(|| current.clone()),
            _ => current.clone(),
        };
        let latest = pick_latest_for(available, &current, opts.prerelease).unwrap_or_else(|| current.clone());

        let wanted_mv = MavenVersion::parse(&wanted);
        let latest_mv = MavenVersion::parse(&latest);
        let is_outdated = wanted_mv > cur_mv || latest_mv > cur_mv;

        if !is_outdated {
            up_to_date += 1;
            if !opts.all {
                continue;
            }
        }

        let scheme = cached_pom_version_scheme(&cache_dir, &repos, &info.coord.org, &info.artifact, &current, None)
            .unwrap_or(VersionScheme::EarlySemver);
        let compatible = check_compatibility(&current, &latest, scheme).is_compatible();

        entries.push(OutdatedEntry {
            coord: coord_str,
            artifact: format!("{}:{}", info.coord.org, info.artifact),
            current,
            wanted,
            latest,
            spec: info.spec_display,
            catalog: info.catalog,
            version_scheme: scheme,
            compatible,
            variants: variants.into_iter().collect(),
        });
    }

    Ok(OutdatedReport { outdated: entries, up_to_date, warnings })
}

pub fn render_outdated(report: &OutdatedReport) -> String {
    if report.outdated.is_empty() {
        return format!("All {} checked dependencies are up to date.\n", report.up_to_date);
    }
    let headers = ["Coordinate", "Current", "Wanted", "Latest", "Spec", "Scheme", "Compatible"];
    let rows: Vec<[String; 7]> = report
        .outdated
        .iter()
        .map(|e| {
            let spec = match &e.catalog {
                Some(c) => format!("{} ({c})", e.spec),
                None => e.spec.clone(),
            };
            [
                e.coord.clone(),
                e.current.clone(),
                e.wanted.clone(),
                e.latest.clone(),
                spec,
                scheme_name(e.version_scheme).to_string(),
                if e.compatible { "yes".into() } else { "breaking".into() },
            ]
        })
        .collect();
    let mut widths = [0usize; 7];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.len();
    }
    for r in &rows {
        for (i, cell) in r.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    let mut out = String::new();
    let write_row = |out: &mut String, cols: &[&str; 7]| {
        for (i, c) in cols.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            if i + 1 == cols.len() {
                out.push_str(c);
            } else {
                out.push_str(&format!("{:<width$}", c, width = widths[i]));
            }
        }
        out.push('\n');
    };
    write_row(&mut out, &headers);
    for r in &rows {
        let refs = [&r[0] as &str, &r[1], &r[2], &r[3], &r[4], &r[5], &r[6]];
        write_row(&mut out, &refs);
    }
    out
}

/// Helper used by tests or callers that want to verify `Workspace` is in scope.
#[allow(dead_code)]
fn _uses_ws(_: &Workspace) {}
