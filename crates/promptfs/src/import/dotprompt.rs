//! dotprompt (`.prompt`, Google's Genkit format): YAML frontmatter with Picoschema inputs over a
//! Handlebars body.

use std::path::Path;

use serde_yaml_ng::{Mapping, Value as Yaml};

use super::handlebars::{self, HISTORY_INPUT};
use super::{Imported, Input, field, frontmatter, kind, stem, text};

/// Frontmatter keys we read. Everything else is kept under `x-dotprompt-<key>`.
const READ: [&str; 6] = ["name", "variant", "description", "model", "config", "input"];

pub fn import(file: &Path, source: &str) -> Result<Imported, Vec<String>> {
    let (front, body) = frontmatter(source)?;
    let mut prompt = Imported::default();

    // `name.variant.prompt`: the variant is part of the file name in dotprompt; here it becomes
    // part of the prompt name, because a variant is another prompt.
    let file_name = stem(file, ".prompt");
    prompt.name = match (text(&front, "name"), text(&front, "variant")) {
        (Some(name), Some(variant)) => super::segment(&format!("{name}-{variant}")),
        (Some(name), None) => super::segment(&name),
        (None, _) => super::segment(&file_name.replace('.', "-")),
    };
    prompt.description = text(&front, "description");
    match field(&front, "model") {
        Some(Yaml::String(model)) => prompt.model = Some(model.clone()),
        Some(other) => {
            prompt
                .extensions
                .insert("x-dotprompt-model".into(), other.clone());
            prompt.warnings.push(
                "`model` is an object; kept as x-dotprompt-model, set `model:` by hand".into(),
            );
        }
        None => {}
    }
    if let Some(Yaml::Mapping(config)) = field(&front, "config") {
        for (key, value) in config {
            if key.as_str() == Some("temperature") {
                prompt.temperature = value.as_f64();
            } else {
                prompt.config.insert(key.clone(), value.clone());
            }
        }
    }

    if let Some(Yaml::Mapping(input)) = field(&front, "input") {
        if let Some(schema) = field(input, "schema") {
            prompt.inputs = inputs(schema).map_err(|e| vec![format!("input.schema: {e}")])?;
        }
        if let Some(Yaml::Mapping(defaults)) = field(input, "default") {
            for (key, value) in defaults {
                let Some(name) = key.as_str() else { continue };
                match prompt.inputs.iter_mut().find(|i| i.name == name) {
                    Some(input) => input.default = Some(value.clone()),
                    None => prompt.inputs.push(Input {
                        default: Some(value.clone()),
                        ..Input::named(name)
                    }),
                }
            }
        }
    }
    if prompt.inputs.is_empty() {
        prompt.warnings.push(
            "no input schema: every variable is required and untyped until `inputs:` declares it"
                .into(),
        );
    }

    let names: Vec<String> = prompt.inputs.iter().map(|i| i.name.clone()).collect();
    let converted = handlebars::to_jinja(&body, &names)?;
    if converted.uses_history && !prompt.inputs.iter().any(|i| i.name == HISTORY_INPUT) {
        prompt.inputs.push(Input {
            kind: Some("array"),
            description: Some("Earlier turns, each {role, content}: dotprompt's history.".into()),
            default: Some(Yaml::Sequence(Vec::new())),
            ..Input::named(HISTORY_INPUT)
        });
    }
    prompt.body = converted.body;

    for (key, value) in &front {
        let Some(key) = key.as_str() else { continue };
        if !READ.contains(&key) {
            // `mycorp.auth` and the like are already namespaced; dots are not valid in x- keys.
            let kept = format!("x-dotprompt-{}", key.replace('.', "-"));
            prompt.extensions.insert(kept.into(), value.clone());
        }
    }
    Ok(prompt)
}

/// Picoschema, or JSON Schema with `type: object`, as D-033 inputs. Nested shapes become
/// `object` or `array`: their fields are the caller's business, as in our format.
fn inputs(schema: &Yaml) -> Result<Vec<Input>, String> {
    let Yaml::Mapping(map) = schema else {
        return Err("expected a map of fields".into());
    };
    if field(map, "type").is_some() {
        return json_schema(map);
    }
    let mut inputs = Vec::new();
    for (key, value) in map {
        let key = key.as_str().ok_or("a field name is not a string")?;
        if key.starts_with("(*)") {
            continue;
        }
        let (name, paren) = match key.split_once('(') {
            Some((name, rest)) => (name, Some(rest.trim_end_matches(')'))),
            None => (key, None),
        };
        let (name, optional) = match name.strip_suffix('?') {
            Some(name) => (name, true),
            None => (name, false),
        };
        let mut input = Input {
            optional,
            ..Input::named(name.trim())
        };
        match paren {
            Some(paren) => {
                let (shape, description) = match paren.split_once(',') {
                    Some((shape, d)) => (shape.trim(), Some(d.trim().to_string())),
                    None => (paren.trim(), None),
                };
                input.kind = match shape {
                    "array" => Some("array"),
                    "object" => Some("object"),
                    // Our kinds have no enum: the values travel in the description.
                    "enum" => {
                        let values = serde_yaml_ng::to_string(value).unwrap_or_default();
                        input.description = Some(format!(
                            "{}one of {}",
                            description
                                .as_deref()
                                .map(|d| format!("{d}; "))
                                .unwrap_or_default(),
                            values.trim().replace('\n', " ")
                        ));
                        Some("string")
                    }
                    other => return Err(format!("`{key}`: unknown shape `{other}`")),
                };
                if shape != "enum" {
                    input.description = description;
                }
            }
            None => {
                let spec = value
                    .as_str()
                    .ok_or_else(|| format!("`{key}`: expected `type[, description]`"))?;
                let (ty, description) = match spec.split_once(',') {
                    Some((ty, d)) => (ty.trim(), Some(d.trim().to_string())),
                    None => (spec.trim(), None),
                };
                input.kind = match ty {
                    "any" | "null" => None,
                    other => Some(
                        kind(other).ok_or_else(|| format!("`{key}`: unknown type `{other}`"))?,
                    ),
                };
                input.description = description;
            }
        }
        inputs.push(input);
    }
    Ok(inputs)
}

fn json_schema(map: &Mapping) -> Result<Vec<Input>, String> {
    let required: Vec<&str> = match field(map, "required") {
        Some(Yaml::Sequence(names)) => names.iter().filter_map(Yaml::as_str).collect(),
        _ => Vec::new(),
    };
    let Some(Yaml::Mapping(properties)) = field(map, "properties") else {
        return Ok(Vec::new());
    };
    let mut inputs = Vec::new();
    for (key, spec) in properties {
        let name = key.as_str().ok_or("a property name is not a string")?;
        let spec = spec.as_mapping();
        inputs.push(Input {
            kind: spec.and_then(|s| text(s, "type")).and_then(|t| kind(&t)),
            description: spec.and_then(|s| text(s, "description")),
            optional: !required.contains(&name),
            default: spec.and_then(|s| field(s, "default")).cloned(),
            ..Input::named(name)
        });
    }
    Ok(inputs)
}
