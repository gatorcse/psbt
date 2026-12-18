//! Dependency scope mapping, coordinate formatting, and `DepSpec` construction.

use std::collections::BTreeMap;

use scpm_model::config::{DepDetails, DepSpec};
use scpm_model::coord::Coord;
use scpm_model::version::{ScalaVersion, Ver};
use scpm_model::workspace::{DepScope, Scope};

use super::super::ImportWarning;
use super::super::sbt_export::SbtModuleDep;

pub(super) fn is_auto_scala_dep(d: &SbtModuleDep) -> bool {
    d.organization == "org.scala-lang"
        && matches!(d.name.as_str(), "scala-library" | "scala3-library")
        && d.configurations.as_deref().is_none_or(|c| c.trim().eq_ignore_ascii_case("compile"))
}

pub(super) fn is_internal_sbt_config(d: &SbtModuleDep) -> bool {
    matches!(
        d.configurations.as_deref().map(str::trim),
        Some("scala-tool" | "scala-doc-tool" | "zinc-tool" | "scalafix" | "scalafmt" | "scala-tool->default(compile)")
    )
}

pub(super) fn is_aggregate_injected_config(d: &SbtModuleDep) -> bool {
    let Some(cfg) = d.configurations.as_deref().map(str::trim) else {
        return false;
    };
    cfg.eq_ignore_ascii_case("provided") || cfg.eq_ignore_ascii_case("plugin") || cfg.starts_with("plugin->")
}

pub(super) fn is_managed_scala_artifact(d: &SbtModuleDep) -> bool {
    d.organization == "org.scala-lang"
        && matches!(
            d.name.as_str(),
            "scala-library"
                | "scala-compiler"
                | "scala-reflect"
                | "scala3-library"
                | "scala3-compiler"
                | "tasty-core"
                | "scala3-interfaces"
                | "scala3-tasty-inspector"
        )
}

pub(super) fn set_dep_version(spec: &mut DepSpec, v: Ver) {
    match spec {
        DepSpec::Version(old) => *old = v,
        DepSpec::Detailed(d) => d.version = v,
        DepSpec::Bundles(_) => {}
    }
}

pub(super) fn has_classpath_project_dep(config: Option<&str>) -> bool {
    !parse_project_dep_scopes_inner("", "", "", config, None).is_empty()
}

pub(super) fn parse_project_dep_scopes(
    from_id: &str,
    to_id: &str,
    to_mod: &str,
    config: Option<&str>,
    warnings: &mut Vec<ImportWarning>,
) -> Vec<(Scope, bool)> {
    parse_project_dep_scopes_inner(from_id, to_id, to_mod, config, Some(warnings))
}

fn parse_project_dep_scopes_inner(
    from_id: &str,
    to_id: &str,
    to_mod: &str,
    config: Option<&str>,
    mut warnings: Option<&mut Vec<ImportWarning>>,
) -> Vec<(Scope, bool)> {
    let Some(raw) = config.map(str::trim).filter(|s| !s.is_empty()) else {
        return vec![(Scope::Compile, false)];
    };
    let mut by_scope: BTreeMap<Scope, bool> = BTreeMap::new();
    let mut record = |sc: Scope, test_target: bool| {
        by_scope.entry(sc).and_modify(|prev| *prev |= test_target).or_insert(test_target);
    };
    let mut has_test_to_test = false;
    for part in raw.split(';') {
        let p = part.trim().to_ascii_lowercase();
        let (lhs, rhs) = p.split_once("->").unwrap_or((&p, "compile"));
        let rhs_is_test = rhs.contains("test");
        match lhs.trim() {
            "compile" | "" | "provided" | "compile-internal" | "optional" | "runtime" => {
                if lhs.trim() == "optional"
                    && let Some(w) = warnings.as_deref_mut()
                {
                    w.push(ImportWarning {
                        scope: from_id.to_string(),
                        message: format!("mapped `Optional` project dependency on `{to_id}` to `providedDependencies`"),
                        help: None,
                    });
                }
                if rhs_is_test && let Some(w) = warnings.as_deref_mut() {
                    w.push(ImportWarning {
                        scope: from_id.to_string(),
                        message: format!(
                            "`{from_id}` depends on `{to_id}` with `{p}`; scpm allows `workspace:test` only in `testDependencies`"
                        ),
                        help: None,
                    });
                }
                let sc = match lhs.trim() {
                    "provided" | "compile-internal" | "optional" => Scope::Provided,
                    "runtime" => Scope::Runtime,
                    _ => Scope::Compile,
                };
                record(sc, false);
            }
            "test" | "test-internal" => {
                if rhs_is_test {
                    has_test_to_test = true;
                }
                record(Scope::Test, rhs_is_test);
            }
            "it" | "integrationtest" => {
                if rhs_is_test {
                    has_test_to_test = true;
                }
                record(Scope::Test, rhs_is_test);
                if let Some(w) = warnings.as_deref_mut() {
                    w.push(ImportWarning {
                        scope: from_id.to_string(),
                        message: format!(
                            "mapped `IntegrationTest` project dependency on `{to_id}` to `testDependencies`"
                        ),
                        help: None,
                    });
                }
            }
            other => {
                if let Some(w) = warnings.as_deref_mut() {
                    w.push(ImportWarning {
                        scope: from_id.to_string(),
                        message: format!(
                            "skipped project dependency on `{to_id}` with unsupported sbt configuration `{other}`"
                        ),
                        help: None,
                    });
                }
            }
        }
    }
    if has_test_to_test && let Some(w) = warnings {
        w.push(ImportWarning {
            scope: from_id.to_string(),
            message: format!("`{from_id}` depends on `{to_id}` with `test->test` (imported as `workspace:test`)"),
            help: Some(format!(
                "`workspace:test` couples test compilation across modules; run `scpm convert testkit {to_mod}` to \
                 extract shared test helpers into a dedicated testkit module"
            )),
        });
    }
    by_scope.into_iter().collect()
}

