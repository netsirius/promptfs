//! Picks one target of a deployment for a routing key.
//!
//! The server and every SDK link this same code, so a retry resolves to the same ref wherever it
//! lands (invariant 4). That holds only while the hash below never changes: it is part of the
//! consumer contract, not an implementation detail. See D-030.

use thiserror::Error;

/// A deployment that cannot route: caught when it is built, so picking never fails.
#[derive(Debug, Error, PartialEq)]
pub enum RouteError {
    #[error("ref {git_ref} is not fully qualified: expected `tags/…` or `heads/…`")]
    BareRef { git_ref: String },
    #[error("deployment has no target with a weight above zero")]
    NoWeight,
    #[error("target {git_ref} has a weight too small to own one of the {BUCKETS} buckets")]
    BelowResolution { git_ref: String },
    #[error("rule {rule}: `when` needs at least one attribute, each with at least one value")]
    EmptyCondition { rule: usize },
    #[error("rule {rule}: {cause}")]
    InRule { rule: usize, cause: Box<RouteError> },
    #[error(
        "`rules` need `strategy: match`; a reader without it would route every request by weight"
    )]
    RulesNeedMatch,
    #[error("`strategy: match` needs at least one rule under `rules`")]
    MatchWithoutRules,
}

/// The fixed space every routing key lands in, whatever the weights. Fixed so that changing a
/// weight moves only the keys at a slice boundary. Contract, like the hash. See D-032.
pub const BUCKETS: u64 = 10_000;

/// A fully-qualified Git reference — `tags/v1.2.0`, `heads/main`. A bare `v1.2.0` is
/// ambiguous between a tag and a branch, so it does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRef(String);

impl GitRef {
    pub fn parse(git_ref: &str) -> Result<Self, RouteError> {
        let short_name = git_ref
            .strip_prefix("tags/")
            .or_else(|| git_ref.strip_prefix("heads/"));
        match short_name {
            Some(name) if !name.is_empty() => Ok(Self(git_ref.to_string())),
            _ => Err(RouteError::BareRef {
                git_ref: git_ref.to_string(),
            }),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The string that seeds the weighting. Borrowed: it arrives with every render, and the call
/// path allocates nothing beyond the output (invariant 6).
#[derive(Debug, Clone, Copy)]
pub struct RoutingKey<'a>(&'a str);

impl<'a> RoutingKey<'a> {
    pub fn new(key: &'a str) -> Self {
        Self(key)
    }
}

/// One weighted entry in a deployment. A weight of zero keeps the target declared and never
/// selects it.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub git_ref: GitRef,
    pub weight: u32,
}

/// Attributes the caller passes for segmentation (`plan`, `country`, `tenant`): name and value.
/// Borrowed and unallocated, like the routing key (invariant 6). Caller data: never logged.
pub type RouteAttributes<'a> = &'a [(&'a str, &'a str)];

/// One `when:` entry: the attribute must be present and equal one of `values`.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    pub attribute: String,
    pub values: Vec<String>,
}

impl Condition {
    fn holds(&self, attributes: RouteAttributes<'_>) -> bool {
        attributes
            .iter()
            .find(|(name, _)| *name == self.attribute)
            .is_some_and(|(_, value)| self.values.iter().any(|v| v == value))
    }
}

/// Targets with their slices of `0..BUCKETS`, and where they start in the deployment's flat
/// target list.
#[derive(Debug)]
struct Weighted {
    targets: Vec<Target>,
    /// Where each target's slice of `0..BUCKETS` ends, parallel to `targets`. Computed once
    /// here so that picking does no division (invariant 6).
    bucket_ends: Vec<u64>,
    offset: usize,
}

impl Weighted {
    fn new(targets: Vec<Target>, offset: usize) -> Result<Self, RouteError> {
        let total_weight: u64 = targets.iter().map(|t| u64::from(t.weight)).sum();
        if total_weight == 0 {
            return Err(RouteError::NoWeight);
        }
        let mut bucket_ends = Vec::with_capacity(targets.len());
        let (mut cumulative_weight, mut slice_start) = (0, 0);
        for target in &targets {
            cumulative_weight += u64::from(target.weight);
            let slice_end = scale_to_buckets(cumulative_weight, total_weight);
            // A weight of zero is a declared target that is never picked; a positive weight
            // that rounds to no bucket would be the same thing, silently. See D-032.
            if target.weight > 0 && slice_end == slice_start {
                return Err(RouteError::BelowResolution {
                    git_ref: target.git_ref.as_str().to_string(),
                });
            }
            bucket_ends.push(slice_end);
            slice_start = slice_end;
        }
        Ok(Self {
            targets,
            bucket_ends,
            offset,
        })
    }

