use super::{eventstream, quota, request, thinking};
use crate::native::{self, Event};
use async_trait::async_trait;
use futures_util::StreamExt;
use omniroute_core::{config::Kiro429Policy, error::UpstreamError, types::*};
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc, time::Duration};
use uuid::Uuid;

pub(crate) struct Transport {
    client: Client,
    retry_policy: Kiro429Policy,
    history: Arc<request::PublicHistory>,
    #[cfg(test)]
    endpoint: Option<String>,
    #[cfg(test)]
    issuer: Option<String>,
}
impl Transport {
    pub fn new(client: Client, retry_policy: Kiro429Policy) -> Self {
        Self {
            client,
            retry_policy,
            history: Arc::default(),
            #[cfg(test)]
            endpoint: None,
            #[cfg(test)]
            issuer: None,
        }
    }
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
        Some("external_idp") => b.header("tokentype", "EXTERNAL_IDP"),
        _ => b,
    })
}
fn retry_delay(policy: Kiro429Policy, attempt: u32, server: Option<Duration>) -> Option<Duration> {
    // Never shorten Retry-After, retry quota errors, or busy-loop. 0/default
    // delays in older configs do not disable the safety floor.
    if attempt >= policy.max_attempts.clamp(1, 3) {
        return None;
    }
    let ceiling = if policy.max_delay.is_zero() {
        Duration::from_secs(10)
    } else {
        policy.max_delay.min(Duration::from_secs(30))
    };
    let floor = policy.min_delay.max(Duration::from_millis(500));
    let delay = floor
        .saturating_mul(1 << (attempt.saturating_sub(1).min(2)))
        .max(server.unwrap_or_default());
    (delay <= ceiling).then_some(delay)
}
#[derive(Default)]
struct AwsFrames {
    inline: thinking::InlineThinkingSplitter,
    tool_budget: usize,
    calls: HashMap<String, (u32, String, Option<String>)>,
    stopped: bool,
    metered: bool,
    recognized: bool,
    finish: Option<FinishReason>,
}
impl AwsFrames {
    fn event(&mut self, f: eventstream::EventFrame) -> Result<Vec<Event>, UpstreamError> {
        if f.headers
            .get(":message-type")
            .is_some_and(|t| matches!(t.as_str(), "exception" | "error"))
        {
            return Err(native::protocol("Kiro returned a stream exception"));
        }
        let kind = f
            .headers
            .get(":event-type")
            .map(String::as_str)
            .unwrap_or("");
        let v = f.payload.unwrap_or(Value::Null);
        let mut out = vec![];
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
                    if kind == "codeEvent" {
                        out.push(Event::Text(t.to_owned()));
                    } else {
                        for part in self.inline.split(t) {
                            if let thinking::InlineSegment::Content(s) = part {
                                out.push(Event::Text(s));
                            }
                        }
                    }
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
                        let name =
                            name.ok_or_else(|| native::protocol("missing Kiro tool name"))?;
                        let index = self.calls.len() as u32;
                        self.calls.insert(id.into(), (index, name.into(), None));
                        out.push(Event::Tool {
                            index,
                            id: Some(id.into()),
                            name: Some(name.into()),
                            args: None,
                        });
                    }
                    let (index, first, buffer) = self.calls.get_mut(id).unwrap();
                    if name.is_some_and(|s| s != first) {
                        return Err(native::protocol("Kiro tool name changed"));
                    }
                    if let Some(v) = t.get("input") {
                        if let Some(s) = v.as_str() {
                            if buffer.is_some() {
                                return Err(native::protocol("mixed Kiro tool argument types"));
                            }
                            out.push(Event::Tool {
                                index: *index,
                                id: None,
                                name: None,
                                args: Some(s.into()),
                            });
                        } else if v.is_object() {
                            let encoded = v.to_string();
                            self.tool_budget -= buffer.as_ref().map_or(0, String::len);
                            self.tool_budget = self.tool_budget.saturating_add(encoded.len());
                            if self.tool_budget > 4 * 1024 * 1024 {
                                return Err(native::protocol("Kiro tool arguments exceed limit"));
                            }
                            *buffer = Some(encoded);
                        } else {
                            return Err(native::protocol("invalid Kiro tool argument type"));
                        }
                    }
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
                if i.is_some() || o.is_some() {
                    let mut u = native::usage(i.unwrap_or(0), o.unwrap_or(0), None);
                    u.prompt_tokens_details = m["cacheReadInputTokens"]
                        .as_u64()
                        .or(m["cacheReadTokens"].as_u64())
                        .map(|cached_tokens| PromptTokensDetails { cached_tokens });
                    out.push(Event::Usage(u));
                }
            }
            _ => {} // Opaque, private, and unknown frames never become public text.
        }
        Ok(out)
    }
    fn finish(mut self) -> Result<Vec<Event>, UpstreamError> {
        if !self.stopped && !(self.recognized && self.metered) {
            return Err(native::protocol("incomplete Kiro event stream"));
        }
        let mut out = vec![];
        if let Some(thinking::InlineSegment::Content(s)) = self.inline.flush() {
            out.push(Event::Text(s));
        }
        let tools = !self.calls.is_empty();
        let mut calls: Vec<_> = self.calls.into_values().collect();
        calls.sort_by_key(|v| v.0);
        for (index, _, v) in calls {
            if let Some(v) = v {
                out.push(Event::Tool {
                    index,
                    id: None,
                    name: None,
                    args: Some(v),
                });
            }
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
impl ProviderExecutor for Transport {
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
        let mut out = native::Chunks::new(req);
        let (id, key) = self
            .history
            .start(req.history_scope.as_deref(), c, model, &req.messages);
        let body = request::body(c, model, req, id)?;
        let endpoint = self.endpoint.as_deref().expect("loopback fixture");
        let mut attempt = 1;
        let r = loop {
            let b = auth(self.client.post(endpoint), c)?
                .header("accept", "application/vnd.amazon.eventstream")
                .header("amz-sdk-invocation-id", Uuid::new_v4().to_string())
                .json(&body);
            let r = b.send().await?;
            if r.status().is_success() {
                break r;
            }
            let err = native::http_error(&r);
            if r.status().as_u16() != 429 {
                return Err(err);
            }
            let Some(delay) = retry_delay(self.retry_policy, attempt, err.retry_after()) else {
                return Err(err);
            };
            drop(r);
            tokio::time::sleep(delay).await;
            attempt += 1;
        };
        let mime = r
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or("")
            .trim();
        if !matches!(
            mime,
            "application/vnd.amazon.eventstream" | "application/octet-stream"
        ) {
            return Err(native::protocol("expected AWS EventStream"));
        }
        let history = self.history.clone();
        let stream = async_stream::try_stream! {
            let mut stream=r.bytes_stream();let mut decoder=eventstream::EventStreamDecoder::new();let mut parser=AwsFrames::default();
            let mut hash=Sha256::new();let mut has_text=false;let mut has_tools=false;
            while let Some(bytes)=stream.next().await{
                // Parse incrementally even if the HTTP stack coalesces many frames.
                for slice in bytes?.chunks(16384){
                    decoder.push(slice);
                    while let Some(f)=decoder.next_frame().map_err(|_|native::protocol("invalid Kiro event frame"))?{
                        let events=parser.event(f)?;
                        for e in &events{match e{Event::Text(s)=>{hash.update(s.as_bytes());has_text=true;},Event::Tool{..}=>has_tools=true,_=>{}}}
                        for chunk in out.translate(events)?{yield chunk;}
                    }
                }
            }
            if !decoder.is_empty(){Err(native::protocol("truncated Kiro event frame"))?;}
            let events=parser.finish()?; for e in &events{if let Event::Text(s)=e{hash.update(s.as_bytes());has_text=true;}} let terminal=out.translate(events)?;
            if let Some(key)=key && has_text&&!has_tools {history.remember(key,hash.finalize().into(),id);}
            for chunk in terminal{yield chunk;}
        };
        native::deliver(req, Box::pin(stream)).await
    }
    async fn refresh(&self, c: &ProviderConnection) -> Result<RefreshedTokens, UpstreamError> {
        let token = native::refresh_token(c, self.kind())?;
        let method = native::property(c, "authMethod");
        if method.is_some_and(|m| {
            !matches!(
                m,
                "builder-id" | "builder_id" | "idc" | "imported" | "social" | "google" | "github"
            )
        }) {
            return Err(native::refresh_error(
                "re-authenticate with the original issuer",
            ));
        }
        let b = if let (Some(id), Some(secret)) = (
            native::property(c, "clientId"),
            native::property(c, "clientSecret"),
        ) && method != Some("imported")
        {
            let r = native::property(c, "region").unwrap_or("us-east-1");
            region(r).ok_or_else(|| native::refresh_error("invalid AWS OIDC region"))?;
            json!({"clientId":id,"clientSecret":secret,"refreshToken":token,"grantType":"refresh_token"})
        } else {
            if matches!(method, Some("builder-id" | "builder_id" | "idc")) {
                return Err(native::refresh_error("missing registered OIDC client"));
            }
            json!({"refreshToken":token})
        };
        let endpoint = self.issuer.as_ref().expect("loopback fixture");
        native::refreshed(self.client.post(endpoint).json(&b)).await
    }
}

#[cfg(test)]
impl Transport {
    pub(crate) fn fixture(client: reqwest::Client, url: &str) -> Self {
        native::assert_fixture_origin(url);
        let mut p = Self::new(
            client,
            Kiro429Policy {
                max_attempts: 2,
                min_delay: Duration::from_millis(1),
                max_delay: Duration::from_secs(1),
            },
        );
        p.endpoint = Some(format!("{url}/generateAssistantResponse"));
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
    fn capped_backoff_never_shortens_server_delay() {
        let p = Kiro429Policy {
            max_attempts: 200,
            min_delay: Duration::ZERO,
            max_delay: Duration::from_secs(1),
        };
        assert_eq!(retry_delay(p, 1, None), Some(Duration::from_millis(500)));
        assert_eq!(retry_delay(p, 1, Some(Duration::from_secs(2))), None);
        assert_eq!(retry_delay(p, 3, None), None);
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
    }
}
