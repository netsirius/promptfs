//! Helpers for building bare fixture repositories in tests with `git2`.

use std::fs;
use std::path::{Path, PathBuf};

use git2::{Oid, Repository, Signature, build::TreeUpdateBuilder};
#[cfg(feature = "server")]
use tempfile::TempDir;

pub(crate) fn fixture_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
}

#[cfg(feature = "server")]
pub(crate) struct FixtureRepo {
    pub dir: TempDir,
    pub repo: Repository,
    pub first: Oid,
}

/// Loads `fixtures/<name>/` into a bare repository at `heads/main`, `tags/v1.0.0`
/// (lightweight) and `tags/v1.1.0` (annotated). Tests that need a target with different
/// content commit on top with [`commit`].
#[cfg(feature = "server")]
pub(crate) fn load_fixture(name: &str) -> FixtureRepo {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init_bare(dir.path()).unwrap();
    let root = fixture_dir(name);
    let mut files = Vec::new();
    collect_files(&root, &root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let first = commit(&repo, &refs);

    {
        let first_obj = repo.find_object(first, None).unwrap();
        repo.tag_lightweight("v1.0.0", &first_obj, false).unwrap();
        let sig = signature();
        repo.tag("v1.1.0", &first_obj, &sig, "release", false)
            .unwrap();
    }

    FixtureRepo { dir, repo, first }
}

#[cfg(feature = "server")]
fn collect_files(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_files(base, &path, out);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let content = fs::read_to_string(&path).unwrap();
            out.push((rel, content));
        }
    }
}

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
