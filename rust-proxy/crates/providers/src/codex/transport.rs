//! ChatGPT Codex Responses transport. Refresh grants are presented once, with no
//! scope (a scope can invalidate sibling token families); rotation is committed
//! by the routing layer with a compare-and-set.
use super::identity::{self, TurnOrigins, session_id};
use crate::native::{self, Event, SseProtocol};
use crate::public_creds::PublicCred;
use async_trait::async_trait;
use omniroute_core::{error::UpstreamError, types::*};
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const ISSUER: &str = "https://auth.openai.com/oauth/token";
const DEFAULT_CLIENT_VERSION: &str = "0.159.2";
const ORIGINATOR: &str = "codex_cli_rs";
const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

pub struct CodexProvider {
    client: reqwest::Client,
    client_version: String,
    endpoint: String,
    issuer: String,
    origins: TurnOrigins,
}
impl CodexProvider {
    pub fn new(client: reqwest::Client, version: Option<String>) -> Self {
        let client_version = version
            .filter(|v| {
                v.len() <= 32
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            })
            .unwrap_or_else(|| DEFAULT_CLIENT_VERSION.to_owned());
        Self {
            client,
            client_version,
            endpoint: ENDPOINT.into(),
            issuer: ISSUER.into(),
            origins: TurnOrigins::default(),
        }
    }
    fn user_agent(version: &str) -> String {
        format!("codex-cli/{version} (Windows 10.0.26200; x64)")
    }
}

pub(super) fn account_id(c: &ProviderConnection) -> Option<&str> {
    native::property(c, "workspaceId")
        .or_else(|| native::property(c, "accountId"))
        .or_else(|| native::property(c, "chatgptAccountId"))
}

/// The Responses backend rejects outputs without a call and calls without an output.
fn pair_tool_items(input: Vec<Value>) -> Vec<Value> {
    let calls: HashSet<String> = input
        .iter()
        .filter(|v| v["type"] == "function_call")
        .filter_map(|v| v["call_id"].as_str().map(str::to_owned))
        .collect();
    let outputs: HashSet<String> = input
        .iter()
        .filter(|v| v["type"] == "function_call_output")
        .filter_map(|v| v["call_id"].as_str().map(str::to_owned))
        .collect();
    input
        .into_iter()
        .filter(|v| {
            v["type"] != "function_call_output"
                || v["call_id"].as_str().is_some_and(|id| calls.contains(id))
        })
        .flat_map(|v| {
            let missing = (v["type"] == "function_call")
                .then(|| v["call_id"].as_str())
                .flatten()
                .filter(|id| !outputs.contains(*id))
                .map(|id| json!({"type":"function_call_output","call_id":id,"output":""}));
            std::iter::once(v).chain(missing)
        })
        .collect()
}

fn split_effort(model: &str) -> (&str, Option<&str>) {
    model
        .rsplit_once('-')
        .filter(|(base, suffix)| base.starts_with("gpt-") && EFFORTS.contains(suffix))
        .map_or((model, None), |(base, suffix)| (base, Some(suffix)))
}

