use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;
use indexmap::{IndexMap, IndexSet};
use rustier::cache::{CachePolicy, DirectCredentials, HostThrottle, Ttl};
use rustier::core::repository::{ArtifactFetch, BoxFuture};
use rustier::core::{
    ActivationOs, Artifact, BomDependency, Classifier, Configuration, Dependency, DependencyTreeNode,
    MinimizedExclusions, Module, ModuleName, Organization, Project, Resolution, Type,
};
use rustier::versions::{Version, VersionCompatibility, VersionConstraint, VersionInterval};
use rustier::{
    Artifacts, Cache, CoursierError, Fetch, FetchError, FileCache, ProxyConfig, ResolutionError, ResolutionParams,
    Resolve, TlsConfig, Versions,
};

use crate::install;
use crate::machine::{Machine, ProxyServer};
use crate::repo::{self, Repo};

use super::merge::{self, Entry};
use super::routing::{Routed, normalized, routed_repos};
use super::{DependencyGraph, EvictionInfo, GraphEdge, GraphNode, ResolveRequest, ResolverError, SourcesFetch};

#[derive(Debug, Clone)]
pub(crate) struct CacheSpec<'a> {
    pub cache_dir: &'a Path,
    pub repositories: &'a [Repo],
    pub machine: &'a Machine,
    pub ttl: Option<u64>,
    pub refresh: bool,
    pub offline: bool,
}

#[derive(Debug, Clone)]
struct RequestSpec {
    label: String,
    systems: Vec<String>,
    jdk: String,
    natives: Vec<scpm_model::natives::NativeSpec>,
    roots: Vec<RootSpec>,
    boms: Vec<String>,
    forced: Vec<String>,
    artifact_types: Vec<String>,
}

#[derive(Debug, Clone)]
struct RootSpec {
    module: String,
    version: String,
    classifier: Option<String>,
    artifact_type: Option<String>,
    exclusions: Vec<String>,
    transitive: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RequestResult {
    pub classpath: Option<Vec<Entry>>,
    pub by_system: Option<BTreeMap<String, Vec<Entry>>>,
    pub evictions: Vec<EvictionInfo>,
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Clone)]
pub(crate) struct ErrorBody {
    pub code: &'static str,
    pub message: String,
    pub tried: Vec<Tried>,
}

#[derive(Debug, Clone)]
pub(crate) struct Tried {
    pub repository: String,
    pub url: String,
    pub status: &'static str,
}

impl ErrorBody {
    fn plain(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), tried: Vec::new() }
    }

    pub fn describe(&self) -> String {
        let mut out = format!("{} ({})", self.message, self.code);
        for t in &self.tried {
            out.push_str(&format!("\n  tried {} ({}): {}", t.url, t.repository, t.status));
        }
        out
    }
}

impl RequestResult {
    pub fn into_resolution(self) -> Result<(install::Resolution, Vec<EvictionInfo>), String> {
        use install::Resolution;
        if let Some(e) = self.error {
            return Err(e.describe());
        }
        let evictions = self.evictions;
        if let Some(list) = self.classpath {
            let res = list
                .into_iter()
                .map(|e| Ok((to_resolved_artifact(&e)?, e.systems)))
                .collect::<Result<_, String>>()
                .map(Resolution::Merged)?;
            return Ok((res, evictions));
        }
        let by =
            self.by_system.ok_or_else(|| "the resolver answered with neither a classpath nor an error".to_string())?;
        let res = by
            .into_iter()
            .map(|(s, list)| Ok((s, list.iter().map(to_resolved_artifact).collect::<Result<Vec<_>, String>>()?)))
            .collect::<Result<_, String>>()
            .map(Resolution::BySystem)?;
        Ok((res, evictions))
    }
}

fn to_resolved_artifact(e: &Entry) -> Result<super::ResolvedArtifact, String> {
    let coord = match &e.classifier {
        Some(c) => format!("{}:{}:jar:{c}:{}", e.group, e.artifact, e.version),
        None => format!("{}:{}:{}", e.group, e.artifact, e.version),
    };
    let key = scpm_fs::cache::artifact_key(&coord, &e.file).ok_or_else(|| format!("invalid coordinate {coord}"))?;
    Ok(super::ResolvedArtifact { key, file: e.file.clone(), url: e.url.clone() })
}

/// JVM system properties matched by Maven profile OS activation (design §5.2.1).
/// `os.version` is left unset so version-specific profiles never activate.
fn os_info(system: &str) -> Result<ActivationOs, ErrorBody> {
    let (name, arch, sep) = match system {
        "linux-x86_64" => ("Linux", "amd64", ":"),
        "linux-aarch64" => ("Linux", "aarch64", ":"),
        "macos-aarch64" => ("Mac OS X", "aarch64", ":"),
        "macos-x86_64" => ("Mac OS X", "x86_64", ":"),
        "windows-x86_64" => ("Windows 11", "amd64", ";"),
        "windows-aarch64" => ("Windows 11", "aarch64", ";"),
        _ => return Err(ErrorBody::plain("bad_request", format!("unknown system `{system}`"))),
    };
    let props = BTreeMap::from([
        ("os.name".to_string(), name.to_string()),
        ("os.arch".to_string(), arch.to_string()),
        ("path.separator".to_string(), sep.to_string()),
    ]);
    Ok(ActivationOs::from_properties(&props))
}

/// A Maven interval such as `[4.1.0,)` or `[1.0,2.0)`; absent bounds are open.
struct Interval {
    from: Option<(Version, bool)>,
    to: Option<(Version, bool)>,
}

impl Interval {
    fn parse(s: &str) -> Result<Self, ErrorBody> {
        let t = s.trim();
        let bytes = t.as_bytes();
        if bytes.len() < 2 || !matches!(bytes[0], b'[' | b'(') || !matches!(bytes[bytes.len() - 1], b']' | b')') {
            return Err(ErrorBody::plain("bad_request", format!("invalid version range `{s}`")));
        }
        let Some((lo, hi)) = t[1..t.len() - 1].split_once(',') else {
            return Err(ErrorBody::plain("bad_request", format!("invalid version range `{s}`")));
        };
        let bound = |v: &str, inclusive: bool| {
            let v = v.trim();
            (!v.is_empty()).then(|| (Version::new(v), inclusive))
        };
        Ok(Self { from: bound(lo, bytes[0] == b'['), to: bound(hi, bytes[bytes.len() - 1] == b']') })
    }

