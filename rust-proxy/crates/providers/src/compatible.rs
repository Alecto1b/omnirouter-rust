//! Explicitly configured OpenAI Chat-compatible transport, not provider discovery.
//! Neither request extensions nor model strings can change the upstream URL.
use async_trait::async_trait;
use futures_util::StreamExt;
use omniroute_core::{error::UpstreamError, types::*};
use omniroute_translator::sse::Decoder;
use std::time::Duration;

pub struct OpenAiCompatibleProvider {
    kind: ProviderKind,
    client: reqwest::Client,
    endpoint: reqwest::Url,
}

impl OpenAiCompatibleProvider {
    pub fn new(endpoint: reqwest::Url) -> Result<Self, UpstreamError> {
        let local = endpoint.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("localhost")
                || h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if !(endpoint.scheme() == "https" || (local && endpoint.scheme() == "http"))
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(UpstreamError::Protocol(
                "invalid configured chat endpoint".into(),
            ));
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            kind: ProviderKind::OpenAiCompatible,
            client,
            endpoint,
        })
    }
    /// The standard Groq API uses a first-party, fixed OpenAI-compatible origin.
    /// A model, connection blob, client header or proxy request cannot replace this URL.
    pub fn groq() -> Result<Self, UpstreamError> {
        let url = reqwest::Url::parse("https://api.groq.com/openai/v1/chat/completions")
            .expect("static HTTPS API URL");
        let mut p = Self::new(url)?;
        p.kind = ProviderKind::Groq;
        Ok(p)
    }
}

