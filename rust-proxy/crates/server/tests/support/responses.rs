use super::*;

const PATH: &str = "/v1/responses";
const KEY: &str = "fixture-local-caller";
const MODEL: &str = "openai-compatible/fixture/model";

#[tokio::test]
async fn responses_enforce_chat_policy_before_parsing_and_reject_unresolvable_history() {
    let f = Fixture::node(false);
    let app = router(f.state(vec![]));
    for path in [PATH, "/api/v1/responses"] {
        let noauth = Request::builder()
            .method("POST")
            .uri(path)
            .body(Body::from("bad json"))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(noauth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        f.sql("UPDATE api_keys SET allowed_endpoints='[\"models\"]' WHERE id='any'");
        assert_eq!(
            call_json(&app, path, "POST", KEY, json!({})).await.0,
            StatusCode::FORBIDDEN
        );
        f.sql("UPDATE api_keys SET allowed_endpoints='[\"chat\"]' WHERE id='any'");
        for input in [
            json!({"model":MODEL,"input":"more","previous_response_id":"resp_missing"}),
            json!({"model":MODEL,"input":[{"type":"item_reference","id":"missing"}]}),
            json!({"model":MODEL,"messages":[{"role":"user","content":"not input"}]}),
        ] {
            assert_eq!(
                call_json(&app, path, "POST", KEY, input).await.0,
                StatusCode::BAD_REQUEST
            );
        }
    }
}

async fn upstream_responses(Json(body): Json<Value>) -> Response {
    let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,"prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":2}});
    let mut reply =
        json!({"id":"fixture","created":42,"model":"fixture/model","object":"chat.completion"});
    if body["stream"] != true {
        reply["usage"] = usage;
        reply["choices"] = json!([{"index":0,"finish_reason":"length","message":{"role":"assistant","reasoning_content":"summary","content":body.to_string(),"tool_calls":[{"id":"next","type":"function","function":{"name":"echo","arguments":"{}"}}]}}]);
        return Json(reply).into_response();
    }
    assert_eq!(body["stream_options"]["include_usage"], true);
    reply["object"] = json!("chat.completion.chunk");
    let mut data = String::new();
    let deltas = if body["messages"][0]["content"] == "replace" {
        [
            json!({"tool_calls":[{"index":0,"id":"old","function":{"name":"old_name","arguments":"{}"}}]}),
            json!({"tool_calls":[{"index":0,"id":"fresh","function":{"arguments":"{\"x\":"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"name":"test","arguments":"{\"x\":"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":5}"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":5}"}}]}),
        ]
    } else {
        [
            json!({"reasoning_content":"think"}),
            json!({"content":"first"}),
            json!({"content":" second"}),
            json!({"tool_calls":[{"index":0,"id":"left","function":{"name":"echo","arguments":"{"}},{"index":1,"id":"right","function":{"name":"sum","arguments":"{\"x\":"}}]}),
            json!({"tool_calls":[{"index":1,"function":{"arguments":"1}"}},{"index":0,"function":{"arguments":"}"}}]}),
        ]
    };
    for delta in deltas {
        reply["choices"] = json!([{"index":0,"delta":delta}]);
        data.push_str(&format!("data: {reply}\n\n"));
    }
    reply["choices"] = json!([{"index":0,"delta":{},"finish_reason":"tool_calls"}]);
    data.push_str(&format!("data: {reply}\n\n"));
    reply["usage"] = usage;
    reply["choices"] = json!([]);
    data.push_str(&format!("data: {reply}\n\n"));
    if body["messages"][0]["content"] != "truncate" {
        data.push_str("data: [DONE]\n\n");
    }
    ([(header::CONTENT_TYPE, "text/event-stream")], data).into_response()
}

async fn fixture(f: &Fixture) -> (Router, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/chat", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let mock = Router::new().route("/chat", post(upstream_responses));
    let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    (
        router(f.state(vec![Arc::new(
            OpenAiCompatibleProvider::new(endpoint).unwrap(),
        )])),
        task,
    )
}

