//! Common transport invariants for the three native streaming protocols.
//! Inbound JSON may never choose a credential, host, header, or OAuth issuer.
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use omniroute_core::{
    error::{UpstreamClass, UpstreamError},
    types::*,
};
use omniroute_translator::sse::Decoder;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;
use uuid::Uuid;

pub(crate) fn protocol(s: &'static str) -> UpstreamError {
    UpstreamError::Protocol(s.into())
}
pub(crate) fn invalid(s: &'static str) -> UpstreamError {
    UpstreamError::http(400, s)
}
pub(crate) fn refresh_error(s: &'static str) -> UpstreamError {
    UpstreamError::Refresh(s.into())
}
pub(crate) fn property<'a>(c: &'a ProviderConnection, key: &str) -> Option<&'a str> {
    c.provider_specific_data
        .get(key)?
        .as_str()
        .filter(|s| !s.trim().is_empty())
}
pub(crate) fn token(c: &ProviderConnection, k: ProviderKind) -> Result<&str, UpstreamError> {
    if !c.is_active || c.provider != k {
        return Err(protocol("inactive or mismatched provider connection"));
    }
    c.access_token
        .as_ref()
        .map(Secret::expose)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| UpstreamError::http(401, "no access token for this connection"))
}
pub(crate) fn refresh_token(
    c: &ProviderConnection,
    k: ProviderKind,
) -> Result<&str, UpstreamError> {
    if !c.is_active || c.provider != k {
        return Err(refresh_error("inactive or mismatched provider connection"));
    }
    c.refresh_token
        .as_ref()
        .map(Secret::expose)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| refresh_error("refresh credential missing; re-authentication required"))
}
pub(crate) fn http_error(r: &reqwest::Response) -> UpstreamError {
    let status = r.status().as_u16();
    let retry_after = r
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            if let Ok(n) = v.trim().parse::<u64>() {
                return Some(Duration::from_secs(n));
            }
            let when = DateTime::parse_from_rfc2822(v).ok()?;
            Some(
                (when.with_timezone(&Utc) - Utc::now())
                    .to_std()
                    .unwrap_or_default(),
            )
        });
    UpstreamError::Http {
        status,
        class: UpstreamClass::from_status(status),
        message: "upstream rejected request".to_owned(),
        retry_after,
        cap_retry_after: false,
    }
}
pub(crate) async fn rejected(
    r: reqwest::Response,
    provider: ProviderKind,
) -> (UpstreamError, String) {
    let mut err = http_error(&r);
    let body = bounded_text(r, 8 * 1024).await;
    if let UpstreamError::Http {
        status,
        class,
        retry_after,
        cap_retry_after,
        ..
    } = &mut err
    {
        if retry_after.is_none() && provider == ProviderKind::Antigravity {
            if let Some((delay, capped)) = super::antigravity::retry_hint(&body) {
                *retry_after = Some(delay);
                *cap_retry_after = capped;
            }
        } else if retry_after.is_none() {
            *retry_after = body_retry_after(&body);
        }
        if provider == ProviderKind::Antigravity
            && *status == 429
            && super::antigravity::exhausted(&body)
        {
            *class = UpstreamClass::Quota;
        }
        if provider == ProviderKind::Codex
            && matches!(*status, 429 | 502 | 503)
            && let Ok(data) = serde_json::from_str::<Value>(&body)
        {
            let error = data.get("error").unwrap_or(&data);
            codex_error_detail(error, *status, class, retry_after);
        }
    }
    tracing::warn!(
        provider = provider.as_str(),
        status = err.client_status().as_u16(),
        class = ?err.class(),
        "upstream rejected request"
    );
    (err, body)
}

