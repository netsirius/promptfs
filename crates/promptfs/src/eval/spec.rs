//! The `<name>.eval.yaml` format: what an author writes next to a prompt. Parsed and checked
//! here, once, so that a typo in an assertion fails the whole file with its path before any
//! case runs — never as a case that silently passes.
//!
//! The test-case shape is promptfoo's (`description`, `vars`, `assert`, `threshold`, and a
//! file-level `defaultTest`), so cases move between the two tools by copy and paste. See D-041
//! for what is deliberately not supported.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::assertion::Assertion;

/// A command provider that does not answer within this is killed and its case errors. Long
/// enough for a slow model; short enough that a hung script does not hold a CI runner for hours.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// One parsed, validated eval file.
#[derive(Debug)]
pub struct Suite {
    pub cases: Vec<Case>,
    pub grader: Option<Provider>,
}

/// One test case, with `defaultTest` already merged in.
#[derive(Debug)]
pub struct Case {
    pub name: String,
    pub vars: Map<String, Value>,
    pub assertions: Vec<Assertion>,
    pub threshold: Option<f64>,
    pub provider: Provider,
}

/// What produces the output a case's assertions check.
#[derive(Debug, Clone, PartialEq)]
pub enum Provider {
    /// The rendered prompt itself: promptfoo's `echo`. No process, no network.
    Echo,
    /// A program that reads one JSON request on stdin and prints the output on stdout. An argv
    /// list, never a shell string: nothing in it is ever interpreted by a shell.
    Command {
        argv: Vec<String>,
        timeout: Duration,
    },
}

// ── raw YAML shapes ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSuite {
    /// For the author, as in promptfoo. Never interpreted.
    #[serde(default, rename = "description")]
    _description: Option<String>,
    #[serde(default)]
    provider: Option<RawProvider>,
    #[serde(default)]
    grader: Option<RawProvider>,
    #[serde(default, rename = "defaultTest")]
    default_test: Option<RawDefaultTest>,
    tests: Vec<RawCase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaultTest {
    #[serde(default)]
    vars: Map<String, Value>,
    #[serde(default, rename = "assert")]
    assertions: Vec<RawAssertion>,
    #[serde(default)]
    threshold: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCase {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    vars: Map<String, Value>,
    #[serde(default, rename = "assert")]
    assertions: Vec<RawAssertion>,
    #[serde(default)]
    threshold: Option<f64>,
    #[serde(default)]
    provider: Option<RawProvider>,
    /// Free-form, for the author and for tools that read the same file. Never interpreted.
    #[serde(default, rename = "metadata")]
    _metadata: Option<Value>,
}

/// One assertion as written. `deny_unknown_fields` matters most here: promptfoo's `transform`
/// or `rubricPrompt` change what is checked, and ignoring them would report a pass for a check
/// that never ran.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawAssertion {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub threshold: Option<f64>,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub metric: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawProvider {
    Name(String),
    Command {
        command: Vec<String>,
        #[serde(default)]
        timeout_seconds: Option<u64>,
    },
}

// ── loading ─────────────────────────────────────────────────────────────────────────────

/// Parses and validates one eval file. `path` is the name every error carries; `dir` is the
/// directory `file://` references resolve against.
pub fn parse(path: &str, dir: &Path, source: &str) -> Result<Suite, String> {
    // serde_yaml_ng's message carries the line and column; it quotes keys, never values.
    let raw: RawSuite = serde_yaml_ng::from_str(source).map_err(|e| format!("{path}: {e}"))?;

    let file_provider = match raw.provider {
        Some(p) => provider(p).map_err(|e| format!("{path}: provider: {e}"))?,
        None => Provider::Echo,
    };
    let grader = match raw.grader {
        Some(p) => match provider(p).map_err(|e| format!("{path}: grader: {e}"))? {
            Provider::Echo => return Err(format!("{path}: grader: must be a command")),
            command => Some(command),
        },
        None => None,
    };

    let defaults = raw.default_test.unwrap_or(RawDefaultTest {
        vars: Map::new(),
        assertions: Vec::new(),
        threshold: None,
    });
    let mut default_assertions = Vec::new();
    for (index, raw) in defaults.assertions.into_iter().enumerate() {
        let assertion = Assertion::compile(raw, dir)
            .map_err(|e| format!("{path}: defaultTest, assertion {}: {e}", index + 1))?;
        default_assertions.push(assertion);
    }

    if raw.tests.is_empty() {
        return Err(format!("{path}: tests: has no cases"));
    }
    let mut cases = Vec::with_capacity(raw.tests.len());
    for (index, case) in raw.tests.into_iter().enumerate() {
        let name = case
            .description
            .clone()
            .unwrap_or_else(|| format!("case {}", index + 1));
        let at = format!("{path}: test {} ({name})", index + 1);

        let mut vars = defaults.vars.clone();
        vars.extend(case.vars);

        // promptfoo's order: the file's default assertions first, then the case's own.
        let mut assertions = default_assertions.clone();
        for (n, raw) in case.assertions.into_iter().enumerate() {
            let assertion = Assertion::compile(raw, dir)
                .map_err(|e| format!("{at}, assertion {}: {e}", n + 1))?;
            assertions.push(assertion);
        }

        let threshold = case.threshold.or(defaults.threshold);
        if let Some(t) = threshold
            && !(0.0..=1.0).contains(&t)
        {
            return Err(format!("{at}: threshold must be between 0 and 1"));
        }
        let provider = match case.provider {
            Some(p) => provider(p).map_err(|e| format!("{at}: provider: {e}"))?,
            None => file_provider.clone(),
        };
        if grader.is_none() && assertions.iter().any(Assertion::needs_grader) {
            return Err(format!(
                "{at}: llm-rubric needs a `grader:` command in the file"
            ));
        }
        cases.push(Case {
            name,
            vars,
            assertions,
            threshold,
            provider,
        });
    }

    Ok(Suite { cases, grader })
}

