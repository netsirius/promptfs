//! A [`Store`] over a Git repository through `git2`: a bare clone on the server, a working tree
//! in CI. Never the `git` binary.
//!
//! The change is built as a commit on the control branch's tip without touching any working
//! tree, so the same code serves both. A pull request goes on a branch under `promptfs/`,
//! named after the prompt and environment so a repeated alert updates one branch instead of
//! opening one pull request per repeat.

use std::cell::Cell;
use std::path::PathBuf;

use git2::{
    Cred, CredentialType, FetchOptions, Oid, PushOptions, RemoteCallbacks, Repository, Signature,
    build::CheckoutBuilder, build::TreeUpdateBuilder,
};
use promptfs_core::DEPLOYMENTS_PATH;

use super::github::{PullRequestDraft, PullRequests};
use super::{ApplyMode, Change, Operation, Outcome, Snapshot, Store, StoreError};

/// Env vars a push token is read from, in order. Never an argument or a file (invariant 2).
pub const TOKEN_VARS: [&str; 2] = ["PROMPTFS_GIT_TOKEN", "GITHUB_TOKEN"];

/// The author when the repository configures none: a server has no `user.name`.
const FALLBACK_AUTHOR: (&str, &str) = ("promptfs", "promptfs@users.noreply.github.com");

pub struct GitStore {
    pub repo: PathBuf,
    /// The control branch, without `heads/`: what `deployments.yaml` is read at.
    pub branch: String,
    /// Fetched before reading and pushed to after committing. `None` keeps everything local.
    pub remote: Option<String>,
    /// Opens the pull request once the branch is pushed. Required for [`ApplyMode::PullRequest`].
    pub pull_requests: Option<Box<dyn PullRequests>>,
}

impl GitStore {
    fn open(&self) -> Result<Repository, StoreError> {
        Repository::open(&self.repo).map_err(|e| {
            StoreError::Permanent(format!(
                "cannot open repository {}: {}",
                self.repo.display(),
                e.message()
            ))
        })
    }

    /// The ref the change is built on: the remote's branch when there is a remote, so a stale
    /// local checkout cannot revert someone else's commit.
    fn base_ref(&self) -> String {
        match &self.remote {
            Some(remote) => format!("refs/remotes/{remote}/{}", self.branch),
            None => format!("refs/heads/{}", self.branch),
        }
    }

    fn fetch(&self, repo: &Repository, name: &str) -> Result<(), StoreError> {
        let mut remote = repo.find_remote(name).map_err(permanent)?;
        let refspec = format!("+refs/heads/{0}:refs/remotes/{1}/{0}", self.branch, name);
        let attempts = Cell::new(0);
        let mut options = FetchOptions::new();
        options.remote_callbacks(callbacks(repo, &attempts));
        remote
            .fetch(&[refspec], Some(&mut options), None)
            .map_err(transient)
    }

    fn push(&self, repo: &Repository, refspec: &str) -> Result<(), StoreError> {
        let name = self
            .remote
            .as_deref()
            .expect("push is only called with a remote");
        let mut remote = repo.find_remote(name).map_err(permanent)?;
        let attempts = Cell::new(0);
        let rejected = std::cell::RefCell::new(None);
        let mut cbs = callbacks(repo, &attempts);
        cbs.push_update_reference(|reference, status| {
            if let Some(status) = status {
                *rejected.borrow_mut() = Some(format!("{reference}: {status}"));
            }
            Ok(())
        });
        let mut options = PushOptions::new();
        options.remote_callbacks(cbs);
        remote
            .push(&[refspec], Some(&mut options))
            .map_err(transient)?;
        drop(options);
        match rejected.into_inner() {
            Some(reason) => Err(StoreError::Transient(format!("push rejected: {reason}"))),
            None => Ok(()),
        }
    }

    fn commit(
        &self,
        repo: &Repository,
        snapshot: &Snapshot,
        change: &Change,
    ) -> Result<Oid, StoreError> {
        let base = repo
            .find_commit(Oid::from_str(&snapshot.base).map_err(permanent)?)
            .map_err(permanent)?;
        let base_tree = base.tree().map_err(permanent)?;
        let mode = base_tree
            .get_path(std::path::Path::new(DEPLOYMENTS_PATH))
            .map(|entry| entry.filemode())
            .map_err(permanent)?;
        let blob = repo.blob(change.source.as_bytes()).map_err(permanent)?;
        let tree_id = TreeUpdateBuilder::new()
            .upsert(DEPLOYMENTS_PATH, blob, filemode(mode))
            .create_updated(repo, &base_tree)
            .map_err(permanent)?;
        let tree = repo.find_tree(tree_id).map_err(permanent)?;
        let author = repo
            .signature()
            .or_else(|_| Signature::now(FALLBACK_AUTHOR.0, FALLBACK_AUTHOR.1))
            .map_err(permanent)?;
        let message = format!("{}\n\n{}", change.title(), change.body());
        repo.commit(None, &author, &author, &message, &tree, &[&base])
            .map_err(permanent)
    }

