//! A prompt file, compiled once and rendered many times.
//!
//! The one place in the workspace that builds a minijinja `Environment` (invariant 3): the
//! server, the wheel and the Studio preview all get their escaping and their undefined policy
//! from here, or they do not get them at all.

use minijinja::value::ValueKind;
use minijinja::{AutoEscape, Environment, UndefinedBehavior, Value};
use serde::Serialize;

use std::collections::BTreeMap;

use crate::error::PromptError;
use crate::include::{self, IncludeRef, partial_path};
use crate::knowledge::{self, Concept, DependencyProblem, KnowledgeRef, concept_path};
use crate::message::{self, Message, Role};
use crate::meta::{InputKind, PromptMeta};
use crate::parse::split_frontmatter;

/// Line 1 is the opening `---`, so the YAML block always starts on line 2.
const FRONTMATTER_FIRST_LINE: usize = 2;

/// A prompt whose frontmatter is parsed and whose body is compiled — the unit the server
/// caches and the SDK holds resident. Built once per source, rendered per call.
#[derive(Debug)]
pub struct CompiledPrompt {
    /// Repo-relative path: the template's name inside the environment, and what every error
    /// names.
    prompt_path: String,
    meta: PromptMeta,
    /// Each declared input's default as an engine value, parallel to `meta.inputs`. Converted
    /// once here so that a render applying one does no YAML conversion (invariant 6).
    input_defaults: Vec<Option<Value>>,
    /// Whether the body can call `role()` or `history()`. When it cannot, rendering skips the
    /// sanitizing and the splitting entirely.
    uses_roles: bool,
    env: Environment<'static>,
}

impl CompiledPrompt {
    /// Splits `source`, parses the frontmatter and compiles the body, in that order. Every
    /// error names `prompt_path` and, where there is one, the line *in the file*: the two
    /// helpers at the bottom rebase the block-relative lines serde and minijinja report.
    ///
    /// Two settings go on the environment **before** the template is added, because minijinja
    /// fixes both when it compiles it — the other order compiles with the defaults and the
    /// settings guard nothing:
    ///
    /// - autoescape off (invariant 3): the default is chosen from the template *name's*
    ///   extension, and the name here is a repo path;
    /// - keep the trailing newline: the default strips it, and the body is verbatim — that
    ///   newline is part of what the model receives (`CLASSIFIER_BODY` pins it).
    ///
    /// `source` is `&str`, not bytes: a file that is not UTF-8 is the caller's error to
    /// report, with the path still in hand.
    pub fn compile(prompt_path: &str, source: &str) -> Result<Self, PromptError> {
        Self::compile_with(prompt_path, source, |needed| {
            Err(format!(
                "{} cannot be read here: this caller reads no other file",
                needed.path()
            ))
        })
    }

