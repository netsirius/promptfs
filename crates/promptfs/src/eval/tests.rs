//! End-to-end through `cli::run`: the real argument parsing, discovery, core render and reports.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::cli::{INVALID, OK, USAGE_ERROR, run};

/// A case variable: test data, but the same rule as caller data — never in a report by default.
const SECRET: &str = "CARD-4111-1111-1111";

const CLASSIFIER: &str = "---
name: classifier
inputs:
  - user_input
---
Classify the request into billing or shipping.
Request: {{ user_input }}
";

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "promptfs-eval-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("prompts/support")).unwrap();
        let repo = Self(dir);
        repo.write("prompts/support/classifier.prompt.md", CLASSIFIER);
        repo
    }

    fn write(&self, path: &str, content: &str) -> &Self {
        let file = self.0.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
        self
    }

    fn path(&self, path: &str) -> String {
        self.0.join(path).to_string_lossy().into_owned()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn eval(args: &[&str]) -> (i32, String, String) {
    let mut all = vec!["eval".to_string()];
    all.extend(args.iter().map(|s| s.to_string()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(&all, &mut &b""[..], &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn offline_cases_check_the_rendered_prompt() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        "description: routing
defaultTest:
  assert:
    - { type: contains, value: billing or shipping }
tests:
  - description: keeps the request
    vars: { user_input: Where is my parcel? }
    assert:
      - { type: contains, value: 'Request: Where is my parcel?' }
      - { type: not-icontains, value: '{{' }
",
    );
    let (code, out, err) = eval(&[&repo.path("")]);
    assert_eq!(code, OK, "{out}{err}");
    assert!(out.starts_with(
        "support/classifier  (prompts/support/classifier.eval.yaml)\n  PASS  keeps the request\n"
    ));
    assert!(out.contains("eval: 1 passed, 0 failed, 0 errored, 0 skipped"));
}

#[test]
fn a_failing_case_exits_1_and_writes_junit_without_the_variables() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        &format!(
            "tests:
  - description: mentions refunds
    vars: {{ user_input: '{SECRET}' }}
    assert:
      - {{ type: contains, value: refund }}
      - {{ type: equals, value: nope }}
"
        ),
    );
    let junit = repo.path("junit.xml");
    let (code, out, _) = eval(&[&repo.path(""), "--junit", &junit]);
    assert_eq!(code, INVALID);
    assert!(out.contains("FAIL  mentions refunds"), "{out}");
    assert!(out.contains("✗ contains \"refund\": output does not contain \"refund\""));
    assert!(!out.contains(SECRET), "{out}");
    let xml = fs::read_to_string(&junit).unwrap();
    assert!(xml.contains("failures=\"1\""), "{xml}");
    assert!(xml.contains("<failure message=\"2 of 2 assertion(s) failed\""));
    assert!(!xml.contains(SECRET), "{xml}");
}

#[test]
fn show_output_is_the_only_way_the_output_reaches_a_report() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        &format!("tests:\n  - vars: {{ user_input: '{SECRET}' }}\n    assert:\n      - {{ type: contains, value: refund }}\n"),
    );
    let (_, out, _) = eval(&[&repo.path(""), "--show-output"]);
    assert!(out.contains(SECRET), "{out}");
}

#[test]
fn a_render_error_names_the_input_and_errors_the_case() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        &format!("tests:\n  - description: forgot the input\n    vars: {{ other: '{SECRET}' }}\n"),
    );
    let (code, out, _) = eval(&[&repo.path("")]);
    assert_eq!(code, INVALID);
    assert!(out.contains("ERROR forgot the input"), "{out}");
    assert!(out.contains("user_input"), "{out}");
    assert!(!out.contains(SECRET));
}

#[test]
fn an_invalid_eval_file_fails_the_run_but_not_the_other_suites() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        "tests:\n  - vars: { user_input: x }\n",
    )
    .write("prompts/support/broken.prompt.md", CLASSIFIER)
    .write(
        "prompts/support/broken.eval.yaml",
        "tests:\n  - assert:\n      - { type: is-even }\n",
    );
    let (code, out, _) = eval(&[&repo.path("")]);
    assert_eq!(code, INVALID);
    assert!(out.contains("PASS  case 1"), "{out}");
    assert!(
        out.contains("prompts/support/broken.eval.yaml: test 1 (case 1), assertion 1: unknown assertion type `is-even`"),
        "{out}"
    );
}

#[test]
fn an_eval_file_needs_its_prompt() {
    let repo = Repo::new();
    repo.write("prompts/support/orphan.eval.yaml", "tests:\n  - vars: {}\n");
    let (code, out, _) = eval(&[&repo.path("")]);
    assert_eq!(code, INVALID);
    assert!(
        out.contains(
            "prompts/support/orphan.eval.yaml: its prompt prompts/support/orphan.prompt.md"
        ),
        "{out}"
    );
}