    fn publish_commit(
        &self,
        repo: &Repository,
        snapshot: &Snapshot,
        change: &Change,
        oid: Oid,
    ) -> Result<Outcome, StoreError> {
        let local = format!("refs/heads/{}", self.branch);
        let base = Oid::from_str(&snapshot.base).map_err(permanent)?;
        let checked_out = !repo.is_bare()
            && repo
                .head()
                .ok()
                .and_then(|h| h.name().ok().map(String::from))
                == Some(local.clone());
        if checked_out {
            refuse_local_edits(repo)?;
        }
        // The local branch may only move forward: if it holds commits the base lacks, they
        // are someone's work and the change must not orphan them.
        if let Ok(tip) = repo.refname_to_id(&local)
            && tip != base
            && !repo.graph_descendant_of(base, tip).map_err(permanent)?
        {
            return Err(StoreError::Permanent(format!(
                "local {} has commits that {} lacks; push or reset them first",
                self.branch,
                self.base_ref()
            )));
        }
        if checked_out {
            // Before the ref moves: the checkout's baseline is the old HEAD, so it updates
            // exactly the files nobody touched locally.
            let commit = repo.find_object(oid, None).map_err(permanent)?;
            repo.checkout_tree(&commit, Some(CheckoutBuilder::new().safe()))
                .map_err(permanent)?;
        }
        repo.reference(&local, oid, true, &change.title())
            .map_err(permanent)?;
        let pushed = match &self.remote {
            Some(_) => {
                self.push(repo, &format!("{local}:{local}"))?;
                true
            }
            None => false,
        };
        Ok(Outcome::Committed {
            summary: change.summary.clone(),
            branch: self.branch.clone(),
            commit: oid.to_string(),
            pushed,
        })
    }

    fn publish_pull_request(
        &self,
        repo: &Repository,
        change: &Change,
        oid: Oid,
    ) -> Result<Outcome, StoreError> {
        let (Some(_), Some(opener)) = (&self.remote, &self.pull_requests) else {
            return Err(StoreError::Permanent(
                "a pull request needs a remote and a provider; use --mode commit to commit instead"
                    .into(),
            ));
        };
        let branch = proposal_branch(change);
        let local = format!("refs/heads/{branch}");
        repo.reference(&local, oid, true, &change.title())
            .map_err(permanent)?;
        // Forced, and only ever inside `promptfs/`: the branch is ours and a newer alert
        // replaces what an older one proposed.
        self.push(repo, &format!("+{local}:{local}"))?;
        let url = opener
            .open(&PullRequestDraft {
                head: branch.clone(),
                base: self.branch.clone(),
                title: change.title(),
                body: change.body(),
            })
            .map_err(|e| StoreError::Transient(e.to_string()))?;
        Ok(Outcome::PullRequest {
            summary: change.summary.clone(),
            branch,
            url,
        })
    }
}

impl Store for GitStore {
    fn read(&self) -> Result<Snapshot, StoreError> {
        let repo = self.open()?;
        if let Some(remote) = &self.remote {
            self.fetch(&repo, remote)?;
        }
        let base_ref = self.base_ref();
        let commit = repo
            .find_reference(&base_ref)
            .and_then(|r| r.peel_to_commit())
            .map_err(|e| StoreError::Permanent(format!("{base_ref}: {}", e.message())))?;
        let entry = commit
            .tree()
            .and_then(|t| t.get_path(std::path::Path::new(DEPLOYMENTS_PATH)))
            .map_err(|_| {
                StoreError::Permanent(format!("{DEPLOYMENTS_PATH} not found at {base_ref}"))
            })?;
        let blob = repo.find_blob(entry.id()).map_err(permanent)?;
        let source = String::from_utf8(blob.content().to_vec())
            .map_err(|_| StoreError::Permanent(format!("{DEPLOYMENTS_PATH} is not valid UTF-8")))?;
        Ok(Snapshot {
            source,
            base: commit.id().to_string(),
        })
    }

