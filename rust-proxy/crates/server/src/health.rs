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

pub(crate) async fn monitoring(State(s): State<Runtime>, h: axum::http::HeaderMap) -> Json<Value> {
    let mut data = match s.app.db.setup_complete().await {
        Ok(done) => json!({"status":"healthy","setupComplete":done}),
        Err(_) => json!({"status":"degraded"}),
    };
    if crate::auth::management(&s, &h).await.is_ok() {
        data["timestamp"] = timestamp().into();
        data["uptime"] = s.started.elapsed().as_secs_f64().into();
        if let Ok(rows) = s.app.db.provider_metadata().await {
            data["activeConnections"] = rows.len().into();
        }
    }
    Json(data)
}
