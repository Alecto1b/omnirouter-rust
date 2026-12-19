//! Project-bound Cloud Code streaming transport. Never accept an envelope,
//! issuer, project, or access token from request extensions.
use super::schema::sanitize;
use crate::native::{self, Event, SseProtocol};
use crate::public_creds::PublicCred;
use async_trait::async_trait;
use lru::LruCache;
use omniroute_core::{error::UpstreamError, types::*};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const BASE_URLS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];
const STREAM_PATH: &str = "/v1internal:streamGenerateContent?alt=sse";
const ISSUER: &str = "https://oauth2.googleapis.com/token";
const IDE_VERSION: &str = "2.5.5";
const CLI_VERSION: &str = "1.1.5";
const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";
const DEFAULT_SYSTEM: &str = "You are Antigravity, a powerful agentic AI coding assistant designed by the Google Deepmind team working on Advanced Agentic Coding.\nYou are pair programming with a USER to solve their coding task. The task may require creating a new codebase, modifying or debugging an existing codebase, or simply answering a question.\n**Absolute paths only**\n**Proactiveness**";

type SignatureKey = (String, Option<String>, String);
type Signatures = Arc<Mutex<LruCache<SignatureKey, String>>>;

pub struct AntigravityProvider {
    client: reqwest::Client,
    endpoints: Vec<String>,
    issuer: String,
    signatures: Signatures,
}
impl AntigravityProvider {
    pub fn new(client: reqwest::Client) -> Self {
        Self::with_urls(
            client,
            BASE_URLS
                .iter()
                .map(|b| format!("{b}{STREAM_PATH}"))
                .collect(),
            ISSUER.into(),
        )
    }
    fn with_urls(client: reqwest::Client, endpoints: Vec<String>, issuer: String) -> Self {
        Self {
            client,
            endpoints,
            issuer,
            signatures: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(2000).expect("non-zero"),
            ))),
        }
    }
}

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
fn output_cap(model: &str) -> u64 {
    if model.starts_with("claude-") {
        16_384
    } else if model.starts_with("gpt-oss-") {
        32_768
    } else {
        65_535
    }
}
fn user_agent(c: &ProviderConnection) -> String {
    match native::property(c, "clientProfile") {
        Some("cli" | "harness" | "sdk") => format!(
            "antigravity/cli/{CLI_VERSION} (aidev_client; os_type=darwin; arch=arm64; auth_method=consumer)"
        ),
        _ => format!("antigravity/ide/{IDE_VERSION} darwin/arm64"),
    }
}
fn project(c: &ProviderConnection) -> Result<&str, UpstreamError> {
    c.project_id
        .as_deref()
        .or_else(|| native::property(c, "projectId"))
        .filter(|v| !v.trim().is_empty() && *v != "__REQUIRES_GCP_PROJECT__")
        .ok_or_else(|| UpstreamError::http(422, "Cloud Code project is required"))
}
fn thinking_config(model: &str, req: &ChatCompletionRequest) -> Option<Value> {
    if model.starts_with("claude-")
        || model.starts_with("gpt-oss-")
        || !model.starts_with("gemini-")
    {
        return None;
    }
    let include = req.include_thoughts;
    let Some(effort) = req.reasoning_effort else {
        return include.map(|v| json!({"includeThoughts":v}));
    };
    if model.starts_with("gemini-3.8-") {
        let level = match effort {
            ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            _ => "high",
        };
        let mut cfg = json!({"thinkingLevel":level});
        if include == Some(true) {
            cfg["includeThoughts"] = json!(true);
        }
        return Some(cfg);
    }
    let budget = match effort {
        ReasoningEffort::None => 0,
        ReasoningEffort::Minimal | ReasoningEffort::Low => 1024,
        ReasoningEffort::Medium => 8192,
        _ => 32768,
    };
    if budget == 0 && model.contains("flash-lite") {
        return None;
    }
    Some(json!({"thinkingBudget":budget,"includeThoughts":include.unwrap_or(budget != 0)}))
}
struct ToolIds<'a> {
    reserved: HashSet<&'a str>,
    occurrences: HashMap<&'a str, usize>,
}

