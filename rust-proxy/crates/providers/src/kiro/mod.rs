#![expect(dead_code, reason = "scaffold stubs until kiro-engine implements them")]

pub use omniroute_translator::kiro_eventstream as eventstream;
pub mod thinking;

use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use omniroute_core::config::Kiro429Policy;
use omniroute_core::error::UpstreamError;
use omniroute_core::types::{
    ChatCompletionRequest, ModelInfo, ProviderConnection, ProviderExecutor, ProviderKind,
    ProviderResponse, RefreshedTokens,
};
use omniroute_storage::Db;

pub struct KiroProvider {
    client: Client,
    retry_policy: Kiro429Policy,
}

impl KiroProvider {
    pub fn new(client: Client, retry_policy: Kiro429Policy) -> Self {
        Self {
            client,
            retry_policy,
        }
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
        _connection: &ProviderConnection,
        _upstream_model: &str,
        _request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        Err(UpstreamError::Protocol(
            "kiro provider not yet implemented".to_owned(),
        ))
    }

    async fn refresh(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<RefreshedTokens, UpstreamError> {
        Err(UpstreamError::Refresh(
            "kiro refresh not yet implemented".to_owned(),
        ))
    }
}

pub async fn run_quota_guard(
    _client: Client,
    _db: Db,
    interval: Duration,
    shutdown: CancellationToken,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = ticker.tick() => {}
        }
    }
}
