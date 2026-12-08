//! Optional HTTP server (`promptfs serve`): renders from bundles loaded at startup. See D-052.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Json, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use git2::Repository;
use promptfs_core::bundle::RenderError;
use promptfs_core::{BUNDLE_FORMAT, BundlePrompt, GitRef, LoadedBundle, PromptError, RoutingKey};
use serde::{Deserialize, Serialize};

use crate::bundle;
use crate::cli::{INVALID, OK, USAGE, USAGE_ERROR};

const DEFAULT_CONTROL: &str = "heads/main";
const DEFAULT_PORT: u16 = 8080;

struct Options {
    repo: PathBuf,
    control: GitRef,
    port: u16,
}

pub(crate) struct AppState {
    bundles: HashMap<String, EnvBundle>,
}

struct EnvBundle {
    loaded: LoadedBundle,
    json: Bytes,
    etag: HeaderValue,
}

/// Starts the loopback HTTP server from bundles built at startup.
pub fn run(args: &[String], err: &mut dyn Write) -> i32 {
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            let _ = err.write_all(USAGE.as_bytes());
            return USAGE_ERROR;
        }
    };
    let (state, summaries) = match load_state_with_summary(&options.repo, &options.control) {
        Ok(result) => result,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return INVALID;
        }
    };
    for line in summaries {
        let _ = writeln!(err, "{line}");
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            let _ = writeln!(err, "error: cannot start async runtime: {e}");
            return INVALID;
        }
    };

    let result = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(listen_addr(options.port))
            .await
            .map_err(|e| format!("error: cannot bind 127.0.0.1:{}: {e}", options.port))?;
        let bound = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(options.port);
        let _ = writeln!(err, "listening on http://127.0.0.1:{bound}");
        axum::serve(listener, router(Arc::new(state)))
            .await
            .map_err(|e| format!("error: server failed: {e}"))
    });

    match result {
        Ok(()) => OK,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            INVALID
        }
    }
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let (mut repo, mut control, mut port) = (None, None, None);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--repo" => repo = Some(PathBuf::from(value("--repo")?)),
            "--control" => control = Some(value("--control")?),
            "--port" => {
                let raw = value("--port")?;
                let parsed: u16 = raw
                    .parse()
                    .map_err(|_| format!("--port: {raw} is not a port number"))?;
                port = Some(parsed);
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    let control = control.unwrap_or_else(|| DEFAULT_CONTROL.to_string());
    Ok(Options {
        repo: repo.unwrap_or_else(|| PathBuf::from(".")),
        control: GitRef::parse(&control).map_err(|e| format!("--control: {e}"))?,
        port: port.unwrap_or(DEFAULT_PORT),
    })
}

fn listen_addr(port: u16) -> SocketAddr {
    // Loopback only until tokens exist; no auth configured means no public listener (D-026).
    SocketAddr::from(([127, 0, 0, 1], port))
}

#[cfg(test)]
pub(crate) fn load_state(repo: &Path, control: &GitRef) -> Result<AppState, String> {
    load_state_with_summary(repo, control).map(|(state, _)| state)
}

fn load_state_with_summary(
    repo: &Path,
    control: &GitRef,
) -> Result<(AppState, Vec<String>), String> {
    let repo = Repository::open(repo).map_err(|e| {
        format!(
            "{} is not a Git repository: {}",
            repo.display(),
            e.message()
        )
    })?;
    let built = bundle::build_all(&repo, control)?;
    let mut bundles = HashMap::with_capacity(built.len());
    let mut summaries = Vec::new();
    for b in built {
        summaries.push(format!(
            "serving {}: bundle {}, {} prompt(s) from {}",
            b.env,
            b.version,
            b.prompts.len(),
            &b.from_commit[..b.from_commit.len().min(12)]
        ));
        for (address, prompt) in &b.prompts {
            if let BundlePrompt::Broken { error } = prompt {
                summaries.push(format!(
                    "{address}: {}{}: {}",
                    error.file,
                    error.line.map(|l| format!(":{l}")).unwrap_or_default(),
                    error.message
                ));
            }
        }
        let json = Bytes::from(bundle::to_json(&b));
        let etag = HeaderValue::from_str(&format!("\"{}\"", b.version))
            .map_err(|e| format!("invalid bundle etag: {e}"))?;
        let loaded = LoadedBundle::load(b).map_err(|e| e.to_string())?;
        bundles.insert(
            loaded.environment().to_string(),
            EnvBundle { loaded, json, etag },
        );
    }
    // Repository is dropped here; it is not Sync and never serves a request (D-052).
    Ok((AppState { bundles }, summaries))
}

