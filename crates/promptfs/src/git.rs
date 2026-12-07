//! Reads out of a repository's object database: a fully-qualified ref to a commit, a path in
//! that commit to a blob. The same calls serve a bare clone on a server and a working tree in
//! CI, because neither touches a checkout (docs/phase-1.md task 7).

use std::path::Path;

use git2::{Commit, Repository};
use promptfs_core::SourceAt;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("{git_ref}: {message}")]
    Git { git_ref: String, message: String },
    #[error("{path} not found at {git_ref}")]
    PathNotFound { git_ref: String, path: String },
    #[error("{path} at {git_ref} is not valid UTF-8")]
    NotUtf8 { git_ref: String, path: String },
    #[error("cannot resolve {git_ref}: resolve_ref is not written yet (docs/phase-1.md task 7)")]
    NotImplemented { git_ref: String },
}

/// The commit `r` names: `heads/<branch>`, `tags/<tag>` — lightweight or annotated — or a full
/// SHA. `r` is the managed-repo contract's form, never a bare name and never `refs/…`.
pub fn resolve_ref<'r>(repo: &'r Repository, r: &str) -> Result<Commit<'r>, ServerError> {
    // TODO(human): task 7. The three traps are in docs/phase-1.md; the fixtures in
    // bundle/tests.rs (ignored until this lands) cover a branch, both tag kinds and a SHA.
    let _ = repo;
    Err(ServerError::NotImplemented {
        git_ref: r.to_string(),
    })
}

/// The file at `path` in `commit`, read from the object database, never from a checkout.
pub fn read_path(
    repo: &Repository,
    commit: &Commit<'_>,
    git_ref: &str,
    path: &str,
) -> Result<SourceAt, ServerError> {
    let git = |e: git2::Error| ServerError::Git {
        git_ref: git_ref.to_string(),
        message: e.message().to_string(),
    };
    let tree = commit.tree().map_err(git)?;
    let entry = tree
        .get_path(Path::new(path))
        .map_err(|_| ServerError::PathNotFound {
            git_ref: git_ref.to_string(),
            path: path.to_string(),
        })?;
    let blob = repo.find_blob(entry.id()).map_err(git)?;
    let source = String::from_utf8(blob.content().to_vec()).map_err(|_| ServerError::NotUtf8 {
        git_ref: git_ref.to_string(),
        path: path.to_string(),
    })?;
    Ok(SourceAt {
        commit: commit.id().to_string(),
        blob: blob.id().to_string(),
        source,
    })
}

/// The file at `path` in the commit `git_ref` resolves to.
pub fn read_at(repo: &Repository, git_ref: &str, path: &str) -> Result<SourceAt, ServerError> {
    let commit = resolve_ref(repo, git_ref)?;
    read_path(repo, &commit, git_ref, path)
}
