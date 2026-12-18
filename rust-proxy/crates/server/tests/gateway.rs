//! In-process client → production Axum handler → real HTTP/SSE loopback mock.
//! Authorization below is deliberately test-only; it is not a production policy.
use async_trait::async_trait;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Request, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::post,
};
use omniroute_core::{
    config::{Config, Kiro429Policy},
    types::*,
};
use omniroute_providers::{ProviderRegistry, compatible::OpenAiCompatibleProvider};
use omniroute_server::{
    AppState,
    chat::{ChatAdmission, Grant},
    error::AppError,
    router, router_with_admission,
};
use omniroute_storage::Db;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tower::ServiceExt;

struct Fixture {
    path: PathBuf,
    db: Db,
}
impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("omniroute-gateway-{}.sqlite", uuid::Uuid::new_v4()));
        let seed = rusqlite::Connection::open(&path).unwrap();
        seed.execute_batch("CREATE TABLE key_value(namespace TEXT,key TEXT,value TEXT);INSERT INTO key_value VALUES('settings','setupComplete','true');CREATE TABLE api_keys(id TEXT,name TEXT,allowed_models TEXT,no_log INTEGER,expires_at TEXT,key_hash TEXT,is_active INTEGER,is_banned INTEGER,revoked_at TEXT);").unwrap();
        seed.execute("INSERT INTO api_keys VALUES('test-id','synthetic','[\"alias/chat\"]',1,NULL,?1,1,0,NULL)",[hex::encode(Sha256::digest(b"fixture-caller"))]).unwrap();
        Self {
            db: Db::open(&path, None).unwrap(),
            path,
        }
    }
    fn state(&self, providers: Vec<Arc<dyn ProviderExecutor>>) -> AppState {
        AppState {
            config: Arc::new(Config {
                bind: "127.0.0.1:0".parse().unwrap(),
                data_dir: self.path.parent().unwrap().into(),
                db_path: self.path.clone(),
                storage_encryption_key: None,
                require_api_key: true,
                default_rate_limited: false,
                enable_groq: false,
                needs_node_content_policy: false,
                catalog_prefix: "dual".into(),
                kiro_429: Kiro429Policy {
                    max_attempts: 1,
                    min_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                },
                codex_client_version: None,
                quota_guard_interval: Duration::from_secs(120),
                token_refresh: true,
            }),
            db: self.db.clone(),
            providers: Arc::new(ProviderRegistry::new(providers)),
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
struct FixtureAdmission(Db);
#[async_trait]
impl ChatAdmission for FixtureAdmission {
    async fn authorize(
        &self,
        h: &HeaderMap,
        uri: &Uri,
        request: &ChatCompletionRequest,
    ) -> Result<Grant, AppError> {
        let raw = h
            .get(header::AUTHORIZATION)
            .and_then(|x| x.to_str().ok())
            .and_then(|x| x.strip_prefix("Bearer "))
            .ok_or(AppError::Unauthorized)?;
        let k = self
            .0
            .find_api_key(&Secret::new(raw))
            .await?
            .ok_or(AppError::Unauthorized)?;
        if uri.path() != "/v1/chat/completions"
            || k.id != "test-id"
            || !k.allowed_models.contains(&request.model)
        {
            return Err(AppError::Unauthorized);
        }
        Ok(Grant {
            upstream_model: "fixture/model".into(),
            connection: ProviderConnection {
                id: "synthetic-upstream".into(),
                provider: ProviderKind::OpenAiCompatible,
                is_active: true,
                access_token: Some(Secret::new("fixture-upstream")),
                auth_type: None,
                name: None,
                priority: 0,
                refresh_token: None,
                expires_at: None,
                project_id: None,
                provider_specific_data: Default::default(),
                rate_limited_until: None,
                backoff_level: 0,
                last_used_at: None,
            },
        })
    }
}

fn request(method: &str, path: &str, body: Value, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn prompt(stream: bool) -> Value {
    json!({"model":"alias/chat","messages":[{"role":"user","content":"fixture"}],"stream":stream,"tools":[{"type":"function","function":{"name":"sample"}}],"reasoning_effort":"low","include_thoughts":false})
}
async fn bytes(r: Response) -> String {
    String::from_utf8(to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap()
}

async fn upstream(
    State(count): State<Arc<AtomicUsize>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-upstream");
    assert_eq!(body["model"], "fixture/model");
    assert_eq!(body["reasoning_effort"], "low");
    assert_eq!(body["include_thoughts"], false);
    assert_eq!(body["tools"][0]["function"]["name"], "sample");
    assert!(body.get("history_scope").is_none());
    count.fetch_add(1, Ordering::SeqCst);
    if body["stream"] == true {
        let chunk = json!({"id":"demo","object":"chat.completion.chunk","created":1,"model":"fixture/model","choices":[{"index":0,"delta":{"content":"hi 🚦"},"finish_reason":null}]});
        (
            [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
            format!(": comment\r\ndata: {chunk}\r\n\r\ndata: [DONE]\r\n\r\n"),
        )
            .into_response()
    } else {
        Json(json!({"id":"demo","object":"chat.completion","created":1,"model":"fixture/model","choices":[{"index":0,"message":{"role":"assistant","content":"synthetic reply"},"finish_reason":"stop"}]})).into_response()
    }
}

#[tokio::test]
async fn authorized_synthetic_request_reaches_http_upstream_for_json_and_sse_only() {
    let f = Fixture::new();
    let count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mock/chat", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let upstream_router = Router::new()
        .route("/mock/chat", post(upstream))
        .with_state(count.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });
    let provider =
        Arc::new(OpenAiCompatibleProvider::new(endpoint).unwrap()) as Arc<dyn ProviderExecutor>;
    let state = f.state(vec![provider]);
    let closed = router(state.clone())
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            prompt(false),
            "fixture-caller",
        ))
        .await
        .unwrap();
    assert_eq!(closed.status(), StatusCode::SERVICE_UNAVAILABLE);
    let app = router_with_admission(state, Arc::new(FixtureAdmission(f.db.clone())));
    let denied = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            prompt(false),
            "wrong-key",
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let mut bad = prompt(false);
    bad["model"] = json!("not-granted");
    let denied = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            bad,
            "fixture-caller",
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let reply = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            prompt(false),
            "fixture-caller",
        ))
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&bytes(reply).await).unwrap();
    assert_eq!(value["choices"][0]["message"]["content"], "synthetic reply");
    let stream = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            prompt(true),
            "fixture-caller",
        ))
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    assert!(
        stream.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let out = bytes(stream).await;
    assert!(out.contains("hi 🚦"));
    assert!(out.ends_with("data: [DONE]\n\n"));
    assert_eq!(count.load(Ordering::SeqCst), 2);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn configured_routes_have_public_probe_but_no_unguarded_catalog_or_management_data() {
    let f = Fixture::new();
    let app = router(f.state(vec![]));
    // Compare the public contract, not just a 200 or an equal property count.
    for (path, fields) in [("/api/health", 2usize), ("/api/health/ping", 3)] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            res.headers()[header::CACHE_CONTROL],
            "no-store, no-cache, must-revalidate"
        );
        let json: Value = serde_json::from_str(&bytes(res).await).unwrap();
        assert_eq!(json.as_object().unwrap().len(), fields);
        assert_eq!(json["status"], "ok");
        chrono::DateTime::parse_from_rfc3339(json["timestamp"].as_str().unwrap()).unwrap();
        if fields == 3 {
            assert!(json["latencyMs"].as_u64().is_some());
        }
    }
    let mon = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/monitoring/health",
            Value::Null,
            "wrong",
        ))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&bytes(mon).await).unwrap(),
        json!({"status":"healthy","setupComplete":true})
    );
    let head = app
        .clone()
        .oneshot(request("HEAD", "/v1/models", Value::Null, "wrong"))
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(head.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(bytes(head).await, "");
    let get = app
        .clone()
        .oneshot(request("GET", "/v1/models", Value::Null, "wrong"))
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::UNAUTHORIZED);
    for path in ["/api/providers", "/api/combos"] {
        assert_eq!(
            app.clone()
                .oneshot(request("GET", path, Value::Null, "wrong"))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn slow_dispatch_keeps_stream_alive_then_reports_failure_or_cancels() {
    use futures_util::StreamExt;
    use tokio::time::{Duration, timeout};

    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mock/chat", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let (tx, mut requests) = tokio::sync::mpsc::channel(2);
    let upstream = Router::new().route(
        "/mock/chat",
        post(move || {
            let tx = tx.clone();
            async move {
                let (release, wait) = tokio::sync::oneshot::channel::<()>();
                tx.send(release).await.unwrap();
                let _ = wait.await;
                (StatusCode::FORBIDDEN, "private-fixture")
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let app = router_with_admission(
        fixture.state(vec![Arc::new(
            OpenAiCompatibleProvider::new(endpoint).unwrap(),
        )]),
        Arc::new(FixtureAdmission(fixture.db.clone())),
    );
    for cancel in [false, true] {
        let response = timeout(
            Duration::from_secs(4),
            app.clone().oneshot(request(
                "POST",
                "/v1/chat/completions",
                prompt(true),
                "fixture-caller",
            )),
        )
        .await
        .unwrap()
        .unwrap();
        let mut release = requests.recv().await.unwrap();
        let mut body = response.into_body().into_data_stream();
        let first = body.next().await.unwrap().unwrap();
        assert!(
            std::str::from_utf8(&first)
                .unwrap()
                .contains("chatcmpl-keepalive")
        );
        if cancel {
            drop(body);
            timeout(Duration::from_secs(3), release.closed())
                .await
                .unwrap();
            continue;
        }
        release.send(()).unwrap();
        let error = body.next().await.unwrap().unwrap();
        let text = std::str::from_utf8(&error).unwrap();
        assert!(text.contains("403") && !text.contains("private-fixture"));
        assert!(body.next().await.is_none());
    }
    task.abort();
}

#[tokio::test]
async fn truncated_or_rejected_upstream_is_not_a_successful_stream_or_disclosure() {
    use axum::http::StatusCode;
    let f = Fixture::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mock/chat", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let broken = Router::new().route(
        "/mock/chat",
        post(|Json(request): Json<Value>| async move {
            if request["stream"] == true {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    ": fixture ends without terminal marker\n\n",
                )
                    .into_response()
            } else {
                (StatusCode::FORBIDDEN, "synthetic-private-upstream-error").into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, broken).await.unwrap() });
    let app = router_with_admission(
        f.state(vec![Arc::new(
            OpenAiCompatibleProvider::new(endpoint).unwrap(),
        )]),
        Arc::new(FixtureAdmission(f.db.clone())),
    );
    let stream = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            prompt(true),
            "fixture-caller",
        ))
        .await
        .unwrap();
    let partial = bytes(stream).await;
    assert!(partial.contains("upstream_error"));
    assert!(!partial.contains("[DONE]"));
    let rejected = app
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            prompt(false),
            "fixture-caller",
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    let body = bytes(rejected).await;
    assert!(!body.contains("synthetic-private"));
    assert!(body.contains("upstream_error"));
    task.abort();
    let _ = task.await;
}

#[path = "support/policy.rs"]
mod policy_tests;