    fn contains(&self, v: &Version) -> bool {
        let lo_ok = self.from.as_ref().is_none_or(|(f, inc)| if *inc { v >= f } else { v > f });
        let hi_ok = self.to.as_ref().is_none_or(|(t, inc)| if *inc { v <= t } else { v < t });
        lo_ok && hi_ok
    }
}

type FetchLog = Arc<Mutex<Vec<(String, Result<(), String>)>>>;

/// Records every URL fetched from a repository (omitting cache-local misses) for error `tried`
/// lists and `list_versions` status checks.
#[derive(Clone)]
struct Recording {
    underlying: FileCache,
    cache_roots: Arc<Vec<String>>,
    log: FetchLog,
}

impl Recording {
    fn new(underlying: FileCache) -> Self {
        let loc = underlying.location();
        let mut roots = Vec::new();
        for candidate in [Some(loc.to_path_buf()), std::path::absolute(loc).ok(), std::fs::canonicalize(loc).ok()]
            .into_iter()
            .flatten()
        {
            let s = candidate.to_string_lossy().into_owned();
            if !roots.contains(&s) {
                roots.push(s);
            }
        }
        Self { underlying, cache_roots: Arc::new(roots), log: Arc::new(Mutex::new(Vec::new())) }
    }

    fn entries(&self) -> Vec<(String, Result<(), String>)> {
        scpm_fs::lock(&self.log).clone()
    }

    fn record_result(&self, url: &str, res: &Result<String, String>) {
        let omit = matches!(res, Err(e) if local_miss(e, &self.cache_roots));
        if !omit {
            let outcome = res.as_ref().map(|_| ()).map_err(Clone::clone);
            scpm_fs::lock(&self.log).push((url.to_string(), outcome));
        }
    }
}

impl ArtifactFetch for Recording {
    fn fetch<'a>(&'a self, artifact: Artifact) -> BoxFuture<'a, Result<String, String>> {
        let url = artifact.url.clone();
        Box::pin(async move {
            let passes = self.underlying.fetch_passes();
            let mut last_err = None;
            for pass in 0..passes {
                match self.fetch_pass(pass, artifact.clone()).await {
                    Ok(text) => return Ok(text),
                    Err(err) => last_err = Some(err),
                }
            }
            Err(last_err.unwrap_or_else(|| format!("no cache policies configured for {url}")))
        })
    }

    fn fetch_passes(&self) -> usize {
        self.underlying.fetch_passes()
    }

    fn fetch_pass<'a>(&'a self, pass: usize, artifact: Artifact) -> BoxFuture<'a, Result<String, String>> {
        let url = artifact.url.clone();
        Box::pin(async move {
            let res = self.underlying.fetch_pass(pass, artifact).await;
            self.record_result(&url, &res);
            res
        })
    }
}

impl Cache for Recording {
    fn file<'a>(&'a self, artifact: &'a Artifact) -> BoxFuture<'a, Result<PathBuf, rustier::cache::ArtifactError>> {
        Cache::file(&self.underlying, artifact)
    }

    fn logger(&self) -> Option<&dyn rustier::CacheLogger> {
        Cache::logger(&self.underlying)
    }

    fn location(&self) -> Option<&Path> {
        Cache::location(&self.underlying)
    }
}

fn local_miss(error: &str, cache_roots: &[String]) -> bool {
    let e = error.trim();
    let under_cache = |path: &str| {
        let trimmed = path.trim();
        cache_roots.iter().any(|r| trimmed.starts_with(r))
    };
    e.starts_with("file in cache not found or too old")
        || e.strip_prefix("not found: ").is_some_and(under_cache)
        || e.strip_suffix(" not found").is_some_and(under_cache)
}

fn recording_status(error: &str) -> &'static str {
    let e = error.to_ascii_lowercase();
    if e.starts_with("not found") {
        "404"
    } else if e.starts_with("unauthorized") {
        "401"
    } else if e.starts_with("forbidden") {
        "403"
    } else if e.starts_with("file in cache not found or too old") {
        "offline"
    } else if e.contains("checksum") {
        "checksum"
    } else {
        "transport"
    }
}

fn checksums_from_text(error: &str) -> (String, String) {
    // `expected [<type>] <hex> …, got <hex>`: scan tokens cleanly.
    let hex_after = |needle: &str| -> Option<String> {
        let rest = error.split(needle).nth(1)?;
        for token in rest.split_whitespace() {
            let clean = token.trim_end_matches([',', ')']);
            if !clean.is_empty() && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(clean.to_string());
            }
        }
        None
    };
    match (hex_after("expected "), hex_after("got ")) {
        (Some(expected), Some(actual)) => {
            if expected.len() < actual.len() {
                (format!("{}{expected}", "0".repeat(actual.len() - expected.len())), actual)
            } else {
                (expected, actual)
            }
        }
        _ => (String::new(), String::new()),
    }
}

