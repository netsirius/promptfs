//! HTTP tests for `POST /v1/prompts/render` against a bare fixture repo.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use git2::{Oid, Repository};
use promptfs_core::GitRef;
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

use super::{listen_addr, load_state, router, trace_id};
use crate::test_repo::{commit, load_fixture};

const CLASSIFIER_V1: &str = "\
---
name: classifier
model: gpt-4o-mini
temperature: 0.1
inputs: [user_input]
---
Classify: {{ user_input }}
";

const CLASSIFIER_V2: &str = "\
---
name: classifier
model: gpt-4o-mini
temperature: 0.1
inputs: [user_input]
---
Classify briefly: {{ user_input }}
";

const BROKEN: &str = "\
---
name: broken
---
{{ unclosed
";

const DEPLOYMENTS: &str = "\
deployments:
  support/classifier:
    environments:
      production:
        strategy: weighted
        targets:
          - ref: tags/v1.0.0
            weight: 90
          - ref: heads/main
            weight: 10
      staging:
        targets:
          - ref: heads/main
            weight: 100
  support/broken:
    environments:
      production:
        targets:
          - ref: heads/main
            weight: 1
";

const SECRET: &str = "CARD-4111-1111-1111";

struct Fixture {
    _dir: TempDir,
    commit_a: Oid,
    commit_b: Oid,
    app: axum::Router,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        let commit_a = commit(
            &repo,
            &[("prompts/support/classifier.prompt.md", CLASSIFIER_V1)],
        );
        let obj_a = repo.find_object(commit_a, None).unwrap();
        repo.tag_lightweight("v1.0.0", &obj_a, false).unwrap();
        let commit_b = commit(
            &repo,
            &[
                ("prompts/support/classifier.prompt.md", CLASSIFIER_V2),
                ("prompts/support/broken.prompt.md", BROKEN),
                (".promptfs/deployments.yaml", DEPLOYMENTS),
            ],
        );
        let control = GitRef::parse("heads/main").unwrap();
        let state = load_state(dir.path(), &control).unwrap();
        Self {
            _dir: dir,
            commit_a,
            commit_b,
            app: router(Arc::new(state)),
        }
    }

    async fn post_json(&self, body: &str, headers: &[(&str, &str)]) -> (StatusCode, String) {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/prompts/render")
            .header("content-type", "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::from(body.to_string())).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }
}

#[tokio::test]
async fn renders_end_to_end_against_a_fixture_repo() {
    let f = Fixture::new();
    let (status, raw) = f
        .post_json(
            r#"{"prompt":"support/classifier","env":"production","routing_key":"trace-1","variables":{"user_input":"hello"}}"#,
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert!(json["body"].as_str().unwrap().contains("hello"), "{raw}");
    assert_eq!(json["model"], "gpt-4o-mini");
    assert_eq!(json["temperature"], 0.1);
    assert!(
        json["bundle_version"]
            .as_str()
            .unwrap()
            .starts_with("fnv1a64:")
    );
    let expected_commit = match json["resolved_ref"].as_str().unwrap() {
        "tags/v1.0.0" => f.commit_a.to_string(),
        "heads/main" => f.commit_b.to_string(),
        other => panic!("unexpected resolved_ref {other}"),
    };
    assert_eq!(json["commit"], expected_commit);
}

#[tokio::test]
async fn same_routing_key_always_resolves_to_the_same_version() {
    let f = Fixture::new();
    let body = r#"{"prompt":"support/classifier","env":"production","routing_key":"retry-key","variables":{"user_input":"hi"}}"#;
    let mut picks = Vec::new();
    for _ in 0..5 {
        let (status, raw) = f.post_json(body, &[]).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        let json: Value = serde_json::from_str(&raw).unwrap();
        picks.push((
            json["resolved_ref"].as_str().unwrap().to_string(),
            json["commit"].as_str().unwrap().to_string(),
        ));
    }
    assert!(picks.windows(2).all(|w| w[0] == w[1]), "{picks:?}");
}

#[tokio::test]
async fn traceparent_is_the_default_routing_key() {
    let f = Fixture::new();
    let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let header = format!("00-{trace}-00f067aa0ba902b7-01");
    let (s1, raw1) = f
        .post_json(
            r#"{"prompt":"support/classifier","env":"production","variables":{"user_input":"hi"}}"#,
            &[("traceparent", &header)],
        )
        .await;
    assert_eq!(s1, StatusCode::OK, "{raw1}");
    let (s2, raw2) = f
        .post_json(
            &format!(
                r#"{{"prompt":"support/classifier","env":"production","routing_key":"{trace}","variables":{{"user_input":"hi"}}}}"#
            ),
            &[],
        )
        .await;
    assert_eq!(s2, StatusCode::OK, "{raw2}");
    let j1: Value = serde_json::from_str(&raw1).unwrap();
    let j2: Value = serde_json::from_str(&raw2).unwrap();
    assert_eq!(j1["resolved_ref"], j2["resolved_ref"]);
    assert_eq!(j1["commit"], j2["commit"]);
}

#[test]
fn trace_id_accepts_valid_traceparent_and_rejects_malformed_or_zero() {
    let with = |val: &str| {
        let mut h = HeaderMap::new();
        h.insert("traceparent", HeaderValue::from_str(val).unwrap());
        h
    };
    assert_eq!(
        trace_id(&with(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        )),
        Some("4bf92f3577b34da6a3ce929d0e0e4736")
    );
    assert_eq!(
        trace_id(&with(
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01"
        )),
        None
    );
    assert_eq!(
        trace_id(&with(
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        )),
        None
    );
    assert_eq!(trace_id(&with("not-a-traceparent")), None);
}

#[tokio::test]
async fn request_without_routing_key_or_traceparent_is_400() {
    let f = Fixture::new();
    let (status, raw) = f
        .post_json(
            r#"{"prompt":"support/classifier","env":"production","variables":{"user_input":"hi"}}"#,
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["error"]["kind"], "missing_routing_key");
}

#[tokio::test]
async fn unknown_environment_and_undeployed_prompt_are_404_and_staging_routes() {
    let f = Fixture::new();
    let (s_env, raw_env) = f
        .post_json(
            r#"{"prompt":"support/classifier","env":"prod","routing_key":"k","variables":{"user_input":"hi"}}"#,
            &[],
        )
        .await;
    assert_eq!(s_env, StatusCode::NOT_FOUND, "{raw_env}");

    let (s_prompt, raw_prompt) = f
        .post_json(
            r#"{"prompt":"support/missing","env":"production","routing_key":"k","variables":{"user_input":"hi"}}"#,
            &[],
        )
        .await;
    assert_eq!(s_prompt, StatusCode::NOT_FOUND, "{raw_prompt}");

    let (s_stg, raw_stg) = f
        .post_json(
            r#"{"prompt":"support/classifier","env":"staging","routing_key":"k","variables":{"user_input":"hi"}}"#,
            &[],
        )
        .await;
    assert_eq!(s_stg, StatusCode::OK, "{raw_stg}");
    let json: Value = serde_json::from_str(&raw_stg).unwrap();
    assert_eq!(json["resolved_ref"], "heads/main");
    assert_eq!(json["commit"], f.commit_b.to_string());
}

#[tokio::test]
async fn broken_prompt_returns_422_naming_file_and_line() {
    let f = Fixture::new();
    let (status, raw) = f
        .post_json(
            r#"{"prompt":"support/broken","env":"production","routing_key":"k","variables":{}}"#,
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{raw}");
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["error"]["file"], "prompts/support/broken.prompt.md");
    assert!(json["error"]["line"].as_u64().is_some(), "{raw}");
}

#[tokio::test]
async fn missing_input_returns_400_naming_input_and_never_echoing_values() {
    let f = Fixture::new();
    let body = format!(
        r#"{{"prompt":"support/classifier","env":"production","routing_key":"k","variables":{{"other":"{SECRET}"}}}}"#
    );
    let (status, raw) = f.post_json(&body, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["error"]["input"], "user_input");
    assert!(!raw.contains(SECRET), "caller data leaked into error");
}

#[tokio::test]
async fn malformed_body_returns_4xx_without_echoing_payload() {
    let f = Fixture::new();
    let body = format!(
        r#"{{"prompt":"support/classifier","env":"production","routing_key":"k","variables":"{SECRET}"}}"#
    );
    let (status, raw) = f.post_json(&body, &[]).await;
    assert!(status.is_client_error(), "{status}: {raw}");
    assert!(!raw.contains(SECRET), "caller data leaked into error");
}

#[tokio::test]
async fn messages_mode_returns_chat_messages_without_body() {
    let f = Fixture::new();
    let (status, raw) = f
        .post_json(
            r#"{"prompt":"support/classifier","env":"production","routing_key":"k","messages":true,"variables":{"user_input":"hello"}}"#,
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert!(json.get("body").is_none(), "{raw}");
    assert_eq!(json["messages"][0]["role"], "user");
    assert!(
        json["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
}

#[test]
fn server_binds_loopback_only() {
    assert!(listen_addr(8080).ip().is_loopback());
}

#[tokio::test]
async fn serve_keeps_healthy_prompts_beside_broken_ones() {
    let fixture = load_fixture("broken");
    let control = GitRef::parse("heads/main").unwrap();
    let state = load_state(fixture.dir.path(), &control).unwrap();
    let app = router(Arc::new(state));

    let post = |body: &str| {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/prompts/render")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move {
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        }
    };

    let (status, raw) = post(
        r#"{"prompt":"support/classifier","env":"production","routing_key":"k","variables":{"user_input":"ok"}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{raw}");

    for (prompt, file) in [
        (
            "support/uncompilable",
            "prompts/support/uncompilable.prompt.md",
        ),
        (
            "support/unterminated",
            "prompts/support/unterminated.prompt.md",
        ),
    ] {
        let body = format!(r#"{{"prompt":"{prompt}","env":"production","routing_key":"k"}}"#);
        let (status, raw) = post(&body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{raw}");
        let json: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["error"]["file"], file, "{raw}");
    }
}

async fn get(
    app: &axum::Router,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method("GET").uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

fn canary_router() -> (crate::test_repo::FixtureRepo, axum::Router) {
    let fixture = load_fixture("canary");
    let control = GitRef::parse("heads/main").unwrap();
    let state = load_state(fixture.dir.path(), &control).unwrap();
    let app = router(Arc::new(state));
    (fixture, app)
}

#[tokio::test]
async fn bundle_serves_the_bytes_promptfs_bundle_writes() {
    let (fixture, app) = canary_router();
    let (status, headers, body) = get(&app, "/v1/bundle?env=production", &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );

    let args = [
        "bundle".to_string(),
        "--env".to_string(),
        "production".to_string(),
        "--repo".to_string(),
        fixture.dir.path().to_string_lossy().into_owned(),
    ];
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::cli::run(&args, &mut &b""[..], &mut out, &mut err);
    assert_eq!(code, crate::cli::OK, "{}", String::from_utf8_lossy(&err));
    assert_eq!(body, String::from_utf8(out).unwrap());
}

#[tokio::test]
async fn bundle_etag_is_the_quoted_version_and_revalidation_is_required() {
    let (_fixture, app) = canary_router();
    let (status, headers, body) = get(&app, "/v1/bundle?env=production", &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    let expected_etag = format!("\"{}\"", json["version"].as_str().unwrap());
    assert_eq!(
        headers.get("etag").and_then(|v| v.to_str().ok()),
        Some(expected_etag.as_str())
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
}

#[tokio::test]
async fn matching_if_none_match_returns_304_without_body() {
    let (_fixture, app) = canary_router();
    let (_, headers, _) = get(&app, "/v1/bundle?env=production", &[]).await;
    let etag = headers.get("etag").unwrap().to_str().unwrap().to_string();
    let weak = format!("W/{etag}");
    let list = format!("\"other\", {etag}");

    for value in [etag.as_str(), weak.as_str(), list.as_str(), "*"] {
        let (status, res_headers, body) = get(
            &app,
            "/v1/bundle?env=production",
            &[("if-none-match", value)],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{value}: {body}");
        assert!(body.is_empty(), "{value}: {body}");
        assert_eq!(
            res_headers.get("etag").and_then(|v| v.to_str().ok()),
            Some(etag.as_str())
        );
    }

    let (status, _, body) = get(
        &app,
        "/v1/bundle?env=production",
        &[("if-none-match", "\"fnv1a64:0000000000000000\"")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.is_empty());
}

#[tokio::test]
async fn format_negotiation() {
    let (_fixture, app) = canary_router();
    for uri in [
        "/v1/bundle?env=production",
        "/v1/bundle?env=production&format=1",
        "/v1/bundle?env=production&format=7",
    ] {
        let (status, _, body) = get(&app, uri, &[]).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["format"], 1, "{uri}");
    }

    for uri in [
        "/v1/bundle?env=production&format=0",
        "/v1/bundle?env=production&format=abc",
    ] {
        let (status, _, body) = get(&app, uri, &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error"]["kind"], "unsupported_format", "{uri}: {body}");
    }
}

#[tokio::test]
async fn missing_env_is_400_and_unknown_env_is_404() {
    let (_fixture, app) = canary_router();
    for uri in ["/v1/bundle", "/v1/bundle?env="] {
        let (status, _, body) = get(&app, uri, &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
    let (status, _, body) = get(&app, "/v1/bundle?env=prod", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn each_environment_has_its_own_bundle_and_etag() {
    let (_fixture, app) = canary_router();
    let (s_prod, h_prod, _) = get(&app, "/v1/bundle?env=production", &[]).await;
    let (s_stg, h_stg, b_stg) = get(&app, "/v1/bundle?env=staging", &[]).await;
    assert_eq!(s_prod, StatusCode::OK);
    assert_eq!(s_stg, StatusCode::OK);
    assert_ne!(h_prod.get("etag"), h_stg.get("etag"));
    let json: Value = serde_json::from_str(&b_stg).unwrap();
    assert_eq!(json["env"], "staging");
}
