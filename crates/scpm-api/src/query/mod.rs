//! Shared workspace queries and target output maintenance.
mod explain;
mod output;
mod why;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use scpm_build::toolchain;
use scpm_model::graph::{Edge, Graph};
use scpm_model::workspace::{Variant, Workspace};
use scpm_model::{filter, workspace};
use scpm_resolve::install;
use serde::Serialize;

use crate::{CommandError, InstallError, InstallReport, check_system_name};

pub(crate) use explain::explain as explain_workspace;
pub use explain::{
    CredentialsInfo, Explanation, IgnoredSetting, MirrorInfo, ProxyInfo, RepoExplanation, SecretInfo, UserConfigInfo,
    render as render_explanation,
};
pub(crate) use output::clean;
pub use output::{CleanOutcome, OutputTarget, cached_diagnostics};
pub use scpm_jvm::jdk::join_classpath;
pub use scpm_model::lockfile::ClasspathKind;
pub use scpm_model::workspace::Scope;
pub use why::{Eviction, RootRequest, Truncated, Unexplained, WhyPath, WhyReport, format_path, format_truncated};

/// Retain messages even if selection or a post-install query fails.
#[derive(Debug, Default)]
pub struct QueryMessages {
    pub warnings: Vec<String>,
    pub install: Option<InstallReport>,
}

#[derive(Debug)]
pub struct QueryReport<T> {
    pub value: T,
    pub messages: QueryMessages,
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .error.message)]
pub struct QueryFailure {
    pub error: CommandError,
    pub messages: QueryMessages,
}

pub type QueryResult<T> = Result<QueryReport<T>, Box<QueryFailure>>;

fn query<T>(run: impl FnOnce(&mut QueryMessages) -> Result<T, InstallError>) -> QueryResult<T> {
    let mut messages = QueryMessages::default();
    match run(&mut messages) {
        Ok(value) => Ok(QueryReport { value, messages }),
        Err(error) => Err(Box::new(QueryFailure { error: error.into(), messages })),
    }
}

fn load(start: &Path, messages: &mut QueryMessages) -> Result<(Workspace, Graph), InstallError> {
    let ws = workspace::load(start)?;
    messages.warnings.clone_from(&ws.warnings);
    let graph = Graph::build(&ws)?;
    Ok((ws, graph))
}

fn select(ws: &Workspace, graph: &Graph, selectors: &[String], cwd: &Path) -> Result<BTreeSet<String>, InstallError> {
    filter::select(ws, graph, selectors, cwd).map_err(|e| InstallError::Usage(e.to_string()))
}

/// Selects the single variant targeted by `scpm run`, `scpm console`, or `scpm classpath`,
/// intersecting with `-F`.
pub(crate) fn select_single_variant(
    ws: &Workspace,
    graph: &Graph,
    target: Option<String>,
    global_filter: &[String],
    start: &Path,
    verb: &str,
) -> Result<String, InstallError> {
    let target = match (target, &ws.modules[..]) {
        (Some(t), _) => t,
        (None, [only]) => only.name.clone(),
        (None, []) => return Err(InstallError::Usage(format!("the workspace has no modules to {verb}"))),
        (None, modules) => {
            let names: Vec<&str> = modules.iter().map(|m| m.name.as_str()).collect();
            return Err(InstallError::Usage(format!(
                "the workspace has {} modules; name the one to {verb}: {}",
                names.len(),
                names.join(", ")
            )));
        }
    };
    let cwd = invocation_dir(start)?;
    let mut selected = select(ws, graph, std::slice::from_ref(&target), &cwd)?;
    // The global `-F` selectors narrow what the target may name.
    if !global_filter.is_empty() {
        let allowed = select(ws, graph, global_filter, &cwd)?;
        selected.retain(|id| allowed.contains(id));
        if selected.is_empty() {
            return Err(InstallError::Usage(format!("`{target}` is excluded by --filter")));
        }
    }
    let [id] = selected.iter().collect::<Vec<_>>()[..] else {
        return Err(InstallError::Usage(format!(
            "`{target}` matches {} variants; name one: {}",
            selected.len(),
            selected.iter().cloned().collect::<Vec<_>>().join(", ")
        )));
    };
    Ok(id.clone())
}

/// The canonical directory scpm runs in; path selectors are relative to it.
fn invocation_dir(start: &Path) -> Result<PathBuf, InstallError> {
    start.canonicalize().map_err(|e| InstallError::Usage(format!("cannot access {}: {e}", start.display())))
}

#[derive(Debug, Default)]
pub struct Selection<'a> {
    pub selectors: &'a [String],
}

fn selected<T>(
    start: &Path,
    request: Selection<'_>,
    project: impl FnOnce(Workspace, Graph, BTreeSet<String>) -> T,
) -> QueryResult<T> {
    query(|messages| {
        let (ws, graph) = load(start, messages)?;
        let ids = select(&ws, &graph, request.selectors, &invocation_dir(start)?)?;
        Ok(project(ws, graph, ids))
    })
}

#[derive(Debug, Serialize)]
pub struct ListedVariant {
    pub id: String,
    pub module: String,
    pub dir: String,
}

