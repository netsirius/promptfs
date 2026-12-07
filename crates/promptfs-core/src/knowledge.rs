//! `{{ knowledge("billing/refunds") }}`: the body of an Open Knowledge Format concept, inserted
//! into a prompt. See D-040 and D-049.
//!
//! A concept is a Markdown file with YAML frontmatter under `knowledge/`, and its id is its path
//! there without `.md`, as OKF defines it. The concept is read **at the same commit as the
//! prompt**, so a prompt version and the knowledge it was reviewed with travel together: a
//! later edit to the concept reaches production only through a new prompt ref.
//!
//! Which concepts a prompt uses is known before it renders: `knowledge()` takes string
//! literals only, and [`scan`] finds every call in the body. That is what lets the bundle
//! builder read exactly those files, and `check` fail on a missing one, without rendering.
//!
//! No I/O here either: the caller hands [`CompiledPrompt::compile_with`] a closure that reads
//! a concept file, from Git or from disk.
//!
//! [`CompiledPrompt::compile_with`]: crate::CompiledPrompt::compile_with

use serde_yaml_ng::Value as Yaml;
use thiserror::Error;

use crate::message::REPLACEMENT;
use crate::parse::split_frontmatter;

/// Where concepts live in a managed repository. Contract, like `prompts/`.
pub const KNOWLEDGE_ROOT: &str = "knowledge";

/// The repository path of a concept (`billing/refunds` → `knowledge/billing/refunds.md`).
pub fn concept_path(id: &str) -> String {
    format!("{KNOWLEDGE_ROOT}/{id}.md")
}

/// OKF's trust tiers, weakest first. Derived from the concept's `verified` entries, never
/// declared: a concept verified by a `human:` actor is human-reviewed, one verified only by
/// tools is machine-confirmed, one with no `verified` key is unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Unverified,
    MachineConfirmed,
    HumanReviewed,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::MachineConfirmed => "machine-confirmed",
            Self::HumanReviewed => "human-reviewed",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [
            Self::Unverified,
            Self::MachineConfirmed,
            Self::HumanReviewed,
        ]
        .into_iter()
        .find(|tier| tier.as_str() == name)
    }
}

/// One `knowledge(…)` call found in a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeRef {
    pub id: String,
    /// The weakest tier the call accepts, when it names one.
    pub tier: Option<Tier>,
    /// 1-based, counted in the body.
    pub line: usize,
}

/// Why a `knowledge()` call or an include cannot be served. Names the file, never a render
/// variable: nothing here has seen one.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DependencyProblem {
    #[error(
        "knowledge() takes the concept id as a string literal, optionally followed by a trust tier, such as knowledge(\"billing/refunds\", \"human-reviewed\")"
    )]
    NotLiteral,
    #[error(
        "not a concept id: use its path under knowledge/ without `.md`, such as billing/refunds"
    )]
    BadId,
    #[error(
        "include, import, from and extends take the partial id as a string literal, such as {{% include \"support/tone\" %}}"
    )]
    IncludeNotLiteral,
    #[error(
        "not a partial id: use its path under partials/ without `.jinja`, such as support/tone"
    )]
    BadPartialId,
    #[error("unknown trust tier `{0}`: use unverified, machine-confirmed or human-reviewed")]
    UnknownTier(String),
    #[error("{0}")]
    Unreadable(String),
    #[error("{path} is not an OKF concept: {reason}")]
    NotAConcept { path: String, reason: String },
    #[error("{path} is {found}, and this prompt asks for {required}")]
    BelowTier {
        path: String,
        required: &'static str,
        found: &'static str,
    },
}

/// A concept file, parsed: what `knowledge()` inserts and how far it was verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Concept {
    pub tier: Tier,
    /// The Markdown body without its surrounding blank lines: where it sits in the prompt is
    /// the author's to decide, around the call.
    pub body: String,
}

/// Parses an OKF concept file. Requires what OKF requires — frontmatter with a non-empty
/// `type` — and reads `verified` for the tier. Unknown keys are ignored, as OKF asks.
pub fn parse_concept(path: &str, source: &str) -> Result<Concept, DependencyProblem> {
    let not_a_concept = |reason: String| DependencyProblem::NotAConcept {
        path: path.to_string(),
        reason,
    };
    let (frontmatter, body) =
        split_frontmatter(source).map_err(|cause| not_a_concept(cause.to_string()))?;
    let meta: Yaml = serde_yaml_ng::from_str(frontmatter)
        .map_err(|_| not_a_concept("its frontmatter is not YAML".to_string()))?;
    let has_type = meta
        .get("type")
        .and_then(Yaml::as_str)
        .is_some_and(|kind| !kind.trim().is_empty());
    if !has_type {
        return Err(not_a_concept("it has no `type`".to_string()));
    }
    let body = body.trim_start_matches(['\n', '\r']).trim_end();
    Ok(Concept {
        tier: tier_of(meta.get("verified")),
        // A NUL would forge a role marker (D-035). Shown, not dropped, as for caller data.
        body: body.replace('\0', REPLACEMENT),
    })
}

