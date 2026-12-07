//! The bundle: one environment's ruleset plus the source of every active target, built once
//! and loaded wherever prompts are rendered.
//!
//! Built here, not in the server, so that the server, `promptfs bundle` and any future builder
//! produce the same bytes from the same Git state: invariant 8 applied to the bundle. Building
//! reads Git, which the core may not do, so the caller passes a closure that does the reading
//! and the core does everything else. See D-037.
//!
//! Loading is the SDK's half: a [`Bundle`] becomes a [`LoadedBundle`] whose prompts are
//! compiled once, so that a render is a map lookup, a pick and a render (invariant 6).

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::compile::{CompiledPrompt, Dependency};
use crate::deployments::{ResolveError, Ruleset};
use crate::error::PromptError;
use crate::message::Message;
use crate::meta::PromptMeta;
use crate::route::{Condition, Deployment, GitRef, RouteAttributes, RoutingKey, Target, fnv1a_64};
use crate::telemetry;

/// The format this core writes and the highest it reads. Bumped only for a break the additive
/// rule cannot absorb (D-008).
pub const BUNDLE_FORMAT: u32 = 1;

/// The bundle as it travels: what `GET /v1/bundle` serves, what `promptfs pull` writes and
/// what an SDK parses. Field names are the consumer contract (architecture §5.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bundle {
    pub format: u32,
    pub env: String,
    /// A hash of everything below it: the ETag, and what a render result reports.
    pub version: String,
    /// The control ref's commit, which `deployments.yaml` was read at.
    pub from_commit: String,
    /// That commit's committer time in Unix seconds. Orders bundles (D-034).
    pub from_commit_time: i64,
    pub prompts: BTreeMap<String, BundlePrompt>,
}

/// A prompt either ships every target's source, or ships why it cannot — never half of each,
/// so a broken prompt fails only the calls that use it (D-007).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BundlePrompt {
    Deployed(DeployedPrompt),
    Broken { error: BrokenPrompt },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployedPrompt {
    /// `weighted`, or `match` when `rules` is not empty. An SDK refuses a strategy it does not
    /// know rather than route it by weight (D-048).
    pub strategy: String,
    pub targets: Vec<BundleTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<BundleRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
}

/// A segment as it travels: `when` is attribute → accepted values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BundleRule {
    pub when: BTreeMap<String, Vec<String>>,
    pub targets: Vec<BundleTarget>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BundleTarget {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub weight: u32,
    pub commit: String,
    /// The Git blob id of the prompt file: equal across refs exactly when the file is equal,
    /// which is what lets telemetry compare prompts rather than commits.
    pub blob: String,
    pub source: String,
    /// The OKF concepts the source names with `knowledge()`, id → concept file, read at
    /// `commit` (D-049). Absent when it names none, so older bundles keep their shape.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub knowledge: BTreeMap<String, String>,
    /// The partials the source loads, id → template text, read at `commit` (D-050). Absent
    /// when it loads none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub partials: BTreeMap<String, String>,
}

/// Why a prompt did not make it into the bundle. Names the file and, where there is one, the
/// line; never a render variable, because nothing was rendered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokenPrompt {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub message: String,
}

/// What the caller's Git layer returns for one prompt file at one ref.
#[derive(Debug, Clone)]
pub struct SourceAt {
    /// The commit the ref resolved to.
    pub commit: String,
    pub blob: String,
    pub source: String,
}

/// The caller's Git layer: the core decides what to read, the caller reads it (D-037).
pub trait SourceReader {
    /// Resolves `git_ref` and reads `path` there, or says in one line why it could not.
    fn read(&mut self, git_ref: &GitRef, path: &str) -> Result<SourceAt, String>;

    /// Reads `path` at `commit`, one that [`read`](Self::read) returned: a prompt's concepts
    /// come from its own commit, never from wherever its ref has moved since (D-049).
    fn read_at_commit(&mut self, commit: &str, path: &str) -> Result<String, String>;
}

/// The control ref's commit: where `deployments.yaml` was read.
#[derive(Debug, Clone, Copy)]
pub struct ControlCommit<'a> {
    pub sha: &'a str,
    pub time: i64,
}

/// The repository path of the file a prompt address names (`support/classifier` →
/// `prompts/support/classifier.prompt.md`). Contract, like the layout it encodes.
pub fn prompt_path(address: &str) -> String {
    format!("prompts/{address}.prompt.md")
}

