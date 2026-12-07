//! Langfuse prompts, as its API returns them (`GET /api/public/v2/prompts/{name}`) or as a list
//! of those: `type` text or chat, `prompt` a string or `{role, content}` messages, `{{variable}}`
//! placeholders, `config` free-form.

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use serde_yaml_ng::Value as Yaml;

use super::{Imported, Input};

#[derive(Deserialize)]
struct Export {
    name: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    prompt: Value,
    #[serde(default)]
    config: Option<Value>,
    #[serde(default)]
    labels: Option<Value>,
    #[serde(default)]
    tags: Option<Value>,
    #[serde(default)]
    version: Option<Value>,
}

pub fn import(source: &str) -> Result<Vec<Imported>, Vec<String>> {
    let value: Value = serde_json::from_str(source).map_err(|e| vec![format!("not JSON: {e}")])?;
    let items = match value {
        Value::Array(items) => items,
        Value::Object(ref map) if map.contains_key("data") => match &map["data"] {
            Value::Array(items) => items.clone(),
            _ => return Err(vec!["`data` is not a list".into()]),
        },
        other => vec![other],
    };
    let mut prompts = Vec::new();
    let mut errors = Vec::new();
    for item in items {
        match serde_json::from_value::<Export>(item) {
            Ok(export) => match one(export) {
                Ok(prompt) => prompts.push(prompt),
                Err(e) => errors.push(e),
            },
            Err(e) => errors.push(format!("not a Langfuse prompt: {e}")),
        }
    }
    if errors.is_empty() {
        Ok(prompts)
    } else {
        Err(errors)
    }
}

fn one(export: Export) -> Result<Imported, String> {
    // Langfuse folders are `/`-separated names: the last segment is the prompt, the rest its
    // namespace.
    let (namespace, name) = match export.name.rsplit_once('/') {
        Some((folder, name)) => (Some(super::segment(&folder.replace('/', "-"))), name),
        None => (None, export.name.as_str()),
    };
    let mut prompt = Imported {
        namespace,
        name: super::segment(name),
        ..Imported::default()
    };
    let mut variables = Vec::new();
    let chat = export.kind.as_deref() == Some("chat") || export.prompt.is_array();
    prompt.body = if chat {
        let Value::Array(messages) = &export.prompt else {
            return Err(format!(
                "{}: a chat prompt is not a list of messages",
                export.name
            ));
        };
        let mut body = String::new();
        for message in messages {
            if message.get("type").and_then(Value::as_str) == Some("placeholder") {
                let name = message
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{}: a placeholder has no name", export.name))?;
                let name = super::input_name(name, &mut prompt.warnings);
                let name = name.as_str();
                body.push_str(&format!("{{{{ history({name}) }}}}\n"));
                prompt.inputs.push(Input {
                    kind: Some("array"),
                    default: Some(Yaml::Sequence(Vec::new())),
                    ..Input::named(name)
                });
                continue;
            }
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let role = match role {
                "system" | "developer" => "system",
                "assistant" | "user" => role,
                other => {
                    return Err(format!(
                        "{}: `{other}` messages cannot be imported",
                        export.name
                    ));
                }
            };
            let content = message.get("content").and_then(Value::as_str).unwrap_or("");
            body.push_str(&format!("{{{{ role(\"{role}\") }}}}\n"));
            body.push_str(&template(content, &mut variables));
            body.push('\n');
        }
        body
    } else {
        let text = export
            .prompt
            .as_str()
            .ok_or_else(|| format!("{}: a text prompt is not a string", export.name))?;
        template(text, &mut variables)
    };
    for variable in variables {
        if !prompt.inputs.iter().any(|i| i.name == variable) {
            // Langfuse compiles every variable as a string.
            prompt.inputs.push(Input {
                kind: Some("string"),
                ..Input::named(&variable)
            });
        }
    }

    if let Some(Value::Object(config)) = export.config {
        for (key, value) in config {
            match key.as_str() {
                "model" => prompt.model = value.as_str().map(str::to_string),
                "temperature" => prompt.temperature = value.as_f64(),
                _ => {
                    if let Ok(value) = serde_yaml_ng::to_value(&value) {
                        prompt.config.insert(key.into(), value);
                    }
                }
            }
        }
    }
    for (key, value) in [
        ("labels", export.labels),
        ("tags", export.tags),
        ("version", export.version),
    ] {
        if let Some(value) = value.and_then(|v| serde_yaml_ng::to_value(v).ok()) {
            prompt
                .extensions
                .insert(format!("x-langfuse-{key}").into(), value);
        }
    }
    Ok(prompt)
}

/// `{{name}}` becomes `{{ name }}`, recording the name; every other brace sequence Jinja would
/// read is escaped, because Langfuse prints it as written.
fn template(text: &str, variables: &mut Vec<String>) -> String {
    let variable = Regex::new(r"^\{\{\s*([A-Za-z_][A-Za-z0-9_]*)\s*\}\}").expect("static regex");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(found) = variable.captures(tail) {
            let name = found[1].to_string();
            out.push_str(&format!("{{{{ {name} }}}}"));
            if !variables.contains(&name) {
                variables.push(name);
            }
            rest = &tail[found[0].len()..];
        } else if let Some(s) = ["{{", "{%", "{#"].into_iter().find(|s| tail.starts_with(s)) {
            out.push_str(&format!("{{{{ '{s}' }}}}"));
            rest = &tail[2..];
        } else {
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}