/// `verified` is a list of `{by, at}` entries, or one bare entry.
fn tier_of(verified: Option<&Yaml>) -> Tier {
    let actors: Vec<&str> = match verified {
        Some(Yaml::Sequence(entries)) => entries.iter().filter_map(actor).collect(),
        Some(entry @ Yaml::Mapping(_)) => actor(entry).into_iter().collect(),
        _ => Vec::new(),
    };
    if actors.iter().any(|by| by.starts_with("human:")) {
        Tier::HumanReviewed
    } else if actors.is_empty() {
        Tier::Unverified
    } else {
        Tier::MachineConfirmed
    }
}

fn actor(entry: &Yaml) -> Option<&str> {
    entry.get("by").and_then(Yaml::as_str)
}

/// Every `knowledge(…)` call in a Jinja body, in order.
///
/// Looks only inside `{{ … }}` and `{% … %}`, skipping comments and `{% raw %}` blocks, so
/// prose that says "knowledge (" is never a call. A call whose arguments are not string
/// literals is an error rather than a miss: a concept the builder cannot see would ship as a
/// hole.
pub fn scan(body: &str) -> Result<Vec<KnowledgeRef>, (usize, DependencyProblem)> {
    let mut refs = Vec::new();
    for_each_tag(body, |_, inner, inner_start| {
        calls_in(inner, |offset, call| {
            let line = line_of(body, inner_start + offset);
            match call {
                Ok((id, tier)) => {
                    refs.push(KnowledgeRef { id, tier, line });
                    Ok(())
                }
                Err(problem) => Err((line, problem)),
            }
        })
    })?;
    Ok(refs)
}

/// Calls `found(is_statement, inner, inner_start)` for each `{{ … }}` and `{% … %}` tag of a
/// Jinja body, skipping comments and `{% raw %}` blocks. An unterminated tag ends the walk: the
/// template compiler reports it with its own line.
pub(crate) fn for_each_tag<E>(
    body: &str,
    mut found: impl FnMut(bool, &str, usize) -> Result<(), E>,
) -> Result<(), E> {
    let mut at = 0;
    while let Some(open) = find_tag(body, at) {
        let kind = &body[open..open + 2];
        let close_tag = match kind {
            "{#" => "#}",
            "{%" => "%}",
            _ => "}}",
        };
        let inner_start = open + 2;
        let Some(close) = body[inner_start..].find(close_tag).map(|i| inner_start + i) else {
            break;
        };
        let inner = &body[inner_start..close];
        at = close + 2;
        if kind == "{#" {
            continue;
        }
        if kind == "{%" && is_tag(inner, "raw") {
            match find_endraw(body, at) {
                Some(end) => at = end,
                None => break,
            }
            continue;
        }
        found(kind == "{%", inner, inner_start)?;
    }
    Ok(())
}

/// Checks a concept id: a relative path of plain segments, without the `.md`, and not one of
/// OKF's reserved files.
pub fn is_concept_id(id: &str) -> bool {
    let plain = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let last = id.rsplit('/').next().unwrap_or_default();
    id.split('/').all(plain) && !id.ends_with(".md") && last != "index" && last != "log"
}

fn find_tag(body: &str, from: usize) -> Option<usize> {
    let bytes = body.as_bytes();
    (from..bytes.len().saturating_sub(1))
        .find(|&i| bytes[i] == b'{' && matches!(bytes[i + 1], b'{' | b'%' | b'#'))
}

/// `inner` is `name`, give or take whitespace and the `-`/`+` whitespace controls.
fn is_tag(inner: &str, name: &str) -> bool {
    inner.trim_matches(|c: char| c.is_whitespace() || c == '-' || c == '+') == name
}

/// Where the text after `{% endraw %}` starts.
fn find_endraw(body: &str, from: usize) -> Option<usize> {
    let mut at = from;
    while let Some(open) = body[at..].find("{%").map(|i| at + i) {
        let close = body[open + 2..].find("%}").map(|i| open + 2 + i)?;
        if is_tag(&body[open + 2..close], "endraw") {
            return Some(close + 2);
        }
        at = close + 2;
    }
    None
}

pub(crate) fn line_of(body: &str, offset: usize) -> usize {
    body[..offset].matches('\n').count() + 1
}

type Call = Result<(String, Option<Tier>), DependencyProblem>;

/// Finds each `knowledge(` in one tag's text and parses its arguments.
fn calls_in<E>(inner: &str, mut found: impl FnMut(usize, Call) -> Result<(), E>) -> Result<(), E> {
    const NAME: &str = "knowledge";
    let bytes = inner.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(start) = inner[from..].find(NAME).map(|i| from + i) {
        from = start + NAME.len();
        let before_ok = start == 0 || !(ident(bytes[start - 1]) || bytes[start - 1] == b'.');
        let after = inner[from..].trim_start();
        if !before_ok || (from < bytes.len() && ident(bytes[from])) || !after.starts_with('(') {
            continue;
        }
        found(start, parse_args(&after[1..]))?;
    }
    Ok(())
}

