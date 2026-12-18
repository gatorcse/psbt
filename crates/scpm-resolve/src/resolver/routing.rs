use super::ResolverError;
use crate::repo::{self, Repo};
use rustier::MavenRepository;
use rustier::routing::{Lookup, RepositoryRouting, Selection, SourceId};

pub(crate) fn routed_repos(repos: &[Repo]) -> Result<RepositoryRouting, ResolverError> {
    let catalog = RepositoryRouting::new(
        repos.iter().map(|r| (SourceId::new(r.id.as_str()), MavenRepository::new(r.fetch_url().trim_end_matches('/')))),
    )
    .map_err(|e| ResolverError::Setup(e.to_string()))?;
    let repos = repos.to_vec();
    Ok(catalog.with_selector(move |module, lookup| {
        // Keep the eligible source that actually provided the POM for its publications.
        if matches!(lookup, Lookup::Publication { .. }) {
            return Selection::all();
        }
        Selection::only(
            repo::allowed_repos(&repos, module.organization.as_str()).into_iter().map(|r| SourceId::new(r.id.as_str())),
        )
    }))
}