/// Builds one environment's bundle.
///
/// `reader` is the caller's Git layer. Every target is compiled here, with its concepts, so a
/// bundle that leaves this function never carries a source that fails to compile.
pub fn build_bundle<R: SourceReader>(
    ruleset: &Ruleset,
    control: ControlCommit<'_>,
    mut reader: R,
) -> Bundle {
    let prompts = ruleset
        .deployments()
        .map(|(address, deployment)| {
            let path = prompt_path(address);
            let built = match build_deployed(deployment, &path, &mut reader) {
                Ok(deployed) => BundlePrompt::Deployed(deployed),
                Err(error) => BundlePrompt::Broken { error },
            };
            (address.to_string(), built)
        })
        .collect();
    let mut bundle = Bundle {
        format: BUNDLE_FORMAT,
        env: ruleset.environment().to_string(),
        version: String::new(),
        from_commit: control.sha.to_string(),
        from_commit_time: control.time,
        prompts,
    };
    bundle.version = content_version(&bundle);
    bundle
}

/// The deployment with every target read and compiled: the default targets, then each rule's.
/// The first failure breaks the whole prompt.
fn build_deployed(
    deployment: &Deployment,
    path: &str,
    read: &mut impl SourceReader,
) -> Result<DeployedPrompt, BrokenPrompt> {
    let targets = build_targets(deployment.targets(), path, read)?;
    let mut rules = Vec::with_capacity(deployment.rules().len());
    for rule in deployment.rules() {
        rules.push(BundleRule {
            when: rule
                .conditions()
                .iter()
                .map(|c| (c.attribute.clone(), c.values.clone()))
                .collect(),
            targets: build_targets(rule.targets(), path, read)?,
        });
    }
    Ok(DeployedPrompt {
        strategy: if rules.is_empty() {
            "weighted"
        } else {
            "match"
        }
        .to_string(),
        targets,
        rules,
        experiment: deployment.experiment().map(str::to_string),
    })
}

/// Each target read and compiled, in declaration order; the first failure breaks the prompt.
fn build_targets(
    declared: &[Target],
    path: &str,
    reader: &mut impl SourceReader,
) -> Result<Vec<BundleTarget>, BrokenPrompt> {
    let mut targets = Vec::with_capacity(declared.len());
    for Target { git_ref, weight } in declared {
        let at = reader.read(git_ref, path).map_err(|message| BrokenPrompt {
            file: path.to_string(),
            line: None,
            message: format!("{}: {message}", git_ref.as_str()),
        })?;
        let (mut knowledge, mut partials) = (BTreeMap::new(), BTreeMap::new());
        CompiledPrompt::compile_with(path, &at.source, |needed| {
            let text = reader
                .read_at_commit(&at.commit, &needed.path())
                .map_err(|message| format!("{}: {message}", git_ref.as_str()))?;
            let (shipped, id) = match needed {
                Dependency::Concept(id) => (&mut knowledge, id),
                Dependency::Partial(id) => (&mut partials, id),
            };
            shipped.insert(id.to_string(), text.clone());
            Ok(text)
        })
        .map_err(|error| broken(path, &error))?;
        targets.push(BundleTarget {
            git_ref: git_ref.as_str().to_string(),
            weight: *weight,
            commit: at.commit,
            blob: at.blob,
            source: at.source,
            knowledge,
            partials,
        });
    }
    Ok(targets)
}

fn broken(path: &str, error: &PromptError) -> BrokenPrompt {
    BrokenPrompt {
        file: path.to_string(),
        line: error.line(),
        message: error.describe(),
    }
}

