//! The compiled core behind the TypeScript SDK, as WebAssembly.
//!
//! Deliberately thin, and the twin of `promptfs-py`: it parses a bundle, resolves a prompt for a
//! routing key and renders it, all in `promptfs-core` — the same code the server runs, which is
//! invariant 8. Everything JS-shaped (the `Client`, deriving the routing key, telemetry) lives in
//! `sdks/typescript`. Values cross the boundary as JSON strings. See D-043.

use promptfs_core::bundle::RenderError;
use promptfs_core::{Bundle as BundleDocument, LoadedBundle, RoutingKey};
use serde::Serialize;
use std::collections::BTreeMap;
use wasm_bindgen::prelude::*;

/// A loaded bundle. Immutable: the SDK swaps in a new one rather than changing this one.
#[wasm_bindgen]
pub struct Bundle(LoadedBundle);

#[wasm_bindgen]
impl Bundle {
    /// Parses and loads a bundle. Every target is compiled here, once.
    #[wasm_bindgen(js_name = fromJson)]
    pub fn from_json(data: &[u8]) -> Result<Bundle, JsError> {
        let document: BundleDocument = serde_json::from_slice(data)
            .map_err(|e| JsError::new(&format!("not a PromptFS bundle: {e}")))?;
        LoadedBundle::load(document)
            .map(Self)
            .map_err(|e| JsError::new(&e.to_string()))
    }

    #[wasm_bindgen(getter)]
    pub fn environment(&self) -> String {
        self.0.environment().to_string()
    }

    #[wasm_bindgen(getter)]
    pub fn version(&self) -> String {
        self.0.version().to_string()
    }

    /// Whether `other` may replace this bundle. Never backwards (D-034).
    #[wasm_bindgen(js_name = isSupersededBy)]
    pub fn is_superseded_by(&self, other: &Bundle) -> bool {
        self.0.is_superseded_by(&other.0)
    }

    /// Resolves `prompt` for `routing_key` and renders it with the variables, given as a JSON
    /// object. Returns a JSON envelope: `{"ok": result}` or `{"error": {"kind", "message"}}`, so
    /// the SDK can throw a typed error without this crate linking `js-sys`.
    ///
    /// `attributes_json` is a JSON object of string attributes for `strategy: match`
    /// deployments (D-048), or empty for none.
    pub fn render(
        &self,
        prompt: &str,
        routing_key: &str,
        variables_json: &str,
        messages: bool,
        attributes_json: &str,
    ) -> String {
        let outcome = self.render_result(
            prompt,
            routing_key,
            variables_json,
            messages,
            attributes_json,
        );
        let envelope = match &outcome {
            Ok(result) => Envelope::Ok(result),
            Err(error) => Envelope::Error(error),
        };
        serde_json::to_string(&envelope).expect("an envelope is always serializable")
    }
}

impl Bundle {
    fn render_result<'a>(
        &'a self,
        prompt: &str,
        routing_key: &str,
        variables_json: &str,
        messages: bool,
        attributes_json: &str,
    ) -> Result<RenderResult<'a>, Failure> {
        let variables: serde_json::Value =
            serde_json::from_str(variables_json).map_err(|e| Failure {
                kind: FailureKind::RenderFailed,
                // serde_json's message carries a line and column, never the input text.
                message: format!("variables are not valid JSON: {e}"),
            })?;
        let attributes: BTreeMap<String, String> = if attributes_json.is_empty() {
            BTreeMap::new()
        } else {
            // The message names a position, never the attribute values (caller data).
            serde_json::from_str(attributes_json).map_err(|e| Failure {
                kind: FailureKind::RenderFailed,
                message: format!("routing attributes must be an object of strings: {e}"),
            })?
        };
        let pairs: Vec<(&str, &str)> = attributes
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let resolved = self
            .0
            .resolve_for(prompt, RoutingKey::new(routing_key), &pairs)
            .map_err(Failure::from)?;
        let (body, messages) = if messages {
            let list = resolved.render_messages(&variables)?;
            let list = list
                .into_iter()
                .map(|m| ChatMessage {
                    role: m.role.as_str(),
                    content: m.content,
                })
                .collect();
            (None, Some(list))
        } else {
            (Some(resolved.render(&variables)?), None)
        };
        let meta = resolved.meta();
        Ok(RenderResult {
            prompt: resolved.prompt,
            environment: resolved.environment,
            body,
            messages,
            model: meta.model.as_deref(),
            temperature: meta.temperature,
            config: &meta.config,
            resolved_ref: resolved.git_ref,
            commit: resolved.commit,
            source_oid: resolved.blob,
            bundle_version: resolved.bundle_version,
            source: resolved.source,
            attributes: resolved.attributes().collect(),
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Envelope<'r, 'a> {
    Ok(&'r RenderResult<'a>),
    Error(&'r Failure),
}

/// Field names are the consumer contract (architecture §5.3); the SDK maps them to camelCase.
#[derive(Serialize)]
struct RenderResult<'a> {
    prompt: &'a str,
    environment: &'a str,
    body: Option<String>,
    messages: Option<Vec<ChatMessage>>,
    model: Option<&'a str>,
    temperature: Option<f32>,
    /// Parsed YAML, serialized to JSON as written: PromptFS never reads it (D-033).
    config: &'a BTreeMap<String, serde_yaml_ng::Value>,
    resolved_ref: &'a str,
    commit: &'a str,
    source_oid: &'a str,
    bundle_version: &'a str,
    source: &'a str,
    attributes: Vec<(&'static str, &'a str)>,
}

#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    content: String,
}

/// Why a render failed, as the SDK's error classes name it. Never carries a variable's value.
#[derive(Serialize)]
struct Failure {
    kind: FailureKind,
    message: String,
}

#[derive(Serialize)]
enum FailureKind {
    PromptNotDeployed,
    PromptBroken,
    RenderFailed,
}

impl From<RenderError> for Failure {
    fn from(error: RenderError) -> Self {
        let kind = match error {
            RenderError::NotDeployed(_) => FailureKind::PromptNotDeployed,
            RenderError::Broken { .. } => FailureKind::PromptBroken,
            RenderError::Prompt(_) => FailureKind::RenderFailed,
        };
        Failure {
            kind,
            message: error.to_string(),
        }
    }
}

impl From<promptfs_core::PromptError> for Failure {
    fn from(error: promptfs_core::PromptError) -> Self {
        Failure {
            kind: FailureKind::RenderFailed,
            message: error.to_string(),
        }
    }
}
