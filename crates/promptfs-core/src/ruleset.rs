//! `.promptfs/deployments.yaml`, read for one environment.
//!
//! The core gets the file's text, never the file: reading it at the control ref is the
//! server's job (D-022). One prompt's broken deployment fails that prompt alone — the rest of
//! the environment keeps routing.

use std::collections::HashMap;

use serde::Deserialize;
use thiserror::Error;

use crate::error::at_line;
use crate::route::{Deployment, DeploymentError, GitRef, RoutingKey, Target};

/// The one strategy this version routes. Absent from the YAML means this. See D-031.
const WEIGHTED: &str = "weighted";

/// `deployments.yaml` as a whole is unusable for the requested environment.
#[derive(Debug, Error)]
pub enum RulesetError {
    #[error(".promptfs/deployments.yaml: invalid{}", at_line(*.line))]
    InvalidYaml {
        /// The file is pure YAML, so serde's line is already the file's line.
        line: Option<usize>,
        #[source]
        cause: serde_yaml_ng::Error,
    },
    /// The environments that exist are the ones the file names (D-022).
    #[error("environment {environment} is not declared in .promptfs/deployments.yaml")]
    UnknownEnvironment { environment: String },
}

/// One prompt cannot be resolved in the ruleset's environment.
#[derive(Debug, Clone, Error, PartialEq)]
pub enum RouteError {
    /// Not a fallback to another environment or to `heads/main`: not served (D-023).
    #[error("prompt {prompt} is not deployed in environment {environment}")]
    NotDeployed { prompt: String, environment: String },
    #[error("prompt {prompt} has an invalid deployment in environment {environment}: {cause}")]
    InvalidDeployment {
        prompt: String,
        environment: String,
        cause: DeploymentError,
    },
}

/// The deployments of every prompt in one environment, each built once when the file is read.
#[derive(Debug)]
pub struct Ruleset {
    environment: String,
    /// A broken entry is kept as its error, so resolving it says why instead of "not deployed".
    deployments: HashMap<String, Result<Deployment, DeploymentError>>,
}

impl Ruleset {
    /// Reads the deployments of `environment` from the text of `deployments.yaml`. Unknown
    /// fields are tolerated, like frontmatter (D-021); an unknown *strategy* is not (D-031).
    pub fn parse(source: &str, environment: &str) -> Result<Self, RulesetError> {
        let file: DeploymentsFile =
            serde_yaml_ng::from_str(source).map_err(|cause| RulesetError::InvalidYaml {
                line: cause.location().map(|at| at.line()),
                cause,
            })?;

        let deployments: HashMap<_, _> = file
            .deployments
            .into_iter()
            .filter_map(|(prompt, mut entry)| {
                let declared = entry.environments.remove(environment)?;
                let deployment = build(&prompt, declared);
                Some((prompt, deployment))
            })
            .collect();

        if deployments.is_empty() {
            return Err(RulesetError::UnknownEnvironment {
                environment: environment.to_string(),
            });
        }
        Ok(Self {
            environment: environment.to_string(),
            deployments,
        })
    }

    /// The target `key` resolves to for `prompt`, an address like `support/classifier`.
    pub fn resolve(&self, prompt: &str, key: RoutingKey<'_>) -> Result<&Target, RouteError> {
        match self.deployments.get(prompt) {
            Some(Ok(deployment)) => Ok(deployment.pick(key)),
            Some(Err(cause)) => Err(RouteError::InvalidDeployment {
                prompt: prompt.to_string(),
                environment: self.environment.clone(),
                cause: cause.clone(),
            }),
            None => Err(RouteError::NotDeployed {
                prompt: prompt.to_string(),
                environment: self.environment.clone(),
            }),
        }
    }
}

fn build(prompt: &str, declared: EnvironmentEntry) -> Result<Deployment, DeploymentError> {
    if let Some(strategy) = declared.strategy.filter(|s| s != WEIGHTED) {
        return Err(DeploymentError::UnknownStrategy { strategy });
    }
    let targets = declared
        .targets
        .into_iter()
        .map(|t| {
            Ok(Target {
                git_ref: GitRef::parse(&t.git_ref)?,
                weight: t.weight,
            })
        })
        .collect::<Result<_, DeploymentError>>()?;
    Deployment::new(prompt, targets)
}

// The file's shape, private: only `Ruleset` leaves this module, already validated.

#[derive(Deserialize)]
struct DeploymentsFile {
    deployments: HashMap<String, PromptEntry>,
}

#[derive(Deserialize)]
struct PromptEntry {
    environments: HashMap<String, EnvironmentEntry>,
}

#[derive(Deserialize)]
struct EnvironmentEntry {
    /// A string, not an enum: serde would reject the whole file over one prompt's value.
    #[serde(default)]
    strategy: Option<String>,
    targets: Vec<TargetEntry>,
}

#[derive(Deserialize)]
struct TargetEntry {
    #[serde(rename = "ref")]
    git_ref: String,
    weight: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASSIFIER: &str = "support/classifier";
    const RESPONDER: &str = "support/responder";
    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

