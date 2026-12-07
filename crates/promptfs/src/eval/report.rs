//! What `eval` concluded, and the three ways it says so: a human summary, JUnit XML for CI test
//! tabs, and CTRF JSON for tools that read one JSON shape from every test runner. Both machine
//! formats are existing standards so that no CI integration of ours is needed (D-041).
//!
//! The output under test appears only with `--show-output`: it carries the case's variables.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Passed,
    Failed,
    /// Could not be judged: the render failed, a provider crashed, the grader made no sense.
    Errored,
    /// Needs `--live`, which was not given.
    Skipped,
}

impl Status {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Passed => "PASS",
            Self::Failed => "FAIL",
            Self::Errored => "ERROR",
            Self::Skipped => "SKIP",
        }
    }

    /// CTRF has no "errored": an error is a failure whose `message` says why.
    fn ctrf(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed | Self::Errored => "failed",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug)]
pub struct AssertionResult {
    pub label: String,
    pub status: Status,
    pub score: Option<f64>,
    pub reason: Option<String>,
}

#[derive(Debug)]
pub struct CaseResult {
    pub name: String,
    pub status: Status,
    pub duration: Duration,
    /// The weighted score, when the case has a `threshold`.
    pub score: Option<f64>,
    /// Why the case did not pass, in one line.
    pub message: Option<String>,
    pub assertions: Vec<AssertionResult>,
    /// Present only under `--show-output`.
    pub output: Option<String>,
}

#[derive(Debug)]
pub struct SuiteResult {
    /// The prompt's address, `<namespace>/<name>`.
    pub prompt: String,
    /// The eval file, repo-relative.
    pub file: String,
    pub cases: Vec<CaseResult>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub passed: usize,
    pub failed: usize,
    pub errored: usize,
    pub skipped: usize,
}

impl Counts {
    pub fn of<'a>(cases: impl IntoIterator<Item = &'a CaseResult>) -> Self {
        let mut counts = Self::default();
        for case in cases {
            match case.status {
                Status::Passed => counts.passed += 1,
                Status::Failed => counts.failed += 1,
                Status::Errored => counts.errored += 1,
                Status::Skipped => counts.skipped += 1,
            }
        }
        counts
    }

    pub fn total(self) -> usize {
        self.passed + self.failed + self.errored + self.skipped
    }

    pub fn ok(self) -> bool {
        self.failed == 0 && self.errored == 0
    }
}

pub struct Run {
    pub suites: Vec<SuiteResult>,
    pub started: SystemTime,
    pub duration: Duration,
}

impl Run {
    pub fn counts(&self) -> Counts {
        Counts::of(self.suites.iter().flat_map(|s| &s.cases))
    }
}

// ── text ────────────────────────────────────────────────────────────────────────────────

pub fn text(run: &Run) -> String {
    let mut out = String::new();
    for suite in &run.suites {
        let _ = writeln!(out, "{}  ({})", suite.prompt, suite.file);
        for case in &suite.cases {
            let _ = write!(out, "  {:<5} {}", case.status.word(), case.name);
            if let Some(score) = case.score {
                let _ = write!(out, "  [score {score:.2}]");
            }
            if case.status == Status::Skipped
                && let Some(message) = &case.message
            {
                let _ = write!(out, " — {message}");
            }
            out.push('\n');
            if matches!(case.status, Status::Failed | Status::Errored) {
                if let Some(message) = &case.message {
                    let _ = writeln!(out, "        {message}");
                }
                for assertion in &case.assertions {
                    if let (Status::Failed | Status::Errored, Some(reason)) =
                        (assertion.status, &assertion.reason)
                    {
                        let _ = writeln!(out, "        ✗ {}: {reason}", assertion.label);
                    }
                }
            }
            if let Some(output) = &case.output {
                let _ = writeln!(out, "        output:");
                for line in output.lines() {
                    let _ = writeln!(out, "          {line}");
                }
            }
        }
    }
    let c = run.counts();
    let _ = writeln!(
        out,
        "eval: {} passed, {} failed, {} errored, {} skipped in {:.2}s",
        c.passed,
        c.failed,
        c.errored,
        c.skipped,
        run.duration.as_secs_f64()
    );
    out
}

