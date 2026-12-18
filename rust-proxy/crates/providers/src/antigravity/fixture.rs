//! Project-bound Cloud Code streaming transport. Never accept an envelope,
//! issuer, project, or access token from request extensions.
use crate::native::{self, Event, SseProtocol};
use async_trait::async_trait;
use omniroute_core::{error::UpstreamError, types::*};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) struct Transport {
    client: reqwest::Client,
    endpoint: String,
    issuer: String,
}

use super::schema::sanitize;

fn alias(model: &str) -> &str {
    match model {
        "gemini-3.7-flash"
        | "gemini-3.7-flash-low"
        | "gemini-3.7-flash-medium"
        | "gemini-3.7-flash-high" => "gemini-3.7-flash-tiered",
        "gemini-3.8-flash" | "gemini-3.8-flash-tiered" => "gemini-3.8-flash-high",
        "gpt-oss-120b" => "gpt-oss-120b-medium",
        "gemini-3.1-pro-high" => "gemini-pro-agent",
        "gemini-3-pro-image-preview" => "gemini-3-pro-image",
        "gemini-claude-sonnet-4-5" | "gemini-claude-sonnet-4-5-thinking" => "claude-sonnet-4-6",
        "gemini-claude-opus-4-5-thinking" => "claude-opus-4-6-thinking",
        _ => model,
    }
}
fn body(
    c: &ProviderConnection,
    model: &str,
    req: &ChatCompletionRequest,
) -> Result<Value, UpstreamError> {
    let project = c
        .project_id
        .as_deref()
        .or_else(|| native::property(c, "projectId"))
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| UpstreamError::http(422, "Cloud Code project is required"))?;
    let mut contents: Vec<Value> = Vec::new();
    let mut system = Vec::new();
    let mut names = HashMap::new();
    for m in &req.messages {
        if matches!(m.role, Role::System | Role::Developer) {
            system.push(json!({"text":native::text(&m.content)?}));
            continue;
        }
        let mut parts = Vec::new();
        if m.role == Role::Tool {
            let id = m
                .tool_call_id
                .as_deref()
                .ok_or_else(|| native::invalid("missing tool call ID"))?;
            let name = names
                .get(id)
                .copied()
                .ok_or_else(|| native::invalid("tool result has no matching function call"))?;
            let result = native::text(&m.content)?;
            let raw = serde_json::from_str::<Value>(&result).unwrap_or(Value::String(result));
            let resp = if raw.is_object() {
                raw
            } else {
                json!({"result":raw})
            };
            parts.push(json!({"functionResponse":{"id":id,"name":name,"response":resp}}));
        } else {
            match &m.content {
                Some(MessageContent::Text(s)) => parts.push(json!({"text":s})),
                Some(MessageContent::Parts(p)) => {
                    for part in p {
                        parts.push(match part {
                            ContentPart::Text { text } => json!({"text":text}),
                            ContentPart::ImageUrl { image_url } => {
                                let (mime, data) = native::data_image(&image_url.url)?;
                                json!({"inlineData":{"mimeType":mime,"data":data}})
                            }
                        });
                    }
                }
                None => {}
            }
            for call in m.tool_calls.iter().flatten() {
                let args: Value = serde_json::from_str(&call.function.arguments)
                    .map_err(|_| native::invalid("invalid tool call arguments"))?;
                parts.push(
                    json!({"functionCall":{"id":call.id,"name":call.function.name,"args":args}}),
                );
                names.insert(call.id.as_str(), call.function.name.as_str());
            }
        }
        if !parts.is_empty() {
            contents.push(
                json!({"role":if m.role==Role::Assistant{"model"}else{"user"},"parts":parts}),
            );
        }
    }
    while contents.last().is_some_and(|c| c["role"] == "model") {
        contents.pop();
    }
    if contents.is_empty() {
        return Err(native::invalid("Cloud Code requires a user turn"));
    }
    let mut request = json!({"contents":contents});
    if !system.is_empty() {
        request["systemInstruction"] = json!({"parts":system});
    }
    let mut cfg = json!({});
    if let Some(t) = req.temperature {
        cfg["temperature"] = json!(t);
    }
    if let Some(p) = req.top_p {
        cfg["topP"] = json!(p);
    }
    if let Some(m) = req.max_completion_tokens.or(req.max_tokens) {
        cfg["maxOutputTokens"] = json!(m);
    }
    if let Some(s) = &req.stop {
        cfg["stopSequences"] = if s.is_string() { json!([s]) } else { s.clone() };
    }
    if let Some(e) = req.reasoning_effort
        && model.starts_with("gemini-")
    {
        let level = match e {
            ReasoningEffort::None | ReasoningEffort::Minimal => "MINIMAL",
            ReasoningEffort::Low => "LOW",
            ReasoningEffort::Medium => "MEDIUM",
            _ => "HIGH",
        };
        if model.starts_with("gemini-3.8-") {
            cfg["thinkingConfig"] = json!({"thinkingLevel":level});
        } else {
            let budget = match e {
                ReasoningEffort::None => 0,
                ReasoningEffort::Minimal | ReasoningEffort::Low => 1024,
                ReasoningEffort::Medium => 8192,
                _ => 32768,
            };
            cfg["thinkingConfig"] = json!({"thinkingBudget":budget});
        }
    }
    if cfg != json!({}) {
        request["generationConfig"] = cfg;
    }
    if let Some(tools) = &req.tools
        && !tools.is_empty()
    {
        let mut decls = Vec::new();
        for Tool::Function { function: f } in tools {
            let mut d = json!({"name":f.name});
            if let Some(desc) = &f.description {
                d["description"] = json!(desc);
            }
            d["parameters"] = sanitize(f.parameters.as_ref().unwrap_or(&Value::Null))?;
            decls.push(d);
        }
        request["tools"] = json!([{"functionDeclarations":decls}]);
        let mut config = json!({"mode":"VALIDATED"});
        match req.tool_choice.as_ref() {
            Some(Value::String(m)) => {
                config["mode"] = json!(match m.as_str() {
                    "none" => "NONE",
                    "required" => "ANY",
                    "auto" => "AUTO",
                    _ => return Err(native::invalid("invalid tool choice")),
                })
            }
            Some(v) => {
                let name = v
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| native::invalid("invalid function choice"))?;
                config = json!({"mode":"ANY","allowedFunctionNames":[name]});
            }
            None => {}
        }
        request["toolConfig"] = json!({"functionCallingConfig":config});
    }
    Ok(
        json!({"project":project,"requestId":format!("agent-{}",Uuid::new_v4()),"request":request,"model":alias(model),"requestType":"agent","userAgent":"antigravity"}),
    )
}
#[derive(Default)]
struct CloudCode {
    tools: u32,
    terminal: Option<FinishReason>,
}
impl SseProtocol for CloudCode {
    fn finish(&mut self) -> Result<Vec<Event>, UpstreamError> {
        Ok(self.terminal.take().map(Event::End).into_iter().collect())
    }
    fn event(&mut self, v: &Value) -> Result<Vec<Event>, UpstreamError> {
        if v.get("error").is_some() {
            return Err(native::protocol("Cloud Code request failed"));
        }
        let r = v.get("response").unwrap_or(v);
        let mut out = Vec::new();
        if let Some(t) = r["markdown"].as_str() {
            out.push(Event::Text(t.to_owned()));
        }
        if let Some(u) = r.get("usageMetadata") {
            let input = u["promptTokenCount"].as_u64().unwrap_or(0);
            let thinking = u["thoughtsTokenCount"].as_u64().unwrap_or(0);
            let mut usage = native::usage(
                input,
                u["candidatesTokenCount"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(thinking),
                u["totalTokenCount"].as_u64(),
            );
            usage.prompt_tokens_details = u["cachedContentTokenCount"]
                .as_u64()
                .map(|cached_tokens| PromptTokensDetails { cached_tokens });
            usage.completion_tokens_details = u["thoughtsTokenCount"]
                .as_u64()
                .map(|reasoning_tokens| CompletionTokensDetails { reasoning_tokens });
            out.push(Event::Usage(usage));
        }
        if r.pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .is_some()
        {
            out.push(Event::End(FinishReason::ContentFilter));
            return Ok(out);
        }
        let Some(c) = r.pointer("/candidates/0") else {
            return Ok(out);
        };
        if self.terminal.is_some() {
            return Err(native::protocol("unexpected candidate after completion"));
        }
        for p in c
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if p["thought"] == true {
                continue;
            }
            if let Some(f) = p.get("functionCall") {
                let name = f["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| native::protocol("invalid Cloud Code function call"))?;
                if self.tools >= 128 {
                    return Err(native::protocol("too many tool calls"));
                }
                let id = f["id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
                out.push(Event::Tool {
                    index: self.tools,
                    id: Some(id),
                    name: Some(name.to_owned()),
                    args: Some(
                        f.get("args")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                            .to_string(),
                    ),
                });
                self.tools += 1;
            } else if let Some(t) = p["text"].as_str() {
                out.push(Event::Text(t.into()));
            }
        }
        if let Some(reason) = c["finishReason"].as_str() {
            self.terminal = Some(match reason {
                "STOP" if self.tools > 0 => FinishReason::ToolCalls,
                "STOP" => FinishReason::Stop,
                "MAX_TOKENS" => FinishReason::Length,
                "SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "RECITATION"
                | "IMAGE_SAFETY" => FinishReason::ContentFilter,
                _ => return Err(native::protocol("Cloud Code returned incomplete response")),
            });
        }
        Ok(out)
    }
}
#[async_trait]
impl ProviderExecutor for Transport {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }
    fn models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }
    async fn execute(
        &self,
        c: &ProviderConnection,
        model: &str,
        req: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        let token = native::token(c, self.kind())?;
        let payload = body(c, model, req)?;
        let send = |url: &str| {
            self.client
                .post(url)
                .bearer_auth(token)
                .header("accept", "text/event-stream")
                .json(&payload)
        };
        let r = send(&self.endpoint).send().await?;
        if !r.status().is_success() {
            return Err(native::http_error(&r));
        }
        native::deliver(
            req,
            native::sse(r, CloudCode::default(), native::Chunks::new(req))?,
        )
        .await
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        let token = native::refresh_token(c, self.kind())?;
        let id = native::property(c, "clientId").ok_or_else(|| {
            native::refresh_error("configure the registered Google OAuth client ID")
        })?;
        if let Some(marker) =
            native::property(c, "oauthClient").and_then(|v| v.strip_prefix("custom:"))
            && marker != id
        {
            return Err(native::refresh_error(
                "Google OAuth client differs from grant issuer",
            ));
        }
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("client_id", id),
        ];
        if let Some(s) = native::property(c, "clientSecret") {
            form.push(("client_secret", s));
        }
        native::refreshed(
            self.client
                .post(&self.issuer)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(native::form(&form)),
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
            endpoint: format!("{url}/v1internal:streamGenerateContent?alt=sse"),
            issuer: format!("{url}/token"),
        }
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;
    #[test]
    fn drops_unsupported_keys_not_customer_property_names() {
        let s = json!({"type":"object","$schema":"fixture","additionalProperties":false,"properties":{"default":{"$ref":"#/$defs/n"},"enum":{"type":["string","null"]}},"required":["default"],"$defs":{"n":{"type":"integer","default":2}}});
        assert_eq!(
            sanitize(&s).unwrap(),
            json!({"type":"object","required":["default"],"properties":{"default":{"type":"integer"},"enum":{"type":"string"}}})
        );
    }
    #[test]
    fn refuses_cycles_and_external_refs() {
        for s in [
            json!({"$ref":"https://invalid.example/no"}),
            json!({"$ref":"#/$defs/x","$defs":{"x":{"$ref":"#/$defs/x"}}}),
        ] {
            assert!(sanitize(&s).is_err());
        }
    }
}