/// FNV-1a over every field, NUL-separated. An ETag, not a signature: it only has to change
/// when the content does, and the routing hash already lives here. See D-037.
fn content_version(bundle: &Bundle) -> String {
    let mut bytes = Vec::new();
    let mut field = |value: &str| {
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
    };
    field(&bundle.env);
    field(&bundle.from_commit);
    field(&bundle.from_commit_time.to_string());
    for (address, prompt) in &bundle.prompts {
        field(address);
        match prompt {
            BundlePrompt::Deployed(deployed) => {
                field(&deployed.strategy);
                let targets = |targets: &[BundleTarget], field: &mut dyn FnMut(&str)| {
                    for target in targets {
                        field(&target.git_ref);
                        field(&target.weight.to_string());
                        field(&target.commit);
                        field(&target.blob);
                        field(&target.source);
                        // Only when present, so a bundle without concepts keeps its version.
                        for (id, concept) in &target.knowledge {
                            field("knowledge");
                            field(id);
                            field(concept);
                        }
                        for (id, partial) in &target.partials {
                            field("partial");
                            field(id);
                            field(partial);
                        }
                    }
                };
                targets(&deployed.targets, &mut field);
                // Only when present, so a bundle without them keeps the version it always had.
                for rule in &deployed.rules {
                    field("rule");
                    for (attribute, values) in &rule.when {
                        field(attribute);
                        for value in values {
                            field(value);
                        }
                    }
                    targets(&rule.targets, &mut field);
                }
                if let Some(experiment) = &deployed.experiment {
                    field("experiment");
                    field(experiment);
                }
            }
            BundlePrompt::Broken { error } => {
                field(&error.file);
                field(&error.line.map_or_else(String::new, |line| line.to_string()));
                field(&error.message);
            }
        }
    }
    format!("fnv1a64:{:016x}", fnv1a_64(bytes))
}

// ── loading ─────────────────────────────────────────────────────────────────────────────

/// A bundle this core cannot serve at all. A single broken prompt is never this: it loads as
/// broken and fails only its own renders (D-007).
#[derive(Debug, Error, PartialEq)]
pub enum LoadError {
    #[error("bundle format {found} is newer than this SDK reads ({BUNDLE_FORMAT}); upgrade it")]
    UnsupportedFormat { found: u32 },
}

