//! A bare fixture repo, built with `git2` in-test, laid out to the managed-repo contract.
//!
//! Three commits, one per ref shape, so a resolver that lands on the wrong commit fails:
//!
//! ```text
//! c1 ── c2 ── c3
//! │     │     └ heads/main
//! │     └ tags/v1.1.0  (annotated: ref → tag object → c2)
//! └ tags/v1.0.0        (lightweight: ref → c1)
//! ```

use git2::{FileMode, Oid, Repository, Signature, build::TreeUpdateBuilder};
use tempfile::TempDir;

pub(crate) const BRANCH: &str = "heads/main";
pub(crate) const LIGHTWEIGHT_TAG: &str = "tags/v1.0.0";
pub(crate) const ANNOTATED_TAG: &str = "tags/v1.1.0";

pub(crate) const CLASSIFIER_PATH: &str = "prompts/support/classifier.prompt.md";

pub(crate) struct FixtureRepo {
    /// Dropping it deletes the repo, so it lives as long as the fixture.
    _dir: TempDir,
    pub repo: Repository,
    pub lightweight_tagged: Oid,
    pub annotated_tagged: Oid,
    pub main_head: Oid,
}

impl FixtureRepo {
    pub fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let repo = Repository::init_bare(dir.path()).expect("init bare");

        let c1 = commit_release(&repo, "v1.0.0", None);
        let c2 = commit_release(&repo, "v1.1.0", Some(c1));
        let c3 = commit_release(&repo, "unreleased", Some(c2));

        tag_releases(&repo, c1, c2);

        Self {
            _dir: dir,
            repo,
            lightweight_tagged: c1,
            annotated_tagged: c2,
            main_head: c3,
        }
    }
}

fn tag_releases(repo: &Repository, lightweight: Oid, annotated: Oid) {
    let target = repo.find_object(lightweight, None).expect("commit");
    repo.tag_lightweight("v1.0.0", &target, false)
        .expect("lightweight tag");

    let target = repo.find_object(annotated, None).expect("commit");
    let tag_object = repo
        .tag("v1.1.0", &target, &signature(), "release v1.1.0", false)
        .expect("annotated tag");
    assert_ne!(
        tag_object, annotated,
        "an annotated tag is an object of its own"
    );
}

/// Commits the whole contract tree on `refs/heads/main`, with `release` written into the
/// classifier so each commit's blob is distinguishable.
fn commit_release(repo: &Repository, release: &str, parent: Option<Oid>) -> Oid {
    let files = [
        (".promptfs/deployments.yaml", DEPLOYMENTS.to_string()),
        ("config.yaml", CONFIG.to_string()),
        (CLASSIFIER_PATH, classifier(release)),
        ("prompts/billing/refund.prompt.md", REFUND.to_string()),
    ];
    let empty = repo
        .find_tree(
            repo.treebuilder(None)
                .expect("treebuilder")
                .write()
                .expect("empty tree"),
        )
        .expect("find empty tree");
    let mut update = TreeUpdateBuilder::new();
    for (path, content) in &files {
        let blob = repo.blob(content.as_bytes()).expect("blob");
        update.upsert(*path, blob, FileMode::Blob);
    }
    let tree = repo
        .find_tree(update.create_updated(repo, &empty).expect("tree"))
        .expect("find tree");

    let parents: Vec<_> = parent
        .map(|oid| repo.find_commit(oid).expect("parent"))
        .into_iter()
        .collect();
    let parents: Vec<_> = parents.iter().collect();
    let sig = signature();
    repo.commit(
        Some("refs/heads/main"),
        &sig,
        &sig,
        release,
        &tree,
        &parents,
    )
    .expect("commit")
}

fn signature() -> Signature<'static> {
    Signature::now("PromptFS Fixture", "fixture@promptfs.test").expect("signature")
}

fn classifier(release: &str) -> String {
    format!(
        "---\nname: classifier\ndescription: Classifies user intent for technical support.\n\
         model: gpt-4o-mini\ntemperature: 0.1\ninputs:\n  - user_input\n---\n\
         Release: {release}\nClassify the following and answer in JSON:\n{{{{ user_input }}}}\n"
    )
}

const REFUND: &str = "---\nname: refund\ndescription: Drafts a refund reply.\n\
model: gpt-4o-mini\ntemperature: 0.3\ninputs:\n  - order_id\n---\n\
Draft a refund reply for order {{ order_id }}.\n";

const CONFIG: &str = "providers:\n  openai:\n    base_url: https://api.openai.com/v1\n";

const DEPLOYMENTS: &str = r#"deployments:
  support/classifier:
    environments:
      production:
        strategy: canary
        targets:
          - ref: "tags/v1.1.0"
            weight: 85
          - ref: "heads/main"
            weight: 15
"#;
