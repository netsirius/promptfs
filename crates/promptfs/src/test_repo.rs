//! Helpers for building bare fixture repositories in tests with `git2`.

use git2::{Oid, Repository, Signature, build::TreeUpdateBuilder};

pub(crate) fn signature() -> Signature<'static> {
    Signature::new(
        "PromptFS Fixture",
        "fixture@promptfs.test",
        &git2::Time::new(1_700_000_000, 0),
    )
    .unwrap()
}

/// Commits `files` on top of `refs/heads/main`, creating it on the first call.
pub(crate) fn commit(repo: &Repository, files: &[(&str, &str)]) -> Oid {
    let parent = repo
        .find_reference("refs/heads/main")
        .ok()
        .and_then(|r| r.peel_to_commit().ok());
    let base = match &parent {
        Some(commit) => commit.tree().unwrap(),
        None => repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap(),
    };
    let mut update = TreeUpdateBuilder::new();
    for (path, content) in files {
        update.upsert(
            *path,
            repo.blob(content.as_bytes()).unwrap(),
            git2::FileMode::Blob,
        );
    }
    let tree = repo
        .find_tree(update.create_updated(repo, &base).unwrap())
        .unwrap();
    let sig = signature();
    let parents: Vec<_> = parent.iter().collect();
    repo.commit(
        Some("refs/heads/main"),
        &sig,
        &sig,
        "fixture",
        &tree,
        &parents,
    )
    .unwrap()
}
