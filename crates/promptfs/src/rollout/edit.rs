//! Rollback and promotion as text edits to `deployments.yaml`.
//!
//! The first target of a deployment is its stable target and every other one is a canary
//! (D-042). An edit touches only the scalars it changes, and the result must still load in the
//! core, so a rewrite can never publish a file the router would refuse (D-031).

use std::fmt;
use std::ops::Range;

use promptfs_core::{DEPLOYMENTS_PATH, Deployments, GitRef};
use thiserror::Error;

use super::yaml::{self, Node, Scalar, YamlError};

/// What the monitor or the operator asked for, for one prompt in one environment.
#[derive(Debug, Clone, PartialEq)]
pub enum Operation {
    /// Every named canary, or every canary when `canary` is `None`, goes to weight 0.
    Rollback { canary: Option<GitRef> },
    /// `weight: Some(n)` moves the canary to `n` and gives the difference to the stable target,
    /// so the total is unchanged. `None` makes the canary the stable target and removes its
    /// entry.
    Promote {
        canary: Option<GitRef>,
        weight: Option<u32>,
    },
}

/// One prompt in one environment: what an operation applies to.
#[derive(Debug, Clone, PartialEq)]
pub struct Scope {
    pub prompt: String,
    pub environment: String,
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} in {}", self.prompt, self.environment)
    }
}

#[derive(Debug, Error, PartialEq)]
pub enum EditError {
    #[error("{DEPLOYMENTS_PATH}: {0}")]
    Yaml(#[from] YamlError),
    #[error("{DEPLOYMENTS_PATH}: {scope} is not deployed")]
    NotDeployed { scope: Scope },
    #[error("{DEPLOYMENTS_PATH}: {scope}: line {line}: {problem}")]
    Unexpected {
        scope: Scope,
        line: usize,
        problem: &'static str,
    },
    #[error("{scope}: no target has ref {git_ref}")]
    UnknownTarget { scope: Scope, git_ref: String },
    #[error("{scope}: {git_ref} is the stable target (the first one) and cannot be rolled back")]
    StableTarget { scope: Scope, git_ref: String },
    #[error("{scope}: {count} canaries; name the one to promote with --ref")]
    AmbiguousCanary { scope: Scope, count: usize },
    #[error("{scope}: there is no canary, only the stable target")]
    NoCanary { scope: Scope },
    #[error(
        "{scope}: weight {weight} is above the {available} the stable target and canary hold together"
    )]
    WeightTooHigh {
        scope: Scope,
        weight: u32,
        available: u64,
    },
    #[error(
        "{scope}: the stable target has weight 0, so rolling back would leave nothing to serve"
    )]
    NothingLeftToServe { scope: Scope },
    #[error("{scope}: uses `strategy: match`; edit its rules by hand, rollback and promote do not")]
    Segmented { scope: Scope },
    #[error("{scope}: promoting needs block-style targets (one `- ref:` entry per line)")]
    FlowStyleTargets { scope: Scope },
    /// The rewrite would not load. A bug in this module, never in the user's file, because the
    /// input loaded before the edit.
    #[error("the rewritten file does not load: {0}")]
    Invalid(String),
}

/// A rewrite, or the reason none was needed.
#[derive(Debug, PartialEq)]
pub enum Edit {
    Changed {
        source: String,
        summary: String,
    },
    /// Already in the requested state. Alertmanager repeats a firing alert, so this is the
    /// common case for a webhook, not an error.
    Unchanged {
        summary: String,
    },
}

pub fn apply(src: &str, scope: &Scope, operation: &Operation) -> Result<Edit, EditError> {
    // The input must load before it is touched: an edit is never blamed for a broken file.
    let loaded = Deployments::parse(src).map_err(|e| EditError::Invalid(e.to_string()))?;
    // Rules carry their own canaries; moving only the default weights would leave a segment
    // serving the version the monitor asked to roll back (D-048).
    let segmented = loaded
        .ruleset(&scope.environment)
        .ok()
        .and_then(|ruleset| ruleset.deployment(&scope.prompt).ok())
        .is_some_and(|deployment| !deployment.rules().is_empty());
    if segmented {
        return Err(EditError::Segmented {
            scope: scope.clone(),
        });
    }
    let doc = yaml::parse(src)?;
    let targets = targets(&doc, scope)?;

    let mut splices = Vec::new();
    let summary = match operation {
        Operation::Rollback { canary } => rollback(scope, &targets, canary.as_ref(), &mut splices)?,
        Operation::Promote { canary, weight } => {
            promote(src, scope, &targets, canary.as_ref(), *weight, &mut splices)?
        }
    };
    if splices.is_empty() {
        return Ok(Edit::Unchanged { summary });
    }

    let mut source = src.to_string();
    splices.sort_by_key(|s| std::cmp::Reverse(s.0.start));
    for (range, text) in splices {
        source.replace_range(range, &text);
    }
    Deployments::parse(&source).map_err(|e| EditError::Invalid(e.to_string()))?;
    Ok(Edit::Changed { source, summary })
}

