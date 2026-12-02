//! The resolver sidecar (design §5.2.1): coursier as a library in a JVM scpm starts itself,
//! sealed from every ambient setting, speaking JSON lines, one process per command.
//!
//! Its own jars can't be resolved by it, so they are pinned in the list of scpm's helper jars
//! ([`crate::helpers`]) and restored straight from the release (or `helperMirror`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cache::artifact_key;
use crate::credentials::CoursierCredentials;
use crate::fetch;
use crate::helpers::{Helper, HelperError};
use crate::machine::{Machine, ProxyServer};
use crate::repo::{self, Auth, Repo};
use crate::rpc::envelope::Empty;
use crate::rpc::resolver as wire;
use crate::worker::{Spawn, Worker, WorkerError};

/// Replaces the pinned jars with a local classpath (development; prints a notice).
pub const CLASSPATH_ENV: &str = "SCPM_RESOLVER_CLASSPATH"; // Helper::Resolver.env_var()

const PROTOCOL_VERSION: u64 = 1;
const MAIN_CLASS: &str = "scpm.resolver.Main";

/// One coursier resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ResolveRequest {
    /// Dependencies in coursier's string syntax, e.g. `org:name_3:1.0,exclude=org%x`.
    pub dependencies: Vec<String>,
    /// Dependencies fetched without their own dependencies (intransitive).
    pub intransitive: Vec<String>,
    pub boms: Vec<String>,
    /// Forced versions, `org:name:version`.
    pub forced: Vec<String>,
    pub jdk_version: Option<String>,
    /// Native mappings (design §5.4).
    pub natives: Vec<crate::natives::NativeSpec>,
}

/// A resolved artifact, in classpath order.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedArtifact {
    /// `group:artifact:version[:classifier][@type]` (design §5.4).
    pub key: String,
    pub file: PathBuf,
    pub url: String,
}

/// A root dependency string's parts: `(org, name, classifier, type)`.
fn dependency_parts(dep: &str) -> (&str, &str, Option<&str>, Option<&str>) {
    let mut params = dep.split(',');
    let mut coord = params.next().unwrap_or_default().split(':');
    let (org, name) = (coord.next().unwrap_or_default(), coord.next().unwrap_or_default());
    let (mut classifier, mut kind) = (None, None);
    for p in params {
        if let Some(c) = p.strip_prefix("classifier=") {
            classifier = Some(c);
        } else if let Some(t) = p.strip_prefix("type=") {
            kind = Some(t);
        }
    }
    (org, name, classifier, kind)
}

/// Artifact types coursier keeps: its defaults plus whatever the roots declare, so
/// `sources`/`javadoc` classifiers and types such as `exe` or `aar` are not dropped.
fn artifact_types(req: &ResolveRequest) -> Vec<String> {
    let mut types: Vec<String> = ["jar", "bundle", "test-jar"].map(String::from).to_vec();
    for dep in req.dependencies.iter().chain(&req.intransitive) {
        let (_, _, classifier, kind) = dependency_parts(dep);
        let implied = match classifier {
            Some("sources") => Some("src"),
            Some("javadoc") => Some("doc"),
            _ => None,
        };
        for t in [kind, implied].into_iter().flatten() {
            if t != "pom" && !types.iter().any(|x| x == t) {
                types.push(t.to_string());
            }
        }
    }
    types
}

#[derive(Debug, thiserror::Error)]
pub enum ResolverError {
    #[error("{0}")]
    Setup(String),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error("{0}")]
    Fetch(fetch::FetchFailure),
}

/// `<cache>/scpm/resolver`: the sidecar's private `user.home` and coursier configuration
/// directory (its jars are in [`crate::helpers::cache_dir`]).
pub fn cache_dir() -> Result<PathBuf, ResolverError> {
    dirs::cache_dir()
        .map(|c| c.join("scpm/resolver"))
        .ok_or_else(|| ResolverError::Setup("cannot find the user cache directory".into()))
}

/// The resolver's classpath, and a notice when it isn't pinned by the built-in list.
pub fn classpath(machine: &Machine) -> Result<(Vec<PathBuf>, Option<String>), ResolverError> {
    let jars = crate::helpers::jars(Helper::Resolver, Some(machine)).map_err(|e| match e {
        HelperError::Setup(m) => ResolverError::Setup(m),
        HelperError::Fetch(f) => ResolverError::Fetch(f),
    })?;
    Ok((jars.paths, jars.notice))
}

