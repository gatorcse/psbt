use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use scpm_build::sources::{self, SourcesOptions};
use scpm_build::testing::{self, DiscoveryOutcome};
use scpm_build::toolchain::{Toolchain, compiler_options, runtime_classpath_unchecked};
use scpm_jvm::classfile::scan_main_classes;
use scpm_model::lockfile::{ClasspathEntry, ClasspathKind};
use scpm_model::out_layout::{OutLayout, VariantOut};

use super::{Project, ProjectError, Variant, Workspace};
use crate::query::OutputTarget;

impl Project {
    pub fn target(&self, variant: &str, test: bool) -> Option<Target<'_>> {
        Some(Target { ws: &self.ws, variant: self.ws.variant(variant)?, test })
    }

    /// Reuse one artifact-path index across all targets in a request.
    pub fn queries(&self) -> Result<Queries<'_>, ProjectError> {
        Ok(Queries(Toolchain::new(&self.ws, &self.lock)?))
    }
}

pub struct Target<'a> {
    ws: &'a Workspace,
    pub(super) variant: &'a Variant,
    test: bool,
}

impl<'a> Target<'a> {
    pub fn resolve_main(&self, requested: Option<String>) -> Option<String> {
        requested.or_else(|| self.variant.main_class.clone())
    }

    /// Strip exactly one inherited prefix echoed by a client. Both run and
    /// debug already add the module options, including any Java agents.
    pub fn additional_jvm_options(&self, mut requested: Vec<String>) -> Vec<String> {
        if requested.starts_with(self.jvm_options()) {
            requested.drain(..self.jvm_options().len());
        }
        requested
    }

    pub fn jvm_options(&self) -> &'a [String] {
        &self.variant.jvm_options
    }

    pub fn env(&self) -> &'a indexmap::IndexMap<String, String> {
        &self.variant.env
    }

    pub fn sources(&self) -> &'a [PathBuf] {
        if self.test { &self.variant.test_sources } else { &self.variant.sources }
    }

    pub fn generated_sources(&self) -> impl Iterator<Item = &PathBuf> {
        use scpm_model::config::GeneratorOutputKind::{Sources, TestSources};
        self.variant.generated_dirs(if self.test { TestSources } else { Sources })
    }

    pub fn resources(&self) -> Vec<PathBuf> {
        if self.test { self.variant.all_test_resources() } else { self.variant.all_resources() }
    }

    /// Workspace-relative paths. IntelliJ applies excludes only below a module base directory.
    pub fn output_paths(&self) -> Vec<PathBuf> {
        if self.ws.module(&self.variant.module).is_some_and(|m| m.dir == ".") {
            let dirs: &[&str] = if self.ws.variants().any(|v| !v.generators.is_empty()) {
                &[
                    ".scpm/out",
                    ".scpm/runs",
                    ".scpm/logs",
                    ".scpm/ide",
                    ".scpm/idea-out",
                    ".scpm/gen/.staging",
                    ".scpm/gen/.stamps",
                    ".metals",
                    ".bsp",
                ]
            } else {
                &[".scpm", ".metals", ".bsp"]
            };
            dirs.iter().map(PathBuf::from).collect()
        } else {
            vec![OutLayout::relative_variant_dir(&self.variant.id)]
        }
    }

    pub fn contains_source(&self, canonical_file: &Path) -> bool {
        self.sources().iter().chain(self.generated_sources()).any(|d| {
            let dir = self.ws.root.join(d);
            canonical_file.starts_with(&dir) || dir.canonicalize().is_ok_and(|c| canonical_file.starts_with(c))
        })
    }

    pub fn main_classes(&self) -> Vec<String> {
        let v = self.variant;
        let mut classes: Vec<String> = if self.test { Vec::new() } else { v.main_class.iter().cloned().collect() };
        let dir = VariantOut::new(&self.ws.root, &v.id).classes_for(self.test);
        for c in scan_main_classes(&dir) {
            if !classes.contains(&c) {
                classes.push(c);
            }
        }
        classes
    }
}

pub struct Queries<'a>(Toolchain<'a>);

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Compiler {
    Scala,
    Java,
}

pub struct CompilerSettings {
    pub options: Vec<String>,
    pub classpath: Vec<PathBuf>,
    pub class_directory: PathBuf,
}

pub struct Dependency {
    pub organization: String,
    pub name: String,
    pub version: String,
    pub classifier: Option<String>,
    pub path: PathBuf,
    pub sources: Option<PathBuf>,
}

pub struct Environment<'a> {
    pub classpath: Vec<PathBuf>,
    pub working_directory: PathBuf,
    pub jvm_options: &'a [String],
    pub env: &'a indexmap::IndexMap<String, String>,
    pub main_classes: Vec<String>,
}

pub enum TestSuites {
    Found(Vec<(String, Vec<String>)>),
    Cancelled,
}

