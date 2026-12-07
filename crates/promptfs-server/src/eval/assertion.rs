//! Assertions: what a case checks about its output. The names are promptfoo's, so a case moves
//! between the two tools unchanged, and every type accepts promptfoo's `not-` prefix.
//!
//! A failure reason names the check and the expected value, which come from the eval file. It
//! never quotes the output: the output carries the case's variables, and only `--show-output`
//! puts it in a report (invariant 2; see D-041).

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use regex::Regex;
use serde_json::Value;

use super::spec::RawAssertion;

/// One compiled assertion: regexes and schemas are built once, when the file is loaded.
#[derive(Debug, Clone)]
pub struct Assertion {
    check: Check,
    negated: bool,
    /// Its share of the case's score when the case has a `threshold`. promptfoo's default.
    pub weight: f64,
    /// Overrides the label in reports: promptfoo's `metric`.
    metric: Option<String>,
    /// For `llm-rubric`: the grader's score at or above which the assertion passes.
    pub threshold: Option<f64>,
}

#[derive(Debug, Clone)]
enum Check {
    Equals(Value),
    Contains {
        needle: String,
        ignore_case: bool,
    },
    ContainsAny {
        needles: Vec<String>,
        ignore_case: bool,
    },
    ContainsAll {
        needles: Vec<String>,
        ignore_case: bool,
    },
    StartsWith(String),
    Regex(Regex),
    IsJson(Option<Arc<jsonschema::Validator>>),
    ContainsJson(Option<Arc<jsonschema::Validator>>),
    LlmRubric(String),
}

/// What one deterministic check concluded. A failure reason never contains the output.
pub enum Checked {
    Pass,
    Fail(String),
}

impl Assertion {
    pub(super) fn compile(raw: RawAssertion, dir: &Path) -> Result<Self, String> {
        let (negated, kind) = match raw.kind.strip_prefix("not-") {
            Some(kind) => (true, kind),
            None => (false, raw.kind.as_str()),
        };
        let value = raw.value;
        let check = match kind {
            "equals" => Check::Equals(required(value, kind)?),
            "contains" | "icontains" => Check::Contains {
                needle: text(required(value, kind)?, kind)?,
                ignore_case: kind == "icontains",
            },
            "contains-any" | "icontains-any" => Check::ContainsAny {
                needles: texts(required(value, kind)?, kind)?,
                ignore_case: kind == "icontains-any",
            },
            "contains-all" | "icontains-all" => Check::ContainsAll {
                needles: texts(required(value, kind)?, kind)?,
                ignore_case: kind == "icontains-all",
            },
            "starts-with" => Check::StartsWith(text(required(value, kind)?, kind)?),
            "regex" => {
                let pattern = text(required(value, kind)?, kind)?;
                Check::Regex(Regex::new(&pattern).map_err(|e| format!("regex: {e}"))?)
            }
            "is-json" => Check::IsJson(schema(value, dir)?),
            "contains-json" => Check::ContainsJson(schema(value, dir)?),
            "llm-rubric" if negated => return Err("llm-rubric cannot be negated".into()),
            "llm-rubric" => Check::LlmRubric(text(required(value, kind)?, kind)?),
            other => {
                return Err(format!(
                    "unknown assertion type `{other}`; supported: equals, contains, icontains, \
                     contains-any, contains-all, icontains-any, icontains-all, starts-with, \
                     regex, is-json, contains-json, llm-rubric, each with a `not-` prefix \
                     except llm-rubric"
                ));
            }
        };
        let weight = raw.weight.unwrap_or(1.0);
        if !(weight.is_finite() && weight >= 0.0) {
            return Err("weight must be zero or more".into());
        }
        if let Some(t) = raw.threshold
            && !(0.0..=1.0).contains(&t)
        {
            return Err("threshold must be between 0 and 1".into());
        }
        Ok(Self {
            check,
            negated,
            weight,
            metric: raw.metric,
            threshold: raw.threshold,
        })
    }

    pub fn needs_grader(&self) -> bool {
        matches!(self.check, Check::LlmRubric(_))
    }

    /// The rubric, when this is an `llm-rubric` assertion.
    pub fn rubric(&self) -> Option<&str> {
        match &self.check {
            Check::LlmRubric(rubric) => Some(rubric),
            _ => None,
        }
    }

