//! `.promptfs/deployments.yaml`, parsed once into what the router reads per call.
//!
//! The file is keyed prompt → environment, because that is how an author reviews a rollout. The
//! router is asked environment → prompt, because a bundle and a token are both scoped to one
//! environment (D-022). Parsing pivots between the two, so no render pays for the file's shape.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, Visitor};
use thiserror::Error;

use crate::route::{
    Condition, Deployment, GitRef, RouteAttributes, RouteError, RoutingKey, Target,
};

/// Where the file lives in a managed repo. Errors name it: the parser never sees a path, and
/// there is only ever one such file per repository.
pub const DEPLOYMENTS_PATH: &str = ".promptfs/deployments.yaml";

/// A `deployments.yaml` that cannot be loaded. Every variant fails the whole file: half a
/// routing table would serve some prompts from a commit nobody reviewed as a whole. See D-031.
#[derive(Debug, Error)]
pub enum DeploymentsError {
    /// Not YAML, or YAML that is not the documented shape: a missing `targets`, a negative
    /// weight, an unknown `strategy`, a key declared twice.
    #[error("{DEPLOYMENTS_PATH}: invalid deployments file{}", at_line(*.line))]
    InvalidFile {
        line: Option<usize>,
        // `#[source]`, not `{cause}`: serde repeats the line, and once is enough.
        #[source]
        cause: serde_yaml_ng::Error,
    },
    /// Well-formed, but this prompt cannot be routed in this environment.
    #[error("{DEPLOYMENTS_PATH}: {prompt} in {environment}: {cause}")]
    Unroutable {
        prompt: String,
        environment: String,
        cause: RouteError,
    },
}

/// A request for something the file does not deploy. A 404 on the server path, never a
/// fallback (D-022, D-023).
#[derive(Debug, Error, PartialEq)]
pub enum ResolveError {
    #[error("environment {environment} is not named in {DEPLOYMENTS_PATH}")]
    UnknownEnvironment { environment: String },
    #[error("prompt {prompt} is not deployed in {environment}")]
    NotDeployed { prompt: String, environment: String },
}

/// Every environment the file names, each with its ruleset. An environment exists only because
/// at least one prompt is deployed to it (D-022).
#[derive(Debug)]
pub struct Deployments {
    environments: BTreeMap<String, Ruleset>,
}

impl Deployments {
    /// Parses the file at the control ref. The caller read the bytes; this does no I/O.
    pub fn parse(src: &str) -> Result<Self, DeploymentsError> {
        let file: FileShape =
            serde_yaml_ng::from_str(src).map_err(|cause| DeploymentsError::InvalidFile {
                line: cause.location().map(|at| at.line()),
                cause,
            })?;

        let mut environments = BTreeMap::new();
        for (prompt, entry) in file.deployments.0 {
            for (environment, rule) in entry.environments.0 {
                let deployment = rule.into_deployment(&prompt).map_err(|cause| {
                    DeploymentsError::Unroutable {
                        prompt: prompt.clone(),
                        environment: environment.clone(),
                        cause,
                    }
                })?;
                environments
                    .entry(environment.clone())
                    .or_insert_with(|| Ruleset::empty(environment))
                    .deployments
                    .insert(prompt.clone(), deployment);
            }
        }
        Ok(Self { environments })
    }

    /// Every environment the file names, in name order.
    pub fn rulesets(&self) -> impl Iterator<Item = &Ruleset> {
        self.environments.values()
    }

    pub fn ruleset(&self, environment: &str) -> Result<&Ruleset, ResolveError> {
        self.environments
            .get(environment)
            .ok_or_else(|| ResolveError::UnknownEnvironment {
                environment: environment.to_string(),
            })
    }
}

/// The deployments of one environment: what a bundle carries and what the router reads.
#[derive(Debug)]
pub struct Ruleset {
    environment: String,
    /// Keyed by `<namespace>/<name>`. Looked up with a borrowed `&str`, so resolving allocates
    /// nothing on the hit path (invariant 6).
    deployments: HashMap<String, Deployment>,
}

impl Ruleset {
    fn empty(environment: String) -> Self {
        Self {
            environment,
            deployments: HashMap::new(),
        }
    }

    pub fn environment(&self) -> &str {
        &self.environment
    }

    /// Every prompt deployed in this environment, in no particular order.
    pub fn deployments(&self) -> impl Iterator<Item = (&str, &Deployment)> {
        self.deployments
            .iter()
            .map(|(prompt, deployment)| (prompt.as_str(), deployment))
    }

