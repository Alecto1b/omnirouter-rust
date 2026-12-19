use crate::error::AppError;
use futures_util::StreamExt;
use omniroute_core::types::{ChunkStream, ProviderKind, ProviderResponse, Usage};
use omniroute_storage::{Db, UsageEntry};
use std::time::Instant;

pub(super) struct Attempt {
    pub db: Db,
    pub provider: ProviderKind,
    pub model: String,
    pub connection_id: String,
    pub api_key_id: Option<String>,
    pub endpoint: String,
    pub started: Instant,
}

impl Attempt {
    pub(super) async fn record(
        self,
        result: Result<ProviderResponse, AppError>,
    ) -> Result<ProviderResponse, AppError> {
        match result {
            Ok(ProviderResponse::Stream(stream)) => {
                Ok(ProviderResponse::Stream(self.track(stream)))
            }
            Ok(ProviderResponse::Json(response)) => {
                if let Some(usage) = response.usage.as_ref() {
                    self.save(usage, 200, None).await;
                }
                Ok(ProviderResponse::Json(response))
            }
            Err(error) => {
                if let AppError::Upstream(e) = &error {
                    self.save(&Usage::default(), e.client_status().as_u16(), Some(0))
                        .await;
                }
                Err(error)
            }
        }
    }

    fn track(self, mut stream: ChunkStream) -> ChunkStream {
        Box::pin(async_stream::stream! {
            let mut usage = None;
            let mut first = None;
            while let Some(item) = stream.next().await {
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        self.save(&usage.unwrap_or_default(), error.client_status().as_u16(), first.or(Some(0))).await;
                        yield Err(error);
                        return;
                    }
                };
                if first.is_none() && chunk.choices.iter().any(|choice| {
                    let delta = &choice.delta;
                    delta.content.as_ref().is_some_and(|s| !s.is_empty())
                        || delta.reasoning_content.as_ref().is_some_and(|s| !s.is_empty())
                        || delta.tool_calls.as_ref().is_some_and(|calls| !calls.is_empty())
                }) {
                    first = Some(self.started.elapsed().as_millis() as u64);
                }
                if let Some(snapshot) = &chunk.usage {
                    usage = Some(snapshot.clone());
                }
                yield Ok(chunk);
            }
            if let Some(usage) = usage {
                self.save(&usage, 200, first).await;
            }
        })
    }

    async fn save(self, usage: &Usage, status: u16, first_ms: Option<u64>) {
        let latency_ms = self.started.elapsed().as_millis() as u64;
        let entry = UsageEntry {
            provider: self.provider,
            model: self.model,
            connection_id: self.connection_id,
            api_key_id: self.api_key_id,
            api_key_name: None,
            endpoint: self.endpoint,
            tokens_input: usage.prompt_tokens,
            tokens_output: usage.completion_tokens,
            tokens_cache_read: usage
                .prompt_tokens_details
                .as_ref()
                .map_or(0, |d| d.cached_tokens),
            tokens_reasoning: usage
                .completion_tokens_details
                .as_ref()
                .map_or(0, |d| d.reasoning_tokens),
            status,
            success: status == 200,
            latency_ms,
            ttft_ms: first_ms.unwrap_or(latency_ms),
            error_code: (status != 200).then(|| status.to_string()),
            timestamp: chrono::Utc::now(),
        };
        if self.db.record_usage(entry).await.is_err() {
            tracing::warn!(
                provider = self.provider.as_str(),
                status,
                "usage write failed"
            );
        }
    }
}
