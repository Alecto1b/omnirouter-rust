use std::sync::Arc;
use std::time::Duration;

use omniroute_rust::config::{Config, ConfigError};
use omniroute_rust::db::{Db, DbError, FieldCipher};
use omniroute_rust::providers::ProviderRegistry;
use omniroute_rust::providers::compatible::OpenAiCompatibleProvider;
use omniroute_rust::server::{self, AppState};
use omniroute_rust::types::ProviderExecutor;
use sd_notify::NotifyState;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, thiserror::Error)]
enum StartupError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("invalid upstream configuration: {0}")]
    Provider(#[from] omniroute_core::error::UpstreamError),
    #[error("an externally bound inference endpoint requires REQUIRE_API_KEY=true")]
    PublicWithoutAuth,
    #[error("server I/O error: {0}")]
    Io(#[from] std::io::Error),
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
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

async fn run() -> Result<(), StartupError> {
    let config = Arc::new(Config::load()?);
    let cipher = config.storage_encryption_key.as_ref().map(FieldCipher::new);
    let db = Db::open(&config.db_path, cipher)?;

    // Do not use subscription, desktop OAuth, or stored native-client tokens as
    // third-party upstream credentials. No provider network work occurs at startup.
    let mut executors: Vec<Arc<dyn ProviderExecutor>> = vec![];
    if config.enable_groq {
        if !config.bind.ip().is_loopback() && !config.require_api_key {
            return Err(StartupError::PublicWithoutAuth);
        }
        executors.push(Arc::new(OpenAiCompatibleProvider::groq()?));
    }
    let providers = Arc::new(ProviderRegistry::new(executors));
    let shutdown = CancellationToken::new();
    let watchdog_task = spawn_watchdog(shutdown.clone());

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

    serve_result.map_err(StartupError::from)
}

fn notify_systemd(states: &[NotifyState<'_>]) {
    if let Err(err) = sd_notify::notify(states) {
        warn!(error = %err, "sd_notify failed");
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
