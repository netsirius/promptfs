//! Each format end to end through `cli::run`, and each result rendered by the core: an import is
//! right when the imported prompt renders what the source would have.

use std::fs;

use promptfs_core::CompiledPrompt;
use serde_json::json;
use tempfile::TempDir;

use crate::cli::{INVALID, OK, USAGE_ERROR, run};

struct Workspace {
    dir: TempDir,
}

impl Workspace {
    fn new() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
        }
    }

    fn source(&self, name: &str, text: &str) -> String {
        let path = self.dir.path().join("src").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn import(&self, format: &str, files: &[&str], extra: &[&str]) -> (i32, String, String) {
        let out_dir = self.dir.path().join("repo").to_string_lossy().into_owned();
        let mut args: Vec<String> = vec!["import".into(), format.into()];
        args.extend(files.iter().map(|f| f.to_string()));
        args.extend(["--out".to_string(), out_dir]);
        args.extend(extra.iter().map(|s| s.to_string()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &mut &b""[..], &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.dir.path().join("repo").join(path)).unwrap()
    }

    fn compile(&self, path: &str) -> CompiledPrompt {
        CompiledPrompt::compile(path, &self.read(path)).unwrap()
    }
}

/// Messages as `role: content` lines, the shape a reader checks at a glance.
fn chat(prompt: &CompiledPrompt, vars: serde_json::Value) -> Vec<String> {
    prompt
        .render_messages(&vars)
        .unwrap_or_else(|e| panic!("{e}"))
        .into_iter()
        .map(|m| format!("{}: {}", m.role.as_str(), m.content.trim()))
        .collect()
}

const DOTPROMPT: &str = r#"---
model: googleai/gemini-2.5-flash
config:
  temperature: 0.3
  maxOutputTokens: 400
input:
  schema:
    question: string, what the customer asked
    tier?: string
    tags(array, labels on the ticket): string
    status(enum): [OPEN, CLOSED]
  default:
    tier: free
output:
  format: json
---
{{!-- dotprompt calls the model turn `model` --}}
{{role "system"}}
You help a {{tier}} customer.{{#if tags}} Tags:{{#each tags}} {{@index}}={{this}}{{/each}}.{{else}} No tags.{{/if}}
Never print {% raw %} literally.
{{history}}
{{role "user"}}
{{question}}
"#;

#[test]
fn dotprompt_renders_what_handlebars_would() {
    let ws = Workspace::new();
    let file = ws.source("support/answer.prompt", DOTPROMPT);
    let (code, out, err) = ws.import("dotprompt", &[&file], &["--namespace", "support"]);
    assert_eq!(code, OK, "{err}");
    assert!(out.contains("prompts/support/answer.prompt.md"), "{out}");

    let text = ws.read("prompts/support/answer.prompt.md");
    assert!(text.contains("model: googleai/gemini-2.5-flash"), "{text}");
    assert!(text.contains("temperature: 0.3"));
    assert!(text.contains("maxOutputTokens: 400"));
    assert!(text.contains("x-dotprompt-output:"));
    assert!(
        text.contains("one of"),
        "the enum values travel in the description: {text}"
    );

    let prompt = ws.compile("prompts/support/answer.prompt.md");
    let vars = json!({
        "question": "Where is my order?",
        "tags": ["late", "vip"],
        "status": "OPEN",
        "messages": [{"role": "assistant", "content": "Hello!"}],
    });
    assert_eq!(
        chat(&prompt, vars),
        [
            "system: You help a free customer. Tags: 0=late 1=vip.\nNever print {% raw %} literally.",
            "assistant: Hello!",
            "user: Where is my order?",
        ]
    );
    let no_tags = json!({"question": "Hi", "tags": [], "status": "OPEN", "tier": "pro"});
    assert!(chat(&prompt, no_tags)[0].starts_with("system: You help a pro customer. No tags."));
}

#[test]
fn dotprompt_each_over_an_object_iterates_its_items() {
    let ws = Workspace::new();
    let file = ws.source(
        "facts.prompt",
        "---\ninput:\n  schema:\n    facts(object): string\n---\n{{#each facts}}{{@key}}: {{this}}\n{{/each}}",
    );
    let (code, _, err) = ws.import("dotprompt", &[&file], &[]);
    assert_eq!(code, OK, "{err}");
    let prompt = ws.compile("prompts/imported/facts.prompt.md");
    let body = prompt.render(json!({"facts": {"a": 1, "b": 2}})).unwrap();
    assert_eq!(body, "a: 1\nb: 2\n");
}

#[test]
fn dotprompt_with_a_custom_helper_is_refused_by_line_and_nothing_is_written() {
    let ws = Workspace::new();
    let file = ws.source(
        "x.prompt",
        "---\ninput:\n  schema:\n    a: string\n---\nfine {{a}}\n{{uppercase a}}\n{{media url=a}}\n",
    );
    let (code, _, err) = ws.import("dotprompt", &[&file], &[]);
    assert_eq!(code, INVALID);
    assert!(
        err.contains("line 2: `{{uppercase a}}` calls a custom helper"),
        "{err}"
    );
    assert!(
        err.contains("line 3: the `media` helper has no equivalent"),
        "{err}"
    );
    assert!(
        !ws.dir
            .path()
            .join("repo/prompts/imported/x.prompt.md")
            .exists()
    );
}

#[test]
fn dotprompt_json_schema_inputs_keep_required_and_defaults() {
    let ws = Workspace::new();
    let file = ws.source(
        "j.prompt",
        "---\ninput:\n  schema:\n    type: object\n    required: [a]\n    properties:\n      a: {type: string}\n      n: {type: integer, default: 3}\n---\n{{a}} x{{n}}\n",
    );
    let (code, _, err) = ws.import("dotprompt", &[&file], &[]);
    assert_eq!(code, OK, "{err}");
    let prompt = ws.compile("prompts/imported/j.prompt.md");
    assert_eq!(prompt.render(json!({"a": "go"})).unwrap(), "go x3\n");
}

const PROMPTY_V1: &str = r#"---
name: Support Chat
description: Answers with the customer's name.
authors: [someone]
model:
  api: chat
  configuration:
    type: azure_openai
    azure_endpoint: ${env:AZURE_OPENAI_ENDPOINT}
    azure_deployment: gpt-4o-mini
  parameters:
    temperature: 0.2
    max_tokens: 300
inputs:
  firstName:
    type: string
    sample: Jane
  question:
    type: string
sample:
  question: What can you do?
---
system:
You are helpful. Address {{firstName}} by name.

user:
{{question}}
"#;

#[test]
fn prompty_roles_settings_and_samples() {
    let ws = Workspace::new();
    let file = ws.source("chat.prompty", PROMPTY_V1);
    let (code, out, err) = ws.import("prompty", &[&file], &["--namespace", "support"]);
    assert_eq!(code, OK, "{err}");
    assert!(out.contains("connection settings"), "{out}");
    let text = ws.read("prompts/support/Support-Chat.prompt.md");
    assert!(text.contains("model: gpt-4o-mini"), "{text}");
    assert!(text.contains("max_tokens: 300"));
    assert!(text.contains("x-prompty-provider: azure_openai"));
    assert!(
        !text.contains("AZURE_OPENAI_ENDPOINT"),
        "connection settings stay out: {text}"
    );

    let prompt = ws.compile("prompts/support/Support-Chat.prompt.md");
    assert_eq!(
        chat(&prompt, json!({"firstName": "Jane", "question": "Hi?"})),
        [
            "system: You are helpful. Address Jane by name.",
            "user: Hi?"
        ]
    );
    let eval = ws.read("prompts/support/Support-Chat.eval.yaml");
    assert!(
        eval.contains("firstName: Jane") && eval.contains("question: What can you do?"),
        "{eval}"
    );
}

#[test]
fn prompty_2_layout_with_a_thread_input() {
    let ws = Workspace::new();
    let file = ws.source(
        "agent.prompty",
        "---\nname: agent\nmodel:\n  id: gpt-4o\n  provider: openai\n  options:\n    temperature: 0\ninputs:\n  - name: question\n    kind: string\n  - name: thread\n    kind: thread\n    default: []\n---\nsystem:\nBe brief.\n{{thread}}\nuser:\n{{question}}\n",
    );
    let (code, _, err) = ws.import("prompty", &[&file], &[]);
    assert_eq!(code, OK, "{err}");
    let prompt = ws.compile("prompts/imported/agent.prompt.md");
    assert_eq!(
        chat(
            &prompt,
            json!({"question": "And now?", "thread": [{"role": "user", "content": "Before"}]})
        ),
        ["system: Be brief.", "user: Before", "user: And now?"]
    );
}

#[test]
fn langfuse_chat_and_text_prompts_from_one_export() {
    let ws = Workspace::new();
    let export = json!([
        {
            "name": "support/triage",
            "type": "chat",
            "version": 7,
            "labels": ["production"],
            "config": {"model": "gpt-4o-mini", "temperature": 0.1, "max_tokens": 50},
            "prompt": [
                {"role": "system", "content": "Triage for {{ product }}. Braces {% stay %}."},
                {"type": "placeholder", "name": "history"},
                {"role": "user", "content": "{{question}}"}
            ]
        },
        {"name": "greeting", "type": "text", "prompt": "Hello {{name}}, {{not a var}}!"}
    ]);
    let file = ws.source("export.json", &export.to_string());
    let (code, out, err) = ws.import("langfuse", &[&file], &[]);
    assert_eq!(code, OK, "{err}");
    assert!(out.contains("prompts/support/triage.prompt.md"), "{out}");
    assert!(out.contains("prompts/imported/greeting.prompt.md"), "{out}");
    assert!(out.contains("renamed `chat_history`"), "{out}");

    let text = ws.read("prompts/support/triage.prompt.md");
    assert!(
        text.contains("x-langfuse-labels:") && text.contains("max_tokens: 50"),
        "{text}"
    );
    let triage = ws.compile("prompts/support/triage.prompt.md");
    assert_eq!(
        chat(
            &triage,
            json!({"product": "Acme", "question": "Help", "chat_history": []})
        ),
        ["system: Triage for Acme. Braces {% stay %}.", "user: Help"]
    );
    let greeting = ws.compile("prompts/imported/greeting.prompt.md");
    assert_eq!(
        greeting.render(json!({"name": "Ana"})).unwrap(),
        "Hello Ana, {{not a var}}!"
    );
}

#[test]
fn an_existing_prompt_is_kept_without_force() {
    let ws = Workspace::new();
    let file = ws.source("a.prompt", "---\n---\nhi\n");
    assert_eq!(ws.import("dotprompt", &[&file], &[]).0, OK);
    let (code, _, err) = ws.import("dotprompt", &[&file], &[]);
    assert_eq!(code, INVALID);
    assert!(err.contains("exists; pass --force"), "{err}");
    assert_eq!(ws.import("dotprompt", &[&file], &["--force"]).0, OK);
}

#[test]
fn import_needs_a_known_format_and_a_file() {
    let ws = Workspace::new();
    assert_eq!(ws.import("openai", &["x"], &[]).0, USAGE_ERROR);
    assert_eq!(ws.import("dotprompt", &[], &[]).0, USAGE_ERROR);
}
