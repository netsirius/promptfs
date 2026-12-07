//! `promptfs import FORMAT FILE...`: prompts written for other tools, as `.prompt.md` files in
//! the managed-repo layout. dotprompt, Prompty and Langfuse exports today. See D-046.
//!
//! An import either produces a prompt that renders what the source rendered, or it refuses and
//! says which construct, on which line. A best-effort translation that renders something else
//! would be found in production, not here. Every written file is compiled by the core first.

mod dotprompt;
mod handlebars;
mod langfuse;
mod prompty;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use promptfs_core::CompiledPrompt;
use serde_yaml_ng::{Mapping, Value as Yaml};

use crate::cli::{INVALID, OK, PROMPT_SUFFIX, PROMPTS_DIR, USAGE, USAGE_ERROR};
use crate::eval::EVAL_SUFFIX;

/// The namespace a prompt lands in when its source names none.
const DEFAULT_NAMESPACE: &str = "imported";

/// One prompt, in our terms, before it is written.
#[derive(Debug, Default)]
pub struct Imported {
    pub namespace: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub config: Mapping,
    pub inputs: Vec<Input>,
    /// `x-<producer>-<key>` frontmatter: what the source said that we do not read, kept (D-040).
    pub extensions: Mapping,
    pub body: String,
    /// Sample variables from the source, written as eval cases so `diff` can show the render.
    pub samples: Vec<serde_json::Map<String, serde_json::Value>>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    pub name: String,
    /// One of D-033's kinds, or `None` for any.
    pub kind: Option<&'static str>,
    pub description: Option<String>,
    pub optional: bool,
    pub default: Option<Yaml>,
}

impl Input {
    pub fn named(name: &str) -> Self {
        Input {
            name: name.to_string(),
            kind: None,
            description: None,
            optional: false,
            default: None,
        }
    }
}

/// The template functions of D-035. An input with one of these names would hide the function
/// in the template, so imported names that collide are renamed.
const RESERVED: [&str; 2] = ["role", "history"];

/// `name`, or `chat_<name>` when it would hide a template function; the rename is noted.
pub fn input_name(name: &str, warnings: &mut Vec<String>) -> String {
    if RESERVED.contains(&name) {
        let renamed = format!("chat_{name}");
        warnings.push(format!(
            "the input `{name}` is renamed `{renamed}`: `{name}` is a template function here"
        ));
        renamed
    } else {
        name.to_string()
    }
}

/// D-033's kinds from the type names other formats use. `None`: any value.
pub fn kind(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "string" | "str" | "text" => Some("string"),
        "number" | "float" | "double" => Some("number"),
        "integer" | "int" => Some("integer"),
        "boolean" | "bool" => Some("boolean"),
        "array" | "list" | "thread" => Some("array"),
        "object" | "dict" | "map" => Some("object"),
        _ => None,
    }
}

struct Options {
    format: String,
    files: Vec<PathBuf>,
    namespace: Option<String>,
    out: PathBuf,
    force: bool,
}

/// Runs `import`. Exit codes: 0 every file imported, 1 a file could not be, 2 usage.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            let _ = err.write_all(USAGE.as_bytes());
            return USAGE_ERROR;
        }
    };
    let mut failed = false;
    for file in &options.files {
        let shown = file.display().to_string();
        let imported = fs::read_to_string(file)
            .map_err(|e| vec![e.to_string()])
            .and_then(|source| match options.format.as_str() {
                "dotprompt" => dotprompt::import(file, &source).map(|p| vec![p]),
                "prompty" => prompty::import(file, &source).map(|p| vec![p]),
                _ => langfuse::import(&source),
            });
        let prompts = match imported {
            Ok(prompts) => prompts,
            Err(problems) => {
                failed = true;
                for problem in problems {
                    let _ = writeln!(err, "{shown}: {problem}");
                }
                continue;
            }
        };
        for prompt in prompts {
            match write(&prompt, &options) {
                Ok(written) => {
                    let _ = writeln!(out, "{shown} → {written}");
                    for warning in &prompt.warnings {
                        let _ = writeln!(out, "  note: {warning}");
                    }
                }
                Err(problem) => {
                    failed = true;
                    let _ = writeln!(err, "{shown}: {problem}");
                }
            }
        }
    }
    if failed { INVALID } else { OK }
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut rest = args.iter();
    let format = rest
        .next()
        .filter(|f| ["dotprompt", "prompty", "langfuse"].contains(&f.as_str()))
        .ok_or("import needs a format: dotprompt, prompty or langfuse")?
        .clone();
    let mut options = Options {
        format,
        files: Vec::new(),
        namespace: None,
        out: PathBuf::from("."),
        force: false,
    };
    while let Some(arg) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--namespace" => options.namespace = Some(segment(&value("--namespace")?)),
            "--out" => options.out = PathBuf::from(value("--out")?),
            "--force" => options.force = true,
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            file => options.files.push(PathBuf::from(file)),
        }
    }
    if options.files.is_empty() {
        return Err("import needs at least one file".into());
    }
    Ok(options)
}

/// A name usable as one segment of `<namespace>/<name>` and as a file name.
pub fn segment(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "prompt".into()
    } else {
        trimmed.to_string()
    }
}