fn body(
    model: &str,
    req: &ChatCompletionRequest,
    cache_key: Option<&str>,
) -> Result<Value, UpstreamError> {
    let mut input = Vec::new();
    let mut instructions = Vec::new();
    let mut history = req
        .codex_replay
        .iter()
        .flat_map(|r| &r.before_message)
        .peekable();
    for (index, m) in req.messages.iter().enumerate() {
        while let Some((_, item)) = history.next_if(|(at, _)| *at == index) {
            input.push(item.clone());
        }
        match m.role {
            Role::System | Role::Developer => {
                instructions.push(native::text(&m.content)?);
                continue;
            }
            Role::Tool => {
                let id = m
                    .tool_call_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| native::invalid("missing tool call ID"))?;
                input.push(json!({"type":"function_call_output","call_id":id,"output":native::text(&m.content)?}));
                continue;
            }
            Role::User | Role::Assistant => {}
        }
        let part = if m.role == Role::Assistant {
            "output_text"
        } else {
            "input_text"
        };
        let mut parts = Vec::new();
        match &m.content {
            Some(MessageContent::Text(s)) => parts.push(json!({"type":part,"text":s})),
            Some(MessageContent::Parts(p)) => {
                for item in p {
                    parts.push(match item {
                        ContentPart::Text { text } => json!({"type":part,"text":text}),
                        ContentPart::ImageUrl { image_url } if m.role == Role::User => {
                            let mut p = json!({"type":"input_image","image_url":image_url.url});
                            if let Some(d) = &image_url.detail {
                                p["detail"] = json!(d);
                            }
                            p
                        }
                        _ => return Err(native::invalid("unsupported image input role")),
                    });
                }
            }
            None => {}
        }
        if !parts.is_empty() {
            input.push(json!({"role":m.role,"content":parts}));
        }
        for tool in m.tool_calls.iter().flatten() {
            input.push(json!({"type":"function_call","call_id":tool.id,"name":tool.function.name,"arguments":tool.function.arguments}));
        }
    }
    input.extend(history.map(|(_, item)| item.clone()));
    if input.is_empty() {
        return Err(native::invalid("missing input messages"));
    }
    let input = pair_tool_items(input);
    let (base, suffix) = split_effort(model);
    let effort = suffix
        .map(|s| json!(s))
        .or_else(|| req.reasoning_effort.map(|v| json!(v)));
    let mut b = json!({"model":base,"stream":true,"store":false,
        "instructions":if instructions.is_empty(){"You are a ChatGPT agent.".into()}else{instructions.join("\n\n")}});
    b["input"] = Value::Array(input);
    if let Some(v) = effort {
        let summary = v != "none";
        b["reasoning"] = json!({"effort":v});
        if summary {
            b["reasoning"]["summary"] = json!("auto");
        }
    }
    let session = req
        .extra
        .get("session_id")
        .filter(|v| !v.is_null())
        .or_else(|| req.extra.get("conversation_id"));
    let keys = [
        req.extra.get("prompt_cache_key").and_then(Value::as_str),
        session.and_then(Value::as_str),
        cache_key,
    ];
    if let Some(k) = keys.into_iter().flatten().find_map(session_id) {
        b["prompt_cache_key"] = json!(k);
    }
    if let Some(tools) = &req.tools {
        b["tools"] = Value::Array(
            tools
                .iter()
                .map(|Tool::Function { function: f }| {
                    let mut v = json!({"type":"function","name":f.name});
                    if let Some(x) = &f.description {
                        v["description"] = json!(x);
                    }
                    if let Some(x) = &f.parameters {
                        v["parameters"] = x.clone();
                    }
                    if let Some(x) = f.strict {
                        v["strict"] = json!(x);
                    }
                    v
                })
                .collect(),
        );
    }
    if let Some(c) = &req.tool_choice {
        b["tool_choice"] = if c.get("type") == Some(&json!("function")) {
            json!({"type":"function","name":c.pointer("/function/name").and_then(Value::as_str).ok_or_else(||native::invalid("invalid tool choice"))?})
        } else {
            c.clone()
        };
    }
    if let Some(replay) = &req.codex_replay
        && replay
            .before_message
            .iter()
            .any(|(_, item)| item["type"] == "web_search_call")
    {
        let mut tools = match b["tools"].take() {
            Value::Array(tools) => tools,
            _ => Vec::new(),
        };
        if replay.web_tools.is_empty() {
            tools.push(json!({"type":"web_search"}));
            b["tool_choice"] = json!("none");
        } else {
            tools.extend_from_slice(&replay.web_tools);
        }
        b["tools"] = Value::Array(tools);
    }
    Ok(b)
}
#[derive(Default)]
struct Responses {
    // Output indices include messages and other items. OpenAI chat tool indices don't.
    tools: HashMap<u64, u32>,
    any_args: HashSet<u64>,
    text_parts: HashSet<(u64, u64)>,
    summary_at: Option<(String, u64)>,
}
fn failure(v: &Value) -> UpstreamError {
    let e = v
        .pointer("/response/error")
        .or_else(|| v.get("error"))
        .unwrap_or(&Value::Null);
    let text = format!(
        "{} {}",
        e["code"].as_str().unwrap_or(""),
        e["message"].as_str().unwrap_or("")
    )
    .to_ascii_lowercase();
    if [
        "usage_limit_reached",
        "rate_limit",
        "quota",
        "limit reached",
    ]
    .iter()
    .any(|k| text.contains(k))
    {
        return UpstreamError::http(429, "upstream usage limit reached");
    }
    if ["server_is_overloaded", "at capacity", "service_unavailable"]
        .iter()
        .any(|k| text.contains(k))
    {
        return UpstreamError::http(503, "upstream overloaded");
    }
    native::protocol("upstream Responses request failed")
}
impl Responses {
    fn item(
        &mut self,
        out: &mut Vec<Event>,
        idx: u64,
        item: &Value,
        complete: bool,
    ) -> Result<(), UpstreamError> {
        match item["type"].as_str() {
            Some("function_call") => {
                if !self.tools.contains_key(&idx) {
                    if self.tools.len() >= 128 {
                        return Err(native::protocol("too many tool calls"));
                    }
                    let id = item["call_id"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| native::protocol("missing response call ID"))?;
                    let name = item["name"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| native::protocol("missing response function name"))?;
                    let i = self.tools.len() as u32;
                    self.tools.insert(idx, i);
                    out.push(Event::Tool {
                        index: i,
                        id: Some(id.into()),
                        name: Some(name.into()),
                        args: None,
                    });
                }
                if complete
                    && let Some(args) = item["arguments"].as_str()
                    && self.any_args.insert(idx)
                {
                    out.push(Event::Tool {
                        index: self.tools[&idx],
                        id: None,
                        name: None,
                        args: Some(args.into()),
                    });
                }
            }
            Some("message") if complete => {
                for (part, p) in item["content"].as_array().into_iter().flatten().enumerate() {
                    let field = match p["type"].as_str() {
                        Some("output_text") => "text",
                        Some("refusal") => "refusal",
                        _ => continue,
                    };
                    if let Some(t) = p[field].as_str()
                        && self.text_parts.insert((idx, part as u64))
                    {
                        out.push(Event::Text(t.into()));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
impl SseProtocol for Responses {
    fn event(&mut self, v: &Value) -> Result<Vec<Event>, UpstreamError> {
        let mut out = Vec::new();
        let idx = v["output_index"].as_u64().unwrap_or(0);
        let part = v["content_index"].as_u64().unwrap_or(0);
        match v["type"].as_str() {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                let t = v["delta"]
                    .as_str()
                    .ok_or_else(|| native::protocol("invalid response text delta"))?;
                if self.text_parts.len() >= 4096 && !self.text_parts.contains(&(idx, part)) {
                    return Err(native::protocol("too many response parts"));
                }
                self.text_parts.insert((idx, part));
                out.push(Event::Text(t.into()));
            }
            Some("response.reasoning_summary_text.delta") => {
                if let Some(t) = v["delta"].as_str() {
                    let at = (
                        v["item_id"].as_str().unwrap_or("").to_owned(),
                        v["summary_index"].as_u64().unwrap_or(0),
                    );
                    let next_section = self
                        .summary_at
                        .as_ref()
                        .is_some_and(|(item, i)| *item == at.0 && *i != at.1);
                    self.summary_at = Some(at);
                    out.push(Event::Summary(if next_section {
                        format!("\n\n{t}")
                    } else {
                        t.to_owned()
                    }));
                }
            }
            Some("response.reasoning_text.delta") => {
                if let Some(t) = v["delta"].as_str() {
                    out.push(Event::Summary(t.to_owned()));
                }
            }
            Some("response.output_text.done" | "response.refusal.done") => {
                let field = if v["type"] == "response.output_text.done" {
                    "text"
                } else {
                    "refusal"
                };
                if self.text_parts.len() >= 4096 && !self.text_parts.contains(&(idx, part)) {
                    return Err(native::protocol("too many response parts"));
                }
                if let Some(t) = v[field].as_str()
                    && self.text_parts.insert((idx, part))
                {
                    out.push(Event::Text(t.to_owned()));
                }
            }
            Some("response.output_item.added" | "response.output_item.done") => self.item(
                &mut out,
                idx,
                &v["item"],
                v["type"] == "response.output_item.done",
            )?,
            Some(
                "response.function_call_arguments.delta" | "response.function_call_arguments.done",
            ) => {
                let i = *self
                    .tools
                    .get(&idx)
                    .ok_or_else(|| native::protocol("function arguments without item"))?;
                let delta = v["type"] == "response.function_call_arguments.delta";
                let first = self.any_args.insert(idx);
                if delta || first {
                    let args = v[if delta { "delta" } else { "arguments" }]
                        .as_str()
                        .ok_or_else(|| native::protocol("invalid function arguments"))?;
                    out.push(Event::Tool {
                        index: i,
                        id: None,
                        name: None,
                        args: Some(args.into()),
                    });
                }
            }
            Some("response.completed" | "response.incomplete") => {
                let r = &v["response"];
                for (i, item) in r["output"].as_array().into_iter().flatten().enumerate() {
                    self.item(&mut out, i as u64, item, true)?;
                }
                if let Some(u) = r.get("usage").filter(|v| v.is_object()) {
                    let mut usage = native::usage(
                        u["input_tokens"].as_u64().unwrap_or(0),
                        u["output_tokens"].as_u64().unwrap_or(0),
                        u["total_tokens"].as_u64(),
                    );
                    usage.prompt_tokens_details = u
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                        .map(|cached_tokens| PromptTokensDetails { cached_tokens });
                    usage.completion_tokens_details = u
                        .pointer("/output_tokens_details/reasoning_tokens")
                        .and_then(Value::as_u64)
                        .map(|reasoning_tokens| CompletionTokensDetails { reasoning_tokens });
                    out.push(Event::Usage(usage));
                }
                out.push(Event::End(
                    if r.pointer("/incomplete_details/reason")
                        .and_then(Value::as_str)
                        == Some("content_filter")
                    {
                        FinishReason::ContentFilter
                    } else if v["type"] == "response.incomplete" {
                        FinishReason::Length
                    } else if self.tools.is_empty() {
                        FinishReason::Stop
                    } else {
                        FinishReason::ToolCalls
                    },
                ));
            }
            Some("response.failed" | "error" | "response.cancelled") => {
                return Err(failure(v));
            }
            Some(_) => {}
            None => return Err(native::protocol("missing Responses event type")),
        }
        Ok(out)
    }
}
#[async_trait]
impl ProviderExecutor for CodexProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }
    fn models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }
    async fn execute(
        &self,
        c: &ProviderConnection,
        model: &str,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        Ok(self.send(c, model, request, None).await?.body)
    }
    async fn execute_with_headers(
        &self,
        c: &ProviderConnection,
        model: &str,
        request: &ChatCompletionRequest,
        headers: &HeaderMap,
    ) -> Result<ProviderReply, UpstreamError> {
        self.send(c, model, request, Some(headers)).await
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        self.refresh_access(c).await
    }
}
impl CodexProvider {
    async fn send(
        &self,
        c: &ProviderConnection,
        model: &str,
        request: &ChatCompletionRequest,
        incoming: Option<&HeaderMap>,
    ) -> Result<ProviderReply, UpstreamError> {
        let account = account_id(c);
        let version = incoming
            .and_then(identity::client_version)
            .unwrap_or(&self.client_version);
        let mut payload = body(model, request, account)?;
        let mut headers = HeaderMap::new();
        if let Some(id) = account.and_then(session_id)
            && let Ok(value) = id.parse()
        {
            headers.insert("session_id", value);
        }
        if let Some(client) = incoming {
            identity::apply(c, request, client, &mut payload, &mut headers);
            self.origins.echo(c, client, &mut headers);
        }
        let mut req = self
            .client
            .post(&self.endpoint)
            .bearer_auth(native::token(c, self.kind())?)
            .header("accept", "text/event-stream")
            .header("version", version)
            .header("openai-beta", "responses_websockets=2026-02-06")
            .header("user-agent", Self::user_agent(version))
            .header("originator", ORIGINATOR)
            .headers(headers)
            .json(&payload);
        if let Some(id) = account {
            req = req.header("chatgpt-account-id", id);
        }
        let response = native::response(req, self.kind()).await?;
        let codex_turn_state = identity::TurnOrigins::turn_state(response.headers());
        let stream = native::sse(response, Responses::default(), native::Chunks::new(request))?;
        let body = native::deliver(request, stream).await?;
        if let Some(client) = incoming
            && let Some(state) = codex_turn_state.as_ref().and_then(|v| v.to_str().ok())
        {
            self.origins.record(c, client, state);
        }
        Ok(ProviderReply {
            body,
            codex_turn_state,
        })
    }
    async fn refresh_access(
        &self,
        c: &ProviderConnection,
    ) -> Result<RefreshedTokens, UpstreamError> {
        let token = native::refresh_token(c, self.kind())?;
        let default_id = PublicCred::CodexId.resolve_public_cred();
        let id = native::property(c, "clientId").unwrap_or(&default_id);
        native::refreshed(
            self.kind(),
            self.client
                .post(&self.issuer)
                .header("content-type", "application/x-www-form-urlencoded")
                .header("user-agent", Self::user_agent(&self.client_version))
                .header("originator", ORIGINATOR)
                .body(native::form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", token),
                    ("client_id", id),
                ])),
        )
        .await
    }
}