    /// How reports name this assertion: its `metric`, or its type and expected value.
    pub fn label(&self) -> String {
        if let Some(metric) = &self.metric {
            return metric.clone();
        }
        let not = if self.negated { "not-" } else { "" };
        let body = match &self.check {
            Check::Equals(v) => format!("equals {}", short(v)),
            Check::Contains {
                needle,
                ignore_case,
            } => {
                format!("{}contains {needle:?}", if *ignore_case { "i" } else { "" })
            }
            Check::ContainsAny {
                needles,
                ignore_case,
            } => {
                format!(
                    "{}contains-any {needles:?}",
                    if *ignore_case { "i" } else { "" }
                )
            }
            Check::ContainsAll {
                needles,
                ignore_case,
            } => {
                format!(
                    "{}contains-all {needles:?}",
                    if *ignore_case { "i" } else { "" }
                )
            }
            Check::StartsWith(prefix) => format!("starts-with {prefix:?}"),
            Check::Regex(re) => format!("regex /{}/", re.as_str()),
            Check::IsJson(schema) => {
                format!("is-json{}", if schema.is_some() { " (schema)" } else { "" })
            }
            Check::ContainsJson(schema) => {
                format!(
                    "contains-json{}",
                    if schema.is_some() { " (schema)" } else { "" }
                )
            }
            Check::LlmRubric(rubric) => format!("llm-rubric {rubric:?}"),
        };
        format!("{not}{body}")
    }

    /// Runs a deterministic check. `llm-rubric` is the runner's: it needs the grader.
    pub fn check(&self, output: &str) -> Checked {
        let (held, why_not) = self.holds(output);
        match (held, self.negated) {
            (true, false) | (false, true) => Checked::Pass,
            (false, false) => Checked::Fail(why_not),
            (true, true) => Checked::Fail(format!(
                "expected the output not to satisfy {}",
                self.label().trim_start_matches("not-")
            )),
        }
    }

    /// Whether the un-negated check holds, and if not, why.
    fn holds(&self, output: &str) -> (bool, String) {
        match &self.check {
            Check::Equals(expected) => {
                let held = match expected {
                    Value::String(s) => output == s,
                    // promptfoo compares a non-string expected value as JSON.
                    other => serde_json::from_str::<Value>(output).is_ok_and(|v| &v == other),
                };
                (held, format!("output does not equal {}", short(expected)))
            }
            Check::Contains {
                needle,
                ignore_case,
            } => (
                contains(output, needle, *ignore_case),
                format!("output does not contain {needle:?}"),
            ),
            Check::ContainsAny {
                needles,
                ignore_case,
            } => (
                needles.iter().any(|n| contains(output, n, *ignore_case)),
                format!("output contains none of {needles:?}"),
            ),
            Check::ContainsAll {
                needles,
                ignore_case,
            } => {
                let missing: Vec<_> = needles
                    .iter()
                    .filter(|n| !contains(output, n, *ignore_case))
                    .collect();
                (missing.is_empty(), format!("output is missing {missing:?}"))
            }
            Check::StartsWith(prefix) => (
                output.starts_with(prefix.as_str()),
                format!("output does not start with {prefix:?}"),
            ),
            Check::Regex(re) => (
                re.is_match(output),
                format!("output does not match /{}/", re.as_str()),
            ),
            Check::IsJson(schema) => match serde_json::from_str::<Value>(output) {
                Ok(value) => validate(schema.as_deref(), &value),
                Err(e) => (false, format!("output is not JSON ({e})")),
            },
            Check::ContainsJson(schema) => match first_json(output) {
                Some(value) => validate(schema.as_deref(), &value),
                None => (false, "output contains no JSON object or array".into()),
            },
            Check::LlmRubric(_) => unreachable!("llm-rubric is graded by the runner"),
        }
    }
}

fn required(value: Option<Value>, kind: &str) -> Result<Value, String> {
    value.ok_or_else(|| format!("{kind} needs a `value`"))
}

/// A scalar as text: YAML turns `value: 42` into a number, and `contains 42` means the digits.
fn text(value: Value, kind: &str) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!("{kind} needs a string `value`")),
    }
}

fn texts(value: Value, kind: &str) -> Result<Vec<String>, String> {
    match value {
        Value::Array(items) if !items.is_empty() => {
            items.into_iter().map(|item| text(item, kind)).collect()
        }
        _ => Err(format!("{kind} needs a non-empty list as `value`")),
    }
}

/// An inline JSON Schema, or `file://path` relative to the eval file. Remote `$ref`s are not
/// fetched: the validator is built without its HTTP resolver.
fn schema(value: Option<Value>, dir: &Path) -> Result<Option<Arc<jsonschema::Validator>>, String> {
    let schema = match value {
        None => return Ok(None),
        Some(Value::String(reference)) => {
            let Some(relative) = reference.strip_prefix("file://") else {
                return Err("a schema is an object or `file://path`".into());
            };
            let file = dir.join(relative);
            let text =
                std::fs::read_to_string(&file).map_err(|e| format!("schema {relative}: {e}"))?;
            serde_json::from_str(&text).map_err(|e| format!("schema {relative}: {e}"))?
        }
        Some(inline @ Value::Object(_)) => inline,
        Some(_) => return Err("a schema is an object or `file://path`".into()),
    };
    let validator =
        jsonschema::validator_for(&schema).map_err(|e| format!("invalid JSON Schema: {e}"))?;
    Ok(Some(Arc::new(validator)))
}

