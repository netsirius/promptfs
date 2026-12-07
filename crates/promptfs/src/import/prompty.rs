//! Prompty (`.prompty`, Microsoft): YAML frontmatter over a Jinja body whose messages are marked
//! by `system:` / `user:` / `assistant:` lines. Both the original layout (`model.configuration`,
//! `model.parameters`, `inputs` as a map) and Prompty 2's (`model.id`, `model.options`, `inputs`
//! as a list) are read.

use std::path::Path;

use regex::Regex;
use serde_yaml_ng::{Mapping, Value as Yaml};

use super::handlebars;
use super::{Imported, Input, field, frontmatter, kind, stem, text};

pub fn import(file: &Path, source: &str) -> Result<Imported, Vec<String>> {
    let (front, body) = frontmatter(source)?;
    let mut prompt = Imported {
        name: super::segment(&text(&front, "name").unwrap_or_else(|| stem(file, ".prompty"))),
        description: text(&front, "description"),
        ..Imported::default()
    };

    match field(&front, "model") {
        Some(Yaml::String(model)) => prompt.model = Some(model.clone()),
        Some(Yaml::Mapping(model)) => read_model(model, &mut prompt),
        _ => {}
    }

    let mut sample = serde_json::Map::new();
    match field(&front, "inputs") {
        Some(Yaml::Mapping(map)) if field(map, "type").is_some() => {
            prompt
                .warnings
                .push("`inputs` is a single schema; declare each input by hand".into());
        }
        Some(Yaml::Mapping(map)) => {
            for (key, spec) in map {
                let Some(name) = key.as_str() else { continue };
                prompt.inputs.push(read_input(name, spec, &mut sample));
            }
        }
        Some(Yaml::Sequence(list)) => {
            for spec in list {
                let Some(name) = spec.as_mapping().and_then(|m| text(m, "name")) else {
                    return Err(vec!["an entry of `inputs` has no `name`".into()]);
                };
                prompt.inputs.push(read_input(&name, spec, &mut sample));
            }
        }
        _ => {}
    }
    match field(&front, "sample") {
        Some(Yaml::Mapping(values)) => {
            for (key, value) in values {
                if let (Some(name), Ok(value)) = (key.as_str(), serde_json::to_value(value)) {
                    sample.insert(name.to_string(), value);
                }
            }
        }
        Some(Yaml::String(reference)) => prompt
            .warnings
            .push(format!("`sample` points at {reference}; not imported")),
        _ => {}
    }
    if !sample.is_empty() {
        prompt.samples.push(sample);
    }

    let threads: Vec<String> = thread_inputs(&front);
    // A thread called `history` would hide `history()`; both the input and its uses move.
    let mut renames = Vec::new();
    for input in &mut prompt.inputs {
        let renamed = super::input_name(&input.name, &mut prompt.warnings);
        if renamed != input.name {
            renames.push((input.name.clone(), renamed.clone()));
            input.name = renamed;
        }
    }
    let format = template_format(&front);
    let body = match format.as_deref() {
        None | Some("jinja2") | Some("jinja") => body,
        Some("mustache" | "handlebars") => {
            let names: Vec<String> = prompt.inputs.iter().map(|i| i.name.clone()).collect();
            handlebars::to_jinja(&body, &names)?.body
        }
        Some(other) => {
            return Err(vec![format!(
                "template format `{other}` cannot be imported"
            )]);
        }
    };
    let threads: Vec<(String, String)> = threads
        .into_iter()
        .map(|t| {
            let target = renames
                .iter()
                .find(|(from, _)| *from == t)
                .map_or(t.clone(), |(_, to)| to.clone());
            (t, target)
        })
        .collect();
    prompt.body = roles(&body, &threads)?;

    for key in ["version", "authors", "tags", "metadata", "outputs", "tools"] {
        if let Some(value) = field(&front, key) {
            prompt
                .extensions
                .insert(format!("x-prompty-{key}").into(), value.clone());
        }
    }
    Ok(prompt)
}

