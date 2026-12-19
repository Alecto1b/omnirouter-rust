use super::*;
use omniroute_core::error::UpstreamError;
use std::sync::Mutex;

pub(super) struct Behavior {
    kind: ProviderKind,
    status: Option<u16>,
    calls: Mutex<Vec<String>>,
    refreshes: AtomicUsize,
}
impl Behavior {
    pub(super) fn new(kind: ProviderKind, status: Option<u16>) -> Arc<Self> {
        Arc::new(Self {
            kind,
            status,
            calls: Mutex::new(vec![]),
            refreshes: AtomicUsize::new(0),
        })
    }
}
#[async_trait]
impl ProviderExecutor for Behavior {
    fn kind(&self) -> ProviderKind {
        self.kind
    }
    fn models(&self) -> Vec<ModelInfo> {
        vec![]
    }
    async fn execute(
        &self,
        c: &ProviderConnection,
        model: &str,
        r: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        self.calls.lock().unwrap().push(c.id.clone());
        assert_eq!(r.history_scope.as_deref(), Some("any"));
        if let Some(status) = self.status
            && (status != 401
                || c.access_token
                    .as_ref()
                    .is_none_or(|s| s.expose() != "fresh-synthetic-access"))
        {
            let mut e = UpstreamError::http(status, "private synthetic error never echoed");
            if let UpstreamError::Http { retry_after, .. } = &mut e {
                *retry_after = Some(Duration::from_secs(120))
            }
            return Err(e);
        }
        Ok(ProviderResponse::Json(serde_json::from_value(json!({"id":"test","object":"chat.completion","created":1,"model":model,"choices":[]})).unwrap()))
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            c.refresh_token.as_ref().unwrap().expose(),
            "old-synthetic-refresh"
        );
        Ok(RefreshedTokens {
            access_token: Secret::new("fresh-synthetic-access"),
            refresh_token: Some(Secret::new("rotated-synthetic-refresh")),
            expires_at: Some(chrono::Utc::now() + chrono::TimeDelta::hours(1)),
            provider_specific_data: Some(
                serde_json::from_value(json!({"clientSecret":"changed-synthetic-secret"})).unwrap(),
            ),
        })
    }
}
fn body(model: &str) -> Value {
    json!({"model":model,"messages":[{"role":"user","content":"synthetic"}],"history_scope":"forged"})
}
#[tokio::test]
async fn refresh_is_singleflight_and_rotated_credentials_are_atomic_and_encrypted() {
    let f = Fixture::node(true);
    f.sql("UPDATE provider_connections SET refresh_token='old-synthetic-refresh',project_id='repo-test',provider_specific_data='{\"preserved\":true}' WHERE id='cx-1'");
    let exec = Behavior::new(ProviderKind::Codex, Some(401));
    let app = router(f.state(vec![exec.clone()]));
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let app = app.clone();
        calls.spawn(async move {
            let (s, v) = call_json(
                &app,
                "/v1/chat/completions",
                "POST",
                "fixture-local-caller",
                body("cx/safe-synced"),
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{v}")
        });
    }
    while let Some(t) = calls.join_next().await {
        t.unwrap()
    }
    assert_eq!(exec.refreshes.load(Ordering::SeqCst), 1);
    let con =
        f.db.connection(ProviderKind::Codex, "cx-1")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        con.access_token.as_ref().unwrap().expose(),
        "fresh-synthetic-access"
    );
    assert_eq!(
        con.refresh_token.as_ref().unwrap().expose(),
        "rotated-synthetic-refresh"
    );
    assert_eq!(con.project_id.as_deref(), Some("repo-test"));
    assert_eq!(con.provider_specific_data["preserved"], true);
    let sql = rusqlite::Connection::open(&f.path).unwrap();
    let (a,b,d):(String,String,String)=sql.query_row("SELECT access_token,refresh_token,provider_specific_data FROM provider_connections WHERE id='cx-1'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert!(a.starts_with("enc:v1:"));
    assert!(b.starts_with("enc:v1:"));
    assert!(!d.contains("changed-synthetic-secret"));
    let next = RefreshedTokens {
        access_token: Secret::new("subsequent"),
        refresh_token: None,
        expires_at: None,
        provider_specific_data: None,
    };
    assert!(f.db.save_refreshed(&con, &next).await.unwrap());
    assert!(
        !f.db.save_refreshed(&con, &next).await.unwrap(),
        "stale writer overwrote rotated token"
    );
    let loaded =
        f.db.connection(ProviderKind::Codex, "cx-1")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        loaded.refresh_token.as_ref().unwrap().expose(),
        "rotated-synthetic-refresh"
    );
}
#[tokio::test]
async fn rate_limit_keeps_scope_and_only_uses_an_explicit_independent_fallback() {
    for code in [402, 429] {
        let f = Fixture::node(false);
        f.sql("INSERT INTO provider_connections(id,provider,is_active,access_token,priority,created_at,updated_at) VALUES('cx-2','codex',1,'another-synthetic',1,'2030','2030'),('kr-1','kiro',1,'kiro-synthetic',0,'2030','2030');
               INSERT INTO key_value VALUES('customModels','kiro','[{\"id\":\"safe-synced\"}]');");
        let main = Behavior::new(ProviderKind::Codex, Some(code));
        let alternate = Behavior::new(ProviderKind::Kiro, None);
        let state = f.state(vec![main.clone(), alternate.clone()]);
        let app = router(state.clone());
        let path = "/api/v1/chat/completions";
        let token = "fixture-local-caller";
        let res = app
            .oneshot(request("POST", path, body("cx/safe-synced"), token))
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), code);
        assert_eq!(res.headers()["retry-after"], "120");
        assert_eq!(*main.calls.lock().unwrap(), vec!["cx-1"]);
        assert!(alternate.calls.lock().unwrap().is_empty());
        let restarted = router(state.clone());
        let (s, _) = call_json(&restarted, path, "POST", token, body("cx/safe-synced")).await;
        assert_eq!(s.as_u16(), code, "restart lost cooldown");
        assert_eq!(main.calls.lock().unwrap().len(), 1);
        // Expire the clock synthetically for an independent second scenario, never contact a service.
        f.sql("DELETE FROM key_value WHERE namespace='rustProviderCooldown';UPDATE provider_connections SET rate_limited_until=NULL,provider_specific_data='{}';
            INSERT INTO domain_fallback_chains(model,chain) VALUES('cx/safe-synced','[{\"provider\":\"codex\"},{\"provider\":\"kiro\",\"enabled\":true,\"priority\":1}]')");
        let app = router(state);
        let (s, v) = call_json(&app, path, "POST", token, body("cx/safe-synced")).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(alternate.calls.lock().unwrap().len(), 1);
        assert_eq!(main.calls.lock().unwrap().len(), 2);
        f.sql("DELETE FROM key_value WHERE namespace='rustProviderCooldown';UPDATE provider_connections SET rate_limited_until=NULL,provider_specific_data='{}';
            UPDATE api_keys SET allowed_connections='[\"cx-1\"]' WHERE id='any'");
        let (s, _) = call_json(&app, path, "POST", token, body("cx/safe-synced")).await;
        assert_eq!(s.as_u16(), code);
        assert_eq!(alternate.calls.lock().unwrap().len(), 1);
    }
}
#[tokio::test]
async fn opaque_responses_history_never_crosses_provider_boundaries() {
    let (f, _, alternate, _) = two_provider_combos(
        r#"
        INSERT INTO combos VALUES ('mixed','mixed','{"models":["cx/safe-synced","second"]}',2,'2030','2030');
        INSERT INTO key_value VALUES('customModels','kiro','[{"id":"safe-synced"}]');
        INSERT INTO domain_fallback_chains(model,chain) VALUES('cx/safe-synced','[{"provider":"kiro","enabled":true,"priority":1}]')"#,
    );
    let codex = Behavior::new(ProviderKind::Codex, Some(429));
    let app = router(f.state(vec![codex.clone(), alternate.clone()]));
    let send = |model: &'static str, token: &'static str, payload: &'static str| {
        call_json(
            &app,
            "/v1/responses",
            "POST",
            token,
            json!({"model":model,"input":[
            {"type":"compaction","encrypted_content":payload},"next"]}),
        )
    };
    let key = "fixture-local-caller";
    let opaque = "opaque-fixture";
    assert_eq!(
        send("cx/safe-synced", "invalid", opaque).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send("cx/safe-synced", key, "ocx1:YR==").await.0,
        StatusCode::BAD_REQUEST
    );
    assert!(codex.calls.lock().unwrap().is_empty());
    let (status, error) = send("cx/safe-synced", key, opaque).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!error.to_string().contains(opaque));
    assert_eq!(*codex.calls.lock().unwrap(), ["cx-1"]);
    for model in ["kr/safe-synced", "second", "mixed"] {
        let (status, error) = send(model, key, opaque).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{model}");
        assert!(!error.to_string().contains(opaque));
    }
    assert!(alternate.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn codex_429_blocks_only_its_quota_scope_across_restarts() {
    let f = Fixture::node(false);
    f.sql(r#"UPDATE key_value SET value='["safe-synced","other","codex-spark","bengalfox"]' WHERE key='codex:cx-1';
             UPDATE provider_connections SET provider_specific_data='{"untouched":1}' WHERE id='cx-1';"#);
    let limited = Behavior::new(ProviderKind::Codex, Some(429));
    let app = router(f.state(vec![limited]));
    let path = "/v1/chat/completions";
    let call = |app, model: &'static str| {
        call_json(app, path, "POST", "fixture-local-caller", body(model))
    };
    assert_eq!(
        call(&app, "cx/safe-synced").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    let healthy = Behavior::new(ProviderKind::Codex, None);
    let restart = router(f.state(vec![healthy.clone()]));
    assert_eq!(
        call(&restart, "cx/other").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    for model in ["cx/codex-spark", "cx/bengalfox"] {
        assert_eq!(call(&restart, model).await.0, StatusCode::OK);
    }
    assert_eq!(healthy.calls.lock().unwrap().len(), 2);
    let db = rusqlite::Connection::open(&f.path).unwrap();
    assert!(db.query_row("SELECT rate_limited_until IS NULL
        AND json_extract(provider_specific_data,'$.untouched')=1
        AND json_extract(provider_specific_data,'$.codexScopeRateLimitSource.codex')='fallback'
        AND julianday(json_extract(provider_specific_data,'$.codexScopeRateLimitedUntil.codex'))>julianday('now')
        FROM provider_connections WHERE id='cx-1'",[],|r|r.get::<_,bool>(0)).unwrap());
    f.sql(r#"UPDATE provider_connections SET provider_specific_data='{"codexScopeRateLimitedUntil":{"codex":"2000-01-01T00:00:00Z","spark":"2999-01-01T00:00:00Z"},"codexScopeRateLimitSource":{"spark":"quota_reset"}}' WHERE id='cx-1'"#);
    assert_eq!(
        call(&restart, "cx/codex-spark").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(call(&restart, "cx/other").await.0, StatusCode::OK);
}

struct CloudLimit {
    quota: bool,
    hint: Option<Duration>,
    capped: bool,
    calls: AtomicUsize,
}

#[async_trait]
impl ProviderExecutor for CloudLimit {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }
    fn models(&self) -> Vec<ModelInfo> {
        vec![]
    }
    async fn execute(
        &self,
        _: &ProviderConnection,
        model: &str,
        _: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut error = UpstreamError::http(429, "fixture");
            if let UpstreamError::Http {
                class,
                retry_after,
                cap_retry_after,
                ..
            } = &mut error
            {
                *retry_after = self.hint;
                *cap_retry_after = self.capped;
                if self.quota {
                    *class = omniroute_core::error::UpstreamClass::Quota;
                }
            }
            return Err(error);
        }
        Ok(ProviderResponse::Json(serde_json::from_value(json!({"id":"test","object":"chat.completion","created":1,"model":model,"choices":[]})).unwrap()))
    }
    async fn refresh(&self, _: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        unreachable!()
    }
}

#[tokio::test]
async fn cloud_code_throttles_a_model_and_persists_only_exhausted_families() {
    let path = "/v1/chat/completions";
    let reset = Some(Duration::from_secs(7200));
    for (quota, hint, capped) in [
        (false, reset, false),
        (true, reset, false),
        (true, reset, true),
        (true, None, false),
    ] {
        let call = |app, model: &'static str| {
            call_json(app, path, "POST", "fixture-local-caller", body(model))
        };
        let f = Fixture::node(false);
        f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,priority,updated_at,created_at)
            VALUES('cloud','antigravity','oauth',1,'2031','2030');
            INSERT INTO key_value VALUES('customModels','antigravity','[{"id":"gemini-one"},{"id":"gemini-two"},{"id":"claude-other"}]')"#);
        let exec = Arc::new(CloudLimit {
            quota,
            hint,
            capped,
            calls: AtomicUsize::new(0),
        });
        let app = router(f.state(vec![exec.clone()]));
        for _ in 0..2 {
            assert_eq!(
                call(&app, "antigravity/gemini-one").await.0,
                StatusCode::TOO_MANY_REQUESTS
            );
        }
        assert_eq!(exec.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            call(&app, "antigravity/claude-other").await.0,
            StatusCode::OK
        );
        if quota {
            let remaining: i64 = rusqlite::Connection::open(&f.path)
                .unwrap()
                .query_row(
                    "SELECT unixepoch(json_extract(provider_specific_data, '$.antigravityFamilyRateLimitedUntil.gemini')) - unixepoch() FROM provider_connections WHERE id='cloud'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            if capped {
                assert!((1790..=1800).contains(&remaining));
            } else if hint.is_some() {
                assert!((7190..=7200).contains(&remaining));
            } else {
                assert!(
                    (0..=1800).contains(&remaining),
                    "uncapped reset: {remaining}"
                );
            }
        }
        let sibling = if quota {
            StatusCode::TOO_MANY_REQUESTS
        } else {
            StatusCode::OK
        };
        assert_eq!(call(&app, "antigravity/gemini-two").await.0, sibling);
        let restarted = router(f.state(vec![exec.clone()]));
        assert_eq!(call(&restarted, "antigravity/gemini-one").await.0, sibling);
        f.sql("UPDATE provider_connections SET provider_specific_data='{}' WHERE id='cloud'");
        assert_eq!(
            call(&restarted, "antigravity/gemini-one").await.0,
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn recovered_account_clears_stale_errors_and_backoff() {
    let f = Fixture::node(false);
    f.sql("UPDATE provider_connections SET test_status='unavailable',last_error='old',last_error_at='2000',last_error_source='oauth',last_error_type='auth',error_code='401',rate_limited_until='2000-01-01T00:00:00Z',backoff_level=4 WHERE id='cx-1'");
    let app = router(f.state(vec![Behavior::new(ProviderKind::Codex, None)]));
    assert_eq!(
        call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            body("cx/safe-synced")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(rusqlite::Connection::open(&f.path).unwrap().query_row("SELECT test_status='active' AND last_error IS NULL AND last_error_at IS NULL AND last_error_source IS NULL AND last_error_type IS NULL AND error_code IS NULL AND rate_limited_until IS NULL AND backoff_level=0 FROM provider_connections WHERE id='cx-1'",[], |row| row.get::<_,bool>(0)).unwrap());
}

#[tokio::test]
async fn repeated_server_failure_opens_only_the_failed_connection() {
    let f = Fixture::node(false);
    f.sql(r#"INSERT INTO key_value VALUES('settings','resilienceSettings','{"providerBreaker":{"oauth":{"failureThreshold":1,"resetTimeoutMs":60000}}}')"#);
    let exec = Behavior::new(ProviderKind::Codex, Some(500));
    let app = router(f.state(vec![exec.clone()]));
    let call = || {
        call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            body("cx/safe-synced"),
        )
    };
    assert!(call().await.0.is_server_error());
    assert_eq!(call().await.0, StatusCode::SERVICE_UNAVAILABLE);
    f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,priority,updated_at,created_at) VALUES('cx-2','codex','oauth','synthetic',2,'2031','2030'); INSERT INTO key_value VALUES('syncedAvailableModels','codex:cx-2','["safe-synced"]')"#);
    assert!(call().await.0.is_server_error());
    assert_eq!(*exec.calls.lock().unwrap(), ["cx-1", "cx-2"]);
}

struct FirstAccountLimited(Mutex<Vec<String>>);
#[async_trait]
impl ProviderExecutor for FirstAccountLimited {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }
    fn models(&self) -> Vec<ModelInfo> {
        vec![]
    }
    async fn execute(
        &self,
        c: &ProviderConnection,
        model: &str,
        _: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        self.0.lock().unwrap().push(c.id.clone());
        if c.id == "cx-1" {
            return Err(UpstreamError::http(429, "synthetic limit"));
        }
        Ok(ProviderResponse::Json(serde_json::from_value(json!({"id":"test","object":"chat.completion","created":1,"model":model,"choices":[]})).unwrap()))
    }
    async fn refresh(&self, _: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        Err(UpstreamError::Refresh("unused".into()))
    }
}
#[tokio::test]
async fn fill_first_preserves_account_order_and_rechecks_eligibility() {
    let f = Fixture::node(false);
    f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,priority,updated_at,created_at)
             VALUES('cx-2','codex','oauth','synthetic',0,'2031','2030');
             INSERT INTO key_value VALUES('syncedAvailableModels','codex:cx-2','["safe-synced"]'),
                ('settings','fallbackStrategy','"round-robin"'),
                ('settings','providerStrategies','{"codex":{"fallbackStrategy":"fill-first"}}');"#);
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    let call = || {
        call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            body("cx/safe-synced"),
        )
    };
    for _ in 0..3 {
        assert_eq!(call().await.0, StatusCode::OK);
    }
    assert_eq!(*exec.calls.lock().unwrap(), ["cx-2", "cx-2", "cx-2"]);
    f.sql("UPDATE provider_connections SET priority=1 WHERE id='cx-1'");
    assert_eq!(call().await.0, StatusCode::OK);
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-1");
    for status in ["banned", " Expired ", "credits_exhausted"] {
        f.sql(&format!(
            "UPDATE provider_connections SET test_status='{status}' WHERE id='cx-1'"
        ));
        assert_eq!(call().await.0, StatusCode::OK);
        assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-2");
    }
    f.sql(r#"UPDATE key_value SET value='["other"]' WHERE key='codex:cx-2'"#);
    assert_eq!(call().await.0, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn combo_pins_limit_selection_and_cannot_broaden_key_access() {
    let f = paired_accounts();
    f.sql(r#"INSERT INTO combos VALUES ('pin','pinned','{"models":[{"model":"cx/safe-synced","connectionId":"cx-2"}]}',2,'2030','2030'),
        ('allow','allowed','{"models":[{"model":"cx/safe-synced","allowedConnectionIds":["cx-2"]}]}',3,'2030','2030')"#);
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    for name in ["pinned", "allowed"] {
        assert_eq!(
            call_json(
                &app,
                "/v1/chat/completions",
                "POST",
                "fixture-local-caller",
                body(name)
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    f.sql(r#"UPDATE api_keys SET allowed_connections='["cx-1"]' WHERE id='any'"#);
    assert!(
        !call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            body("pinned")
        )
        .await
        .0
        .is_success()
    );
    assert_eq!(*exec.calls.lock().unwrap(), ["cx-2", "cx-2"]);
}

#[tokio::test]
async fn protected_combo_step_stops_on_transient_errors_and_advances_on_quota() {
    for (code, expected) in [(500, 500), (429, 429), (402, 200)] {
        let f = Fixture::node(false);
        f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at)
            VALUES('kr-1','kiro','oauth','synthetic','2030','2030');
            INSERT INTO key_value VALUES('modelAliases','second','"kr/fixture-sonnet"');
            INSERT INTO combos VALUES ('guard','guarded','{"strategy":"priority","models":[{"model":"cx/safe-synced","fallbackOnlyOnQuotaExhaustion":true},"second"]}',2,'2030','2030')"#);
        let main = Behavior::new(ProviderKind::Codex, Some(code));
        let backup = Behavior::new(ProviderKind::Kiro, None);
        let app = router(f.state(vec![main.clone(), backup.clone()]));
        let status = call_json(
            &app,
            "/v1/chat/completions",
            "POST",
            "fixture-local-caller",
            body("guarded"),
        )
        .await
        .0;
        assert_eq!(status.as_u16(), expected);
        assert_eq!(*main.calls.lock().unwrap(), ["cx-1"]);
        assert_eq!(backup.calls.lock().unwrap().len(), usize::from(code == 402));
    }
}

fn two_provider_combos(sql: &str) -> (Fixture, Arc<Behavior>, Arc<Behavior>, Router) {
    let f = Fixture::node(false);
    f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at)
        VALUES('kr-1','kiro','oauth','synthetic','2030','2030');
        INSERT INTO key_value VALUES('modelAliases','second','"kr/fixture-sonnet"')"#);
    f.sql(sql);
    let first = Behavior::new(ProviderKind::Codex, None);
    let second = Behavior::new(ProviderKind::Kiro, None);
    let app = router(f.state(vec![first.clone(), second.clone()]));
    (f, first, second, app)
}

async fn combo_status(app: &Router, name: &str) -> u16 {
    call_json(
        app,
        "/v1/chat/completions",
        "POST",
        "fixture-local-caller",
        body(name),
    )
    .await
    .0
    .as_u16()
}

async fn combo_picks(app: &Router, name: &str, first: &Behavior, count: usize) -> String {
    let mut picks = String::new();
    for _ in 0..count {
        let before = first.calls.lock().unwrap().len();
        assert_eq!(combo_status(app, name).await, 200, "{name}");
        picks.push(if first.calls.lock().unwrap().len() > before {
            'A'
        } else {
            'B'
        });
    }
    picks
}

#[tokio::test]
async fn least_used_tracks_steps_not_shared_models_or_other_combos() {
    let f = paired_accounts();
    for (name, strategy) in [("balance", "least-used"), ("another", "usage")] {
        f.sql(&format!(r#"INSERT INTO combos VALUES ('{name}','{name}','{{"strategy":"{strategy}","models":[{{"id":"a","model":"cx/safe-synced","connectionId":"cx-1"}},{{"id":"b","model":"cx/safe-synced","connectionId":"cx-2"}}]}}',2,'2030','2030')"#));
    }
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    for name in ["balance", "another", "combo/balance", "balance", "another"] {
        assert_eq!(combo_status(&app, name).await, 200);
    }
    assert_eq!(
        *exec.calls.lock().unwrap(),
        ["cx-1", "cx-1", "cx-2", "cx-1", "cx-2"]
    );
}

#[tokio::test]
async fn p2c_prefers_the_successful_fallback_after_strategy_change() {
    let (f, _, second, _) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('p','pick','{"strategy":"priority","models":["cx/safe-synced","second"]}',2,'2030','2030')"#,
    );
    let first = Behavior::new(ProviderKind::Codex, Some(500));
    let app = router(f.state(vec![first.clone(), second.clone()]));
    assert_eq!(combo_status(&app, "pick").await, 200);
    f.sql(r#"UPDATE combos SET data=json_set(data,'$.strategy','p2c') WHERE name='pick'"#);
    assert_eq!(combo_picks(&app, "pick", &first, 4).await, "BBBB");
    assert_eq!(second.calls.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn round_robin_batches_follow_settings_without_sharing_combo_counters() {
    let (f, first, _, app) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('r','rr','{"strategy":"round-robin","models":["cx/safe-synced","second"]}',2,'2030','2030'),
        ('s','single','{"strategy":"round-robin","config":{"stickyRoundRobinLimit":1},"models":["cx/safe-synced","second"]}',3,'2030','2030');
        INSERT INTO key_value VALUES ('settings','stickyRoundRobinLimit','4'), ('settings','comboStickyRoundRobinLimit','"2.9"')"#,
    );
    assert_eq!(combo_picks(&app, "rr", &first, 3).await, "AAB");
    assert_eq!(combo_picks(&app, "combo/single", &first, 4).await, "ABAB");
    assert_eq!(combo_picks(&app, "combo/rr", &first, 3).await, "BAA");
    f.sql("DELETE FROM key_value WHERE key='comboStickyRoundRobinLimit'");
    assert_eq!(combo_picks(&app, "rr", &first, 5).await, "BBBBA");
}

#[tokio::test]
async fn rotation_counts_the_serving_fallback_and_not_failed_attempts() {
    for (strategy, limit, calls) in [
        ("round-robin", 1, 2),
        ("round-robin", 2, 1),
        ("weighted", 2, 1),
    ] {
        let (f, _, second, _) = two_provider_combos(&format!(
            r#"INSERT INTO combos VALUES ('r','rotate','{{"strategy":"{strategy}","config":{{"stickyRoundRobinLimit":{limit},"stickyWeightedLimit":{limit}}},"models":[{{"model":"cx/safe-synced","weight":100}},"second"]}}',2,'2030','2030')"#
        ));
        let first = Behavior::new(ProviderKind::Codex, Some(500));
        let app = router(f.state(vec![first.clone(), second.clone()]));
        for _ in 0..2 {
            assert_eq!(combo_status(&app, "rotate").await, 200, "{strategy}");
        }
        assert_eq!(
            first.calls.lock().unwrap().len(),
            calls,
            "{strategy} {limit}"
        );
        assert_eq!(second.calls.lock().unwrap().len(), 2);
        assert_eq!(combo_status(&app, "rotate").await, 200);
        assert_eq!(first.calls.lock().unwrap().len(), calls + 1);
    }
}

#[tokio::test]
async fn weighted_picks_eligible_top_level_groups_and_keeps_nested_order() {
    let (f, first, _, app) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('i','inside','{"models":["second",{"model":"cx/safe-synced","weight":100}]}',2,'2030','2030'),
        ('w','weighted','{"strategy":"weighted","config":{"stickyWeightedLimit":3},"models":[{"model":"cx/safe-synced","weight":-4},{"kind":"combo-ref","comboName":"inside","weight":"2.5"}]}',3,'2030','2030')"#,
    );
    assert_eq!(combo_picks(&app, "weighted", &first, 1).await, "B");
    f.sql(r#"UPDATE combos SET data=json_set(data,'$.models[0].weight',10,'$.models[1].weight',0) WHERE name='weighted'"#);
    assert_eq!(combo_picks(&app, "weighted", &first, 3).await, "BBA");
    f.sql(r#"UPDATE combos SET data=json_set(data,'$.models[0].allowedConnectionIds',json('["missing"]')) WHERE name='weighted'"#);
    assert_eq!(combo_picks(&app, "weighted", &first, 1).await, "B");
}

#[tokio::test]
async fn disabling_weighted_stickiness_drops_the_old_pin_before_reenabling() {
    let (f, first, _, app) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('w','weights','{"strategy":"weighted","models":[{"model":"cx/safe-synced","weight":5},{"model":"second"}]}',2,'2030','2030');
        INSERT INTO key_value VALUES ('settings','comboDefaults','{"stickyWeightedLimit":4}')"#,
    );
    assert_eq!(combo_picks(&app, "weights", &first, 1).await, "A");
    f.sql(r#"UPDATE combos SET data=json_set(data,'$.config.stickyWeightedLimit',1,'$.models[0].weight',0,'$.models[1].weight',5) WHERE name='weights'"#);
    assert_eq!(combo_picks(&app, "weights", &first, 1).await, "B");
    f.sql(r#"UPDATE combos SET data=json_remove(data,'$.config') WHERE name='weights'"#);
    assert_eq!(combo_picks(&app, "weights", &first, 1).await, "B");
}

#[tokio::test]
async fn composite_tiers_follow_default_and_fallback_before_declared_order() {
    let (_f, first, _, app) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('t','tiers','{"strategy":"round-robin","config":{"stickyRoundRobinLimit":1,"compositeTiers":{"defaultTier":"high","tiers":{"low":{"stepId":"a","fallbackTier":"high"},"high":{"stepId":"b","fallbackTier":"low"}}}},"models":[{"id":"a","model":"cx/safe-synced"},{"id":"b","model":"second"}]}',2,'2030','2030')"#,
    );
    assert_eq!(combo_picks(&app, "tiers", &first, 4).await, "BABA");
}

#[tokio::test]
async fn strict_random_combo_alternates_targets_and_unknown_strategy_is_priority() {
    let (_f, first, second, app) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('deck','decked','{"strategy":" Strict-Random ","models":["cx/safe-synced","second"]}',2,'2030','2030'),
        ('odd','odd','{"strategy":"not-a-strategy","models":["cx/safe-synced","second"]}',3,'2030','2030')"#,
    );
    let mut picks = Vec::new();
    for _ in 0..6 {
        let before = first.calls.lock().unwrap().len();
        assert_eq!(combo_status(&app, "decked").await, 200);
        picks.push(first.calls.lock().unwrap().len() > before);
    }
    assert!(picks.windows(2).all(|w| w[0] != w[1]), "{picks:?}");
    let before = first.calls.lock().unwrap().len();
    for _ in 0..3 {
        assert_eq!(combo_status(&app, "odd").await, 200);
    }
    assert_eq!(first.calls.lock().unwrap().len(), before + 3);
    assert_eq!(second.calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn only_priority_honors_quota_only_steps_and_nested_strategies_flatten() {
    for (strategy, expected) in [("priority", 500), ("fill-first", 200), ("random", 200)] {
        let f = Fixture::node(false);
        f.sql(&format!(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at)
            VALUES('kr-1','kiro','oauth','synthetic','2030','2030');
            INSERT INTO key_value VALUES('modelAliases','second','"kr/fixture-sonnet"');
            INSERT INTO combos VALUES ('g','guarded','{{"strategy":"{strategy}","models":[{{"model":"cx/safe-synced","fallbackOnlyOnQuotaExhaustion":true}},{{"model":"second","fallbackOnlyOnQuotaExhaustion":true}}]}}',2,'2030','2030')"#));
        let main = Behavior::new(ProviderKind::Codex, Some(500));
        let backup = Behavior::new(ProviderKind::Kiro, None);
        let app = router(f.state(vec![main.clone(), backup.clone()]));
        let mut statuses = Vec::new();
        for _ in 0..4 {
            statuses.push(combo_status(&app, "guarded").await);
        }
        if expected == 200 {
            assert!(
                statuses.iter().all(|s| *s == 200),
                "{strategy} {statuses:?}"
            );
        } else {
            assert!(statuses.contains(&500), "{strategy} {statuses:?}");
        }
    }
    let (_f, first, second, app) = two_provider_combos(
        r#"INSERT INTO combos VALUES ('inner','inner','{"strategy":"weighted","models":["second"]}',2,'2030','2030'),
        ('outer','outer','{"models":[{"kind":"combo-ref","comboName":"inner"},"cx/safe-synced"]}',3,'2030','2030'),
        ('w','pipeline-root','{"strategy":"pipeline","models":["second"]}',4,'2030','2030'),
        ('d0','d0','{"models":[{"kind":"combo-ref","comboName":"d1"}]}',5,'2030','2030'),
        ('d1','d1','{"models":[{"kind":"combo-ref","comboName":"d2"}]}',6,'2030','2030'),
        ('d2','d2','{"models":[{"kind":"combo-ref","comboName":"d3"}]}',7,'2030','2030'),
        ('d3','d3','{"models":[{"kind":"combo-ref","comboName":"d4"}]}',8,'2030','2030'),
        ('d4','d4','{"models":[{"kind":"combo-ref","comboName":"d5"},"second"]}',9,'2030','2030'),
        ('d5','d5','{"models":["cx/safe-synced"]}',10,'2030','2030'),
        ('t','too-deep','{"models":[{"kind":"combo-ref","comboName":"d0"}]}',11,'2030','2030')"#,
    );
    assert_eq!(combo_status(&app, "outer").await, 200);
    assert_eq!(second.calls.lock().unwrap().len(), 1);
    assert!(first.calls.lock().unwrap().is_empty());
    assert_ne!(combo_status(&app, "pipeline-root").await, 200);
    assert_eq!(combo_status(&app, "d0").await, 200);
    assert_eq!(second.calls.lock().unwrap().len(), 2);
    assert_ne!(combo_status(&app, "too-deep").await, 200);
    assert!(first.calls.lock().unwrap().is_empty());
}

fn paired_accounts() -> Fixture {
    let f = Fixture::node(false);
    f.sql(r#"UPDATE provider_connections SET priority=1 WHERE id='cx-1';
             INSERT INTO provider_connections(id,provider,auth_type,access_token,priority,updated_at,created_at)
             VALUES('cx-2','codex','oauth','synthetic',2,'2031','2030');
             INSERT INTO key_value VALUES('syncedAvailableModels','codex:cx-2','["safe-synced"]');"#);
    f
}

async fn session_request(app: &Router, session: &str) {
    let mut input = body("cx/safe-synced");
    input["metadata"] = json!({"session_id":"lower-priority"});
    let mut req = request(
        "POST",
        "/v1/chat/completions",
        input,
        "fixture-local-caller",
    );
    req.headers_mut()
        .insert("x-session-id", session.parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn affinity_is_persistent_scoped_and_rechecks_eligibility() {
    let f = paired_accounts();
    f.sql("INSERT INTO key_value VALUES ('settings','codexSessionAffinityTtlMs','60000')");
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    session_request(&app, "first").await;
    session_request(&app, "second").await;
    let restarted = router(f.state(vec![exec.clone()]));
    session_request(&restarted, "second").await;
    assert_eq!(*exec.calls.lock().unwrap(), ["cx-1", "cx-2", "cx-2"]);
    let db = rusqlite::Connection::open(&f.path).unwrap();
    let key = format!(
        "codex:{}",
        hex::encode(Sha256::digest("codex:header:second"))
    );
    let pinned = || {
        db.query_row(
        "SELECT json_extract(value,'$.connectionId') FROM key_value WHERE namespace='session_account_affinity' AND key=?1",
        [&key], |r| r.get::<_,String>(0)
    ).unwrap()
    };
    assert_eq!(pinned(), "cx-2");
    f.sql(r#"UPDATE api_keys SET allowed_connections='["cx-1"]' WHERE id='any'"#);
    session_request(&restarted, "second").await;
    assert_eq!(pinned(), "cx-1");
    f.sql(r#"UPDATE api_keys SET allowed_connections='[]' WHERE id='any';
             UPDATE key_value SET value=json_set(value,'$.expiresAt','2000-01-01T00:00:00.000Z') WHERE namespace='session_account_affinity';
             UPDATE provider_connections SET last_used_at=NULL WHERE id='cx-2'"#);
    session_request(&restarted, "second").await;
    assert_eq!(pinned(), "cx-2");
    f.sql("INSERT INTO key_value VALUES ('settings','sessionAffinityTtlMs','0')");
    session_request(&restarted, "second").await;
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-1");
}

#[tokio::test]
async fn parallel_turns_share_one_affinity_and_failover_moves_it() {
    let f = paired_accounts();
    f.sql("INSERT INTO key_value VALUES ('settings','sessionAffinityTtlMs','60000')");
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    futures_util::future::join_all((0..8).map(|_| session_request(&app, "same"))).await;
    assert_eq!(*exec.calls.lock().unwrap(), ["cx-1"; 8]);
    let count = || {
        rusqlite::Connection::open(&f.path)
            .unwrap()
            .query_row(
                "SELECT consecutive_use_count FROM provider_connections WHERE id='cx-1'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(count(), 8);
    let limited = Arc::new(FirstAccountLimited(Mutex::new(vec![])));
    let failover = router(f.state(vec![limited.clone()]));
    session_request(&failover, "same").await;
    assert_eq!(*limited.0.lock().unwrap(), ["cx-1", "cx-2"]);
    f.sql("UPDATE provider_connections SET rate_limited_until=NULL, provider_specific_data='{}'");
    session_request(&app, "same").await;
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-2");
}

#[tokio::test]
async fn strict_random_cycles_the_pool_and_p2c_avoids_recent_errors() {
    let f = paired_accounts();
    f.sql(r#"INSERT INTO key_value VALUES ('settings','fallbackStrategy','"strict-random"')"#);
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    for _ in 0..6 {
        session_request(&app, "ignored").await;
    }
    assert!(exec.calls.lock().unwrap().windows(2).all(|w| w[0] != w[1]));
    f.sql(
        r#"UPDATE key_value SET value='"p2c"' WHERE key='fallbackStrategy';
        UPDATE provider_connections SET error_code='429' WHERE id='cx-1'"#,
    );
    session_request(&app, "ignored").await;
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-2");
    f.sql("UPDATE provider_connections SET error_code=NULL WHERE id='cx-1'");
    session_request(&app, "ignored").await;
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-1");
}

#[tokio::test]
async fn round_robin_and_least_used_follow_persisted_recency_and_backoff() {
    let f = paired_accounts();
    f.sql(
        r#"INSERT INTO key_value VALUES ('settings','fallbackStrategy','"round-robin"'),
        ('settings','providerStrategies','{"codex":{"stickyRoundRobinLimit":2}}');"#,
    );
    let exec = Behavior::new(ProviderKind::Codex, None);
    let app = router(f.state(vec![exec.clone()]));
    for _ in 0..4 {
        session_request(&app, "ignored").await;
    }
    assert_eq!(
        *exec.calls.lock().unwrap(),
        ["cx-1", "cx-1", "cx-2", "cx-2"]
    );
    f.sql(
        r#"UPDATE key_value SET value='"least-used"' WHERE key='fallbackStrategy';
        UPDATE provider_connections SET backoff_level=1,last_used_at=NULL WHERE id='cx-1'"#,
    );
    session_request(&app, "ignored").await;
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-2");
    f.sql("UPDATE provider_connections SET backoff_level=0");
    session_request(&app, "ignored").await;
    assert_eq!(exec.calls.lock().unwrap().last().unwrap(), "cx-1");
}

#[tokio::test]
async fn a_limited_account_fails_over_to_the_next_account_and_stays_parked() {
    let f = Fixture::node(false);
    f.sql("INSERT INTO provider_connections(id,provider,is_active,access_token,priority,created_at,updated_at) VALUES('cx-2','codex',1,'another-synthetic',1,'2030','2030');
           INSERT INTO key_value VALUES('syncedAvailableModels','codex:cx-2','[{\"id\":\"safe-synced\"}]');");
    let exec = Arc::new(FirstAccountLimited(Mutex::new(vec![])));
    let app = router(f.state(vec![exec.clone()]));
    let path = "/api/v1/chat/completions";
    let token = "fixture-local-caller";
    for _ in 0..2 {
        let (s, v) = call_json(&app, path, "POST", token, body("cx/safe-synced")).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    assert_eq!(*exec.0.lock().unwrap(), vec!["cx-1", "cx-2", "cx-2"]);
    let db = rusqlite::Connection::open(&f.path).unwrap();
    let failed: i64 = db
        .query_row(
            "SELECT count(*) FROM usage_history WHERE provider='codex' AND connection_id='cx-1'
         AND success=0 AND status='429' AND error_code='429' AND tokens_input=0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(failed, 1);
}
