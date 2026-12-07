//! End-to-end through `cli::run`: two real trees on disk, the real core render and eval.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::cli::{INVALID, OK, USAGE_ERROR, run};

const CLASSIFIER: &str = "---
name: classifier
model: gpt-4o-mini
inputs:
  - user_input
---
Classify the request into billing or shipping.
Request: {{ user_input }}
";

const CASES: &str = "tests:
  - description: refund
    vars:
      user_input: I want my money back
    assert:
      - type: contains
        value: billing
";

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "promptfs-diff-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// A base and a head, both holding the classifier and its cases.
    fn pair() -> (Self, Self) {
        let (base, head) = (Self::new(), Self::new());
        for tree in [&base, &head] {
            tree.write("prompts/support/classifier.prompt.md", CLASSIFIER)
                .write("prompts/support/classifier.eval.yaml", CASES);
        }
        (base, head)
    }

    fn write(&self, path: &str, content: &str) -> &Self {
        let file = self.0.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
        self
    }

    fn remove(&self, path: &str) {
        fs::remove_file(self.0.join(path)).unwrap();
    }

    fn root(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn diff(base: &Dir, head: &Dir) -> (i32, String, String) {
    let args = vec!["diff".to_string(), base.root(), head.root()];
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(&args, &mut &b""[..], &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn a_reworded_prompt_shows_the_render_diff_of_each_case() {
    let (base, head) = Dir::pair();
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER.replace("Classify the request", "Sort the request"),
    );
    let (code, report, _) = diff(&base, &head);
    assert_eq!(code, OK, "{report}");
    assert!(report.starts_with(super::MARKER));
    assert!(report.contains("### `support/classifier` · changed"));
    assert!(
        report.contains("| refund | PASS | PASS | changed |"),
        "{report}"
    );
    assert!(report.contains("-Classify the request into billing or shipping."));
    assert!(report.contains("+Sort the request into billing or shipping."));
}

#[test]
fn a_case_that_passed_on_the_base_and_fails_on_the_head_blocks() {
    let (base, head) = Dir::pair();
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER.replace("billing or shipping", "refunds or shipping"),
    );
    let (code, report, headline) = diff(&base, &head);
    assert_eq!(code, INVALID);
    assert!(
        report.contains("| refund | PASS | **FAIL** ⚠️ |"),
        "{report}"
    );
    assert!(headline.contains("1 case regressed"), "{headline}");
}

#[test]
fn changed_settings_are_listed_by_name() {
    let (base, head) = Dir::pair();
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER.replace(
            "model: gpt-4o-mini",
            "model: gpt-4.1-mini\ntemperature: 0.2\nconfig:\n  max_tokens: 64",
        ),
    );
    let (_, report, _) = diff(&base, &head);
    assert!(
        report.contains("`model`: `gpt-4o-mini` → `gpt-4.1-mini`"),
        "{report}"
    );
    assert!(report.contains("`temperature`: unset → `0.2`"));
    assert!(report.contains("`config.max_tokens`: unset → `64`"));
    assert!(report.contains("| refund | PASS | PASS | unchanged |"));
}

#[test]
fn a_new_input_renders_against_a_base_that_cannot() {
    let (base, head) = Dir::pair();
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER
            .replace("  - user_input", "  - user_input\n  - tier")
            .replace("Request:", "Tier: {{ tier }}\nRequest:"),
    )
    .write(
        "prompts/support/classifier.eval.yaml",
        &CASES.replace("      user_input:", "      tier: gold\n      user_input:"),
    );
    let (code, report, _) = diff(&base, &head);
    assert_eq!(code, OK, "{report}");
    assert!(report.contains("`inputs`: `user_input` → `user_input`, `tier`"));
    assert!(report.contains("+Tier: gold"), "{report}");
    // The base side renders, because the base ignores the extra variable.
    assert!(report.contains("| refund | PASS | PASS | changed |"));
}

#[test]
fn a_base_without_prompts_makes_every_prompt_new() {
    let (base, head) = (Dir::new(), Dir::pair().1);
    let (code, report, _) = diff(&base, &head);
    assert_eq!(code, OK, "{report}");
    assert!(report.contains("### `support/classifier` · added"));
    assert!(report.contains("| refund | — | PASS | new |"));
    assert!(report.contains("Request: I want my money back"));
}

#[test]
fn a_head_that_does_not_compile_is_named_by_file_and_blocks() {
    let (base, head) = Dir::pair();
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER.replace("{{ user_input }}", "{{ user_input "),
    );
    let (code, report, _) = diff(&base, &head);
    assert_eq!(code, INVALID);
    assert!(
        report.contains("❌ Does not compile: `prompt file prompts/support/classifier.prompt.md")
    );
}

#[test]
fn nothing_changed_says_so() {
    let (base, head) = Dir::pair();
    let (code, report, _) = diff(&base, &head);
    assert_eq!(code, OK);
    assert!(report.contains("No prompt, eval case or `.promptfs/deployments.yaml` changed"));
}

#[test]
fn a_removed_prompt_is_listed() {
    let (base, head) = Dir::pair();
    base.write(
        "prompts/support/greeter.prompt.md",
        "---\nname: greeter\n---\nHi\n",
    );
    let (_, report, headline) = diff(&base, &head);
    assert!(report.contains("### `support/greeter` · removed"));
    assert!(headline.contains("1 removed"));
}

#[test]
fn a_deployments_change_is_shown_as_a_diff() {
    let (base, head) = Dir::pair();
    let deployments = "deployments:
  support/classifier:
    environments:
      production:
        strategy: weighted
        targets:
          - ref: tags/v1
            weight: 100
";
    base.write(".promptfs/deployments.yaml", deployments);
    head.write(
        ".promptfs/deployments.yaml",
        &deployments.replace(
            "weight: 100",
            "weight: 90\n          - ref: tags/v2\n            weight: 10",
        ),
    );
    let (code, report, _) = diff(&base, &head);
    assert_eq!(code, OK, "{report}");
    assert!(report.contains("### `.promptfs/deployments.yaml`"));
    assert!(report.contains("+          - ref: tags/v2"), "{report}");
}

#[test]
fn a_prompt_without_cases_points_at_the_eval_file() {
    let (base, head) = Dir::pair();
    head.remove("prompts/support/classifier.eval.yaml");
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER.replace("Classify", "Sort"),
    );
    let (_, report, _) = diff(&base, &head);
    assert!(report.contains("No `prompts/support/classifier.eval.yaml` next to it"));
}

#[test]
fn backticks_in_a_prompt_cannot_close_the_code_block() {
    let (base, head) = Dir::pair();
    head.write(
        "prompts/support/classifier.prompt.md",
        &CLASSIFIER.replace("Request:", "Answer in ```json``` billing.\nRequest:"),
    );
    let (_, report, _) = diff(&base, &head);
    assert!(report.contains("````diff\n"), "{report}");
}

#[test]
fn diff_needs_two_trees_and_a_head_with_prompts() {
    let (base, _) = Dir::pair();
    let args = vec!["diff".to_string(), base.root()];
    let code = run(&args, &mut &b""[..], &mut Vec::new(), &mut Vec::new());
    assert_eq!(code, USAGE_ERROR);
    let empty = Dir::new();
    let (code, _, err) = diff(&base, &empty);
    assert_eq!(code, USAGE_ERROR);
    assert!(err.contains("has no prompts/ directory"));
}
