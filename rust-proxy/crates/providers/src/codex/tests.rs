use super::CodexProvider;
use omniroute_core::types::*;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

fn connection(id: &str, settings: Value) -> ProviderConnection {
    ProviderConnection {
        id: id.into(),
        provider: ProviderKind::Codex,
        auth_type: Some("oauth".into()),
        name: None,
        priority: 0,
        is_active: true,
        access_token: Some(Secret::new("fixture")),
        refresh_token: None,
        expires_at: None,
        project_id: None,
        provider_specific_data: serde_json::from_value(settings).unwrap(),
        rate_limited_until: None,
        backoff_level: 0,
        last_used_at: None,
    }
}

fn fixture(count: usize) -> (CodexProvider, std::sync::mpsc::Receiver<(HeaderMap, Value)>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..count {
            let (mut io, _) = socket.accept().unwrap();
            io.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&io);
            let mut h = HeaderMap::new();
            for line in reader.by_ref().lines().skip(1) {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                let (k, v) = line.split_once(':').unwrap();
                h.append(
                    reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    v.trim().parse().unwrap(),
                );
            }
            let mut bytes = vec![0; h["content-length"].to_str().unwrap().parse().unwrap()];
            reader.read_exact(&mut bytes).unwrap();
            tx.send((h, serde_json::from_slice(&bytes).unwrap()))
                .unwrap();
            let data = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n";
            write!(io,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-codex-turn-state: minted\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",data.len()).unwrap();
        }
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    (CodexProvider::fixture(client, &url), rx)
}

#[tokio::test]
async fn codex_replay_preserves_order_and_only_disables_tools_for_an_inserted_declaration() {
    let (provider, rx) = fixture(3);
    let c = connection("acct", json!({}));
    let opaque = json!({"type":"compaction","encrypted_content":"opaque-fixture"});
    let search = json!({"type":"web_search_call","id":"ws_fixture","action":{"type":"search","query":"test"}});
    let preview = json!({"type":"web_search_preview_2025_03_11","search_context_size":"low"});
    for (web, declared) in [(false, false), (true, false), (true, true)] {
        let mut req: ChatCompletionRequest = serde_json::from_value(json!({"model":"fixture","messages":[
            {"role":"system","content":"rules"},{"role":"assistant","content":"before"},{"role":"user","content":"after"}],
            "tools":[{"type":"function","function":{"name":"run"}}],"tool_choice":"required"})).unwrap();
        let mut replay = CodexReplay::default();
        replay.before_message.push((2, opaque.clone()));
        if web {
            replay.before_message.push((2, search.clone()));
        }
        if declared {
            replay.web_tools.push(preview.clone());
        }
        req.codex_replay = Some(replay.into());
        assert!(
            !serde_json::to_string(&req)
                .unwrap()
                .contains("opaque-fixture")
        );
        assert!(!format!("{req:?}").contains("opaque-fixture"));
        provider.execute(&c, "fixture", &req).await.unwrap();
        let (_, b) = rx.recv().unwrap();
        let input = b["input"].as_array().unwrap();
        assert_eq!(input[0]["content"][0]["text"], "before");
        assert_eq!(input[1], opaque);
        assert_eq!(input.last().unwrap()["content"][0]["text"], "after");
        assert_eq!(b["tools"][0]["name"], "run");
        assert_eq!(b["tools"].as_array().unwrap().len(), 1 + usize::from(web));
        assert_eq!(
            b["tool_choice"],
            if web && !declared { "none" } else { "required" }
        );
        if web {
            assert_eq!(input[2], search);
            assert_eq!(
                b["tools"][1],
                if declared {
                    preview.clone()
                } else {
                    json!({"type":"web_search"})
                }
            );
        }
    }
}