type Splice = (Range<usize>, String);

/// One `- ref: … weight: …` entry, with the source positions an edit needs.
struct TargetEntry<'a> {
    git_ref: &'a Scalar,
    weight: &'a Scalar,
    weight_value: u32,
    first_line: usize,
    last_line: usize,
}

struct Targets<'a> {
    entries: Vec<TargetEntry<'a>>,
    flow: bool,
}

fn targets<'a>(doc: &'a Node, scope: &Scope) -> Result<Targets<'a>, EditError> {
    let not_deployed = || EditError::NotDeployed {
        scope: scope.clone(),
    };
    let seq = doc
        .get("deployments")
        .and_then(|d| d.get(&scope.prompt))
        .and_then(|p| p.get("environments"))
        .and_then(|e| e.get(&scope.environment))
        .and_then(|rule| rule.get("targets"))
        .ok_or_else(not_deployed)?;
    let unexpected = |line, problem| EditError::Unexpected {
        scope: scope.clone(),
        line,
        problem,
    };
    let Node::Seq(seq) = seq else {
        return Err(unexpected(seq.first_line(), "`targets` is not a list"));
    };
    let mut entries = Vec::with_capacity(seq.items.len());
    for item in &seq.items {
        let field = |name| item.get(name).and_then(Node::as_scalar);
        let (Some(git_ref), Some(weight)) = (field("ref"), field("weight")) else {
            return Err(unexpected(
                item.first_line(),
                "a target needs `ref` and `weight`",
            ));
        };
        // Loaded by the core already, so this only fails on a form serde reads and we do not.
        let weight_value = weight
            .value
            .parse()
            .map_err(|_| unexpected(weight.line, "weight is not a plain integer"))?;
        entries.push(TargetEntry {
            git_ref,
            weight,
            weight_value,
            first_line: item.first_line(),
            last_line: item.last_line(),
        });
    }
    Ok(Targets {
        entries,
        flow: seq.flow,
    })
}

fn rollback(
    scope: &Scope,
    targets: &Targets<'_>,
    canary: Option<&GitRef>,
    splices: &mut Vec<Splice>,
) -> Result<String, EditError> {
    let stable = &targets.entries[0];
    let chosen: Vec<&TargetEntry<'_>> = match canary {
        Some(git_ref) => {
            let index = find(scope, targets, git_ref)?;
            vec![&targets.entries[index]]
        }
        None => targets.entries[1..].iter().collect(),
    };
    if chosen.is_empty() {
        return Err(EditError::NoCanary {
            scope: scope.clone(),
        });
    }
    let live: Vec<_> = chosen.into_iter().filter(|t| t.weight_value > 0).collect();
    let names = live
        .iter()
        .map(|t| t.git_ref.value.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if live.is_empty() {
        return Ok(format!("roll back {scope}: canary already at weight 0"));
    }
    if stable.weight_value == 0 {
        return Err(EditError::NothingLeftToServe {
            scope: scope.clone(),
        });
    }
    for target in live {
        splices.push((target.weight.bytes.clone(), "0".into()));
    }
    Ok(format!("roll back {scope}: {names} to weight 0"))
}