    /// The target whose slice of `0..BUCKETS` contains `bucket`. Targets own consecutive
    /// slices in declaration order, each as wide as its share of the total weight: weights
    /// `[1, 3]` give the first target `0..2_500` and the second `2_500..10_000`.
    fn target_at(&self, bucket: u64) -> (usize, &Target) {
        for (index, (target, &slice_end)) in self.targets.iter().zip(&self.bucket_ends).enumerate()
        {
            // `<`, not `<=`: `slice_end` is where the next target's slice starts.
            if bucket < slice_end {
                return (self.offset + index, target);
            }
        }
        unreachable!("the last slice ends at BUCKETS and bucket is reduced modulo BUCKETS")
    }
}

/// A segment: when every condition holds, the deployment routes among these targets instead
/// of the default ones. See D-048.
#[derive(Debug)]
pub struct Rule {
    conditions: Vec<Condition>,
    weighted: Weighted,
}

impl Rule {
    pub fn conditions(&self) -> &[Condition] {
        &self.conditions
    }

    pub fn targets(&self) -> &[Target] {
        &self.weighted.targets
    }
}

/// The targets of one prompt in one environment. Weights need not sum to 100.
#[derive(Debug)]
pub struct Deployment {
    /// The `<namespace>/<name>` address. Hashed with the key so that two prompts' canaries
    /// select independent sets of traces. See D-030.
    prompt: String,
    /// The default targets: every request when there are no rules, the rest when there are.
    default: Weighted,
    /// In order; the first whose conditions all hold wins (D-048).
    rules: Vec<Rule>,
    experiment: Option<String>,
}

impl Deployment {
    pub fn new(prompt: &str, targets: Vec<Target>) -> Result<Self, RouteError> {
        Ok(Self {
            prompt: prompt.to_string(),
            default: Weighted::new(targets, 0)?,
            rules: Vec::new(),
            experiment: None,
        })
    }

    /// A deployment that segments: each rule's conditions and targets, in order, before the
    /// default `targets`. Every rule must have conditions and a routable weight.
    pub fn with_rules(
        prompt: &str,
        targets: Vec<Target>,
        rules: Vec<(Vec<Condition>, Vec<Target>)>,
    ) -> Result<Self, RouteError> {
        let mut deployment = Self::new(prompt, targets)?;
        let mut offset = deployment.default.targets.len();
        for (index, (conditions, targets)) in rules.into_iter().enumerate() {
            let rule = index + 1;
            if conditions.is_empty() || conditions.iter().any(|c| c.values.is_empty()) {
                return Err(RouteError::EmptyCondition { rule });
            }
            let count = targets.len();
            let weighted = Weighted::new(targets, offset).map_err(|cause| RouteError::InRule {
                rule,
                cause: Box::new(cause),
            })?;
            offset += count;
            deployment.rules.push(Rule {
                conditions,
                weighted,
            });
        }
        Ok(deployment)
    }

    /// Names what this deployment measures; it travels as `promptfs.experiment` (D-038).
    pub fn with_experiment(mut self, experiment: Option<String>) -> Self {
        self.experiment = experiment;
        self
    }

    /// The same key always picks the same target; across many keys, picks land on the weights.
    /// Without attributes no rule matches, so this is always a default target.
    pub fn pick(&self, key: RoutingKey<'_>) -> &Target {
        self.pick_indexed(key).1
    }

    /// [`pick`](Self::pick), with the target's position in [`all_targets`](Self::all_targets)
    /// order, so a caller holding data parallel to the targets reaches it without a search.
    pub fn pick_indexed(&self, key: RoutingKey<'_>) -> (usize, &Target) {
        self.pick_indexed_for(key, &[])
    }

    /// The first rule whose conditions all hold picks among its targets; otherwise the default
    /// targets do. The bucket is the same either way, so a key keeps its slice in every set.
    pub fn pick_indexed_for(
        &self,
        key: RoutingKey<'_>,
        attributes: RouteAttributes<'_>,
    ) -> (usize, &Target) {
        let bucket = self.bucket(key);
        let weighted = self
            .rules
            .iter()
            .find(|rule| rule.conditions.iter().all(|c| c.holds(attributes)))
            .map_or(&self.default, |rule| &rule.weighted);
        weighted.target_at(bucket)
    }

