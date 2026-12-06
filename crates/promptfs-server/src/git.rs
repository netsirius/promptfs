//! Reads out of a bare clone: ref → commit → tree → entry → blob.
//!
//! Everything here goes through the object database. A bare clone has no working tree, so a
//! read that touches the filesystem by path passes against a fixture with a checkout and
//! fails in production.

use std::path::Path;

use git2::{Commit, ErrorCode, Repository};

use crate::ServerError;

/// Opens the server's bare clone. Refuses a working-tree checkout, which production never has.
pub fn open_bare(path: &Path) -> Result<Repository, ServerError> {
    Repository::open_bare(path).map_err(|cause| ServerError::RepoUnavailable {
        path: path.to_path_buf(),
        cause,
    })
}

/// Resolves a contract ref — `heads/main`, `tags/v1.2.0` or a full commit SHA — to the commit
/// it names. Annotated tags resolve to the commit they tag, not to the tag object.
///
/// A ref that names nothing, a bare name included, is `RefNotFound` carrying the input as
/// given, so the caller's 4xx names exactly what they sent.
pub fn resolve_ref<'r>(repo: &'r Repository, git_ref: &str) -> Result<Commit<'r>, ServerError> {
    // TODO(human): task 7, docs/phase-1.md. The tests in this file are the spec.
    let _ = (repo, git_ref);
    todo!("resolve_ref")
}

/// The bytes of the file at `path` in `commit`'s tree. `path` is repo-relative, with `/`
/// separators, whatever the host OS.
pub fn read_file(
    repo: &Repository,
    commit: &Commit<'_>,
    path: &str,
) -> Result<Vec<u8>, ServerError> {
    let not_found = || ServerError::FileNotFound {
        path: path.to_string(),
        commit: commit.id(),
    };
    let entry = commit
        .tree()?
        .get_path(Path::new(path))
        .map_err(|e| match e.code() {
            ErrorCode::NotFound => not_found(),
            _ => ServerError::Git(e),
        })?;
    let blob = entry
        .to_object(repo)?
        .into_blob()
        .map_err(|_| not_found())?;
    Ok(blob.content().to_vec())
}

#[cfg(test)]
mod tests {
    use promptfs_core::CompiledPrompt;

    use super::*;
    use crate::fixtures::{ANNOTATED_TAG, BRANCH, CLASSIFIER_PATH, FixtureRepo, LIGHTWEIGHT_TAG};

    fn resolved_id(fx: &FixtureRepo, git_ref: &str) -> git2::Oid {
        resolve_ref(&fx.repo, git_ref)
            .unwrap_or_else(|e| panic!("{git_ref} did not resolve: {e}"))
            .id()
    }

    fn assert_ref_not_found(fx: &FixtureRepo, git_ref: &str) {
        match resolve_ref(&fx.repo, git_ref) {
            Err(ServerError::RefNotFound { git_ref: named }) => assert_eq!(named, git_ref),
            Err(other) => panic!("{git_ref}: expected RefNotFound, got {other:?}"),
            Ok(commit) => panic!(
                "{git_ref}: expected RefNotFound, resolved to {}",
                commit.id()
            ),
        }
    }

    // Each shape points at its own commit, so returning the right kind of object from the
    // wrong ref still fails.

    #[test]
    fn resolves_a_branch() {
        let fx = FixtureRepo::new();
        assert_eq!(resolved_id(&fx, BRANCH), fx.main_head);
    }

    #[test]
    fn resolves_a_lightweight_tag() {
        let fx = FixtureRepo::new();
        assert_eq!(resolved_id(&fx, LIGHTWEIGHT_TAG), fx.lightweight_tagged);
    }

    /// Trap 2 of issue #6: the ref points at a tag object, not at a commit.
    #[test]
    fn resolves_an_annotated_tag_to_the_commit_it_tags() {
        let fx = FixtureRepo::new();
        assert_eq!(resolved_id(&fx, ANNOTATED_TAG), fx.annotated_tagged);
    }

    #[test]
    fn resolves_a_raw_commit_sha() {
        let fx = FixtureRepo::new();
        let sha = fx.lightweight_tagged.to_string();
        assert_eq!(resolved_id(&fx, &sha), fx.lightweight_tagged);
    }

    #[test]
    fn a_ref_that_does_not_exist_is_not_found() {
        let fx = FixtureRepo::new();
        for missing in ["tags/v9.9.9", "heads/nope"] {
            assert_ref_not_found(&fx, missing);
        }
    }

    /// `revparse_single` accepts every one of these. The contract accepts none.
    #[test]
    fn a_name_outside_the_contract_is_not_found() {
        let fx = FixtureRepo::new();
        for outside in [
            "main",
            "v1.0.0",
            "refs/heads/main",
            "HEAD",
            "tags/",
            "heads/",
        ] {
            assert_ref_not_found(&fx, outside);
        }
    }

    #[test]
    fn reads_the_file_as_it_was_at_each_commit() {
        let fx = FixtureRepo::new();
        for (oid, release) in [
            (fx.lightweight_tagged, "v1.0.0"),
            (fx.annotated_tagged, "v1.1.0"),
            (fx.main_head, "unreleased"),
        ] {
            let commit = fx.repo.find_commit(oid).expect("fixture commit");
            let bytes = read_file(&fx.repo, &commit, CLASSIFIER_PATH).expect("readable");
            let source = String::from_utf8(bytes).expect("utf-8");
            assert!(source.contains(&format!("Release: {release}")), "{source}");
        }
    }

    /// Two namespaces, so a walk that only finds the first directory fails.
    #[test]
    fn reads_a_file_in_a_second_namespace() {
        let fx = FixtureRepo::new();
        let commit = fx.repo.find_commit(fx.main_head).expect("fixture commit");
        let bytes =
            read_file(&fx.repo, &commit, "prompts/billing/refund.prompt.md").expect("readable");
        assert!(bytes.starts_with(b"---\n"));
    }

    #[test]
    fn a_missing_path_or_a_directory_is_file_not_found() {
        let fx = FixtureRepo::new();
        let commit = fx.repo.find_commit(fx.main_head).expect("fixture commit");
        for path in ["prompts/support/nope.prompt.md", "prompts/support"] {
            match read_file(&fx.repo, &commit, path) {
                Err(ServerError::FileNotFound {
                    path: named,
                    commit: at,
                }) => {
                    assert_eq!(named, path);
                    assert_eq!(at, fx.main_head);
                }
                other => panic!("{path}: expected FileNotFound, got {other:?}"),
            }
        }
    }

    #[test]
    fn opens_a_bare_clone_and_refuses_a_directory_that_is_not_one() {
        let fx = FixtureRepo::new();
        open_bare(fx.repo.path()).expect("the fixture is a bare repo");

        let empty = tempfile::TempDir::new().expect("tempdir");
        assert!(matches!(
            open_bare(empty.path()),
            Err(ServerError::RepoUnavailable { .. })
        ));
    }

    /// The whole path of issue #6, ending where the server hands bytes to the core.
    #[test]
    fn a_prompt_read_at_an_annotated_tag_compiles() {
        let fx = FixtureRepo::new();
        let commit = resolve_ref(&fx.repo, ANNOTATED_TAG).expect("resolves");
        let bytes = read_file(&fx.repo, &commit, CLASSIFIER_PATH).expect("readable");
        let source = String::from_utf8(bytes).expect("utf-8");
        let prompt = CompiledPrompt::compile(CLASSIFIER_PATH, &source).expect("compiles");
        assert_eq!(prompt.meta().name, "classifier");
    }
}
