use std::sync::Arc;

use rustier::core::repository::{ArtifactFetch, ArtifactSource, ArtifactSourceRef, BoxFuture};
use rustier::core::{
    Artifact, Classifier, Dependency, MavenRepository, Module, Project, Publication, Repository,
    Versions as CoreVersions,
};
use rustier::versions::Version;

use crate::repo::{self, Repo};

/// A Maven repository wrapped with group routing (`exclusiveGroups` / `alsoServes`).
#[derive(Clone)]
pub(crate) struct Routed {
    pub underlying: MavenRepository,
    pub id: String,
    pub sharing: Vec<String>,
    pub url: String,
    allows: Arc<dyn Fn(&Module) -> bool + Send + Sync>,
}

impl std::fmt::Debug for Routed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Routed").field("id", &self.id).field("url", &self.url).field("sharing", &self.sharing).finish()
    }
}

impl Routed {
    pub fn allows_module(&self, module: &Module) -> bool {
        (self.allows)(module)
    }

    fn denied<T>(&self, module: &Module) -> Result<T, String> {
        Err(format!("{} is not routed to {}", module.repr(), self.id))
    }
}

impl ArtifactSource for Routed {
    fn repr(&self) -> String {
        self.underlying.repr()
    }

    fn artifacts(
        &self,
        dependency: &Dependency,
        project: &Project,
        override_classifiers: Option<&[Classifier]>,
    ) -> Vec<(Publication, Artifact)> {
        self.underlying.artifacts(dependency, project, override_classifiers)
    }
}

impl Repository for Routed {
    fn find<'a>(
        &'a self,
        module: &'a Module,
        version: &'a Version,
        fetch: &'a dyn ArtifactFetch,
    ) -> BoxFuture<'a, Result<(ArtifactSourceRef, Project), String>> {
        if self.allows_module(module) {
            self.underlying.find(module, version, fetch)
        } else {
            Box::pin(std::future::ready(self.denied(module)))
        }
    }

    fn fetch_versions<'a>(
        &'a self,
        module: &'a Module,
        fetch: &'a dyn ArtifactFetch,
    ) -> BoxFuture<'a, Result<(CoreVersions, String), String>> {
        if self.allows_module(module) {
            self.underlying.fetch_versions(module, fetch)
        } else {
            Box::pin(std::future::ready(self.denied(module)))
        }
    }
}

pub(crate) fn normalized(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// Repositories in declared order, one `Routed` per unique fetch URL, each allowed for a module
/// when any configured repository sharing that URL is allowed for its group.
pub(crate) fn routed_repos(repos: &[Repo]) -> Vec<Routed> {
    let mut by_url: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    let mut order = Vec::new();
    for r in repos {
        let url = normalized(r.fetch_url()).to_string();
        let entry = by_url.entry(url.clone()).or_insert_with(|| {
            order.push(url.clone());
            Vec::new()
        });
        entry.push(r.id.clone());
    }
    let repos_owned: Vec<Repo> = repos.to_vec();
    order
        .into_iter()
        .map(|url| {
            let sharing = by_url.remove(&url).unwrap_or_default();
            let id = sharing.first().cloned().unwrap_or_default();
            let check_ids = sharing.clone();
            let snapshot = repos_owned.clone();
            let allows: Arc<dyn Fn(&Module) -> bool + Send + Sync> = Arc::new(move |m: &Module| {
                repo::allowed_repos(&snapshot, m.organization.as_str()).iter().any(|r| check_ids.contains(&r.id))
            });
            Routed { underlying: MavenRepository::new(url.clone()), id, sharing, url, allows }
        })
        .collect()
}