fn promote(
    src: &str,
    scope: &Scope,
    targets: &Targets<'_>,
    canary: Option<&GitRef>,
    weight: Option<u32>,
    splices: &mut Vec<Splice>,
) -> Result<String, EditError> {
    let index = match canary {
        Some(git_ref) => find(scope, targets, git_ref)?,
        None => match targets.entries.len() {
            1 => {
                return Err(EditError::NoCanary {
                    scope: scope.clone(),
                });
            }
            2 => 1,
            n => {
                return Err(EditError::AmbiguousCanary {
                    scope: scope.clone(),
                    count: n - 1,
                });
            }
        },
    };
    let stable = &targets.entries[0];
    let canary = &targets.entries[index];
    let available = u64::from(stable.weight_value) + u64::from(canary.weight_value);
    let name = &canary.git_ref.value;

    let Some(weight) = weight else {
        if targets.flow {
            return Err(EditError::FlowStyleTargets {
                scope: scope.clone(),
            });
        }
        let total = u32::try_from(available)
            .map_err(|_| EditError::Invalid("weight overflows u32".into()))?;
        splices.push((
            stable.git_ref.bytes.clone(),
            yaml::render_like(stable.git_ref.style, name),
        ));
        splices.push((stable.weight.bytes.clone(), total.to_string()));
        splices.push((
            lines(src, canary.first_line, canary.last_line),
            String::new(),
        ));
        return Ok(format!("promote {scope}: {name} becomes the stable target"));
    };
    if u64::from(weight) > available {
        return Err(EditError::WeightTooHigh {
            scope: scope.clone(),
            weight,
            available,
        });
    }
    if weight == canary.weight_value {
        return Ok(format!(
            "promote {scope}: {name} already at weight {weight}"
        ));
    }
    let stable_weight = available - u64::from(weight);
    splices.push((canary.weight.bytes.clone(), weight.to_string()));
    splices.push((stable.weight.bytes.clone(), stable_weight.to_string()));
    Ok(format!(
        "promote {scope}: {name} to weight {weight}, stable to {stable_weight}"
    ))
}

/// The canary with this ref. The stable target is refused: neither operation can apply to it.
fn find(scope: &Scope, targets: &Targets<'_>, git_ref: &GitRef) -> Result<usize, EditError> {
    let index = targets
        .entries
        .iter()
        .position(|t| t.git_ref.value == git_ref.as_str())
        .ok_or_else(|| EditError::UnknownTarget {
            scope: scope.clone(),
            git_ref: git_ref.as_str().to_string(),
        })?;
    if index == 0 {
        return Err(EditError::StableTarget {
            scope: scope.clone(),
            git_ref: git_ref.as_str().to_string(),
        });
    }
    Ok(index)
}

