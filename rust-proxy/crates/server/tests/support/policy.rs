use super::*;
impl Fixture {
    fn node(encrypted: bool) -> Self {
        let path = std::env::temp_dir().join(format!(
            "omniroute-node-fixture-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let seed = rusqlite::Connection::open(&path).unwrap();
        seed.execute_batch(include_str!("../schema-fixture.sql"))
            .unwrap();
        for (id, token, scopes) in [
            ("any", "fixture-local-caller", "[]"),
            ("mgr", "fixture-local-management", "[\"manage\"]"),
        ] {
            seed.execute("INSERT INTO api_keys(id,name,key,key_hash,scopes,created_at) VALUES(?1,'synthetic',?2,?3,?4,'2030-01-01')",
                rusqlite::params![id,format!("dummy-{id}"),hex::encode(Sha256::digest(token)),scopes]).unwrap();
        }
        seed.execute_batch("INSERT INTO key_value VALUES('settings','setupComplete','true'),
            ('customModels','openai-compatible','[{\"id\":\"fixture/model\",\"inputTokenLimit\":512}]'),
            ('customModels','never-enabled','[{\"id\":\"should-not-list\"}]'),
            ('customModels','codex','[{\"id\":\"private-one\"}]'),
            ('syncedAvailableModels','codex:cx-1','[{\"id\":\"safe-synced\"},{\"id\":\"private-one\"}]');
            INSERT INTO provider_connections(id,provider,auth_type,name,email,access_token,provider_specific_data,updated_at,created_at)
            VALUES ('mock-1','openai-compatible','oauth','private@example.invalid','private@example.invalid','fixture-upstream','{}','2030','2030'),
                   ('cx-1','codex','oauth','token-in-name','secret@invalid','DO-NOT-LEAK','{\"excludedModels\":[\"private-*\"],\"clientSecret\":\"DO-NOT-LEAK\"}','2030','2030');
            INSERT INTO combos VALUES('combo-a','local-combo','{\"models\":[{\"model\":\"cx/safe-synced\",\"secret\":\"DO-NOT-LEAK\"}],\"context_length\":512,\"auth\":\"DO-NOT-LEAK\"}',1,'2030','2030');").unwrap();
        let cipher = encrypted.then(|| {
            omniroute_storage::FieldCipher::new(&Secret::new(
                "test storage encryption for synthetic records only",
            ))
        });
        Self {
            db: Db::open(&path, cipher).unwrap(),
            path,
        }
    }
    fn sql(&self, sql: &str) {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
}
async fn call_json(
    app: &Router,
    path: &str,
    method: &str,
    token: &str,
    input: Value,
) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(request(method, path, input, token))
        .await
        .unwrap();
    let status = res.status();
    let body = bytes(res).await;
    (
        status,
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&body).unwrap()
        },
    )
}
#[tokio::test]
async fn node_schema_catalog_and_management_do_not_leak_tenants_or_secrets() {
    let f = Fixture::node(false);
    let app = router(f.state(vec![
        retry::Behavior::new(ProviderKind::Codex, None),
        retry::Behavior::new(ProviderKind::OpenAiCompatible, None),
    ]));
    for path in ["/v1/models", "/api/v1/models"] {
        assert_eq!(
            call_json(&app, path, "GET", "bad", Value::Null).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call_json(&app, path, "HEAD", "bad", Value::Null).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call_json(&app, path, "HEAD", "fixture-local-caller", Value::Null).await,
            (StatusCode::OK, Value::Null)
        );
        let (s, v) = call_json(
            &app,
            &format!("{path}?configuredOnly=true&prefix=alias"),
            "GET",
            "fixture-local-caller",
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let ids: Vec<_> = v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"cx/safe-synced"));
        assert!(ids.contains(&"openai-compatible/fixture/model"));
        assert!(
            !ids.iter().any(|s| s.contains("private")
                || s.starts_with("codex/")
                || s.contains("should-not"))
        );
        let page = call_json(
            &app,
            &format!("{path}?prefix=canonical&limit=1&configuredOnly=true"),
            "GET",
            "fixture-local-caller",
            Value::Null,
        )
        .await
        .1;
        assert_eq!(page["data"][0]["id"], "codex/safe-synced");
        assert_eq!(page["has_more"], true);
    }
    for p in ["/api/providers", "/api/combos"] {
        assert_eq!(
            call_json(&app, p, "GET", "fixture-local-caller", Value::Null)
                .await
                .0,
            StatusCode::FORBIDDEN
        )
    }
    let (s, v) = call_json(
        &app,
        "/api/providers?provider=codex",
        "GET",
        "fixture-local-management",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["total"], 1);
    assert_eq!(v["connections"][0]["provider"], "codex");
    assert!(!v.to_string().contains("DO-NOT-LEAK"));
    assert!(!v.to_string().contains('@'));
    assert!(!v.to_string().contains("token"));
    let (_, v) = call_json(
        &app,
        "/api/combos?limit=1",
        "GET",
        "fixture-local-management",
        Value::Null,
    )
    .await;
    assert_eq!(v["combos"][0]["computed_context_length"], 512);
    assert_eq!(v["total"], 1);
    assert!(!v.to_string().contains("DO-NOT-LEAK"));
    let (_, v) = call_json(&app, "/api/monitoring/health", "GET", "bad", Value::Null).await;
    assert_eq!(v, json!({"status":"healthy","setupComplete":true}));
    let (_, v) = call_json(
        &app,
        "/api/monitoring/health",
        "GET",
        "fixture-local-management",
        Value::Null,
    )
    .await;
    assert_eq!(v["activeConnections"], 2);
    assert!(v["timestamp"].is_string());
    assert!(v["uptime"].is_number());
    f.sql("UPDATE api_keys SET allowed_connections='[\"mock-1\"]' WHERE id='any'");
    let (_, v) = call_json(
        &app,
        "/v1/models?configuredOnly=true&prefix=alias",
        "GET",
        "fixture-local-caller",
        Value::Null,
    )
    .await;
    assert_eq!(v["data"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"][0]["context_length"], 512);
}
#[tokio::test]
async fn chat_records_usage_once_per_attempt_even_when_stream_usage_is_hidden() {
    let f = Fixture::node(false);
    f.sql("ALTER TABLE usage_history ADD COLUMN endpoint TEXT");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/chat", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let mock = Router::new().route(
        "/chat",
        post(|Json(body): Json<Value>| async move {
            let mut reply = json!({
                "id":"fixture","created":1,"object":"chat.completion","model":"fixture/model",
                "choices":[], "usage":{"prompt_tokens":11,"completion_tokens":5,"total_tokens":16,
                    "prompt_tokens_details":{"cached_tokens":7},
                    "completion_tokens_details":{"reasoning_tokens":2}}
            });
            if body["stream"] != true {
                return Json(reply).into_response();
            }
            assert_eq!(body["stream_options"]["include_usage"], true);
            reply["object"] = json!("chat.completion.chunk");
            let mut text = reply.clone();
            text.as_object_mut().unwrap().remove("usage");
            text["choices"] = json!([{"index":0,"delta":{"content":"visible"}}]);
            let end = if body["messages"][0]["content"] == "truncate" {
                ""
            } else {
                "data: [DONE]\n\n"
            };
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {text}\n\ndata: {reply}\n\n{end}"),
            )
                .into_response()
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let app = router(f.state(vec![Arc::new(
        OpenAiCompatibleProvider::new(endpoint).unwrap(),
    )]));
    let path = "/v1/chat/completions";
    for (stream, include, truncate) in [
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let mut input = prompt(stream);
        input["model"] = json!("openai-compatible/fixture/model");
        if stream {
            input["stream_options"] = json!({"include_usage": include});
        }
        if truncate {
            input["messages"][0]["content"] = json!("truncate");
        }
        let res = app
            .clone()
            .oneshot(request("POST", path, input, "fixture-local-caller"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let output = bytes(res).await;
        assert_eq!(output.contains("prompt_tokens"), include);
        if stream {
            assert!(output.contains("visible"));
            assert_eq!(output.contains("[DONE]"), !truncate);
            assert_eq!(output.contains("upstream_error"), truncate);
        }
    }
    let db = rusqlite::Connection::open(&f.path).unwrap();
    let totals: (i64, i64, i64, i64, i64, i64) = db
        .query_row(
            "SELECT count(*),sum(success),sum(tokens_input),sum(tokens_output),
            sum(tokens_cache_read),sum(tokens_reasoning) FROM usage_history
         WHERE model='fixture/model' AND provider='openai-compatible'
           AND api_key_id='any' AND connection_id='mock-1' AND endpoint=?1
           AND latency_ms>=ttft_ms",
            [path],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(totals, (4, 3, 44, 20, 28, 8));
    task.abort();
}

#[tokio::test]
async fn production_router_authorizes_before_body_and_dispatches_both_aliases_to_http_mock() {
    let f = Fixture::node(false);
    let count = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mock/chat", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let upstream_router = Router::new()
        .route("/mock/chat", post(upstream))
        .with_state(count.clone());
    let task = tokio::spawn(async move { axum::serve(listener, upstream_router).await.unwrap() });
    let app = router(f.state(vec![Arc::new(
        OpenAiCompatibleProvider::new(endpoint).unwrap(),
    )]));
    for path in ["/v1/chat/completions", "/api/v1/chat/completions"] {
        let noauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .body(Body::from("not even json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(noauth.status(), StatusCode::UNAUTHORIZED);
        let mut req = prompt(false);
        req["model"] = json!("cx/unknown-demo");
        assert_eq!(
            call_json(&app, path, "POST", "fixture-local-caller", req.clone())
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        req["model"] = json!("openai-compatible/fixture/model");
        req["history_scope"] = json!("forged-caller");
        let (s, v) = call_json(&app, path, "POST", "fixture-local-caller", req.clone()).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["choices"][0]["message"]["content"], "synthetic reply");
        req["stream"] = json!(true);
        let res = app
            .clone()
            .oneshot(request("POST", path, req, "fixture-local-caller"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(bytes(res).await.ends_with("data: [DONE]\n\n"));
    }
    assert_eq!(count.load(Ordering::SeqCst), 4);
    let req = json!({"model":"openai-compatible/fixture/model","messages":[{"role":"user","content":"testing"}]});
    f.sql("UPDATE api_keys SET allowed_endpoints='[\"models\"]' WHERE id='any'");
    assert_eq!(
        call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            req.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    f.sql("UPDATE api_keys SET allowed_endpoints='[]' WHERE id='any'; INSERT INTO domain_budgets(api_key_id,daily_limit_usd) VALUES('any',0.01)");
    assert_eq!(
        call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            req.clone()
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    f.sql("DELETE FROM domain_budgets; UPDATE api_keys SET access_schedule='{\"enabled\":true}' WHERE id='any'");
    assert_eq!(
        call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            req
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(count.load(Ordering::SeqCst), 4);
    task.abort();
}
#[tokio::test]
async fn keyless_permits_unknown_keys_but_not_known_revoked_keys_or_management_headers() {
    let f = Fixture::node(false);
    let mut s = f.state(vec![]);
    Arc::make_mut(&mut s.config).require_api_key = false;
    let app = router(s);
    assert_eq!(
        call_json(&app, "/v1/models", "GET", "unknown", Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    f.sql("UPDATE api_keys SET is_active=0 WHERE id='any'");
    assert_eq!(
        call_json(
            &app,
            "/v1/models",
            "GET",
            "fixture-local-caller",
            Value::Null
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let req = Request::builder()
        .uri("/api/providers?key=fixture-local-management")
        .header("x-omniroute-auth-kind", "management_key")
        .header("x-omniroute-auth-label", "local-cli-token")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[path = "catalog.rs"]
mod catalog;
#[path = "responses.rs"]
mod responses;
#[path = "retry.rs"]
mod retry;

#[tokio::test]
async fn unregistered_native_lanes_never_advertise_or_dispatch_and_groq_requires_an_api_key_row() {
    let f = Fixture::node(false);
    let blocked = router(f.state(vec![]));
    let (s, v) = call_json(
        &blocked,
        "/v1/models?configuredOnly=true",
        "GET",
        "fixture-local-caller",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"], json!([]));
    assert_eq!(
        call_json(
            &blocked,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            json!({"model":"cx/safe-synced","messages":[{"role":"user","content":"mock"}]})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let groq = retry::Behavior::new(ProviderKind::Groq, None);
    let app = router(f.state(vec![groq]));
    f.sql("INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at) VALUES('g','groq','oauth','native-must-not-be-used','2030','2030');");
    let (s, v) = call_json(
        &app,
        "/v1/models?configuredOnly=true",
        "GET",
        "fixture-local-caller",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"], json!([]));
    f.sql("UPDATE provider_connections SET auth_type='apikey',api_key='synthetic-platform-api-key' WHERE id='g'");
    let (_, v) = call_json(
        &app,
        "/v1/models?configuredOnly=true&prefix=alias",
        "GET",
        "fixture-local-caller",
        Value::Null,
    )
    .await;
    assert!(
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["id"] == "groq/openai/gpt-oss-20b")
    );
    assert!(!v.to_string().contains("synthetic-platform-api-key"));
    let con =
        f.db.connection(ProviderKind::Groq, "g")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        con.access_token.unwrap().expose(),
        "synthetic-platform-api-key"
    );
    assert!(con.refresh_token.is_none());
}
#[tokio::test]
async fn db_required_auth_and_global_redaction_cannot_be_bypassed_by_environment() {
    let f = Fixture::node(false);
    let mut s = f.state(vec![]);
    Arc::make_mut(&mut s.config).require_api_key = false;
    f.sql("INSERT INTO key_value VALUES('feature_flags','REQUIRE_API_KEY','yes'),('feature_flags','PII_REDACTION_ENABLED','true')");
    let app = router(s);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    let id = res.headers()["x-request-id"].to_str().unwrap().to_owned();
    let v: Value = serde_json::from_str(&bytes(res).await).unwrap();
    assert_eq!(v["error"]["code"], "AUTH_002");
    assert_eq!(v["error"]["correlation_id"], id);
    let (s, _) = call_json(
        &app,
        "/api/v1/chat/completions",
        "POST",
        "fixture-local-caller",
        json!({"model":"anything","messages":[{"role":"user","content":"synthetic"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn account_exclusion_globs_follow_node_casefold_question_and_trim_without_dispatch() {
    let f = Fixture::node(false);
    let app = router(f.state(vec![retry::Behavior::new(ProviderKind::Codex, None)]));
    f.sql(r#"UPDATE provider_connections SET provider_specific_data='{"excludedModels":["  SAFE-?YNCED  "]}' WHERE id='cx-1'"#);
    let (_, v) = call_json(
        &app,
        "/v1/models?configuredOnly=true&prefix=alias",
        "GET",
        "fixture-local-caller",
        Value::Null,
    )
    .await;
    assert!(
        !v["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["id"] == "cx/safe-synced")
    );
    let (s, _) = call_json(
        &app,
        "/v1/chat/completions",
        "POST",
        "fixture-local-caller",
        json!({"model":"cx/safe-synced","messages":[{"role":"user","content":"synthetic"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}