    fn publish(
        &self,
        snapshot: &Snapshot,
        change: &Change,
        mode: ApplyMode,
    ) -> Result<Outcome, StoreError> {
        let repo = self.open()?;
        let oid = self.commit(&repo, snapshot, change)?;
        match mode {
            ApplyMode::Commit => self.publish_commit(&repo, snapshot, change, oid),
            ApplyMode::PullRequest => self.publish_pull_request(&repo, change, oid),
        }
    }
}

/// `promptfs/rollback/support-classifier/production`: one branch per action, prompt and
/// environment, so a repeated alert updates the same pull request.
pub fn proposal_branch(change: &Change) -> String {
    let action = match change.request.operation {
        Operation::Rollback { .. } => "rollback",
        Operation::Promote { .. } => "promote",
    };
    let scope = &change.request.scope;
    format!(
        "promptfs/{action}/{}/{}",
        scope.prompt.replace('/', "-"),
        scope.environment
    )
}

fn refuse_local_edits(repo: &Repository) -> Result<(), StoreError> {
    let status = repo
        .status_file(std::path::Path::new(DEPLOYMENTS_PATH))
        .unwrap_or(git2::Status::CURRENT);
    if status.is_empty() || status == git2::Status::CURRENT {
        return Ok(());
    }
    Err(StoreError::Permanent(format!(
        "{DEPLOYMENTS_PATH} has uncommitted changes; commit or discard them first"
    )))
}

/// Credentials in the order a CI job or a server has them: Git's own credential helper, then a
/// token from the environment. libgit2 asks again after each refusal, so this gives up after a
/// few rounds instead of looping.
fn callbacks<'a>(repo: &'a Repository, attempts: &'a Cell<u32>) -> RemoteCallbacks<'a> {
    const MAX_ATTEMPTS: u32 = 3;
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(move |url, username, allowed| {
        attempts.set(attempts.get() + 1);
        if attempts.get() > MAX_ATTEMPTS || !allowed.contains(CredentialType::USER_PASS_PLAINTEXT) {
            return Err(git2::Error::from_str("no usable credentials"));
        }
        if attempts.get() == 1
            && let Ok(config) = repo.config()
            && let Ok(cred) = Cred::credential_helper(&config, url, username)
        {
            return Ok(cred);
        }
        let token = TOKEN_VARS.iter().find_map(|var| std::env::var(var).ok());
        match token {
            Some(token) => Cred::userpass_plaintext("x-access-token", &token),
            None => Err(git2::Error::from_str("set PROMPTFS_GIT_TOKEN to push")),
        }
    });
    callbacks
}

fn filemode(mode: i32) -> git2::FileMode {
    if mode == i32::from(git2::FileMode::BlobExecutable) {
        git2::FileMode::BlobExecutable
    } else {
        git2::FileMode::Blob
    }
}

fn permanent(e: git2::Error) -> StoreError {
    StoreError::Permanent(e.message().to_string())
}

