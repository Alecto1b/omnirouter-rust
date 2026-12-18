pub use omniroute_translator::kiro_eventstream as eventstream;
mod quota;
mod request;
pub mod thinking;
mod transport;
pub use transport::KiroProvider;

use omniroute_core::types::ProviderKind;
use omniroute_storage::Db;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const ACCOUNT_SPACING: Duration = Duration::from_millis(1500);

/// Periodically disables active Kiro accounts whose credits are confirmed
/// exhausted (or whose usage endpoint answers 402). A zero interval disables it.
pub async fn run_quota_guard(
    client: reqwest::Client,
    db: Db,
    interval: Duration,
    shutdown: CancellationToken,
) {
    if interval.is_zero() {
        return;
    }
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(interval) => {}
        }
        sweep(&client, &db, &shutdown).await;
    }
}

async fn sweep(client: &reqwest::Client, db: &Db, shutdown: &CancellationToken) {
    let accounts = match db.active_connections(ProviderKind::Kiro).await {
        Ok(a) => a,
        Err(_) => {
            tracing::warn!("Kiro quota guard could not list accounts");
            return;
        }
    };
    for (i, c) in accounts.iter().enumerate() {
        if i > 0 {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(ACCOUNT_SPACING) => {}
            }
        }
        match transport::check_quota(client, c).await {
            Ok(true) => match db.set_active(&c.id, false).await {
                Ok(()) => {
                    tracing::warn!("Kiro credits exhausted, account disabled")
                }
                Err(_) => {
                    tracing::warn!("Kiro quota guard could not disable account")
                }
            },
            Ok(false) => {}
            Err(e) => {
                tracing::debug!(class = ?e.class(), status = e.client_status().as_u16(), "Kiro quota check skipped")
            }
        }
    }
}