    pub fn deployment(&self, prompt: &str) -> Result<&Deployment, ResolveError> {
        self.deployments
            .get(prompt)
            .ok_or_else(|| ResolveError::NotDeployed {
                prompt: prompt.to_string(),
                environment: self.environment.clone(),
            })
    }

    /// Prompt address + routing key → one target, in this environment.
    pub fn resolve(&self, prompt: &str, key: RoutingKey<'_>) -> Result<&Target, ResolveError> {
        Ok(self.deployment(prompt)?.pick(key))
    }

    /// [`resolve`](Self::resolve), with the caller's attributes for `strategy: match` (D-048).
    pub fn resolve_for(
        &self,
        prompt: &str,
        key: RoutingKey<'_>,
        attributes: RouteAttributes<'_>,
    ) -> Result<&Target, ResolveError> {
        Ok(self.deployment(prompt)?.pick_indexed_for(key, attributes).1)
    }
}

/// The file as written. Private: nothing outside this module should route from it.
///
/// Unknown fields are tolerated at every level, like prompt frontmatter (D-021).
#[derive(Deserialize)]
struct FileShape {
    deployments: UniqueMap<PromptEntry>,
}

#[derive(Deserialize)]
struct PromptEntry {
    environments: UniqueMap<EnvironmentRule>,
}

#[derive(Deserialize)]
struct EnvironmentRule {
    #[serde(default)]
    strategy: Strategy,
    targets: Vec<TargetShape>,
    /// Segments, tried in order before `targets`. Only with `strategy: match` (D-048).
    #[serde(default)]
    rules: Option<Vec<RuleShape>>,
    /// What this deployment measures, carried on every render as `promptfs.experiment`.
    #[serde(default)]
    experiment: Option<String>,
}

impl EnvironmentRule {
    fn into_deployment(self, prompt: &str) -> Result<Deployment, RouteError> {
        let targets = self
            .targets
            .into_iter()
            .map(TargetShape::into_target)
            .collect::<Result<_, _>>()?;
        let deployment = match (self.strategy, self.rules) {
            (Strategy::Weighted, None) => Deployment::new(prompt, targets)?,
            // `rules` under a weighted strategy would be read by nobody: a typo for `match`, or
            // a file written for a newer reader. Either way, refusing beats ignoring.
            (Strategy::Weighted, Some(_)) => return Err(RouteError::RulesNeedMatch),
            (Strategy::Match, None) => return Err(RouteError::MatchWithoutRules),
            (Strategy::Match, Some(rules)) if rules.is_empty() => {
                return Err(RouteError::MatchWithoutRules);
            }
            (Strategy::Match, Some(rules)) => {
                let rules = rules
                    .into_iter()
                    .enumerate()
                    .map(|(index, rule)| rule.into_parts(index + 1))
                    .collect::<Result<_, _>>()?;
                Deployment::with_rules(prompt, targets, rules)?
            }
        };
        Ok(deployment.with_experiment(self.experiment))
    }
}

/// How a deployment picks among its targets. An unknown value fails the file instead of being
/// read as `weighted`: an older reader must not silently route a strategy it does not know.
/// See D-031.
#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Strategy {
    /// `canary` is the spelling the documentation has always used; it is the same algorithm.
    #[default]
    #[serde(alias = "canary")]
    Weighted,
    /// Attribute rules first, then the weighted default (D-048).
    Match,
}

#[derive(Deserialize)]
struct RuleShape {
    when: UniqueMap<WhenValues>,
    targets: Vec<TargetShape>,
}

/// `plan: pro` or `plan: [pro, enterprise]`. Strings only: an attribute arrives as text, and a
/// YAML `1` that silently never equals `"1"` would be a rule that never fires.
#[derive(Deserialize)]
#[serde(untagged)]
enum WhenValues {
    One(String),
    Many(Vec<String>),
}

impl RuleShape {
    fn into_parts(self, rule: usize) -> Result<(Vec<Condition>, Vec<Target>), RouteError> {
        let conditions = self
            .when
            .0
            .into_iter()
            .map(|(attribute, values)| Condition {
                attribute,
                values: match values {
                    WhenValues::One(value) => vec![value],
                    WhenValues::Many(values) => values,
                },
            })
            .collect();
        let targets = self
            .targets
            .into_iter()
            .map(TargetShape::into_target)
            .collect::<Result<_, _>>()
            .map_err(|cause| RouteError::InRule {
                rule,
                cause: Box::new(cause),
            })?;
        Ok((conditions, targets))
    }
}

