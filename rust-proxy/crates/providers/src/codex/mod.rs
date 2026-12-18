#![expect(
    dead_code,
    reason = "scaffold stubs until codex-engine implements them"
)]

use async_trait::async_trait;
use reqwest::Client;

use omniroute_core::error::UpstreamError;
use omniroute_core::types::{
    ChatCompletionRequest, ModelInfo, ProviderConnection, ProviderExecutor, ProviderKind,
    ProviderResponse, RefreshedTokens,
};

pub struct CodexProvider {
    client: Client,
    client_version: Option<String>,
}

impl CodexProvider {
    pub fn new(client: Client, client_version: Option<String>) -> Self {
        Self {
            client,
            client_version,
        }
    }
}

#[async_trait]
impl ProviderExecutor for CodexProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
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
            "codex provider not yet implemented".to_owned(),
        ))
    }

    async fn refresh(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<RefreshedTokens, UpstreamError> {
        Err(UpstreamError::Refresh(
            "codex refresh not yet implemented".to_owned(),
        ))
    }
}