#[tokio::test]
async fn responses_restore_readable_compaction_in_order_and_skip_opaque_agent_messages() {
    let f = Fixture::node(false);
    let (app, task) = fixture(&f).await;
    for kind in ["compaction", "compaction_summary", "context_compaction"] {
        let input = json!({"model":MODEL,"input":[
            {"type":"context_compaction","id":"marker"},
            {"type":kind,"encrypted_content":"ocx1:TmV4dCDinJM="},
            {"type":"agent_message","content":["first",{"type":"output_text","text":"second"}]},
            {"role":"agent_message","content":["private",{"type":"encrypted_content","data":"opaque"}]},
            {"type":"tool_search_call","id":"private-call"},
            {"type":"tool_search_result","output":"private-result"},
            {"type":"web_search_call","action":{"type":"search","query":"private-query"}},
            {"role":"agent_message","text":"ready"},"continue"]});
        let (status, reply) = call_json(&app, PATH, "POST", KEY, input).await;
        assert_eq!(status, StatusCode::OK);
        let raw = reply["output"][1]["content"][0]["text"].as_str().unwrap();
        assert!(!raw.contains("private") && !raw.contains("opaque") && !raw.contains("ocx1:"));
        let upstream: Value = serde_json::from_str(raw).unwrap();
        let messages = upstream["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "user");
        let summary = messages[0]["content"][0]["text"].as_str().unwrap();
        assert!(summary.starts_with("Another language model started"));
        assert!(summary.ends_with("\n\nNext ✓"));
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["text"], "first\nsecond");
        assert_eq!(messages[2]["content"][0]["text"], "ready");
        assert_eq!(messages[3]["content"], "continue");
    }
    task.abort();
}

#[tokio::test]
async fn responses_reject_unreadable_history_before_sending_translated_requests() {
    let f = Fixture::node(false);
    let (app, task) = fixture(&f).await;
    for item in [
        json!({"type":"context_compaction","summary":"redacted"}),
        json!({"type":"context_compaction","id":false}),
        json!({"type":"compaction","encrypted_content":"opaque-fixture"}),
        json!({"type":"compaction","encrypted_content":"ocx1:YR=="}),
        json!({"type":"compaction","encrypted_content":"ocx1:/w=="}),
        json!({"type":"compaction","encrypted_content":"ocx1:IA=="}),
        json!({"type":"compaction","encrypted_content":"ocx1:YQ"}),
        json!({"type":"compaction","encrypted_content":"ocx1:77u/"}),
    ] {
        let input = json!({"model":MODEL,"input":[item,"continue"]});
        let (status, body) = call_json(&app, PATH, "POST", KEY, input).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        if let Some(payload) = item["encrypted_content"].as_str() {
            assert!(!body.to_string().contains(payload));
        }
    }
    task.abort();
}

#[tokio::test]
async fn responses_json_converts_tool_history_and_returns_incomplete_output() {
    let f = Fixture::node(false);
    let (app, task) = fixture(&f).await;
    let input = json!({"model":MODEL,"instructions":"rules","headers":{"secret":"forged"},"history_scope":"forged","messages":[{"role":"user","content":"forged"}],"stream":false,"input":[
        {"role":"user","content":[{"type":"input_text","text":"describe"},{"type":"input_image","image_url":"data:image/png;base64,AA==","detail":"low"}]},
        {"type":"reasoning","encrypted_content":"forged","summary":[]},
        {"type":"function_call","call_id":"a","name":"echo","arguments":"{}"},
        {"type":"function_call","call_id":"b","name":"echo","arguments":"{}"},
        {"type":"function_call_output","call_id":"b","output":[{"type":"input_text","text":"two"}]},
        {"type":"function_call_output","call_id":"a","output":"one"}],
        "tools":[{"type":"function","name":"echo","parameters":{"type":"object"},"strict":true}],"tool_choice":{"type":"function","name":"echo"},"reasoning":{"effort":"low"},"max_output_tokens":2048});
    let mut req = request("POST", PATH, input, KEY);
    req.headers_mut()
        .insert(header::ACCEPT, "text/event-stream".parse().unwrap());
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let result: Value = serde_json::from_str(&bytes(res).await).unwrap();
    assert_eq!(result["object"], "response");
    assert_eq!(result["status"], "incomplete");
    assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(result["output"][0]["summary"][0]["text"], "summary");
    assert_eq!(result["output"][2]["call_id"], "next");
    assert_eq!(result["usage"]["total_tokens"], 15);
    let raw = result["output"][1]["content"][0]["text"].as_str().unwrap();
    assert!(!raw.contains("forged"));
    let upstream: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(
        upstream["messages"][0],
        json!({"role":"system","content":"rules"})
    );
    assert_eq!(
        upstream["messages"][1]["content"][1]["image_url"]["detail"],
        "low"
    );
    assert_eq!(upstream["messages"][2]["tool_calls"][1]["id"], "b");
    assert_eq!(
        upstream["messages"][3],
        json!({"role":"tool","tool_call_id":"b","content":"two"})
    );
    assert_eq!(upstream["messages"][4]["content"], "one");
    assert_eq!(upstream["tools"][0]["function"]["strict"], true);
    assert_eq!(upstream["tool_choice"]["function"]["name"], "echo");
    assert_eq!(upstream["reasoning_effort"], "low");
    assert_eq!(upstream["max_completion_tokens"], 2048);
    task.abort();
}