fn url_origin(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    match parsed.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

fn credentials_for(repos: &[Repo]) -> Result<Vec<rustier::cache::Credentials>, ResolverError> {
    let shared = repo::shared_credentials(repos, &|var| std::env::var(var).ok(), &mut Vec::new())
        .map_err(|e| ResolverError::Setup(e.to_string()))?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut creds = Vec::new();
    for (r, auth_opt) in repos.iter().zip(shared) {
        let Some(auth) = auth_opt else { continue };
        let Some(origin) = url_origin(r.fetch_url()) else { continue };
        if !seen.insert(origin.clone()) {
            continue;
        }
        let dc = DirectCredentials::new(origin, auth.user(), auth.password())
            .with_optional(true)
            .with_match_host(true)
            .with_https_only(false)
            .with_pass_on_redirect(false);
        creds.push(dc.into());
    }
    Ok(creds)
}

fn proxy_config(machine: &Machine) -> ProxyConfig {
    let Some(p) = machine.proxy.clone() else {
        return ProxyConfig::Disabled;
    };
    let unusable = ProxyServer { host: crate::machine::UNUSABLE_PROXY_HOST.into(), port: 80 };
    ProxyConfig::custom(move |url| match p.route(url) {
        Ok(server) => server.map(ProxyServer::url),
        Err(_) => Some(unusable.url()),
    })
}

fn pem_bundle() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let from_env = std::env::var_os("SSL_CERT_FILE").map(PathBuf::from).filter(|p| p.is_file());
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

fn tls_config() -> TlsConfig {
    if let Some(path) = pem_bundle()
        && let Ok(bytes) = std::fs::read(&path)
        && !bytes.is_empty()
    {
        return TlsConfig::only_pem(bytes);
    }
    TlsConfig::PlatformDefault
}

fn build_file_cache(spec: &CacheSpec<'_>, throttle: &Arc<HostThrottle>) -> Result<FileCache, ResolverError> {
    let policies = if spec.offline {
        vec![CachePolicy::LocalOnly]
    } else if spec.refresh {
        vec![CachePolicy::UpdateChanging]
    } else {
        vec![CachePolicy::LocalUpdateChanging, CachePolicy::FetchMissing]
    };
    let ttl = if spec.refresh { None } else { Some(Ttl::Finite(Duration::from_secs(spec.ttl.unwrap_or(24 * 3600)))) };
    let creds = credentials_for(spec.repositories)?;
    Ok(FileCache::with_location(spec.cache_dir)
        .with_cache_policies(policies)
        .with_checksums(vec![Some("SHA-1".to_string()), None])
        .with_credentials(creds)
        .with_ttl(ttl)
        .with_local_artifacts_should_be_cached(false)
        .with_follow_http_to_https_redirections(true)
        .with_follow_https_to_http_redirections(false)
        .with_max_redirections(Some(20))
        .with_retry(5)
        .with_retry_backoff_initial_delay(Duration::from_millis(10))
        .with_http_retry_backoff_initial_delay(Duration::from_secs(1))
        .with_connect_timeout(Some(Duration::from_secs(30)))
        .with_read_timeout(Some(Duration::from_secs(60)))
        .with_proxy_config(proxy_config(spec.machine))
        .with_tls_config(tls_config())
        .with_user_agent(repo::user_agent())
        .with_host_throttle(Arc::clone(throttle))
        .with_max_throttle_wait(Some(Duration::from_secs(60)))
        .with_reject_non_authoritative_responses(false)
        .with_concurrent_downloads(48))
}

fn build_roots(req: &ResolveRequest) -> Vec<RootSpec> {
    let parse_root = |dep: &str, transitive: bool| {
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
        RootSpec {
            module: format!("{}:{}", coord.first().unwrap_or(&""), coord.get(1).unwrap_or(&"")),
            version: coord.get(2).unwrap_or(&"").to_string(),
            classifier,
            artifact_type,
            exclusions,
            transitive,
        }
    };
    req.dependencies
        .iter()
        .map(|d| parse_root(d, true))
        .chain(req.intransitive.iter().map(|d| parse_root(d, false)))
        .collect()
}

fn module_parts(s: &str) -> Result<(&str, &str), ErrorBody> {
    match s.split(':').collect::<Vec<_>>()[..] {
        [o, n] if !o.is_empty() && !n.is_empty() => Ok((o, n)),
        _ => Err(ErrorBody::plain("bad_request", format!("expected org:name, got `{s}`"))),
    }
}

fn coordinate_parts(s: &str) -> Result<(&str, &str, &str), ErrorBody> {
    match s.split(':').collect::<Vec<_>>()[..] {
        [o, n, v] if !o.is_empty() && !n.is_empty() && !v.is_empty() => Ok((o, n, v)),
        _ => Err(ErrorBody::plain("bad_request", format!("expected org:name:version, got `{s}`"))),
    }
}

fn core_module(org: &str, name: &str) -> Module {
    Module::new(Organization::new(org), ModuleName::new(name))
}

fn to_core_dependency(root: &RootSpec) -> Result<Dependency, ErrorBody> {
    let (o, n) = module_parts(&root.module)?;
    let mut dep =
        Dependency::new(core_module(o, n), VersionConstraint::new(&root.version)).with_transitive(root.transitive);
    if let Some(c) = &root.classifier {
        dep.publication.classifier = Classifier::new(c);
    }
    if let Some(t) = &root.artifact_type {
        dep.publication.ty = Type::new(t);
    }
    if !root.exclusions.is_empty() {
        let mut excls = BTreeSet::new();
        for excl in &root.exclusions {
            let (eo, en) = module_parts(excl)?;
            excls.insert((Organization::new(eo), ModuleName::new(en)));
        }
        dep = dep.with_exclusions(MinimizedExclusions::from_exclusions(excls));
    }
    Ok(dep)
}

fn build_resolve<C: Cache + Clone + 'static>(
    cache: C,
    routed: &[Routed],
    req: &RequestSpec,
    system: &str,
) -> Result<Resolve<C>, ErrorBody> {
    let os = os_info(system)?;
    let mut forced = HashMap::new();
    for f in &req.forced {
        let (o, n, v) = coordinate_parts(f)?;
        forced.insert(core_module(o, n), VersionConstraint::new(v));
    }
    let params =
        ResolutionParams::new().with_os_info(os).with_jdk_version(Version::new(&req.jdk)).with_force_versions(forced);

    let deps = req.roots.iter().map(to_core_dependency).collect::<Result<Vec<_>, _>>()?;
    let mut boms = Vec::with_capacity(req.boms.len());
    for b in &req.boms {
        let (o, n, v) = coordinate_parts(b)?;
        boms.push(
            BomDependency::new(core_module(o, n), VersionConstraint::new(v))
                .with_config(Configuration::empty())
                .with_force_override_versions(false),
        );
    }
    let repos: Vec<Arc<dyn rustier::Repository>> =
        routed.iter().map(|r| Arc::new(r.clone()) as Arc<dyn rustier::Repository>).collect();
    Ok(Resolve::with_cache(cache)
        .with_dependencies(deps)
        .with_repositories(repos)
        .no_mirrors()
        .with_resolution_params(params)
        .add_boms(boms))
}