fn provider(raw: RawProvider) -> Result<Provider, String> {
    match raw {
        RawProvider::Name(name) if name == "echo" => Ok(Provider::Echo),
        RawProvider::Name(name) => Err(format!(
            "unknown provider `{name}`: use `echo` or `{{ command: [program, args...] }}`"
        )),
        RawProvider::Command {
            command,
            timeout_seconds,
        } => {
            if command.first().is_none_or(|program| program.is_empty()) {
                return Err("command must name a program".into());
            }
            Ok(Provider::Command {
                argv: command,
                timeout: timeout_seconds.map_or(DEFAULT_TIMEOUT, Duration::from_secs),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(source: &str) -> Result<Suite, String> {
        parse("prompts/x/y.eval.yaml", Path::new("."), source)
    }

    #[test]
    fn default_test_vars_merge_under_the_case_and_its_assertions_come_first() {
        let suite = parse_str(
            "defaultTest:\n  vars: { lang: en, tone: dry }\n  assert:\n    - { type: contains, value: a }\ntests:\n  - vars: { tone: warm }\n    assert:\n      - { type: contains, value: b }\n",
        )
        .unwrap();
        let case = &suite.cases[0];
        assert_eq!(case.vars["lang"], "en");
        assert_eq!(case.vars["tone"], "warm");
        let labels: Vec<_> = case.assertions.iter().map(|a| a.label()).collect();
        assert_eq!(labels, ["contains \"a\"", "contains \"b\""]);
        assert_eq!(case.name, "case 1");
        assert_eq!(case.provider, Provider::Echo);
    }

    #[test]
    fn an_unknown_assertion_field_fails_the_file() {
        let error = parse_str(
            "tests:\n  - assert:\n      - { type: contains, value: a, transform: output.trim() }\n",
        )
        .unwrap_err();
        assert!(error.contains("transform"), "{error}");
    }

    #[test]
    fn an_unknown_assertion_type_names_the_case_and_the_assertion() {
        let error = parse_str(
            "tests:\n  - description: greets\n    assert:\n      - { type: contains, value: a }\n      - { type: javascript, value: 'true' }\n",
        )
        .unwrap_err();
        assert!(
            error.starts_with("prompts/x/y.eval.yaml: test 1 (greets), assertion 2:"),
            "{error}"
        );
        assert!(error.contains("javascript"), "{error}");
    }

    #[test]
    fn llm_rubric_without_a_grader_fails_the_file() {
        let error =
            parse_str("tests:\n  - assert:\n      - { type: llm-rubric, value: is polite }\n")
                .unwrap_err();
        assert!(error.contains("grader"), "{error}");
    }

    #[test]
    fn a_command_provider_is_an_argv_list_with_a_timeout() {
        let suite = parse_str(
            "provider: { command: [python3, call.py], timeout_seconds: 5 }\ntests:\n  - vars: {}\n  - provider: echo\n",
        )
        .unwrap();
        assert_eq!(
            suite.cases[0].provider,
            Provider::Command {
                argv: vec!["python3".into(), "call.py".into()],
                timeout: Duration::from_secs(5)
            }
        );
        assert_eq!(suite.cases[1].provider, Provider::Echo);
    }

    #[test]
    fn a_yaml_error_carries_the_path_and_line() {
        let error = parse_str("tests:\n  - vars: [\n").unwrap_err();
        assert!(error.starts_with("prompts/x/y.eval.yaml:"), "{error}");
        assert!(error.contains("line"), "{error}");
    }
}
