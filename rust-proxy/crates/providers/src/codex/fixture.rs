//! HTTP Responses protocol. Refresh grants are presented once, with no scope
//! escalation; refresh-token rotation is committed by the routing layer.
use crate::native::{self, Event, SseProtocol};
use async_trait::async_trait;
use omniroute_core::{error::UpstreamError, types::*};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(crate) struct Transport {
    client: reqwest::Client,
    client_version: Option<String>,
    endpoint: String,
    issuer: String,
}

fn body(model: &str, req: &ChatCompletionRequest) -> Result<Value, UpstreamError> {
    let mut input = Vec::new();
    let mut instructions = Vec::new();
    for m in &req.messages {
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
    if input.is_empty() {
        return Err(native::invalid("missing input messages"));
    }
    let mut base = model;
    let mut effort = req.reasoning_effort.map(|v| json!(v));
    if let Some((m, suffix)) = model.rsplit_once('-')
        && matches!(
            suffix,
            "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
        )
        && m.starts_with("gpt-")
    {
        base = m;
        if effort.is_none() {
            effort = Some(json!(suffix));
        }
    }
    let mut b = json!({"model":base,"input":input,"stream":true,"store":false,
        "instructions":if instructions.is_empty(){"You are a ChatGPT agent.".into()}else{instructions.join("\n\n")}});
    if let Some(v) = effort {
        b["reasoning"] = json!({"effort":v});
    }
    if req.include_thoughts == Some(true) {
        b["reasoning"]["summary"] = json!("auto");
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
    Ok(b)
}
#[derive(Default)]
struct Responses {
    public_summaries: bool,
    // Output indices include messages and other items. OpenAI chat tool indices don't.
    tools: HashMap<u64, u32>,
    any_args: HashSet<u64>,
    text_parts: HashSet<(u64, u64)>,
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
            Some("response.reasoning_summary_text.delta") if self.public_summaries => {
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
                return Err(native::protocol("upstream Responses request failed"));
            }
            Some(_) => {}
            None => return Err(native::protocol("missing Responses event type")),
        }
        Ok(out)
    }
}
#[async_trait]
impl ProviderExecutor for Transport {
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
        let mut req = self
            .client
            .post(&self.endpoint)
            .bearer_auth(native::token(c, self.kind())?)
            .header("accept", "text/event-stream")
            .json(&body(model, request)?);
        if let Some(id) =
            native::property(c, "accountId").or_else(|| native::property(c, "chatgptAccountId"))
        {
            req = req.header("chatgpt-account-id", id);
        }
        if let Some(v) = &self.client_version {
            req = req.header("version", v);
        }
        let stream = native::sse(
            native::response(req).await?,
            Responses {
                public_summaries: request.include_thoughts == Some(true),
                ..Default::default()
            },
            native::Chunks::new(request),
        )?;
        native::deliver(request, stream).await
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        let token = native::refresh_token(c, self.kind())?;
        let id = native::property(c, "clientId").ok_or_else(|| {
            native::refresh_error("configure the client's registered Codex OAuth ID")
        })?;
        native::refreshed(
            self.client
                .post(&self.issuer)
                .header("content-type", "application/x-www-form-urlencoded")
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
impl Transport {
    pub(crate) fn fixture(client: reqwest::Client, url: &str) -> Self {
        native::assert_fixture_origin(url);
        Self {
            client,
            client_version: Some("test".into()),
            endpoint: format!("{url}/responses"),
            issuer: format!("{url}/token"),
        }
    }
}
