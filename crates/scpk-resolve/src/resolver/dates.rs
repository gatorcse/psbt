//! Route only date checks to the original repository. Downloads and version
//! listings always use the normal resolver, including when two IDs share a URL.

use std::sync::Arc;
use std::time::SystemTime;

use rustier::cache::HostThrottle;
use rustier::core::{Dependency, Module, Resolution};
use rustier::routing::{SourceId, source_for};
use rustier::{FileCache, MavenRepository, PomLastModifiedError, Resolver, Version};

use super::ResolverError;
use super::engine::{CacheSpec, build_file_cache};
use super::routing::routed_repos;
use crate::repo::{Repo, allowed_repos};

type DateResult = Result<Option<SystemTime>, PomLastModifiedError>;

#[derive(Debug)]
pub(super) struct DateResolver {
    normal: Resolver,
    upstream: Option<Upstream>,
}

#[derive(Debug)]
struct Upstream {
    // Retain the full set for exclusive group rules. Only opted-in upstreams
    // contribute credentials to the separate HTTP client.
    routes: Vec<Repo>,
    cache: FileCache,
    resolver: Resolver,
}

impl DateResolver {
    pub(super) fn new(
        normal: Resolver,
        spec: &CacheSpec<'_>,
        throttle: &Arc<HostThrottle>,
    ) -> Result<Self, ResolverError> {
        let upstreams = spec.machine.date_upstreams(spec.repositories);
        let upstream = if upstreams.is_empty() {
            None
        } else {
            spec.machine.check_proxies(&upstreams).map_err(|e| ResolverError::Setup(e.to_string()))?;
            let cache = build_file_cache(&CacheSpec { repositories: &upstreams, ..*spec }, throttle)?;
            let resolver = Resolver::with_cache(cache.clone()).with_routing(routed_repos(&upstreams)?);
            Some(Upstream { routes: spec.repositories.to_vec(), cache, resolver })
        };
        Ok(Self { normal, upstream })
    }

    fn route(&self, module: &Module, source: &SourceId) -> Result<Option<(&Upstream, &Repo)>, PomLastModifiedError> {
        let Some(upstream) = &self.upstream else { return Ok(None) };
        let repo = allowed_repos(&upstream.routes, module.organization.as_str())
            .into_iter()
            .find(|repo| repo.id == source.as_str())
            .ok_or(PomLastModifiedError::UnavailableSource)?;
        Ok(repo.mirror.as_ref().and_then(|m| m.upstream_dates.as_ref()).map(|_| (upstream, repo)))
    }

    pub(super) async fn candidate(&self, module: Module, version: Version, source: SourceId) -> DateResult {
        let resolver = self.route(&module, &source)?.map_or(&self.normal, |(up, _)| &up.resolver);
        resolver.pom_last_modified(module, version).with_source(source).run().await
    }

    pub(super) async fn selected(&self, resolution: &Resolution, module: &Module) -> DateResult {
        if self.upstream.is_some() {
            let dep = resolution
                .dependencies()
                .iter()
                .find(|dep| &dep.module == module)
                .ok_or(PomLastModifiedError::NotSelected)?;
            let source = source_for(resolution, dep).ok_or(PomLastModifiedError::UnavailableSource)?;
            if let Some((upstream, repo)) = self.route(module, &source.id)? {
                return upstream.project_date(repo, resolution, dep).await;
            }
        }
        self.normal.selected_pom_last_modified(resolution, module).await
    }

    pub(super) async fn bom(&self, resolution: &Resolution, module: Module, version: Version) -> DateResult {
        // An explicit import is in the project cache even when it has no graph
        // node. A missing date must never borrow another repository's copy.
        let dep = Dependency::new(module.clone(), rustier::versions::VersionConstraint::new(version.as_str()));
        let source = source_for(resolution, &dep).ok_or(PomLastModifiedError::UnavailableSource)?;
        if let Some((upstream, repo)) = self.route(&module, &source.id)? {
            return upstream.project_date(repo, resolution, &dep).await;
        }
        self.normal.pom_last_modified(module, version).with_source(source.id.clone()).run().await
    }
}

impl Upstream {
    async fn project_date(&self, repo: &Repo, resolution: &Resolution, dep: &Dependency) -> DateResult {
        let (_, project) = resolution
            .project_cache()
            .get(&dep.module_version_constraint())
            .ok_or(PomLastModifiedError::NotSelected)?;
        // Use the same timestamped snapshot filename as the mirrored POM.
        let pom = MavenRepository::new(repo.url.trim_end_matches('/')).pom_artifact(
            &dep.module,
            project.actual_version_or_version(),
            project.snapshot_versioning.as_ref(),
        )?;
        match self.cache.http_last_modified(&pom).await {
            Ok(date) => Ok(date),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(PomLastModifiedError::Transfer {
                repository: SourceId::new(repo.id.as_str()),
                source: Box::new(error),
            }),
        }
    }
}