/// Byte range of whole lines `first..=last`, 1-indexed, newline included.
fn lines(src: &str, first: usize, last: usize) -> Range<usize> {
    let start_of = |line: usize| -> usize {
        if line <= 1 {
            return 0;
        }
        src.match_indices('\n')
            .nth(line - 2)
            .map_or(src.len(), |(at, _)| at + 1)
    };
    start_of(first)..start_of(last + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "heads/canary-gpt4o";

    /// Comments, quoting and a second prompt that must come through every edit untouched.
    const FILE: &str = r#"# Reviewed by the support team.
deployments:
  support/classifier:
    rollout:
      apply: commit
    environments:
      production:
        strategy: canary
        targets:
          - ref: "tags/v1.2.0"   # stable
            weight: 85
          - ref: heads/canary-gpt4o
            weight: 15            # ramp: 5 → 15 → 50
      staging:
        targets:
          - { ref: heads/main, weight: 100 }
  sales/email_writer:
    environments:
      production:
        targets:
          - ref: tags/v3.0.0
            weight: 70
          - ref: heads/a
            weight: 20
          - ref: heads/b
            weight: 10
"#;

    fn scope(prompt: &str, environment: &str) -> Scope {
        Scope {
            prompt: prompt.into(),
            environment: environment.into(),
        }
    }

    fn classifier() -> Scope {
        scope("support/classifier", "production")
    }

    fn git_ref(name: &str) -> Option<GitRef> {
        Some(GitRef::parse(name).unwrap())
    }

    fn changed(src: &str, scope: &Scope, op: Operation) -> String {
        match apply(src, scope, &op).unwrap() {
            Edit::Changed { source, .. } => source,
            other => panic!("expected a change, got {other:?}"),
        }
    }

    #[test]
    fn rollback_zeroes_the_canary_and_changes_nothing_else() {
        let out = changed(FILE, &classifier(), Operation::Rollback { canary: None });
        let expected = FILE.replace(
            "weight: 15            # ramp",
            "weight: 0            # ramp",
        );
        assert_eq!(out, expected);
    }

    #[test]
    fn rolling_back_twice_is_a_no_op() {
        let once = changed(FILE, &classifier(), Operation::Rollback { canary: None });
        let twice = apply(&once, &classifier(), &Operation::Rollback { canary: None }).unwrap();
        assert!(matches!(twice, Edit::Unchanged { .. }), "{twice:?}");
    }

    #[test]
    fn rollback_of_a_named_canary_leaves_the_other_canaries_alone() {
        let scope = scope("sales/email_writer", "production");
        let out = changed(
            FILE,
            &scope,
            Operation::Rollback {
                canary: git_ref("heads/b"),
            },
        );
        assert_eq!(out, FILE.replace("weight: 10\n", "weight: 0\n"));
    }

    #[test]
    fn rollback_refuses_the_stable_target() {
        let err = apply(
            FILE,
            &classifier(),
            &Operation::Rollback {
                canary: git_ref("tags/v1.2.0"),
            },
        )
        .unwrap_err();
        assert!(matches!(err, EditError::StableTarget { .. }), "{err}");
    }

    #[test]
    fn an_unknown_prompt_or_environment_is_not_deployed() {
        for scope in [
            scope("support/nope", "production"),
            scope("support/classifier", "dev"),
        ] {
            let err = apply(FILE, &scope, &Operation::Rollback { canary: None }).unwrap_err();
            assert!(matches!(err, EditError::NotDeployed { .. }), "{err}");
        }
    }

    #[test]
    fn a_promotion_step_keeps_the_total_weight() {
        let op = Operation::Promote {
            canary: None,
            weight: Some(50),
        };
        let out = changed(FILE, &classifier(), op);
        let expected = FILE
            .replace("weight: 85", "weight: 50")
            .replace("weight: 15            #", "weight: 50            #");
        assert_eq!(out, expected);
    }

    #[test]
    fn full_promotion_replaces_the_stable_ref_and_removes_the_canary_entry() {
        let op = Operation::Promote {
            canary: None,
            weight: None,
        };
        let out = changed(FILE, &classifier(), op);
        let expected = FILE
            .replace("\"tags/v1.2.0\"", &format!("\"{CANARY}\""))
            .replace("weight: 85", "weight: 100")
            .replace(
                "          - ref: heads/canary-gpt4o\n            weight: 15            # ramp: 5 → 15 → 50\n",
                "",
            );
        assert_eq!(out, expected);
    }

    #[test]
    fn promotion_asks_which_canary_when_there_are_several() {
        let op = Operation::Promote {
            canary: None,
            weight: None,
        };
        let err = apply(FILE, &scope("sales/email_writer", "production"), &op).unwrap_err();
        assert!(
            matches!(err, EditError::AmbiguousCanary { count: 2, .. }),
            "{err}"
        );
    }

    #[test]
    fn a_step_above_the_pair_total_is_refused() {
        let op = Operation::Promote {
            canary: None,
            weight: Some(101),
        };
        let err = apply(FILE, &classifier(), &op).unwrap_err();
        assert!(
            matches!(err, EditError::WeightTooHigh { available: 100, .. }),
            "{err}"
        );
    }

    #[test]
    fn flow_style_targets_can_take_a_weight_change() {
        let src = "deployments:\n  a/b:\n    environments:\n      prod:\n        targets: [{ ref: tags/v1, weight: 9 }, { ref: heads/c, weight: 1 }]\n";
        let out = changed(
            src,
            &scope("a/b", "prod"),
            Operation::Rollback { canary: None },
        );
        assert!(out.contains("{ ref: heads/c, weight: 0 }"), "{out}");
        let full = Operation::Promote {
            canary: None,
            weight: None,
        };
        let err = apply(src, &scope("a/b", "prod"), &full).unwrap_err();
        assert!(matches!(err, EditError::FlowStyleTargets { .. }), "{err}");
    }

    #[test]
    fn a_rollback_that_would_leave_nothing_to_serve_is_refused() {
        let src = FILE.replace("weight: 85", "weight: 0");
        let err = apply(&src, &classifier(), &Operation::Rollback { canary: None }).unwrap_err();
        assert!(matches!(err, EditError::NothingLeftToServe { .. }), "{err}");
    }

    #[test]
    fn a_segmented_deployment_is_refused_rather_than_half_rolled_back() {
        let src = "deployments:
  support/classifier:
    environments:
      production:
        strategy: match
        rules:
          - when: { plan: pro }
            targets:
              - { ref: tags/v1.2.0, weight: 90 }
              - { ref: heads/canary, weight: 10 }
        targets:
          - { ref: tags/v1.2.0, weight: 90 }
          - { ref: heads/canary, weight: 10 }
";
        let error = apply(src, &classifier(), &Operation::Rollback { canary: None }).unwrap_err();
        assert_eq!(
            error,
            EditError::Segmented {
                scope: classifier()
            }
        );
    }
}
