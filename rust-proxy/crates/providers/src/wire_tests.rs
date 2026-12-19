//! Local HTTP contract fixtures, not replayed account data. The same executors
//! and Reqwest builders used by the server hit an ephemeral loopback port.
use super::{antigravity::AntigravityProvider, codex::CodexProvider, kiro::KiroProvider};
use futures_util::StreamExt;
use omniroute_core::types::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::mpsc::{self, Receiver},
    time::Duration,
};
struct Reply {
    status: u16,
    mime: &'static str,
    extra: &'static str,
    bytes: Vec<u8>,
}
impl Reply {
    fn bytes(mime: &'static str, bytes: Vec<u8>) -> Self {
        Self {
            status: 200,
            mime,
            extra: "",
            bytes,
        }
    }
    fn json(v: Value) -> Self {
        Self::bytes("application/json", v.to_string().into_bytes())
    }
    fn sse(events: &[Value]) -> Self {
        Self::bytes(
            "text/event-stream; charset=utf-8",
            events
                .iter()
                .map(|v| format!("data: {v}\r\n\r\n"))
                .collect::<String>()
                .into_bytes(),
        )
    }
    fn status(s: u16, extra: &'static str) -> Self {
        Self {
            status: s,
            extra,
            ..Self::json(json!({"unpublishable":"fixture-private-error"}))
        }
    }
}
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}
impl Seen {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}
fn listener(replies: Vec<Reply>) -> (String, Receiver<Seen>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for reply in replies {
            let (mut io, _) = socket.accept().unwrap();
            io.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&io);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut h = HashMap::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    h.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let mut bytes = vec![
                0;
                h.get("content-length")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0)
            ];
            reader.read_exact(&mut bytes).unwrap();
            let seen = Seen {
                path: first.split_whitespace().nth(1).unwrap().into(),
                headers: h,
                body: bytes,
            };
            if tx.send(seen).is_err() {
                return;
            }
            write!(io,"HTTP/1.1 {} Fixture\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",reply.status,reply.mime,reply.bytes.len(),reply.extra).unwrap();
            for b in reply.bytes.chunks(7) {
                if io.write_all(b).is_err() {
                    break;
                }
            }
        }
    });
    (url, rx)
}
fn take(rx: &Receiver<Seen>) -> Seen {
    rx.recv_timeout(Duration::from_secs(3)).unwrap()
}
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}
fn conn(k: ProviderKind) -> ProviderConnection {
    ProviderConnection {
        id: format!("fixture-{}", k.as_str()),
        provider: k,
        auth_type: None,
        name: None,
        priority: 0,
        is_active: true,
        access_token: Some(Secret::new("fixture-access")),
        refresh_token: Some(Secret::new("fixture +/refresh")),
        expires_at: None,
        project_id: Some("fixture-project".into()),
        provider_specific_data: serde_json::from_value(
            json!({"clientId":"fixture-client","accountId":"fixture-tenant"}),
        )
        .unwrap(),
        rate_limited_until: None,
        backoff_level: 0,
        last_used_at: None,
    }
}
fn prompt() -> ChatCompletionRequest {
    serde_json::from_value(json!({"model":"fixture/alias","messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}],
    "baseUrl":"https://other.invalid","project":"wrong","history_scope":"untrusted"})).unwrap()
}
fn responses() -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Héllo"}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call-a","name":"echo"}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"x\":"}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"2}"}),
        json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"Héllo"}]},
        {"type":"function_call","call_id":"call-a","name":"echo","arguments":"{\"x\":2}"}],"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}}}),
    ]
}
#[tokio::test]
async fn codex_translates_http_both_directions_json_and_stream_without_duplicates() {
    let untyped = Reply {
        mime: "",
        ..Reply::sse(&responses())
    };
    let (url, seen) = listener(vec![Reply::sse(&responses()), untyped]);
    let p = CodexProvider::fixture(client(), &url);
    let c = conn(p.kind());
    let mut req = prompt();
    let ProviderResponse::Json(r) = p.execute(&c, "gpt-fixture-high", &req).await.unwrap() else {
        panic!()
    };
    assert_eq!(r.model, "fixture/alias");
    let choice = &r.choices[0];
    assert_eq!(choice.message.content.as_deref(), Some("Héllo"));
    assert_eq!(
        choice.message.tool_calls.as_ref().unwrap()[0]
            .function
            .arguments,
        "{\"x\":2}"
    );
    assert_eq!(choice.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(r.usage.unwrap().total_tokens, 8);
    let wire = take(&seen);
    assert_eq!(wire.path, "/responses");
    assert_eq!(wire.headers["chatgpt-account-id"], "fixture-tenant");
    assert_eq!(wire.headers["authorization"], "Bearer fixture-access");
    let b = wire.json();
    assert_eq!(b["model"], "gpt-fixture");
    assert_eq!(b["reasoning"]["effort"], "high");
    assert_eq!(b["stream"], true);
    assert_eq!(b["store"], false);
    assert!(b.get("baseUrl").is_none());
    assert_eq!(b["instructions"], "be brief");
    req.stream = true;
    let ProviderResponse::Stream(s) = p.execute(&c, "gpt-fixture", &req).await.unwrap() else {
        panic!()
    };
    let got = s
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(got.last().unwrap().usage.as_ref().unwrap().total_tokens, 8);
    assert_eq!(
        got.iter()
            .flat_map(|x| &x.choices)
            .filter(|x| x.delta.content.is_some())
            .count(),
        1
    );
    assert_eq!(got[0].choices[0].delta.role, Some(Role::Assistant));
}
#[tokio::test]
async fn codex_cache_prefers_explicit_key_then_session_then_conversation() {
    let cases = [
        (json!({"prompt_cache_key":"key","session_id":"s"}), "key"),
        (json!({"session_id":" s ","conversation_id":"c"}), "s"),
        (json!({"conversation_id":"c"}), "c"),
        (json!({"session_id":"invalid\nvalue"}), "fixture-tenant"),
    ];
    let (url, seen) = listener(cases.iter().map(|_| Reply::sse(&responses())).collect());
    let provider = CodexProvider::fixture(client(), &url);
    for (extra, expected) in cases {
        let mut request = prompt();
        request.extra.extend(extra.as_object().unwrap().clone());
        provider
            .execute(&conn(provider.kind()), "fixture", &request)
            .await
            .unwrap();
        let wire = take(&seen);
        assert_eq!(wire.headers["session_id"], "fixture-tenant");
        let body = wire.json();
        assert_eq!(body["prompt_cache_key"], expected);
        assert!(body.get("session_id").is_none() && body.get("conversation_id").is_none());
    }
}

#[tokio::test]
async fn codex_workspace_binding_does_not_become_an_invalid_cache_identity() {
    let (url, seen) = listener(vec![Reply::sse(&responses())]);
    let provider = CodexProvider::fixture(client(), &url);
    let mut connection = conn(provider.kind());
    connection
        .provider_specific_data
        .insert("workspaceId".into(), json!("fixture workspace"));
    provider
        .execute(&connection, "fixture", &prompt())
        .await
        .unwrap();
    let wire = take(&seen);
    assert_eq!(wire.headers["chatgpt-account-id"], "fixture workspace");
    assert!(!wire.headers.contains_key("session_id"));
    assert!(wire.json().get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn diagnostics_keep_status_without_provider_or_oauth_payloads() {
    #[derive(Clone, Default)]
    struct Logs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let (url, _seen) = listener(vec![
        Reply::status(403, ""),
        Reply::sse(&[
            json!({"type":"response.failed","error":{"message":"fixture-private-error quota"}}),
        ]),
        Reply::status(401, ""),
    ]);
    let provider = CodexProvider::fixture(client(), &url);
    let connection = conn(provider.kind());
    for status in [403, 429] {
        let result = provider.execute(&connection, "fixture", &prompt()).await;
        assert_eq!(result.err().unwrap().client_status().as_u16(), status);
    }
    assert!(provider.refresh(&connection).await.is_err());
    let captured = logs.0.lock().unwrap();
    let output = std::str::from_utf8(&captured).unwrap();
    assert!(output.contains("403") && output.contains("401"));
    assert!(!output.contains("fixture-"));
}
#[tokio::test]
async fn codex_rejects_truncated_and_failed_stream_without_sending_error_body() {
    let (url, seen) = listener(vec![
        Reply::sse(&responses()[..1]),
        Reply::sse(&[json!({"type":"response.failed","error":"fixture-private-error"})]),
        Reply::status(401, ""),
    ]);
    let p = CodexProvider::fixture(client(), &url);
    for expected in [502, 502, 401] {
        let e = p
            .execute(&conn(p.kind()), "fixture", &prompt())
            .await
            .err()
            .unwrap();
        assert_eq!(e.client_status().as_u16(), expected);
        assert!(!e.to_string().contains("fixture-private-error"));
        take(&seen);
    }
}
#[tokio::test]
async fn oauth_rotations_are_exactly_one_grant_and_never_disclose_errors() {
    let (url, seen) = listener(vec![
        Reply::json(
            json!({"access_token":"fixture-new","refresh_token":"fixture-rotated","expires_in":900}),
        ),
        Reply::status(401, ""),
        Reply::json(json!({"access_token":"fixture-google","expires_in":3600})),
        Reply::json(
            json!({"accessToken":"fixture-kiro","refreshToken":"fixture-rotated","expiresIn":720}),
        ),
    ]);
    let p = CodexProvider::fixture(client(), &url);
    let c = conn(p.kind());
    let r = p.refresh(&c).await.unwrap();
    assert_eq!(r.refresh_token.unwrap().expose(), "fixture-rotated");
    assert!(r.expires_at.is_some());
    let w = take(&seen);
    assert_eq!(w.path, "/token");
    assert_eq!(
        std::str::from_utf8(&w.body).unwrap(),
        "grant_type=refresh_token&refresh_token=fixture+%2B%2Frefresh&client_id=fixture-client"
    );
    assert!(
        !p.refresh(&c)
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture-private-error")
    );
    take(&seen);
    let p = AntigravityProvider::fixture(client(), &url);
    let r = p.refresh(&conn(p.kind())).await.unwrap();
    assert!(r.refresh_token.is_none());
    assert_eq!(take(&seen).path, "/token");
    let p = KiroProvider::fixture(client(), &url);
    let mut c = conn(p.kind());
    c.provider_specific_data
        .insert("authMethod".into(), json!("imported"));
    let r = p.refresh(&c).await.unwrap();
    assert_eq!(r.access_token.expose(), "fixture-kiro");
    let w = take(&seen);
    assert_eq!(w.path, "/refreshToken");
    assert_eq!(w.json(), json!({"refreshToken":"fixture +/refresh"}));
}
fn frame(kind: &str, payload: Value) -> Vec<u8> {
    let mut h = vec![];
    for (k, v) in [(":message-type", "event"), (":event-type", kind)] {
        h.push(k.len() as u8);
        h.extend_from_slice(k.as_bytes());
        h.push(7);
        h.extend_from_slice(&(v.len() as u16).to_be_bytes());
        h.extend_from_slice(v.as_bytes());
    }
    let p = serde_json::to_vec(&payload).unwrap();
    let mut buf = vec![];
    buf.extend_from_slice(&((16 + h.len() + p.len()) as u32).to_be_bytes());
    buf.extend_from_slice(&(h.len() as u32).to_be_bytes());
    buf.extend_from_slice(&crc32fast::hash(&buf).to_be_bytes());
    buf.extend(h);
    buf.extend(p);
    buf.extend_from_slice(&crc32fast::hash(&buf).to_be_bytes());
    buf
}
fn aws() -> Reply {
    Reply::bytes(
        "application/vnd.amazon.eventstream",
        [
            frame("assistantResponseEvent", json!({"content":"hello"})),
            frame(
                "metadataEvent",
                json!({"usage":{"inputTokens":3,"outputTokens":2}}),
            ),
            frame("messageStopEvent", json!({"stopReason":"end_turn"})),
        ]
        .concat(),
    )
}
#[tokio::test]
async fn kiro_bounded_retry_and_scope_bound_public_history() {
    let (url, seen) = listener(vec![
        Reply::status(429, "Retry-After: 0\r\n"),
        aws(),
        aws(),
        aws(),
        Reply::status(429, "Retry-After: 42\r\n"),
        Reply::status(429, "Retry-After: 42\r\n"),
    ]);
    let p = KiroProvider::fixture(client(), &url);
    let c = conn(p.kind());
    let mut req = prompt();
    assert!(req.history_scope.is_none());
    req.history_scope = Some("scope-a".into());
    let ProviderResponse::Json(r) = p.execute(&c, "m", &req).await.unwrap() else {
        panic!()
    };
    assert_eq!(r.choices[0].message.content.as_deref(), Some("hello"));
    assert_eq!(r.usage.unwrap().prompt_tokens, 3);
    let first = take(&seen);
    let second = take(&seen);
    assert_ne!(
        first.headers["amz-sdk-invocation-id"],
        second.headers["amz-sdk-invocation-id"]
    );
    assert_eq!(first.json(), second.json());
    let b = first.json();
    let id = &b["conversationState"]["conversationId"];
    assert!(
        b.pointer("/conversationState/currentMessage/userInputMessage/content")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("be brief")
    );
    req.messages
        .push(serde_json::from_value(json!({"role":"assistant","content":"hello"})).unwrap());
    req.messages
        .push(serde_json::from_value(json!({"role":"user","content":"next"})).unwrap());
    p.execute(&c, "m", &req).await.unwrap();
    let same = take(&seen);
    assert_eq!(&same.json()["conversationState"]["conversationId"], id);
    req.history_scope = Some("scope-b".into());
    p.execute(&c, "m", &req).await.unwrap();
    assert_ne!(
        &take(&seen).json()["conversationState"]["conversationId"],
        id
    );
    let e = p.execute(&c, "m", &req).await.err().unwrap();
    assert_eq!(e.client_status().as_u16(), 429);
    assert_eq!(e.retry_after(), Some(Duration::from_secs(42)));
    let (a, b) = (take(&seen), take(&seen));
    assert_ne!(
        a.headers["amz-sdk-invocation-id"],
        b.headers["amz-sdk-invocation-id"]
    );
}
#[tokio::test]
async fn kiro_corrupt_crc_and_missing_terminal_never_succeed() {
    let mut bad = aws();
    bad.bytes[8] ^= 1;
    let truncated = Reply::bytes(
        "application/vnd.amazon.eventstream",
        frame("assistantResponseEvent", json!({"content":"partial"})),
    );
    let (url, seen) = listener(vec![bad, truncated]);
    let p = KiroProvider::fixture(client(), &url);
    for _ in 0..2 {
        assert!(p.execute(&conn(p.kind()), "m", &prompt()).await.is_err());
        take(&seen);
    }
}
#[tokio::test]
async fn kiro_quota_guard_distinguishes_missing_usage_transient_failure_and_payment_exhaustion() {
    let (url, seen) = listener(vec![
        Reply::status(402, ""),
        Reply::json(json!({"usageBreakdownList":[]})),
        Reply::status(429, "Retry-After: 0\r\n"),
    ]);
    let p = KiroProvider::fixture(client(), &url);
    let c = conn(p.kind());
    assert!(p.fixture_check_quota(&c, &url).await.unwrap());
    let w = take(&seen);
    assert_eq!(
        w.headers["x-amz-target"],
        "AmazonCodeWhispererService.GetUsageLimits"
    );
    assert_eq!(w.json()["resourceType"], "AGENTIC_REQUEST");
    assert!(!p.fixture_check_quota(&c, &url).await.unwrap());
    take(&seen);
    assert!(p.fixture_check_quota(&c, &url).await.is_err());
    take(&seen);
}
#[tokio::test]
async fn cloud_code_prefers_rpc_retry_info_over_quota_metadata() {
    let cases = [
        ("2m", 120000),
        ("2h", 7200000),
        ("1m3.4567s", 63457),
        ("0s", 120000),
    ];
    let (url, seen) = listener(
        cases
            .iter()
            .map(|(delay, _)| Reply {
                status: 429,
                ..Reply::json(json!({"error":{"details":[
                    {"@type":"google.rpc.ErrorInfo","metadata":{"quotaResetDelay":"120s"}},
                    {"@type":"google.rpc.RetryInfo","retryDelay":delay}
                ]}}))
            })
            .collect(),
    );
    let provider = AntigravityProvider::fixture(client(), &url);
    for (_, ms) in cases {
        let error = provider
            .execute(&conn(provider.kind()), "gemini-fixture", &prompt())
            .await
            .err()
            .unwrap();
        assert_eq!(error.retry_after(), Some(Duration::from_millis(ms)));
        take(&seen);
    }
}

#[tokio::test]
async fn cloud_code_distinguishes_quota_from_burst_without_disclosing_body() {
    use omniroute_core::error::UpstreamClass;
    let cases = [
        ("Individual quota reached", UpstreamClass::Quota),
        (
            "Quota exhausted, reset after 0s",
            UpstreamClass::RateLimited,
        ),
        ("Too many requests per minute", UpstreamClass::RateLimited),
    ];
    let (url, seen) = listener(
        cases
            .iter()
            .map(|(message, _)| Reply {
                status: 429,
                ..Reply::json(
                    json!({"error":{"message":message,"details":[{"retryDelay":"3.5s"}]}}),
                )
            })
            .collect(),
    );
    let p = AntigravityProvider::fixture(client(), &url);
    for (message, expected) in cases {
        let error = p
            .execute(&conn(p.kind()), "gemini-fixture", &prompt())
            .await
            .err()
            .unwrap();
        assert_eq!(error.class(), expected);
        assert_eq!(error.retry_after(), Some(Duration::from_millis(3500)));
        assert!(!error.to_string().contains(message));
        take(&seen);
    }
}
fn history_call(id: &str, name: &str) -> Value {
    json!({"type":"function","id":id,"function":{"name":name,"arguments":"{}"}})
}

#[tokio::test]
async fn cloud_code_pairs_parallel_results_in_call_order_and_reserves_later_ids() {
    let (url, seen) = listener(vec![Reply::sse(&[
        json!({"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}),
    ])]);
    let provider = AntigravityProvider::fixture(client(), &url);
    let req = serde_json::from_value(json!({"model":"fixture","messages":[
        {"role":"user","content":"read"},
        {"role":"assistant","tool_calls":[history_call("a","read"),history_call("cancelled","skip"),history_call("b","list")]},
        {"role":"tool","tool_call_id":"b","content":"second"},
        {"role":"tool","tool_call_id":"a","content":"{\"x\":1}"},
        {"role":"assistant","tool_calls":[history_call("a","write"),history_call("a_occ2","move")]},
        {"role":"tool","tool_call_id":"a","content":"third"},
        {"role":"tool","tool_call_id":"a_occ2","content":"fourth"}
    ]})).unwrap();
    provider
        .execute(&conn(provider.kind()), "gemini-fixture", &req)
        .await
        .unwrap();
    let wire = take(&seen).json();
    let turns = &wire["request"]["contents"];
    for (index, ids) in [(1, ["a", "b"]), (3, ["a_occ3", "a_occ2"])] {
        assert_eq!(turns[index]["parts"].as_array().unwrap().len(), 2);
        for (slot, id) in ids.iter().enumerate() {
            let call = &turns[index]["parts"][slot]["functionCall"];
            let output = &turns[index + 1]["parts"][slot]["functionResponse"];
            assert_eq!(call["id"], *id);
            assert_eq!(output["id"], *id);
            assert_eq!(output["name"], call["name"]);
        }
    }
    assert_eq!(
        turns[2]["parts"][0]["functionResponse"]["response"]["result"],
        "{\"x\":1}"
    );
    assert_eq!(
        turns[4]["parts"][0]["functionResponse"]["response"]["result"],
        "third"
    );
}

#[tokio::test]
async fn cloud_code_replays_signatures_only_within_the_same_key() {
    let signed = json!({"response":{"candidates":[{"content":{"parts":[{"functionCall":{"id":"a","name":"read","args":{}},"thoughtSignature":"fixture-signature"}]},"finishReason":"STOP"}]}});
    let ok = json!({"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}});
    let (url, seen) = listener(vec![
        Reply::sse(&[signed]),
        Reply::sse(std::slice::from_ref(&ok)),
        Reply::sse(&[ok]),
    ]);
    let provider = AntigravityProvider::fixture(client(), &url);
    let mut req = prompt();
    req.history_scope = Some("key-a".into());
    provider
        .execute(&conn(provider.kind()), "gemini-fixture", &req)
        .await
        .unwrap();
    take(&seen);
    req.messages.extend(
        serde_json::from_value::<Vec<ChatMessage>>(json!([
            {"role":"assistant","tool_calls":[history_call("a","read")]},
            {"role":"tool","tool_call_id":"a","content":"result"}
        ]))
        .unwrap(),
    );
    for scope in ["key-a", "key-b"] {
        req.history_scope = Some(scope.into());
        provider
            .execute(&conn(provider.kind()), "gemini-fixture", &req)
            .await
            .unwrap();
        let wire = take(&seen).json();
        let signature = &wire["request"]["contents"][1]["parts"][0]["thoughtSignature"];
        assert_eq!(signature == "fixture-signature", scope == "key-a");
        if scope == "key-b"
            && std::env::var("ANTIGRAVITY_ALLOW_SIGNATURE_BYPASS").as_deref() == Ok("0")
        {
            assert!(signature.is_null());
        }
    }
}

#[tokio::test]
async fn cloud_code_rejects_overlapping_tool_ids_before_sending() {
    let (url, seen) = listener(vec![Reply::status(500, "")]);
    let provider = AntigravityProvider::fixture(client(), &url);
    let req = serde_json::from_value(json!({"model":"fixture","messages":[
        {"role":"user","content":"read"},
        {"role":"assistant","tool_calls":[history_call("a","read"),history_call("a","list")]},
        {"role":"tool","tool_call_id":"a","content":"result"}
    ]}))
    .unwrap();
    let err = provider
        .execute(&conn(provider.kind()), "gemini-fixture", &req)
        .await
        .err()
        .unwrap();
    assert_eq!(err.client_status().as_u16(), 400);
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn kiro_late_results_become_text_instead_of_reusing_an_older_call() {
    let (url, seen) = listener(vec![aws()]);
    let provider = KiroProvider::fixture(client(), &url);
    let req = serde_json::from_value(json!({"model":"fixture","messages":[
        {"role":"user","content":"read"},
        {"role":"assistant","tool_calls":[history_call("a","read")]},
        {"role":"tool","tool_call_id":"a","content":"first"},
        {"role":"assistant","content":"done"},
        {"role":"tool","tool_call_id":"a","content":"late"}
    ]}))
    .unwrap();
    provider
        .execute(&conn(provider.kind()), "claude-sonnet-5", &req)
        .await
        .unwrap();
    let wire = take(&seen).json();
    let state = &wire["conversationState"];
    assert_eq!(
        state["history"][2]["userInputMessage"]["userInputMessageContext"]["toolResults"][0]["toolUseId"],
        "a"
    );
    let current = &state["currentMessage"]["userInputMessage"];
    assert_eq!(current["content"], "[Tool Result (a)]\nlate");
    assert!(
        current["userInputMessageContext"]
            .get("toolResults")
            .is_none()
    );
}

#[tokio::test]
async fn cloud_code_envelope_and_native_function_are_preserved_without_private_parts() {
    let reply = Reply::sse(&[
        json!({"response":{"candidates":[{"content":{"parts":[{"thought":true,"text":"thought"},{"text":"visible"},{"functionCall":{"name":"lookup","args":{"city":"Banjarmasin"}}}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2,"thoughtsTokenCount":1,"totalTokenCount":7}}}),
    ]);
    let (url, seen) = listener(vec![reply]);
    let p = AntigravityProvider::fixture(client(), &url);
    let c = conn(p.kind());
    let mut req = prompt();
    req.tools=Some(vec![serde_json::from_value(json!({"type":"function","function":{"name":"lookup","parameters":{"type":"object","additionalProperties":false,"properties":{"city":{"type":"string"}}}}})).unwrap()]);
    let ProviderResponse::Json(r) = p.execute(&c, "gemini-fixture", &req).await.unwrap() else {
        panic!()
    };
    let ch = &r.choices[0];
    assert_eq!(ch.message.content.as_deref(), Some("visible"));
    assert_eq!(ch.message.reasoning_content.as_deref(), Some("thought"));
    assert_eq!(ch.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(
        ch.message.tool_calls.as_ref().unwrap()[0].function.name,
        "lookup"
    );
    assert_eq!(r.usage.unwrap().completion_tokens, 3);
    let w = take(&seen);
    assert_eq!(w.path, "/v1internal:streamGenerateContent?alt=sse");
    assert!(!w.headers.contains_key("x-goog-user-project"));
    let b = w.json();
    assert_eq!(b["project"], "fixture-project");
    assert_eq!(
        b.pointer("/request/contents/0/parts/0/text"),
        Some(&json!("be brief"))
    );
    assert_eq!(b["request"]["systemInstruction"]["role"], "system");
    assert_eq!(
        b.pointer("/request/tools/0/functionDeclarations/0/parameters/properties/city/type"),
        Some(&json!("string"))
    );
    assert!(
        b.pointer("/request/tools/0/functionDeclarations/0/parameters/additionalProperties")
            .is_none()
    );
}

#[tokio::test]
async fn reasoning_summary_is_requested_with_effort_and_forwarded() {
    let events = [
        json!({"type":"response.reasoning_text.delta","delta":"private fixture"}),
        json!({"type":"response.reasoning_summary_text.delta","delta":"public summary"}),
        json!({"type":"response.output_text.done","text":"answer","output_index":0}),
        json!({"type":"response.completed","response":{"output":[]}}),
    ];
    let (url, seen) = listener(vec![Reply::sse(&events), Reply::sse(&events)]);
    let p = CodexProvider::fixture(client(), &url);
    let mut req = prompt();
    for effort in [None, Some(ReasoningEffort::Low)] {
        req.reasoning_effort = effort;
        let ProviderResponse::Json(r) = p.execute(&conn(p.kind()), "fixture", &req).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(r.choices[0].message.content.as_deref(), Some("answer"));
        assert_eq!(
            r.choices[0].message.reasoning_content.as_deref(),
            Some("private fixturepublic summary")
        );
        assert_eq!(
            take(&seen).json().pointer("/reasoning/summary"),
            effort.map(|_| json!("auto")).as_ref()
        );
    }
}
#[tokio::test]
async fn parity_kiro_never_publishes_incomplete_tool_wrappers() {
    let frames = [
        frame("assistantResponseEvent", json!({"content":"partial"})),
        frame(
            "toolUseEvent",
            json!({"name":"tool_call","toolUseId":"a","input":"{\"name\":\"read\""}),
        ),
        frame("messageStopEvent", json!({})),
    ]
    .concat();
    let (url, seen) = listener(vec![Reply::bytes(
        "application/vnd.amazon.eventstream",
        frames,
    )]);
    let p = KiroProvider::fixture(client(), &url);
    let mut req = prompt();
    req.stream = true;
    let ProviderResponse::Stream(s) = p.execute(&conn(p.kind()), "m", &req).await.unwrap() else {
        panic!()
    };
    let chunks = s.collect::<Vec<_>>().await;
    take(&seen);
    assert!(chunks.last().unwrap().is_err());
    assert!(
        chunks
            .iter()
            .flatten()
            .flat_map(|c| &c.choices)
            .all(|c| c.delta.tool_calls.is_none() && c.finish_reason.is_none())
    );
}

#[tokio::test]
async fn parity_kiro_buffers_wrappers_while_direct_calls_stream() {
    let frames = [
        frame(
            "toolUseEvent",
            json!({"name":"tool_call","toolUseId":"a","input":"{\"name\":\"read\""}),
        ),
        frame(
            "toolUseEvent",
            json!({"name":"list","toolUseId":"b","input":{}}),
        ),
        frame(
            "toolUseEvent",
            json!({"name":"tool_call","toolUseId":"a","input":",\"arguments\":{}}"}),
        ),
        frame("messageStopEvent", json!({})),
    ]
    .concat();
    let (url, seen) = listener(vec![Reply::bytes(
        "application/vnd.amazon.eventstream",
        frames,
    )]);
    let p = KiroProvider::fixture(client(), &url);
    let ProviderResponse::Json(r) = p.execute(&conn(p.kind()), "m", &prompt()).await.unwrap()
    else {
        panic!()
    };
    take(&seen);
    let calls = r.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["b", "a"]
    );
    assert_eq!(calls[1].function.name, "tool_call");
    assert_eq!(
        serde_json::from_str::<Value>(&calls[1].function.arguments).unwrap(),
        json!({"name":"read","arguments":{}})
    );
}

#[tokio::test]
async fn parity_kiro_parallel_calls_keep_arguments_and_cache_usage_separate() {
    let frames = [
        frame(
            "reasoningContentEvent",
            json!({"reasoningText":{"text":"plan"}}),
        ),
        frame(
            "toolUseEvent",
            json!([
                {"toolUseId":"a","name":"read","input":"{\"file\":"},
                {"toolUseId":"b","name":"read","input":{"file":"draft"}}
            ]),
        ),
        frame(
            "toolUseEvent",
            json!({"toolUseId":"a","name":"read","input":"\"one\"}"}),
        ),
        frame(
            "toolUseEvent",
            json!({"toolUseId":"b","name":"read","input":{"file":"two"}}),
        ),
        frame("messageStopEvent", json!({})),
        frame("metricsEvent", json!({"inputTokens":17,"outputTokens":3})),
        frame(
            "metadataEvent",
            json!({"usage":{"cache_read_input_tokens":8}}),
        ),
    ]
    .concat();
    let (url, seen) = listener(vec![Reply::bytes(
        "application/vnd.amazon.eventstream",
        frames,
    )]);
    let p = KiroProvider::fixture(client(), &url);
    let mut req = prompt();
    req.stream = true;
    let ProviderResponse::Stream(s) = p.execute(&conn(p.kind()), "m", &req).await.unwrap() else {
        panic!()
    };
    let chunks: Vec<_> = s.map(|c| c.unwrap()).collect().await;
    take(&seen);
    let choices: Vec<_> = chunks.iter().flat_map(|c| &c.choices).collect();
    assert_eq!(choices[1].delta.reasoning_content.as_deref(), Some("plan"));
    let calls: Vec<_> = choices
        .iter()
        .flat_map(|c| c.delta.tool_calls.iter().flatten())
        .collect();
    for (index, id, file) in [(0, "a", "one"), (1, "b", "two")] {
        let parts: Vec<_> = calls.iter().filter(|c| c.index == index).collect();
        assert_eq!(
            parts
                .iter()
                .filter_map(|c| c.id.as_deref())
                .collect::<Vec<_>>(),
            [id]
        );
        let args: String = parts
            .iter()
            .filter_map(|c| c.function.as_ref()?.arguments.as_deref())
            .collect();
        assert_eq!(
            serde_json::from_str::<Value>(&args).unwrap(),
            json!({"file":file})
        );
    }
    assert_eq!(
        choices.last().unwrap().finish_reason,
        Some(FinishReason::ToolCalls)
    );
    assert_eq!(chunks.iter().filter(|c| c.usage.is_some()).count(), 1);
    let usage = chunks.last().unwrap().usage.as_ref().unwrap();
    assert_eq!(usage.total_tokens, 20);
    assert_eq!(
        usage.prompt_tokens_details.as_ref().unwrap().cached_tokens,
        8
    );
}

#[tokio::test]
async fn parity_kiro_estimates_use_context_window_and_utf16_content_only() {
    let frames = [
        frame(
            "reasoningContentEvent",
            json!({"reasoningText":{"text":"native reasoning"}}),
        ),
        frame(
            "assistantResponseEvent",
            json!({"content":"日本語の回答です"}),
        ),
        frame(
            "metadataEvent",
            json!({"usage":{"cacheReadInputTokens":14}}),
        ),
        frame("contextUsageEvent", json!({"contextUsagePercentage":1})),
        frame("meteringEvent", json!({})),
    ]
    .concat();
    let (url, seen) = listener(vec![Reply::bytes(
        "application/vnd.amazon.eventstream",
        frames,
    )]);
    let p = KiroProvider::fixture(client(), &url);
    let ProviderResponse::Json(r) = p
        .execute(&conn(p.kind()), "claude-sonnet-5", &prompt())
        .await
        .unwrap()
    else {
        panic!()
    };
    take(&seen);
    let usage = r.usage.unwrap();
    assert_eq!((usage.total_tokens, usage.completion_tokens), (10000, 2));
    assert_eq!(usage.prompt_tokens_details.unwrap().cached_tokens, 14);
}

#[tokio::test]
async fn parity_cloud_code_parallel_tools_thought_and_outer_usage_survive_length_stop() {
    let (url, seen) = listener(vec![Reply::sse(&[
        json!({"response":{"candidates":[{"content":{"parts":[
            {"thought":true,"text":"plan","thoughtSignature":"private","functionCall":{"id":"a","name":"read","args":{"file":1}}},
            {"functionCall":{"id":"b","name":"read","args":"{\"file\":2}"}}
        ]},"finishReason":"MAX_TOKENS"}]},"usageMetadata":{"promptTokenCount":10,"thoughtsTokenCount":2,"totalTokenCount":19}}),
    ])]);
    let p = AntigravityProvider::fixture(client(), &url);
    let ProviderResponse::Json(r) = p.execute(&conn(p.kind()), "m", &prompt()).await.unwrap()
    else {
        panic!()
    };
    take(&seen);
    let choice = &r.choices[0];
    assert_eq!(choice.finish_reason, Some(FinishReason::Length));
    assert!(choice.message.content.is_none());
    let calls = choice.message.tool_calls.as_ref().unwrap();
    assert_eq!(
        calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(calls[1].function.arguments, r#"{"file":2}"#);
    assert_eq!(choice.message.reasoning_content.as_deref(), Some("plan"));
    let usage = r.usage.unwrap();
    assert_eq!(usage.completion_tokens, 9);
    assert_eq!(usage.completion_tokens_details.unwrap().reasoning_tokens, 2);
}

#[tokio::test]
async fn parity_cloud_code_rejects_truncated_usage_or_wrapped_error_after_candidate() {
    let replies = ["data: {\"usageMetadata\":", "data: {\"response\":{\"error\":{\"code\":503}}}\n\n"].map(|tail| {
        let mut reply = Reply::sse(&[json!({"response":{"candidates":[{"content":{"parts":[{"text":"partial"}]},"finishReason":"STOP"}]}})]);
        reply.bytes.extend_from_slice(tail.as_bytes());
        reply
    });
    let (url, seen) = listener(replies.into());
    let p = AntigravityProvider::fixture(client(), &url);
    let mut req = prompt();
    req.stream = true;
    for _ in 0..2 {
        let ProviderResponse::Stream(s) = p.execute(&conn(p.kind()), "m", &req).await.unwrap()
        else {
            panic!()
        };
        let chunks = s.collect::<Vec<_>>().await;
        take(&seen);
        assert!(chunks.last().unwrap().is_err());
        assert!(
            chunks
                .iter()
                .flatten()
                .flat_map(|c| &c.choices)
                .all(|c| c.finish_reason.is_none())
        );
    }
}

#[tokio::test]
async fn kiro_reasoning_events_become_reasoning_content() {
    let frames = [
        frame(
            "reasoningContentEvent",
            json!({"reasoningText":{"text":"plan"}}),
        ),
        frame(
            "reasoningContentEvent",
            json!({"reasoningText":{"signature":"sig"}}),
        ),
        frame("assistantResponseEvent", json!({"content":"ok"})),
        frame("messageStopEvent", json!({})),
    ]
    .concat();
    let (url, seen) = listener(vec![Reply::bytes(
        "application/vnd.amazon.eventstream",
        frames,
    )]);
    let p = KiroProvider::fixture(client(), &url);
    let ProviderResponse::Json(r) = p.execute(&conn(p.kind()), "m", &prompt()).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(r.choices[0].message.content.as_deref(), Some("ok"));
    assert_eq!(
        r.choices[0].message.reasoning_content.as_deref(),
        Some("plan")
    );
    take(&seen);
}
#[tokio::test]
async fn cloud_code_usage_only_tail_and_safety_stop_are_not_dropped() {
    let (url, seen) = listener(vec![
        Reply::sse(&[
            json!({"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}),
            json!({"response":{"usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":1,"totalTokenCount":9}}}),
        ]),
        Reply::sse(&[json!({"response":{"promptFeedback":{"blockReason":"SAFETY"}}})]),
    ]);
    let p = AntigravityProvider::fixture(client(), &url);
    let c = conn(p.kind());
    let mut req = prompt();
    req.stream = true;
    req.stream_options = Some(StreamOptions {
        include_usage: true,
    });
    let ProviderResponse::Stream(s) = p.execute(&c, "gemini-3.7-flash-low", &req).await.unwrap()
    else {
        panic!()
    };
    let chunks = s
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        chunks.last().unwrap().usage.as_ref().unwrap().total_tokens,
        9
    );
    assert_eq!(take(&seen).json()["model"], "gemini-3.7-flash-tiered");
    req.stream = false;
    let ProviderResponse::Json(r) = p.execute(&c, "m", &req).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        r.choices[0].finish_reason,
        Some(FinishReason::ContentFilter)
    );
    take(&seen);
}
#[tokio::test]
async fn oidc_refresh_reuses_the_existing_registration() {
    let (url, seen) = listener(vec![Reply::json(
        json!({"accessToken":"fixture-fresh","expiresIn":300}),
    )]);
    let p = KiroProvider::fixture(client(), &url);
    let mut c = conn(p.kind());
    c.provider_specific_data
        .insert("clientSecret".into(), json!("fixture-registration"));
    c.provider_specific_data
        .insert("authMethod".into(), json!("builder-id"));
    let r = p.refresh(&c).await.unwrap();
    assert!(r.refresh_token.is_none());
    let w = take(&seen);
    assert_eq!(
        w.json(),
        json!({"clientId":"fixture-client","clientSecret":"fixture-registration","refreshToken":"fixture +/refresh","grantType":"refresh_token"})
    );
    c.provider_specific_data
        .insert("authMethod".into(), json!("api_key"));
    assert!(p.refresh(&c).await.is_err());
}

#[tokio::test]
async fn kiro_signed_reasoning_is_replayed_and_dropped_after_a_signature_400() {
    let signed = Reply::bytes(
        "application/vnd.amazon.eventstream",
        [
            frame(
                "reasoningContentEvent",
                json!({"reasoningText":{"text":"plan","signature":"sig"}}),
            ),
            frame("assistantResponseEvent", json!({"content":"hello"})),
            frame("messageStopEvent", json!({})),
        ]
        .concat(),
    );
    let (url, seen) = listener(vec![
        signed,
        Reply {
            status: 400,
            ..Reply::json(json!({"message":"THINKING_SIGNATURE_INVALID"}))
        },
        aws(),
    ]);
    let p = KiroProvider::fixture(client(), &url);
    let c = conn(p.kind());
    let mut req = prompt();
    p.execute(&c, "claude-sonnet-5", &req).await.unwrap();
    take(&seen);
    req.messages
        .push(serde_json::from_value(json!({"role":"assistant","content":"hello"})).unwrap());
    req.messages
        .push(serde_json::from_value(json!({"role":"user","content":"next"})).unwrap());
    let ProviderResponse::Json(r) = p.execute(&c, "claude-sonnet-5", &req).await.unwrap() else {
        panic!()
    };
    assert_eq!(r.choices[0].message.content.as_deref(), Some("hello"));
    let replayed = take(&seen).json();
    let arm = "/conversationState/history/1/assistantResponseMessage/reasoningContent";
    assert_eq!(
        replayed.pointer(&format!("{arm}/reasoningText/signature")),
        Some(&json!("sig"))
    );
    assert!(take(&seen).json().pointer(arm).is_none());
}

#[tokio::test]
async fn zero_interval_quota_guard_never_sends_a_request() {
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{}", trap.local_addr().unwrap())).unwrap())
        .timeout(Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let path =
        std::env::temp_dir().join(format!("omni-native-guard-{}.sqlite", uuid::Uuid::new_v4()));
    std::fs::File::create_new(&path).unwrap();
    let db = omniroute_storage::Db::open(&path, None).unwrap();
    let guard = super::kiro::run_quota_guard(
        client,
        db,
        Duration::ZERO,
        tokio_util::sync::CancellationToken::new(),
    );
    tokio::time::timeout(Duration::from_secs(1), guard)
        .await
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
