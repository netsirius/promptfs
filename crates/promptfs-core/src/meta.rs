//! The frontmatter half of a `.prompt.md`.
//!
//! Splitting a file into this and its Jinja body is task 3; this module only describes the
//! shape the YAML deserializes into.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

/// A prompt's frontmatter, deserialized from the YAML block the file opens with.
///
/// The managed-repo contract fixes these field names: a rename breaks repositories we do not
/// control. Unknown fields are accepted rather than rejected — see docs/decisions.md D-021.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PromptMeta {
    /// Not an address. A prompt is addressed as `<namespace>/<name>`, and the namespace comes
    /// from the file's directory, not from here.
    pub name: String,

    #[serde(default)]
    pub description: Option<String>,

    /// Advisory: PromptFS never calls a model. It travels in the render result so the caller
    /// configures their client from the prompt instead of from their own code.
    #[serde(default)]
    pub model: Option<String>,

    /// Advisory, like `model`.
    #[serde(default)]
    pub temperature: Option<f32>,

    /// Every other model setting — `max_tokens`, `top_p`, `stop`, a provider's own options —
    /// passed through as written. PromptFS never reads it, so a provider adding a setting
    /// needs no release of ours. See D-033.
    #[serde(default)]
    pub config: BTreeMap<String, serde_yaml_ng::Value>,

    /// Declared by the author, not inferred from the template: that is what lets a missing
    /// input be caught before rendering starts, with a better error than the engine gives.
    /// Written as a list of names or as a map of name to [`InputSpec`]; see D-033.
    #[serde(default)]
    pub inputs: Inputs,

    /// The address (`<namespace>/<name>`) of the prompt that replaces this one. Informational:
    /// routing still follows `deployments.yaml`, and `check` warns while a superseded prompt
    /// is deployed. The key and its meaning follow OKF's `superseded_by`. See D-040.
    #[serde(default)]
    pub superseded_by: Option<String>,
}

/// The declared inputs, in the order the author wrote them: the first missing one is the one
/// an error names (D-029), so the order is part of the contract.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Inputs(Vec<InputSpec>);

impl Inputs {
    pub fn iter(&self) -> std::slice::Iter<'_, InputSpec> {
        self.0.iter()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|input| input.name.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One declared input. A bare name in the list form is a required input of any type.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InputSpec {
    pub name: String,
    pub description: Option<String>,
    /// `None` accepts any value, which is what the list form has always meant.
    pub kind: Option<InputKind>,
    /// An input that may be left out. The template then tests it with `is defined`.
    pub optional: bool,
    /// Used when the caller leaves the input out. An input with a default is never missing.
    pub default: Option<serde_yaml_ng::Value>,
}

/// The type a declared input must have. An unknown name fails the file: an older reader that
/// ignored it would accept values the author meant to refuse (D-021's exception).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputKind {
    String,
    Number,
    Integer,
    Boolean,
    Array,
    Object,
}

impl InputKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

/// The map form's value. `type` is the YAML key authors know from JSON Schema and dotprompt.
#[derive(Deserialize)]
struct InputFields {
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<InputKind>,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    default: Option<serde_yaml_ng::Value>,
}

impl InputSpec {
    fn named(name: String) -> Self {
        Self {
            name,
            ..Self::default()
        }
    }

    fn with_fields(name: String, fields: InputFields) -> Self {
        Self {
            name,
            description: fields.description,
            kind: fields.kind,
            optional: fields.optional,
            default: fields.default,
        }
    }
}

impl<'de> Deserialize<'de> for Inputs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(InputsVisitor)
    }
}

struct InputsVisitor;

impl<'de> Visitor<'de> for InputsVisitor {
    type Value = Inputs;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list of input names or a map of input name to its declaration")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Inputs, A::Error> {
        let mut inputs = Vec::new();
        while let Some(name) = seq.next_element::<String>()? {
            push_unique(&mut inputs, InputSpec::named(name))?;
        }
        Ok(Inputs(inputs))
    }

    // A map is visited in file order, which is what keeps D-029's "first declared" meaningful.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Inputs, A::Error> {
        let mut inputs = Vec::new();
        while let Some(name) = map.next_key::<String>()? {
            let fields: Option<InputFields> = map.next_value()?;
            let spec = match fields {
                Some(fields) => InputSpec::with_fields(name, fields),
                None => InputSpec::named(name),
            };
            push_unique(&mut inputs, spec)?;
        }
        Ok(Inputs(inputs))
    }
}