fn under_url(url: &str, root: &str) -> bool {
    let prefix = format!("{}/", normalized(root));
    url.starts_with(&prefix)
}

fn repository_of(specs: &[Repo], url: &str, group: &str) -> String {
    let matching: Vec<&Repo> = specs.iter().filter(|s| under_url(url, s.fetch_url())).collect();
    let longest = matching.iter().map(|s| normalized(s.fetch_url()).len()).max().unwrap_or(0);
    let candidates: Vec<&Repo> = matching.into_iter().filter(|s| normalized(s.fetch_url()).len() == longest).collect();
    let allowed: HashSet<&str> = repo::allowed_repos(specs, group).into_iter().map(|r| r.id.as_str()).collect();
    candidates
        .iter()
        .find(|s| allowed.contains(s.id.as_str()))
        .or_else(|| candidates.first())
        .map(|s| s.id.clone())
        .unwrap_or_default()
}

fn coordinates_of(specs: &[Repo], url: &str) -> Option<(String, String)> {
    specs.iter().find(|s| under_url(url, s.fetch_url())).and_then(|s| {
        let rel = url.strip_prefix(&format!("{}/", normalized(s.fetch_url())))?;
        let rev: Vec<&str> = rel.split('/').rev().collect();
        match rev.as_slice() {
            [_, version, name, group @ ..] if !group.is_empty() => {
                let mut grp: Vec<&str> = group.to_vec();
                grp.reverse();
                Some((format!("{}:{name}", grp.join(".")), (*version).to_string()))
            }
            _ => None,
        }
    })
}

fn extension_of(file: &Path) -> String {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext.to_string(),
        _ => "jar".to_string(),
    }
}

fn parse_version_scheme(s: &str) -> Option<VersionCompatibility> {
    let normalized = s.trim().to_ascii_lowercase();
    VersionCompatibility::parse(&normalized).ok().flatten()
}

fn version_scheme_of(
    res: &Resolution,
    module: &Module,
    selected: &Version,
    requested_opt: Option<&VersionConstraint>,
) -> Option<String> {
    let prop_from = |proj: &Project| -> Option<String> {
        proj.properties
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case("info.versionScheme") && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_ascii_lowercase())
    };
    let selected_proj = res.project_cache.iter().find_map(|((m, vc), (_, proj))| {
        (m == module && (vc.preferred() == Some(selected) || proj.actual_version_or_version() == selected))
            .then_some(proj)
    });
    let requested_proj = requested_opt.and_then(|rvc| {
        res.project_cache.iter().find_map(|((m, vc), (_, proj))| (m == module && vc == rvc).then_some(proj))
    });
    selected_proj.and_then(prop_from).or_else(|| requested_proj.and_then(prop_from))
}

fn evictions_of(res: &Resolution) -> Vec<EvictionInfo> {
    let retained = res.retained_versions();
    let mut requests: Vec<(Option<String>, Module, VersionConstraint)> = Vec::new();
    for d in &res.root_dependencies {
        requests.push((None, d.module.clone(), d.version_constraint.clone()));
    }
    let mut seen: HashSet<(String, String, MinimizedExclusions, bool)> = HashSet::new();
    let mut stack: Vec<DependencyTreeNode> = DependencyTreeNode::roots(res, false);
    stack.reverse();
    while let Some(t) = stack.pop() {
        let m = t.dependency.module.repr();
        let v = t.retained_version.as_str().to_string();
        if seen.insert((m.clone(), v.clone(), t.dependency.minimized_exclusions.clone(), t.dependency.transitive)) {
            let children = t.children(res, false);
            for c in &children {
                requests.push((
                    Some(format!("{m}:{v}")),
                    c.dependency.module.clone(),
                    c.dependency.version_constraint.clone(),
                ));
            }
            for c in children.into_iter().rev() {
                stack.push(c);
            }
        }
    }

    let mut out = Vec::new();
    let mut uniq = HashSet::new();
    for (from_opt, to_mod, req_vc) in requests {
        let Some(selected) = retained.get(&to_mod) else { continue };
        let exact_match = req_vc.preferred() == Some(selected);
        let interval_match = *req_vc.interval() != VersionInterval::zero() && req_vc.interval().contains(selected);
        if exact_match || interval_match || req_vc.as_str() == selected.as_str() {
            continue;
        }
        let module = to_mod.repr();
        let requested = req_vc.as_str().to_string();
        let selected_str = selected.as_str().to_string();
        if !uniq.insert((module.clone(), from_opt.clone(), requested.clone(), selected_str.clone())) {
            continue;
        }
        let version_scheme = version_scheme_of(res, &to_mod, selected, Some(&req_vc));
        let forced = res.force_versions.contains_key(&to_mod);
        let compatible = version_scheme
            .as_deref()
            .and_then(parse_version_scheme)
            .is_none_or(|compat| compat.is_compatible(&requested, &selected_str));
        out.push(EvictionInfo {
            module,
            from: from_opt,
            requested,
            selected: selected_str,
            version_scheme,
            compatible,
            forced,
        });
    }
    out.sort_by(|a, b| {
        (&a.module, a.from.as_deref().unwrap_or(""), &a.requested, &a.selected).cmp(&(
            &b.module,
            b.from.as_deref().unwrap_or(""),
            &b.requested,
            &b.selected,
        ))
    });
    out
}