    /// The managed-repo example: one prompt split 90/10 in production, one pinned in staging.
    const DEPLOYMENTS: &str = r#"
deployments:
  support/classifier:
    environments:
      production:
        strategy: weighted
        targets:
          - ref: "tags/v1.2.0"
            weight: 90
          - ref: "heads/canary-gpt4o"
            weight: 10
      staging:
        targets:
          - ref: "heads/main"
            weight: 100
  support/responder:
    environments:
      production:
        targets:
          - ref: "tags/v3.0.0"
            weight: 1
"#;

    fn production() -> Ruleset {
        Ruleset::parse(DEPLOYMENTS, "production").expect("valid file")
    }

    fn key() -> RoutingKey<'static> {
        RoutingKey::new(TRACE_ID)
    }

    /// Point 47 of 100 for this prompt and key (pinned in route.rs): inside the 90 slice.
    #[test]
    fn resolves_through_the_prompts_own_deployment() {
        let ruleset = production();
        let target = ruleset.resolve(CLASSIFIER, key()).expect("deployed");
        assert_eq!(target.git_ref.as_str(), "tags/v1.2.0");
    }

    #[test]
    fn reads_only_the_requested_environment() {
        let staging = Ruleset::parse(DEPLOYMENTS, "staging").expect("valid file");
        let target = staging.resolve(CLASSIFIER, key()).expect("deployed");
        assert_eq!(target.git_ref.as_str(), "heads/main");
    }

    #[test]
    fn an_absent_strategy_routes_by_weight() {
        let ruleset = production();
        let target = ruleset.resolve(RESPONDER, key()).expect("deployed");
        assert_eq!(target.git_ref.as_str(), "tags/v3.0.0");
    }

    /// D-023: staging has no responder entry, and that is not a fallback to production.
    #[test]
    fn a_prompt_with_no_entry_is_not_deployed() {
        let staging = Ruleset::parse(DEPLOYMENTS, "staging").expect("valid file");
        let err = staging
            .resolve(RESPONDER, key())
            .expect_err("no staging entry");
        assert_eq!(
            err,
            RouteError::NotDeployed {
                prompt: RESPONDER.to_string(),
                environment: "staging".to_string(),
            }
        );
    }

    #[test]
    fn an_environment_nobody_declares_does_not_exist() {
        let err = Ruleset::parse(DEPLOYMENTS, "prod").expect_err("typo'd environment");
        assert!(
            matches!(&err, RulesetError::UnknownEnvironment { environment } if environment == "prod"),
            "{err:?}"
        );
    }

    /// The forward-compatibility case: a newer producer's strategy reaches this version.
    #[test]
    fn an_unknown_strategy_fails_that_prompt_alone() {
        const NEWER: &str = r#"
deployments:
  support/classifier:
    environments:
      production:
        strategy: by_tier
        targets: [{ ref: "tags/v1.2.0", weight: 1 }]
  support/responder:
    environments:
      production:
        targets: [{ ref: "tags/v3.0.0", weight: 1 }]
"#;
        let ruleset = Ruleset::parse(NEWER, "production").expect("the file is still valid");
        let err = ruleset
            .resolve(CLASSIFIER, key())
            .expect_err("by_tier is unknown");
        assert!(
            matches!(
                &err,
                RouteError::InvalidDeployment { cause: DeploymentError::UnknownStrategy { strategy }, .. }
                    if strategy == "by_tier"
            ),
            "{err:?}"
        );
        assert!(
            ruleset.resolve(RESPONDER, key()).is_ok(),
            "the other prompt keeps routing"
        );
    }

    #[test]
    fn a_bare_ref_fails_that_prompt_and_names_it() {
        const BARE: &str = r#"
deployments:
  support/classifier:
    environments:
      production:
        targets: [{ ref: "v1.2.0", weight: 1 }]
"#;
        let err = Ruleset::parse(BARE, "production")
            .expect("valid file")
            .resolve(CLASSIFIER, key())
            .expect_err("bare ref");
        assert!(err.to_string().contains(CLASSIFIER), "{err}");
        assert!(err.to_string().contains("v1.2.0"), "{err}");
    }

    #[test]
    fn an_unknown_field_does_not_fail_the_parse() {
        const EXTRA: &str = r#"
deployments:
  support/classifier:
    owner: team-support
    environments:
      production:
        targets: [{ ref: "tags/v1.2.0", weight: 1 }]
"#;
        assert!(Ruleset::parse(EXTRA, "production").is_ok());
    }

    #[test]
    fn a_malformed_file_names_its_line() {
        // Starts on line 1, so serde's line 7 is `weight: ninety`.
        const BAD_WEIGHT: &str = r#"deployments:
  support/classifier:
    environments:
      production:
        targets:
          - ref: "tags/v1.2.0"
            weight: ninety
"#;
        let err = Ruleset::parse(BAD_WEIGHT, "production").expect_err("weight is not a number");
        assert!(
            matches!(err, RulesetError::InvalidYaml { line: Some(7), .. }),
            "{err:?}"
        );
    }
}
