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

/// A dependency whose available versions could not be checked (unlocked range, repository error, or no metadata).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UncheckedEntry {
    pub coord: String,
    pub artifact: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    pub spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    pub reason: String,
    pub variants: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedReport {
    pub outdated: Vec<OutdatedEntry>,
    pub up_to_date: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<UncheckedEntry>,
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

/// Resolves the current locked (or declared exact) version for `dep` in `variant`, for reporting.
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

/// Resolves the lower-bound baseline version for update planning: uses the manifest's current
/// effective exact pin (not a stale locked version) when exact, else falls back to the locked
/// version for ranged dependencies.
pub(crate) fn update_baseline_of(lock: Option<&Lockfile>, variant: &Variant, dep: &Dependency) -> Option<String> {
    match &dep.version {
        VersionSpec::Exact { version } => Some(version.clone()),
        _ => current_version_of(lock, variant, dep),
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct DepGroupKey {
    coord: String,
    artifact: String,
    effective: String,
    catalog: Option<String>,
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

    // Group dependencies by `(coord_str, artifact, effective_spec, catalog, current)`.
    let mut grouped: BTreeMap<DepGroupKey, (GroupInfo, BTreeSet<String>)> = BTreeMap::new();
    let mut unlocked: BTreeMap<(String, String, String, Option<String>), BTreeSet<String>> = BTreeMap::new();
    let mut query_pairs: Vec<(String, String)> = Vec::new();

    for v in ws.variants().filter(|v| selected.contains(&v.id)) {
        for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms) {
            let artifact = artifact_name_for(v, &dep.coord);
            let catalog = match VersionSpec::parse(&dep.spec) {
                VersionSpec::Catalog { catalog } => Some(catalog.unwrap_or_else(|| "default".to_string())),
                _ => None,
            };
            let effective_str = dep.version.to_string();
            let Some(current) = current_version_of(lock.as_ref(), v, dep) else {
                let artifact_display = format!("{}:{artifact}", dep.coord.org);
                unlocked
                    .entry((dep.coord.to_string(), artifact_display, effective_str, catalog))
                    .or_default()
                    .insert(v.id.clone());
                continue;
            };
            let key = DepGroupKey {
                coord: dep.coord.to_string(),
                artifact: artifact.clone(),
                effective: effective_str.clone(),
                catalog: catalog.clone(),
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
    let mut unchecked: Vec<UncheckedEntry> = unlocked
        .into_iter()
        .map(|((coord, artifact, spec, catalog), variants)| UncheckedEntry {
            coord,
            artifact,
            current: None,
            spec,
            catalog,
            reason: "no locked version for this range (run `scpm install` to lock)".into(),
            variants: variants.into_iter().collect(),
        })
        .collect();
    let mut up_to_date = 0usize;

    for (DepGroupKey { coord: coord_str, current, .. }, (info, variants)) in grouped {
        let pair = (info.coord.org.clone(), info.artifact.clone());
        let artifact_display = format!("{}:{}", info.coord.org, info.artifact);
        let variant_list: Vec<String> = variants.into_iter().collect();
        let Some(res) = fetched.get(&pair) else {
            unchecked.push(UncheckedEntry {
                coord: coord_str,
                artifact: artifact_display,
                current: Some(current),
                spec: info.spec_display,
                catalog: info.catalog,
                reason: "metadata query did not complete".into(),
                variants: variant_list,
            });
            continue;
        };
        if !res.errors.is_empty() {
            let msg = format!("{artifact_display}: {}", res.errors.join("; "));
            if !warnings.contains(&msg) {
                warnings.push(msg);
            }
        }
        if res.failed_completely() {
            unchecked.push(UncheckedEntry {
                coord: coord_str,
                artifact: artifact_display,
                current: Some(current),
                spec: info.spec_display,
                catalog: info.catalog,
                reason: res.errors.join("; "),
                variants: variant_list,
            });
            continue;
        }
        let available = res.versions.as_slice();
        if available.is_empty() {
            unchecked.push(UncheckedEntry {
                coord: coord_str,
                artifact: artifact_display,
                current: Some(current),
                spec: info.spec_display,
                catalog: info.catalog,
                reason: if res.errors.is_empty() {
                    "no version metadata found in configured repositories".into()
                } else {
                    res.errors.join("; ")
                },
                variants: variant_list,
            });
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
            artifact: artifact_display,
            current,
            wanted,
            latest,
            spec: info.spec_display,
            catalog: info.catalog,
            version_scheme: scheme,
            compatible,
            variants: variant_list,
        });
    }

    Ok(OutdatedReport { outdated: entries, up_to_date, unchecked, warnings })
}

pub fn render_outdated(report: &OutdatedReport) -> String {
    let mut out = String::new();
    if report.outdated.is_empty() {
        if report.unchecked.is_empty() {
            return format!("All {} checked dependencies are up to date.\n", report.up_to_date);
        }
        out.push_str(&format!(
            "All {} checked dependencies are up to date ({} unchecked).\n",
            report.up_to_date,
            report.unchecked.len()
        ));
    } else {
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
    }
    if !report.unchecked.is_empty() {
        if !report.outdated.is_empty() {
            out.push('\n');
        }
        out.push_str("Unchecked dependencies (missing lock or metadata unavailable):\n");
        for u in &report.unchecked {
            out.push_str(&format!("  {} ({}): {}\n", u.coord, u.artifact, u.reason));
        }
    }
    out
}

/// Helper used by tests or callers that want to verify `Workspace` is in scope.
#[allow(dead_code)]
fn _uses_ws(_: &Workspace) {}