pub(super) fn parse_external_dep_scopes(
    proj_id: &str,
    dep: &SbtModuleDep,
    warnings: &mut Vec<ImportWarning>,
) -> Option<Vec<DepScope>> {
    let Some(raw) = dep.configurations.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(vec![DepScope::Compile]);
    };
    let mut scopes = Vec::new();
    for part in raw.split([',', ';']) {
        let token = part.trim().to_ascii_lowercase();
        let lhs = token.split("->").next().unwrap_or(&token).trim();
        match lhs {
            "" | "compile" => scopes.push(DepScope::Compile),
            "provided" | "compile-internal" => scopes.push(DepScope::Provided),
            "optional" => {
                scopes.push(DepScope::Provided);
                warnings.push(ImportWarning {
                    scope: proj_id.to_string(),
                    message: format!(
                        "mapped `Optional` dependency `{}:{}` to `providedDependencies`",
                        dep.organization, dep.name
                    ),
                    help: None,
                });
            }
            "runtime" => scopes.push(DepScope::Runtime),
            "test" | "test-internal" => scopes.push(DepScope::Test),
            "it" | "integrationtest" => {
                scopes.push(DepScope::Test);
                warnings.push(ImportWarning {
                    scope: proj_id.to_string(),
                    message: format!(
                        "mapped `IntegrationTest` dependency `{}:{}` to `testDependencies`",
                        dep.organization, dep.name
                    ),
                    help: None,
                });
            }
            "plugin" => scopes.push(DepScope::Plugin),
            other => {
                warnings.push(ImportWarning {
                    scope: proj_id.to_string(),
                    message: format!(
                        "skipped dependency `{}:{}` with unsupported sbt configuration `{other}`",
                        dep.organization, dep.name
                    ),
                    help: None,
                });
            }
        }
    }
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty() { None } else { Some(scopes) }
}

