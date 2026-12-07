//! Alertmanager's webhook payload, turned into rollbacks.
//!
//! Framework-free on purpose: the HTTP handler authenticates the bearer token, hands over the
//! body and the environment that token is scoped to (D-026), and answers with
//! [`Report::http_status`] and [`Report::to_json`]. Grafana's webhook contact point sends the
//! same shape (with `version: "1"` and extra fields), and so can a Datadog webhook with a
//! custom payload, so the parser ignores what it does not use. See D-042.

use std::collections::HashMap;

use promptfs_core::GitRef;
use serde::Deserialize;
use thiserror::Error;

use super::{Executor, Operation, Outcome, Request, Scope};

/// Label names, in the form Prometheus writes OTel attributes without UTF-8 names (`.` → `_`).
/// The dotted D-038 spelling is accepted too, for Prometheus 3 with UTF-8 names and Grafana.
pub const PROMPT_LABEL: &str = "promptfs_prompt";
pub const ENVIRONMENT_LABEL: &str = "promptfs_environment";
pub const REF_LABEL: &str = "promptfs_ref";
pub const ACTION_LABEL: &str = "promptfs_action";

#[derive(Debug, Error, PartialEq)]
pub enum WebhookError {
    #[error("not an Alertmanager webhook payload: {0}")]
    Malformed(String),
    /// The token is scoped to one environment and an alert names another: nothing runs, not
    /// even the alerts that were in scope.
    #[error("token is scoped to {allowed}, alert targets {requested}")]
    Forbidden { allowed: String, requested: String },
}

impl WebhookError {
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Malformed(_) => 400,
            Self::Forbidden { .. } => 403,
        }
    }
}

#[derive(Deserialize)]
struct Payload {
    alerts: Vec<Alert>,
    #[serde(rename = "externalURL", default)]
    external_url: Option<String>,
}

#[derive(Deserialize)]
struct Alert {
    status: String,
    #[serde(default)]
    labels: HashMap<String, String>,
    #[serde(default)]
    annotations: HashMap<String, String>,
    #[serde(rename = "generatorURL", default)]
    generator_url: Option<String>,
}

impl Alert {
    fn label(&self, name: &str) -> Option<&str> {
        let dotted = name.replacen('_', ".", 1);
        self.labels
            .get(name)
            .or_else(|| self.labels.get(&dotted))
            .map(String::as_str)
    }
}

/// What happened to one alert.
#[derive(Debug, PartialEq)]
pub enum AlertResult {
    /// Resolved, or carries no `promptfs_prompt`: one receiver may serve unrelated alerts.
    Ignored,
    /// Not actionable as written. Retrying the same payload cannot help.
    Rejected {
        reason: String,
    },
    /// A duplicate of an earlier alert in the same payload.
    Duplicate,
    Done(Outcome),
    Failed {
        reason: String,
        transient: bool,
    },
}

#[derive(Debug)]
pub struct Report {
    pub results: Vec<AlertResult>,
}