fn pem_bundle() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    // Absolute: the sidecar runs in its private home, not scpm's working directory.
    let from_env = std::env::var_os("SSL_CERT_FILE")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .map(|p| std::path::absolute(&p).unwrap_or(p));
    from_env.or_else(|| {
        [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/ca-bundle.pem",
            "/etc/pki/tls/cacert.pem",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/ssl/cert.pem",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    })
}

/// The variables a sealed sidecar keeps: locale (so non-ASCII cache paths decode as for scpm),
/// and on Windows what the OS needs. Everything else (`JAVA_TOOL_OPTIONS`, `COURSIER_*`, …)
/// is cleared.
/// Values are kept as they are (not necessarily UTF-8); names that aren't UTF-8 are none of these.
fn allowed_env(inherited: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    const WINDOWS: &[&str] = &["SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "TEMP", "TMP"];
    inherited
        .filter(|(k, _)| {
            let Some(upper) = k.to_str().map(str::to_ascii_uppercase) else { return false };
            upper == "LANG" || upper.starts_with("LC_") || (cfg!(windows) && WINDOWS.contains(&upper.as_str()))
        })
        .collect()
}

fn private_dir(path: &Path) -> Result<(), ResolverError> {
    let err = |e: std::io::Error| ResolverError::Setup(format!("cannot create {}: {e}", path.display()));
    std::fs::create_dir_all(path).map_err(err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(err)?;
    }
    Ok(())
}

/// A running sidecar, for one command.
pub struct Sidecar {
    worker: Worker,
    /// Set when the jars aren't pinned (`SCPM_RESOLVER_CLASSPATH`).
    pub notice: Option<String>,
    timeouts: Timeouts,
}

impl Sidecar {
    /// Starts the sidecar on the JDK `detect_java` finds (JDK 17 or newer) and initializes it.
    pub fn start(machine: &Machine) -> Result<Sidecar, ResolverError> {
        // The JDK's own binary, the one whose `release` file was read: a shim or wrapper on PATH
        // (asdf, jenv, mise, a site script) may not work in the sealed environment, or pick
        // another JDK there.
        let home = crate::system::worker_jdk().ok_or_else(|| {
            // `SCPM_JAVA` decides alone when set (`SCPM_JAVA_HOME` and `JAVA_HOME` aren't read).
            let help = match std::env::var_os("SCPM_JAVA").filter(|j| !j.is_empty()) {
                Some(java) => format!(
                    "SCPM_JAVA ({}) has no JDK home around it (a launcher or wrapper script); point it at a JDK's \
                     bin/java, or unset it and set SCPM_JAVA_HOME to a JDK",
                    std::path::Path::new(&java).display()
                ),
                None => "set SCPM_JAVA_HOME to a JDK".to_string(),
            };
            ResolverError::Setup(format!(
                "the resolver sidecar needs a JDK {}+, and no JDK home was found (only a `java` without one, or \
                 none)\n  help: {help}",
                crate::worker::MIN_JAVA
            ))
        })?;
        let java = crate::worker::java_in_home(&home, "the detected JDK home")?;
        let (classpath, notice) = classpath(machine)?;
        // Said when the sidecar starts, so a failing command shows it too.
        if let Some(n) = &notice {
            eprintln!("note: {n}");
        }
        let dir = cache_dir()?;
        let home = dir.join("home");
        let config = dir.join("empty-config");
        private_dir(&home)?;
        private_dir(&config)?;
        let jvm_options = vec![
            "-XX:TieredStopAtLevel=1".to_string(),
            "-Xmx512m".to_string(),
            "-XX:-UsePerfData".to_string(),
            "-XX:+DisableAttachMechanism".to_string(),
            format!("-Duser.home={}", home.display()),
            format!("-Dcoursier.config-dir={}", config.display()),
            format!("-Dscala-cli.config={}", config.join("absent.json").display()),
        ];
        let unusable = ProxyServer { host: crate::machine::UNUSABLE_PROXY_HOST.into(), port: 80 };
        let proxy = machine.proxy.as_ref().map(|p| {
            let pick = |scheme: &str, server: &Option<ProxyServer>| {
                let chosen = if p.errors.contains_key(scheme) { Some(&unusable) } else { server.as_ref() };
                chosen.map(wire::ProxyServer::from)
            };
            wire::ProxySpec {
                http: pick("http", &p.http),
                https: pick("https", &p.https),
                no_proxy: p.no_proxy.clone(),
            }
        });
        let init_params = wire::InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            proxy,
            trust: Some(wire::TrustSpec { pem_bundle: pem_bundle() }),
            user_agent: Some(repo::user_agent()),
        };
        let env = allowed_env(std::env::vars_os());
        let timeouts = Timeouts::get();
        let mut allow_aot = true;
        let (sidecar, init) = loop {
            let spec = Spawn {
                name: "the resolver sidecar",
                classpath: &classpath,
                main: MAIN_CLASS,
                jvm_options: &jvm_options,
                env: env.clone(),
                cwd: Some(&home),
                log_file: None,
                initialize: false,
                own_process_group: false,
                clear_env: true,
                java: Some(java.clone()),
                aot: allow_aot.then_some(Helper::Resolver),
                cancel: None,
            };
            let worker = Worker::spawn(spec, |_| {})?;
            let aot_cache = worker.aot_cache().cloned();
            let sidecar = Sidecar { worker, notice: notice.clone(), timeouts };
            match sidecar.call::<_, wire::InitializeResult>("initialize", &init_params, sidecar.timeouts.initialize) {
                Ok(init) => break (sidecar, init),
                Err(ResolverError::Worker(WorkerError::Exited(_))) if aot_cache.is_some() => {
                    if let Some(archive) = &aot_cache {
                        crate::aot::invalidate_cache(archive);
                    }
                    allow_aot = false;
                }
                Err(e) => return Err(e),
            }
        };
        if init.protocol_version != PROTOCOL_VERSION {
            return Err(ResolverError::Setup(format!(
                "the resolver sidecar speaks protocol {}, expected {PROTOCOL_VERSION}",
                init.protocol_version
            )));
        }
        Ok(sidecar)
    }

    /// A request that must be answered within `limit`; otherwise the sidecar is killed.
    /// The deadline starts before the request is written, and a watchdog kills the process when
    /// it passes: a JVM that stops reading its input would otherwise block the write itself.
    fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        limit: Duration,
    ) -> Result<R, ResolverError> {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        // `(replied, expired)`, decided under one lock: a reply that lands right at the deadline
        // is either used (and the process lives on) or dropped (and the process killed), never
        // used with the process killed behind it.
        let state = std::sync::Mutex::new((false, false));
        let result = std::thread::scope(|s| {
            let state = &state;
            s.spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(limit) {
                    let mut st = crate::lock(state);
                    if !st.0 {
                        st.1 = true;
                        self.worker.kill("was stopped: it did not answer in time");
                    }
                }
            });
            let result = self.worker.request_typed(method, params);
            let mut st = crate::lock(state);
            if !st.1 {
                st.0 = true;
            }
            drop(st);
            let _ = done.send(());
            result
        });
        let expired = crate::lock(&state).1;
        match result {
            _ if expired => Err(WorkerError::Timeout(format!(
                "the resolver sidecar did not answer `{method}` within {}s, and was stopped",
                limit.as_secs_f64().ceil()
            ))
            .into()),
            other => Ok(other?),
        }
    }

    /// Resolves every request in one call (the sidecar runs them concurrently). Each result is
    /// the request's [`Resolution`](crate::install::Resolution), or its error as text.
    pub fn resolve(
        &self,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<Vec<Result<crate::install::Resolution, String>>, ResolverError> {
        let results = self.resolve_raw(requests, systems, jdk, repos, cache)?;
        Ok(results.into_iter().map(RequestResult::resolution).collect())
    }

    /// [`Self::resolve`], each request's result as the sidecar sent it (its error code kept).
    fn resolve_raw(
        &self,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<Vec<RequestResult>, ResolverError> {
        #[derive(Deserialize)]
        struct ResolveResponse {
            results: Vec<RequestResult>,
        }

        let repositories = repository_params(repos)?;
        let requests: Vec<wire::ResolveRequestSpec> = requests
            .iter()
            .enumerate()
            .map(|(i, r)| wire::ResolveRequestSpec {
                label: format!("request {i}"),
                systems: systems.to_vec(),
                jdk: r.jdk_version.as_deref().unwrap_or(jdk).to_string(),
                natives: r.natives.iter().map(wire::NativeSpec::from).collect(),
                roots: roots(r),
                boms: r.boms.clone(),
                forced: r.forced.clone(),
                artifact_types: artifact_types(r),
            })
            .collect();
        let params = wire::ResolveParams {
            repositories,
            cache: cache.to_path_buf(),
            ttl: None,
            refresh: false,
            offline: false,
            requests,
        };
        let response: ResolveResponse = self.call("resolve", &params, self.timeouts.request)?;
        Ok(response.results)
    }

    /// The versions of `org:name` in the repositories its group may come from, ascending.
    pub fn list_versions(&self, module: &str, repos: &[Repo], cache: &Path) -> Result<Vec<String>, ResolverError> {
        let params = wire::ListVersionsParams {
            repositories: repository_params(repos)?,
            cache: cache.to_path_buf(),
            ttl: None,
            refresh: false,
            offline: false,
            module: module.to_string(),
        };
        let result: wire::ListVersionsResult = self.call("listVersions", &params, self.timeouts.request)?;
        Ok(result.versions)
    }

    /// The dependency graph of `req` on one system (design §5.2.1, `graph`): metadata only.
    pub fn graph(
        &self,
        req: &ResolveRequest,
        system: &str,
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<DependencyGraph, ResolverError> {
        let params = wire::GraphParams {
            repositories: repository_params(repos)?,
            cache: cache.to_path_buf(),
            ttl: None,
            refresh: false,
            offline: false,
            request: wire::ResolveRequestSpec {
                label: "why".into(),
                systems: vec![system.to_string()],
                jdk: req.jdk_version.as_deref().unwrap_or(jdk).to_string(),
                natives: Vec::new(),
                roots: roots(req),
                boms: req.boms.clone(),
                forced: req.forced.clone(),
                artifact_types: Vec::new(),
            },
        };
        self.call("graph", &params, self.timeouts.request)
    }

    /// Sources jars of `modules` (`org:name:version`) for `system`: one intransitive request
    /// per module for its `sources` classifier, each failing alone. A module the repositories
    /// have no sources jar for (`not_found`, `no_artifact`) is in neither map; one whose request
    /// failed otherwise (a refused token, a timeout) is in `failed`, with why, so it isn't taken
    /// for a module that publishes none.
    pub fn sources(
        &self,
        modules: &[String],
        system: &str,
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<SourcesFetch, ResolverError> {
        let requests: Vec<ResolveRequest> = modules
            .iter()
            .map(|m| ResolveRequest { intransitive: vec![format!("{m},classifier=sources")], ..Default::default() })
            .collect();
        let refs: Vec<&ResolveRequest> = requests.iter().collect();
        let results = self.resolve_raw(&refs, &[system.to_string()], jdk, repos, cache)?;
        let mut out = SourcesFetch::default();
        for (module, result) in modules.iter().zip(results) {
            if let Some(e) = &result.error {
                // No sources jar: in neither map. Anything else failed.
                if !matches!(e.code.as_str(), "not_found" | "no_artifact") {
                    out.failed.insert(module.clone(), e.describe());
                }
                continue;
            }
            // A request that succeeded resolved the sources jar (a missing one is `no_artifact`):
            // a reply without it is a failure to report, not a module without sources.
            let want = format!("{module}:sources");
            match result.resolution() {
                Ok(resolution) => match resolution.artifacts().into_iter().find(|a| a.key == want) {
                    Some(a) => {
                        out.found.insert(module.clone(), a.file.clone());
                    }
                    None => {
                        out.failed.insert(module.clone(), format!("the resolver sidecar's answer had no {want}"));
                    }
                },
                Err(e) => {
                    out.failed.insert(module.clone(), e);
                }
            }
        }
        Ok(out)
    }

    /// Asks the sidecar to exit, and kills it if it doesn't within the shutdown timeout.
    pub fn shutdown(self) {
        let _: Result<Value, _> =
            self.worker.request_typed_timeout("shutdown", &Empty {}, Some(self.timeouts.shutdown));
        self.worker.close(Some(self.timeouts.shutdown));
    }
}

/// What [`Sidecar::sources`] got: sources jars by module, and modules whose request failed for
/// another reason than there being none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourcesFetch {
    pub found: BTreeMap<String, PathBuf>,
    pub failed: BTreeMap<String, String>,
}

/// A request's dependency graph on one system: its roots (`org:name`), each module's selected
/// version, and every kept edge with the version it asked for.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DependencyGraph {
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GraphNode {
    pub module: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub requested: String,
}

impl DependencyGraph {
    /// The most chains [`Self::chains_to`] returns: a module many paths reach is explained by
    /// the first of them.
    pub const MAX_CHAINS: usize = 50;

    /// The most modules [`Self::chains_to`] visits for one module, whatever it found by then.
    pub const MAX_STEPS: usize = 100_000;

    /// Every chain from a root (or a module nothing depends on) down to `module` (`org:name`),
    /// as `org:name:version` at the selected versions, root first, as `cs resolve
    /// --what-depends-on` gave them. Cycles are cut; at most [`Self::MAX_CHAINS`].
    pub fn chains_to(&self, module: &str) -> Vec<Vec<String>> {
        let version: BTreeMap<&str, &str> =
            self.nodes.iter().map(|n| (n.module.as_str(), n.version.as_str())).collect();
        let mut parents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in &self.edges {
            let list = parents.entry(e.to.as_str()).or_default();
            if !list.contains(&e.from.as_str()) {
                list.push(e.from.as_str());
            }
        }
        let coord = |m: &str| format!("{m}:{}", version.get(m).copied().unwrap_or("?"));
        let mut chains: Vec<Vec<String>> = Vec::new();
        // Upward from the module: `path` holds the module first.
        // `budget` caps the steps as well as the chains: a cyclic graph can have exponentially
        // many paths that end in a cycle and emit nothing.
        #[allow(clippy::too_many_arguments)]
        fn walk<'a>(
            at: &'a str,
            path: &mut Vec<&'a str>,
            graph: &DependencyGraph,
            parents: &BTreeMap<&'a str, Vec<&'a str>>,
            chains: &mut Vec<Vec<String>>,
            coord: &dyn Fn(&str) -> String,
            budget: &mut usize,
        ) {
            if chains.len() >= DependencyGraph::MAX_CHAINS || *budget == 0 {
                return;
            }
            *budget -= 1;
            path.push(at);
            let all = parents.get(at).map(Vec::as_slice).unwrap_or_default();
            // A chain ends at a root, or at a module nothing depends on: not at one whose
            // parents are all on the path already (a cycle), which no root reaches that way.
            if graph.roots.iter().any(|r| r == at) || all.is_empty() {
                let chain: Vec<String> = path.iter().rev().map(|m| coord(m)).collect();
                if !chains.contains(&chain) {
                    chains.push(chain);
                }
            }
            // Roots first, so a direct dependency's short chain is never the one the cap cuts.
            let mut ups: Vec<&str> = all.iter().copied().filter(|p| !path.contains(p)).collect();
            ups.sort_by_key(|p| !graph.roots.iter().any(|r| r == p));
            for up in ups {
                walk(up, path, graph, parents, chains, coord, budget);
            }
            path.pop();
        }
        if version.contains_key(module) {
            let mut budget = Self::MAX_STEPS;
            walk(module, &mut Vec::new(), self, &parents, &mut chains, &coord, &mut budget);
        }
        chains
    }
}

/// How long the sidecar may take: to start and answer `initialize`, to answer one `resolve` or
/// `listVersions` (a whole cold re-lock), and to exit after `shutdown`.
#[derive(Debug, Clone, Copy)]
struct Timeouts {
    initialize: Duration,
    request: Duration,
    shutdown: Duration,
}

impl Timeouts {
    fn get() -> Timeouts {
        // Hidden, debug builds only: one short limit for everything, for tests.
        #[cfg(debug_assertions)]
        if let Some(ms) = std::env::var("SCPM_TEST_RESOLVER_TIMEOUT_MS").ok().and_then(|v| v.parse().ok()) {
            let d = Duration::from_millis(ms);
            return Timeouts { initialize: d, request: d, shutdown: d };
        }
        Timeouts {
            initialize: Duration::from_secs(60),
            request: Duration::from_secs(30 * 60),
            shutdown: Duration::from_secs(10),
        }
    }
}

/// The repositories as the sidecar takes them (design §5.2.1): every one in declared order,
/// mirrors applied, `groups`, and credentials after scpm's policy, matched by origin as
/// coursier and the fetcher do (two repositories on one origin with different credentials are
/// refused). A bearer token goes as basic auth for the user `token`; an entry from coursier's
/// own sources scoped to a realm keeps it.
fn repository_params(repos: &[Repo]) -> Result<Vec<wire::RepoSpec>, ResolverError> {
    repository_params_with(repos, &CoursierCredentials::load())
}

fn repository_params_with(repos: &[Repo], creds: &CoursierCredentials) -> Result<Vec<wire::RepoSpec>, ResolverError> {
    let shared = repo::shared_credentials(repos, &|var| std::env::var(var).ok(), &mut Vec::new())
        .map_err(|e| ResolverError::Setup(e.to_string()))?;
    let coursier_creds = creds.restricted(&repo::insecure_credential_origins(repos));
    Ok(repos
        .iter()
        .zip(shared)
        .map(|(r, shared)| {
            let url = r.fetch_url();
            let (auth, challenges) = match shared {
                Some(a @ (Auth::Basic { .. } | Auth::Bearer(_))) => (
                    Some(wire::AuthSpec {
                        user: a.user().to_string(),
                        password: a.password().to_string(),
                        realm: None,
                    }),
                    Vec::new(),
                ),
                None => match coursier_creds.find(url) {
                    Some(c) => (
                        Some(wire::AuthSpec { user: c.user.clone(), password: c.password.clone(), realm: None }),
                        Vec::new(),
                    ),
                    // Every realm-scoped entry: the challenge decides which one applies.
                    None => (
                        None,
                        coursier_creds
                            .challenge_candidates(url)
                            .iter()
                            .map(|c| wire::AuthSpec {
                                user: c.user.clone(),
                                password: c.password.clone(),
                                realm: c.realm.clone(),
                            })
                            .collect(),
                    ),
                },
            };
            wire::RepoSpec {
                id: r.id.clone(),
                url: url.to_string(),
                groups: (!r.groups.is_empty()).then(|| r.groups.clone()),
                auth,
                challenges,
            }
        })
        .collect())
}

/// A request's roots from `cs`-syntax dependency strings (`org:name:version,exclude=o%n,…`).
fn roots(req: &ResolveRequest) -> Vec<wire::RootSpec> {
    let root = |dep: &str, transitive: bool| {
        let mut parts = dep.split(',');
        let coord: Vec<&str> = parts.next().unwrap_or_default().split(':').collect();
        let mut classifier = None;
        let mut artifact_type = None;
        let mut exclusions = Vec::new();
        for p in parts {
            if let Some(e) = p.strip_prefix("exclude=") {
                exclusions.push(e.replacen('%', ":", 1));
            } else if let Some(c) = p.strip_prefix("classifier=") {
                classifier = Some(c.to_string());
            } else if let Some(t) = p.strip_prefix("type=") {
                artifact_type = Some(t.to_string());
            }
        }
        wire::RootSpec {
            module: format!("{}:{}", coord.first().unwrap_or(&""), coord.get(1).unwrap_or(&"")),
            version: coord.get(2).unwrap_or(&"").to_string(),
            classifier,
            artifact_type,
            exclusions,
            transitive,
        }
    };
    req.dependencies.iter().map(|d| root(d, true)).chain(req.intransitive.iter().map(|d| root(d, false))).collect()
}

#[derive(Debug, Deserialize)]
struct Entry {
    group: String,
    artifact: String,
    version: String,
    classifier: Option<String>,
    url: String,
    file: PathBuf,
    systems: Option<Vec<String>>,
}

impl Entry {
    /// The lock key for a resolved artifact.
    fn artifact(&self) -> Result<ResolvedArtifact, String> {
        let coord = match &self.classifier {
            Some(c) => format!("{}:{}:jar:{c}:{}", self.group, self.artifact, self.version),
            None => format!("{}:{}:{}", self.group, self.artifact, self.version),
        };
        let key = artifact_key(&coord, &self.file).ok_or_else(|| format!("invalid coordinate {coord}"))?;
        Ok(ResolvedArtifact { key, file: self.file.clone(), url: self.url.clone() })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestResult {
    classpath: Option<Vec<Entry>>,
    by_system: Option<BTreeMap<String, Vec<Entry>>>,
    error: Option<ErrorBody>,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    code: String,
    message: String,
    data: Option<Value>,
}

impl ErrorBody {
    fn describe(&self) -> String {
        let mut out = format!("{} ({})", self.message, self.code);
        for t in self.data.as_ref().and_then(|d| d["tried"].as_array()).into_iter().flatten() {
            out.push_str(&format!(
                "\n  tried {} ({}): {}",
                t["url"].as_str().unwrap_or_default(),
                t["repository"].as_str().unwrap_or_default(),
                t["status"].as_str().unwrap_or_default()
            ));
        }
        out
    }
}

impl RequestResult {
    fn resolution(self) -> Result<crate::install::Resolution, String> {
        use crate::install::Resolution;
        if let Some(e) = self.error {
            return Err(e.describe());
        }
        if let Some(list) = self.classpath {
            return list
                .into_iter()
                .map(|e| Ok((e.artifact()?, e.systems.clone())))
                .collect::<Result<_, String>>()
                .map(Resolution::Merged);
        }
        let by = self.by_system.ok_or("the resolver sidecar answered with neither a classpath nor an error")?;
        by.into_iter()
            .map(|(s, list)| Ok((s, list.iter().map(Entry::artifact).collect::<Result<Vec<_>, String>>()?)))
            .collect::<Result<_, String>>()
            .map(Resolution::BySystem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn why_chains_come_from_the_graph() {
        let node = |m: &str, v: &str| GraphNode { module: m.into(), version: v.into() };
        let edge = |f: &str, t: &str, r: &str| GraphEdge { from: f.into(), to: t.into(), requested: r.into() };
        // Roots a and b; both reach c (b asks for an older version), c reaches d, and d points
        // back at c (a cycle). b also depends on a, so a is a root with a parent.
        let g = DependencyGraph {
            roots: vec!["g:a".into(), "g:b".into()],
            nodes: vec![node("g:a", "1"), node("g:b", "1"), node("g:c", "2"), node("g:d", "3")],
            edges: vec![
                edge("g:a", "g:c", "2"),
                edge("g:b", "g:c", "1"),
                edge("g:b", "g:a", "1"),
                edge("g:c", "g:d", "3"),
                edge("g:d", "g:c", "2"),
            ],
        };
        assert_eq!(
            g.chains_to("g:d"),
            vec![
                vec!["g:a:1", "g:c:2", "g:d:3"],
                vec!["g:b:1", "g:a:1", "g:c:2", "g:d:3"],
                vec!["g:b:1", "g:c:2", "g:d:3"],
            ]
        );
        // c is inside the cycle with d: d, reached only through c, starts no chain of its own.
        assert_eq!(
            g.chains_to("g:c"),
            vec![vec!["g:a:1", "g:c:2"], vec!["g:b:1", "g:a:1", "g:c:2"], vec!["g:b:1", "g:c:2"]]
        );
        // A layered graph that cycles back to its target has about 2^30 paths that end in the
        // cycle and emit nothing: the step budget stops the walk, with the root's chain found.
        let mut nodes = vec![node("g:r", "1"), node("g:t", "1")];
        let mut edges = vec![edge("g:r", "g:t", "1")];
        let mut previous = vec!["g:t".to_string()];
        for layer in 0..30 {
            let here = vec![format!("g:l{layer}a"), format!("g:l{layer}b")];
            for n in &here {
                nodes.push(node(n, "1"));
                for p in &previous {
                    edges.push(edge(p, n, "1"));
                }
            }
            previous = here;
        }
        for p in &previous {
            edges.push(edge(p, "g:t", "1"));
        }
        let layered = DependencyGraph { roots: vec!["g:r".into()], nodes, edges };
        let started = std::time::Instant::now();
        assert_eq!(layered.chains_to("g:t"), vec![vec!["g:r:1", "g:t:1"]]);
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
        // A root explains itself; a module not in the graph has no chain.
        assert_eq!(g.chains_to("g:b"), vec![vec!["g:b:1"]]);
        assert!(g.chains_to("g:missing").is_empty());
        // jsoniter-scala omits empty lists (`transientEmpty = true`), e.g. a leaf with no edges.
        let leaf: DependencyGraph =
            serde_json::from_str(r#"{"roots":["g:a"],"nodes":[{"module":"g:a","version":"1"}]}"#).unwrap();
        assert_eq!(leaf.chains_to("g:a"), vec![vec!["g:a:1"]]);
    }

    #[test]
    fn the_sealed_environment_keeps_only_locale_variables() {
        let inherited = [
            ("LANG", "C.UTF-8"),
            ("LC_ALL", "C.UTF-8"),
            ("JAVA_TOOL_OPTIONS", "-Dcoursier.mode=offline"),
            ("COURSIER_REPOSITORIES", "x"),
            ("HOME", "/h"),
            ("PATH", "/bin"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let kept: Vec<OsString> = allowed_env(inherited.into_iter()).into_iter().map(|(k, _)| k).collect();
        assert_eq!(kept, ["LANG", "LC_ALL"]);
    }

    /// Values that aren't UTF-8 pass through as they are, and never panic.
    #[cfg(unix)]
    #[test]
    fn environment_values_need_not_be_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let odd = OsString::from_vec(vec![b'C', b'.', 0xff]);
        let inherited = [(OsString::from("LC_CTYPE"), odd.clone()), (OsString::from_vec(vec![0xfe]), odd.clone())];
        assert_eq!(allowed_env(inherited.into_iter()), [(OsString::from("LC_CTYPE"), odd)]);
    }

    #[test]
    fn roots_come_from_cs_dependency_strings() {
        let req = ResolveRequest {
            dependencies: vec!["g:a:1,exclude=x%y,classifier=sources".into()],
            intransitive: vec!["g:b:2,type=aar".into()],
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(roots(&req)).unwrap(),
            serde_json::json!([
                {"module": "g:a", "version": "1", "transitive": true, "exclusions": ["x:y"], "classifier": "sources"},
                {"module": "g:b", "version": "2", "transitive": false, "exclusions": [], "type": "aar"},
            ])
        );
    }

    /// Every realm-scoped coursier entry for a repository's origin is sent: which one applies is
    /// decided by the realm a challenge names.
    #[test]
    fn every_realm_scoped_candidate_is_sent() {
        let creds = CoursierCredentials::from_env_value("repo.example(R1) alice:pw1\nrepo.example(R2) bob:pw2\n");
        let repos = vec![Repo { id: "r".into(), url: "https://repo.example/m/".into(), ..Default::default() }];
        let params = repository_params_with(&repos, &creds).unwrap();
        assert_eq!(params[0].auth, None);
        assert_eq!(
            serde_json::to_value(&params[0].challenges).unwrap(),
            serde_json::json!([
                {"user": "alice", "password": "pw1", "realm": "R1"},
                {"user": "bob", "password": "pw2", "realm": "R2"},
            ])
        );
    }

    /// The `noProxy` matcher is Scala's too (`Proxies.bypasses`): one shared fixture for both.
    #[test]
    fn the_shared_no_proxy_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../worker/resolver/fixtures/no-proxy.json")).unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let p = crate::machine::ProxySettings {
                https: None,
                http: None,
                no_proxy: case["noProxy"].as_array().unwrap().iter().map(|e| e.as_str().unwrap().into()).collect(),
                ignored_no_proxy: Vec::new(),
                errors: BTreeMap::new(),
                source: "test".into(),
            };
            for (host, direct) in case["expect"].as_object().unwrap() {
                assert_eq!(p.bypasses(host), direct.as_bool().unwrap(), "{host}");
            }
        }
    }

    /// The routing matcher is Scala's too (`Groups.allowed`): one shared fixture for both.
    #[test]
    fn the_shared_groups_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../worker/resolver/fixtures/groups.json")).unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let repos: Vec<Repo> = case["repositories"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| Repo {
                    id: r["id"].as_str().unwrap().into(),
                    url: format!("https://{}.example/", r["id"].as_str().unwrap()),
                    groups: r["groups"].as_array().into_iter().flatten().map(|g| g.as_str().unwrap().into()).collect(),
                    ..Default::default()
                })
                .collect();
            for (group, ids) in case["expect"].as_object().unwrap() {
                let got: Vec<&str> = repo::allowed_repos(&repos, group).iter().map(|r| r.id.as_str()).collect();
                let want: Vec<&str> = ids.as_array().unwrap().iter().map(|i| i.as_str().unwrap()).collect();
                assert_eq!(got, want, "{group}");
            }
        }
    }

    #[test]
    fn artifact_types_follow_the_roots() {
        let req = ResolveRequest {
            dependencies: vec![
                "org.slf4j:slf4j-api:2.0.17,classifier=sources".into(),
                "com.google.protobuf:protoc:3.25.1,classifier=linux-x86_64,type=exe".into(),
                "g:bom:1,type=pom".into(),
            ],
            intransitive: vec!["g:a:1,classifier=javadoc".into()],
            ..Default::default()
        };
        assert_eq!(artifact_types(&req), ["jar", "bundle", "test-jar", "src", "exe", "doc"]);
        assert_eq!(dependency_parts("g:a:1,exclude=x%y,classifier=c,type=t"), ("g", "a", Some("c"), Some("t")));
    }
}