impl<'a> ToolIds<'a> {
    fn validate(messages: &'a [ChatMessage]) -> Result<Self, UpstreamError> {
        let mut pending = HashSet::new();
        let mut reserved = HashSet::new();
        for message in messages {
            if message.role == Role::Assistant {
                for call in message.tool_calls.iter().flatten() {
                    if !pending.insert(call.id.as_str()) {
                        return Err(native::invalid("overlapping tool calls with the same ID"));
                    }
                    reserved.insert(call.id.as_str());
                }
            } else if message.role == Role::Tool {
                let id = message
                    .tool_call_id
                    .as_deref()
                    .ok_or_else(|| native::invalid("missing tool call ID"))?;
                pending.remove(id);
            }
        }
        Ok(Self {
            reserved,
            occurrences: HashMap::new(),
        })
    }

    fn allocate(&mut self, id: &'a str) -> String {
        let occurrence = self.occurrences.entry(id).or_default();
        loop {
            *occurrence += 1;
            if *occurrence == 1 {
                return id.to_owned();
            }
            let candidate = format!("{id}_occ{occurrence}");
            if !self.reserved.contains(candidate.as_str()) {
                return candidate;
            }
        }
    }
}

fn body(
    c: &ProviderConnection,
    model: &str,
    req: &ChatCompletionRequest,
    signatures: &Signatures,
) -> Result<Value, UpstreamError> {
    let project = project(c)?;
    let upstream = alias(model);
    let mut contents: Vec<Value> = Vec::new();
    let mut system = Vec::new();
    let mut ids = ToolIds::validate(&req.messages)?;
    let allow_sentinel = std::env::var("ANTIGRAVITY_ALLOW_SIGNATURE_BYPASS").as_deref() != Ok("0");
    for (index, m) in req.messages.iter().enumerate() {
        if matches!(m.role, Role::System | Role::Developer) {
            system.push(json!({"text":native::text(&m.content)?}));
            continue;
        }
        if m.role == Role::Tool {
            continue;
        }
        let mut parts = Vec::new();
        let mut responses = Vec::new();
        match &m.content {
            Some(MessageContent::Text(s)) if !s.is_empty() => parts.push(json!({"text":s})),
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
            _ => {}
        }
        if m.role == Role::Assistant
            && let Some(calls) = &m.tool_calls
        {
            let results: HashMap<_, _> = req.messages[index + 1..]
                .iter()
                .take_while(|next| !matches!(next.role, Role::Assistant | Role::User))
                .filter(|next| next.role == Role::Tool)
                .filter_map(|next| Some((next.tool_call_id.as_deref()?, &next.content)))
                .collect();
            for call in calls {
                let Some(result) = results.get(call.id.as_str()) else {
                    continue;
                };
                let id = ids.allocate(&call.id);
                let args: Value = serde_json::from_str(&call.function.arguments)
                    .map_err(|_| native::invalid("invalid tool call arguments"))?;
                let signature = signatures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(c.id.clone(), req.history_scope.clone(), call.id.clone()))
                    .cloned()
                    .or_else(|| allow_sentinel.then(|| SKIP_SIGNATURE.to_owned()));
                let mut part =
                    json!({"functionCall":{"id":id,"name":call.function.name,"args":args}});
                if let Some(signature) = signature {
                    part["thoughtSignature"] = Value::String(signature);
                }
                parts.push(part);
                responses.push(json!({"functionResponse":{"id":id,"name":call.function.name,"response":{"result":result}}}));
            }
        }
        if parts.is_empty() {
            continue;
        }
        let role = if m.role == Role::Assistant {
            "model"
        } else {
            "user"
        };
        match contents.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(a) = last["parts"].as_array_mut() {
                    a.extend(parts);
                }
            }
            _ => contents.push(json!({"role":role,"parts":parts})),
        }
        if !responses.is_empty() {
            contents.push(json!({"role":"user","parts":responses}));
        }
    }
    while contents.last().is_some_and(|c| c["role"] == "model") {
        contents.pop();
    }
    if contents.is_empty() {
        return Err(native::invalid("Cloud Code requires a user turn"));
    }
    // Upstream answers 429 to large systemInstruction payloads, so client system
    // content travels at the start of the first turn instead.
    if !system.is_empty()
        && let Some(first) = contents[0]["parts"].as_array_mut()
    {
        first.splice(0..0, system);
    }
    let mut request = json!({
        "contents":contents,
        "systemInstruction":{"role":"system","parts":[{"text":DEFAULT_SYSTEM}]},
    });
    let mut cfg = json!({});
    if let Some(t) = req.temperature {
        cfg["temperature"] = json!(t);
    }
    if let Some(p) = req.top_p {
        cfg["topP"] = json!(p);
    }
    if let Some(s) = &req.stop {
        cfg["stopSequences"] = if s.is_string() { json!([s]) } else { s.clone() };
    }
    let thinking = thinking_config(upstream, req);
    let budget = thinking
        .as_ref()
        .and_then(|t| t["thinkingBudget"].as_u64())
        .unwrap_or(0);
    if let Some(m) = req.max_completion_tokens.or(req.max_tokens) {
        let wanted = if u64::from(m) <= budget {
            budget + 1
        } else {
            u64::from(m)
        };
        cfg["maxOutputTokens"] = json!(wanted.min(output_cap(upstream)));
    }
    if let Some(t) = thinking {
        cfg["thinkingConfig"] = t;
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
                    "required" | "any" => "ANY",
                    "auto" => "VALIDATED",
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
    Ok(json!({
        "project":project,
        "requestId":format!("agent/{}/{}",chrono::Utc::now().timestamp_millis(),&Uuid::new_v4().simple().to_string()[..8]),
        "request":request,
        "model":upstream,
        "requestType":"agent",
        "userAgent":"antigravity",
    }))
}
struct CloudCode {
    tools: u32,
    terminal: Option<FinishReason>,
    pending_signature: Option<String>,
    connection: String,
    history_scope: Option<String>,
    signatures: Signatures,
}
impl CloudCode {
    fn remember(&mut self, call_id: &str) {
        if let Some(sig) = self.pending_signature.take() {
            self.signatures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(
                    (
                        self.connection.clone(),
                        self.history_scope.clone(),
                        call_id.to_owned(),
                    ),
                    sig,
                );
        }
    }
}
impl SseProtocol for CloudCode {
    fn finish(&mut self) -> Result<Vec<Event>, UpstreamError> {
        Ok(self.terminal.take().map(Event::End).into_iter().collect())
    }
    fn event(&mut self, v: &Value) -> Result<Vec<Event>, UpstreamError> {
        let r = v.get("response").unwrap_or(v);
        if v.get("error").is_some() || r.get("error").is_some() {
            return Err(native::protocol("Cloud Code request failed"));
        }
        let mut out = Vec::new();
        if let Some(u) = r.get("usageMetadata").or_else(|| v.get("usageMetadata")) {
            let input = u["promptTokenCount"].as_u64().unwrap_or(0);
            let thinking = u["thoughtsTokenCount"].as_u64().unwrap_or(0);
            let total = u["totalTokenCount"].as_u64();
            let candidates = u["candidatesTokenCount"]
                .as_u64()
                .filter(|n| *n > 0)
                .unwrap_or_else(|| {
                    total
                        .unwrap_or(0)
                        .saturating_sub(input)
                        .saturating_sub(thinking)
                });
            let mut usage = native::usage(input, candidates.saturating_add(thinking), total);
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
            if let Some(sig) = p
                .get("thoughtSignature")
                .or_else(|| p.get("thought_signature"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.pending_signature = Some(sig.to_owned());
            }
            if let Some(t) = p["text"].as_str().filter(|t| !t.is_empty()) {
                out.push(if p["thought"] == true {
                    Event::Summary(t.into())
                } else {
                    Event::Text(t.into())
                });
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
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
                self.remember(&id);
                out.push(Event::Tool {
                    index: self.tools,
                    id: Some(id),
                    name: Some(name.to_owned()),
                    args: Some(match &f["args"] {
                        Value::Null => "{}".into(),
                        Value::String(s) if s.is_empty() => "{}".into(),
                        Value::String(s) => match serde_json::from_str::<Value>(s) {
                            Ok(v) if v.is_object() || v.is_array() => v.to_string(),
                            _ => f["args"].to_string(),
                        },
                        args => args.to_string(),
                    }),
                });
                self.tools += 1;
            }
        }
        if let Some(reason) = c["finishReason"].as_str() {
            self.terminal = Some(match reason {
                "MAX_TOKENS" => FinishReason::Length,
                "SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "RECITATION"
                | "IMAGE_SAFETY" => FinishReason::ContentFilter,
                _ if self.tools > 0 => FinishReason::ToolCalls,
                _ => FinishReason::Stop,
            });
        }
        Ok(out)
    }
}
#[async_trait]
impl ProviderExecutor for AntigravityProvider {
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
        let payload = body(c, model, req, &self.signatures)?;
        let agent = user_agent(c);
        let mut last = None;
        for (i, url) in self.endpoints.iter().enumerate() {
            let more = i + 1 < self.endpoints.len();
            let b = self
                .client
                .post(url)
                .bearer_auth(token)
                .header("accept", "text/event-stream")
                .header("user-agent", &agent)
                .json(&payload);
            let r = match b.send().await {
                Ok(r) => r,
                Err(e) if more => {
                    tracing::warn!(
                        timeout = e.is_timeout(),
                        "Cloud Code endpoint unreachable, trying next"
                    );
                    last = Some(e.into());
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if r.status().is_success() {
                let codec = CloudCode {
                    tools: 0,
                    terminal: None,
                    pending_signature: None,
                    connection: c.id.clone(),
                    history_scope: req.history_scope.clone(),
                    signatures: self.signatures.clone(),
                };
                return native::deliver(req, native::sse(r, codec, native::Chunks::new(req))?)
                    .await;
            }
            let status = r.status().as_u16();
            let (err, _) = native::rejected(r, self.kind()).await;
            if !(more && matches!(status, 404 | 429 | 500 | 502 | 503 | 504)) {
                return Err(err);
            }
            last = Some(err);
        }
        Err(last.unwrap_or_else(|| native::protocol("no Cloud Code endpoint configured")))
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        let token = native::refresh_token(c, self.kind())?;
        let custom = native::property(c, "oauthClient")
            .and_then(|v| v.strip_prefix("custom:"))
            .zip(native::property(c, "clientId"))
            .filter(|(marker, id)| marker == id)
            .zip(native::property(c, "clientSecret"))
            .map(|((_, id), secret)| (id, secret));
        let default_id = PublicCred::AntigravityId.resolve_public_cred();
        let default_secret = PublicCred::AntigravitySecret.resolve_public_cred();
        let (id, secret) = custom.unwrap_or((&default_id, &default_secret));
        native::refreshed(
            self.kind(),
            self.client
                .post(&self.issuer)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(native::form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", token),
                    ("client_id", id),
                    ("client_secret", secret),
                ])),
        )
        .await
    }
}
#[cfg(test)]
impl AntigravityProvider {
    pub(crate) fn fixture(client: reqwest::Client, url: &str) -> Self {
        native::assert_fixture_origin(url);
        Self::with_urls(
            client,
            vec![format!("{url}{STREAM_PATH}")],
            format!("{url}/token"),
        )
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