pub(crate) fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/prompts/render", post(render))
        .route("/v1/bundle", get(bundle))
        .with_state(state)
}

#[derive(Deserialize)]
struct BundleQuery {
    env: Option<String>,
    format: Option<String>,
}

#[derive(Deserialize)]
struct RenderRequest {
    prompt: String,
    env: String,
    #[serde(default)]
    variables: serde_json::Map<String, serde_json::Value>,
    routing_key: Option<String>,
    #[serde(default)]
    attributes: BTreeMap<String, String>,
    #[serde(default)]
    messages: bool,
}

#[derive(Serialize)]
struct RenderResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<Vec<MessageOut>>,
    model: Option<String>,
    temperature: Option<f64>,
    config: BTreeMap<String, serde_yaml_ng::Value>,
    prompt: String,
    environment: String,
    resolved_ref: String,
    commit: String,
    blob: String,
    bundle_version: String,
    source: String,
}

#[derive(Serialize)]
struct MessageOut {
    role: &'static str,
    content: String,
}

struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
    file: Option<String>,
    line: Option<usize>,
    input: Option<String>,
}

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    kind: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<&'a str>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(ErrorEnvelope {
            error: ErrorBody {
                kind: self.kind,
                message: &self.message,
                file: self.file.as_deref(),
                line: self.line,
                input: self.input.as_deref(),
            },
        });
        (self.status, body).into_response()
    }
}

impl ApiError {
    fn simple(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
            file: None,
            line: None,
            input: None,
        }
    }
}

impl From<RenderError> for ApiError {
    fn from(err: RenderError) -> Self {
        match &err {
            RenderError::NotDeployed(_) => {
                Self::simple(StatusCode::NOT_FOUND, "not_found", err.to_string())
            }
            RenderError::Broken { file, line, .. } => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                kind: "broken_prompt",
                message: err.to_string(),
                file: Some(file.clone()),
                line: *line,
                input: None,
            },
            RenderError::Prompt(prompt_err) => Self::from_prompt_error(prompt_err),
        }
    }
}

impl ApiError {
    fn from_prompt_error(err: &PromptError) -> Self {
        match err {
            PromptError::InputNotFound { input_name, .. } => Self {
                status: StatusCode::BAD_REQUEST,
                kind: "missing_input",
                message: err.to_string(),
                file: None,
                line: None,
                input: Some(input_name.clone()),
            },
            PromptError::InputWrongType { input_name, .. } => Self {
                status: StatusCode::BAD_REQUEST,
                kind: "invalid_input",
                message: err.to_string(),
                file: None,
                line: None,
                input: Some(input_name.clone()),
            },
            _ => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                kind: "render_failed",
                message: err.to_string(),
                file: None,
                line: err.line(),
                input: None,
            },
        }
    }
}