/// The file name without its extension, as a prompt name: `greeting.prompt` → `greeting`.
pub fn stem(file: &Path, extension: &str) -> String {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("prompt");
    segment(name.strip_suffix(extension).unwrap_or(name))
}

fn write(prompt: &Imported, options: &Options) -> Result<String, String> {
    let namespace = options
        .namespace
        .clone()
        .or_else(|| prompt.namespace.clone())
        .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
    let relative = format!("{PROMPTS_DIR}/{namespace}/{}{PROMPT_SUFFIX}", prompt.name);
    if let Some(input) = prompt
        .inputs
        .iter()
        .find(|i| RESERVED.contains(&i.name.as_str()))
    {
        return Err(format!(
            "the input `{}` would hide the template function of the same name; rename it in the source",
            input.name
        ));
    }
    let text = render(prompt)?;
    // The core is the judge: an import that does not compile is our bug or the source's, and
    // either way it must not reach a repository.
    CompiledPrompt::compile(&relative, &text).map_err(|e| {
        format!(
            "the imported prompt does not compile: {}",
            crate::cli::chain(&e)
        )
    })?;

    let target = options.out.join(&relative);
    if target.exists() && !options.force {
        return Err(format!("{relative} exists; pass --force to overwrite it"));
    }
    fs::create_dir_all(target.parent().unwrap_or(Path::new(".")))
        .and_then(|()| fs::write(&target, text))
        .map_err(|e| format!("cannot write {relative}: {e}"))?;

    if !prompt.samples.is_empty() {
        let eval = options.out.join(format!(
            "{PROMPTS_DIR}/{namespace}/{}{EVAL_SUFFIX}",
            prompt.name
        ));
        if !eval.exists() || options.force {
            fs::write(&eval, eval_file(&prompt.samples))
                .map_err(|e| format!("cannot write the eval file: {e}"))?;
        }
    }
    Ok(relative)
}

/// The `.prompt.md` text: frontmatter in the order an author reads it, then the body.
pub fn render(prompt: &Imported) -> Result<String, String> {
    let mut front = Mapping::new();
    let mut put = |key: &str, value: Yaml| {
        front.insert(Yaml::from(key), value);
    };
    put("name", Yaml::from(prompt.name.clone()));
    if let Some(description) = &prompt.description {
        put("description", Yaml::from(description.clone()));
    }
    if let Some(model) = &prompt.model {
        put("model", Yaml::from(model.clone()));
    }
    if let Some(temperature) = prompt.temperature {
        put("temperature", Yaml::from(temperature));
    }
    if !prompt.config.is_empty() {
        put("config", Yaml::Mapping(prompt.config.clone()));
    }
    if !prompt.inputs.is_empty() {
        let mut inputs = Mapping::new();
        for input in &prompt.inputs {
            let mut spec = Mapping::new();
            if let Some(kind) = input.kind {
                spec.insert("type".into(), kind.into());
            }
            if let Some(description) = &input.description {
                spec.insert("description".into(), description.clone().into());
            }
            if input.optional {
                spec.insert("optional".into(), true.into());
            }
            if let Some(default) = &input.default {
                spec.insert("default".into(), default.clone());
            }
            inputs.insert(input.name.clone().into(), Yaml::Mapping(spec));
        }
        put("inputs", Yaml::Mapping(inputs));
    }
    for (key, value) in &prompt.extensions {
        front.insert(key.clone(), value.clone());
    }
    let yaml = serde_yaml_ng::to_string(&front).map_err(|e| e.to_string())?;
    // No newline is added: the core renders a trailing newline as text, and the source had none.
    Ok(format!("---\n{yaml}---\n{}", prompt.body))
}

fn eval_file(samples: &[serde_json::Map<String, serde_json::Value>]) -> String {
    let tests: Vec<serde_json::Value> = samples
        .iter()
        .enumerate()
        .map(|(i, vars)| {
            serde_json::json!({
                "description": if samples.len() == 1 { "sample".to_string() } else { format!("sample {}", i + 1) },
                "vars": vars,
            })
        })
        .collect();
    let yaml = serde_yaml_ng::to_string(&serde_json::json!({ "tests": tests })).unwrap_or_default();
    format!(
        "# The source's sample inputs. Add `assert:` entries to make each one a test; as it is, the\n\
         # case shows the rendered prompt in `promptfs diff` and in pull-request reviews.\n{yaml}"
    )
}

/// Reads a YAML frontmatter block into a mapping, or the whole error.
pub fn frontmatter(source: &str) -> Result<(Mapping, String), Vec<String>> {
    let (yaml, body) = promptfs_core::split_frontmatter(source)
        .map_err(|e| vec![format!("no YAML frontmatter: {e}")])?;
    let front: Mapping = if yaml.trim().is_empty() {
        Mapping::new()
    } else {
        serde_yaml_ng::from_str(yaml).map_err(|e| vec![format!("frontmatter: {e}")])?
    };
    Ok((front, body.to_string()))
}

/// A string-keyed field of a YAML mapping.
pub fn field<'a>(map: &'a Mapping, key: &str) -> Option<&'a Yaml> {
    map.get(Yaml::from(key))
}

pub fn text(map: &Mapping, key: &str) -> Option<String> {
    field(map, key).and_then(Yaml::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests;
