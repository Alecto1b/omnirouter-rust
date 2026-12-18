pub mod antigravity;
pub mod codex;
pub mod kiro;

use std::collections::HashMap;
use std::sync::Arc;

use crate::types::{ModelInfo, ProviderExecutor, ProviderKind};

#[derive(Clone)]
pub struct ProviderRegistry {
    executors: HashMap<ProviderKind, Arc<dyn ProviderExecutor>>,
}

impl ProviderRegistry {
    pub fn new(executors: impl IntoIterator<Item = Arc<dyn ProviderExecutor>>) -> Self {
        let executors = executors
            .into_iter()
            .map(|executor| (executor.kind(), executor))
            .collect();
        Self { executors }
    }

    pub fn get(&self, kind: ProviderKind) -> Option<&Arc<dyn ProviderExecutor>> {
        self.executors.get(&kind)
    }

    pub fn all_models(&self) -> Vec<ModelInfo> {
        ProviderKind::ALL
            .into_iter()
            .filter_map(|kind| self.executors.get(&kind))
            .flat_map(|executor| executor.models())
            .collect()
    }

    pub fn resolve_model(&self, requested: &str) -> Option<(ProviderKind, String)> {
        if let Some((prefix, rest)) = requested.split_once('/') {
            let kind = ProviderKind::from_model_prefix(prefix)?;
            if !rest.is_empty() && self.executors.contains_key(&kind) {
                return Some((kind, rest.to_owned()));
            }
        }
        None
    }
}