#[cfg(test)]
#[test]
fn interleaved_arguments_keep_their_chat_indices_and_ignore_done_duplicates() {
    let mut parser = Responses::default();
    for idx in [2, 4] {
        parser.event(&json!({"type":"response.output_item.added","output_index":idx,"item":{"type":"function_call","call_id":format!("id-{idx}"),"name":"echo"}})).unwrap();
    }
    for (idx, expected, part) in [(4, 1, "["), (2, 0, "{"), (4, 1, "]"), (2, 0, "}")] {
        let events=parser.event(&json!({"type":"response.function_call_arguments.delta","output_index":idx,"delta":part})).unwrap();
        assert!(
            matches!(events.as_slice(), [Event::Tool{index,args:Some(value),..}] if *index==expected && value==part)
        );
    }
    for (idx, args) in [(4, "[]"), (2, "{}")] {
        assert!(parser.event(&json!({"type":"response.function_call_arguments.done","output_index":idx,"arguments":args})).unwrap().is_empty());
    }
}

#[cfg(test)]
impl CodexProvider {
    pub(crate) fn fixture(client: reqwest::Client, url: &str) -> Self {
        native::assert_fixture_origin(url);
        Self {
            client,
            client_version: "test".into(),
            endpoint: format!("{url}/responses"),
            issuer: format!("{url}/token"),
            origins: TurnOrigins::default(),
        }
    }
}