// ── JUnit XML ───────────────────────────────────────────────────────────────────────────

/// The de facto JUnit schema every CI reads: one `<testsuite>` per prompt, one `<testcase>`
/// per case, `<failure>`, `<error>` and `<skipped>` children.
pub fn junit(run: &Run) -> String {
    let c = run.counts();
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        xml,
        "<testsuites name=\"promptfs eval\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"{:.3}\">",
        c.total(),
        c.failed,
        c.errored,
        c.skipped,
        run.duration.as_secs_f64()
    );
    for suite in &run.suites {
        let s = Counts::of(&suite.cases);
        let time: Duration = suite.cases.iter().map(|case| case.duration).sum();
        let _ = writeln!(
            xml,
            "  <testsuite name=\"{}\" file=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"{:.3}\">",
            escape(&suite.prompt),
            escape(&suite.file),
            s.total(),
            s.failed,
            s.errored,
            s.skipped,
            time.as_secs_f64()
        );
        for case in &suite.cases {
            let _ = write!(
                xml,
                "    <testcase name=\"{}\" classname=\"{}\" file=\"{}\" time=\"{:.3}\"",
                escape(&case.name),
                escape(&suite.prompt),
                escape(&suite.file),
                case.duration.as_secs_f64()
            );
            let message = escape(case.message.as_deref().unwrap_or_default());
            let details = escape(&details(case));
            let child = match case.status {
                Status::Passed => None,
                Status::Failed => Some(format!(
                    "<failure message=\"{message}\" type=\"assertion\">{details}</failure>"
                )),
                Status::Errored => Some(format!(
                    "<error message=\"{message}\" type=\"error\">{details}</error>"
                )),
                Status::Skipped => Some(format!("<skipped message=\"{message}\"/>")),
            };
            let output = case
                .output
                .as_deref()
                .map(|o| format!("<system-out>{}</system-out>", escape(o)));
            if child.is_none() && output.is_none() {
                xml.push_str("/>\n");
                continue;
            }
            xml.push_str(">\n");
            for element in child.into_iter().chain(output) {
                let _ = writeln!(xml, "      {element}");
            }
            xml.push_str("    </testcase>\n");
        }
        xml.push_str("  </testsuite>\n");
    }
    xml.push_str("</testsuites>\n");
    xml
}

/// One line per assertion that did not pass.
fn details(case: &CaseResult) -> String {
    let mut lines = String::new();
    for assertion in &case.assertions {
        if let (Status::Failed | Status::Errored, Some(reason)) =
            (assertion.status, &assertion.reason)
        {
            let _ = writeln!(lines, "{}: {reason}", assertion.label);
        }
    }
    lines
}

/// XML-escapes `text`, and drops the control characters XML 1.0 cannot carry at all: a model's
/// output can contain them, and one would make the whole report unparseable.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

// ── CTRF JSON ───────────────────────────────────────────────────────────────────────────

