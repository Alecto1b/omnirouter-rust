use super::{eventstream, quota, request, thinking};
use crate::native::{self, Event};
use async_trait::async_trait;
use futures_util::StreamExt;
use omniroute_core::{config::Kiro429Policy, error::UpstreamError, types::*};
use reqwest::Client;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use uuid::Uuid;

const KIRO_RUNTIME: &str = "https://runtime.us-east-1.kiro.dev/generateAssistantResponse";
const SOCIAL_REFRESH: &str = "https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken";
const PROFILE_REGIONS: [&str; 2] = ["us-east-1", "eu-central-1"];
const TOOL_WRAPPER: &str = "tool_call";
const FALLBACK_400: [&str; 2] = [
    "profileArn is required for this request",
    "Improperly formed request",
];

pub struct KiroProvider {
    client: Client,
    retry_policy: Kiro429Policy,
    history: Arc<thinking::ThinkingHistoryCache>,
    endpoints: Option<Vec<String>>,
    issuer: Option<String>,
}
impl KiroProvider {
    pub fn new(client: Client, retry_policy: Kiro429Policy) -> Self {
        Self {
            client,
            retry_policy,
            history: Arc::default(),
            endpoints: None,
            issuer: None,
        }
    }
    fn endpoints(&self, c: &ProviderConnection) -> Vec<String> {
        if let Some(e) = &self.endpoints {
            return e.clone();
        }
        let region = runtime_region(c);
        let regional = format!("{}/generateAssistantResponse", runtime_host(region));
        let codewhisperer_only = matches!(
            native::property(c, "authMethod"),
            Some("api_key" | "idc" | "external_idp")
        );
        if region == "us-east-1" && !codewhisperer_only {
            vec![KIRO_RUNTIME.to_owned(), regional]
        } else {
            vec![regional]
        }
    }
    async fn send_with_429_retry(
        &self,
        c: &ProviderConnection,
        url: &str,
        body: &Value,
    ) -> Result<reqwest::Response, UpstreamError> {
        let attempts = self.retry_policy.max_attempts.max(1);
        let mut attempt = 1;
        loop {
            let r = auth(self.client.post(url), c)?
                .header("content-type", "application/json")
                .header("accept", "application/vnd.amazon.eventstream")
                .header(
                    "x-amz-target",
                    "AmazonCodeWhispererStreamingService.GenerateAssistantResponse",
                )
                .header("user-agent", "AWS-SDK-JS/3.0.0 kiro-ide/1.0.0")
                .header("x-amz-user-agent", "aws-sdk-js/3.0.0 kiro-ide/1.0.0")
                .header("amz-sdk-request", "attempt=1; max=3")
                .header("amz-sdk-invocation-id", Uuid::new_v4().to_string())
                .header("x-amzn-bedrock-cache-control", "enable")
                .header("anthropic-beta", "prompt-caching-2024-07-31")
                .json(body)
                .send()
                .await?;
            if r.status().as_u16() != 429 || attempt >= attempts {
                return Ok(r);
            }
            tracing::warn!(
                attempt,
                attempts,
                "Kiro 429, retrying with fresh invocation id"
            );
            drop(r);
            if let Some(d) = retry_delay(self.retry_policy) {
                tokio::time::sleep(d).await;
            }
            attempt += 1;
        }
    }
}

