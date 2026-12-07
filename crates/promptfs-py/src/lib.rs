//! `promptfs._core`: the compiled core behind the Python SDK.
//!
//! Deliberately thin. It parses a bundle, resolves a prompt for a routing key and renders it,
//! all in `promptfs-core` — the same code the server runs, which is invariant 8. Everything
//! Python-shaped (the `Client`, deriving the routing key, telemetry) lives in `sdks/python`,
//! where it can use the interpreter's own libraries. See D-039.

use promptfs_core::bundle::RenderError;
use promptfs_core::{Bundle as BundleDocument, LoadedBundle, Role, RoutingKey};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

create_exception!(
    _core,
    PromptFSError,
    PyException,
    "Base class of every PromptFS error."
);
create_exception!(
    _core,
    PromptNotDeployed,
    PromptFSError,
    "The prompt has no deployment in this bundle's environment."
);
create_exception!(
    _core,
    PromptBroken,
    PromptFSError,
    "The prompt failed to compile when the bundle was built; other prompts still render."
);
create_exception!(
    _core,
    RenderFailed,
    PromptFSError,
    "The render failed: a missing or mistyped input, or a template error. Never carries a value."
);

/// A loaded bundle. Immutable: the SDK swaps in a new one rather than changing this one.
#[pyclass(frozen, module = "promptfs._core")]
struct Bundle(LoadedBundle);

#[pymethods]
impl Bundle {
    /// Parses and loads a bundle. Every target is compiled here, once.
    #[staticmethod]
    fn from_json(data: &[u8]) -> PyResult<Self> {
        let document: BundleDocument = serde_json::from_slice(data)
            .map_err(|e| PyValueError::new_err(format!("not a PromptFS bundle: {e}")))?;
        LoadedBundle::load(document)
            .map(Self)
            .map_err(|e| PyValueError::new_err(e.to_string()))
    }

    #[getter]
    fn environment(&self) -> &str {
        self.0.environment()
    }

    #[getter]
    fn version(&self) -> &str {
        self.0.version()
    }

    /// `(from_commit_time, from_commit)`: what orders two bundles (D-034).
    #[getter]
    fn order_key(&self) -> (i64, String) {
        let (time, commit) = self.0.order_key();
        (time, commit.to_string())
    }

    /// Whether `other` may replace this bundle. Never backwards (D-034).
    fn is_superseded_by(&self, other: &Bundle) -> bool {
        self.0.is_superseded_by(&other.0)
    }

    /// Resolves `prompt` for `routing_key` and renders it with the variables, given as a JSON
    /// object. Returns a dict the Python `Result` is built from.
    ///
    /// The GIL is released for the render, so other Python threads run meanwhile.
    ///
    /// `attributes` are the caller's routing attributes for `strategy: match` (D-048).
    #[pyo3(signature = (prompt, routing_key, variables_json, messages=false, attributes=None))]
    fn render<'py>(
        &self,
        py: Python<'py>,
        prompt: &str,
        routing_key: &str,
        variables_json: &str,
        messages: bool,
        attributes: Option<Vec<(String, String)>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let variables: serde_json::Value = serde_json::from_str(variables_json)
            .map_err(|e| PyValueError::new_err(format!("variables are not valid JSON: {e}")))?;
        let attributes = attributes.unwrap_or_default();
        let pairs: Vec<(&str, &str)> = attributes
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let resolved = self
            .0
            .resolve_for(prompt, RoutingKey::new(routing_key), &pairs)
            .map_err(to_py)?;
        let rendered = py.detach(|| {
            if messages {
                resolved.render_messages(&variables).map(Rendered::Messages)
            } else {
                resolved.render(&variables).map(Rendered::Body)
            }
        });
        let rendered = rendered.map_err(|e| RenderFailed::new_err(e.to_string()))?;

        let meta = resolved.meta();
        let result = PyDict::new(py);
        match rendered {
            Rendered::Body(body) => result.set_item("body", body)?,
            Rendered::Messages(list) => {
                let messages = PyList::empty(py);
                for message in list {
                    let item = PyDict::new(py);
                    item.set_item("role", role_name(message.role))?;
                    item.set_item("content", message.content)?;
                    messages.append(item)?;
                }
                result.set_item("messages", messages)?;
            }
        }
        result.set_item("model", meta.model.as_deref())?;
        // Widening f32 to a Python float turns 0.1 into 0.10000000149011612; the shortest decimal
        // that round-trips is what the author wrote, and what the TypeScript SDK reports.
        let temperature = meta
            .temperature
            .map(|t| t.to_string().parse::<f64>().unwrap_or(f64::from(t)));
        result.set_item("temperature", temperature)?;
        result.set_item(
            "config_json",
            serde_json::to_string(&meta.config).unwrap_or_else(|_| "{}".to_string()),
        )?;
        result.set_item("prompt", resolved.prompt)?;
        result.set_item("environment", resolved.environment)?;
        result.set_item("resolved_ref", resolved.git_ref)?;
        result.set_item("commit", resolved.commit)?;
        result.set_item("blob", resolved.blob)?;
        result.set_item("bundle_version", resolved.bundle_version)?;
        result.set_item("source", resolved.source)?;
        result.set_item("attributes", resolved.attributes().collect::<Vec<_>>())?;
        Ok(result)
    }
}

enum Rendered {
    Body(String),
    Messages(Vec<promptfs_core::Message>),
}

fn role_name(role: Role) -> &'static str {
    role.as_str()
}

fn to_py(error: RenderError) -> PyErr {
    match error {
        RenderError::NotDeployed(e) => PromptNotDeployed::new_err(e.to_string()),
        broken @ RenderError::Broken { .. } => PromptBroken::new_err(broken.to_string()),
        RenderError::Prompt(e) => RenderFailed::new_err(e.to_string()),
    }
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add_class::<Bundle>()?;
    m.add("PromptFSError", py.get_type::<PromptFSError>())?;
    m.add("PromptNotDeployed", py.get_type::<PromptNotDeployed>())?;
    m.add("PromptBroken", py.get_type::<PromptBroken>())?;
    m.add("RenderFailed", py.get_type::<RenderFailed>())?;
    Ok(())
}