#[async_trait]
impl ProviderExecutor for OpenAiCompatibleProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }
    fn models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }

    async fn execute(
        &self,
        connection: &ProviderConnection,
        upstream_model: &str,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        if connection.provider != self.kind() || !connection.is_active || upstream_model.is_empty()
        {
            return Err(UpstreamError::Protocol("invalid authorized target".into()));
        }
        if self.kind == ProviderKind::Groq
            && (connection.auth_type.as_deref() != Some("apikey")
                || connection
                    .access_token
                    .as_ref()
                    .is_none_or(|key| key.expose().is_empty()))
        {
            return Err(UpstreamError::Protocol(
                "Groq requires an explicitly configured API-key account".into(),
            ));
        }
        let mut outgoing = request.clone();
        if self.kind == ProviderKind::Groq {
            prepare_groq(&mut outgoing, upstream_model)?;
        }
        outgoing.model = upstream_model.to_owned();
        let mut req = self.client.post(self.endpoint.clone()).json(&outgoing);
        if let Some(token) = &connection.access_token {
            req = req.bearer_auth(token.expose());
        }
        let mut response = req.send().await?;
        if !response.status().is_success() {
            // Never copy upstream error bodies, which may contain request or credential data.
            let mut e =
                UpstreamError::http(response.status().as_u16(), "upstream rejected request");
            if let UpstreamError::Http { retry_after, .. } = &mut e {
                *retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(omniroute_core::error::parse_retry_after);
            }
            return Err(e);
        }
        if !request.stream {
            const MAX_JSON: usize = 8 * 1024 * 1024;
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                if chunk.len() > MAX_JSON - bytes.len() {
                    return Err(UpstreamError::Protocol(
                        "upstream JSON exceeds limit".into(),
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            return serde_json::from_slice(&bytes)
                .map(ProviderResponse::Json)
                .map_err(|_| UpstreamError::Protocol("invalid upstream chat response".into()));
        }
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if !mime.eq_ignore_ascii_case("text/event-stream") {
            return Err(UpstreamError::Protocol(
                "expected upstream event stream".into(),
            ));
        }
        let stream = async_stream::try_stream! {
            let mut input=response.bytes_stream();
            let mut decoder=Decoder::default();
            let mut finished=false;
            'body: while let Some(bytes)=input.next().await {
                for byte in bytes? {
                    let Some(data)=decoder.push_byte(byte).map_err(|s|UpstreamError::Protocol(s.into()))? else { continue };
                    if data=="[DONE]" { finished=true; break 'body; }
                    let chunk:ChatCompletionChunk=serde_json::from_str(&data).map_err(|_|UpstreamError::Protocol("invalid upstream chunk".into()))?;
                    yield chunk;
                }
            }
            if !finished { Err(UpstreamError::Protocol("upstream stream ended without a completion marker".into()))?; }
        };
        Ok(ProviderResponse::Stream(Box::pin(stream)))
    }

    async fn refresh(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<RefreshedTokens, UpstreamError> {
        Err(UpstreamError::Refresh(
            "this executor does not refresh OAuth tokens".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_accepts_tls_or_local_loopback_without_url_credentials_or_overrides() {
        for rejected in [
            "http://example.invalid/v1/chat/completions",
            "https://user:pass@example.invalid/chat",
            "https://example.invalid/chat?token=redacted",
            "https://example.invalid/chat#fragment",
        ] {
            assert!(OpenAiCompatibleProvider::new(rejected.parse().unwrap()).is_err());
        }
    }
}

fn prepare_groq(request: &mut ChatCompletionRequest, model: &str) -> Result<(), UpstreamError> {
    for field in ["logprobs", "top_logprobs", "logit_bias"] {
        request.extra.remove(field);
    }
    for m in &mut request.messages {
        m.name = None;
    }
    if matches!(model, "groq/compound" | "allam-2-7b") {
        request.reasoning_effort = None;
    }
    if request.include_thoughts == Some(true)
        || request
            .messages
            .iter()
            .any(|m| m.reasoning_content.is_some())
    {
        return Err(UpstreamError::http(400, "unsupported chat extension"));
    }
    request.include_thoughts = None;
    if !request.extra.is_empty() {
        return Err(UpstreamError::http(400, "unsupported Groq chat option"));
    }
    Ok(())
}
#[cfg(test)]
mod groq_tests {
    use super::*;
    use serde_json::{Value, json};
    #[test]
    fn documented_endpoint_and_model_scoped_node_compatibility() {
        let p = OpenAiCompatibleProvider::groq().unwrap();
        assert_eq!(p.kind(), ProviderKind::Groq);
        assert_eq!(
            p.endpoint.as_str(),
            "https://api.groq.com/openai/v1/chat/completions"
        );
        let request:ChatCompletionRequest=serde_json::from_value(json!({"model":"groq/compound","messages":[{"role":"user","name":"tester","content":"synthetic"}],
          "reasoning_effort":"low","include_thoughts":false,"logprobs":true,"top_logprobs":3,"logit_bias":{"10":0}})).unwrap();
        for (model, expected) in [
            ("groq/compound", Value::Null),
            ("openai/gpt-oss-20b", json!("low")),
        ] {
            let mut r = request.clone();
            prepare_groq(&mut r, model).unwrap();
            let v = serde_json::to_value(r).unwrap();
            for f in ["logprobs", "logit_bias", "top_logprobs", "include_thoughts"] {
                assert!(v.get(f).is_none())
            }
            assert!(v["messages"][0].get("name").is_none());
            assert_eq!(v["reasoning_effort"], expected);
        }
    }
    #[tokio::test]
    async fn groq_apikey_auth_and_filtered_payload_hit_only_a_numeric_loopback_mock() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut exec = OpenAiCompatibleProvider::groq().unwrap();
        // Private unit-test seam, not exposed to the binary, account data, or HTTP requests.
        exec.endpoint = format!("http://{}/mock", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let upstream = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let (head, size) = loop {
                let mut b = [0; 2048];
                let n = socket.read(&mut b).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&b[..n]);
                if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                    assert!(headers.contains("authorization: bearer fixture-groq-token"));
                    let len = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    break (end + 4, len);
                }
            };
            while raw.len() < head + size {
                let mut b = [0; 2048];
                let n = socket.read(&mut b).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&b[..n]);
            }
            let body: Value = serde_json::from_slice(&raw[head..head + size]).unwrap();
            assert_eq!(body["model"], "groq/compound");
            assert!(body["messages"][0].get("name").is_none());
            assert!(body.get("logprobs").is_none());
            assert!(body.get("reasoning_effort").is_none());
            let reply=json!({"id":"fixture","model":"groq/compound","object":"chat.completion","created":1,"choices":[]}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).as_bytes()).await.unwrap();
        });
        let mut conn = ProviderConnection {
            id: "fixture".into(),
            provider: ProviderKind::Groq,
            auth_type: Some("oauth".into()),
            name: None,
            priority: 0,
            is_active: true,
            access_token: Some(Secret::new("fixture-groq-token")),
            refresh_token: None,
            expires_at: None,
            project_id: None,
            provider_specific_data: Default::default(),
            rate_limited_until: None,
            backoff_level: 0,
            last_used_at: None,
        };
        let r:ChatCompletionRequest=serde_json::from_value(json!({"model":"test","messages":[{"role":"user","name":"private","content":"mock"}],"logprobs":true,"reasoning_effort":"high"})).unwrap();
        assert!(exec.execute(&conn, "groq/compound", &r).await.is_err());
        conn.auth_type = Some("apikey".into());
        assert!(matches!(
            exec.execute(&conn, "groq/compound", &r).await.unwrap(),
            ProviderResponse::Json(_)
        ));
        upstream.await.unwrap();
    }
}