fn region_of_arn(arn: &str) -> Option<&str> {
    arn.strip_prefix("arn:aws:codewhisperer:")?
        .split(':')
        .next()
        .and_then(region)
}
fn runtime_region(c: &ProviderConnection) -> &str {
    native::property(c, "profileArn")
        .and_then(region_of_arn)
        .or_else(|| native::property(c, "region").filter(|r| PROFILE_REGIONS.contains(r)))
        .unwrap_or("us-east-1")
}
pub(super) fn runtime_host(region: &str) -> String {
    if region == "us-east-1" {
        "https://codewhisperer.us-east-1.amazonaws.com".into()
    } else {
        format!("https://q.{region}.amazonaws.com")
    }
}
pub(super) fn usage_url(c: &ProviderConnection) -> String {
    format!("{}/", runtime_host(runtime_region(c)))
}
fn region(v: &str) -> Option<&str> {
    // Accept canonical region components only; the resulting hostname always
    // has exactly the AWS service, region and fixed amazonaws.com suffix.
    let a: Vec<_> = v.split('-').collect();
    (v.len() < 32
        && (3..=4).contains(&a.len())
        && a[0].len() == 2
        && a[..a.len() - 1]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
        && a.last()
            .is_some_and(|s| s.len() == 1 && s.bytes().all(|b| b.is_ascii_digit())))
    .then_some(v)
}
pub(super) fn auth(
    builder: reqwest::RequestBuilder,
    c: &ProviderConnection,
) -> Result<reqwest::RequestBuilder, UpstreamError> {
    let b = builder.bearer_auth(native::token(c, ProviderKind::Kiro)?);
    Ok(match native::property(c, "authMethod") {
        Some("api_key") => b.header("tokentype", "API_KEY"),
        Some("external_idp") => b.header("TokenType", "EXTERNAL_IDP"),
        _ => b,
    })
}
/// Mirrors the operator's KIRO_429_* patch: no delay unless a maximum is set,
/// then a uniform delay in [min, max).
fn retry_delay(policy: Kiro429Policy) -> Option<Duration> {
    let (min, max) = (policy.min_delay, policy.max_delay.max(policy.min_delay));
    if max.is_zero() {
        return None;
    }
    let span = (max - min).as_millis().max(1) as u64;
    let jitter = (Uuid::new_v4().as_u128() % u128::from(span)) as u64;
    Some(min + Duration::from_millis(jitter)).filter(|d| !d.is_zero())
}
fn falls_back(status: u16, body: &str) -> bool {
    matches!(status, 401 | 403 | 404)
        || (status == 400 && FALLBACK_400.iter().any(|m| body.contains(m)))
}

#[derive(Default)]
struct Turn {
    reasoning: String,
    signature: String,
    redacted: String,
    text: String,
    tool_ids: Vec<String>,
}
#[derive(Default)]
enum ToolInput {
    #[default]
    Empty,
    Streamed,
    WrapperText(String),
    Object(String),
}

struct ToolState {
    index: u32,
    name: String,
    input: ToolInput,
}

