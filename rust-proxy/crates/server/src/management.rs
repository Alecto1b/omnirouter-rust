use crate::{Runtime, auth, error::AppError};
use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) async fn providers(
    State(s): State<Runtime>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, AppError> {
    auth::management(&s, &h).await?;
    let provider = q
        .get("provider")
        .map(|p| p.trim())
        .filter(|p| !p.is_empty());
    let limit = q
        .get("limit")
        .and_then(|s| s.parse().ok())
        .filter(|n: &usize| *n > 0)
        .unwrap_or(usize::MAX);
    let offset = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut all = s.app.db.provider_metadata().await?;
    all.retain(|row| provider.is_none_or(|p| row["provider"].as_str() == Some(p)));
    let total = all.len();
    let page: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
    Ok(Json(json!({"connections":page,"total":total})))
}
pub(crate) async fn combos(
    State(s): State<Runtime>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, AppError> {
    auth::management(&s, &h).await?;
    let read = |k: &str, default: i64, min: i64, max: i64| -> Result<i64, AppError> {
        match q.get(k).filter(|s| !s.is_empty()) {
            None => Ok(default),
            Some(v) => v
                .parse::<i64>()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| AppError::InvalidRequest(format!("invalid {k}"))),
        }
    };
    let (rows, total) = s
        .app
        .db
        .combos(
            read("limit", 100, 1, 1000)?,
            read("offset", 0, 0, i64::MAX)?,
        )
        .await?;
    Ok(Json(json!({"combos":rows,"total":total})))
}
