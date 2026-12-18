pub mod chat;
pub mod error;
mod health;

use axum::{
    Router,
    http::{StatusCode, header},
    routing::{get, post},
};
use chat::{ChatAdmission, PendingPolicy};
use omniroute_core::config::Config;
use omniroute_providers::ProviderRegistry;
use omniroute_storage::Db;
use std::sync::Arc;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Db,
    pub providers: Arc<ProviderRegistry>,
}

#[derive(Clone)]
pub(crate) struct Runtime {
    app: AppState,
    admission: Arc<dyn ChatAdmission>,
}

pub fn router(state: AppState) -> Router {
    router_with_admission(state, Arc::new(PendingPolicy))
}

/// The embedding service must authorize the exact request, model and connection.
/// The default binary does not enable dispatch until its production policy exists.
pub fn router_with_admission(app: AppState, admission: Arc<dyn ChatAdmission>) -> Router {
    Router::new()
        .route("/api/health", get(health::live))
        .route("/api/health/ping", get(health::ping))
        .route("/api/monitoring/health", get(health::monitoring))
        .route(
            "/v1/models",
            get(|| async { Err::<(), _>(error::AppError::NotReady) })
                .head(|| async { (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")]) }),
        )
        .route("/v1/chat/completions", post(chat::completions))
        .route("/api/v1/chat/completions", post(chat::completions))
        .layer(TraceLayer::new_for_http())
        .with_state(Runtime { app, admission })
}