fn map_error(e: &CoursierError, specs: &[Repo], recording: &Recording, offline: bool) -> ErrorBody {
    let entries = recording.entries();
    let repo_of =
        |url: &str| specs.iter().find(|s| under_url(url, s.fetch_url())).map(|s| s.id.clone()).unwrap_or_default();
    let pom_url = |module: &Module, vc: &VersionConstraint| -> Option<String> {
        let org = module.organization.as_str();
        let name = module.name.as_str();
        let version = vc.as_str();
        repo::allowed_repos(specs, org).first().map(|s| {
            format!("{}/{}/{name}/{version}/{name}-{version}.pom", normalized(s.fetch_url()), org.replace('.', "/"))
        })
    };
    let tried_for = |module: &Module| -> Vec<Tried> {
        let path = format!("/{}/{}/", module.organization.as_str().replace('.', "/"), module.name.as_str());
        entries
            .iter()
            .filter(|(url, _)| url.contains(&path))
            .map(|(url, outcome)| Tried {
                repository: repo_of(url),
                url: url.clone(),
                status: match outcome {
                    Ok(()) => "200",
                    Err(err) => recording_status(err),
                },
            })
            .collect()
    };

    match e {
        CoursierError::Resolution(r) => {
            let flat = r.flatten();
            let failures: Vec<_> = flat
                .iter()
                .filter_map(|err| match err {
                    ResolutionError::CantDownloadModule {
                        module, version_constraint, per_repository_errors, ..
                    } => Some((module.as_ref(), version_constraint.as_ref(), per_repository_errors, tried_for(module))),
                    _ => None,
                })
                .collect();
            let refused = failures
                .iter()
                .find_map(|(_, _, _, ts)| ts.iter().find(|t| t.status == "401" || t.status == "403").cloned());
            let checksum =
                failures.iter().find_map(|(_, _, _, ts)| ts.iter().find(|t| t.status == "checksum").cloned());
            let transport =
                failures.iter().find_map(|(_, _, _, ts)| ts.iter().find(|t| t.status == "transport").cloned());
            if let Some(t) = refused {
                return ErrorBody::plain(
                    "unauthorized",
                    format!("repository `{}` refused {} (HTTP {})", t.repository, t.url, t.status),
                );
            }
            if let Some(t) = checksum {
                let text = entries
                    .iter()
                    .find_map(|(u, res)| {
                        res.as_ref().err().filter(|err| u == &t.url && recording_status(err) == "checksum")
                    })
                    .cloned()
                    .unwrap_or_default();
                return ErrorBody::plain("checksum", format!("{}: a served checksum didn't match ({text})", t.url));
            }
            if let Some(t) = transport
                && let Some((_, _, per_repo_errs, _)) = failures.first()
            {
                return ErrorBody::plain("transport", format!("cannot reach {}: {}", t.url, per_repo_errs.join("; ")));
            }
            if let Some((module, vc, _, attempts)) = failures.first() {
                if offline {
                    let missing = attempts
                        .first()
                        .map(|t| t.url.clone())
                        .or_else(|| pom_url(module, vc))
                        .unwrap_or_else(|| module.repr());
                    return ErrorBody::plain(
                        "offline_miss",
                        format!("{}:{}: not cached ({missing})", module.repr(), vc.as_str()),
                    );
                }
                return ErrorBody { code: "not_found", message: r.to_string(), tried: attempts.clone() };
            }
            ErrorBody::plain("internal", r.to_string())
        }
        CoursierError::Fetch(FetchError::DownloadingArtifacts { errors }) => {
            if let Some((art, err)) = errors.first() {
                let (module, version) =
                    coordinates_of(specs, &art.url).unwrap_or_else(|| (art.url.clone(), String::new()));
                let desc = err.describe();
                match err {
                    rustier::cache::ArtifactError::Unauthorized { .. }
                    | rustier::cache::ArtifactError::Forbidden { .. } => ErrorBody::plain("unauthorized", desc),
                    rustier::cache::ArtifactError::NotFound { .. } if offline => ErrorBody::plain("offline_miss", desc),
                    rustier::cache::ArtifactError::NotFound { .. } => ErrorBody {
                        code: "not_found",
                        message: format!("Error downloading {module}:{version}: {desc}"),
                        tried: vec![Tried { repository: repo_of(&art.url), url: art.url.clone(), status: "404" }],
                    },
                    rustier::cache::ArtifactError::WrongChecksum { .. }
                    | rustier::cache::ArtifactError::UnexpectedChecksum { .. }
                    | rustier::cache::ArtifactError::ChecksumErrors { .. }
                    | rustier::cache::ArtifactError::ChecksumNotFound { .. }
                    | rustier::cache::ArtifactError::ChecksumFormatError { .. } => ErrorBody::plain("checksum", desc),
                    rustier::cache::ArtifactError::FileTooOldOrNotFound { .. } => {
                        ErrorBody::plain("offline_miss", desc)
                    }
                    _ => ErrorBody::plain("transport", desc),
                }
            } else {
                ErrorBody::plain("internal", e.to_string())
            }
        }
        other => ErrorBody::plain("internal", other.to_string()),
    }
}

