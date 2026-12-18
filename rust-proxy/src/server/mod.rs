use std::sync::Arc;

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::db::Db;
use crate::error::AppError;
use crate::providers::ProviderRegistry;
use crate::types::{ChatCompletionRequest, ModelList};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Db,
    pub providers: Arc<ProviderRegistry>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/monitoring/health", get(health))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/api/v1/chat/completions", post(chat_completions))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn list_models() -> Result<Json<ModelList>, AppError> {
    Ok(Json(ModelList {
        object: "list".to_owned(),
        data: Vec::new(),
    }))
}

async fn chat_completions(
    Json(_request): Json<ChatCompletionRequest>,
) -> Result<Json<Value>, AppError> {
    Err(AppError::InvalidRequest("http-router not yet implemented".to_owned()))
}
