//! CLI formatting for workspace queries.
use super::args::{ClasspathKindArg, ConfigCommand, GraphFormat};
use super::{Failure, render};
use scpk_api::query::{
    self, ClasspathRequest, IdeRefresh, QueryMessages, QueryReport, QueryResult, Selection, WhyRequest,
};
use std::io::{self, Write};
use std::path::Path;

fn report_messages(messages: &QueryMessages) {
    for w in &messages.warnings {
        eprintln!("warning: {w}");
    }
    if let Some(report) = &messages.install {
        render::report_ensure(&report.summary);
        render::report_updated(&report.refreshed);
    }
}

fn render_query<T>(result: QueryResult<T>) -> Result<QueryReport<T>, Failure> {
    let report = result.map_err(|failure| {
        report_messages(&failure.messages);
        Failure::Report(failure.error)
    })?;
    report_messages(&report.messages);
    Ok(report)
}

pub(super) fn ls(start: &Path, filter: &[String], json: bool) -> Result<(), Failure> {
    let rows = render_query(query::list(start, Selection { selectors: filter }))?.value;
    if json {
        render::print_json(&rows)?;
    } else {
        let width = rows.iter().map(|r| r.id.len()).max().unwrap_or(0);
        let mut out = io::stdout().lock();
        for r in rows {
            writeln!(out, "{:width$}  {}", r.id, r.dir)?;
        }
        out.flush()?;
    }
    Ok(())
}

pub(super) fn config(
    start: &Path,
    filter: &[String],
    json: bool,
    action: Option<ConfigCommand>,
    targets: Vec<String>,
) -> Result<(), Failure> {
    match action {
        Some(ConfigCommand::Explain) => {
            let explanation = query::explain(start).map_err(Failure::Report)?;
            if json {
                render::print_json(&explanation)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(query::render_explanation(&explanation).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
        None => {
            let mut selectors = filter.to_vec();
            selectors.extend(targets);
            let variants = render_query(query::config(start, Selection { selectors: &selectors }))?.value;
            if json {
                render::print_json(&variants)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(serde_yaml_ng::to_string(&variants).expect("variants serialize").as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
    }
}

pub(super) fn why(
    start: &Path,
    filter: &[String],
    json: bool,
    artifact: String,
    system: Option<String>,
    offline: bool,
) -> Result<(), Failure> {
    let request = WhyRequest { offline, selectors: filter, artifact: &artifact, system: system.as_deref() };
    let outcome = render_query(query::why(start, request))?;
    let report = outcome.value;
    if json {
        render::print_json(&report)?;
    } else {
        // Warnings were printed by `load` and `report_ensure` already.
        let printed = outcome.messages.install.as_ref().map_or(0, |r| r.summary.notices.len());
        for n in report.notices.iter().skip(printed) {
            eprintln!("note: {n}");
        }
        let mut out = io::stdout().lock();
        if report.paths.is_empty() && report.unexplained.is_empty() && report.truncated.is_empty() {
            writeln!(out, "`{artifact}` is not on any selected classpath")?;
        }
        for p in &report.paths {
            writeln!(out, "{}", query::format_path(p))?;
        }
        for t in &report.truncated {
            writeln!(out, "{}", query::format_truncated(t))?;
        }
        for u in &report.unexplained {
            writeln!(
                out,
                "{}: {} is on the classpath, but the resolver reported no dependency chain to it",
                u.variant,
                u.artifacts.join(", ")
            )?;
        }
        out.flush()?;
    }
    Ok(())
}

pub(super) fn classpath(
    start: &Path,
    filter: &[String],
    json: bool,
    target: String,
    kind: ClasspathKindArg,
    frozen: bool,
    system: Option<String>,
) -> Result<(), Failure> {
    let request = ClasspathRequest {
        target: &target,
        filter,
        kind: kind.into(),
        frozen,
        system: system.as_deref(),
        refresh: IdeRefresh::Managed,
    };
    let files = render_query(query::classpath(start, request))?.value;
    if json {
        render::print_json(&files)?;
    } else {
        let mut out = io::stdout().lock();
        writeln!(out, "{}", query::join_classpath(&files))?;
        out.flush()?;
    }
    Ok(())
}

pub(super) fn graph(start: &Path, filter: &[String], json: bool, format: GraphFormat) -> Result<(), Failure> {
    let graph = render_query(query::graph(start, Selection { selectors: filter }))?.value;
    let order = &graph.order;
    let edges = &graph.edges;
    let format = if json { GraphFormat::Json } else { format };
    let mut out = io::stdout().lock();
    match format {
        GraphFormat::Json => render::print_json(&graph)?,
        GraphFormat::Text => {
            for id in order {
                let deps: Vec<String> = edges
                    .iter()
                    .filter(|e| &e.from == id)
                    .map(|e| match e.scope {
                        query::Scope::Compile => e.to.clone(),
                        query::Scope::Test if e.target_test => format!("{} (test->test)", e.to),
                        scope => {
                            format!("{} ({})", e.to, serde_json::to_value(scope).expect("scope").as_str().unwrap_or(""))
                        }
                    })
                    .collect();
                if deps.is_empty() {
                    writeln!(out, "{id}")?;
                } else {
                    writeln!(out, "{id} → {}", deps.join(", "))?;
                }
            }
        }
        GraphFormat::Dot => {
            writeln!(out, "digraph scpk {{")?;
            for id in order {
                writeln!(out, "  \"{id}\";")?;
            }
            for e in edges {
                let style = if e.target_test {
                    " [style=dashed, label=\"test->test\"]"
                } else if e.scope == query::Scope::Test {
                    " [style=dashed]"
                } else {
                    ""
                };
                writeln!(out, "  \"{}\" -> \"{}\"{style};", e.from, e.to)?;
            }
            writeln!(out, "}}")?;
        }
    }
    out.flush()?;
    Ok(())
}