async fn resolve_system(
    specs: &[Repo],
    routed: &[Routed],
    cache: &FileCache,
    req: &RequestSpec,
    system: &str,
    offline: bool,
) -> Result<(Vec<Entry>, Vec<EvictionInfo>), ErrorBody> {
    let recording = Recording::new(cache.clone());

    struct NativeRule {
        org: String,
        name: String,
        range: Option<Interval>,
        classifier: Option<String>,
    }

    let mut native_rules: Vec<NativeRule> = Vec::new();
    for n in &req.natives {
        let (o, a) = module_parts(&n.module)?;
        let interval = n.versions.as_deref().map(Interval::parse).transpose()?;
        native_rules.push(NativeRule {
            org: o.to_string(),
            name: a.to_string(),
            range: interval,
            classifier: n.natives.get(system).cloned(),
        });
    }
    let native_of: Arc<Mutex<HashMap<String, (String, String)>>> = Arc::new(Mutex::new(HashMap::new()));
    let native_of_hook = Arc::clone(&native_of);

    let natives_hook = move |items: &[(Dependency, rustier::Publication, Artifact)]| -> Vec<Artifact> {
        let mut out = Vec::new();
        for (dep, pub0, art) in items {
            if !pub0.classifier.as_str().is_empty() || !art.url.ends_with(".jar") {
                continue;
            }
            let org = dep.module.organization.as_str();
            let name = dep.module.name.as_str();
            let dep_ver = Version::new(dep.version_constraint.as_str());
            let matched = native_rules.iter().find_map(|rule| {
                (rule.org == org && rule.name == name && rule.range.as_ref().is_none_or(|r| r.contains(&dep_ver)))
                    .then_some(rule.classifier.as_deref())
                    .flatten()
            });
            if let Some(classifier) = matched {
                let stem = art.url.strip_suffix(".jar").expect("ends with .jar");
                let native_url = format!("{stem}-{classifier}.jar");
                scpm_fs::lock(&native_of_hook).insert(native_url.clone(), (art.url.clone(), classifier.to_string()));
                let checksum_urls: BTreeMap<String, String> = art
                    .checksum_urls
                    .iter()
                    .filter_map(|(k, v)| v.strip_prefix(&art.url).map(|suf| (k.clone(), format!("{native_url}{suf}"))))
                    .collect();
                let mut native_art = art.clone();
                native_art.url = native_url;
                native_art.checksum_urls = checksum_urls;
                native_art.extra.clear();
                native_art.optional = true;
                out.push(native_art);
            }
        }
        out
    };

    let resolve = build_resolve(recording.clone(), routed, req, system)?;
    let types_opt =
        (!req.artifact_types.is_empty()).then(|| req.artifact_types.iter().map(Type::new).collect::<BTreeSet<_>>());
    let artifacts = Artifacts::with_cache(cache.clone())
        .with_artifact_types(types_opt)
        .with_classpath_order(true)
        .add_extra_artifacts(natives_hook);

    let fetch_result = Fetch::from_parts(resolve, artifacts)
        .run_result()
        .await
        .map_err(|e| map_error(&e, specs, &recording, offline))?;

    let mut main = Vec::new();
    for (dep, pub0, art, file_opt) in fetch_result.full_detailed_artifacts() {
        let Some(file) = file_opt else { continue };
        let abs_file = std::path::absolute(file).unwrap_or_else(|_| file.clone());
        let cls = pub0.classifier.as_str();
        let classifier = (!cls.is_empty()).then(|| cls.to_string());
        let group = dep.module.organization.as_str();
        main.push(Entry {
            group: group.to_string(),
            artifact: dep.module.name.as_str().to_string(),
            version: dep.version_constraint.as_str().to_string(),
            classifier,
            extension: extension_of(&abs_file),
            url: art.url.clone(),
            file: abs_file.clone(),
            repository: repository_of(specs, &art.url, group),
            systems: None,
        });
    }

    for root in &req.roots {
        let (o, n) = module_parts(&root.module)?;
        let kind = root.artifact_type.as_deref().filter(|k| !matches!(*k, "jar" | "bundle" | "pom"));
        if root.classifier.is_some() || kind.is_some() {
            let want = root.classifier.as_deref().unwrap_or(if root.artifact_type.as_deref() == Some("test-jar") {
                "tests"
            } else {
                ""
            });
            let found =
                main.iter().any(|e| e.group == o && e.artifact == n && e.classifier.as_deref().unwrap_or("") == want);
            if !found {
                return Err(ErrorBody::plain(
                    "no_artifact",
                    format!("{}:{} resolved to no file for classifier `{want}`", root.module, root.version),
                ));
            }
        }
    }

    let native_map = scpm_fs::lock(&native_of).clone();
    let mut extras: Vec<(String, PathBuf)> = fetch_result
        .full_extra_artifacts()
        .iter()
        .filter_map(|(art, file_opt)| {
            let file = file_opt.as_ref()?;
            native_map
                .contains_key(&art.url)
                .then(|| (art.url.clone(), std::path::absolute(file).unwrap_or_else(|_| file.clone())))
        })
        .collect();
    extras.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut entries = Vec::with_capacity(main.len() + extras.len());
    for e in main {
        let parent_url = e.url.clone();
        let parent_base = e.clone();
        entries.push(e);
        for (native_url, file) in &extras {
            if let Some((parent, cls)) = native_map.get(native_url)
                && parent == &parent_url
            {
                entries.push(Entry {
                    classifier: Some(cls.clone()),
                    extension: extension_of(file),
                    url: native_url.clone(),
                    file: file.clone(),
                    systems: None,
                    ..parent_base.clone()
                });
            }
        }
    }

    let evictions = evictions_of(&fetch_result.resolution);
    Ok((entries, evictions))
}

async fn resolve_request(
    specs: Arc<[Repo]>,
    routed: Arc<[Routed]>,
    cache: FileCache,
    req: Arc<RequestSpec>,
    offline: bool,
) -> RequestResult {
    let mut systems = req.systems.clone();
    systems.sort();
    systems.dedup();
    if systems.is_empty() {
        return RequestResult {
            classpath: None,
            by_system: None,
            evictions: Vec::new(),
            error: Some(ErrorBody::plain("bad_request", format!("{}: no systems", req.label))),
        };
    }

    let handles = systems.into_iter().map(|s| {
        let specs = Arc::clone(&specs);
        let routed = Arc::clone(&routed);
        let cache = cache.clone();
        let req = Arc::clone(&req);
        let sys_name = s.clone();
        async move {
            match tokio::spawn(async move {
                let outcome = resolve_system(&specs, &routed, &cache, &req, &s, offline).await;
                (s, outcome)
            })
            .await
            {
                Ok(pair) => pair,
                Err(e) => (sys_name, Err(ErrorBody::plain("internal", format!("resolver task failed: {e}")))),
            }
        }
    });
    let results = join_all(handles).await;

    let mut classpaths = BTreeMap::new();
    let mut evictions: Vec<EvictionInfo> = Vec::new();
    let mut seen_evictions = HashSet::new();
    for (system, res) in results {
        match res {
            Ok((entries, evs)) => {
                classpaths.insert(system, entries);
                for ev in evs {
                    if seen_evictions.insert((
                        ev.module.clone(),
                        ev.from.clone(),
                        ev.requested.clone(),
                        ev.selected.clone(),
                    )) {
                        evictions.push(ev);
                    }
                }
            }
            Err(err) => {
                return RequestResult { classpath: None, by_system: None, evictions: Vec::new(), error: Some(err) };
            }
        }
    }
    evictions.sort_by(|a, b| {
        (&a.module, a.from.as_deref().unwrap_or(""), &a.requested, &a.selected).cmp(&(
            &b.module,
            b.from.as_deref().unwrap_or(""),
            &b.requested,
            &b.selected,
        ))
    });

    match merge::merge(classpaths) {
        Ok(list) => RequestResult { classpath: Some(list), by_system: None, evictions, error: None },
        Err(by) => RequestResult { classpath: None, by_system: Some(by), evictions, error: None },
    }
}