    /// The default targets in declaration order.
    pub fn targets(&self) -> &[Target] {
        &self.default.targets
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn experiment(&self) -> Option<&str> {
        self.experiment.as_deref()
    }

    /// The default targets, then each rule's, in order: the index `pick_indexed_for` returns.
    pub fn all_targets(&self) -> impl Iterator<Item = &Target> {
        self.default
            .targets
            .iter()
            .chain(self.rules.iter().flat_map(|r| r.weighted.targets.iter()))
    }

    /// Where `key` lands in `0..BUCKETS`. The hashed bytes are the prompt address, a NUL, then
    /// the key — streamed, never concatenated. That byte layout is contract, like the hash.
    fn bucket(&self, key: RoutingKey<'_>) -> u64 {
        // NUL cannot occur in a path, so no prompt/key split can collide with another.
        let bytes = self.prompt.bytes().chain([0]).chain(key.0.bytes());
        fnv1a_64(bytes) % BUCKETS
    }
}

/// `cumulative_weight / total_weight` of the bucket space, rounded down. The last target's
/// end is exactly `BUCKETS`, so every bucket belongs to some target.
fn scale_to_buckets(cumulative_weight: u64, total_weight: u64) -> u64 {
    // u128: a sum of u32 weights times BUCKETS can exceed u64 for long target lists.
    let scaled = u128::from(cumulative_weight) * u128::from(BUCKETS) / u128::from(total_weight);
    u64::try_from(scaled).expect("cumulative_weight <= total_weight, so scaled <= BUCKETS")
}

/// FNV-1a, 64-bit, as published. Its constants are the contract: changing either re-routes
/// every key in production. Pinned by `fnv1a_matches_the_published_vectors`.
pub(crate) fn fnv1a_64(bytes: impl IntoIterator<Item = u8>) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.into_iter().fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASSIFIER: &str = "support/classifier";
    const RESPONDER: &str = "support/responder";
    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const STABLE: &str = "tags/v1.2.0";
    const CANARY: &str = "heads/canary-gpt4o";

    fn target(git_ref: &str, weight: u32) -> Target {
        Target {
            git_ref: GitRef::parse(git_ref).expect("qualified ref"),
            weight,
        }
    }

    fn deployment_of(prompt: &str, targets: &[(&str, u32)]) -> Deployment {
        Deployment::new(prompt, targets.iter().map(|&(r, w)| target(r, w)).collect())
            .expect("routable deployment")
    }

    fn deployment(targets: &[(&str, u32)]) -> Deployment {
        deployment_of(CLASSIFIER, targets)
    }

