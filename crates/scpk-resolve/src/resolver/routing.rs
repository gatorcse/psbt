use super::ResolverError;
use crate::repo::{self, Repo};
use rustier::MavenRepository;
use rustier::routing::{Lookup, RepositoryRouting, Selection, SourceId};

pub(crate) fn routed_repos(repos: &[Repo]) -> Result<RepositoryRouting, ResolverError> {
    routing(repos, true)
}

/// Resolution already selected the POM source. Replay has only a lock hint,
/// so publication requests must reapply the current group's eligibility.
pub(super) fn routing(repos: &[Repo], resolved: bool) -> Result<RepositoryRouting, ResolverError> {
    let catalog = RepositoryRouting::new(
        repos.iter().map(|r| (SourceId::new(r.id.as_str()), MavenRepository::new(r.fetch_url().trim_end_matches('/')))),
    )
    .map_err(|e| ResolverError::Setup(e.to_string()))?;
    let repos = repos.to_vec();
    Ok(catalog.with_selector(move |module, lookup| {
        // Keep the eligible source that actually provided the POM for its publications.
        if resolved && matches!(lookup, Lookup::Publication { .. }) {
            return Selection::all();
        }
        Selection::only(
            repo::allowed_repos(&repos, module.organization.as_str()).into_iter().map(|r| SourceId::new(r.id.as_str())),
        )
    }))
}
