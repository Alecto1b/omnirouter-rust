use crate::Runtime;
use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use std::time::Instant;

const NO_CACHE: &str = "no-store, no-cache, must-revalidate";
fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) async fn live() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, NO_CACHE)],
        Json(json!({"status":"ok","timestamp":timestamp()})),
    )
}

pub(crate) async fn ping(State(state): State<Runtime>) -> Response {
    let started = Instant::now();
    match state.app.db.ping().await {
        Ok(true)=>([(header::CACHE_CONTROL,NO_CACHE)],Json(json!({"status":"ok","timestamp":timestamp(),"latencyMs":started.elapsed().as_millis()}))).into_response(),
        other=>(StatusCode::SERVICE_UNAVAILABLE,Json(json!({"status":"error","error":if other.is_ok() {"db_query_failed"} else {"ping_failed"}}))).into_response(),
    }
}

// Phase 1 supports only the anonymous limited projection, not the authenticated dashboard.
pub(crate) async fn monitoring() -> Json<Value> {
    Json(json!({"status":"ok"}))
}