#[test]
fn ctrf_on_stdout_moves_the_summary_to_stderr() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        "tests:\n  - vars: { user_input: x }\n    assert:\n      - { type: contains, value: x }\n",
    );
    let (code, out, err) = eval(&[&repo.path(""), "--json", "-"]);
    assert_eq!(code, OK, "{err}");
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["results"]["summary"]["passed"], 1);
    assert!(err.contains("eval: 1 passed"));
}

#[test]
fn filter_selects_cases_by_name() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        "tests:\n  - { description: alpha, vars: { user_input: a } }\n  - { description: beta, vars: { user_input: b } }\n",
    );
    let (code, out, _) = eval(&[&repo.path(""), "--filter", "beta"]);
    assert_eq!(code, OK);
    assert!(
        out.contains("PASS  beta") && !out.contains("alpha"),
        "{out}"
    );
}

#[test]
fn one_eval_file_can_be_run_alone() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        "tests:\n  - vars: { user_input: a }\n",
    );
    let (code, out, _) = eval(&[&repo.path("prompts/support/classifier.eval.yaml")]);
    assert_eq!(code, OK, "{out}");
    assert!(out.contains("support/classifier  ("), "{out}");
}

#[test]
fn unknown_flags_are_usage_errors() {
    let (code, _, err) = eval(&["--vars", "{}"]);
    assert_eq!(code, USAGE_ERROR);
    assert!(err.contains("unknown flag --vars"));
}

#[test]
fn a_case_threshold_weighs_its_assertions() {
    let repo = Repo::new();
    repo.write(
        "prompts/support/classifier.eval.yaml",
        "tests:\n  - vars: { user_input: x }\n    threshold: 0.7\n    assert:\n      - { type: contains, value: Classify, weight: 3 }\n      - { type: contains, value: absent }\n",
    );
    let (code, out, _) = eval(&[&repo.path("")]);
    assert_eq!(code, OK, "{out}");
    assert!(out.contains("[score 0.75]"), "{out}");
}

#[cfg(unix)]
mod live {
    use super::*;

    /// A provider that ignores its request and always answers `billing`.
    const PROVIDER: &str = "provider: { command: [sh, -c, 'cat > /dev/null; echo billing'] }";

    #[test]
    fn command_cases_are_skipped_offline_and_run_under_live() {
        let repo = Repo::new();
        repo.write(
            "prompts/support/classifier.eval.yaml",
            &format!(
                "{PROVIDER}\ntests:\n  - description: answers billing\n    vars: {{ user_input: invoice }}\n    assert:\n      - {{ type: equals, value: billing }}\n"
            ),
        );
        let (code, out, _) = eval(&[&repo.path("")]);
        assert_eq!(code, OK, "{out}");
        assert!(
            out.contains("SKIP  answers billing — its provider runs a command"),
            "{out}"
        );

        let (code, out, _) = eval(&[&repo.path(""), "--live"]);
        assert_eq!(code, OK, "{out}");
        assert!(out.contains("PASS  answers billing"), "{out}");
    }

    #[test]
    fn the_provider_receives_the_rendered_messages_on_stdin() {
        let repo = Repo::new();
        repo.write(
            "prompts/support/classifier.eval.yaml",
            "provider: { command: [cat] }\ntests:\n  - vars: { user_input: invoice }\n    assert:\n      - type: is-json\n        value:\n          type: object\n          required: [prompt, messages, purpose]\n      - { type: contains, value: '\"role\":\"user\"' }\n",
        );
        let (code, out, _) = eval(&[&repo.path(""), "--live"]);
        assert_eq!(code, OK, "{out}");
    }

    #[test]
    fn llm_rubric_is_graded_by_the_grader_command_with_a_threshold() {
        let repo = Repo::new();
        repo.write(
            "prompts/support/classifier.eval.yaml",
            "grader: { command: [sh, -c, 'cat > /dev/null; echo \"{\\\"pass\\\": true, \\\"score\\\": 0.6, \\\"reason\\\": \\\"meh\\\"}\"'] }
tests:
  - description: lenient
    vars: { user_input: x }
    assert:
      - { type: llm-rubric, value: is polite }
  - description: strict
    vars: { user_input: x }
    assert:
      - { type: llm-rubric, value: is polite, threshold: 0.8 }
",
        );
        let (code, out, _) = eval(&[&repo.path("")]);
        assert_eq!(code, OK, "{out}");
        assert!(
            out.contains("SKIP  lenient — every assertion needs --live"),
            "{out}"
        );

        let (code, out, _) = eval(&[&repo.path(""), "--live"]);
        assert_eq!(code, INVALID, "{out}");
        assert!(out.contains("PASS  lenient"), "{out}");
        assert!(out.contains("FAIL  strict"), "{out}");
        assert!(out.contains("llm-rubric \"is polite\": meh"), "{out}");
    }
}
