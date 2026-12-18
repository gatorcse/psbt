//! Debug launch planning and adapter tools, independent of client transport.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use scpm_build::sources::{self, SourcesOptions};
use scpm_build::testing;
use scpm_build::toolchain::{CompileError, Toolchain, compiler_options, runtime_classpath_unchecked};
use scpm_fs::lock;
use scpm_jvm::helpers::Helper;
use scpm_jvm::worker::{self, java_path};
use scpm_model::lockfile::{ClasspathEntry, ClasspathKind};
use scpm_model::out_layout::VariantOut;
use scpm_resolve::install;
use scpm_resolve::repo::{self, Repo};
use scpm_resolve::resolver::ResolveRequest;
use serde::Serialize;

use super::{Project, ProjectError};
use crate::query::OutputTarget;

const DEBUG_ADAPTER_COORD: &str = "ch.epfl.scala:scala-debug-adapter_3:4.2.13";
const COMPILE_WORKER_DEPS: &str = include_str!("../../../../worker/deps/compile-worker.txt");

fn worker_dep_coord(artifact_prefix: &str) -> String {
    COMPILE_WORKER_DEPS
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && l.split(':').nth(1) == Some(artifact_prefix))
        .unwrap_or_else(|| panic!("worker/deps/compile-worker.txt missing {artifact_prefix}"))
        .to_string()
}

fn add_debug_central(repos: &mut Vec<Repo>, machine: &scpm_resolve::machine::Machine) {
    if repos.iter().any(|r| r.url == repo::CENTRAL_URL && !r.is_scoped()) {
        return;
    }
    // Match machine mirrors against Central's normal name before assigning
    // the routing ID. A workspace can already own that name on another URL.
    let mut central = machine.apply(vec![Repo::central()]).pop().expect("one repository");
    let mut suffix = 0;
    while repos.iter().any(|r| r.id == central.id) {
        suffix += 1;
        central.id = format!("debug-central-{suffix}");
    }
    repos.push(central);
}

fn debug_adapter_deps() -> Vec<String> {
    vec![
        DEBUG_ADAPTER_COORD.to_string(),
        worker_dep_coord("scala3-library_3"),
        worker_dep_coord("jsoniter-scala-core_3"),
    ]
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugSpec {
    mode: Mode,
    name: String,
    scala_version: Option<String>,
    java_home: Option<String>,
    java_bin: String,
    working_directory: String,
    env: HashMap<String, String>,
    jvm_options: Vec<String>,
    main_class: Option<String>,
    arguments: Vec<String>,
    runtime_classpath: Vec<String>,
    test_runner_classpath: Vec<String>,
    test_run: Option<TestRunSpec>,
    scala_compiler_classpath: Vec<String>,
    modules: Vec<ModuleSpec>,
    libraries: Vec<LibrarySpec>,
    unmanaged_entries: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TestRunSpec {
    target: String,
    test_classes_dirs: Vec<String>,
    filters: Vec<String>,
    test_names: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModuleSpec {
    name: String,
    scala_version: Option<String>,
    scalac_options: Vec<String>,
    classes_dir: String,
    source_dirs: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibrarySpec {
    artifact_id: String,
    version: String,
    path: String,
    source_jar: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Main,
    Test,
    Attach,
}

#[derive(Default)]
pub struct Request {
    pub mode: Mode,
    pub main_class: Option<String>,
    pub arguments: Vec<String>,
    pub jvm_options: Vec<String>,
    pub env: HashMap<String, String>,
    pub working_directory: Option<PathBuf>,
    pub test_filters: Vec<String>,
    pub test_names: Vec<String>,
}

pub struct Launch<'a> {
    project: &'a Project,
    display_root: &'a Path,
    variant: &'a super::Variant,
    target_test: bool,
    pub mode: Mode,
    main_class: Option<String>,
    arguments: Vec<String>,
    jvm_options: Vec<String>,
    env: HashMap<String, String>,
    pub working_directory: PathBuf,
    pub test_filters: Vec<String>,
    pub test_names: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("unknown target '{0}'")]
    UnknownTarget(String),
    #[error("a test target cannot launch a main class")]
    TestTarget,
    #[error("{} has no `mainClass`; pass a scala-main-class", .0)]
    MissingMain(String),
}

pub fn plan<'a>(
    project: &'a Project,
    display_root: &'a Path,
    target: OutputTarget<'_>,
    request: Request,
) -> Result<Launch<'a>, LaunchError> {
    let v = project.ws.variant(target.variant).ok_or_else(|| LaunchError::UnknownTarget(target.variant.into()))?;
    let main_class = if request.mode == Mode::Main {
        if target.test {
            return Err(LaunchError::TestTarget);
        }
        Some(
            request
                .main_class
                .or_else(|| v.main_class.clone())
                .ok_or_else(|| LaunchError::MissingMain(v.id.clone()))?,
        )
    } else {
        None
    };
    let mut env: HashMap<_, _> = v.env.iter().map(|(k, val)| (k.clone(), val.clone())).collect();
    env.extend(request.env);
    let mut jvm_options = Vec::new();
    if request.mode != Mode::Attach {
        // Clients may send back the inherited JVM options as a prefix.
        if !request.jvm_options.starts_with(&v.jvm_options) {
            jvm_options.extend(v.jvm_options.iter().cloned());
        }
        jvm_options.extend(request.jvm_options);
    }
    let working_directory = request.working_directory.unwrap_or_else(|| {
        if request.mode == Mode::Test {
            project.ws.test_working_dir_under(display_root, v)
        } else {
            display_root.to_path_buf()
        }
    });
    Ok(Launch {
        project,
        display_root,
        variant: v,
        target_test: target.test,
        mode: request.mode,
        env,
        jvm_options,
        main_class,
        working_directory,
        arguments: request.arguments,
        test_filters: request.test_filters,
        test_names: request.test_names,
    })
}