fn transient(e: git2::Error) -> StoreError {
    StoreError::Transient(e.message().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rollout::{Executor, Request, Rollout, Scope};
    use std::path::Path;

    const BEFORE: &str = "# stable first\ndeployments:\n  support/classifier:\n    environments:\n      production:\n        targets:\n          - ref: tags/v1.2.0\n            weight: 85\n          - ref: heads/canary-gpt4o   # the canary\n            weight: 15\n";

    /// A bare "origin" holding one commit on main, and a working clone of it.
    struct Fixture {
        _dir: tempfile::TempDir,
        origin: PathBuf,
        clone: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let seed = Repository::init(dir.path().join("seed")).unwrap();
        write_and_commit(&seed, BEFORE);
        Repository::init_bare(&origin)
            .unwrap()
            .set_head("refs/heads/main")
            .unwrap();
        let mut remote = seed.remote("origin", origin.to_str().unwrap()).unwrap();
        remote
            .push(&["refs/heads/main:refs/heads/main"], None)
            .unwrap();
        let clone = dir.path().join("clone");
        Repository::clone(origin.to_str().unwrap(), &clone).unwrap();
        Fixture {
            _dir: dir,
            origin,
            clone,
        }
    }

    fn write_and_commit(repo: &Repository, content: &str) {
        let root = repo.workdir().unwrap();
        std::fs::create_dir_all(root.join(".promptfs")).unwrap();
        std::fs::write(root.join(DEPLOYMENTS_PATH), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(DEPLOYMENTS_PATH)).unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = Signature::now("Test", "test@example.com").unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "seed", &tree, &[])
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
    }

    fn file_at(repo: &Path, refname: &str) -> String {
        let repo = Repository::open(repo).unwrap();
        let tree = repo
            .find_reference(refname)
            .unwrap()
            .peel_to_tree()
            .unwrap();
        let entry = tree.get_path(Path::new(DEPLOYMENTS_PATH)).unwrap();
        String::from_utf8(repo.find_blob(entry.id()).unwrap().content().to_vec()).unwrap()
    }

    fn rollback(mode: ApplyMode) -> Request {
        Request {
            scope: Scope {
                prompt: "support/classifier".into(),
                environment: "production".into(),
            },
            operation: Operation::Rollback { canary: None },
            mode: Some(mode),
            reason: Some("alert PromptfsCanaryErrorRatioHigh".into()),
        }
    }

    struct FakeProvider(std::rc::Rc<std::cell::RefCell<Vec<PullRequestDraft>>>);

    impl PullRequests for FakeProvider {
        fn open(
            &self,
            draft: &PullRequestDraft,
        ) -> Result<String, super::super::github::PullRequestError> {
            self.0.borrow_mut().push(draft.clone());
            Ok("https://example.test/pr/1".into())
        }
    }

    #[test]
    fn commit_mode_pushes_to_the_control_branch_and_updates_the_working_tree() {
        let f = fixture();
        let store = GitStore {
            repo: f.clone.clone(),
            branch: "main".into(),
            remote: Some("origin".into()),
            pull_requests: None,
        };
        let outcome = Rollout { store }
            .execute(&rollback(ApplyMode::Commit))
            .unwrap();
        assert!(
            matches!(outcome, Outcome::Committed { pushed: true, .. }),
            "{outcome:?}"
        );
        let expected = BEFORE.replace("weight: 15", "weight: 0");
        assert_eq!(file_at(&f.origin, "refs/heads/main"), expected);
        assert_eq!(
            std::fs::read_to_string(f.clone.join(DEPLOYMENTS_PATH)).unwrap(),
            expected
        );
    }

    #[test]
    fn a_repeated_rollback_writes_nothing() {
        let f = fixture();
        let executor = Rollout {
            store: GitStore {
                repo: f.origin.clone(),
                branch: "main".into(),
                remote: None,
                pull_requests: None,
            },
        };
        executor.execute(&rollback(ApplyMode::Commit)).unwrap();
        let head = Repository::open(&f.origin)
            .unwrap()
            .refname_to_id("refs/heads/main")
            .unwrap();
        let again = executor.execute(&rollback(ApplyMode::Commit)).unwrap();
        assert!(matches!(again, Outcome::Unchanged { .. }), "{again:?}");
        let after = Repository::open(&f.origin)
            .unwrap()
            .refname_to_id("refs/heads/main")
            .unwrap();
        assert_eq!(head, after);
    }

    #[test]
    fn pull_request_mode_pushes_a_branch_and_leaves_main_alone() {
        let f = fixture();
        let drafts = std::rc::Rc::default();
        let store = GitStore {
            repo: f.clone.clone(),
            branch: "main".into(),
            remote: Some("origin".into()),
            pull_requests: Some(Box::new(FakeProvider(std::rc::Rc::clone(&drafts)))),
        };
        let outcome = Rollout { store }
            .execute(&rollback(ApplyMode::PullRequest))
            .unwrap();
        let branch = "promptfs/rollback/support-classifier/production";
        assert!(
            matches!(&outcome, Outcome::PullRequest { branch: b, .. } if b == branch),
            "{outcome:?}"
        );
        assert_eq!(file_at(&f.origin, "refs/heads/main"), BEFORE);
        assert_eq!(
            file_at(&f.origin, &format!("refs/heads/{branch}")),
            BEFORE.replace("weight: 15", "weight: 0")
        );
        let drafts = drafts.borrow();
        assert_eq!(drafts[0].base, "main");
        assert!(drafts[0].body.contains("PromptfsCanaryErrorRatioHigh"));
    }

    #[test]
    fn a_dirty_deployments_file_blocks_a_direct_commit() {
        let f = fixture();
        std::fs::write(f.clone.join(DEPLOYMENTS_PATH), "# local edit\n").unwrap();
        let store = GitStore {
            repo: f.clone.clone(),
            branch: "main".into(),
            remote: None,
            pull_requests: None,
        };
        let err = Rollout { store }
            .execute(&rollback(ApplyMode::Commit))
            .unwrap_err();
        assert!(err.to_string().contains("uncommitted changes"), "{err}");
        assert_eq!(file_at(&f.origin, "refs/heads/main"), BEFORE);
    }
}
