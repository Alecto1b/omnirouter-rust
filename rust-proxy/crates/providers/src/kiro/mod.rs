//! Subscription-native credentials are not a general-purpose proxy API.
//! Public constructors are deliberately unavailable for inference or refresh.
#[cfg(test)]
mod fixture;
pub use omniroute_translator::kiro_eventstream as eventstream;
#[cfg(test)]
mod quota;
#[cfg(test)]
mod request;
pub mod thinking;
/// No native programmatic quota surface is enabled. Never poll, deactivate
/// stored accounts, or send an OAuth token as a side effect of service startup.
pub async fn run_quota_guard(
    _client: reqwest::Client,
    _db: omniroute_storage::Db,
    _interval: std::time::Duration,
    _shutdown: tokio_util::sync::CancellationToken,
) {
}
pub struct KiroProvider;
impl KiroProvider {
    pub fn new(_client: reqwest::Client, _policy: omniroute_core::config::Kiro429Policy) -> Self {
        Self
    }
    #[cfg(test)]
    pub(crate) fn fixture(client: reqwest::Client, origin: &str) -> fixture::Transport {
        fixture::Transport::fixture(client, origin)
    }
}
crate::restricted::executor!(KiroProvider, Kiro);