/// Why one render could not happen. Names the prompt and the file, never a variable.
#[derive(Debug, Error)]
pub enum RenderError {
    #[error(transparent)]
    NotDeployed(#[from] ResolveError),
    #[error("prompt {prompt} is broken in this bundle: {file}{}: {message}", line.map_or_else(String::new, |l| format!(" line {l}")))]
    Broken {
        prompt: String,
        file: String,
        line: Option<usize>,
        message: String,
    },
    #[error(transparent)]
    Prompt(#[from] PromptError),
}

/// A bundle ready to serve: every source compiled once, every deployment's buckets computed
/// once. Immutable — a new bundle is a new `LoadedBundle`, swapped in whole by the caller.
#[derive(Debug)]
pub struct LoadedBundle {
    env: String,
    version: String,
    from_commit: String,
    from_commit_time: i64,
    prompts: HashMap<String, LoadedPrompt>,
}

#[derive(Debug)]
enum LoadedPrompt {
    Deployed {
        deployment: Deployment,
        /// Parallel to the deployment's targets.
        targets: Vec<LoadedTarget>,
    },
    Broken(BrokenPrompt),
}

#[derive(Debug)]
struct LoadedTarget {
    commit: String,
    blob: String,
    /// Kept for the result's `source` escape hatch (architecture §5.3).
    source: String,
    compiled: CompiledPrompt,
}

impl LoadedBundle {
    pub fn load(bundle: Bundle) -> Result<Self, LoadError> {
        if bundle.format > BUNDLE_FORMAT {
            return Err(LoadError::UnsupportedFormat {
                found: bundle.format,
            });
        }
        let prompts = bundle
            .prompts
            .into_iter()
            .map(|(address, prompt)| {
                let loaded = match prompt {
                    BundlePrompt::Deployed(deployed) => {
                        load_deployed(&address, deployed).unwrap_or_else(LoadedPrompt::Broken)
                    }
                    BundlePrompt::Broken { error } => LoadedPrompt::Broken(error),
                };
                (address, loaded)
            })
            .collect();
        Ok(Self {
            env: bundle.env,
            version: bundle.version,
            from_commit: bundle.from_commit,
            from_commit_time: bundle.from_commit_time,
            prompts,
        })
    }

    pub fn environment(&self) -> &str {
        &self.env
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// `(from_commit_time, from_commit)`: a bundle replaces this one only if its key is greater.
    /// See D-034.
    pub fn order_key(&self) -> (i64, &str) {
        (self.from_commit_time, &self.from_commit)
    }

    /// Whether `other` may replace this bundle. Never backwards (D-034).
    pub fn is_superseded_by(&self, other: &LoadedBundle) -> bool {
        other.order_key() > self.order_key()
    }

    /// Picks the target for `key`. Borrows everything: no allocation on the hit path
    /// (invariant 6).
    pub fn resolve(&self, prompt: &str, key: RoutingKey<'_>) -> Result<Resolved<'_>, RenderError> {
        self.resolve_for(prompt, key, &[])
    }

    /// [`resolve`](Self::resolve) with the caller's attributes, which `strategy: match`
    /// deployments route on (D-048). Attributes are caller data: they reach no error or result.
    pub fn resolve_for(
        &self,
        prompt: &str,
        key: RoutingKey<'_>,
        attributes: RouteAttributes<'_>,
    ) -> Result<Resolved<'_>, RenderError> {
        let (address, loaded) =
            self.prompts
                .get_key_value(prompt)
                .ok_or_else(|| ResolveError::NotDeployed {
                    prompt: prompt.to_string(),
                    environment: self.env.clone(),
                })?;
        match loaded {
            LoadedPrompt::Deployed {
                deployment,
                targets,
            } => {
                let (index, target) = deployment.pick_indexed_for(key, attributes);
                let loaded_target = &targets[index];
                Ok(Resolved {
                    prompt: address,
                    environment: &self.env,
                    git_ref: target.git_ref.as_str(),
                    commit: &loaded_target.commit,
                    blob: &loaded_target.blob,
                    source: &loaded_target.source,
                    bundle_version: &self.version,
                    experiment: deployment.experiment(),
                    compiled: &loaded_target.compiled,
                })
            }
            LoadedPrompt::Broken(error) => Err(RenderError::Broken {
                prompt: address.clone(),
                file: error.file.clone(),
                line: error.line,
                message: error.message.clone(),
            }),
        }
    }
}

fn load_deployed(address: &str, deployed: DeployedPrompt) -> Result<LoadedPrompt, BrokenPrompt> {
    let path = prompt_path(address);
    let fail = |message: String| BrokenPrompt {
        file: path.clone(),
        line: None,
        message,
    };
    // A strategy this SDK does not know is routed by nobody: a weighted pick of a `match`
    // deployment would send every segment to the default targets (D-048).
    match (deployed.strategy.as_str(), deployed.rules.is_empty()) {
        ("weighted" | "canary", true) | ("match", false) => {}
        (strategy, _) => {
            return Err(fail(format!(
                "strategy `{strategy}` with {} rule(s) is not one this SDK routes; upgrade it",
                deployed.rules.len()
            )));
        }
    }
    let mut targets = Vec::new();
    let mut load = |declared: Vec<BundleTarget>| -> Result<Vec<Target>, BrokenPrompt> {
        let mut route = Vec::with_capacity(declared.len());
        for target in declared {
            let git_ref = GitRef::parse(&target.git_ref).map_err(|e| fail(e.to_string()))?;
            let compiled = CompiledPrompt::compile_with(&path, &target.source, |needed| {
                let shipped = match needed {
                    Dependency::Concept(id) => target.knowledge.get(id),
                    Dependency::Partial(id) => target.partials.get(id),
                };
                shipped
                    .cloned()
                    .ok_or_else(|| format!("{} is not in this bundle", needed.path()))
            })
            .map_err(|e| broken(&path, &e))?;
            route.push(Target {
                git_ref,
                weight: target.weight,
            });
            targets.push(LoadedTarget {
                commit: target.commit,
                blob: target.blob,
                source: target.source,
                compiled,
            });
        }
        Ok(route)
    };
    // Loaded in `Deployment::all_targets` order, so a pick's index is a position in `targets`.
    let default = load(deployed.targets)?;
    let mut rules = Vec::with_capacity(deployed.rules.len());
    for rule in deployed.rules {
        let conditions = rule
            .when
            .into_iter()
            .map(|(attribute, values)| Condition { attribute, values })
            .collect();
        rules.push((conditions, load(rule.targets)?));
    }
    let deployment = if rules.is_empty() {
        Deployment::new(address, default)
    } else {
        Deployment::with_rules(address, default, rules)
    }
    .map_err(|e| fail(e.to_string()))?
    .with_experiment(deployed.experiment);
    Ok(LoadedPrompt::Deployed {
        deployment,
        targets,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Resolved<'a> {
    pub prompt: &'a str,
    pub environment: &'a str,
    pub git_ref: &'a str,
    pub commit: &'a str,
    pub blob: &'a str,
    /// The raw prompt file. An escape hatch with no guarantees past this point.
    pub source: &'a str,
    pub bundle_version: &'a str,
    pub experiment: Option<&'a str>,
    compiled: &'a CompiledPrompt,
}

impl<'a> Resolved<'a> {
    pub fn meta(&self) -> &'a PromptMeta {
        self.compiled.meta()
    }

    pub fn render(&self, variables: impl Serialize) -> Result<String, PromptError> {
        self.compiled.render(variables)
    }

    pub fn render_messages(&self, variables: impl Serialize) -> Result<Vec<Message>, PromptError> {
        self.compiled.render_messages(variables)
    }

    /// The `promptfs.*` attributes for the caller's current span. Names are contract; values
    /// are borrowed, so stamping a span allocates nothing here. See D-038.
    /// The six identity attributes, and `promptfs.experiment` when the deployment names one.
    pub fn attributes(&self) -> impl Iterator<Item = (&'static str, &'a str)> + use<'a> {
        [
            (telemetry::PROMPT, self.prompt),
            (telemetry::ENVIRONMENT, self.environment),
            (telemetry::REF, self.git_ref),
            (telemetry::COMMIT, self.commit),
            (telemetry::SOURCE_OID, self.blob),
            (telemetry::BUNDLE, self.bundle_version),
        ]
        .into_iter()
        .chain(self.experiment.map(|e| (telemetry::EXPERIMENT, e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployments::Deployments;
    use crate::fixtures::CLASSIFIER;
    use minijinja::context;

    /// A render variable: caller data.
    const SECRET: &str = "CARD-4111-1111-1111";

    /// Weights deliberately not 50/50, so a swapped slice is visible.
    const DEPLOYMENTS: &str = "\
deployments:
  support/classifier:
    environments:
      production:
        targets:
          - { ref: tags/v1.2.0, weight: 9 }
          - { ref: heads/exp, weight: 1 }
  support/broken:
    environments:
      production:
        targets:
          - { ref: heads/main, weight: 1 }
  support/missing:
    environments:
      production:
        targets:
          - { ref: tags/v9.9.9, weight: 1 }
";

    const EXPERIMENT: &str = "---\nname: classifier\ninputs: [user_input, customer_tier]\n---\nEXPERIMENT {{ user_input }}\n";
    const BROKEN: &str = "---\nname: broken\n---\nline 4\n{% if %}\n";

    const CONTROL: ControlCommit<'static> = ControlCommit {
        sha: "c0ffee",
        time: 1_796_515_200,
    };

    /// The caller's Git layer, as a table.
    fn read(git_ref: &GitRef, path: &str) -> Result<SourceAt, String> {
        let at = |commit: &str, blob: &str, source: &str| {
            Ok(SourceAt {
                commit: commit.into(),
                blob: blob.into(),
                source: source.into(),
            })
        };
        match (git_ref.as_str(), path) {
            ("tags/v1.2.0", "prompts/support/classifier.prompt.md") => at("aaa", "b1", CLASSIFIER),
            ("heads/exp", "prompts/support/classifier.prompt.md") => at("bbb", "b2", EXPERIMENT),
            ("heads/main", "prompts/support/broken.prompt.md") => at("ccc", "b3", BROKEN),
            _ => Err("no such file at this ref".into()),
        }
    }

    /// A table of files at refs, and of concepts at commits.
    struct Table<F>(F);

    impl<F: FnMut(&GitRef, &str) -> Result<SourceAt, String>> SourceReader for Table<F> {
        fn read(&mut self, git_ref: &GitRef, path: &str) -> Result<SourceAt, String> {
            (self.0)(git_ref, path)
        }

        fn read_at_commit(&mut self, commit: &str, path: &str) -> Result<String, String> {
            match (commit, path) {
                ("ddd", "knowledge/billing/refunds.md") => Ok(REFUNDS_AT_DDD.into()),
                ("ddd", "partials/support/sign.jinja") => Ok("-- Support".into()),
                _ => Err(format!("{path} is not at {commit}")),
            }
        }
    }

    const REFUNDS_AT_DDD: &str =
        "---\ntype: policy\nverified: [{by: human:ana}]\n---\n\nRefunds within 30 days.\n";

    fn built() -> Bundle {
        let deployments = Deployments::parse(DEPLOYMENTS).unwrap();
        build_bundle(
            deployments.ruleset("production").unwrap(),
            CONTROL,
            Table(read),
        )
    }

    #[test]
    fn a_deployed_prompt_carries_every_target_in_order() {
        let bundle = built();
        let BundlePrompt::Deployed(prompt) = &bundle.prompts["support/classifier"] else {
            panic!("classifier is deployed");
        };
        let refs: Vec<_> = prompt
            .targets
            .iter()
            .map(|t| (t.git_ref.as_str(), t.weight))
            .collect();
        assert_eq!(refs, [("tags/v1.2.0", 9), ("heads/exp", 1)]);
        assert_eq!(prompt.targets[0].commit, "aaa");
        assert_eq!(prompt.targets[0].source, CLASSIFIER);
        assert_eq!(bundle.from_commit_time, CONTROL.time);
    }

    #[test]
    fn a_prompt_that_does_not_compile_ships_as_an_error_with_its_line() {
        let BundlePrompt::Broken { error } = &built().prompts["support/broken"] else {
            panic!("broken is broken");
        };
        assert_eq!(error.file, "prompts/support/broken.prompt.md");
        assert_eq!(error.line, Some(5));
    }

    #[test]
    fn a_file_missing_at_its_ref_ships_as_an_error_naming_the_ref() {
        let BundlePrompt::Broken { error } = &built().prompts["support/missing"] else {
            panic!("missing is broken");
        };
        assert!(
            error.message.starts_with("tags/v9.9.9: "),
            "{}",
            error.message
        );
        assert_eq!(error.line, None);
    }

    #[test]
    fn the_version_is_stable_and_follows_the_content() {
        assert_eq!(built().version, built().version);
        assert!(built().version.starts_with("fnv1a64:"));
        let deployments = Deployments::parse(DEPLOYMENTS).unwrap();
        let ruleset = deployments.ruleset("production").unwrap();
        let edited = build_bundle(
            ruleset,
            CONTROL,
            Table(|git_ref: &GitRef, path: &str| {
                let mut at = read(git_ref, path)?;
                at.source.push(' ');
                Ok(at)
            }),
        );
        assert_ne!(edited.version, built().version);
    }

    #[test]
    fn the_json_shape_is_the_documented_one() {
        let json = serde_json::to_value(built()).unwrap();
        assert_eq!(json["format"], 1);
        assert_eq!(json["env"], "production");
        assert_eq!(json["from_commit"], "c0ffee");
        let target = &json["prompts"]["support/classifier"]["targets"][0];
        assert_eq!(target["ref"], "tags/v1.2.0");
        assert_eq!(
            json["prompts"]["support/classifier"]["strategy"],
            "weighted"
        );
        assert!(json["prompts"]["support/broken"]["error"]["message"].is_string());
        assert!(json["prompts"]["support/broken"].get("targets").is_none());
    }

    #[test]
    fn a_bundle_survives_a_round_trip_and_ignores_unknown_fields() {
        let mut json = serde_json::to_value(built()).unwrap();
        json["added_in_a_later_version"] = serde_json::json!(true);
        let parsed: Bundle = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, built());
    }

    fn loaded() -> LoadedBundle {
        LoadedBundle::load(built()).unwrap()
    }

    #[test]
    fn a_loaded_bundle_routes_like_the_ruleset_and_reports_the_identity() {
        let bundle = loaded();
        let deployments = Deployments::parse(DEPLOYMENTS).unwrap();
        let ruleset = deployments.ruleset("production").unwrap();
        for i in 0..200 {
            let key = format!("trace-{i}");
            let expected = ruleset
                .resolve("support/classifier", RoutingKey::new(&key))
                .unwrap();
            let resolved = bundle
                .resolve("support/classifier", RoutingKey::new(&key))
                .unwrap();
            assert_eq!(resolved.git_ref, expected.git_ref.as_str());
            let expected_commit = if resolved.git_ref == "tags/v1.2.0" {
                "aaa"
            } else {
                "bbb"
            };
            assert_eq!(resolved.commit, expected_commit);
            assert_eq!(resolved.bundle_version, bundle.version());
        }
    }

    #[test]
    fn a_resolved_prompt_renders_its_own_target() {
        let bundle = loaded();
        let vars = context! { user_input => "hi", customer_tier => "gold" };
        let mut bodies = std::collections::BTreeSet::new();
        for i in 0..200 {
            let key = format!("trace-{i}");
            let resolved = bundle
                .resolve("support/classifier", RoutingKey::new(&key))
                .unwrap();
            let body = resolved.render(&vars).unwrap();
            assert_eq!(
                body.starts_with("EXPERIMENT"),
                resolved.git_ref == "heads/exp"
            );
            bodies.insert(resolved.git_ref);
        }
        assert_eq!(bodies.len(), 2, "both targets are reachable");
    }

    #[test]
    fn a_broken_prompt_fails_only_its_own_render() {
        let bundle = loaded();
        let err = bundle
            .resolve("support/broken", RoutingKey::new("k"))
            .expect_err("broken");
        assert!(matches!(err, RenderError::Broken { line: Some(5), .. }));
        assert!(
            bundle
                .resolve("support/classifier", RoutingKey::new("k"))
                .is_ok()
        );
    }

    #[test]
    fn an_undeployed_prompt_is_not_found() {
        let err = loaded()
            .resolve("support/nope", RoutingKey::new("k"))
            .expect_err("not deployed");
        assert!(matches!(err, RenderError::NotDeployed(_)));
    }

    #[test]
    fn a_newer_format_is_refused_whole() {
        let mut bundle = built();
        bundle.format = BUNDLE_FORMAT + 1;
        assert_eq!(
            LoadedBundle::load(bundle).unwrap_err(),
            LoadError::UnsupportedFormat {
                found: BUNDLE_FORMAT + 1
            }
        );
    }

    #[test]
    fn a_corrupt_target_breaks_only_its_prompt() {
        let mut bundle = built();
        if let BundlePrompt::Deployed(prompt) =
            bundle.prompts.get_mut("support/classifier").unwrap()
        {
            prompt.targets[1].git_ref = "exp".into();
        }
        let loaded = LoadedBundle::load(bundle).unwrap();
        assert!(matches!(
            loaded.resolve("support/classifier", RoutingKey::new("k")),
            Err(RenderError::Broken { .. })
        ));
    }

    #[test]
    fn a_newer_bundle_supersedes_and_an_older_never_does() {
        let old = loaded();
        let mut newer = built();
        newer.from_commit_time += 1;
        let newer = LoadedBundle::load(newer).unwrap();
        assert!(old.is_superseded_by(&newer));
        assert!(!newer.is_superseded_by(&old));
        assert!(
            !old.is_superseded_by(&loaded()),
            "the same bundle is not newer"
        );
    }

    #[test]
    fn attributes_name_the_version_and_never_the_variables() {
        let bundle = loaded();
        let resolved = bundle
            .resolve("support/classifier", RoutingKey::new(SECRET))
            .unwrap();
        let attributes: Vec<_> = resolved.attributes().collect();
        assert_eq!(attributes[0], ("promptfs.prompt", "support/classifier"));
        assert!(attributes.iter().all(|(_, value)| !value.contains(SECRET)));
        let names: Vec<_> = attributes.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "promptfs.prompt",
                "promptfs.environment",
                "promptfs.ref",
                "promptfs.commit",
                "promptfs.source_oid",
                "promptfs.bundle"
            ]
        );
    }

    const SEGMENTED: &str = "\
deployments:
  support/classifier:
    environments:
      production:
        strategy: match
        experiment: exp-1
        rules:
          - when: { plan: pro }
            targets:
              - { ref: heads/exp, weight: 1 }
        targets:
          - { ref: tags/v1.2.0, weight: 1 }
";

    fn segmented() -> Bundle {
        let deployments = Deployments::parse(SEGMENTED).unwrap();
        build_bundle(
            deployments.ruleset("production").unwrap(),
            CONTROL,
            Table(read),
        )
    }

    #[test]
    fn a_segmented_bundle_travels_and_routes_by_attributes() {
        let bundle = segmented();
        let json = serde_json::to_value(&bundle).unwrap();
        let prompt = &json["prompts"]["support/classifier"];
        assert_eq!(prompt["strategy"], "match");
        assert_eq!(prompt["experiment"], "exp-1");
        assert_eq!(prompt["rules"][0]["when"]["plan"][0], "pro");
        assert_eq!(prompt["rules"][0]["targets"][0]["commit"], "bbb");

        let round_trip: Bundle = serde_json::from_value(json).unwrap();
        let loaded = LoadedBundle::load(round_trip).unwrap();
        let key = RoutingKey::new("k");
        let pro = loaded
            .resolve_for("support/classifier", key, &[("plan", "pro")])
            .unwrap();
        assert_eq!((pro.git_ref, pro.commit), ("heads/exp", "bbb"));
        let free = loaded.resolve("support/classifier", key).unwrap();
        assert_eq!((free.git_ref, free.commit), ("tags/v1.2.0", "aaa"));
        let attributes: Vec<_> = pro.attributes().collect();
        assert!(attributes.contains(&(telemetry::EXPERIMENT, "exp-1")));
        assert_eq!(attributes.len(), 7);
    }

    #[test]
    fn rules_and_experiment_change_the_version_and_their_absence_does_not() {
        assert_ne!(segmented().version, built().version);
        let plain = serde_json::to_value(built()).unwrap();
        let prompt = &plain["prompts"]["support/classifier"];
        assert!(prompt.get("rules").is_none() && prompt.get("experiment").is_none());
    }

    #[test]
    fn a_strategy_this_sdk_does_not_know_breaks_only_that_prompt() {
        let mut bundle = built();
        if let Some(BundlePrompt::Deployed(deployed)) = bundle.prompts.get_mut("support/classifier")
        {
            deployed.strategy = "bandit".into();
        }
        let loaded = LoadedBundle::load(bundle).unwrap();
        let error = loaded
            .resolve("support/classifier", RoutingKey::new("k"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("strategy `bandit`"), "{error}");
    }
    const WITH_KNOWLEDGE: &str = "\
deployments:
  support/refunds:
    environments:
      production:
        targets:
          - { ref: heads/kb, weight: 1 }
  support/strict:
    environments:
      production:
        targets:
          - { ref: heads/strict, weight: 1 }
";

    const REFUNDS: &str = "---\nname: refunds\n---\nPolicy:\n{{ knowledge(\"billing/refunds\", \"human-reviewed\") }}\n{% include \"support/sign\" %}";
    const STRICT: &str = "---\nname: strict\n---\n\n{{ knowledge(\"billing/faq\") }}\n";

    fn with_knowledge() -> Bundle {
        let deployments = Deployments::parse(WITH_KNOWLEDGE).unwrap();
        let read = |git_ref: &GitRef, path: &str| match (git_ref.as_str(), path) {
            ("heads/kb", "prompts/support/refunds.prompt.md") => Ok(SourceAt {
                commit: "ddd".into(),
                blob: "b4".into(),
                source: REFUNDS.into(),
            }),
            ("heads/strict", "prompts/support/strict.prompt.md") => Ok(SourceAt {
                commit: "eee".into(),
                blob: "b5".into(),
                source: STRICT.into(),
            }),
            _ => Err("no such file at this ref".into()),
        };
        build_bundle(
            deployments.ruleset("production").unwrap(),
            CONTROL,
            Table(read),
        )
    }

    #[test]
    fn a_target_ships_the_concepts_it_names_read_at_its_commit() {
        let bundle = with_knowledge();
        let BundlePrompt::Deployed(prompt) = &bundle.prompts["support/refunds"] else {
            panic!("refunds is deployed");
        };
        assert_eq!(
            prompt.targets[0].knowledge["billing/refunds"],
            REFUNDS_AT_DDD
        );
        assert_eq!(prompt.targets[0].partials["support/sign"], "-- Support");
        let loaded = LoadedBundle::load(bundle).unwrap();
        let resolved = loaded
            .resolve("support/refunds", RoutingKey::new("k"))
            .unwrap();
        assert_eq!(
            resolved.render(context! {}).unwrap(),
            "Policy:\nRefunds within 30 days.\n-- Support"
        );
    }

    #[test]
    fn a_concept_missing_at_the_commit_breaks_only_its_prompt() {
        let BundlePrompt::Broken { error } = &with_knowledge().prompts["support/strict"] else {
            panic!("strict is broken");
        };
        assert_eq!(error.line, Some(5));
        assert!(
            error.message.contains("knowledge/billing/faq.md"),
            "{}",
            error.message
        );
        assert!(error.message.contains("heads/strict"), "{}", error.message);
    }

    #[test]
    fn a_bundle_without_concepts_has_no_knowledge_field() {
        let json = serde_json::to_value(built()).unwrap();
        let target = &json["prompts"]["support/classifier"]["targets"][0];
        assert!(target.get("knowledge").is_none());
    }
}