impl<'a> Queries<'a> {
    fn variant(&self, r: OutputTarget<'_>) -> Result<&'a Variant, ProjectError> {
        self.0.ws.variant(r.variant).ok_or_else(|| ProjectError::UnknownTarget(r.variant.to_owned()))
    }

    pub fn options(&self, r: OutputTarget<'_>, compiler: Compiler) -> Result<Option<CompilerSettings>, ProjectError> {
        let tc = &self.0;
        let v = self.variant(r)?;
        if compiler == Compiler::Scala && v.scala.is_none() {
            return Ok(None);
        }
        let opts = compiler_options(tc, v, r.test)?;
        // Exactly the classpath `scpm compile` compiles against.
        let kind = if r.test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
        let mut classpath: Vec<PathBuf> = tc.classpath(&v.id, kind)?.into_iter().map(|(_, p)| p).collect();
        let v_out = VariantOut::new(&tc.ws.root, &v.id);
        if r.test {
            classpath.insert(0, v_out.classes());
        }
        let out = v_out.classes_for(r.test);
        Ok(Some(CompilerSettings {
            options: match compiler {
                Compiler::Scala => opts.scalac,
                Compiler::Java => opts.javac,
            },
            classpath,
            class_directory: out,
        }))
    }

    /// Artifact keys on a target's classpaths: compile for a main target; test compile plus test
    /// runtime for a test target (as for Metals v2's mbt.json).
    fn artifact_keys(&self, r: OutputTarget<'_>) -> Vec<String> {
        let Some(vlock) = self.0.lock.variant(r.variant) else { return Vec::new() };
        let kinds: &[ClasspathKind] =
            if r.test { &[ClasspathKind::TestCompile, ClasspathKind::TestRuntime] } else { &[ClasspathKind::Compile] };
        let mut keys = Vec::new();
        for kind in kinds {
            for e in kind.entries(vlock) {
                if let ClasspathEntry::Artifact(k) = e
                    && sources::is_jar(k)
                    && !keys.contains(k)
                {
                    keys.push(k.clone());
                }
            }
        }
        keys
    }

    fn sources(
        &self,
        targets: &[OutputTarget<'_>],
        fetch: bool,
        warnings: &mut Vec<String>,
    ) -> BTreeMap<String, PathBuf> {
        let all: BTreeSet<_> = targets.iter().flat_map(|r| self.artifact_keys(*r)).collect();
        sources::sources_jars(&self.0, &all, SourcesOptions { fetch, refresh: false }, warnings).0
    }

    /// One resolver call for missing sources; one result per requested target, in order.
    pub fn dependency_sources(&self, targets: &[OutputTarget<'_>], warnings: &mut Vec<String>) -> Vec<Vec<PathBuf>> {
        let sources = self.sources(targets, true, warnings);
        targets
            .iter()
            .map(|r| {
                let mut jars = Vec::new();
                for key in self.artifact_keys(*r) {
                    if let Some(jar) = sources::sources_module(&key).and_then(|m| sources.get(&m))
                        && !jars.contains(jar)
                    {
                        jars.push(jar.clone());
                    }
                }
                jars
            })
            .collect()
    }

    /// Include cached sources only. The result follows the requested target order.
    pub fn dependencies(&self, targets: &[OutputTarget<'_>]) -> Result<Vec<Vec<Dependency>>, ProjectError> {
        let sources = self.sources(targets, false, &mut Vec::new());
        let mut items = Vec::new();
        for r in targets {
            let mut modules = Vec::new();
            for key in self.artifact_keys(*r) {
                let parts: Vec<&str> = key.split(':').collect();
                let (org, name, version, classifier) = match parts.as_slice() {
                    [g, a, v] => (*g, *a, *v, None),
                    [g, a, v, c] => (*g, *a, *v, Some(*c)),
                    _ => continue,
                };
                modules.push(Dependency {
                    organization: org.to_string(),
                    name: name.to_string(),
                    version: version.to_string(),
                    classifier: classifier.map(str::to_owned),
                    path: self.0.file(&key).map_err(crate::InstallError::from)?,
                    sources: sources::sources_module(&key).and_then(|m| sources.get(&m)).cloned(),
                });
            }
            items.push(modules);
        }
        Ok(items)
    }

    pub fn environment(&self, r: OutputTarget<'_>, tests: bool) -> Result<Environment<'a>, ProjectError> {
        let v = self.variant(r)?;
        let ws = self.0.ws;
        let target = Target { ws, variant: v, test: r.test };
        Ok(Environment {
            classpath: runtime_classpath_unchecked(&self.0, v, tests || r.test)?,
            working_directory: if tests { ws.test_working_dir(v) } else { ws.root.clone() },
            jvm_options: &v.jvm_options,
            env: &v.env,
            main_classes: if tests { Vec::new() } else { target.main_classes() },
        })
    }

    pub fn test_suites(&self, r: OutputTarget<'_>, flag: &AtomicBool) -> Result<TestSuites, ProjectError> {
        let v = self.variant(r)?;
        Ok(match testing::discover_tests_cached(&self.0, v, Some(flag))? {
            DiscoveryOutcome::Suites(_, suites) => TestSuites::Found(suites),
            DiscoveryOutcome::Uncompiled => TestSuites::Found(Vec::new()),
            DiscoveryOutcome::Cancelled => TestSuites::Cancelled,
        })
    }
}
