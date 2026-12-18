//! Explicitly configured OpenAI Chat-compatible transport, not provider discovery.
//! Neither request extensions nor model strings can change the upstream URL.
use async_trait::async_trait;
use futures_util::StreamExt;
use omniroute_core::{error::UpstreamError, types::*};
use omniroute_translator::sse::Decoder;
use std::time::Duration;

pub struct OpenAiCompatibleProvider {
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
        Ok(Self { client, endpoint })
    }
}

#[async_trait]
impl ProviderExecutor for OpenAiCompatibleProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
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
        let mut outgoing = request.clone();
        outgoing.model = upstream_model.to_owned();
        let mut req = self.client.post(self.endpoint.clone()).json(&outgoing);
        if let Some(token) = &connection.access_token {
            req = req.bearer_auth(token.expose());
        }
        let mut response = req.send().await?;
        if !response.status().is_success() {
            // Never copy upstream error bodies, which may contain request or credential data.
            return Err(UpstreamError::http(
                response.status().as_u16(),
                "upstream rejected request",
            ));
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