#[tokio::test]
async fn responses_sse_replaces_a_reused_slot_and_emits_only_new_argument_bytes() {
    let f = Fixture::node(false);
    let (app, task) = fixture(&f).await;
    let req = request(
        "POST",
        PATH,
        json!({"model":MODEL,"input":"replace","stream":true}),
        KEY,
    );
    let raw = bytes(app.oneshot(req).await.unwrap()).await;
    let events: Vec<Value> = raw
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    let output = terminal["response"]["output"].as_array().unwrap();
    assert_eq!(output.len(), 1);
    assert_eq!(output[0]["call_id"], "fresh");
    assert_eq!(output[0]["arguments"], r#"{"x":5}"#);
    let deltas: Vec<_> = events
        .iter()
        .filter(|e| {
            e["item_id"] == "fc_fresh" && e["type"] == "response.function_call_arguments.delta"
        })
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    assert_eq!(deltas, [r#"{"x":"#, "5}"]);
    let closed: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "response.output_item.done")
        .map(|e| {
            (
                e["output_index"].as_u64().unwrap(),
                e["item"]["call_id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(closed, [(0, "old"), (0, "fresh")]);
    task.abort();
}

#[tokio::test]
async fn responses_sse_keeps_interleaved_tools_distinct_and_waits_for_usage_and_eof() {
    let f = Fixture::node(false);
    f.sql("ALTER TABLE usage_history ADD COLUMN endpoint TEXT");
    let (app, task) = fixture(&f).await;
    let path = "/api/v1/responses";
    for text in ["hello", "truncate"] {
        let mut req = request("POST", path, json!({"model":MODEL,"input":text}), KEY);
        req.headers_mut()
            .insert(header::ACCEPT, "text/event-stream".parse().unwrap());
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let raw = bytes(res).await;
        let events: Vec<Value> = raw
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|d| *d != "[DONE]")
            .map(|v| serde_json::from_str(v).unwrap())
            .collect();
        for (i, e) in events.iter().enumerate() {
            assert_eq!(e["sequence_number"], i + 1);
        }
        assert_eq!(events[0]["type"], "response.created");
        let last = events.last().unwrap();
        if text == "truncate" {
            assert_eq!(last["type"], "error");
            assert!(!raw.contains("response.completed") && !raw.contains("[DONE]"));
            continue;
        }
        assert!(raw.ends_with("data: [DONE]\n\n"));
        assert_eq!(last["type"], "response.completed");
        assert_eq!(events[0]["response"]["id"], last["response"]["id"]);
        let output = &last["response"]["output"];
        assert_eq!(output[0]["summary"][0]["text"], "think");
        assert_eq!(output[1]["content"][0]["text"], "first second");
        assert_eq!(output[2]["arguments"], "{}");
        assert_eq!(output[3]["arguments"], "{\"x\":1}");
        assert_eq!(output[3]["call_id"], "right");
        for (i, item) in output.as_array().unwrap().iter().enumerate() {
            let matches = |kind: &str| {
                events
                    .iter()
                    .filter(|v| v["type"] == kind && v["output_index"] == i)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let added = matches("response.output_item.added");
            let done = matches("response.output_item.done");
            assert_eq!((added.len(), done.len()), (1, 1));
            assert_eq!(added[0]["item"]["id"], item["id"]);
            assert_eq!(done[0]["item"], *item);
        }
        let usage = &last["response"]["usage"];
        assert_eq!(usage["input_tokens_details"]["cached_tokens"], 3);
        assert_eq!(usage["output_tokens_details"]["reasoning_tokens"], 2);
    }
    let db = rusqlite::Connection::open(&f.path).unwrap();
    let totals: (i64, i64) = db
        .query_row(
            "SELECT count(*),sum(success) FROM usage_history WHERE endpoint=?1",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (2, 1));
    task.abort();
}
