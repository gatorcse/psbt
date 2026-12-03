//! Mapping of sbt plugins declared in `project/plugins.sbt` (`addSbtPlugin(...)`).

use serde::Serialize;

use super::ImportWarning;

/// Status of an sbt plugin mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginStatus {
    /// Directly mapped to scpm configuration (e.g., Scala.js, Scala Native, crossProject).
    Mapped,
    /// Handled outside scpm (e.g., `mise` + standalone `scalafmt`/`scalafix`).
    Info,
    /// Requires manual review or migration (code generators, packaging, meta-plugins, unknown).
    Warning,
}

/// One plugin discovered in `project/plugins.sbt` and how scpm handled it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMapping {
    pub org: String,
    pub name: String,
    pub version: String,
    pub status: PluginStatus,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// Aggregate platform capabilities inferred from `project/plugins.sbt`.
#[derive(Debug, Clone, Default)]
pub struct PluginCapabilities {
    pub scala_js: bool,
    pub scala_native: bool,
    pub cross_project: bool,
    pub mappings: Vec<PluginMapping>,
}

/// Classifies one `addSbtPlugin(org % name % version)` entry, updating capabilities and
/// pushing structured warnings for plugins that need user attention.
pub fn map_plugin(
    org: &str,
    name: &str,
    version: &str,
    file: &str,
    line: usize,
    caps: &mut PluginCapabilities,
    warnings: &mut Vec<ImportWarning>,
) {
    let (status, note) = match (org, name) {
        ("org.scala-js", "sbt-scalajs") => {
            caps.scala_js = true;
            (PluginStatus::Mapped, "enables Scala.js (`js`) platform support".to_string())
        }
        ("org.scala-native", "sbt-scala-native") => {
            caps.scala_native = true;
            (PluginStatus::Mapped, "enables Scala Native (`native`) platform support".to_string())
        }
        ("org.portable-scala", "sbt-scalajs-crossproject") => {
            caps.cross_project = true;
            caps.scala_js = true;
            (
                PluginStatus::Mapped,
                "enables cross-platform (`jvm`/`js`) project mapping via `platforms:` and source directories"
                    .to_string(),
            )
        }
        ("org.portable-scala", "sbt-scala-native-crossproject") => {
            caps.cross_project = true;
            caps.scala_native = true;
            (
                PluginStatus::Mapped,
                "enables cross-platform (`jvm`/`native`) project mapping via `platforms:` and source directories"
                    .to_string(),
            )
        }
        ("org.scalameta", "sbt-scalafmt") => (
            PluginStatus::Info,
            "formatting is handled via `mise` + standalone `scalafmt` rather than inside scpm (keep `.scalafmt.conf`)"
                .to_string(),
        ),
        ("ch.epfl.scala", "sbt-scalafix") => (
            PluginStatus::Info,
            "linting and rewrites are handled via `mise` + standalone `scalafix` rather than inside scpm (keep `.scalafix.conf`)"
                .to_string(),
        ),
        ("com.eed3si9n", "sbt-buildinfo") => (
            PluginStatus::Warning,
            "code generation from `sbt-buildinfo` is not imported automatically; use declarative `generators:` in `scpm.yaml`"
                .to_string(),
        ),
        ("com.thesamet", "sbt-protoc") => (
            PluginStatus::Warning,
            "Protobuf code generation from `sbt-protoc` is not imported automatically; use declarative `generators:` in `scpm.yaml`"
                .to_string(),
        ),
        ("com.disneystreaming.smithy4s", "smithy4s-sbt-codegen") => (
            PluginStatus::Warning,
            "Smithy4s code generation from `smithy4s-sbt-codegen` is not imported automatically; use declarative `generators:` in `scpm.yaml`"
                .to_string(),
        ),
        ("org.typelevel", n) if n == "sbt-typelevel" || n.starts_with("sbt-typelevel-") => (
            PluginStatus::Warning,
            format!(
                "`{n}` bundles compiler flags, CI, and publishing conventions that are not expanded automatically; review `scalacOptions` and `versionScheme`"
            ),
        ),
        ("io.github.davidgregory084" | "org.typelevel", "sbt-tpolecat") => (
            PluginStatus::Warning,
            "`sbt-tpolecat` injects strict per-Scala-version `scalacOptions` dynamically; add the desired flags explicitly in `scpm.yaml` or a shared preset"
                .to_string(),
        ),
        ("com.eed3si9n", "sbt-assembly") => (
            PluginStatus::Warning,
            "fat-jar packaging from `sbt-assembly` has no direct scpm equivalent; run packaging via a `mise` task"
                .to_string(),
        ),
        ("com.github.sbt" | "com.typesafe.sbt", "sbt-native-packager") => (
            PluginStatus::Warning,
            "packaging/container builds from `sbt-native-packager` belong in `mise` tasks or a Dockerfile"
                .to_string(),
        ),
        _ => (
            PluginStatus::Warning,
            format!(
                "unknown sbt plugin `{org}:{name}:{version}` has no automatic mapping; review its build settings manually"
            ),
        ),
    };

    if status == PluginStatus::Warning {
        warnings.push(ImportWarning {
            file: Some(file.to_string()),
            line: Some(line),
            kind: "plugin",
            message: note.clone(),
        });
    }

    caps.mappings.push(PluginMapping {
        org: org.to_string(),
        name: name.to_string(),
        version: version.to_string(),
        status,
        note,
        file: Some(file.to_string()),
        line: Some(line),
    });
}
