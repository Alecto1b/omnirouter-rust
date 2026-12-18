#![expect(dead_code, reason = "scaffold stubs until agy-engine implements them")]

use async_trait::async_trait;
use reqwest::Client;

use omniroute_core::error::UpstreamError;
use omniroute_core::types::{
    ChatCompletionRequest, ModelInfo, ProviderConnection, ProviderExecutor, ProviderKind,
    ProviderResponse, RefreshedTokens,
};

pub struct AntigravityProvider {
    client: Client,
}

impl AntigravityProvider {
    pub fn new(client: Client) -> Self {
        Self { client }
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
        _connection: &ProviderConnection,
        _upstream_model: &str,
        _request: &ChatCompletionRequest,
    ) -> Result<ProviderResponse, UpstreamError> {
        Err(UpstreamError::Protocol(
            "antigravity provider not yet implemented".to_owned(),
        ))
    }

    async fn refresh(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<RefreshedTokens, UpstreamError> {
        Err(UpstreamError::Refresh(
            "antigravity refresh not yet implemented".to_owned(),
        ))
    }
}
