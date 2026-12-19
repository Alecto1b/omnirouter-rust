use super::*;

async fn models(app: &Router) -> Vec<Value> {
    let (status, body) = call_json(
        app,
        "/v1/models?prefix=dual",
        "GET",
        "fixture-local-caller",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("DO-NOT-LEAK"));
    body["data"].as_array().unwrap().clone()
}

async fn chat(app: &Router, model: &str) -> (StatusCode, Value) {
    call_json(
        app,
        "/v1/chat/completions",
        "POST",
        "fixture-local-caller",
        json!({"model":model,"messages":[{"role":"user","content":"fixture"}]}),
    )
    .await
}

#[tokio::test]
async fn combo_scope_applies_before_pagination_and_dispatch() {
    let f = Fixture::node(false);
    let app = router(f.state(vec![retry::Behavior::new(ProviderKind::Codex, None)]));
    f.sql(r#"UPDATE api_keys SET catalog_scope='combos',allowed_combos='["combo/local-combo"]' WHERE id='any';
        INSERT INTO combos VALUES ('b','denied','{"models":["cx/safe-synced"]}',2,'2030','2030')"#);
    let rows = models(&app).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "local-combo");
    assert_eq!(rows[0]["owned_by"], "combo");
    assert_eq!(rows[0]["context_length"], 512);
    assert_eq!(chat(&app, "combo/denied").await.0, StatusCode::FORBIDDEN);
    assert_eq!(chat(&app, "local-combo").await.0, StatusCode::OK);
    f.sql("UPDATE api_keys SET allowed_combos='[]' WHERE id='any'");
    assert!(models(&app).await.is_empty());
    assert_eq!(chat(&app, "local-combo").await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn nested_combo_and_alias_follow_account_eligibility() {
    let f = Fixture::node(false);
    f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at)
        VALUES('kr-1','kiro','oauth','synthetic','2030','2030'),('a-1','antigravity','oauth','synthetic','2030','2030');
        INSERT INTO key_value VALUES('modelAliases','fast','"kr/fixture-sonnet"'),('modelAliases','private','"cx/private-one"');
        INSERT INTO combos VALUES ('b','nested','{"strategy":"priority","models":[{"kind":"combo-ref","comboName":"local-combo"},"fast"]}',2,'2030','2030'),
        ('c','inactive','{"isActive":false,"models":["fast"]}',3,'2030','2030'),
        ('d','pinned','{"models":[{"model":"cx/safe-synced","connectionId":"missing"}]}',4,'2030','2030'),
        ('e','loop','{"models":[{"kind":"combo-ref","comboName":"loop"}]}',5,'2030','2030')"#);
    let app = router(f.state(vec![
        retry::Behavior::new(ProviderKind::Codex, None),
        retry::Behavior::new(ProviderKind::Kiro, None),
        retry::Behavior::new(ProviderKind::Antigravity, None),
    ]));
    let rows = models(&app).await;
    for id in [
        "kr/fixture-sonnet",
        "kiro/fixture-sonnet",
        "antigravity/gemini-3.7-flash-high",
        "nested",
    ] {
        assert!(rows.iter().any(|row| row["id"] == id), "{id}");
    }
    for id in [
        "inactive",
        "pinned",
        "loop",
        "private",
        "cx/private-one",
        "cx/gpt-5.5",
    ] {
        assert!(!rows.iter().any(|row| row["id"] == id), "{id}");
        assert!(!chat(&app, id).await.0.is_success(), "{id}");
    }
    assert_eq!(chat(&app, "fast").await.0, StatusCode::OK);
    assert_eq!(chat(&app, "combo/nested").await.0, StatusCode::OK);
    f.sql("UPDATE provider_connections SET rate_limited_until='2999-01-01' WHERE id='cx-1'; UPDATE api_keys SET catalog_scope='combos' WHERE id='any'");
    let rows = models(&app).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "nested");
    assert_eq!(chat(&app, "nested").await.0, StatusCode::OK);
    f.sql("UPDATE provider_connections SET is_active=0 WHERE id='kr-1'");
    assert!(models(&app).await.is_empty());
    assert!(!chat(&app, "nested").await.0.is_success());
}