pub fn spec(cfg: &Launch<'_>) -> Result<DebugSpec, ProjectError> {
    let model = cfg.project;
    let tc = &Toolchain::new(&model.ws, &model.lock)?;
    let v = cfg.variant;
    let is_test = cfg.mode == Mode::Test || cfg.target_test;
    let kind = if is_test { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
    let vlock = model
        .lock
        .variant(&v.id)
        .ok_or_else(|| crate::InstallError::from(install::InstallError::Stale(vec![v.id.clone()])))?;

    let mut modules = Vec::new();
    let mut unmanaged_entries = Vec::new();
    let push_resources = |dirs: &[PathBuf], out: &mut Vec<String>| {
        for d in dirs {
            let abs = cfg.display_root.join(d);
            if abs.is_dir() {
                let s = java_path(&abs);
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    };

    let mut push_module = |m: &scpm_model::workspace::Variant, test: bool| -> Result<(), ProjectError> {
        let opts = compiler_options(tc, m, test)?;
        let out_dir = VariantOut::new(&model.ws.root, &m.id).classes_for(test);
        let (res, src_dirs, name) = if test {
            (&m.test_resources, &m.test_sources, format!("{}:test", m.id))
        } else {
            (&m.resources, &m.sources, m.id.clone())
        };
        push_resources(res, &mut unmanaged_entries);
        modules.push(ModuleSpec {
            name,
            scala_version: m.scala.as_ref().map(|s| s.full.clone()),
            scalac_options: opts.scalac,
            classes_dir: java_path(&model.display_path(cfg.display_root, &out_dir)),
            source_dirs: src_dirs.iter().map(|d| java_path(&cfg.display_root.join(d))).collect(),
        });
        Ok(())
    };

    if is_test {
        push_module(v, true)?;
    }
    push_module(v, false)?;

    for up_target in install::upstream_targets(&model.graph, &v.id, kind) {
        if let Some(up) = model.ws.variant(&up_target.variant) {
            push_module(up, up_target.test)?;
        }
    }

    let jar_keys: BTreeSet<String> = kind
        .entries(vlock)
        .into_iter()
        .filter_map(|e| match e {
            ClasspathEntry::Artifact(k) if sources::is_jar(k) => Some(k.clone()),
            _ => None,
        })
        .collect();
    let (sources_map, _) =
        sources::sources_jars(tc, &jar_keys, SourcesOptions { fetch: false, refresh: false }, &mut Vec::new());

    let mut libraries = Vec::new();
    let mut seen_libs = BTreeSet::new();
    for entry in kind.entries(vlock) {
        let ClasspathEntry::Artifact(key) = entry else { continue };
        if !sources::is_jar(key) || !seen_libs.insert(key.clone()) {
            continue;
        }
        let mut parts = key.split(':');
        let Some(_org) = parts.next() else { continue };
        let Some(artifact_id) = parts.next() else { continue };
        let Some(version) = parts.next() else { continue };
        let path = tc.file(key).map_err(crate::InstallError::from)?;
        let source_jar = sources::sources_module(key).and_then(|m| sources_map.get(&m)).map(|p| java_path(p));
        libraries.push(LibrarySpec {
            artifact_id: artifact_id.to_string(),
            version: version.to_string(),
            path: java_path(&path),
            source_jar,
        });
    }

    let runtime_classpath = runtime_classpath_unchecked(tc, v, is_test)?
        .into_iter()
        .map(|p| java_path(&model.display_path(cfg.display_root, &p)))
        .collect();

    let test_runner_classpath = if cfg.mode == Mode::Test {
        testing::runner_classpath(tc)?.iter().map(|p| java_path(p)).collect()
    } else {
        Vec::new()
    };

    let test_run = (cfg.mode == Mode::Test).then(|| TestRunSpec {
        target: v.id.clone(),
        test_classes_dirs: vec![java_path(
            &model.display_path(cfg.display_root, &VariantOut::new(&model.ws.root, &v.id).test_classes()),
        )],
        filters: cfg.test_filters.clone(),
        test_names: cfg.test_names.clone(),
    });

    let scala_compiler_classpath = v
        .scala
        .as_ref()
        .and_then(|s| tc.boot(&format!("scala-compiler@{}", s.full)).ok())
        .map(|jars| jars.iter().map(|p| java_path(p)).collect())
        .unwrap_or_default();

    let java = worker::java().map_err(CompileError::from)?;
    Ok(DebugSpec {
        mode: cfg.mode,
        name: if is_test { format!("{}:test", v.id) } else { v.id.clone() },
        scala_version: v.scala.as_ref().map(|s| s.full.clone()),
        java_home: worker::java_home().map(|p| java_path(&p)),
        java_bin: java_path(&java.path),
        working_directory: java_path(&cfg.working_directory),
        env: cfg.env.clone(),
        jvm_options: cfg.jvm_options.clone(),
        main_class: cfg.main_class.clone(),
        arguments: cfg.arguments.clone(),
        runtime_classpath,
        test_runner_classpath,
        test_run,
        scala_compiler_classpath,
        modules,
        libraries,
        unmanaged_entries,
    })
}

/// A server-scoped cache of tool jars. Re-resolve if any path disappears.
#[derive(Default)]
pub struct Tools {
    cache: Mutex<HashMap<Vec<String>, Vec<PathBuf>>>,
}

impl Tools {
    fn resolve_tool_jars(&self, model: &Project, deps: &[String]) -> Result<Vec<PathBuf>, String> {
        {
            let cache = lock(&self.cache);
            if let Some(paths) = cache.get(deps)
                && paths.iter().all(|p| p.is_file())
            {
                return Ok(paths.clone());
            }
        }
        let (mut repos, machine) = install::repositories(&model.ws).map_err(|e| e.to_string())?;
        add_debug_central(&mut repos, machine);
        let req = ResolveRequest::helpers(deps, true).map_err(|e| e.to_string())?;
        let host = scpm_jvm::jdk::host().system.clone();
        let cache_dir = scpm_fs::cache::cache_dir();
        let results = scpm_resolve::resolver::Resolver::shared()
            .resolve(machine, &[&req], std::slice::from_ref(&host), model.lock.jdk(), &repos, &cache_dir)
            .map_err(|e| e.to_string())?;
        let resolution = results.into_iter().next().ok_or("resolver returned no result")??;
        let mut paths = Vec::new();
        for art in resolution.artifacts() {
            if !paths.contains(&art.file) {
                paths.push(art.file.clone());
            }
        }
        lock(&self.cache).insert(deps.to_vec(), paths.clone());
        Ok(paths)
    }

    fn debug_adapter_classpath(&self, model: &Project) -> Result<Vec<PathBuf>, String> {
        let worker_jar = worker::helper_jar(Helper::CompileWorker).map_err(|e| e.to_string())?;
        let mut cp = vec![worker_jar];
        cp.extend(self.resolve_tool_jars(model, &debug_adapter_deps())?);
        Ok(cp)
    }

    pub fn resolve(&self, project: &Project, deps: &[String]) -> Result<Vec<String>, String> {
        Ok(self.resolve_tool_jars(project, deps)?.iter().map(|p| java_path(p)).collect())
    }

    pub fn command(&self, project: &Project) -> Result<Command, String> {
        let adapter_cp = self.debug_adapter_classpath(project)?;
        let cp_str = adapter_cp.iter().map(|p| java_path(p)).collect::<Vec<_>>().join(scpm_jvm::jdk::CLASSPATH_SEP);
        let java = worker::java().map_err(|e| e.to_string())?;
        let mut cmd = Command::new(&java.path);
        cmd.arg("-Djava.net.preferIPv4Stack=true").arg("-cp").arg(cp_str).arg("scpm.debug.DebugMain");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        Ok(cmd)
    }
}

/// Stop the whole debug adapter JVM process group, including any debuggee.
pub fn stop_adapter(pid: u32) {
    worker::kill_process_group(pid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_inherits_defaults_without_duplicating_echoed_options() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("scpm.yaml"),
            "name: demo\nscala: none\nmainClass: App\njvmOptions: [-Xmx1g]\nenv: { APP: base, KEEP: yes }\n",
        )
        .unwrap();
        let project = Project::fixture(dir.path());
        let root = dir.path().join("client");
        let target = OutputTarget { variant: &project.ws.variants().next().unwrap().id, test: false };
        let request = Request {
            jvm_options: vec!["-Xmx1g".into(), "-ea".into()],
            env: [("APP".into(), "override".into())].into(),
            ..Request::default()
        };
        let launch = plan(&project, &root, target, request).unwrap();
        assert_eq!(launch.main_class.as_deref(), Some("App"));
        assert_eq!(launch.jvm_options, ["-Xmx1g", "-ea"]);
        assert_eq!(launch.env["APP"], "override");
        assert_eq!(launch.env["KEEP"], "yes");
        assert_eq!(launch.working_directory, root);

        let test = OutputTarget { test: true, ..target };
        assert!(matches!(plan(&project, &root, test, Request::default()), Err(LaunchError::TestTarget)));
        let attach = plan(&project, &root, test, Request { mode: Mode::Attach, ..Request::default() }).unwrap();
        assert!(attach.jvm_options.is_empty());
        assert!(attach.main_class.is_none());
    }

    #[test]
    fn debugger_fallback_avoids_workspace_repository_ids() {
        let machine = scpm_resolve::machine::Machine::none();
        let mut repos = vec![
            Repo { url: "https://internal.example/".into(), ..Repo::central() },
            Repo { id: "debug-central-1".into(), url: "https://other.example/".into(), ..Repo::central() },
        ];
        add_debug_central(&mut repos, &machine);
        add_debug_central(&mut repos, &machine);
        assert_eq!(repos.len(), 3);
        assert_eq!(repos[2].id, "debug-central-2");
        assert_eq!(repos[2].url, repo::CENTRAL_URL);
    }
}