fn read_model(model: &Mapping, prompt: &mut Imported) {
    let configuration = field(model, "configuration").and_then(Yaml::as_mapping);
    prompt.model = text(model, "id").or_else(|| {
        configuration.and_then(|c| {
            ["name", "model", "azure_deployment", "deployment"]
                .iter()
                .find_map(|k| text(c, k))
        })
    });
    let provider = text(model, "provider").or_else(|| configuration.and_then(|c| text(c, "type")));
    if let Some(provider) = provider {
        prompt
            .extensions
            .insert("x-prompty-provider".into(), provider.into());
    }
    if field(model, "connection").is_some() || configuration.is_some_and(|c| c.len() > 1) {
        // Endpoints and keys are deployment settings, and a key may be written inline. They stay
        // in the source, never in a prompt file (invariant 2).
        prompt
            .warnings
            .push("connection settings (endpoint, key) were not imported".into());
    }
    for key in ["options", "parameters"] {
        if let Some(Yaml::Mapping(options)) = field(model, key) {
            for (name, value) in options {
                if name.as_str() == Some("temperature") {
                    prompt.temperature = value.as_f64();
                } else {
                    prompt.config.insert(name.clone(), value.clone());
                }
            }
        }
    }
}

fn read_input(
    name: &str,
    spec: &Yaml,
    sample: &mut serde_json::Map<String, serde_json::Value>,
) -> Input {
    let mut input = Input::named(name);
    match spec {
        Yaml::Mapping(spec) => {
            input.kind = text(spec, "kind")
                .or_else(|| text(spec, "type"))
                .and_then(|k| kind(&k));
            input.description = text(spec, "description");
            input.default = field(spec, "default").cloned();
            input.optional = field(spec, "required").and_then(Yaml::as_bool) == Some(false);
            for key in ["sample", "example"] {
                if let Some(Ok(value)) = field(spec, key).map(serde_json::to_value) {
                    sample.insert(name.to_string(), value);
                }
            }
        }
        // `name: value` is a sample value in the original layout.
        value => {
            if let Ok(value) = serde_json::to_value(value) {
                sample.insert(name.to_string(), value);
            }
        }
    }
    input
}

/// Inputs of kind `thread`: earlier turns, which our format inserts with `history()`.
fn thread_inputs(front: &Mapping) -> Vec<String> {
    let entries: Vec<(String, &Yaml)> = match field(front, "inputs") {
        Some(Yaml::Mapping(map)) => map
            .iter()
            .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v)))
            .collect(),
        Some(Yaml::Sequence(list)) => list
            .iter()
            .filter_map(|v| Some((text(v.as_mapping()?, "name")?, v)))
            .collect(),
        _ => Vec::new(),
    };
    entries
        .into_iter()
        .filter(|(_, spec)| {
            spec.as_mapping()
                .and_then(|s| text(s, "kind").or_else(|| text(s, "type")))
                .as_deref()
                == Some("thread")
        })
        .map(|(name, _)| name)
        .collect()
}

fn template_format(front: &Mapping) -> Option<String> {
    match field(front, "template")? {
        Yaml::String(format) => Some(format.clone()),
        Yaml::Mapping(template) => match field(template, "format") {
            Some(Yaml::String(format)) => Some(format.clone()),
            Some(Yaml::Mapping(format)) => text(format, "kind"),
            _ => text(template, "type"),
        },
        _ => None,
    }
}

/// `system:` on its own line becomes `{{ role("system") }}`; a thread input becomes `history()`.
fn roles(body: &str, threads: &[(String, String)]) -> Result<String, Vec<String>> {
    let marker = Regex::new(r"^\s*#?\s*([A-Za-z]+)\s*:\s*$").expect("static regex");
    let mut out = String::with_capacity(body.len() + 64);
    let mut errors = Vec::new();
    for (index, line) in body.split_inclusive('\n').enumerate() {
        let bare = line.trim_end_matches(['\n', '\r']);
        let role = marker
            .captures(bare)
            .map(|c| c[1].to_ascii_lowercase())
            .filter(|r| {
                [
                    "system",
                    "user",
                    "assistant",
                    "developer",
                    "tool",
                    "function",
                ]
                .contains(&r.as_str())
            });
        match role.as_deref() {
            Some("system" | "developer") => out.push_str("{{ role(\"system\") }}\n"),
            Some(role @ ("user" | "assistant")) => {
                out.push_str(&format!("{{{{ role(\"{role}\") }}}}\n"));
            }
            Some(role) => errors.push(format!(
                "line {}: `{role}:` messages cannot be imported",
                index + 1
            )),
            None => out.push_str(line),
        }
    }
    for (thread, input) in threads {
        let placeholder = Regex::new(&format!(r"\{{\{{-?\s*{}\s*-?\}}\}}", regex::escape(thread)))
            .expect("escaped name");
        out = placeholder
            .replace_all(&out, format!("{{{{ history({input}) }}}}"))
            .into_owned();
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}