#[tokio::test]
async fn settings_aliases_rank_globs_without_bypassing_account_exclusions() {
    let f = Fixture::node(false);
    f.sql(
        r#"INSERT INTO key_value VALUES
        ('modelAliases','pi-x','"cx/private-one"'),
        ('modelAliases','cli-*','"cx/safe-synced"'),
        ('settings','modelAliases','{"pi-x":"cx/safe-synced","pi-block":"cx/private-one"}'),
        ('settings','wildcardAliases','[
            {"pattern":"pi-*","target":"cx/private-one"},
            {"pattern":"pi-?","target":"cx/safe-synced"},
            {"pattern":"pi-r*","target":"cx/safe-synced"},
            {"pattern":"pi-*c","target":"cx/private-one"},
            {"pattern":"cli-*","target":"cx/private-one"},
            {"pattern":"cli-prod-*","target":"cx/safe-synced"}
        ]');
        INSERT INTO combos VALUES ('b','via-pattern','{"models":["PI-7"]}',2,'2030','2030')"#,
    );
    let app = router(f.state(vec![retry::Behavior::new(ProviderKind::Codex, None)]));
    for name in ["pi-x", "PI-7", "pi-rc", "cli-prod-test", "via-pattern"] {
        assert_eq!(chat(&app, name).await.0, StatusCode::OK, "{name}");
    }
    for name in ["pi-11", "pi-block", "cli-test", "other/PI-7"] {
        assert!(!chat(&app, name).await.0.is_success(), "{name}");
    }
    f.sql("UPDATE api_keys SET blocked_models='[\"cx/safe-synced\"]' WHERE id='any'");
    assert!(!chat(&app, "PI-7").await.0.is_success());
}

#[tokio::test]
async fn synced_antigravity_tier_alias_prefers_high_but_yields_to_explicit_names() {
    let f = Fixture::node(false);
    f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at)
        VALUES('a-1','antigravity','oauth','synthetic','2030','2030');
        INSERT INTO key_value VALUES('syncedAvailableModels','antigravity:a-1','[{"id":"fixture-low"},{"id":"fixture-high"}]')"#);
    let app = router(f.state(vec![retry::Behavior::new(ProviderKind::Antigravity, None)]));
    assert_eq!(chat(&app, "fixture").await.0, StatusCode::OK);
    f.sql(r#"UPDATE provider_connections SET provider_specific_data='{"excludedModels":["fixture-high"]}' WHERE id='a-1'"#);
    assert!(!chat(&app, "fixture").await.0.is_success());
    f.sql(r#"INSERT INTO key_value VALUES('settings','modelAliases','{"fixture":"agy/fixture-low"}')"#);
    assert_eq!(chat(&app, "fixture").await.0, StatusCode::OK);
    f.sql("UPDATE provider_connections SET is_active=0 WHERE id='a-1'");
    assert!(!chat(&app, "fixture").await.0.is_success());
}

#[tokio::test]
async fn incompatible_synced_model_only_excludes_its_own_connection() {
    let f = Fixture::node(false);
    f.sql(r#"UPDATE key_value SET value='[{"id":"gpt-5.6-sol","visibility":"hide","supportedInApi":false}]' WHERE key='codex:cx-1';"#);
    let app = router(f.state(vec![retry::Behavior::new(ProviderKind::Codex, None)]));
    assert!(!chat(&app, "cx/gpt-5.6-sol").await.0.is_success());
    f.sql(r#"INSERT INTO provider_connections(id,provider,auth_type,access_token,created_at,updated_at)
        VALUES('cx-2','codex','oauth','synthetic','2030','2030')"#);
    assert_eq!(chat(&app, "cx/gpt-5.6-sol").await.0, StatusCode::OK);
    assert!(
        models(&app)
            .await
            .iter()
            .any(|row| row["id"] == "cx/gpt-5.6-sol")
    );
}

#[tokio::test]
async fn dual_codex_bare_ids_follow_sync_and_hidden_aliases() {
    let f = Fixture::node(false);
    f.sql(r#"UPDATE key_value SET value='["gpt-5.5","gpt-5.4-mini","gpt-6-astra"]' WHERE namespace='syncedAvailableModels';
        INSERT INTO key_value VALUES ('modelCompatOverrides','cx','[{"id":"gpt-6-astra","isHidden":true}]');
        UPDATE api_keys SET catalog_scope='models' WHERE id='any'"#);
    let app = router(f.state(vec![retry::Behavior::new(ProviderKind::Codex, None)]));
    let rows = models(&app).await;
    let bare = rows.iter().find(|row| row["id"] == "gpt-5.5").unwrap();
    assert_eq!(bare["parent"], "codex/gpt-5.5");
    assert_eq!(rows.len(), 3);
    assert!(!chat(&app, "cx/gpt-6-astra").await.0.is_success());
}
