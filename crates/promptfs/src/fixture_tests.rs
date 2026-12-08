//! Contract and Git-layer tests driven by the versioned repos under `fixtures/`.

use crate::cli::{INVALID, OK, run};
use crate::test_repo::fixture_dir;
#[cfg(feature = "server")]
use crate::{
    bundle,
    test_repo::{commit, load_fixture},
};

fn run_check(name: &str) -> (i32, String) {
    let dir = fixture_dir(name);
    let args = ["check".to_string(), dir.to_string_lossy().into_owned()];
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(&args, &mut &b""[..], &mut out, &mut err);
    let mut combined = String::from_utf8(out).unwrap();
    combined.push_str(&String::from_utf8(err).unwrap());
    (code, combined)
}

#[test]
fn simple_and_canary_pass_promptfs_check() {
    for name in ["simple", "canary"] {
        let (code, output) = run_check(name);
        assert_eq!(code, OK, "{name}: {output}");
    }
}

#[test]
fn broken_fails_promptfs_check_naming_each_defective_file() {
    let (code, output) = run_check("broken");
    assert_eq!(code, INVALID, "{output}");
    assert!(
        output.contains("prompts/support/unterminated.prompt.md"),
        "{output}"
    );
    assert!(
        output.contains("prompts/support/uncompilable.prompt.md"),
        "{output}"
    );
    assert!(
        !output.contains("prompts/support/classifier.prompt.md"),
        "healthy prompt reported as broken: {output}"
    );
}

#[cfg(feature = "server")]
mod git_backed {
    use std::collections::HashMap;

    use promptfs_core::{BundlePrompt, GitRef, LoadedBundle, RoutingKey};
    use serde_json::json;

    use super::*;

    #[test]
    fn simple_fixture_bundles_its_one_prompt_from_heads_main() {
        let f = load_fixture("simple");
        let control = GitRef::parse("heads/main").unwrap();
        let bundles = bundle::build_all(&f.repo, &control).unwrap();
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].env, "production");

        match bundles[0].prompts.get("support/classifier") {
            Some(BundlePrompt::Deployed(deployed)) => {
                assert_eq!(deployed.targets.len(), 1);
                assert_eq!(deployed.targets[0].commit, f.first.to_string());
            }
            other => panic!("expected deployed classifier, got {other:?}"),
        }
    }

    #[test]
    fn canary_fixture_routes_by_weight_across_a_lightweight_tag_and_a_branch() {
        let f = load_fixture("canary");
        let v2 = "\
---
name: classifier
description: Sorts a support request into one queue.
model: gpt-4o-mini
temperature: 0.1
inputs: [user_input]
---
Classify briefly: {{ user_input }}
";
        let commit_b = commit(&f.repo, &[("prompts/support/classifier.prompt.md", v2)]);

        let control = GitRef::parse("heads/main").unwrap();
        let bundles = bundle::build_all(&f.repo, &control).unwrap();
        let prod = bundles
            .into_iter()
            .find(|b| b.env == "production")
            .expect("production bundle");
        let loaded = LoadedBundle::load(prod).unwrap();

        let first = loaded
            .resolve("support/classifier", RoutingKey::new("fixed-key"))
            .unwrap();
        for _ in 0..5 {
            let again = loaded
                .resolve("support/classifier", RoutingKey::new("fixed-key"))
                .unwrap();
            assert_eq!(again.git_ref, first.git_ref);
            assert_eq!(again.commit, first.commit);
        }

        let mut counts: HashMap<&str, usize> = HashMap::new();
        let total = 2000;
        for i in 0..total {
            let key = format!("key-{i}");
            let picked = loaded
                .resolve("support/classifier", RoutingKey::new(&key))
                .unwrap();
            *counts.entry(picked.git_ref).or_default() += 1;
            match picked.git_ref {
                "tags/v1.0.0" => assert_eq!(picked.commit, f.first.to_string()),
                "heads/main" => assert_eq!(picked.commit, commit_b.to_string()),
                other => panic!("unexpected target ref {other}"),
            }
        }
        let tag_hits = *counts.get("tags/v1.0.0").unwrap_or(&0);
        let branch_hits = *counts.get("heads/main").unwrap_or(&0);
        assert!(tag_hits > 0 && branch_hits > 0, "{counts:?}");
        let share = tag_hits as f64 / total as f64;
        assert!(
            (0.85..=0.95).contains(&share),
            "expected ~0.90 share, got {share} ({counts:?})"
        );
    }

    #[test]
    fn canary_staging_resolves_the_annotated_tag() {
        let f = load_fixture("canary");
        let reference = f.repo.find_reference("refs/tags/v1.1.0").unwrap();
        assert_ne!(
            reference.target(),
            Some(f.first),
            "fixture tag must be annotated, not lightweight"
        );

        let control = GitRef::parse("heads/main").unwrap();
        let bundles = bundle::build_all(&f.repo, &control).unwrap();
        let staging = bundles
            .into_iter()
            .find(|b| b.env == "staging")
            .expect("staging bundle");
        match staging.prompts.get("support/classifier") {
            Some(BundlePrompt::Deployed(deployed)) => {
                assert_eq!(deployed.targets[0].commit, f.first.to_string());
            }
            other => panic!("expected deployed classifier in staging, got {other:?}"),
        }
    }

    #[test]
    fn broken_prompts_ship_as_errors_and_the_healthy_one_still_renders() {
        let f = load_fixture("broken");
        let control = GitRef::parse("heads/main").unwrap();
        let bundles = bundle::build_all(&f.repo, &control).unwrap();
        let prod = bundles
            .into_iter()
            .find(|b| b.env == "production")
            .expect("production bundle");

        match prod.prompts.get("support/unterminated") {
            Some(BundlePrompt::Broken { error }) => {
                assert_eq!(error.file, "prompts/support/unterminated.prompt.md");
            }
            other => panic!("expected broken unterminated prompt, got {other:?}"),
        }
        match prod.prompts.get("support/uncompilable") {
            Some(BundlePrompt::Broken { error }) => {
                assert_eq!(error.file, "prompts/support/uncompilable.prompt.md");
                assert!(error.line.is_some(), "{error:?}");
            }
            other => panic!("expected broken uncompilable prompt, got {other:?}"),
        }
        assert!(matches!(
            prod.prompts.get("support/classifier"),
            Some(BundlePrompt::Deployed(_))
        ));

        let loaded = LoadedBundle::load(prod).unwrap();
        let resolved = loaded
            .resolve("support/classifier", RoutingKey::new("k"))
            .unwrap();
        let rendered = resolved.render(json!({"user_input": "hi"})).unwrap();
        assert!(rendered.contains("hi"), "{rendered}");
    }

    #[test]
    fn a_target_ref_missing_from_the_repo_breaks_only_that_prompt() {
        let f = load_fixture("broken");
        let control = GitRef::parse("heads/main").unwrap();
        let bundles = bundle::build_all(&f.repo, &control).unwrap();
        assert!(bundles.iter().any(|b| b.env == "production"));

        let staging = bundles
            .into_iter()
            .find(|b| b.env == "staging")
            .expect("staging bundle");
        match staging.prompts.get("support/classifier") {
            Some(BundlePrompt::Broken { error }) => {
                assert!(error.message.contains("tags/v9.9.9"), "{error:?}");
            }
            other => panic!("expected broken staging classifier, got {other:?}"),
        }
    }
}
