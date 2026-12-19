mod auth;
mod breaker;
mod catalog;
pub mod chat;
pub mod error;
mod health;
mod management;
mod model_lock;
mod responses;
mod selection;

use axum::{
    Router,
    routing::{get, post},
};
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
    admission: Option<Arc<dyn chat::ChatAdmission>>,
    dispatch: Arc<chat::Dispatch>,
    started: std::time::Instant,
}
pub fn router(state: AppState) -> Router {
    build(state, None)
}
/// Trusted embeddings can provide their existing request policy. Never selected by HTTP.
pub fn router_with_admission(state: AppState, admission: Arc<dyn chat::ChatAdmission>) -> Router {
    build(state, Some(admission))
}
fn build(app: AppState, admission: Option<Arc<dyn chat::ChatAdmission>>) -> Router {
    let models = get(catalog::get)
        .head(catalog::head)
        .options(catalog::options);
    Router::new()
        .route("/api/health", get(health::live))
        .route("/api/health/ping", get(health::ping))
        .route("/api/monitoring/health", get(health::monitoring))
        .route("/api/providers", get(management::providers))
        .route("/api/combos", get(management::combos))
        .route("/v1/models", models.clone())
        .route("/api/v1/models", models)
        .route("/v1/chat/completions", post(chat::completions))
        .route("/api/v1/chat/completions", post(chat::completions))
        .route("/v1/responses", post(chat::completions))
        .route("/api/v1/responses", post(chat::completions))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::extract::Request| {
                let route = req
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .map(|p| p.as_str());
                tracing::info_span!("http_request", route)
            }),
        )
        .with_state(Runtime {
            app,
            admission,
            dispatch: Arc::new(chat::Dispatch::default()),
            started: std::time::Instant::now(),
        })
}