#[tokio::test]
async fn opencode_seeded_modes_preserve_custom_cache_keys_and_gate_session_fields() {
    let (provider, rx) = fixture(6);
    for (mode, session, cache) in [
        ("session", true, "custom"),
        ("session", false, "custom"),
        ("session", false, ""),
        ("full", true, "pi:one"),
        ("device", true, "pi:one"),
        ("off", true, "pi:one"),
    ] {
        let seed = "11111111-2222-4333-8444-555555555555";
        let c = connection(
            "acct",
            json!({"workspaceId":"ws","codexFingerprintSeed":seed,"codexFingerprintMode":mode,"codexPromptCacheKeyScope":"thread"}),
        );
        let request: ChatCompletionRequest=serde_json::from_value(json!({"model":"fixture","messages":[{"role":"user","content":"hi"}],"prompt_cache_key":cache})).unwrap();
        let mut headers = HeaderMap::new();
        if session {
            headers.insert("session_id", "pi:one".parse().unwrap());
        }
        provider
            .execute_with_headers(&c, "fixture", &request, &headers)
            .await
            .unwrap();
        let (h, b) = rx.recv().unwrap();
        assert!(!b.to_string().contains(seed));
        assert_eq!(
            b["prompt_cache_key"],
            if cache.is_empty() { "ws" } else { cache }
        );
        if mode == "off" {
            assert_eq!(h["session_id"], "pi:one");
            assert!(b.get("client_metadata").is_none());
            continue;
        }
        assert_eq!(
            h["x-codex-installation-id"],
            "ccf545d0-aa40-4544-91ec-bc14fef9751a"
        );
        if mode == "device" || cache.is_empty() {
            assert_eq!(h["session_id"], "ws");
            assert!(!h.contains_key("thread-id"));
            assert!(!h.contains_key("x-codex-turn-metadata"));
            assert_eq!(b["client_metadata"].as_object().unwrap().len(), 1);
        } else {
            assert_eq!(h["session_id"], "8e565587-9c1a-4414-8b73-7cf31b97e9eb");
            if mode == "full" || !session {
                assert_eq!(h["thread-id"], h["session_id"]);
            } else {
                assert_eq!(h["thread-id"], "be12b092-2469-4cfc-8663-de9e4350b44f");
            }
            let turn: Value =
                serde_json::from_str(h["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
            assert!(turn.get("sandbox").is_none() && turn.get("thread_source").is_none());
        }
    }
}

#[tokio::test]
async fn pi_identity_matches_node_and_turn_state_never_crosses_accounts() {
    let (provider, rx) = fixture(3);
    let mut headers = HeaderMap::new();
    headers.insert("session-id", "pi:one".parse().unwrap());
    headers.insert("authorization", "untrusted".parse().unwrap());
    headers.insert(
        "x-codex-turn-metadata",
        r#"{"sandbox":"client"}"#.parse().unwrap(),
    );
    headers.insert("x-codex-turn-state", "minted".parse().unwrap());
    headers.insert(
        "user-agent",
        "codex_exec/0.191.1 (fixture)".parse().unwrap(),
    );
    let request: ChatCompletionRequest = serde_json::from_value(json!({"model":"fixture","messages":[{"role":"user","content":"hi"}],"prompt_cache_key":"pi:one","client_metadata":{"x-codex-turn-metadata":"{\"custom\":1}","x-codex-turn-state":"spoof"}})).unwrap();
    let mut turns = std::collections::HashSet::new();
    for (account, echo) in [("acct", false), ("acct", true), ("other", false)] {
        let c = connection(
            account,
            json!({"workspaceId":"ws","codexPromptCacheKeyScope":"thread"}),
        );
        provider
            .execute_with_headers(&c, "fixture", &request, &headers)
            .await
            .unwrap();
        let (h, b) = rx.recv().unwrap();
        assert_eq!(h["authorization"], "Bearer fixture");
        assert_eq!(h["version"], "0.191.1");
        assert_eq!(h.contains_key("x-codex-turn-state"), echo);
        assert_eq!(
            h["x-codex-installation-id"],
            "4e17f8d0-22db-4d2c-aca1-e72fea39d935"
        );
        assert_eq!(h["session_id"], h["session-id"]);
        if account == "acct" {
            assert_eq!(h["session_id"], "81511aa4-6a16-434d-bd99-70aa250bc061");
            assert_eq!(h["thread-id"], "f2378bce-1bdd-4a8a-9bd5-fadc4b2e2658");
        } else {
            assert_ne!(h["thread-id"], "f2378bce-1bdd-4a8a-9bd5-fadc4b2e2658");
        }
        let meta = &b["client_metadata"];
        assert!(meta.get("x-codex-turn-state").is_none());
        assert_eq!(meta["thread_id"], h["thread-id"].to_str().unwrap());
        assert_eq!(meta["thread_id"], b["prompt_cache_key"]);
        let turn: Value =
            serde_json::from_str(h["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        let nested: Value =
            serde_json::from_str(meta["x-codex-turn-metadata"].as_str().unwrap()).unwrap();
        assert_eq!(turn["sandbox"], "client");
        assert_eq!(nested["custom"], 1);
        assert_eq!(turn["turn_id"], meta["turn_id"]);
        assert_eq!(nested["turn_id"], meta["turn_id"]);
        assert_eq!(
            turn["turn_started_at_unix_ms"],
            nested["turn_started_at_unix_ms"]
        );
        assert!(turns.insert(turn["turn_id"].as_str().unwrap().to_owned()));
    }
}