#[derive(Default)]
struct AwsFrames {
    inline: Option<thinking::InlineThinkingSplitter>,
    tool_budget: usize,
    calls: HashMap<String, ToolState>,
    direct_calls: u32,
    stopped: bool,
    metered: bool,
    recognized: bool,
    finish: Option<FinishReason>,
    context_percent: Option<f64>,
    usage: Option<Usage>,
    cached_tokens: Option<u64>,
    content_length: u64,
    turn: Turn,
}
impl AwsFrames {
    fn content(&mut self, t: &str, out: &mut Vec<Event>) {
        let Some(splitter) = self.inline.as_mut() else {
            self.turn.text.push_str(t);
            out.push(Event::Text(t.to_owned()));
            return;
        };
        for part in splitter.split(t) {
            match part {
                thinking::InlineSegment::Content(s) => {
                    self.turn.text.push_str(&s);
                    out.push(Event::Text(s));
                }
                thinking::InlineSegment::Reasoning(s) => out.push(Event::Summary(s)),
            }
        }
    }
    fn event(&mut self, f: eventstream::EventFrame) -> Result<Vec<Event>, UpstreamError> {
        if f.headers
            .get(":message-type")
            .is_some_and(|t| matches!(t.as_str(), "exception" | "error"))
        {
            tracing::warn!("Kiro stream exception");
            return Err(native::protocol("Kiro returned a stream exception"));
        }
        let kind = f
            .headers
            .get(":event-type")
            .map(String::as_str)
            .unwrap_or("");
        let v = f.payload.unwrap_or(Value::Null);
        let mut out = vec![];
        if let Some(r) = thinking::extract_reasoning_fields(kind, &v) {
            self.recognized = true;
            self.turn.signature.push_str(&r.signature);
            self.turn.redacted.push_str(&r.redacted);
            if !r.text.is_empty() {
                self.turn.reasoning.push_str(&r.text);
                out.push(Event::Summary(r.text));
            }
            return Ok(out);
        }
        match kind {
            "assistantResponseEvent" | "codeEvent" => {
                let t = v["content"]
                    .as_str()
                    .ok_or_else(|| native::protocol("invalid Kiro content event"))?;
                if self.stopped {
                    return Err(native::protocol("unexpected content after message stop"));
                }
                self.recognized = true;
                if !t.is_empty() {
                    if kind == "assistantResponseEvent" {
                        self.content_length += t.encode_utf16().count() as u64;
                    }
                    self.content(t, &mut out);
                }
            }
            "toolUseEvent" => {
                if self.stopped {
                    return Err(native::protocol("unexpected tool after message stop"));
                }
                for t in v
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_else(|| std::slice::from_ref(&v))
                {
                    self.tool(t, &mut out)?;
                }
                self.recognized = true;
            }
            "messageStopEvent" => {
                self.stopped = true;
                self.finish = match v["stopReason"].as_str() {
                    Some("max_tokens" | "length") => Some(FinishReason::Length),
                    Some("content_filter") => Some(FinishReason::ContentFilter),
                    _ => None,
                };
            }
            "meteringEvent" => self.metered = true,
            "contextUsageEvent" => {
                if let Some(pct) = v["contextUsagePercentage"].as_f64().filter(|p| *p > 0.0) {
                    self.context_percent = Some(pct);
                }
            }
            "metricsEvent" | "metadataEvent" => {
                let m = v
                    .get("metricsEvent")
                    .or_else(|| v.get("usage"))
                    .or_else(|| v.pointer("/metadataEvent/usage"))
                    .unwrap_or(&v);
                let i = m["inputTokens"].as_u64().or(m["prompt_tokens"].as_u64());
                let o = m["outputTokens"]
                    .as_u64()
                    .or(m["completion_tokens"].as_u64());
                if i.unwrap_or(0) > 0 || o.unwrap_or(0) > 0 {
                    self.usage = Some(native::usage(i.unwrap_or(0), o.unwrap_or(0), None));
                }
                self.cached_tokens = m["cacheReadInputTokens"]
                    .as_u64()
                    .or(m["cacheReadTokens"].as_u64())
                    .or(m["cache_read_input_tokens"].as_u64())
                    .filter(|n| *n > 0)
                    .or(self.cached_tokens);
            }
            _ => {}
        }
        Ok(out)
    }
    fn tool(&mut self, t: &Value, out: &mut Vec<Event>) -> Result<(), UpstreamError> {
        let id = t["toolUseId"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() < 1024)
            .ok_or_else(|| native::protocol("invalid Kiro tool ID"))?;
        let name = t["name"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() < 1024);
        if !self.calls.contains_key(id) {
            if self.calls.len() >= 128 {
                return Err(native::protocol("too many Kiro tool calls"));
            }
            let name = name.ok_or_else(|| native::protocol("missing Kiro tool name"))?;
            let index = self.direct_calls;
            self.calls.insert(
                id.into(),
                ToolState {
                    index,
                    name: name.into(),
                    input: ToolInput::Empty,
                },
            );
            self.turn.tool_ids.push(id.into());
            if name != TOOL_WRAPPER {
                self.direct_calls += 1;
                out.push(Event::Tool {
                    index,
                    id: Some(id.into()),
                    name: Some(name.into()),
                    args: Some(String::new()),
                });
            }
        }
        let call = self.calls.get_mut(id).expect("inserted");
        if name.is_some_and(|s| s != call.name) {
            return Err(native::protocol("Kiro tool name changed"));
        }
        let Some(v) = t.get("input") else {
            return Ok(());
        };
        match v {
            Value::String(s) if call.name == TOOL_WRAPPER => {
                self.tool_budget = self.tool_budget.saturating_add(s.len());
                match &mut call.input {
                    ToolInput::Empty => call.input = ToolInput::WrapperText(s.clone()),
                    ToolInput::WrapperText(buffer) => buffer.push_str(s),
                    _ => return Err(native::protocol("mixed Kiro tool argument types")),
                }
            }
            Value::String(s) => {
                if matches!(call.input, ToolInput::Object(_)) {
                    return Err(native::protocol("mixed Kiro tool argument types"));
                }
                call.input = ToolInput::Streamed;
                out.push(Event::Tool {
                    index: call.index,
                    id: None,
                    name: None,
                    args: Some(s.into()),
                });
            }
            Value::Object(_) => {
                match &call.input {
                    ToolInput::Object(previous) => self.tool_budget -= previous.len(),
                    ToolInput::Empty => {}
                    _ => return Err(native::protocol("mixed Kiro tool argument types")),
                }
                let encoded = v.to_string();
                self.tool_budget = self.tool_budget.saturating_add(encoded.len());
                call.input = ToolInput::Object(encoded);
            }
            _ => return Err(native::protocol("invalid Kiro tool argument type")),
        }
        if self.tool_budget > 4 * 1024 * 1024 {
            return Err(native::protocol("Kiro tool arguments exceed limit"));
        }
        Ok(())
    }
    fn finish(&mut self, model: &str) -> Result<Vec<Event>, UpstreamError> {
        if !self.stopped && !(self.recognized && self.metered) {
            return Err(native::protocol("incomplete Kiro event stream"));
        }
        let mut out = vec![];
        match self.inline.as_mut().and_then(|s| s.flush()) {
            Some(thinking::InlineSegment::Content(s)) => {
                self.turn.text.push_str(&s);
                out.push(Event::Text(s));
            }
            Some(thinking::InlineSegment::Reasoning(s)) => out.push(Event::Summary(s)),
            None => {}
        }
        let tools = !self.calls.is_empty();
        for id in &self.turn.tool_ids {
            let call = self.calls.remove(id).expect("registered tool");
            let args = match call.input {
                ToolInput::Object(s) | ToolInput::WrapperText(s) => s,
                _ if call.name == TOOL_WRAPPER => {
                    return Err(native::protocol("missing Kiro wrapper arguments"));
                }
                _ => continue,
            };
            let index = if call.name == TOOL_WRAPPER {
                let input: Value = serde_json::from_str(&args)
                    .map_err(|_| native::protocol("invalid Kiro wrapper JSON"))?;
                if input["name"].as_str().is_none_or(|s| s.trim().is_empty())
                    || input.get("arguments").is_none()
                {
                    return Err(native::protocol("invalid Kiro wrapper arguments"));
                }
                let index = self.direct_calls;
                self.direct_calls += 1;
                out.push(Event::Tool {
                    index,
                    id: Some(id.clone()),
                    name: Some(call.name),
                    args: Some(String::new()),
                });
                index
            } else {
                call.index
            };
            out.push(Event::Tool {
                index,
                id: None,
                name: None,
                args: Some(args),
            });
        }
        let mut usage = self.usage.take().unwrap_or_else(|| {
            let window = match model {
                "claude-sonnet-5" => 1_000_000.0,
                "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => 272_000.0,
                _ => 200_000.0,
            };
            let total =
                (self.context_percent.unwrap_or_default().min(100.0) * window / 100.0) as u64;
            let completion = (self.content_length / 4).max(u64::from(self.content_length > 0));
            native::usage(total.saturating_sub(completion), completion, None)
        });
        if usage.total_tokens > 0 || self.cached_tokens.is_some() {
            usage.prompt_tokens_details = self
                .cached_tokens
                .map(|cached_tokens| PromptTokensDetails { cached_tokens });
            out.push(Event::Usage(usage));
        }
        out.push(Event::End(self.finish.unwrap_or(if tools {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        })));
        Ok(out)
    }
}
#[async_trait]
impl ProviderExecutor for KiroProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Kiro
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
        let up = request::resolve(model, req)?;
        let conversation = request::conversation_id(req.history_scope.as_deref(), c, req);
        let original = request::body(c, &up, req, conversation)?;
        let mut prepared = original.clone();
        let prep = self.history.prepare_payload(&mut prepared);
        let urls = self.endpoints(c);
        let mut response = None;
        for (i, url) in urls.iter().enumerate() {
            let more = i + 1 < urls.len();
            let r = match self.send_with_429_retry(c, url, &prepared).await {
                Ok(r) => r,
                Err(e) if more => {
                    tracing::warn!(class = ?e.class(), "Kiro endpoint unreachable, trying next");
                    continue;
                }
                Err(e) => return Err(e),
            };
            if r.status().is_success() {
                response = Some(r);
                break;
            }
            let status = r.status().as_u16();
            let (err, text) = native::rejected(r, self.kind()).await;
            if status == 400 && prep.modified && thinking::is_retryable_thinking_400(&text) {
                self.history.evict_keys(&prep.injected_keys);
                let retry = self
                    .send_with_429_retry(c, url, &prep.original_payload)
                    .await?;
                if retry.status().is_success() {
                    response = Some(retry);
                    break;
                }
                let status = retry.status().as_u16();
                let (err, text) = native::rejected(retry, self.kind()).await;
                if more && falls_back(status, &text) {
                    continue;
                }
                return Err(err);
            }
            if more && falls_back(status, &text) {
                continue;
            }
            return Err(err);
        }
        let r =
            response.ok_or_else(|| native::protocol("no Kiro endpoint accepted the request"))?;
        let mime = r
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or("")
            .trim()
            .to_owned();
        if !matches!(
            mime.as_str(),
            "application/vnd.amazon.eventstream" | "application/octet-stream"
        ) {
            return Err(native::protocol("expected AWS EventStream"));
        }
        let inline = prepared
            .pointer("/conversationState/currentMessage/userInputMessage/content")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("<thinking_mode>enabled</thinking_mode>"));
        let history = self.history.clone();
        let conversation = conversation.to_string();
        let mut out = native::Chunks::new(req);
        let stream = async_stream::try_stream! {
            let mut stream = r.bytes_stream();
            let mut decoder = eventstream::EventStreamDecoder::new();
            let mut parser = AwsFrames { inline: inline.then(Default::default), ..Default::default() };
            while let Some(bytes) = stream.next().await {
                for slice in bytes?.chunks(16384) {
                    decoder.push(slice);
                    while let Some(f) = decoder.next_frame().map_err(|_| native::protocol("invalid Kiro event frame"))? {
                        for chunk in out.translate(parser.event(f)?)? { yield chunk; }
                    }
                }
            }
            if !decoder.is_empty() { Err(native::protocol("truncated Kiro event frame"))?; }
            let terminal = out.translate(parser.finish(&up.model)?)?;
            let t = &parser.turn;
            history.record_turn(&conversation, &t.reasoning, &t.signature, &t.redacted, &t.tool_ids, &t.text);
            for chunk in terminal { yield chunk; }
        };
        native::deliver(req, Box::pin(stream)).await
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        let token = native::refresh_token(c, self.kind())?;
        let method = native::property(c, "authMethod");
        if matches!(method, Some("api_key")) {
            return Err(native::refresh_error("API key connections do not refresh"));
        }
        let oidc = native::property(c, "clientId")
            .zip(native::property(c, "clientSecret"))
            .filter(|_| method != Some("imported"));
        let (url, body) = match oidc {
            Some((id, secret)) => {
                let r = native::property(c, "region").unwrap_or("us-east-1");
                let r =
                    region(r).ok_or_else(|| native::refresh_error("invalid AWS OIDC region"))?;
                (
                    format!("https://oidc.{r}.amazonaws.com/token"),
                    json!({"clientId":id,"clientSecret":secret,"refreshToken":token,"grantType":"refresh_token"}),
                )
            }
            None if matches!(method, Some("builder-id" | "builder_id" | "idc")) => {
                return Err(native::refresh_error("missing registered OIDC client"));
            }
            None => (SOCIAL_REFRESH.to_owned(), json!({"refreshToken":token})),
        };
        let url = self.issuer.clone().unwrap_or(url);
        native::refreshed(
            self.kind(),
            self.client
                .post(url)
                .header("accept", "application/json")
                .json(&body),
        )
        .await
    }
}