/// `serde_yaml_ng` keeps the last of two equal keys silently; two declarations of one input
/// are a typo whichever form they are written in.
fn push_unique<E: de::Error>(inputs: &mut Vec<InputSpec>, spec: InputSpec) -> Result<(), E> {
    if inputs.iter().any(|input| input.name == spec.name) {
        return Err(E::custom(format_args!(
            "input `{}` is declared twice",
            spec.name
        )));
    }
    inputs.push(spec);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frontmatter of the fixture prompt, verbatim from the `fixture-repo` skill.
    const FRONTMATTER: &str = "\
name: classifier
description: Classifies user intent for technical support.
model: gpt-4o-mini
temperature: 0.1
inputs:
  - user_input
  - customer_tier
";

    #[test]
    fn deserializes_the_fixture_frontmatter() {
        let meta: PromptMeta = serde_yaml_ng::from_str(FRONTMATTER).expect("valid frontmatter");
        assert_eq!(meta.name, "classifier");
        assert_eq!(meta.model.as_deref(), Some("gpt-4o-mini"));
        assert!(meta.inputs.names().eq(["user_input", "customer_tier"]));
    }

    #[test]
    fn only_name_is_required() {
        let meta: PromptMeta = serde_yaml_ng::from_str("name: bare").expect("name alone is valid");
        assert_eq!(meta.description, None);
        assert!(meta.inputs.is_empty());
    }

    /// The wheel doing the reading cannot be made to upgrade, so a field added later must not
    /// fail a file written for an older version. See D-021.
    #[test]
    fn an_unknown_field_does_not_fail_the_parse() {
        let meta: PromptMeta = serde_yaml_ng::from_str("name: bare\nfuture_field: 7\n")
            .expect("unknown fields are tolerated");
        assert_eq!(meta.name, "bare");
    }

    const TYPED: &str = "\
name: typed
inputs:
  user_input:
    type: string
    description: What the customer wrote.
  customer_tier:
    type: string
    optional: true
  max_items:
    type: integer
    default: 3
  note:
";

    #[test]
    fn the_map_form_declares_types_defaults_and_optionals_in_file_order() {
        let meta: PromptMeta = serde_yaml_ng::from_str(TYPED).expect("valid frontmatter");
        assert!(
            meta.inputs
                .names()
                .eq(["user_input", "customer_tier", "max_items", "note"])
        );
        let specs: Vec<&InputSpec> = meta.inputs.iter().collect();
        assert_eq!(specs[0].kind, Some(InputKind::String));
        assert_eq!(
            specs[0].description.as_deref(),
            Some("What the customer wrote.")
        );
        assert!(specs[1].optional);
        assert_eq!(specs[2].default, Some(serde_yaml_ng::Value::from(3)));
        assert_eq!(
            specs[3],
            &InputSpec::named("note".to_string()),
            "bare key = list entry"
        );
    }

    /// An older reader ignoring a type it does not know would accept what the author refused.
    #[test]
    fn an_unknown_input_type_fails_the_parse() {
        let err = serde_yaml_ng::from_str::<PromptMeta>("name: x\ninputs:\n  a:\n    type: date\n")
            .expect_err("date is not a type");
        assert!(err.to_string().contains("date"), "{err}");
    }

    #[test]
    fn an_input_declared_twice_fails_the_parse() {
        for yaml in [
            "name: x\ninputs: [a, b, a]\n",
            "name: x\ninputs:\n  a:\n  a:\n    type: string\n",
        ] {
            let err = serde_yaml_ng::from_str::<PromptMeta>(yaml).expect_err("a twice");
            assert!(err.to_string().contains("declared twice"), "{yaml}: {err}");
        }
    }

    #[test]
    fn config_is_passed_through_as_written() {
        let meta: PromptMeta = serde_yaml_ng::from_str(
            "name: x\nconfig:\n  max_tokens: 512\n  stop: [\"###\"]\n  reasoning_effort: low\n",
        )
        .expect("valid frontmatter");
        assert_eq!(meta.config["max_tokens"], serde_yaml_ng::Value::from(512));
        assert_eq!(
            meta.config["reasoning_effort"],
            serde_yaml_ng::Value::from("low")
        );
        assert_eq!(meta.config.len(), 3);
    }
}
