//! `promptfs bundle` against bare fixture repos built with `git2`. The end-to-end tests need
//! `resolve_ref` (docs/phase-1.md task 7) and are ignored until it lands: run them with
//! `cargo test -p promptfs bundle -- --include-ignored`.

use git2::{Oid, Repository, Signature, build::TreeUpdateBuilder};
use serde_json::Value;
use tempfile::TempDir;

use crate::cli::{INVALID, OK, USAGE_ERROR, run};

const DEPLOYMENTS: &str = "deployments:
  support/classifier:
    environments:
      production:
        strategy: weighted
        targets:
          - ref: tags/v1.0.0
            weight: 90
          - ref: heads/main
            weight: 10
";

fn prompt(instruction: &str) -> String {
    format!(
        "---\nname: classifier\ninputs: [user_input]\n---\n{instruction}\n{{{{ user_input }}}}\n"
    )
}

/// A bare repo with two commits on `heads/main`: the first tagged `v1.0.0` with an annotated
/// tag, the second carrying the deployments file. Annotated on purpose: a lightweight tag
/// resolves even when the code forgets to peel tag objects.
struct Fixture {
    dir: TempDir,
    first: Oid,
    second: Oid,
}

impl Fixture {
    fn new(second_prompt: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        let first = commit(
            &repo,
            &[(
                "prompts/support/classifier.prompt.md",
                &prompt("Classify it."),
            )],
        );
        let tagger = signature();
        repo.tag(
            "v1.0.0",
            &repo.find_object(first, None).unwrap(),
            &tagger,
            "v1",
            false,
        )
        .unwrap();
        let second = commit(
            &repo,
            &[
                ("prompts/support/classifier.prompt.md", second_prompt),
                (".promptfs/deployments.yaml", DEPLOYMENTS),
            ],
        );
        Self { dir, first, second }
    }

    fn bundle(&self, extra: &[&str]) -> (i32, String, String) {
        let mut args: Vec<String> = ["bundle", "--env", "production", "--repo"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.push(self.dir.path().to_string_lossy().into_owned());
        args.extend(extra.iter().map(|s| s.to_string()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &mut &b""[..], &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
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

/// Commits `files` on top of `refs/heads/main`, creating it on the first call.
fn commit(repo: &Repository, files: &[(&str, &str)]) -> Oid {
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
#[ignore = "needs resolve_ref (docs/phase-1.md task 7)"]
fn each_target_ships_the_source_at_its_own_ref() {
    let fixture = Fixture::new(&prompt("Classify it, briefly."));
    let (code, out, err) = fixture.bundle(&[]);
    assert_eq!(code, OK, "{err}");
    let bundle: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(bundle["env"], "production");
    assert_eq!(bundle["from_commit"], fixture.second.to_string());
    assert_eq!(bundle["from_commit_time"], 1_700_000_000);
    let targets = bundle["prompts"]["support/classifier"]["targets"]
        .as_array()
        .unwrap();
    assert_eq!(targets[0]["ref"], "tags/v1.0.0");
    assert_eq!(targets[0]["commit"], fixture.first.to_string());
    assert!(
        targets[0]["source"]
            .as_str()
            .unwrap()
            .contains("Classify it.\n")
    );
    assert_eq!(targets[1]["commit"], fixture.second.to_string());
    assert!(targets[1]["source"].as_str().unwrap().contains("briefly"));
    assert_ne!(targets[0]["blob"], targets[1]["blob"]);
}

#[test]
#[ignore = "needs resolve_ref (docs/phase-1.md task 7)"]
fn a_broken_target_ships_as_an_error_and_fails_the_command() {
    let fixture = Fixture::new("---\nname: classifier\n---\n{{ unclosed\n");
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("bundle.json");
    let (code, _, err) = fixture.bundle(&["--out", &file.to_string_lossy()]);
    assert_eq!(code, INVALID);
    assert!(
        err.contains("support/classifier: prompts/support/classifier.prompt.md"),
        "{err}"
    );
    let bundle: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(bundle["prompts"]["support/classifier"]["error"].is_object());
}

#[test]
fn bundle_needs_an_environment_and_a_qualified_control_ref() {
    let fixture = Fixture::new(&prompt("Classify it."));
    let args = |extra: &[&str]| {
        let mut all = vec!["bundle".to_string()];
        all.extend(extra.iter().map(|s| s.to_string()));
        run(&all, &mut &b""[..], &mut Vec::new(), &mut Vec::new())
    };
    assert_eq!(args(&[]), USAGE_ERROR);
    let (code, _, err) = fixture.bundle(&["--control", "main"]);
    assert_eq!(code, USAGE_ERROR);
    assert!(err.contains("not fully qualified"), "{err}");
}

#[test]
fn bundle_outside_a_repository_is_a_usage_error() {
    let dir = TempDir::new().unwrap();
    let args = [
        "bundle",
        "--env",
        "production",
        "--repo",
        &dir.path().to_string_lossy(),
    ]
    .map(String::from);
    let mut err = Vec::new();
    assert_eq!(
        run(&args, &mut &b""[..], &mut Vec::new(), &mut err),
        USAGE_ERROR
    );
    assert!(
        String::from_utf8(err)
            .unwrap()
            .contains("is not a Git repository")
    );
}

#[test]
fn a_concept_is_read_at_the_target_commit_not_at_the_tip() {
    let fixture = Fixture::new(&prompt("Classify it."));
    let repo = Repository::open_bare(fixture.dir.path()).unwrap();
    let policy = |text: &str| format!("---\ntype: policy\n---\n{text}\n");
    let older = commit(
        &repo,
        &[("knowledge/billing/refunds.md", &policy("30 days."))],
    );
    commit(
        &repo,
        &[("knowledge/billing/refunds.md", &policy("14 days."))],
    );
    let mut reader = super::GitReader { repo: &repo };
    let read = promptfs_core::SourceReader::read_at_commit(
        &mut reader,
        &older.to_string(),
        "knowledge/billing/refunds.md",
    )
    .unwrap();
    assert!(read.contains("30 days."), "{read}");
    let missing = promptfs_core::SourceReader::read_at_commit(
        &mut reader,
        &fixture.first.to_string(),
        "knowledge/billing/refunds.md",
    );
    assert!(missing.is_err());
}