    /// [`compile`](Self::compile), with `read(needed)` returning the text of an OKF concept
    /// (D-049) or a partial (D-050) the body names — read at the prompt's own commit, or from
    /// the same working tree — or saying in one line why it cannot. Called once per file, and
    /// never for a body that names none.
    pub fn compile_with<F>(prompt_path: &str, source: &str, read: F) -> Result<Self, PromptError>
    where
        F: FnMut(Dependency<'_>) -> Result<String, String>,
    {
        let (frontmatter, body) =
            split_frontmatter(source).map_err(|cause| PromptError::InvalidFormat {
                prompt_path: prompt_path.to_string(),
                cause,
            })?;

        let meta: PromptMeta = serde_yaml_ng::from_str(frontmatter).map_err(|cause| {
            PromptError::InvalidFrontmatter {
                prompt_path: prompt_path.to_string(),
                line: cause
                    .location()
                    .map(|at| frontmatter_line_in_file(at.line())),
                cause,
            }
        })?;

        let mut env = Environment::new();
        env.set_auto_escape_callback(|_| AutoEscape::None);
        env.set_keep_trailing_newline(true);
        // A typo'd variable fails the render instead of shipping a hole to the model. See D-029.
        env.set_undefined_behavior(UndefinedBehavior::Strict);
        // Roles and history. See D-035.
        env.add_function("role", message::role);
        env.add_function("history", message::history);
        env.add_template_owned(prompt_path.to_string(), body.to_string())
            .map_err(|cause| PromptError::InvalidTemplate {
                prompt_path: prompt_path.to_string(),
                line: cause.line().map(|at| body_line_in_file(source, body, at)),
                cause,
            })?;

        let Loaded { concepts, partials } = load_dependencies(prompt_path, source, body, read)?;
        let mut uses_roles = message::may_use_roles(body);
        for (id, text) in partials {
            uses_roles |= message::may_use_roles(&text);
            let path = partial_path(&id);
            env.add_template_owned(id, text)
                .map_err(|cause| PromptError::InvalidTemplate {
                    prompt_path: path,
                    line: cause.line(),
                    cause,
                })?;
        }
        if !concepts.is_empty() {
            // Converted once: a `Value` string clones as a reference count (invariant 6).
            let concepts: BTreeMap<String, Value> = concepts
                .into_iter()
                .map(|(id, body)| (id, Value::from(body)))
                .collect();
            env.add_function(
                "knowledge",
                move |id: &str, _tier: Option<&str>| -> Result<Value, minijinja::Error> {
                    concepts.get(id).cloned().ok_or_else(|| {
                        minijinja::Error::new(
                            minijinja::ErrorKind::InvalidOperation,
                            "knowledge() was called with a concept the prompt did not name",
                        )
                    })
                },
            );
        }

        let input_defaults = meta
            .inputs
            .iter()
            .map(|input| input.default.as_ref().map(Value::from_serialize))
            .collect();

        Ok(Self {
            prompt_path: prompt_path.to_string(),
            meta,
            input_defaults,
            uses_roles,
            env,
        })
    }

    /// Renders the compiled body with `variables`.
    ///
    /// This is the call path of invariant 6: looking the template up is a map lookup and
    /// rendering allocates the output `String` and nothing else, unless a declared default has
    /// to be merged in. Anything that parses or compiles belongs in [`compile`](Self::compile).
    ///
    /// Declared `inputs:` are checked first, so a missing or mistyped one is named in the
    /// error; the engine's strict mode only catches what the author did not declare, and
    /// names nothing.
    ///
    /// The result is one string: any `role()` in the body is dropped. A caller that sends chat
    /// messages wants [`render_messages`](Self::render_messages).
    pub fn render(&self, variables: impl Serialize) -> Result<String, PromptError> {
        let rendered = self.render_marked(variables)?;
        Ok(if self.uses_roles {
            message::strip_markers(rendered)
        } else {
            rendered
        })
    }

    /// Renders the body and splits it into chat messages on its `{{ role("…") }}` and
    /// `{{ history(…) }}` calls. A body with neither is one user message. See D-035.
    pub fn render_messages(&self, variables: impl Serialize) -> Result<Vec<Message>, PromptError> {
        let rendered = self.render_marked(variables)?;
        if self.uses_roles {
            return Ok(message::split(&rendered));
        }
        // No markers to look for, and the caller's text was not sanitized: never split it.
        let content = rendered.trim();
        Ok(if content.is_empty() {
            Vec::new()
        } else {
            vec![Message {
                role: Role::User,
                content: content.to_string(),
            }]
        })
    }

    /// The rendered body with its role markers still in it.
    fn render_marked(&self, variables: impl Serialize) -> Result<String, PromptError> {
        // Converted once and handed to the engine as is: minijinja would convert anyway, so
        // the check costs no second conversion (invariant 6).
        let variables = Value::from_serialize(&variables);
        let variables = self.check_inputs(variables)?;
        // Only a body that can write markers needs the caller's data kept free of them.
        let variables = if self.uses_roles {
            message::sanitize(variables)
        } else {
            variables
        };

        let template = self.env.get_template(&self.prompt_path).map_err(|cause| {
            PromptError::RenderFailed {
                prompt_path: self.prompt_path.clone(),
                cause,
            }
        })?;

        template
            .render(&variables)
            .map_err(|cause| PromptError::RenderFailed {
                prompt_path: self.prompt_path.clone(),
                cause,
            })
    }

    /// Walks the declared inputs in declaration order: the first absent one without a default
    /// or `optional: true` fails, as does the first whose value has the wrong type. Returns the
    /// variables with any defaults merged in — the same value, untouched, when none applies.
    fn check_inputs(&self, variables: Value) -> Result<Value, PromptError> {
        let mut defaults = Vec::new();
        for (input, default) in self.meta.inputs.iter().zip(&self.input_defaults) {
            // A supplied `None` is a value, not an absence: only undefined counts as missing.
            let supplied = variables
                .get_attr(&input.name)
                .ok()
                .filter(|value| !value.is_undefined());
            match (supplied, default) {
                (Some(value), _) => {
                    if let Some(kind) = input.kind.filter(|&kind| !has_kind(&value, kind)) {
                        return Err(PromptError::InputWrongType {
                            input_name: input.name.clone(),
                            expected: kind.as_str(),
                            prompt_path: self.prompt_path.clone(),
                        });
                    }
                }
                (None, Some(default)) => defaults.push((input.name.as_str(), default.clone())),
                (None, None) if input.optional => {}
                (None, None) => {
                    return Err(PromptError::InputNotFound {
                        input_name: input.name.clone(),
                        prompt_path: self.prompt_path.clone(),
                    });
                }
            }
        }
        if defaults.is_empty() {
            return Ok(variables);
        }
        let supplied = variables
            .try_iter()
            .into_iter()
            .flatten()
            .filter_map(|key| {
                let value = variables.get_item(&key).ok()?;
                Some((key.as_str()?.to_string(), value))
            });
        let defaults = defaults
            .into_iter()
            .map(|(name, value)| (name.to_string(), value));
        Ok(Value::from_iter(supplied.chain(defaults)))
    }

    /// The frontmatter, parsed once at compile time. `model` and `temperature` travel with
    /// the render result so the caller configures its client from the prompt.
    pub fn meta(&self) -> &PromptMeta {
        &self.meta
    }
}

/// Whether `value` is of the declared `kind`. A null is of no kind: an author who declares a
/// type and accepts null writes `optional: true` and leaves the input out instead.
fn has_kind(value: &Value, kind: InputKind) -> bool {
    match kind {
        InputKind::String => value.kind() == ValueKind::String,
        InputKind::Number => value.kind() == ValueKind::Number,
        InputKind::Integer => value.is_integer(),
        InputKind::Boolean => value.kind() == ValueKind::Bool,
        InputKind::Array => value.kind() == ValueKind::Seq,
        InputKind::Object => value.kind() == ValueKind::Map,
    }
}

/// File line of a line serde reported inside the YAML block.
fn frontmatter_line_in_file(line_in_frontmatter: usize) -> usize {
    line_in_frontmatter + FRONTMATTER_FIRST_LINE - 1
}

/// File line of a line minijinja reported inside the body.
///
/// The body is the tail of `source` (`split_frontmatter` guarantees it), so the lines before
/// it are counted once here, at compile time, and never on the render path.
/// A file a prompt names besides itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dependency<'a> {
    /// An OKF concept, by id: `knowledge/<id>.md` (D-049).
    Concept(&'a str),
    /// A partial, by id: `partials/<id>.jinja` (D-050).
    Partial(&'a str),
}

impl Dependency<'_> {
    pub fn path(&self) -> String {
        match self {
            Self::Concept(id) => concept_path(id),
            Self::Partial(id) => partial_path(id),
        }
    }
}

struct Loaded {
    /// Concept id → the body `knowledge()` inserts.
    concepts: BTreeMap<String, String>,
    /// Partial id → its template text.
    partials: BTreeMap<String, String>,
}

/// Every concept and partial the body names, following partials into the partials they name.
/// A problem is reported in the file where the call is: the prompt, or the partial.
fn load_dependencies<F>(
    prompt_path: &str,
    source: &str,
    body: &str,
    mut read: F,
) -> Result<Loaded, PromptError>
where
    F: FnMut(Dependency<'_>) -> Result<String, String>,
{
    let mut concepts: BTreeMap<String, Concept> = BTreeMap::new();
    let mut partials: BTreeMap<String, String> = BTreeMap::new();
    // (file the text came from, line offset of the text in that file, the text)
    let mut pending: Vec<(String, usize, String)> = vec![(
        prompt_path.to_string(),
        body_line_in_file(source, body, 1) - 1,
        body.to_string(),
    )];
    while let Some((file, offset, text)) = pending.pop() {
        let knowledge_failed = |concept: Option<&str>, line: usize, problem: DependencyProblem| {
            PromptError::Knowledge {
                prompt_path: file.clone(),
                concept: concept.map(str::to_string),
                line: Some(offset + line),
                problem: Box::new(problem),
            }
        };
        let refs = knowledge::scan(&text)
            .map_err(|(line, problem)| knowledge_failed(None, line, problem))?;
        for KnowledgeRef { id, tier, line } in refs {
            if !concepts.contains_key(&id) {
                let path = concept_path(&id);
                let concept = read(Dependency::Concept(&id))
                    .map_err(DependencyProblem::Unreadable)
                    .and_then(|text| knowledge::parse_concept(&path, &text))
                    .map_err(|problem| knowledge_failed(Some(&id), line, problem))?;
                concepts.insert(id.clone(), concept);
            }
            let found = concepts[&id].tier;
            if let Some(required) = tier.filter(|&required| found < required) {
                let problem = DependencyProblem::BelowTier {
                    path: concept_path(&id),
                    required: required.as_str(),
                    found: found.as_str(),
                };
                return Err(knowledge_failed(Some(&id), line, problem));
            }
        }

        let include_failed = |partial: Option<&str>, line: usize, problem| PromptError::Include {
            prompt_path: file.clone(),
            partial: partial.map(str::to_string),
            line: Some(offset + line),
            problem: Box::new(problem),
        };
        let includes =
            include::scan(&text).map_err(|(line, problem)| include_failed(None, line, problem))?;
        for IncludeRef { id, line } in includes {
            if partials.contains_key(&id) {
                continue;
            }
            let partial = read(Dependency::Partial(&id)).map_err(|cause| {
                include_failed(Some(&id), line, DependencyProblem::Unreadable(cause))
            })?;
            partials.insert(id.clone(), partial.clone());
            pending.push((partial_path(&id), 0, partial));
        }
    }
    Ok(Loaded {
        concepts: concepts.into_iter().map(|(id, c)| (id, c.body)).collect(),
        partials,
    })
}

fn body_line_in_file(source: &str, body: &str, line_in_body: usize) -> usize {
    let body_start = source.len() - body.len();
    source[..body_start].matches('\n').count() + line_in_body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FormatError;
    use crate::fixtures::{CLASSIFIER, CLASSIFIER_PATH};
    use minijinja::context;

    /// A render variable: caller data.
    const SECRET: &str = "CARD-4111-1111-1111";

    fn classifier() -> CompiledPrompt {
        CompiledPrompt::compile(CLASSIFIER_PATH, CLASSIFIER).expect("the fixture compiles")
    }

    /// The test this task exists for. A `CompiledPrompt` that still borrows `source` passes
    /// every other test here — the fixtures are `&'static str` — and only fails when the
    /// source is dropped before the render, which is what a cache or a thread hand-off does.
    #[test]
    fn the_source_may_die_before_the_first_render() {
        let prompt = {
            let owned = String::from(CLASSIFIER);
            CompiledPrompt::compile(CLASSIFIER_PATH, &owned)
        };
        let body = prompt
            .expect("compiles")
            .render(context! { user_input => "Where is my order?", customer_tier => "gold" })
            .expect("renders after its source is gone");
        assert!(body.contains("Customer tier: gold"), "{body}");
    }

    #[test]
    fn compiles_once_and_renders_twice_with_different_variables() {
        let prompt = classifier();
        let gold = prompt
            .render(context! { user_input => "Where is my order?", customer_tier => "gold" })
            .expect("first render");
        let free = prompt
            .render(context! { user_input => "Cancel my plan.", customer_tier => "free" })
            .expect("second render");
        assert_eq!(
            gold,
            "You are a classification assistant.\nCustomer tier: gold\n\n\
             Classify the following and answer in JSON:\nWhere is my order?\n"
        );
        assert_eq!(
            free,
            "You are a classification assistant.\nCustomer tier: free\n\n\
             Classify the following and answer in JSON:\nCancel my plan.\n"
        );
    }

    #[test]
    fn exposes_the_parsed_frontmatter() {
        let prompt = classifier();
        assert_eq!(prompt.meta().name, "classifier");
        assert_eq!(prompt.meta().model.as_deref(), Some("gpt-4o-mini"));
        assert!(
            prompt
                .meta()
                .inputs
                .names()
                .eq(["user_input", "customer_tier"])
        );
    }

    /// Invariant 3. minijinja picks escaping from the template name's extension, and the
    /// name here is a path from a repository we do not control. The literal `&` in the body
    /// would survive either way; the one inside the variable is what escaping mangles.
    #[test]
    fn a_prompt_named_html_does_not_escape_ampersands() {
        const HTML_NAMED: &str = "---\nname: html\n---\nTom & Jerry, {{ who }}\n";
        let prompt =
            CompiledPrompt::compile("prompts/x/html.prompt.html", HTML_NAMED).expect("compiles");
        let body = prompt
            .render(context! { who => "Ben & Holly" })
            .expect("renders");
        assert_eq!(body, "Tom & Jerry, Ben & Holly\n");
    }

    #[test]
    fn a_file_with_no_frontmatter_is_wrapped_with_its_path() {
        let err = CompiledPrompt::compile(CLASSIFIER_PATH, "no frontmatter here\n")
            .expect_err("not a prompt file");
        assert!(
            matches!(
                &err,
                PromptError::InvalidFormat { prompt_path, cause: FormatError::MissingStartDelimiter }
                    if prompt_path == CLASSIFIER_PATH
            ),
            "{err:?}"
        );
    }

    /// serde reports line 2 of the block; the author's editor shows line 3 of the file.
    #[test]
    fn invalid_frontmatter_names_the_file_line() {
        const BAD_TEMPERATURE: &str = "---\nname: x\ntemperature: warm\n---\nbody\n";
        let err = CompiledPrompt::compile(CLASSIFIER_PATH, BAD_TEMPERATURE)
            .expect_err("warm is not an f32");
        match err {
            PromptError::InvalidFrontmatter {
                prompt_path, line, ..
            } => {
                assert_eq!(prompt_path, CLASSIFIER_PATH);
                assert_eq!(line, Some(3), "file line, not YAML line");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// A missing `name` is the same failure as a wrong type: the frontmatter is not a
    /// `PromptMeta`. Not a variant of its own.
    #[test]
    fn a_missing_name_is_invalid_frontmatter() {
        const NAMELESS: &str = "---\ndescription: no name\n---\nbody\n";
        let err = CompiledPrompt::compile(CLASSIFIER_PATH, NAMELESS).expect_err("name is required");
        assert!(
            matches!(err, PromptError::InvalidFrontmatter { .. }),
            "{err:?}"
        );
    }

    /// minijinja reports line 2 of the body; the file has three lines before it.
    #[test]
    fn a_body_that_does_not_compile_names_the_file_line() {
        const BAD_BLOCK: &str = "---\nname: x\n---\nfine\n{% if %}\n";
        let err = CompiledPrompt::compile(CLASSIFIER_PATH, BAD_BLOCK).expect_err("if needs a test");
        match err {
            PromptError::InvalidTemplate {
                prompt_path, line, ..
            } => {
                assert_eq!(prompt_path, CLASSIFIER_PATH);
                assert_eq!(line, Some(5), "file line, not body line");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// Invariant 2 on the render path, end to end: the failing operand *is* the caller's
    /// value and the error still does not contain it.
    #[test]
    fn a_render_failure_carries_no_variable_values() {
        const ADDS_A_STRING: &str = "---\nname: x\n---\n{{ card + 1 }}\n";
        let prompt = CompiledPrompt::compile(CLASSIFIER_PATH, ADDS_A_STRING).expect("compiles");
        let err = prompt
            .render(context! { card => SECRET })
            .expect_err("string + number is an invalid operation");
        assert!(matches!(err, PromptError::RenderFailed { .. }), "{err:?}");
        assert!(!err.to_string().contains(SECRET), "Display leaked: {err}");
        assert!(
            !format!("{err:?}").contains(SECRET),
            "Debug leaked: {err:?}"
        );
    }

    #[test]
    fn a_missing_declared_input_is_named_with_its_file() {
        let err = classifier()
            .render(context! { user_input => "Where is my order?" })
            .expect_err("customer_tier is declared and not supplied");
        match &err {
            PromptError::InputNotFound {
                input_name,
                prompt_path,
            } => {
                assert_eq!(input_name, "customer_tier");
                assert_eq!(prompt_path, CLASSIFIER_PATH);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert!(err.to_string().contains(CLASSIFIER_PATH), "{err}");
    }

    /// Deterministic: the same call always names the same input, whatever the map order.
    #[test]
    fn with_several_missing_the_first_declared_is_named() {
        let err = classifier()
            .render(context! {})
            .expect_err("nothing supplied");
        assert!(
            matches!(&err, PromptError::InputNotFound { input_name, .. } if input_name == "user_input"),
            "{err:?}"
        );
    }

    /// Pins the comment in `check_inputs`: an explicit null is supplied.
    #[test]
    fn a_declared_input_supplied_as_none_is_not_missing() {
        let body = classifier()
            .render(context! { user_input => "Hi", customer_tier => () })
            .expect("none is a value");
        assert!(body.contains("Customer tier: None"), "{body}");
    }

    /// The typo case: `inputs:` cannot catch a variable the author never declared, so the
    /// engine has to.
    #[test]
    fn an_undeclared_variable_fails_the_render() {
        const TYPO: &str = "---\nname: x\n---\nTier: {{ custmer_tier }}\n";
        let prompt = CompiledPrompt::compile(CLASSIFIER_PATH, TYPO).expect("compiles");
        let err = prompt
            .render(context! { customer_tier => "gold" })
            .expect_err("strict undefined");
        assert!(matches!(err, PromptError::RenderFailed { .. }), "{err:?}");
    }

    /// Strict is a contract for authors: an optional variable is written `is defined`.
    #[test]
    fn an_optional_variable_is_tested_with_is_defined() {
        const OPTIONAL: &str =
            "---\nname: x\n---\n{% if note is defined %}{{ note }}{% endif %}.\n";
        let prompt = CompiledPrompt::compile(CLASSIFIER_PATH, OPTIONAL).expect("compiles");
        assert_eq!(prompt.render(context! {}).expect("renders"), ".\n");
    }

    /// The other idiom authors reach for first; D-029 names both.
    #[test]
    fn an_optional_variable_takes_a_default() {
        const DEFAULTED: &str = "---\nname: x\n---\nTone: {{ tone | default(\"neutral\") }}\n";
        let prompt = CompiledPrompt::compile(CLASSIFIER_PATH, DEFAULTED).expect("compiles");
        assert_eq!(
            prompt.render(context! {}).expect("renders"),
            "Tone: neutral\n"
        );
    }

    #[test]
    fn line_helpers_count_from_the_top_of_the_file() {
        assert_eq!(frontmatter_line_in_file(1), 2);
        let source = "---\nname: x\n---\nfirst\nsecond\n";
        let body = &source[source.len() - "first\nsecond\n".len()..];
        assert_eq!(body_line_in_file(source, body, 1), 4);
        assert_eq!(body_line_in_file(source, body, 2), 5);
    }

    const TYPED: &str = "---
name: typed
inputs:
  question:
    type: string
  max_items:
    type: integer
    default: 3
  note:
    optional: true
---
{{ question }} ({{ max_items }}){% if note is defined %} {{ note }}{% endif %}
";

    fn typed() -> CompiledPrompt {
        CompiledPrompt::compile(CLASSIFIER_PATH, TYPED).expect("compiles")
    }

    #[test]
    fn a_left_out_input_takes_its_declared_default() {
        let body = typed()
            .render(context! { question => "Why?" })
            .expect("renders");
        assert_eq!(body, "Why? (3)\n");
    }

    #[test]
    fn a_supplied_value_wins_over_the_default() {
        let body = typed()
            .render(context! { question => "Why?", max_items => 5, note => "thanks" })
            .expect("renders");
        assert_eq!(body, "Why? (5) thanks\n");
    }

    #[test]
    fn an_optional_input_may_be_left_out() {
        assert!(typed().render(context! { question => "Why?" }).is_ok());
    }

    /// The declared type, never the value: the value is caller data (invariant 2).
    #[test]
    fn a_value_of_the_wrong_type_is_named_without_its_value() {
        let err = typed()
            .render(context! { question => "Why?", max_items => SECRET })
            .expect_err("a string is not an integer");
        match &err {
            PromptError::InputWrongType {
                input_name,
                expected,
                ..
            } => {
                assert_eq!(input_name, "max_items");
                assert_eq!(*expected, "integer");
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert!(!err.to_string().contains(SECRET), "{err}");
        assert!(!format!("{err:?}").contains(SECRET), "{err:?}");
    }

    #[test]
    fn a_typed_input_supplied_as_none_is_the_wrong_type() {
        let err = typed()
            .render(context! { question => () })
            .expect_err("null is not a string");
        assert!(matches!(err, PromptError::InputWrongType { .. }), "{err:?}");
    }

    #[test]
    fn a_required_typed_input_left_out_is_still_not_found() {
        let err = typed()
            .render(context! {})
            .expect_err("question is required");
        assert!(
            matches!(&err, PromptError::InputNotFound { input_name, .. } if input_name == "question"),
            "{err:?}"
        );
    }
    const USES_KNOWLEDGE: &str = "---\nname: kb\n---\n{% set p = knowledge(\"billing/refunds\") %}{{ p }}|{{ knowledge(\"billing/refunds\", \"machine-confirmed\") }}\n";

    #[test]
    fn knowledge_inserts_the_concept_body_and_reads_it_once() {
        let mut reads = 0;
        let prompt = CompiledPrompt::compile_with(CLASSIFIER_PATH, USES_KNOWLEDGE, |id| {
            reads += 1;
            assert_eq!(id, Dependency::Concept("billing/refunds"));
            Ok("---\ntype: policy\nverified: {by: linter/1}\n---\n30 days.\n".into())
        })
        .expect("compiles");
        assert_eq!(reads, 1);
        assert_eq!(prompt.render(context! {}).unwrap(), "30 days.|30 days.\n");
    }

    #[test]
    fn a_concept_below_the_asked_tier_fails_the_compile_with_its_line() {
        let err = CompiledPrompt::compile_with(CLASSIFIER_PATH, USES_KNOWLEDGE, |_| {
            Ok("---\ntype: policy\n---\n30 days.\n".into())
        })
        .expect_err("unverified is below machine-confirmed");
        assert_eq!(err.line(), Some(4));
        let message = err.to_string();
        assert!(
            message.contains("knowledge(\"billing/refunds\")"),
            "{message}"
        );
        assert!(message.contains("unverified"), "{message}");
    }

    #[test]
    fn compile_without_a_reader_names_the_concept_it_could_not_read() {
        let err = CompiledPrompt::compile(CLASSIFIER_PATH, USES_KNOWLEDGE).expect_err("no reader");
        assert!(
            err.to_string().contains("knowledge/billing/refunds.md"),
            "{err}"
        );
    }
    /// Partials and a concept, as a working tree or a bundle would hand them over.
    fn shared(needed: Dependency<'_>) -> Result<String, String> {
        match needed {
            Dependency::Partial("support/system") => {
                Ok("{{ role(\"system\") }}{% include \"support/tone\" %}".into())
            }
            Dependency::Partial("support/tone") => Ok("Be brief. {{ knowledge(\"faq\") }}".into()),
            Dependency::Partial("macros") => {
                Ok("{% macro shout(x) %}{{ x | upper }}{% endmacro %}".into())
            }
            Dependency::Partial("broken") => Ok("line 1\n{% if %}".into()),
            Dependency::Concept("faq") => Ok("---\ntype: faq\n---\nNo refunds.\n".into()),
            other => Err(format!("{} does not exist", other.path())),
        }
    }

    #[test]
    fn partials_nest_carry_roles_and_knowledge_and_export_macros() {
        let source = "---\nname: p\ninputs: [q]\n---\n{% include \"support/system\" %}{% import \"macros\" as m %}{{ role(\"user\") }}{{ m.shout(q) }}";
        let prompt =
            CompiledPrompt::compile_with(CLASSIFIER_PATH, source, shared).expect("compiles");
        let messages = prompt.render_messages(context! { q => "hi" }).unwrap();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(messages[0].content, "Be brief. No refunds.");
        assert_eq!(messages[1].content, "HI");
    }

    #[test]
    fn a_missing_partial_is_named_with_the_line_of_its_include() {
        let source = "---\nname: p\n---\nok\n{% include \"nowhere\" %}";
        let err = CompiledPrompt::compile_with(CLASSIFIER_PATH, source, shared).unwrap_err();
        assert_eq!(err.line(), Some(5));
        assert!(err.to_string().contains("partials/nowhere.jinja"), "{err}");
    }

    #[test]
    fn a_partial_that_does_not_compile_is_reported_in_its_own_file() {
        let source = "---\nname: p\n---\n{% include \"broken\" %}";
        let err = CompiledPrompt::compile_with(CLASSIFIER_PATH, source, shared).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("prompt file partials/broken.jinja"),
            "{err}"
        );
        assert_eq!(err.line(), Some(2));
    }
}
