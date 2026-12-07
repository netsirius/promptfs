//! Rollback and promotion of a canary, written back to Git.
//!
//! The monitor (Prometheus, Grafana, Datadog, Langfuse…) decides that a canary is worse;
//! promptfs only acts on it, as a commit or a pull request against `deployments.yaml` at the
//! control ref. Nothing here keeps state: the change reaches SDKs by the same webhook → bundle
//! → SSE path as any other commit (invariants 1 and 5). See D-042.
//!
//! Three layers, each replaceable without the others: [`edit`] rewrites the text, a [`Store`]
//! reads and publishes it, and [`alertmanager`] turns an alert into a [`Request`] without
//! knowing which HTTP framework delivered it.

pub mod alertmanager;
pub mod edit;
pub mod git;
pub mod github;
mod yaml;

use std::fmt;

use thiserror::Error;

pub use edit::{Edit, EditError, Operation, Scope};

/// How a change lands in the repository. Declared per prompt in `deployments.yaml` as
/// `rollout: { apply: pull_request | commit }`; a pull request when absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApplyMode {
    #[default]
    PullRequest,
    Commit,
}

impl ApplyMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pull_request" => Some(Self::PullRequest),
            "commit" => Some(Self::Commit),
            _ => None,
        }
    }
}

impl fmt::Display for ApplyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PullRequest => "pull_request",
            Self::Commit => "commit",
        })
    }
}

#[derive(Debug, Error, PartialEq)]
pub enum PolicyError {
    #[error(
        "{}: {prompt}: line {line}: rollout.apply is `{value}`, expected `pull_request` or `commit`",
        promptfs_core::DEPLOYMENTS_PATH
    )]
    UnknownApplyMode {
        prompt: String,
        value: String,
        line: usize,
    },
    #[error("{path}: {cause}", path = promptfs_core::DEPLOYMENTS_PATH)]
    Yaml {
        #[from]
        cause: yaml::YamlError,
    },
}

/// The mode `deployments.yaml` declares for `prompt`, if any. An unknown value is an error and
/// not the default: a typo in `commit` must not silently become a pull request nobody merges.
pub fn declared_mode(src: &str, prompt: &str) -> Result<Option<ApplyMode>, PolicyError> {
    let doc = yaml::parse(src)?;
    let Some(entry) = doc.get("deployments").and_then(|d| d.get(prompt)) else {
        return Ok(None);
    };
    mode_of(prompt, entry)
}

/// Every `rollout.apply` in the file, for `check`.
pub fn check_modes(src: &str) -> Result<(), PolicyError> {
    let doc = yaml::parse(src)?;
    if let Some(yaml::Node::Map(prompts)) = doc.get("deployments") {
        for (prompt, entry) in &prompts.items {
            mode_of(&prompt.value, entry)?;
        }
    }
    Ok(())
}

fn mode_of(prompt: &str, entry: &yaml::Node) -> Result<Option<ApplyMode>, PolicyError> {
    let Some(value) = entry
        .get("rollout")
        .and_then(|r| r.get("apply"))
        .and_then(yaml::Node::as_scalar)
    else {
        return Ok(None);
    };
    ApplyMode::parse(&value.value)
        .map(Some)
        .ok_or_else(|| PolicyError::UnknownApplyMode {
            prompt: prompt.to_string(),
            value: value.value.clone(),
            line: value.line,
        })
}

/// One action on one prompt in one environment, from the CLI or from an alert.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub scope: Scope,
    pub operation: Operation,
    /// Overrides what `deployments.yaml` declares. `None` from a webhook: the repository's
    /// owners chose the mode, not whoever configured the alert.
    pub mode: Option<ApplyMode>,
    /// Why, for the commit message and the pull request: the alert name and its link. Never
    /// render variables, which promptfs never sees here anyway.
    pub reason: Option<String>,
}

/// What a request did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Already in the requested state; nothing was written.
    Unchanged { summary: String },
    Committed {
        summary: String,
        branch: String,
        commit: String,
        pushed: bool,
    },
    PullRequest {
        summary: String,
        branch: String,
        url: String,
    },
}

impl Outcome {
    pub fn summary(&self) -> &str {
        match self {
            Self::Unchanged { summary }
            | Self::Committed { summary, .. }
            | Self::PullRequest { summary, .. } => summary,
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged { summary } => write!(f, "{summary} (nothing to change)"),
            Self::Committed {
                summary,
                branch,
                commit,
                pushed,
            } => {
                let short = &commit[..commit.len().min(12)];
                let where_ = if *pushed {
                    "pushed"
                } else {
                    "local, not pushed"
                };
                write!(f, "{summary}: commit {short} on {branch} ({where_})")
            }
            Self::PullRequest { summary, url, .. } => write!(f, "{summary}: {url}"),
        }
    }
}

/// The file as read at the control ref, and the commit it was read at.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub source: String,
    /// The commit the change is built on; a publish that finds the branch moved must fail.
    pub base: String,
}

/// A rewrite ready to publish.
#[derive(Debug, Clone)]
pub struct Change {
    pub request: Request,
    pub source: String,
    pub summary: String,
}

impl Change {
    /// First line of the commit and title of the pull request.
    pub fn title(&self) -> String {
        format!("promptfs: {}", self.summary)
    }