pub(crate) async fn resolve_raw(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    requests: &[&ResolveRequest],
    systems: &[String],
    jdk: &str,
) -> Result<Vec<RequestResult>, ResolverError> {
    let cache = build_file_cache(spec, throttle)?;
    let specs: Arc<[Repo]> = Arc::from(spec.repositories.to_vec());
    let routed: Arc<[Routed]> = Arc::from(routed_repos(spec.repositories));
    let req_specs: Vec<Arc<RequestSpec>> = requests
        .iter()
        .enumerate()
        .map(|(i, r)| {
            Arc::new(RequestSpec {
                label: format!("request {i}"),
                systems: systems.to_vec(),
                jdk: r.jdk_version.as_deref().unwrap_or(jdk).to_string(),
                natives: r.natives.clone(),
                roots: build_roots(r),
                boms: r.boms.clone(),
                forced: r.forced.clone(),
                artifact_types: super::artifact_types(r),
            })
        })
        .collect();

    let handles = req_specs.into_iter().map(|r| {
        let specs = Arc::clone(&specs);
        let routed = Arc::clone(&routed);
        let cache = cache.clone();
        async move {
            match tokio::spawn(resolve_request(specs, routed, cache, r, spec.offline)).await {
                Ok(res) => res,
                Err(e) => RequestResult {
                    classpath: None,
                    by_system: None,
                    evictions: Vec::new(),
                    error: Some(ErrorBody::plain("internal", format!("resolver request task failed: {e}"))),
                },
            }
        }
    });
    Ok(join_all(handles).await)
}

pub(crate) async fn list_versions(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    module: &str,
) -> Result<Vec<String>, ResolverError> {
    let (org, name) = module_parts(module).map_err(|e| ResolverError::Setup(e.message))?;
    let mod_ = core_module(org, name);
    let routed = routed_repos(spec.repositories);
    let recording = Recording::new(build_file_cache(spec, throttle)?);
    let repo_arcs: Vec<Arc<dyn rustier::Repository>> =
        routed.iter().map(|r| Arc::new(r.clone()) as Arc<dyn rustier::Repository>).collect();
    let result = Versions::with_cache(recording.clone())
        .with_module(mod_.clone())
        .with_repositories(repo_arcs)
        .no_mirrors()
        .result()
        .await
        .map_err(|e| ResolverError::Failed(e.to_string()))?;

    let allowed = repo::allowed_repos(spec.repositories, org);
    let entries = recording.entries();
    let mut merged: Vec<String> = Vec::new();
    let mut seen_versions: HashSet<String> = HashSet::new();

    for (r, (_, outcome)) in routed.iter().zip(result.results) {
        if !r.allows_module(&mod_) {
            continue;
        }
        let id = allowed.iter().find(|a| r.sharing.contains(&a.id)).map(|a| a.id.as_str()).unwrap_or(&r.id);
        let metadata_url = format!("{}/{}/{name}/maven-metadata.xml", normalized(&r.url), org.replace('.', "/"));
        for (url, res) in &entries {
            if url != &metadata_url {
                continue;
            }
            if let Err(err) = res {
                match recording_status(err) {
                    s @ ("401" | "403") => {
                        return Err(ResolverError::Failed(format!(
                            "repository `{id}` refused {url} (HTTP {s}): {err}"
                        )));
                    }
                    "checksum" => {
                        let (expected, actual) = checksums_from_text(err);
                        return Err(ResolverError::Failed(format!(
                            "repository `{id}` checksum mismatch on {url} (expected {expected}, got {actual}): {err}"
                        )));
                    }
                    "transport" => {
                        return Err(ResolverError::Failed(format!("repository `{id}` cannot reach {url}: {err}")));
                    }
                    _ => {}
                }
            }
        }
        let metadata_served = entries.iter().any(|(u, res)| u == &metadata_url && res.is_ok());
        if let Err(err) = &outcome
            && metadata_served
        {
            return Err(ResolverError::Failed(format!(
                "repository `{id}` served {metadata_url}, which gave no versions: {err}"
            )));
        }
        if let Ok(versions) = outcome {
            for v in versions.available {
                let s = v.as_str().to_string();
                if seen_versions.insert(s.clone()) {
                    merged.push(s);
                }
            }
        }
    }

    merged.sort_by_key(|v| Version::new(v.as_str()));
    Ok(merged)
}

