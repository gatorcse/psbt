//! Transfer ownership of a direct dependency version without changing its catalog.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use scpm_model::coord::Coord;
use scpm_model::diag::slash_path;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::semver::MavenVersion;
use scpm_model::version::VersionSpec;
use scpm_model::workspace::{DeclarationOwner, Dependency, Variant, VersionSource, Workspace};
use scpm_model::yaml_edit;
use scpm_resolve::install::InstallSummary;
use serde::Serialize;

use super::{DepScope, DepsError, EditPlan, ParsedDepArg, check_cancelled, parse_dep_arg};

#[derive(Debug, Clone, Default)]
pub struct EjectOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub scope: Option<DepScope>,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EjectChange {
    pub module: String,
    pub file: String,
    pub path: Vec<String>,
    pub variants: Vec<String>,
    pub coord: String,
    pub catalog: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EjectReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<EjectChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Replace catalog references with exact pins in a single guarded transaction.
/// Target the coordinate as declared, including its Scala cross-version suffix.
pub fn eject(start: &Path, opts: &EjectOptions) -> Result<EjectReport, DepsError> {
    let cancel = opts.cancel.as_deref();
    check_cancelled(cancel)?;
    let requests = requests(&opts.dependencies)?;
    let (ws, mut plan) = EditPlan::load(start)?;
    if opts.filter.is_empty() && ws.modules.len() > 1 {
        return Err(DepsError::Usage("select modules with -F or targets to eject in a multi-module workspace".into()));
    }
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    if selected.is_empty() {
        return Err(DepsError::Usage("no variants selected for eject".into()));
    }
    let mut report = EjectReport {
        ok: true,
        dry_run: opts.dry_run,
        changes: Vec::new(),
        install: None,
        warnings: ws.warnings.clone(),
    };
    for (coord, pin) in requests {
        check_cancelled(cancel)?;
        let matches = declarations(&ws, &selected, &coord, opts.scope)?;
        for (dep, variants) in matches {
            let decl = &dep.declaration;
            let [VersionSource::Inline { .. }, VersionSource::Catalog { name, .. }] = dep.source.as_slice() else {
                // An explicit version on eject must never turn it into an update of a local pin.
                if pin.as_ref().is_some_and(|p| p != &dep.version) {
                    report.warnings.push(format!(
                        "`{coord}` in {} already has a local pin at {}; use update to change it",
                        slash_path(&decl.file),
                        dep.version
                    ));
                }
                continue;
            };
            let module = &variants[0].module;
            let to = pin.as_ref().unwrap_or(&dep.version);
            if pin.is_some() {
                let ordering = MavenVersion::parse(to).cmp(&MavenVersion::parse(&dep.version));
                if ordering.is_lt() {
                    report.warnings.push(format!("{module}: downgrading `{coord}` from {} to {to}", dep.version));
                }
                if ordering.is_le() {
                    report.warnings.push(format!("{module}: `{coord}` will stop tracking catalog `{name}`"));
                }
            }
            let file = ws.root.join(&decl.file);
            let path = decl.path();
            let updated = yaml_edit::set_entry(plan.text(&file)?, &path, &coord.to_string(), to)?;
            plan.set(&file, updated)?;
            report.changes.push(EjectChange {
                module: module.clone(),
                file: slash_path(&decl.file),
                path: path.into_iter().map(str::to_owned).collect(),
                variants: variants.iter().map(|v| v.id.clone()).collect(),
                coord: coord.to_string(),
                catalog: name.clone(),
                from: dep.version.clone(),
                to: to.clone(),
            });
        }
    }
    check_cancelled(cancel)?;
    if !report.changes.is_empty() {
        let verify = |after: &Workspace| verify_ejection(&ws, after, &report.changes);
        verify(&plan.proposed(&ws)?)?;
        check_cancelled(cancel)?;
        if !opts.dry_run {
            let committed = plan.commit_checked(&ws, opts.no_install, cancel, verify)?;
            report.install = committed.install;
            for warning in committed.warnings {
                if !report.warnings.contains(&warning) {
                    report.warnings.push(warning);
                }
            }
        }
    }
    Ok(report)
}

fn requests(args: &[String]) -> Result<Vec<(Coord, Option<String>)>, DepsError> {
    if args.is_empty() {
        return Err(DepsError::Usage("specify at least one coordinate to eject".into()));
    }
    let mut requests = Vec::new();
    for arg in args {
        let (coord, pin) = match parse_dep_arg(arg, true)? {
            ParsedDepArg::External { coord, spec: None } => (coord, None),
            ParsedDepArg::External { coord, spec: Some(VersionSpec::Exact { version }) } if !version.is_empty() => {
                (coord, Some(version))
            }
            _ => {
                return Err(DepsError::Usage(format!(
                    "cannot eject `{arg}`; specify an external coordinate with an optional exact version"
                )));
            }
        };
        if let Some((_, previous)) = requests.iter().find(|(candidate, _)| *candidate == coord) {
            if previous != &pin {
                return Err(DepsError::Usage(format!("conflicting eject requests for `{coord}`")));
            }
        } else {
            requests.push((coord, pin));
        }
    }
    Ok(requests)
}

/// Group by the winning module declaration, not by the shared catalog key.
/// Keep excluded consumers until we know which YAML entries would be touched.
fn declarations<'a>(
    ws: &'a Workspace,
    selected: &BTreeSet<String>,
    coord: &Coord,
    scope: Option<DepScope>,
) -> Result<Vec<(&'a Dependency, Vec<&'a Variant>)>, DepsError> {
    let mut groups = BTreeMap::new();
    let mut scopes = BTreeSet::new();
    for module in &ws.modules {
        if !module.variants.iter().any(|v| selected.contains(&v.id)) {
            continue;
        }
        let mut found = false;
        let mut unsupported = None;
        for v in &module.variants {
            for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms).filter(|d| &d.coord == coord) {
                let decl = &dep.declaration;
                if decl.scope == "boms" || !matches!(dep.source.first(), Some(VersionSource::Inline { .. })) {
                    if selected.contains(&v.id) {
                        unsupported = Some(format!("{} ({})", slash_path(&decl.file), decl.path().join(".")));
                    }
                    continue;
                }
                if scope.is_some_and(|s| s.key() != decl.scope) {
                    continue;
                }
                if selected.contains(&v.id) {
                    if decl.owner != DeclarationOwner::Module {
                        return Err(DepsError::Usage(format!(
                            "cannot eject `{coord}` for {}: inherited from {} ({})",
                            v.id,
                            slash_path(&decl.file),
                            decl.path().join(".")
                        )));
                    }
                    found = true;
                    scopes.insert(decl.scope);
                }
                let key = (&decl.file, decl.path());
                groups.entry(key).or_insert_with(|| (dep, Vec::new())).1.push(v);
            }
        }
        if !found {
            let owner = unsupported.unwrap_or_else(|| {
                if ws.config.overrides.contains_key(&coord.to_string()) {
                    format!("{} (overrides)", ws.setting_file("overrides"))
                } else {
                    "no matching direct declaration in the selected scope".into()
                }
            });
            return Err(DepsError::Usage(format!(
                "cannot eject `{coord}` for {}: {owner}. Eject requires a direct catalog reference in the module manifest.",
                module.name
            )));
        }
    }
    if scopes.len() > 1 {
        return Err(DepsError::Usage(format!(
            "`{coord}` occurs in multiple scopes ({}); specify a scope explicitly",
            scopes.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    let mut result = Vec::new();
    for (dep, variants) in groups.into_values() {
        if !variants.iter().any(|v| selected.contains(&v.id)) {
            continue;
        }
        if matches!(dep.source.last(), Some(VersionSource::Catalog { .. }))
            && let Some(excluded) = variants.iter().find(|v| !selected.contains(&v.id))
        {
            return Err(DepsError::Usage(format!(
                "ejecting `{coord}` would affect excluded variant `{}`",
                excluded.id
            )));
        }
        result.push((dep, variants));
    }
    Ok(result)
}

/// An equal-version pin must still change provenance. Verify all other fields
/// and all untouched variants, including shadowed selectors and plugin roots.
fn verify_ejection(before: &Workspace, after: &Workspace, changes: &[EjectChange]) -> Result<(), DepsError> {
    let mut actual = after.variants();
    for variant in before.variants() {
        let mut expected = variant.clone();
        for change in changes.iter().filter(|c| c.variants.contains(&variant.id)) {
            let dep = expected
                .dependencies
                .iter_mut()
                .chain(&mut expected.compiler_plugins)
                .find(|dep| {
                    dep.coord.to_string() == change.coord
                        && dep.declaration.path() == change.path
                        && matches!(dep.source.first(), Some(VersionSource::Inline { .. }))
                })
                .ok_or_else(|| DepsError::Command(format!("missing planned declaration for {}", change.coord)))?;
            dep.version.clone_from(&change.to);
            dep.source = vec![VersionSource::Inline { declared: change.to.clone() }];
        }
        if actual.next() != Some(&expected) {
            return Err(DepsError::Command(format!("eject verification failed for {}", variant.id)));
        }
    }
    if actual.next().is_some() {
        return Err(DepsError::Command("eject introduced unexpected variants".into()));
    }
    Ok(())
}