    pub fn body(&self) -> String {
        let mut body = String::from(
            "Written by promptfs. The monitor decided; this change only applies it to \
             `.promptfs/deployments.yaml`.\n",
        );
        if let Some(reason) = &self.request.reason {
            body.push_str("\nReason:\n");
            body.push_str(reason);
            body.push('\n');
        }
        body
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    /// The repository refused or failed: a moved branch, a failed push, a network error. Worth
    /// retrying, so a webhook answers 503 and Alertmanager sends the alert again.
    #[error("{0}")]
    Transient(String),
    /// Retrying cannot help: no deployments file, no remote for a pull request, a dirty
    /// working tree.
    #[error("{0}")]
    Permanent(String),
}

/// Where `deployments.yaml` is read from and a change is published to. [`git::GitStore`] is
/// the implementation; tests and a future provider-API store are others.
pub trait Store {
    fn read(&self) -> Result<Snapshot, StoreError>;
    fn publish(
        &self,
        snapshot: &Snapshot,
        change: &Change,
        mode: ApplyMode,
    ) -> Result<Outcome, StoreError>;
}

#[derive(Debug, Error)]
pub enum RolloutError {
    #[error(transparent)]
    Edit(#[from] EditError),
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl RolloutError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Store(StoreError::Transient(_)))
    }
}

/// What the webhook depends on, so it can be tested and wired without Git.
pub trait Executor {
    fn execute(&self, request: &Request) -> Result<Outcome, RolloutError>;
}

/// Reads, edits and publishes through one store.
pub struct Rollout<S> {
    pub store: S,
}

impl<S: Store> Executor for Rollout<S> {
    fn execute(&self, request: &Request) -> Result<Outcome, RolloutError> {
        let snapshot = self.store.read()?;
        let summary = match edit::apply(&snapshot.source, &request.scope, &request.operation)? {
            Edit::Unchanged { summary } => return Ok(Outcome::Unchanged { summary }),
            Edit::Changed { source, summary } => (source, summary),
        };
        let mode = match request.mode {
            Some(mode) => mode,
            None => declared_mode(&snapshot.source, &request.scope.prompt)?.unwrap_or_default(),
        };
        let change = Change {
            request: request.clone(),
            source: summary.0,
            summary: summary.1,
        };
        Ok(self.store.publish(&snapshot, &change, mode)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const FILE: &str = "deployments:\n  support/classifier:\n    rollout:\n      apply: commit\n    environments:\n      production:\n        targets:\n          - ref: tags/v1\n            weight: 90\n          - ref: heads/canary\n            weight: 10\n  support/router:\n    environments:\n      production:\n        targets:\n          - ref: tags/v1\n            weight: 90\n          - ref: heads/canary\n            weight: 10\n";

    /// Records what would have been published.
    struct Recorder {
        source: String,
        published: RefCell<Vec<(String, ApplyMode)>>,
    }

    impl Store for &Recorder {
        fn read(&self) -> Result<Snapshot, StoreError> {
            Ok(Snapshot {
                source: self.source.clone(),
                base: "base".into(),
            })
        }
        fn publish(
            &self,
            _: &Snapshot,
            change: &Change,
            mode: ApplyMode,
        ) -> Result<Outcome, StoreError> {
            self.published
                .borrow_mut()
                .push((change.source.clone(), mode));
            Ok(Outcome::Unchanged {
                summary: change.summary.clone(),
            })
        }
    }

    fn rollback(prompt: &str, mode: Option<ApplyMode>) -> Request {
        Request {
            scope: Scope {
                prompt: prompt.into(),
                environment: "production".into(),
            },
            operation: Operation::Rollback { canary: None },
            mode,
            reason: None,
        }
    }

    fn mode_used(source: &str, request: Request) -> ApplyMode {
        let recorder = Recorder {
            source: source.into(),
            published: RefCell::default(),
        };
        Rollout { store: &recorder }.execute(&request).unwrap();
        recorder.published.borrow()[0].1
    }

    #[test]
    fn the_mode_comes_from_the_flag_then_the_file_then_the_default() {
        assert_eq!(
            mode_used(FILE, rollback("support/classifier", None)),
            ApplyMode::Commit
        );
        assert_eq!(
            mode_used(FILE, rollback("support/router", None)),
            ApplyMode::PullRequest
        );
        let forced = rollback("support/classifier", Some(ApplyMode::PullRequest));
        assert_eq!(mode_used(FILE, forced), ApplyMode::PullRequest);
    }

    #[test]
    fn an_unknown_mode_is_an_error_not_the_default() {
        let src = FILE.replace("apply: commit", "apply: comit");
        assert!(matches!(
            check_modes(&src),
            Err(PolicyError::UnknownApplyMode { line: 4, .. })
        ));
    }

    #[test]
    fn nothing_is_published_when_nothing_changes() {
        let src = FILE.replace("weight: 10", "weight: 0");
        let recorder = Recorder {
            source: src,
            published: RefCell::default(),
        };
        let outcome = Rollout { store: &recorder }
            .execute(&rollback("support/classifier", None))
            .unwrap();
        assert!(matches!(outcome, Outcome::Unchanged { .. }));
        assert!(recorder.published.borrow().is_empty());
    }
}