pub(super) fn format_coord(
    proj_id: &str,
    dep: &SbtModuleDep,
    scala: Option<&ScalaVersion>,
    allow_cross: bool,
    warnings: &mut Vec<ImportWarning>,
) -> Option<String> {
    let org = dep.organization.trim();
    let name = dep.name.trim();
    let cv = dep.cross_version.trim();

    let (sep, final_name) = match cv {
        "java" => (":", name.to_string()),
        "binary" => ("::", name.to_string()),
        "full" => (":::", name.to_string()),
        "patch" => {
            warnings.push(ImportWarning {
                scope: proj_id.to_string(),
                message: format!(
                    "mapped `CrossVersion.patch` on `{org}:{name}` to full cross-version `{org}:::{name}`"
                ),
                help: None,
            });
            (":::", name.to_string())
        }
        "for3Use2_13" => {
            if scala.is_some_and(|s| s.binary == "3") || (scala.is_none() && allow_cross) {
                (":", format!("{name}_2.13"))
            } else {
                ("::", name.to_string())
            }
        }
        "for2_13Use3" => {
            if scala.is_some_and(|s| s.binary == "2.13") || (scala.is_none() && allow_cross) {
                (":", format!("{name}_3"))
            } else {
                ("::", name.to_string())
            }
        }
        other if other.starts_with("constant:") => {
            let suffix = other.strip_prefix("constant:").unwrap_or("");
            if suffix.is_empty() { (":", name.to_string()) } else { (":", format!("{name}{suffix}")) }
        }
        _ => ("::", name.to_string()),
    };

    let candidate = format!("{org}{sep}{final_name}");
    if let Err(e) = Coord::parse(&candidate) {
        warnings.push(ImportWarning {
            scope: proj_id.to_string(),
            message: format!("skipped dependency `{candidate}`: {e}"),
            help: None,
        });
        return None;
    }
    if !allow_cross && sep != ":" {
        warnings.push(ImportWarning {
            scope: proj_id.to_string(),
            message: format!("skipped cross-versioned dependency `{candidate}` in Java-only module (`scala: none`)"),
            help: Some("Java-only modules require an explicit artifact suffix with a single `:`".into()),
        });
        return None;
    }
    Some(candidate)
}

pub(super) fn build_dep_spec(dep: &SbtModuleDep, rev: &str) -> DepSpec {
    let exclude: Vec<String> = dep
        .exclusions
        .iter()
        .filter(|e| !e.organization.is_empty() && !e.name.is_empty())
        .map(|e| format!("{}:{}", e.organization, e.name))
        .collect();
    let classifier = dep.artifacts.iter().find_map(|a| a.classifier.clone()).filter(|c| !c.is_empty());
    let kind = dep.artifacts.iter().find_map(|a| {
        let k = a.kind.trim();
        if !k.is_empty() && k != "jar" { Some(k.to_string()) } else { None }
    });
    let transitive = (!dep.is_transitive).then_some(false);
    if exclude.is_empty() && classifier.is_none() && kind.is_none() && transitive.is_none() {
        DepSpec::Version(Ver(rev.to_string()))
    } else {
        DepSpec::Detailed(DepDetails {
            version: Ver(rev.to_string()),
            exclude,
            classifier,
            kind,
            transitive,
            natives: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_test_to_test_and_emits_testkit_recommendation() {
        let mut warnings = Vec::new();
        assert_eq!(
            parse_project_dep_scopes("app", "coreProj", "core", Some("compile->compile;test->test"), &mut warnings),
            vec![(Scope::Compile, false), (Scope::Test, true)]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message.contains("workspace:test"), "{warnings:?}");
        assert!(warnings[0].help.as_deref().unwrap_or("").contains("scpm convert testkit core"), "{warnings:?}");

        let mut warnings2 = Vec::new();
        assert_eq!(
            parse_project_dep_scopes("app", "coreProj", "core", Some("test->test"), &mut warnings2),
            vec![(Scope::Test, true)]
        );
        assert_eq!(
            parse_project_dep_scopes("app", "coreProj", "core", Some("test->compile"), &mut Vec::new()),
            vec![(Scope::Test, false)]
        );

        let mut warnings3 = Vec::new();
        assert_eq!(
            parse_project_dep_scopes("free", "tests", "cats-tests", Some("test-internal -> test"), &mut warnings3),
            vec![(Scope::Test, true)]
        );
        assert_eq!(warnings3.len(), 1);
        assert!(warnings3[0].message.contains("workspace:test"), "{warnings3:?}");
        assert_eq!(
            parse_project_dep_scopes("app", "coreProj", "core", Some("compile-internal->compile"), &mut Vec::new()),
            vec![(Scope::Provided, false)]
        );
    }

    #[test]
    fn skips_non_classpath_project_dep_configs() {
        let mut warnings = Vec::new();
        assert_eq!(
            parse_project_dep_scopes(
                "core",
                "scalafixInternalRules",
                "scalafix-internal",
                Some("scalafix"),
                &mut warnings
            ),
            Vec::<(Scope, bool)>::new()
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message.contains("skipped project dependency"), "{warnings:?}");
        assert!(warnings[0].message.contains("scalafix"), "{warnings:?}");
        assert!(!has_classpath_project_dep(Some("scalafix")));
        assert!(has_classpath_project_dep(Some("scalafix;compile->compile")));
        assert!(has_classpath_project_dep(None));
    }
}