impl Report {
    /// 503 when anything failed in a way a retry could fix, so Alertmanager resends; 422 when
    /// something failed for good; 200 otherwise, including when nothing needed doing.
    pub fn http_status(&self) -> u16 {
        let failed = |transient_only: bool| {
            self.results.iter().any(|r| match r {
                AlertResult::Failed { transient, .. } => *transient || !transient_only,
                AlertResult::Rejected { .. } => !transient_only,
                _ => false,
            })
        };
        if failed(true) {
            503
        } else if failed(false) {
            422
        } else {
            200
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let results: Vec<_> = self
            .results
            .iter()
            .map(|r| match r {
                AlertResult::Ignored => serde_json::json!({ "result": "ignored" }),
                AlertResult::Duplicate => serde_json::json!({ "result": "duplicate" }),
                AlertResult::Rejected { reason } => {
                    serde_json::json!({ "result": "rejected", "reason": reason })
                }
                AlertResult::Failed { reason, transient } => {
                    serde_json::json!({ "result": "failed", "reason": reason, "transient": transient })
                }
                AlertResult::Done(outcome) => {
                    let mut value = serde_json::json!({ "result": "done", "summary": outcome.summary() });
                    match outcome {
                        Outcome::Unchanged { .. } => value["result"] = "unchanged".into(),
                        Outcome::Committed { commit, .. } => value["commit"] = commit.as_str().into(),
                        Outcome::PullRequest { url, .. } => value["pull_request"] = url.as_str().into(),
                    }
                    value
                }
            })
            .collect();
        serde_json::json!({ "alerts": results })
    }
}

/// Parses `body` and runs one rollback per distinct firing alert.
///
/// `allowed_environment` is the environment the caller's token is scoped to. `None` only when
/// the server runs without authentication, which D-026 confines to loopback.
pub fn handle(
    body: &[u8],
    allowed_environment: Option<&str>,
    executor: &dyn Executor,
) -> Result<Report, WebhookError> {
    let payload: Payload =
        serde_json::from_slice(body).map_err(|e| WebhookError::Malformed(e.to_string()))?;

    let parsed: Vec<Result<Option<Request>, String>> = payload
        .alerts
        .iter()
        .map(|alert| request_for(alert, payload.external_url.as_deref()))
        .collect();

    if let Some(allowed) = allowed_environment {
        for request in parsed.iter().flatten().flatten() {
            if request.scope.environment != allowed {
                return Err(WebhookError::Forbidden {
                    allowed: allowed.to_string(),
                    requested: request.scope.environment.clone(),
                });
            }
        }
    }

    let mut seen: Vec<(Scope, Operation)> = Vec::new();
    let results = parsed
        .into_iter()
        .map(|parsed| match parsed {
            Err(reason) => AlertResult::Rejected { reason },
            Ok(None) => AlertResult::Ignored,
            Ok(Some(request)) => {
                let key = (request.scope.clone(), request.operation.clone());
                if seen.contains(&key) {
                    return AlertResult::Duplicate;
                }
                seen.push(key);
                match executor.execute(&request) {
                    Ok(outcome) => AlertResult::Done(outcome),
                    Err(error) => AlertResult::Failed {
                        transient: error.is_transient(),
                        reason: error.to_string(),
                    },
                }
            }
        })
        .collect();
    Ok(Report { results })
}

fn request_for(alert: &Alert, external_url: Option<&str>) -> Result<Option<Request>, String> {
    if alert.status != "firing" {
        // Recovery is not evidence that the canary is good: promotion stays a human decision.
        return Ok(None);
    }
    let Some(prompt) = alert.label(PROMPT_LABEL) else {
        return Ok(None);
    };
    let present = |name: &str| -> Result<Option<&str>, String> {
        match alert.label(name) {
            // Datadog fills a missing tag with "", and an empty ref must not mean "every canary".
            Some("") => Err(format!("label {name} is empty")),
            other => Ok(other),
        }
    };
    if prompt.is_empty() {
        return Err(format!("label {PROMPT_LABEL} is empty"));
    }
    let environment = present(ENVIRONMENT_LABEL)?
        .ok_or_else(|| format!("label {ENVIRONMENT_LABEL} is missing"))?;
    match present(ACTION_LABEL)? {
        None | Some("rollback") => {}
        Some(other) => return Err(format!("{ACTION_LABEL}={other}: only rollback is accepted")),
    }
    let canary = present(REF_LABEL)?
        .map(GitRef::parse)
        .transpose()
        .map_err(|e| e.to_string())?;

    let mut reason = String::new();
    for (label, value) in [
        ("alert", alert.labels.get("alertname")),
        ("summary", alert.annotations.get("summary")),
        ("source", alert.generator_url.as_ref()),
        ("alertmanager", external_url.map(String::from).as_ref()),
    ] {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            reason.push_str(&format!("- {label}: {value}\n"));
        }
    }
    Ok(Some(Request {
        scope: Scope {
            prompt: prompt.to_string(),
            environment: environment.to_string(),
        },
        operation: Operation::Rollback { canary },
        mode: None,
        reason: (!reason.is_empty()).then_some(reason),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rollout::{RolloutError, StoreError};
    use std::cell::RefCell;

    #[derive(Default)]
    struct Spy {
        requests: RefCell<Vec<Request>>,
        fail: Option<bool>,
    }

    impl Executor for Spy {
        fn execute(&self, request: &Request) -> Result<Outcome, RolloutError> {
            self.requests.borrow_mut().push(request.clone());
            match self.fail {
                Some(true) => Err(StoreError::Transient("push rejected".into()).into()),
                Some(false) => Err(StoreError::Permanent("no remote".into()).into()),
                None => Ok(Outcome::Unchanged {
                    summary: "ok".into(),
                }),
            }
        }
    }

    /// Alertmanager's documented example, trimmed, with promptfs labels.
    fn payload(alerts: &str) -> String {
        format!(
            r#"{{"version":"4","groupKey":"{{}}:{{}}","truncatedAlerts":0,"status":"firing","receiver":"promptfs","groupLabels":{{}},"commonLabels":{{}},"commonAnnotations":{{}},"externalURL":"http://alertmanager:9093","alerts":[{alerts}]}}"#
        )
    }

    fn alert(status: &str, labels: &str) -> String {
        format!(
            r#"{{"status":"{status}","labels":{{{labels}}},"annotations":{{"summary":"canary errors"}},"startsAt":"2026-12-07T12:00:00Z","endsAt":"0001-01-01T00:00:00Z","generatorURL":"http://prometheus/graph","fingerprint":"abc"}}"#
        )
    }

    const CANARY: &str = r#""alertname":"PromptfsCanaryErrorRatioHigh","promptfs_prompt":"support/classifier","promptfs_environment":"production","promptfs_ref":"heads/canary-gpt4o","promptfs_action":"rollback""#;

    #[test]
    fn a_firing_alert_becomes_a_rollback_of_its_ref() {
        let spy = Spy::default();
        let body = payload(&alert("firing", CANARY));
        let report = handle(body.as_bytes(), Some("production"), &spy).unwrap();
        assert_eq!(report.http_status(), 200);
        let requests = spy.requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].scope.prompt, "support/classifier");
        assert_eq!(
            requests[0].operation,
            Operation::Rollback {
                canary: Some(GitRef::parse("heads/canary-gpt4o").unwrap())
            }
        );
        assert_eq!(requests[0].mode, None);
        assert!(
            requests[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("PromptfsCanaryErrorRatioHigh")
        );
    }

    #[test]
    fn resolved_and_unrelated_alerts_are_ignored() {
        let spy = Spy::default();
        let alerts = [
            alert("resolved", CANARY),
            alert("firing", r#""alertname":"DiskFull""#),
        ]
        .join(",");
        let report = handle(payload(&alerts).as_bytes(), Some("production"), &spy).unwrap();
        assert_eq!(
            report.results,
            vec![AlertResult::Ignored, AlertResult::Ignored]
        );
        assert!(spy.requests.borrow().is_empty());
    }

    #[test]
    fn grafana_dotted_labels_and_version_1_are_accepted() {
        let spy = Spy::default();
        let body = r#"{"version":"1","orgId":1,"state":"alerting","alerts":[{"status":"firing","labels":{"promptfs.prompt":"support/classifier","promptfs.environment":"staging"}}]}"#;
        let report = handle(body.as_bytes(), None, &spy).unwrap();
        assert_eq!(report.http_status(), 200);
        assert_eq!(
            spy.requests.borrow()[0].operation,
            Operation::Rollback { canary: None }
        );
    }

    #[test]
    fn an_alert_for_another_environment_stops_the_whole_payload() {
        let spy = Spy::default();
        let other = CANARY.replace("production", "staging");
        let alerts = [alert("firing", CANARY), alert("firing", &other)].join(",");
        let err = handle(payload(&alerts).as_bytes(), Some("production"), &spy).unwrap_err();
        assert_eq!(err.http_status(), 403);
        assert!(spy.requests.borrow().is_empty());
    }

    #[test]
    fn an_empty_ref_is_rejected_rather_than_read_as_every_canary() {
        let spy = Spy::default();
        let labels = CANARY.replace("heads/canary-gpt4o", "");
        let report = handle(payload(&alert("firing", &labels)).as_bytes(), None, &spy).unwrap();
        assert!(matches!(report.results[0], AlertResult::Rejected { .. }));
        assert_eq!(report.http_status(), 422);
        assert!(spy.requests.borrow().is_empty());
    }

    #[test]
    fn only_rollback_is_accepted_as_an_action() {
        let spy = Spy::default();
        let labels = CANARY.replace("\"rollback\"", "\"promote\"");
        let report = handle(payload(&alert("firing", &labels)).as_bytes(), None, &spy).unwrap();
        assert!(matches!(report.results[0], AlertResult::Rejected { .. }));
    }

    #[test]
    fn the_same_alert_twice_runs_once() {
        let spy = Spy::default();
        let alerts = [alert("firing", CANARY), alert("firing", CANARY)].join(",");
        let report = handle(payload(&alerts).as_bytes(), None, &spy).unwrap();
        assert_eq!(report.results[1], AlertResult::Duplicate);
        assert_eq!(spy.requests.borrow().len(), 1);
    }

    #[test]
    fn a_transient_failure_asks_alertmanager_to_retry() {
        let body = payload(&alert("firing", CANARY));
        let transient = Spy {
            fail: Some(true),
            ..Spy::default()
        };
        assert_eq!(
            handle(body.as_bytes(), None, &transient)
                .unwrap()
                .http_status(),
            503
        );
        let permanent = Spy {
            fail: Some(false),
            ..Spy::default()
        };
        assert_eq!(
            handle(body.as_bytes(), None, &permanent)
                .unwrap()
                .http_status(),
            422
        );
    }

    #[test]
    fn a_body_that_is_not_a_payload_is_a_400() {
        let err = handle(b"{\"alerts\": 3}", None, &Spy::default()).unwrap_err();
        assert_eq!(err.http_status(), 400);
    }
}