/// Names where the output breaks the schema by JSON pointer and keyword, never by value: the
/// validator's own messages quote the offending value.
fn validate(schema: Option<&jsonschema::Validator>, value: &Value) -> (bool, String) {
    let Some(schema) = schema else {
        return (true, String::new());
    };
    let mut reason = String::new();
    for (n, error) in schema.iter_errors(value).enumerate() {
        if n == 3 {
            reason.push_str("; …");
            break;
        }
        if n > 0 {
            reason.push_str("; ");
        }
        let at = error.instance_path().to_string();
        let keyword = error
            .schema_path()
            .to_string()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        let _ = write!(
            reason,
            "{} fails `{keyword}`",
            if at.is_empty() { "/" } else { &at }
        );
    }
    if reason.is_empty() {
        (true, reason)
    } else {
        (false, format!("output does not match the schema: {reason}"))
    }
}

fn contains(haystack: &str, needle: &str, ignore_case: bool) -> bool {
    if ignore_case {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    } else {
        haystack.contains(needle)
    }
}

/// The first JSON object or array embedded in `text`, as promptfoo's `contains-json` finds it:
/// models wrap JSON in prose and code fences.
fn first_json(text: &str) -> Option<Value> {
    text.char_indices()
        .filter(|(_, c)| *c == '{' || *c == '[')
        .find_map(|(start, _)| {
            let mut stream =
                serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
            stream.next().and_then(Result::ok)
        })
}

/// An expected value for a label: from the eval file, so it may be shown, but kept short.
fn short(value: &Value) -> String {
    const LIMIT: usize = 60;
    let text = value.to_string();
    match text.char_indices().nth(LIMIT) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "CARD-4111";

    fn assertion(kind: &str, value: Value) -> Assertion {
        Assertion::compile(
            RawAssertion {
                kind: kind.into(),
                value: Some(value),
                threshold: None,
                weight: None,
                metric: None,
            },
            Path::new("."),
        )
        .unwrap()
    }

    fn passes(kind: &str, value: Value, output: &str) -> bool {
        matches!(assertion(kind, value).check(output), Checked::Pass)
    }

    #[test]
    fn substring_checks() {
        assert!(passes("contains", "billing".into(), "Category: billing"));
        assert!(!passes("contains", "Billing".into(), "Category: billing"));
        assert!(passes("icontains", "Billing".into(), "Category: billing"));
        assert!(passes(
            "contains-any",
            serde_json::json!(["x", "bill"]),
            "billing"
        ));
        assert!(!passes(
            "contains-all",
            serde_json::json!(["x", "bill"]),
            "billing"
        ));
        assert!(passes("starts-with", "Cat".into(), "Category"));
        assert!(passes("contains", 42.into(), "answer: 42"));
    }

    #[test]
    fn the_not_prefix_inverts_any_check() {
        assert!(passes("not-contains", "refund".into(), "Category: billing"));
        assert!(!passes("not-regex", "^Cat".into(), "Category"));
    }

    #[test]
    fn equals_compares_text_or_json() {
        assert!(passes("equals", "billing".into(), "billing"));
        assert!(passes(
            "equals",
            serde_json::json!({"a": 1}),
            "{ \"a\" : 1 }"
        ));
        assert!(!passes("equals", serde_json::json!({"a": 1}), "{\"a\": 2}"));
    }

    #[test]
    fn is_json_validates_against_a_schema() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["label"],
            "properties": { "label": { "enum": ["billing", "shipping"] } }
        });
        assert!(passes("is-json", schema.clone(), r#"{"label": "billing"}"#));
        assert!(!passes("is-json", schema, r#"{"label": "refunds"}"#));
    }

    #[test]
    fn contains_json_finds_json_inside_prose() {
        let a = assertion("contains-json", serde_json::json!({ "required": ["ok"] }));
        assert!(matches!(
            a.check("Sure! ```json\n{\"ok\": true}\n```"),
            Checked::Pass
        ));
        assert!(matches!(a.check("no json here"), Checked::Fail(_)));
    }

    #[test]
    fn a_failure_reason_never_quotes_the_output() {
        let schema = serde_json::json!({ "properties": { "card": { "type": "integer" } } });
        let cases = [
            assertion("equals", "billing".into()),
            assertion("contains", "billing".into()),
            assertion("regex", "^billing$".into()),
            assertion("is-json", schema),
            assertion("not-contains", "CARD".into()),
        ];
        let output = format!(r#"{{"card": "{SECRET}"}}"#);
        for a in &cases {
            let Checked::Fail(reason) = a.check(&output) else {
                panic!("{} should fail", a.label());
            };
            assert!(!reason.contains(SECRET), "{}: {reason}", a.label());
        }
    }

    #[test]
    fn a_bad_regex_fails_at_load() {
        let error = Assertion::compile(
            RawAssertion {
                kind: "regex".into(),
                value: Some("(".into()),
                threshold: None,
                weight: None,
                metric: None,
            },
            Path::new("."),
        )
        .unwrap_err();
        assert!(error.starts_with("regex:"), "{error}");
    }
}
