use std::sync::Arc;
use std::time::Duration;

use omniroute_rust::config::{Config, ConfigError};
use omniroute_rust::db::{Db, DbError, FieldCipher};
use omniroute_rust::providers::ProviderRegistry;
use omniroute_rust::providers::antigravity::AntigravityProvider;
use omniroute_rust::providers::codex::CodexProvider;
use omniroute_rust::providers::compatible::OpenAiCompatibleProvider;
use omniroute_rust::providers::kiro::{self, KiroProvider};
use omniroute_rust::server::{self, AppState};
use omniroute_rust::types::ProviderExecutor;
use sd_notify::NotifyState;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Debug, thiserror::Error)]
enum StartupError {
    #[error("configuration unavailable")]
    Config(#[from] ConfigError),
    #[error("database unavailable")]
    Db(#[from] DbError),
    #[error("invalid upstream configuration")]
    Provider(#[from] omniroute_core::error::UpstreamError),
    #[error("an externally bound inference endpoint requires REQUIRE_API_KEY=true")]
    PublicWithoutAuth,
    #[error("server I/O error")]
    Io(#[from] std::io::Error),
    #[error("HTTP client setup failed")]
    Client(#[from] reqwest::Error),
}

#[tokio::main]
async fn main() {
    init_tracing();
    if let Err(err) = run().await {
        error!(error = %err, "omniroute-rust exited with error");
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let safe_targets = tracing_subscriber::filter::filter_fn(|meta| {
        meta.target().starts_with("omniroute_") || meta.target().starts_with("tower_http::trace")
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_filter(safe_targets))
        .init();
}

fn upstream_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::none())
}

fn codex_client() -> reqwest::ClientBuilder {
    upstream_client().http1_only()
}

async fn run() -> Result<(), StartupError> {
    let config = Arc::new(Config::load()?);
    let cipher = config.storage_encryption_key.as_ref().map(FieldCipher::new);
    let db = Db::open(&config.db_path, cipher)?;

    let client = upstream_client().build()?;
    let mut executors: Vec<Arc<dyn ProviderExecutor>> = vec![
        Arc::new(KiroProvider::new(client.clone(), config.kiro_429)),
        Arc::new(CodexProvider::new(
            codex_client().build()?,
            config.codex_client_version.clone(),
        )),
        Arc::new(AntigravityProvider::new(client.clone())),
    ];
    if !config.bind.ip().is_loopback() && !config.require_api_key {
        warn!(bind = %config.bind, "listening on a non-loopback address without REQUIRE_API_KEY");
    }
    if config.enable_groq {
        if !config.bind.ip().is_loopback() && !config.require_api_key {
            return Err(StartupError::PublicWithoutAuth);
        }
        executors.push(Arc::new(OpenAiCompatibleProvider::groq()?));
    }
    let providers = Arc::new(ProviderRegistry::new(executors));
    let shutdown = CancellationToken::new();
    let watchdog_task = spawn_watchdog(shutdown.clone());
    let guard_task = tokio::spawn(kiro::run_quota_guard(
        client,
        db.clone(),
        config.quota_guard_interval,
        shutdown.clone(),
    ));

    let state = AppState {
        config: Arc::clone(&config),
        db,
        providers,
    };
    let listener = TcpListener::bind(config.bind).await?;
    info!(bind = %config.bind, "omniroute-rust listening");
    notify_systemd(&[NotifyState::Ready]);

    let serve_result = axum::serve(listener, server::router(state))
        .with_graceful_shutdown(wait_for_shutdown(shutdown.clone()))
        .await;

    notify_systemd(&[NotifyState::Stopping]);
    shutdown.cancel();
    if let Some(task) = watchdog_task {
        let _ = task.await;
    }
    let _ = guard_task.await;

    serve_result.map_err(StartupError::from)
}

fn notify_systemd(states: &[NotifyState<'_>]) {
    if sd_notify::notify(states).is_err() {
        warn!("sd_notify failed");
    }
}

fn spawn_watchdog(shutdown: CancellationToken) -> Option<tokio::task::JoinHandle<()>> {
    let interval = sd_notify::watchdog_enabled()?;
    let half = (interval / 2).max(Duration::from_secs(1));
    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(half);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => notify_systemd(&[NotifyState::Watchdog]),
            }
        }
    }))
}

async fn wait_for_shutdown(shutdown: CancellationToken) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
        () = shutdown.cancelled() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    async fn offers_h2(builder: reqwest::ClientBuilder) -> bool {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let hello = tokio::task::spawn_blocking(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = [0; 5];
            socket.read_exact(&mut header).unwrap();
            let mut record = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
            socket.read_exact(&mut record).unwrap();
            record
        });
        let client = builder.no_proxy().build().unwrap();
        let _ = client.get(format!("https://{address}/")).send().await;
        let bytes = hello.await.unwrap();
        assert!(bytes.windows(9).any(|w| w == b"\x08http/1.1"));
        bytes.windows(12).any(|w| w == b"\x02h2\x08http/1.1")
    }

    #[tokio::test]
    async fn only_codex_limits_tls_negotiation_to_http_one() {
        assert!(offers_h2(upstream_client()).await);
        assert!(!offers_h2(codex_client()).await);
    }
}