/// `"id")` or `"id", "tier")`, whitespace allowed between the tokens.
fn parse_args(text: &str) -> Call {
    let (id, rest) = literal(text.trim_start()).ok_or(DependencyProblem::NotLiteral)?;
    let rest = rest.trim_start();
    let (tier, rest) = match rest.strip_prefix(',') {
        Some(after) => {
            let (tier, rest) = literal(after.trim_start()).ok_or(DependencyProblem::NotLiteral)?;
            let tier = Tier::parse(tier)
                .ok_or_else(|| DependencyProblem::UnknownTier(tier.to_string()))?;
            (Some(tier), rest.trim_start())
        }
        None => (None, rest),
    };
    if !rest.starts_with(')') {
        return Err(DependencyProblem::NotLiteral);
    }
    if !is_concept_id(id) {
        return Err(DependencyProblem::BadId);
    }
    Ok((id.to_string(), tier))
}

/// A quoted string without escapes, and the text after its closing quote.
pub(crate) fn literal(text: &str) -> Option<(&str, &str)> {
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let rest = &text[1..];
    let end = rest.find(quote)?;
    let value = &rest[..end];
    (!value.contains('\\')).then_some((value, &rest[end + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(body: &str) -> Vec<(String, Option<Tier>, usize)> {
        scan(body)
            .expect("scans")
            .into_iter()
            .map(|r| (r.id, r.tier, r.line))
            .collect()
    }

    #[test]
    fn calls_are_found_with_their_tier_and_line() {
        let body = "Policy:\n{{ knowledge(\"billing/refunds\") }}\n{{ knowledge('faq', \"human-reviewed\") }}\n";
        assert_eq!(
            ids(body),
            [
                ("billing/refunds".into(), None, 2),
                ("faq".into(), Some(Tier::HumanReviewed), 3)
            ]
        );
    }

    #[test]
    fn prose_comments_and_raw_blocks_are_not_calls() {
        let body = "Use your knowledge (if any).\n{# knowledge(x) #}\n{% raw %}{{ knowledge(\"no\") }}{% endraw %}\n{{ my_knowledge(\"x\") }}{{ obj.knowledge(\"y\") }}\n";
        assert!(ids(body).is_empty());
    }

    #[test]
    fn a_call_inside_a_statement_is_found() {
        let body = "{% set policy = knowledge(\"billing/refunds\") %}{{ policy }}";
        assert_eq!(ids(body), [("billing/refunds".into(), None, 1)]);
    }

    #[test]
    fn a_dynamic_argument_is_refused_with_its_line() {
        let err = scan("a\n{{ knowledge(topic) }}").expect_err("not a literal");
        assert_eq!(err, (2, DependencyProblem::NotLiteral));
        let err = scan("{{ knowledge(\"a\" ~ b) }}").expect_err("concatenated");
        assert_eq!(err.1, DependencyProblem::NotLiteral);
    }

    #[test]
    fn ids_and_tiers_are_checked() {
        for bad in [
            "../secrets",
            "/abs",
            "a//b",
            "faq.md",
            "billing/index",
            "log",
            "",
        ] {
            assert!(!is_concept_id(bad), "{bad}");
        }
        assert!(is_concept_id("billing/refunds-v2"));
        let err = scan("{{ knowledge(\"faq\", \"trusted\") }}").expect_err("unknown tier");
        assert_eq!(err.1, DependencyProblem::UnknownTier("trusted".into()));
    }

    #[test]
    fn a_concept_needs_a_type_and_its_tier_comes_from_verified() {
        let path = "knowledge/faq.md";
        let human = "---\ntype: policy\nverified:\n  - by: promptfs/0.4\n  - by: human:ana\n---\n\nBody.\n\n";
        let concept = parse_concept(path, human).expect("a concept");
        assert_eq!(concept.tier, Tier::HumanReviewed);
        assert_eq!(concept.body, "Body.");

        let tool = "---\ntype: policy\nverified: {by: linter/1, at: 2026-01-01}\n---\nB\n";
        assert_eq!(
            parse_concept(path, tool).unwrap().tier,
            Tier::MachineConfirmed
        );
        let plain = "---\ntype: policy\n---\nB\n";
        assert_eq!(parse_concept(path, plain).unwrap().tier, Tier::Unverified);

        let untyped = "---\ntitle: x\n---\nB\n";
        assert!(matches!(
            parse_concept(path, untyped),
            Err(DependencyProblem::NotAConcept { .. })
        ));
        assert!(parse_concept(path, "no frontmatter").is_err());
    }

    #[test]
    fn a_nul_in_a_concept_cannot_forge_a_role() {
        let concept = parse_concept("k.md", "---\ntype: x\n---\na\0b\n").unwrap();
        assert!(!concept.body.contains('\0'));
    }
}