    /// From the FNV specification. If this fails, every key in production has moved.
    #[test]
    fn fnv1a_matches_the_published_vectors() {
        assert_eq!(fnv1a_64(*b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(*b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(*b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn a_bare_ref_does_not_parse() {
        for bare in ["v1.2.0", "main", "tags/", "refs/tags/v1.2.0"] {
            assert!(
                matches!(GitRef::parse(bare), Err(RouteError::BareRef { .. })),
                "{bare}"
            );
        }
    }

    #[test]
    fn a_deployment_with_no_weight_cannot_be_built() {
        let err =
            Deployment::new(CLASSIFIER, vec![target(STABLE, 0)]).expect_err("nothing to pick");
        assert_eq!(err, RouteError::NoWeight);
    }

    /// The assertion this task exists for: an aggregate split also passes with `rand()`.
    #[test]
    fn the_same_key_always_picks_the_same_target() {
        let deployment = deployment(&[(STABLE, 90), (CANARY, 10)]);
        let first = deployment.pick(RoutingKey::new("trace-4bf92f35")).clone();
        for _ in 0..1_000 {
            assert_eq!(deployment.pick(RoutingKey::new("trace-4bf92f35")), &first);
        }
    }

    #[test]
    fn a_single_target_always_resolves_to_it_whatever_its_weight() {
        for weight in [1, 7, 100, u32::MAX] {
            let deployment = deployment(&[(STABLE, weight)]);
            for i in 0..100 {
                let key = format!("trace-{i}");
                assert_eq!(
                    deployment.pick(RoutingKey::new(&key)).git_ref.as_str(),
                    STABLE
                );
            }
        }
    }

    /// Deliberately not 50/50, so an off-by-one at a slice boundary picks the wrong target.
    #[test]
    fn slice_boundaries_follow_the_weights() {
        let deployment = deployment(&[(STABLE, 1), (CANARY, 3)]);
        assert_eq!(deployment.default.target_at(0).1.git_ref.as_str(), STABLE);
        assert_eq!(
            deployment.default.target_at(2_499).1.git_ref.as_str(),
            STABLE
        );
        assert_eq!(
            deployment.default.target_at(2_500).1.git_ref.as_str(),
            CANARY
        );
        assert_eq!(
            deployment.default.target_at(BUCKETS - 1).1.git_ref.as_str(),
            CANARY
        );
    }

    #[test]
    fn a_zero_weight_target_is_never_picked() {
        let deployment = deployment(&[(STABLE, 2), (CANARY, 0), ("heads/main", 2)]);
        let picked: Vec<&str> = [0, 4_999, 5_000, BUCKETS - 1]
            .into_iter()
            .map(|bucket| deployment.default.target_at(bucket).1.git_ref.as_str())
            .collect();
        assert_eq!(picked, [STABLE, STABLE, "heads/main", "heads/main"]);
    }

    #[test]
    fn a_weight_too_small_for_one_bucket_cannot_be_built() {
        let err = Deployment::new(CLASSIFIER, vec![target(STABLE, 1), target(CANARY, 20_000)])
            .expect_err("1 in 20,001 owns no bucket");
        assert_eq!(
            err,
            RouteError::BelowResolution {
                git_ref: STABLE.to_string()
            }
        );
    }

    fn canary_keys(weights: [u32; 2]) -> Vec<bool> {
        let deployment = deployment(&[(STABLE, weights[0]), (CANARY, weights[1])]);
        (0..10_000)
            .map(|i| {
                let key = format!("trace-{i}");
                deployment.pick(RoutingKey::new(&key)).git_ref.as_str() == CANARY
            })
            .collect()
    }

    /// The property D-032 exists for. Ramping the canary up must only ever move keys into it,
    /// including when the author rewrites the weights with a different total: 9:1 → 4:1 → 3:1
    /// re-routed most keys while the hash was reduced modulo the total weight.
    #[test]
    fn ramping_a_canary_up_never_moves_a_key_back_to_stable() {
        let ramp = [[95, 5], [9, 1], [85, 15], [4, 1], [3, 1], [7, 3], [1, 1]];
        for pair in ramp.windows(2) {
            let (before, after) = (canary_keys(pair[0]), canary_keys(pair[1]));
            let moved_back = before
                .iter()
                .zip(&after)
                .filter(|&(&b, &a)| b && !a)
                .count();
            assert_eq!(moved_back, 0, "{:?} -> {:?}", pair[0], pair[1]);
        }
    }

    /// Pins the hashed byte layout and the bucket space: these buckets were computed
    /// independently, outside Rust. If one moves, every trace in production is re-routed.
    #[test]
    fn the_bucket_depends_on_the_prompt_and_the_key() {
        let key = RoutingKey::new(TRACE_ID);
        assert_eq!(
            deployment_of(CLASSIFIER, &[(STABLE, 90), (CANARY, 10)]).bucket(key),
            2_947
        );
        assert_eq!(
            deployment_of(RESPONDER, &[(STABLE, 90), (CANARY, 10)]).bucket(key),
            8_272
        );
    }

    /// The bucket comes from the hash alone: the weights decide only who owns it.
    #[test]
    fn the_bucket_does_not_depend_on_the_weights() {
        let key = RoutingKey::new(TRACE_ID);
        for weights in [[90, 10], [9, 1], [1, 3], [1, 0]] {
            let deployment = deployment(&[(STABLE, weights[0]), (CANARY, weights[1])]);
            assert_eq!(deployment.bucket(key), 2_947, "{weights:?}");
        }
    }

    /// Two 10% canaries share ~1% of traces when independent, all 10% when the hash ignores
    /// the prompt. Measured: 94 of 10k.
    #[test]
    fn canaries_of_different_prompts_select_independent_traces() {
        let classifier = deployment_of(CLASSIFIER, &[(STABLE, 90), (CANARY, 10)]);
        let responder = deployment_of(RESPONDER, &[(STABLE, 90), (CANARY, 10)]);
        let in_both = (0..10_000)
            .filter(|i| {
                let key = format!("trace-{i}");
                let key = RoutingKey::new(&key);
                classifier.pick(key).git_ref.as_str() == CANARY
                    && responder.pick(key).git_ref.as_str() == CANARY
            })
            .count();
        assert!(
            (40..=200).contains(&in_both),
            "{in_both} traces in both canaries"
        );
    }

    /// 1.5 points of tolerance: measured 9.98% on these keys before this was written.
    #[test]
    fn a_90_10_split_lands_on_the_weights() {
        const KEYS: u32 = 10_000;
        let deployment = deployment(&[(STABLE, 90), (CANARY, 10)]);
        let canary = (0..KEYS)
            .filter(|i| {
                let key = format!("trace-{i}");
                deployment.pick(RoutingKey::new(&key)).git_ref.as_str() == CANARY
            })
            .count();
        assert!(
            (850..=1_150).contains(&canary),
            "canary got {canary} of {KEYS}"
        );
    }

    fn plan_is(values: &[&str]) -> Condition {
        Condition {
            attribute: "plan".into(),
            values: values.iter().map(|v| v.to_string()).collect(),
        }
    }

    fn segmented() -> Deployment {
        Deployment::with_rules(
            CLASSIFIER,
            vec![target(STABLE, 100)],
            vec![
                (
                    vec![
                        plan_is(&["pro", "enterprise"]),
                        Condition {
                            attribute: "country".into(),
                            values: vec!["ES".into()],
                        },
                    ],
                    vec![target("heads/pro-es", 100)],
                ),
                (vec![plan_is(&["pro"])], vec![target("heads/pro", 100)]),
            ],
        )
        .expect("routable")
    }

    #[test]
    fn the_first_rule_whose_conditions_all_hold_picks() {
        let deployment = segmented();
        let pick = |attributes: &[(&str, &str)]| {
            let (index, target) =
                deployment.pick_indexed_for(RoutingKey::new(TRACE_ID), attributes);
            (index, target.git_ref.as_str().to_string())
        };
        assert_eq!(
            pick(&[("plan", "enterprise"), ("country", "ES")]),
            (1, "heads/pro-es".into())
        );
        assert_eq!(
            pick(&[("country", "ES"), ("plan", "pro")]),
            (1, "heads/pro-es".into())
        );
        assert_eq!(
            pick(&[("plan", "pro"), ("country", "FR")]),
            (2, "heads/pro".into())
        );
        // A missing attribute is no match, not a wildcard.
        assert_eq!(pick(&[("country", "ES")]), (0, STABLE.into()));
        assert_eq!(pick(&[]), (0, STABLE.into()));
        assert_eq!(
            deployment.pick(RoutingKey::new(TRACE_ID)).git_ref.as_str(),
            STABLE
        );
        let all: Vec<&str> = deployment
            .all_targets()
            .map(|t| t.git_ref.as_str())
            .collect();
        assert_eq!(all, [STABLE, "heads/pro-es", "heads/pro"]);
    }

    #[test]
    fn a_key_keeps_its_slice_inside_a_segment() {
        // Same weights in the default set and the rule: the key's bucket picks the same position
        // in both, so moving a customer into a segment does not reshuffle its canary.
        let deployment = Deployment::with_rules(
            CLASSIFIER,
            vec![target(STABLE, 90), target(CANARY, 10)],
            vec![(
                vec![plan_is(&["pro"])],
                vec![
                    target("heads/pro-stable", 90),
                    target("heads/pro-canary", 10),
                ],
            )],
        )
        .unwrap();
        for i in 0..2_000 {
            let key = format!("key-{i}");
            let (default, _) = deployment.pick_indexed_for(RoutingKey::new(&key), &[]);
            let (segment, _) =
                deployment.pick_indexed_for(RoutingKey::new(&key), &[("plan", "pro")]);
            assert_eq!(segment - 2, default, "{key}");
        }
    }

    #[test]
    fn a_rule_needs_a_condition_and_a_weight() {
        let empty = Deployment::with_rules(
            CLASSIFIER,
            vec![target(STABLE, 1)],
            vec![(vec![], vec![target(CANARY, 1)])],
        );
        assert_eq!(empty.unwrap_err(), RouteError::EmptyCondition { rule: 1 });
        let no_values = Deployment::with_rules(
            CLASSIFIER,
            vec![target(STABLE, 1)],
            vec![(vec![plan_is(&[])], vec![target(CANARY, 1)])],
        );
        assert_eq!(
            no_values.unwrap_err(),
            RouteError::EmptyCondition { rule: 1 }
        );
        let weightless = Deployment::with_rules(
            CLASSIFIER,
            vec![target(STABLE, 1)],
            vec![(vec![plan_is(&["pro"])], vec![target(CANARY, 0)])],
        );
        assert_eq!(
            weightless.unwrap_err().to_string(),
            "rule 1: deployment has no target with a weight above zero"
        );
    }
}