async fn render(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<RenderRequest>, JsonRejection>,
) -> Result<Json<RenderResponse>, ApiError> {
    let Json(req) = body.map_err(|rejection| {
        // Serde's rejection message can quote a variable's value (invariant 2).
        ApiError::simple(
            rejection.status(),
            "bad_request",
            "request body is not a valid render request",
        )
    })?;

    let bundle = &state
        .bundles
        .get(&req.env)
        .ok_or_else(|| {
            ApiError::simple(
                StatusCode::NOT_FOUND,
                "not_found",
                format!(
                    "environment {} is not declared in .promptfs/deployments.yaml",
                    req.env
                ),
            )
        })?
        .loaded;

    let key = req
        .routing_key
        .as_deref()
        .filter(|k| !k.is_empty())
        .or_else(|| trace_id(&headers))
        .ok_or_else(|| {
            ApiError::simple(
                StatusCode::BAD_REQUEST,
                "missing_routing_key",
                "send routing_key or a traceparent header",
            )
        })?;

    let pairs: Vec<(&str, &str)> = req
        .attributes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let resolved = bundle.resolve_for(&req.prompt, RoutingKey::new(key), &pairs)?;

    // Rendering does no I/O and takes microseconds (invariant 6).
    let (body, messages) = if req.messages {
        let list = resolved
            .render_messages(&req.variables)
            .map_err(|e| ApiError::from_prompt_error(&e))?;
        let out = list
            .into_iter()
            .map(|m| MessageOut {
                role: m.role.as_str(),
                content: m.content,
            })
            .collect();
        (None, Some(out))
    } else {
        let rendered = resolved
            .render(&req.variables)
            .map_err(|e| ApiError::from_prompt_error(&e))?;
        (Some(rendered), None)
    };

    let meta = resolved.meta();
    // Widening f32 to f64 turns 0.1 into 0.10000000149011612; round-tripping through Display
    // keeps the shortest decimal the author wrote, matching the Python and TypeScript SDKs.
    let temperature = meta
        .temperature
        .map(|t| t.to_string().parse::<f64>().unwrap_or(f64::from(t)));

    Ok(Json(RenderResponse {
        body,
        messages,
        model: meta.model.clone(),
        temperature,
        config: meta.config.clone(),
        prompt: resolved.prompt.to_string(),
        environment: resolved.environment.to_string(),
        resolved_ref: resolved.git_ref.to_string(),
        commit: resolved.commit.to_string(),
        blob: resolved.blob.to_string(),
        bundle_version: resolved.bundle_version.to_string(),
        source: resolved.source.to_string(),
    }))
}

/// Extracts the 32-hex trace id from a W3C `traceparent` header (`00-<trace>-<parent>-<flags>`).
fn trace_id(headers: &HeaderMap) -> Option<&str> {
    // A retry inside one trace keeps its trace id, so it resolves to the same version
    // (invariant 4, D-011).
    let raw = headers.get("traceparent")?.to_str().ok()?.trim();
    let mut parts = raw.split('-');
    let version = parts.next()?;
    let trace = parts.next()?;
    let parent = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let is_lower_hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if version != "00"
        || trace.len() != 32
        || !trace.bytes().all(is_lower_hex)
        || trace.bytes().all(|b| b == b'0')
        || parent.len() != 16
        || !parent.bytes().all(is_lower_hex)
        || flags.len() != 2
        || !flags.bytes().all(is_lower_hex)
    {
        return None;
    }
    Some(trace)
}

async fn bundle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    query: Result<Query<BundleQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| {
        ApiError::simple(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "invalid query parameters",
        )
    })?;
    let env = query
        .env
        .as_deref()
        .filter(|e| !e.is_empty())
        .ok_or_else(|| {
            ApiError::simple(StatusCode::BAD_REQUEST, "bad_request", "env is required")
        })?;

    if let Some(raw) = query.format.as_deref() {
        // The client asks for the highest format it reads, and the server serves the highest
        // both support (architecture §5.3, D-053).
        if raw.parse::<u32>().ok().filter(|&n| n >= 1).is_none() {
            return Err(ApiError::simple(
                StatusCode::BAD_REQUEST,
                "unsupported_format",
                format!(
                    "format must be a positive integer; this server serves format {BUNDLE_FORMAT}"
                ),
            ));
        }
    }

    let env_bundle = state.bundles.get(env).ok_or_else(|| {
        ApiError::simple(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("environment {env} is not declared in .promptfs/deployments.yaml"),
        )
    })?;

    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|h| etag_matches(h, &env_bundle.etag))
    {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, env_bundle.etag.clone()),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            ],
        )
            .into_response());
    }

    // Bytes::clone is a refcount bump, not a copy.
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, env_bundle.etag.clone()),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        env_bundle.json.clone(),
    )
        .into_response())
}

fn etag_matches(header: &HeaderValue, etag: &HeaderValue) -> bool {
    let Ok(raw) = header.to_str() else {
        return false;
    };
    let Ok(target) = etag.to_str() else {
        return false;
    };
    raw.split(',')
        .map(str::trim)
        .any(|entry| entry == "*" || entry == target || entry.strip_prefix("W/") == Some(target))
}

#[cfg(test)]
mod tests;
