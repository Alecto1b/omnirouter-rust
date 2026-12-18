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
    let (url, seen) = listener(vec![Reply::sse(&responses()), Reply::sse(&responses())]);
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
    req.stream_options = Some(StreamOptions {
        include_usage: true,
    });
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
    take(&seen);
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
async fn cloud_code_envelope_and_native_function_are_preserved_without_private_parts() {
    let reply = Reply::sse(&[
        json!({"response":{"candidates":[{"content":{"parts":[{"thought":true,"text":"not visible"},{"text":"visible"},{"functionCall":{"name":"lookup","args":{"city":"Banjarmasin"}}}]},"finishReason":"STOP"}],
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
    assert!(ch.message.reasoning_content.is_none());
    assert_eq!(ch.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(
        ch.message.tool_calls.as_ref().unwrap()[0].function.name,
        "lookup"
    );
    assert_eq!(r.usage.unwrap().completion_tokens, 3);
    let w = take(&seen);
    assert_eq!(w.path, "/v1internal:streamGenerateContent?alt=sse");
    let b = w.json();
    assert_eq!(b["project"], "fixture-project");
    assert_eq!(
        b["request"]["systemInstruction"]["parts"][0]["text"],
        "be brief"
    );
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
async fn public_summary_is_opt_in_and_raw_reasoning_is_never_forwarded() {
    let events = [
        json!({"type":"response.reasoning_text.delta","delta":"private fixture"}),
        json!({"type":"response.reasoning_summary_text.delta","delta":"public summary"}),
        json!({"type":"response.output_text.done","text":"answer","output_index":0}),
        json!({"type":"response.completed","response":{"output":[]}}),
    ];
    let (url, seen) = listener(vec![Reply::sse(&events), Reply::sse(&events)]);
    let p = CodexProvider::fixture(client(), &url);
    let mut req = prompt();
    for wanted in [false, true] {
        req.include_thoughts = Some(wanted);
        let ProviderResponse::Json(r) = p.execute(&conn(p.kind()), "fixture", &req).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(r.choices[0].message.content.as_deref(), Some("answer"));
        assert_eq!(
            r.choices[0].message.reasoning_content.as_deref(),
            wanted.then_some("public summary")
        );
        assert_eq!(
            take(&seen).json().pointer("/reasoning/summary").is_some(),
            wanted
        );
    }
}
#[tokio::test]
async fn kiro_private_inline_segments_remain_filtered_across_frame_boundaries() {
    let frames = [
        frame("assistantResponseEvent", json!({"content":"ok<thin"})),
        frame(
            "assistantResponseEvent",
            json!({"content":"king>private fixture</thi"}),
        ),
        frame("assistantResponseEvent", json!({"content":"nking>!"})),
        frame("reasoningContentEvent", json!({"text":"not public"})),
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
    assert_eq!(r.choices[0].message.content.as_deref(), Some("ok!"));
    assert!(r.choices[0].message.reasoning_content.is_none());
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
async fn oidc_refresh_is_tied_to_the_existing_registration_and_unknown_issuers_are_rejected() {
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
        .insert("authMethod".into(), json!("unrecognized-issuer"));
    assert!(
        p.refresh(&c)
            .await
            .unwrap_err()
            .to_string()
            .contains("original issuer")
    );
}

#[tokio::test]
async fn production_native_constructors_and_quota_task_cannot_send_a_single_request() {
    // A proxy trap would see CONNECT or ordinary HTTP if any native default
    // attempted egress, irrespective of destination. No real tokens/hostnames.
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{}", trap.local_addr().unwrap())).unwrap())
        .timeout(Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let providers: Vec<Box<dyn ProviderExecutor>> = vec![
        Box::new(CodexProvider::new(client.clone(), None)),
        Box::new(AntigravityProvider::new(client.clone())),
        Box::new(KiroProvider::new(
            client.clone(),
            omniroute_core::config::Kiro429Policy {
                max_attempts: 200,
                min_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            },
        )),
    ];
    for p in providers {
        let c = conn(p.kind());
        let err = p.execute(&c, "fixture", &prompt()).await.err().unwrap();
        assert_eq!(err.client_status().as_u16(), 501);
        assert!(!err.class().should_failover());
        let err = p.refresh(&c).await.unwrap_err();
        assert_eq!(err.client_status().as_u16(), 501);
        assert!(!err.class().should_failover());
    }
    let path =
        std::env::temp_dir().join(format!("omni-native-guard-{}.sqlite", uuid::Uuid::new_v4()));
    std::fs::File::create_new(&path).unwrap();
    let db = omniroute_storage::Db::open(&path, None).unwrap();
    let guard = super::kiro::run_quota_guard(
        client,
        db,
        Duration::from_secs(1),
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
