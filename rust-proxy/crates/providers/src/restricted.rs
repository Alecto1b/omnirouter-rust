//! No URL, credential, or HTTP client is stored in a restricted executor.
//! Returning a *fatal* 501 avoids an account/refresh retry for this condition.
pub(crate) fn unsupported(
    kind: omniroute_core::types::ProviderKind,
) -> omniroute_core::error::UpstreamError {
    use omniroute_core::error::{UpstreamClass, UpstreamError};
    UpstreamError::Http {
        status: 501,
        class: UpstreamClass::Fatal,
        retry_after: None,
        message: format!(
            "{} subscription proxy transport is unavailable; use a supported API or native client",
            kind.as_str()
        ),
    }
}
macro_rules! executor { ($ty:ident,$kind:ident)=>{
    #[async_trait::async_trait]
    impl omniroute_core::types::ProviderExecutor for $ty {
        fn kind(&self)->omniroute_core::types::ProviderKind{omniroute_core::types::ProviderKind::$kind}
        fn models(&self)->Vec<omniroute_core::types::ModelInfo>{Vec::new()}
        async fn execute(&self,_connection:&omniroute_core::types::ProviderConnection,_model:&str,_request:&omniroute_core::types::ChatCompletionRequest)->Result<omniroute_core::types::ProviderResponse,omniroute_core::error::UpstreamError>{Err(crate::restricted::unsupported(self.kind()))}
        async fn refresh(&self,_connection:&omniroute_core::types::ProviderConnection)->Result<omniroute_core::types::RefreshedTokens,omniroute_core::error::UpstreamError>{Err(crate::restricted::unsupported(self.kind()))}
    }
}; }
pub(crate) use executor;
