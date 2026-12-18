use std::sync::Arc;
use std::time::Duration;

use omniroute_rust::config::{Config, ConfigError};
use omniroute_rust::db::{Db, DbError, FieldCipher};
use omniroute_rust::providers::ProviderRegistry;
use omniroute_rust::providers::antigravity::AntigravityProvider;
use omniroute_rust::providers::codex::CodexProvider;
use omniroute_rust::providers::kiro::{KiroProvider, run_quota_guard};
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
    #[error("failed to build HTTP client: {0}")]
    HttpClient(#[from] reqwest::Error),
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

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()?;

    let executors: Vec<Arc<dyn ProviderExecutor>> = vec![
        Arc::new(KiroProvider::new(client.clone(), config.kiro_429)),
        Arc::new(CodexProvider::new(
            client.clone(),
            config.codex_client_version.clone(),
        )),
        Arc::new(AntigravityProvider::new(client.clone())),
    ];
    let providers = Arc::new(ProviderRegistry::new(executors));

    let shutdown = CancellationToken::new();
    let quota_task = tokio::spawn(run_quota_guard(
        client,
        db.clone(),
        config.quota_guard_interval,
        shutdown.clone(),
    ));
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
    let _ = quota_task.await;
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
