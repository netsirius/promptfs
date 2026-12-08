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