pub(crate) async fn graph(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    req: &ResolveRequest,
    system: &str,
    jdk: &str,
) -> Result<DependencyGraph, ResolverError> {
    let recording = Recording::new(build_file_cache(spec, throttle)?);
    let routed = routed_repos(spec.repositories);
    let req_spec = RequestSpec {
        label: "why".to_string(),
        systems: vec![system.to_string()],
        jdk: req.jdk_version.as_deref().unwrap_or(jdk).to_string(),
        natives: Vec::new(),
        roots: build_roots(req),
        boms: req.boms.clone(),
        forced: req.forced.clone(),
        artifact_types: Vec::new(),
    };
    let resolve =
        build_resolve(recording.clone(), &routed, &req_spec, system).map_err(|e| ResolverError::Setup(e.message))?;
    let resolution = resolve.run().await.map_err(|e| {
        let ce = CoursierError::from(e);
        ResolverError::Failed(map_error(&ce, spec.repositories, &recording, spec.offline).describe())
    })?;

    let mut nodes: IndexMap<String, String> = IndexMap::new();
    let mut edges: IndexSet<(String, String, String)> = IndexSet::new();
    let mut seen: HashSet<(String, String, MinimizedExclusions, bool)> = HashSet::new();

    fn visit(
        res: &Resolution,
        t: &DependencyTreeNode,
        nodes: &mut IndexMap<String, String>,
        edges: &mut IndexSet<(String, String, String)>,
        seen: &mut HashSet<(String, String, MinimizedExclusions, bool)>,
    ) {
        let m = t.dependency.module.repr();
        let version = t.retained_version.as_str().to_string();
        nodes.entry(m.clone()).or_insert_with(|| version.clone());
        if seen.insert((m.clone(), version, t.dependency.minimized_exclusions.clone(), t.dependency.transitive)) {
            for c in t.children(res, false) {
                edges.insert((
                    m.clone(),
                    c.dependency.module.repr(),
                    c.dependency.version_constraint.as_str().to_string(),
                ));
                visit(res, &c, nodes, edges, seen);
            }
        }
    }

    for root in DependencyTreeNode::roots(&resolution, false) {
        visit(&resolution, &root, &mut nodes, &mut edges, &mut seen);
    }

    let mut roots: Vec<String> = Vec::new();
    for r in &req_spec.roots {
        if !roots.contains(&r.module) {
            roots.push(r.module.clone());
        }
    }
    let graph_nodes = nodes
        .into_iter()
        .map(|(m, v)| {
            let (o, n) = module_parts(&m).expect("valid module key");
            let scheme = version_scheme_of(&resolution, &core_module(o, n), &Version::new(&v), None);
            GraphNode { module: m, version: v, version_scheme: scheme }
        })
        .collect();
    let graph_edges = edges.into_iter().map(|(from, to, requested)| GraphEdge { from, to, requested }).collect();
    Ok(DependencyGraph { roots, nodes: graph_nodes, edges: graph_edges })
}

pub(crate) async fn sources(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    modules: &[String],
    system: &str,
    jdk: &str,
) -> Result<SourcesFetch, ResolverError> {
    let requests: Vec<ResolveRequest> = modules
        .iter()
        .map(|m| ResolveRequest { intransitive: vec![format!("{m},classifier=sources")], ..Default::default() })
        .collect();
    let refs: Vec<&ResolveRequest> = requests.iter().collect();
    let results = resolve_raw(spec, throttle, &refs, &[system.to_string()], jdk).await?;
    let mut out = SourcesFetch::default();
    for (module, result) in modules.iter().zip(results) {
        if let Some(e) = &result.error {
            if !matches!(e.code, "not_found" | "no_artifact") {
                out.failed.insert(module.clone(), e.describe());
            }
            continue;
        }
        let want = format!("{module}:sources");
        match result.into_resolution() {
            Ok((resolution, _)) => match resolution.artifacts().into_iter().find(|a| a.key == want) {
                Some(a) => {
                    out.found.insert(module.clone(), a.file.clone());
                }
                None => {
                    out.failed.insert(module.clone(), format!("the resolver's answer had no {want}"));
                }
            },
            Err(e) => {
                out.failed.insert(module.clone(), e);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_intervals_parse_and_match() {
        let r = Interval::parse("[4.1.0,4.2.0)").unwrap();
        assert!(r.contains(&Version::new("4.1.115.Final")));
        assert!(!r.contains(&Version::new("4.2.0.Final")) || Version::new("4.2.0.Final") < Version::new("4.2.0"));
        assert!(Interval::parse("[3.3.0,)").unwrap().contains(&Version::new("3.3.6")));
        assert!(!Interval::parse("[3.3.0,)").unwrap().contains(&Version::new("3.2.3")));
        assert!(Interval::parse("not-a-range").is_err());
        assert!(Interval::parse("[1.0]").is_err());
    }

    #[test]
    fn recording_helpers_extract_checksums_and_distinguish_local_misses() {
        assert_eq!(
            checksums_from_text("wrong checksum: /c/x.jar (expected SHA-1 abc12345 in /c/x.jar.sha1, got def45678)"),
            ("abc12345".into(), "def45678".into())
        );
        // Printed without leading zeros in some messages: pad back to actual digest length.
        assert_eq!(
            checksums_from_text("wrong checksum: /c/x.pom (expected SHA-1 0 in /c/x.pom.sha1, got 38a07600)"),
            ("00000000".into(), "38a07600".into())
        );
        assert_eq!(checksums_from_text("checksum not found: /c/x.jar"), (String::new(), String::new()));

        let roots = vec!["/cache".into()];
        assert!(local_miss("/cache/https/h/x.pom not found", &roots));
        assert!(local_miss("not found: /cache/https/h/x.pom", &roots));
        assert!(local_miss("file in cache not found or too old: /cache/x", &roots));
        assert!(!local_miss("not found: https://h/x.pom", &roots));
        assert!(!local_miss("unauthorized: https://h/x.pom (R)", &roots));
        // Wrong checksum naming a cache path is a repository response, not a local cache miss.
        assert!(!local_miss(
            "wrong checksum: /cache/https/h/x.pom (expected SHA-1 a in /cache/https/h/x.pom.sha1, got b)",
            &roots
        ));
        // Symlinked cache roots compare both original and canonicalized forms.
        let sym_roots = vec!["/tmp/link".into(), "/private/tmp/real".into()];
        assert!(local_miss("/tmp/link/https/h/x.pom not found", &sym_roots));

        assert_eq!(recording_status("not found: https://h/x.pom"), "404");
        assert_eq!(recording_status("unauthorized: https://h/x.pom"), "401");
        assert_eq!(recording_status("forbidden: https://h/x.pom"), "403");
        assert_eq!(recording_status("file in cache not found or too old: /cache/x"), "offline");
        assert_eq!(recording_status("wrong checksum: ..."), "checksum");
        assert_eq!(recording_status("connection reset by peer"), "transport");
    }
}
