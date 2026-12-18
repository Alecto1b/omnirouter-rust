//! Subscription-native credentials are not a general-purpose proxy API.
//! Public constructors are deliberately unavailable for inference or refresh.
#[cfg(test)]
mod fixture;
#[cfg(test)]
mod schema;
pub struct AntigravityProvider;
impl AntigravityProvider {
    pub fn new(_client: reqwest::Client) -> Self {
        Self
    }
    #[cfg(test)]
    pub(crate) fn fixture(client: reqwest::Client, origin: &str) -> fixture::Transport {
        fixture::Transport::fixture(client, origin)
    }
}
crate::restricted::executor!(AntigravityProvider, Antigravity);