pub(super) async fn check_quota(
    client: &Client,
    c: &ProviderConnection,
) -> Result<bool, UpstreamError> {
    quota::check(client, c, &usage_url(c)).await
}

#[cfg(test)]
impl KiroProvider {
    pub(crate) fn fixture(client: reqwest::Client, url: &str) -> Self {
        native::assert_fixture_origin(url);
        let mut p = Self::new(
            client,
            Kiro429Policy {
                max_attempts: 2,
                min_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(2),
            },
        );
        p.endpoints = Some(vec![format!("{url}/generateAssistantResponse")]);
        p.issuer = Some(format!("{url}/refreshToken"));
        p
    }
    pub(crate) async fn fixture_check_quota(
        &self,
        c: &ProviderConnection,
        url: &str,
    ) -> Result<bool, UpstreamError> {
        native::assert_fixture_origin(url);
        quota::check(&self.client, c, url).await
    }
}
#[cfg(test)]
mod policy_tests {
    use super::*;
    #[test]
    fn zero_max_delay_retries_immediately_like_the_node_patch() {
        let p = Kiro429Policy {
            max_attempts: 200,
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        };
        assert_eq!(retry_delay(p), None);
        let p = Kiro429Policy {
            max_delay: Duration::from_millis(50),
            min_delay: Duration::from_millis(10),
            ..p
        };
        let d = retry_delay(p).unwrap();
        assert!(d >= Duration::from_millis(10) && d < Duration::from_millis(50));
    }
    #[test]
    fn region_never_controls_host_suffix() {
        for s in [
            "us-east-1.example.org",
            "eu/central/1",
            "x.amazonaws.com@bad",
            "eu-central-1:44",
            "eu--1",
            "US-East-1",
        ] {
            assert!(region(s).is_none());
        }
        assert_eq!(region("eu-central-1"), Some("eu-central-1"));
        assert_eq!(
            region_of_arn("arn:aws:codewhisperer:eu-central-1:1:profile/x"),
            Some("eu-central-1")
        );
    }
    #[test]
    fn endpoint_fallback_matches_node_rules() {
        assert!(falls_back(403, ""));
        assert!(falls_back(400, "x Improperly formed request y"));
        assert!(!falls_back(400, "ValidationException"));
        assert!(!falls_back(429, ""));
        assert!(!falls_back(500, ""));
    }
}