/// A Common Test Report Format document (ctrf.io). Assertion detail goes under each test's
/// `extra`, which CTRF reserves for tool-specific data.
pub fn ctrf(run: &Run) -> Value {
    let c = run.counts();
    let start = millis(run.started);
    let stop = start + run.duration.as_millis() as u64;
    let tests: Vec<Value> = run
        .suites
        .iter()
        .flat_map(|suite| {
            suite.cases.iter().map(move |case| {
                let assertions: Vec<Value> = case
                    .assertions
                    .iter()
                    .map(|a| {
                        json!({
                            "label": a.label,
                            "status": a.status.ctrf(),
                            "score": a.score,
                            "reason": a.reason,
                        })
                    })
                    .collect();
                let mut extra = json!({
                    "prompt": suite.prompt,
                    "errored": case.status == Status::Errored,
                    "score": case.score,
                    "assertions": assertions,
                });
                if let Some(output) = &case.output {
                    extra["output"] = output.clone().into();
                }
                let mut test = json!({
                    "name": case.name,
                    "status": case.status.ctrf(),
                    "duration": case.duration.as_millis() as u64,
                    "suite": suite.prompt,
                    "filePath": suite.file,
                    "extra": extra,
                });
                if let Some(message) = &case.message {
                    test["message"] = message.clone().into();
                }
                test
            })
        })
        .collect();
    json!({
        "reportFormat": "CTRF",
        "specVersion": "0.0.0",
        "results": {
            "tool": { "name": "promptfs eval", "version": env!("CARGO_PKG_VERSION") },
            "summary": {
                "tests": c.total(),
                "passed": c.passed,
                "failed": c.failed + c.errored,
                "skipped": c.skipped,
                "pending": 0,
                "other": 0,
                "start": start,
                "stop": stop,
            },
            "tests": tests,
        }
    })
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Run {
        Run {
            started: UNIX_EPOCH + Duration::from_secs(1_000),
            duration: Duration::from_millis(250),
            suites: vec![SuiteResult {
                prompt: "support/classifier".into(),
                file: "prompts/support/classifier.eval.yaml".into(),
                cases: vec![
                    CaseResult {
                        name: "billing <question>".into(),
                        status: Status::Passed,
                        duration: Duration::from_millis(1),
                        score: None,
                        message: None,
                        assertions: vec![],
                        output: None,
                    },
                    CaseResult {
                        name: "refund".into(),
                        status: Status::Failed,
                        duration: Duration::from_millis(2),
                        score: None,
                        message: Some("1 of 1 assertions failed".into()),
                        assertions: vec![AssertionResult {
                            label: "contains \"refund\"".into(),
                            status: Status::Failed,
                            score: Some(0.0),
                            reason: Some("output does not contain \"refund\"".into()),
                        }],
                        output: Some("bad \u{1} byte & more".into()),
                    },
                    CaseResult {
                        name: "live".into(),
                        status: Status::Skipped,
                        duration: Duration::ZERO,
                        score: None,
                        message: Some("needs --live".into()),
                        assertions: vec![],
                        output: None,
                    },
                ],
            }],
        }
    }

    #[test]
    fn junit_counts_and_escapes() {
        let xml = junit(&run());
        assert!(xml.contains(
            "<testsuites name=\"promptfs eval\" tests=\"3\" failures=\"1\" errors=\"0\" skipped=\"1\""
        ));
        assert!(xml.contains("name=\"billing &lt;question&gt;\""));
        assert!(xml.contains("<failure message=\"1 of 1 assertions failed\""));
        assert!(xml.contains("<skipped message=\"needs --live\"/>"));
        assert!(xml.contains("<system-out>bad  byte &amp; more</system-out>"));
        assert!(!xml.contains('\u{1}'));
    }

    #[test]
    fn ctrf_has_the_required_shape() {
        let report = ctrf(&run());
        assert_eq!(report["reportFormat"], "CTRF");
        let summary = &report["results"]["summary"];
        assert_eq!(summary["tests"], 3);
        assert_eq!(summary["passed"], 1);
        assert_eq!(summary["failed"], 1);
        assert_eq!(summary["skipped"], 1);
        assert_eq!(summary["stop"], 1_000_250);
        let tests = report["results"]["tests"].as_array().unwrap();
        assert_eq!(tests[1]["status"], "failed");
        assert_eq!(
            tests[1]["extra"]["assertions"][0]["label"],
            "contains \"refund\""
        );
    }

    #[test]
    fn text_explains_failures_and_skips() {
        let text = text(&run());
        assert!(text.contains("  FAIL  refund\n"));
        assert!(text.contains("✗ contains \"refund\": output does not contain \"refund\""));
        assert!(text.contains("  SKIP  live — needs --live"));
        assert!(text.ends_with("eval: 1 passed, 1 failed, 0 errored, 1 skipped in 0.25s\n"));
    }
}