pub(crate) fn codex_error_detail(
    error: &Value,
    status: u16,
    class: &mut UpstreamClass,
    retry_after: &mut Option<Duration>,
) {
    if matches!(status, 502 | 503) && error["code"] == "server_is_overloaded" {
        *class = UpstreamClass::ModelCapacity;
    }
    if status != 429 || retry_after.is_some() {
        return;
    }
    let now = Utc::now().timestamp();
    *retry_after = error["resets_at"]
        .as_i64()
        .filter(|t| *t > now)
        .map(|t| Duration::from_secs((t - now) as u64))
        .or_else(|| {
            error["resets_in_seconds"]
                .as_u64()
                .filter(|t| *t > 0)
                .map(Duration::from_secs)
        });
}
async fn bounded_text(mut r: reqwest::Response, limit: usize) -> String {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = r.chunk().await {
        bytes.extend_from_slice(&chunk[..chunk.len().min(limit - bytes.len())]);
        if bytes.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
/// Google `RetryInfo.retryDelay` ("26s", "1.5s", "500ms") and `quotaResetDelay`.
fn body_retry_after(body: &str) -> Option<Duration> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.pointer("/error/details")?
        .as_array()?
        .iter()
        .find_map(|d| {
            d.get("retryDelay")
                .or_else(|| d.pointer("/metadata/quotaResetDelay"))
                .and_then(Value::as_str)
                .and_then(google_duration)
        })
}
fn google_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (n, scale) = if let Some(ms) = s.strip_suffix("ms") {
        (ms, 0.001)
    } else {
        (s.strip_suffix('s')?, 1.0)
    };
    let secs = n
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)?
        * scale;
    Some(Duration::from_secs_f64(secs.min(86_400.0)))
}
pub(crate) async fn response(
    r: reqwest::RequestBuilder,
    provider: ProviderKind,
) -> Result<reqwest::Response, UpstreamError> {
    let r = r.send().await?;
    if !r.status().is_success() {
        return Err(rejected(r, provider).await.0);
    }
    Ok(r)
}
pub(crate) async fn limited_json(
    mut r: reqwest::Response,
    limit: usize,
) -> Result<Value, UpstreamError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        if chunk.len() > limit - bytes.len() {
            return Err(protocol("upstream JSON exceeds limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| protocol("invalid upstream JSON"))
}
pub(crate) fn form(fields: &[(&str, &str)]) -> String {
    let mut tmp = reqwest::Url::parse("https://localhost/").expect("static encoding base");
    tmp.query_pairs_mut().extend_pairs(fields.iter().copied());
    tmp.query().unwrap_or_default().to_owned()
}
pub(crate) async fn refreshed(
    provider: ProviderKind,
    builder: reqwest::RequestBuilder,
) -> Result<RefreshedTokens, UpstreamError> {
    // This is a single use grant; never retry it automatically.
    let r = builder.header("accept", "application/json").send().await?;
    if !r.status().is_success() {
        let status = r.status().as_u16();
        tracing::warn!(provider = provider.as_str(), status, class = ?UpstreamClass::from_status(status), "token refresh rejected");
        return Err(UpstreamError::Refresh(format!(
            "token endpoint returned HTTP {status}"
        )));
    }
    let v = limited_json(r, 64 * 1024).await?;
    let get = |snake: &str, camel: &str| {
        v.get(snake)
            .or_else(|| v.get(camel))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let access = get("access_token", "accessToken")
        .ok_or_else(|| refresh_error("OAuth response missing access token"))?;
    let ttl = v
        .get("expires_in")
        .or(v.get("expiresIn"))
        .map(|v| {
            v.as_i64()
                .filter(|s| *s > 0)
                .ok_or_else(|| refresh_error("invalid OAuth expiry"))
        })
        .transpose()?;
    let expires_at = ttl
        .map(|s| {
            chrono::Duration::try_seconds(s)
                .and_then(|d| Utc::now().checked_add_signed(d))
                .ok_or_else(|| refresh_error("invalid OAuth expiry"))
        })
        .transpose()?;
    Ok(RefreshedTokens {
        access_token: Secret::new(access),
        refresh_token: get("refresh_token", "refreshToken").map(Secret::new),
        expires_at,
        provider_specific_data: None,
    })
}
pub(crate) fn text(content: &Option<MessageContent>) -> Result<String, UpstreamError> {
    match content {
        None => Ok(String::new()),
        Some(MessageContent::Text(s)) => Ok(s.clone()),
        Some(MessageContent::Parts(parts)) => parts
            .iter()
            .map(|p| match p {
                ContentPart::Text { text } => Ok(text.as_str()),
                _ => Err(invalid(
                    "image input is not supported for this message role",
                )),
            })
            .collect(),
    }
}
pub(crate) fn data_image(url: &str) -> Result<(&str, &str), UpstreamError> {
    let (mime, bytes) = url
        .strip_prefix("data:")
        .and_then(|v| v.split_once(";base64,"))
        .ok_or_else(|| invalid("this provider requires inline base64 images"))?;
    if !matches!(
        mime,
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    ) || bytes.is_empty()
    {
        return Err(invalid("unsupported image content"));
    }
    Ok((mime, bytes))
}
pub(crate) fn usage(input: u64, output: u64, total: Option<u64>) -> Usage {
    Usage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: total.unwrap_or_else(|| input.saturating_add(output)),
        ..Default::default()
    }
}

pub(crate) enum Event {
    Text(String),
    Summary(String),
    Tool {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        args: Option<String>,
    },
    Usage(Usage),
    End(FinishReason),
}
pub(crate) struct Chunks {
    id: String,
    model: String,
    created: i64,
    seen_start: bool,
    usage: Option<Usage>,
    emit_usage: bool,
    pub(crate) ended: bool,
}
impl Chunks {
    pub(crate) fn new(req: &ChatCompletionRequest) -> Self {
        Self {
            id: format!("chatcmpl-{}", Uuid::new_v4()),
            model: req.model.clone(),
            created: Utc::now().timestamp(),
            seen_start: false,
            usage: None,
            emit_usage: !req.stream || req.stream_options.as_ref().is_none_or(|o| o.include_usage),
            ended: false,
        }
    }
    fn chunk(&self, delta: Delta, finish_reason: Option<FinishReason>) -> ChatCompletionChunk {
        ChatCompletionChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".into(),
            model: self.model.clone(),
            created: self.created,
            choices: vec![ChunkChoice {
                index: 0,
                delta,
                finish_reason,
            }],
            usage: None,
        }
    }
    pub(crate) fn translate(
        &mut self,
        events: Vec<Event>,
    ) -> Result<Vec<ChatCompletionChunk>, UpstreamError> {
        let mut out = Vec::new();
        for ev in events {
            if self.ended {
                return Err(protocol("unexpected event after completion"));
            }
            if let Event::Usage(u) = ev {
                self.usage = Some(u);
                continue;
            }
            if !self.seen_start {
                out.push(self.chunk(
                    Delta {
                        role: Some(Role::Assistant),
                        ..Default::default()
                    },
                    None,
                ));
                self.seen_start = true;
            }
            let (delta, reason) = match ev {
                Event::Summary(s) => (
                    Delta {
                        reasoning_content: Some(s),
                        ..Default::default()
                    },
                    None,
                ),
                Event::Text(s) => (
                    Delta {
                        content: Some(s),
                        ..Default::default()
                    },
                    None,
                ),
                Event::Tool {
                    index,
                    id,
                    name,
                    args,
                } => (
                    Delta {
                        tool_calls: Some(vec![ToolCallDelta {
                            index,
                            kind: id.as_ref().map(|_| ToolCallKind::Function),
                            id,
                            function: Some(FunctionCallDelta {
                                name,
                                arguments: args,
                            }),
                        }]),
                        ..Default::default()
                    },
                    None,
                ),
                Event::End(r) => {
                    self.ended = true;
                    (Delta::default(), Some(r))
                }
                Event::Usage(_) => unreachable!(),
            };
            out.push(self.chunk(delta, reason));
            if self.ended
                && self.emit_usage
                && let Some(u) = self.usage.take()
            {
                let mut chunk = self.chunk(Delta::default(), None);
                chunk.choices.clear();
                chunk.usage = Some(u);
                out.push(chunk);
            }
        }
        Ok(out)
    }
}
pub(crate) trait SseProtocol: Send + 'static {
    fn finish(&mut self) -> Result<Vec<Event>, UpstreamError> {
        Ok(vec![])
    }
    fn event(&mut self, v: &Value) -> Result<Vec<Event>, UpstreamError>;
}
pub(crate) fn sse(
    r: reqwest::Response,
    mut codec: impl SseProtocol,
    mut out: Chunks,
) -> Result<ChunkStream, UpstreamError> {
    let mime = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or("")
        .trim();
    if !mime.is_empty() && !mime.eq_ignore_ascii_case("text/event-stream") {
        return Err(protocol("expected upstream event stream"));
    }
    Ok(Box::pin(async_stream::try_stream! {
        let mut input=r.bytes_stream();let mut decoder=Decoder::default();
        'body: while let Some(bytes)=input.next().await{
            for b in bytes?{
                let Some(data)=decoder.push_byte(b).map_err(protocol)? else{continue;};
                if data=="[DONE]"{break 'body;}
                let v:Value=serde_json::from_str(&data).map_err(|_|protocol("invalid upstream event JSON"))?;
                for chunk in out.translate(codec.event(&v)?)?{yield chunk;}
                if out.ended{break 'body;}
            }
        }
        if decoder.has_pending_data() { Err(protocol("truncated upstream SSE event"))?; }
        if !out.ended{for chunk in out.translate(codec.finish()?)?{yield chunk;}}
        if !out.ended{Err(protocol("upstream stream ended before completion"))?;}
    }))
}
pub(crate) async fn deliver(
    req: &ChatCompletionRequest,
    mut stream: ChunkStream,
) -> Result<ProviderResponse, UpstreamError> {
    if req.stream {
        // Upstream failures before the first chunk stay retryable on another account.
        let first = match stream.next().await {
            Some(first) => first?,
            None => return Err(protocol("empty upstream response")),
        };
        return Ok(ProviderResponse::Stream(Box::pin(
            futures_util::stream::once(async move { Ok(first) }).chain(stream),
        )));
    }
    let mut text = String::new();
    let mut summary = String::new();
    let mut tools = BTreeMap::<u32, ToolCall>::new();
    let mut last = None;
    let mut usage = None;
    let mut reason = None;
    let mut size = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        for choice in &chunk.choices {
            if let Some(s) = &choice.delta.reasoning_content {
                size = size.saturating_add(s.len());
                summary.push_str(s);
            }
            if let Some(s) = &choice.delta.content {
                size = size.saturating_add(s.len());
                text.push_str(s);
            }
            for t in choice.delta.tool_calls.iter().flatten() {
                if let Some(id) = &t.id {
                    if tools.contains_key(&t.index) || tools.len() >= 128 {
                        return Err(protocol("too many or duplicate tool calls"));
                    }
                    size = size.saturating_add(id.len());
                    tools.insert(
                        t.index,
                        ToolCall {
                            id: id.clone(),
                            kind: ToolCallKind::Function,
                            function: FunctionCall {
                                name: String::new(),
                                arguments: String::new(),
                            },
                        },
                    );
                }
                let tool = tools
                    .get_mut(&t.index)
                    .ok_or_else(|| protocol("tool delta without matching call"))?;
                if let Some(f) = &t.function {
                    if let Some(s) = &f.name {
                        size = size.saturating_add(s.len());
                        tool.function.name.push_str(s);
                    }
                    if let Some(s) = &f.arguments {
                        size = size.saturating_add(s.len());
                        tool.function.arguments.push_str(s);
                    }
                }
            }
            if size > 8 * 1024 * 1024 {
                return Err(protocol("upstream completion exceeds limit"));
            }
            if let Some(r) = choice.finish_reason {
                reason = Some(r);
            }
        }
        if chunk.usage.is_some() {
            usage = chunk.usage.clone();
        }
        last = Some(chunk);
    }
    let last = last.ok_or_else(|| protocol("empty upstream response"))?;
    let reason = reason.ok_or_else(|| protocol("incomplete upstream response"))?;
    let tool_calls = (!tools.is_empty()).then(|| tools.into_values().collect());
    let content = (!text.is_empty() || tool_calls.is_none()).then_some(text);
    Ok(ProviderResponse::Json(ChatCompletionResponse {
        id: last.id,
        created: last.created,
        object: "chat.completion".into(),
        model: last.model,
        usage,
        choices: vec![Choice {
            index: 0,
            message: AssistantMessage {
                role: Role::Assistant,
                content,
                reasoning_content: (!summary.is_empty()).then_some(summary),
                tool_calls,
            },
            finish_reason: Some(reason),
        }],
    }))
}

#[cfg(test)]
pub(crate) fn assert_fixture_origin(raw: &str) {
    let url = reqwest::Url::parse(raw).expect("fixture origin");
    assert!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port().is_some_and(|p| p > 0)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "fixtures require an ephemeral numeric loopback origin"
    );
}