#[derive(Deserialize)]
struct TargetShape {
    #[serde(rename = "ref")]
    git_ref: String,
    /// Required, no default: a target nobody gave a weight is a typo, not an intent.
    weight: u32,
}

impl TargetShape {
    fn into_target(self) -> Result<Target, RouteError> {
        Ok(Target {
            git_ref: GitRef::parse(&self.git_ref)?,
            weight: self.weight,
        })
    }
}

/// A YAML mapping that rejects a repeated key. `serde_yaml_ng` keeps the last one silently, so
/// a second `production:` under a prompt would replace the first with no error. See D-031.
struct UniqueMap<T>(Vec<(String, T)>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for UniqueMap<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(UniqueMapVisitor(PhantomData))
    }
}

struct UniqueMapVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for UniqueMapVisitor<T> {
    type Value = UniqueMap<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a mapping with no repeated keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries: Vec<(String, T)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, T>()? {
            // Linear: a parse-time cost over a handful of keys, never paid per render.
            if entries.iter().any(|(seen, _)| *seen == key) {
                return Err(de::Error::custom(format_args!("`{key}` is declared twice")));
            }
            entries.push((key, value));
        }
        Ok(UniqueMap(entries))
    }
}

fn at_line(line: Option<usize>) -> String {
    line.map_or_else(String::new, |line| format!(" at line {line}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASSIFIER: &str = "support/classifier";
    const EMAIL_WRITER: &str = "sales/email_writer";
    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

    /// `docs/architecture.md` §4, verbatim: the example every user copies first.
    const DOCUMENTED: &str = r#"deployments:
  support/classifier:
    environments:
      production:
        strategy: canary
        targets:
          - ref: "tags/v1.2.0"
            weight: 85
          - ref: "heads/canary-gpt4o"
            weight: 15
      staging:
        targets:
          - ref: "heads/main"
            weight: 100
"#;

    fn parse(src: &str) -> Deployments {
        Deployments::parse(src).expect("valid deployments file")
    }

    fn parse_err(src: &str) -> DeploymentsError {
        Deployments::parse(src).expect_err("invalid deployments file")
    }

    fn resolved<'a>(deployments: &'a Deployments, env: &str, prompt: &str) -> &'a str {
        deployments
            .ruleset(env)
            .and_then(|ruleset| ruleset.resolve(prompt, RoutingKey::new(TRACE_ID)))
            .expect("deployed")
            .git_ref
            .as_str()
    }

    /// A deployments file with one target per environment, so resolution is not left to chance.
    fn single_target_file(entries: &[(&str, &str, &str)]) -> String {
        let mut by_prompt: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
        for &(prompt, env, git_ref) in entries {
            by_prompt.entry(prompt).or_default().push((env, git_ref));
        }
        let mut yaml = String::from("deployments:\n");
        for (prompt, envs) in by_prompt {
            yaml += &format!("  {prompt}:\n    environments:\n");
            for (env, git_ref) in envs {
                yaml += &format!(
                    "      {env}:\n        targets:\n          - ref: {git_ref}\n            weight: 1\n"
                );
            }
        }
        yaml
    }

    #[test]
    fn parses_the_documented_example() {
        let deployments = parse(DOCUMENTED);
        assert_eq!(resolved(&deployments, "staging", CLASSIFIER), "heads/main");
        let production = resolved(&deployments, "production", CLASSIFIER);
        assert!(
            ["tags/v1.2.0", "heads/canary-gpt4o"].contains(&production),
            "{production}"
        );
    }

    /// The pivot this module exists for: each environment sees only its own prompts.
    #[test]
    fn each_environment_holds_only_the_prompts_deployed_to_it() {
        let deployments = parse(&single_target_file(&[
            (CLASSIFIER, "production", "tags/v1.2.0"),
            (CLASSIFIER, "staging", "heads/main"),
            (EMAIL_WRITER, "staging", "heads/emails"),
        ]));
        assert_eq!(
            resolved(&deployments, "production", CLASSIFIER),
            "tags/v1.2.0"
        );
        assert_eq!(resolved(&deployments, "staging", CLASSIFIER), "heads/main");
        assert_eq!(
            resolved(&deployments, "staging", EMAIL_WRITER),
            "heads/emails"
        );
    }

    /// Routing through the ruleset is the same pick as routing the deployment directly: the
    /// address reaches the hash (D-030), so the pivot cannot have dropped or swapped it.
    #[test]
    fn a_ruleset_routes_like_the_deployment_it_was_built_from() {
        let deployments = parse(DOCUMENTED);
        let production = deployments.ruleset("production").expect("named");
        let direct = Deployment::new(
            CLASSIFIER,
            vec![
                Target {
                    git_ref: GitRef::parse("tags/v1.2.0").expect("qualified"),
                    weight: 85,
                },
                Target {
                    git_ref: GitRef::parse("heads/canary-gpt4o").expect("qualified"),
                    weight: 15,
                },
            ],
        )
        .expect("routable");
        for i in 0..1_000 {
            let key = format!("trace-{i}");
            let key = RoutingKey::new(&key);
            assert_eq!(
                production.resolve(CLASSIFIER, key).expect("deployed"),
                direct.pick(key)
            );
        }
    }

    #[test]
    fn an_environment_the_file_does_not_name_is_unknown() {
        let err = parse(DOCUMENTED)
            .ruleset("prodution")
            .expect_err("typo'd environment");
        assert_eq!(
            err,
            ResolveError::UnknownEnvironment {
                environment: "prodution".to_string()
            }
        );
    }

    /// D-023: no fallback to the control ref, or to another environment's targets.
    #[test]
    fn a_prompt_with_no_entry_for_an_environment_is_not_served_there() {
        let deployments = parse(&single_target_file(&[
            (CLASSIFIER, "production", "tags/v1.2.0"),
            (EMAIL_WRITER, "staging", "heads/emails"),
        ]));
        let err = deployments
            .ruleset("production")
            .expect("named")
            .deployment(EMAIL_WRITER)
            .expect_err("only deployed to staging");
        assert_eq!(
            err,
            ResolveError::NotDeployed {
                prompt: EMAIL_WRITER.to_string(),
                environment: "production".to_string()
            }
        );
    }

    #[test]
    fn strategy_is_optional_and_accepts_both_documented_spellings() {
        for strategy in [
            "",
            "strategy: weighted\n        ",
            "strategy: canary\n        ",
        ] {
            let src = format!(
                "deployments:\n  {CLASSIFIER}:\n    environments:\n      production:\n        {strategy}targets:\n          - ref: heads/main\n            weight: 1\n"
            );
            assert_eq!(
                resolved(&parse(&src), "production", CLASSIFIER),
                "heads/main"
            );
        }
    }

    #[test]
    fn an_unknown_strategy_fails_the_file() {
        let src = DOCUMENTED.replace("strategy: canary", "strategy: blue_green");
        let err = parse_err(&src);
        assert!(
            matches!(err, DeploymentsError::InvalidFile { line: Some(5), .. }),
            "{err:?}"
        );
    }

    /// D-021, applied to this file: a field added by a later version must not break an older
    /// reader.
    #[test]
    fn an_unknown_field_does_not_fail_the_file() {
        let src = DOCUMENTED.replace("weight: 100", "weight: 100\n            note: smoke test");
        assert_eq!(resolved(&parse(&src), "staging", CLASSIFIER), "heads/main");
    }

    #[test]
    fn a_bare_ref_fails_the_file_and_names_the_deployment() {
        let src = DOCUMENTED.replace("\"tags/v1.2.0\"", "\"v1.2.0\"");
        match parse_err(&src) {
            DeploymentsError::Unroutable {
                prompt,
                environment,
                cause: RouteError::BareRef { git_ref },
            } => {
                assert_eq!(
                    (prompt.as_str(), environment.as_str()),
                    (CLASSIFIER, "production")
                );
                assert_eq!(git_ref, "v1.2.0");
            }
            other => panic!("expected a bare ref, got {other:?}"),
        }
    }

    #[test]
    fn an_environment_with_no_weight_fails_the_file() {
        let src = DOCUMENTED.replace("weight: 100", "weight: 0");
        let err = parse_err(&src);
        assert!(
            matches!(
                &err,
                DeploymentsError::Unroutable { environment, cause: RouteError::NoWeight, .. }
                    if environment == "staging"
            ),
            "{err:?}"
        );
    }

    #[test]
    fn an_empty_target_list_fails_the_file() {
        let src = format!(
            "deployments:\n  {CLASSIFIER}:\n    environments:\n      production:\n        targets: []\n"
        );
        assert!(matches!(
            parse_err(&src),
            DeploymentsError::Unroutable {
                cause: RouteError::NoWeight,
                ..
            }
        ));
    }

    /// Without `UniqueMap`, the second `production` silently replaces the first.
    #[test]
    fn an_environment_declared_twice_fails_the_file() {
        let src = format!(
            "{DOCUMENTED}      production:\n        targets:\n          - ref: heads/main\n            weight: 1\n"
        );
        let err = parse_err(&src);
        assert!(
            matches!(err, DeploymentsError::InvalidFile { .. }),
            "{err:?}"
        );
        assert!(
            format!("{err:#?}").contains("`production` is declared twice"),
            "{err:?}"
        );
    }

    #[test]
    fn a_prompt_declared_twice_fails_the_file() {
        let block = DOCUMENTED
            .strip_prefix("deployments:\n")
            .expect("documented shape");
        let err = parse_err(&format!("{DOCUMENTED}{block}"));
        assert!(
            format!("{err:#?}").contains("`support/classifier` is declared twice"),
            "{err:?}"
        );
    }

    /// A typo'd field name must not leave a target that quietly takes a default weight.
    #[test]
    fn a_target_without_a_weight_fails_the_file() {
        let src = DOCUMENTED.replace("weight: 100", "weigth: 100");
        let err = parse_err(&src);
        assert!(
            matches!(err, DeploymentsError::InvalidFile { line: Some(13), .. }),
            "{err:?}"
        );
    }

    #[test]
    fn a_negative_weight_fails_the_file() {
        let src = DOCUMENTED.replace("weight: 15", "weight: -15");
        assert!(matches!(
            parse_err(&src),
            DeploymentsError::InvalidFile { .. }
        ));
    }

    #[test]
    fn errors_name_the_file() {
        let errors = [
            parse_err("deployments: ["),
            parse_err(&DOCUMENTED.replace("\"tags/v1.2.0\"", "\"v1.2.0\"")),
        ];
        for err in errors {
            assert!(err.to_string().starts_with(DEPLOYMENTS_PATH), "{err}");
        }
    }

    const SEGMENTED: &str = "\
deployments:
  support/classifier:
    environments:
      production:
        strategy: match
        experiment: tone-2026-12
        rules:
          - when: { plan: [pro, enterprise] }
            targets:
              - { ref: heads/pro-tone, weight: 100 }
          - when: { tenant: acme }
            targets:
              - { ref: heads/acme, weight: 100 }
        targets:
          - { ref: tags/v1.2.0, weight: 100 }
";

    #[test]
    fn match_routes_by_attributes_before_the_default_targets() {
        let deployments = parse(SEGMENTED);
        let production = deployments.ruleset("production").unwrap();
        let key = RoutingKey::new(TRACE_ID);
        let pick = |attributes: &[(&str, &str)]| {
            production
                .resolve_for(CLASSIFIER, key, attributes)
                .unwrap()
                .git_ref
                .as_str()
                .to_string()
        };
        assert_eq!(pick(&[("plan", "enterprise")]), "heads/pro-tone");
        assert_eq!(pick(&[("tenant", "acme")]), "heads/acme");
        assert_eq!(pick(&[("plan", "free")]), "tags/v1.2.0");
        let deployment = production.deployment(CLASSIFIER).unwrap();
        assert_eq!(deployment.experiment(), Some("tone-2026-12"));
        assert_eq!(deployment.rules().len(), 2);
    }

    #[test]
    fn rules_without_match_and_match_without_rules_fail_the_file() {
        let weighted = SEGMENTED.replace("strategy: match", "strategy: weighted");
        assert!(
            parse_err(&weighted)
                .to_string()
                .contains("`rules` need `strategy: match`")
        );
        let start = SEGMENTED.find("        rules:").unwrap();
        let end = SEGMENTED
            .find("        targets:\n          - { ref: tags")
            .unwrap();
        let no_rules = format!("{}{}", &SEGMENTED[..start], &SEGMENTED[end..]);
        assert!(
            parse_err(&no_rules)
                .to_string()
                .contains("needs at least one rule")
        );
    }

    #[test]
    fn a_rule_value_must_be_text() {
        let numeric = SEGMENTED.replace("{ tenant: acme }", "{ tenant: 42 }");
        assert!(matches!(
            parse_err(&numeric),
            DeploymentsError::InvalidFile { .. }
        ));
    }
}
