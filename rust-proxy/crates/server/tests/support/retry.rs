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
        f.sql("DELETE FROM key_value WHERE namespace='rustProviderCooldown';UPDATE provider_connections SET rate_limited_until=NULL;
            INSERT INTO domain_fallback_chains(model,chain) VALUES('cx/safe-synced','[{\"provider\":\"codex\"},{\"provider\":\"kiro\",\"enabled\":true,\"priority\":1}]')");
        let app = router(state);
        let (s, v) = call_json(&app, path, "POST", token, body("cx/safe-synced")).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(alternate.calls.lock().unwrap().len(), 1);
        assert_eq!(main.calls.lock().unwrap().len(), 2);
        f.sql("DELETE FROM key_value WHERE namespace='rustProviderCooldown';UPDATE provider_connections SET rate_limited_until=NULL;
            UPDATE api_keys SET allowed_connections='[\"cx-1\"]' WHERE id='any'");
        let (s, _) = call_json(&app, path, "POST", token, body("cx/safe-synced")).await;
        assert_eq!(s.as_u16(), code);
        assert_eq!(alternate.calls.lock().unwrap().len(), 1);
    }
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
