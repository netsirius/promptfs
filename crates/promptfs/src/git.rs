//! Reads out of a repository's object database: a fully-qualified ref to a commit, a path in
//! that commit to a blob. The same calls serve a bare clone on a server and a working tree in
//! CI, because neither touches a checkout.

use std::path::Path;

use git2::{Commit, ErrorCode, Repository};
use promptfs_core::{GitRef, SourceAt};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("{git_ref}: {message}")]
    Git { git_ref: String, message: String },
    #[error("ref {git_ref} does not exist")]
    RefNotFound { git_ref: String },
    #[error("{path} not found at {git_ref}")]
    PathNotFound { git_ref: String, path: String },
    #[error("{path} at {git_ref} is not valid UTF-8")]
    NotUtf8 { git_ref: String, path: String },
}

/// The commit `git_ref` names: a branch, or a tag — lightweight or annotated. Only names: a
/// commit SHA is an output, never an input. See D-051.
pub fn resolve_ref<'r>(repo: &'r Repository, git_ref: &GitRef) -> Result<Commit<'r>, ServerError> {
    let label = git_ref.as_str();
    let git = |e: git2::Error| ServerError::Git {
        git_ref: label.to_string(),
        message: e.message().to_string(),
    };
    // The contract's `tags/v1.2.0` is not a Git ref name, and resolving the short name would let
    // a same-named branch shadow the tag.
    let reference = repo
        .find_reference(&format!("refs/{label}"))
        .map_err(|e| match e.code() {
            ErrorCode::NotFound | ErrorCode::InvalidSpec => ServerError::RefNotFound {
                git_ref: label.to_string(),
            },
            _ => git(e),
        })?;
    // An annotated tag points at a tag object, so `target()` is not the commit.
    reference.peel_to_commit().map_err(git)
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
pub fn read_at(repo: &Repository, git_ref: &GitRef, path: &str) -> Result<SourceAt, ServerError> {
    let commit = resolve_ref(repo, git_ref)?;
    read_path(repo, &commit, git_ref.as_str(), path)
}

#[cfg(test)]
mod tests {
    use git2::{Oid, Repository, Signature, build::TreeUpdateBuilder};
    use tempfile::TempDir;

    use super::*;

    const PROMPT_PATH: &str = "prompts/support/classifier.prompt.md";
    const PROMPT_A: &str = "---\nname: classifier\n---\nv1\n";
    const PROMPT_B: &str = "---\nname: classifier\n---\nv2\n";

    struct Fixture {
        _dir: TempDir,
        repo: Repository,
        commit_a: Oid,
        commit_b: Oid,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let repo = Repository::init_bare(dir.path()).unwrap();
            let commit_a = commit_on_main(&repo, &[(PROMPT_PATH, PROMPT_A)]);
            let commit_b = commit_on_main(&repo, &[(PROMPT_PATH, PROMPT_B)]);

            {
                let obj_a = repo.find_object(commit_a, None).unwrap();
                repo.tag_lightweight("v1.0.0", &obj_a, false).unwrap();

                let commit_b_obj = repo.find_commit(commit_b).unwrap();
                let sig = signature();
                repo.tag("v2.0.0", commit_b_obj.as_object(), &sig, "release", false)
                    .unwrap();

                // Same short name as `tags/v1.0.0` on a different commit, to catch namespace shadowing.
                repo.branch("v1.0.0", &commit_b_obj, false).unwrap();
            }

            Self {
                _dir: dir,
                repo,
                commit_a,
                commit_b,
            }
        }
    }

    fn signature() -> Signature<'static> {
        Signature::new(
            "PromptFS Fixture",
            "fixture@promptfs.test",
            &git2::Time::new(1_700_000_000, 0),
        )
        .unwrap()
    }

    fn commit_on_main(repo: &Repository, files: &[(&str, &str)]) -> Oid {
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

    #[test]
    fn resolves_a_branch() {
        let f = Fixture::new();
        let git_ref = GitRef::parse("heads/main").unwrap();
        let commit = resolve_ref(&f.repo, &git_ref).unwrap();
        assert_eq!(commit.id(), f.commit_b);
    }

    #[test]
    fn resolves_a_lightweight_tag_without_branch_shadowing() {
        let f = Fixture::new();
        let git_ref = GitRef::parse("tags/v1.0.0").unwrap();
        let commit = resolve_ref(&f.repo, &git_ref).unwrap();
        assert_eq!(commit.id(), f.commit_a);
        assert_ne!(commit.id(), f.commit_b);
    }

    #[test]
    fn resolves_an_annotated_tag_by_peeling_the_tag_object() {
        let f = Fixture::new();
        let reference = f.repo.find_reference("refs/tags/v2.0.0").unwrap();
        assert_ne!(
            reference.target(),
            Some(f.commit_b),
            "fixture tag must be annotated, not lightweight"
        );
        let git_ref = GitRef::parse("tags/v2.0.0").unwrap();
        let commit = resolve_ref(&f.repo, &git_ref).unwrap();
        assert_eq!(commit.id(), f.commit_b);
    }

    #[test]
    fn missing_ref_returns_ref_not_found_naming_the_ref() {
        let f = Fixture::new();
        let git_ref = GitRef::parse("tags/v9.9.9").unwrap();
        let err = resolve_ref(&f.repo, &git_ref).unwrap_err();
        assert!(matches!(err, ServerError::RefNotFound { .. }), "{err:?}");
        assert!(err.to_string().contains("tags/v9.9.9"), "{err}");
    }

    #[test]
    fn reads_a_prompt_at_each_resolved_ref() {
        let f = Fixture::new();
        let tag = GitRef::parse("tags/v1.0.0").unwrap();
        let branch = GitRef::parse("heads/main").unwrap();

        let at_tag = read_at(&f.repo, &tag, PROMPT_PATH).unwrap();
        let at_branch = read_at(&f.repo, &branch, PROMPT_PATH).unwrap();

        assert_eq!(at_tag.source, PROMPT_A);
        assert_eq!(at_tag.commit, f.commit_a.to_string());
        assert_eq!(at_branch.source, PROMPT_B);
        assert_eq!(at_branch.commit, f.commit_b.to_string());
    }
}