pub fn list(start: &Path, request: Selection<'_>) -> QueryResult<Vec<ListedVariant>> {
    selected(start, request, |ws, _, ids| {
        ws.modules
            .into_iter()
            .flat_map(|m| {
                m.variants.into_iter().map(move |v| ListedVariant { id: v.id, module: v.module, dir: m.dir.clone() })
            })
            .filter(|v| ids.contains(&v.id))
            .collect()
    })
}

pub fn config(start: &Path, request: Selection<'_>) -> QueryResult<Vec<Variant>> {
    selected(start, request, |ws, _, ids| {
        ws.modules.into_iter().flat_map(|m| m.variants).filter(|v| ids.contains(&v.id)).collect()
    })
}

/// Latest completed run as newline-delimited events, or an empty stream.
pub fn latest_run(start: &Path) -> Result<String, InstallError> {
    Ok(scpm_build::report::latest_run(&workspace::load(start)?.root))
}

/// Includes workspace warnings in the explanation itself.
pub fn explain(start: &Path) -> Result<Explanation, CommandError> {
    let ws = workspace::load(start)?;
    Graph::build(&ws)?;
    explain::explain(&ws).map_err(Into::into)
}

#[derive(Debug, Serialize)]
pub struct GraphView {
    pub order: Vec<String>,
    pub edges: Vec<Edge>,
}

pub fn graph(start: &Path, request: Selection<'_>) -> QueryResult<GraphView> {
    selected(start, request, |_, graph, ids| GraphView {
        order: graph.order.into_iter().filter(|id| ids.contains(id)).collect(),
        edges: graph.edges.into_iter().filter(|e| ids.contains(&e.from) && ids.contains(&e.to)).collect(),
    })
}

#[derive(Debug)]
pub struct WhyRequest<'a> {
    pub offline: bool,
    pub selectors: &'a [String],
    pub artifact: &'a str,
    pub system: Option<&'a str>,
}

pub fn why(start: &Path, request: WhyRequest<'_>) -> QueryResult<WhyReport> {
    query(|messages| {
        let (ws, graph) = load(start, messages)?;
        if let Some(s) = request.system {
            check_system_name(s)?;
        }
        let ids: Vec<_> = select(&ws, &graph, request.selectors, &invocation_dir(start)?)?.into_iter().collect();
        if request.offline {
            let required = || {
                InstallError::Usage(
                    "offline explanations require a v2 lock. Run `scpm install --lock-graphs` first".into(),
                )
            };
            let lock = scpm_model::lockfile::Lockfile::read(&ws.root)
                .map_err(install::InstallError::from)?
                .ok_or_else(required)?;
            if !install::variant_inputs_current(&ws, &graph, &lock)? {
                return Err(InstallError::Usage("scpm-lock.yaml is out of date. Run `scpm install` first".into()));
            }
            let index = scpm_resolve::lock_graph::Index::read(&lock)
                .map_err(install::InstallError::from)?
                .ok_or_else(required)?;
            let system = request.system.unwrap_or_else(|| &scpm_jvm::jdk::host().system);
            if !lock.systems.iter().any(|s| s == system) {
                return Err(InstallError::Usage(format!(
                    "no graph for {system}. Choose a locked system with --system"
                )));
            }
            let view = lock.project(system).expect("locked system");
            let mut report = why::why(&ws, &graph, &view, Some(&index), request.artifact, &ids, false)?;
            report.warnings.splice(0..0, ws.warnings);
            return Ok(report);
        }
        // A graph query needs metadata only, even for another system.
        let install::Installed { lock, graphs, summary, outside_note, .. } =
            toolchain::ensure_without_restore(&ws, &graph, false, request.system)?;
        let install = messages.install.insert(InstallReport::finish(&ws, &lock, summary, false));
        let notices = &install.summary.notices;
        let mut report = why::why(&ws, &graph, &lock, graphs.as_ref(), request.artifact, &ids, !notices.is_empty())?;
        report.notices.splice(0..0, notices.iter().cloned());
        report.notices.extend(outside_note);
        report.warnings.splice(0..0, ws.warnings);
        Ok(report)
    })
}

/// Interactive commands may refresh managed files. Read-only clients leave them untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdeRefresh {
    Managed,
    Skip,
}

#[derive(Debug)]
pub struct ClasspathRequest<'a> {
    pub target: &'a str,
    pub filter: &'a [String],
    pub kind: ClasspathKind,
    pub frozen: bool,
    pub system: Option<&'a str>,
    pub refresh: IdeRefresh,
}

impl ClasspathRequest<'_> {
    fn should_refresh(&self, ci: bool) -> bool {
        self.refresh == IdeRefresh::Managed && !self.frozen && !ci && self.system.is_none()
    }
}

pub fn classpath(start: &Path, request: ClasspathRequest<'_>) -> QueryResult<Vec<PathBuf>> {
    query(|messages| {
        if let Some(s) = request.system {
            check_system_name(s)?;
        }
        let (ws, graph) = load(start, messages)?;
        let id = select_single_variant(
            &ws,
            &graph,
            Some(request.target.to_owned()),
            request.filter,
            start,
            "print the classpath of",
        )?;
        let install::Installed { lock, summary, .. } =
            toolchain::ensure_for(&ws, &graph, request.frozen, request.system)?;
        messages.install =
            Some(InstallReport::finish(&ws, &lock, summary, request.should_refresh(scpm_fs::fs_util::in_ci())));
        Ok(install::classpath_files(&ws, &lock, &id, request.kind)?)
    })
}
