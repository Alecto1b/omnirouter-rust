use crate::{Runtime, error::AppError};
use axum::http::HeaderMap;
use omniroute_core::types::Secret;
use omniroute_storage::KeyPolicy;

/// External proxy identity stamps, cookies and query-string keys never become a
/// management principal. Only a checked stored key is currently supported.
pub(crate) async fn authenticate(
    state: &Runtime,
    h: &HeaderMap,
    required: bool,
) -> Result<Option<KeyPolicy>, AppError> {
    let mut keys = Vec::new();
    for key in ["authorization", "x-api-key", "x-goog-api-key"] {
        for v in h.get_all(key).iter() {
            let value = v.to_str().map_err(|_| AppError::Unauthorized)?.trim();
            let token = if key == "authorization" {
                value
                    .split_once(' ')
                    .filter(|(s, _)| s.eq_ignore_ascii_case("bearer"))
                    .map(|(_, s)| s.trim())
                    .unwrap_or("")
            } else {
                value
            };
            if !token.is_empty() && !keys.contains(&token) {
                keys.push(token)
            }
        }
    }
    if keys.len() > 1 {
        return Err(AppError::Unauthorized);
    }
    if h.contains_key("x-playground-api-key-id")
        || h.contains_key("x-omniroute-self-loop-api-key-id")
    {
        return Err(AppError::Forbidden);
    }
    if let Some(raw) = keys.first() {
        let token = Secret::new(*raw);
        if let Some(record) = state
            .app
            .db
            .find_api_key(&token)
            .await
            .map_err(|_| AppError::NotReady)?
        {
            let policy = state
                .app
                .db
                .policy(&record.id)
                .await
                .map_err(|_| AppError::NotReady)?;
            if policy.unsupported {
                return Err(AppError::NotReady);
            }
            return Ok(Some(policy));
        }
        if required
            || state
                .app
                .db
                .known_key(&token)
                .await
                .map_err(|_| AppError::NotReady)?
        {
            return Err(AppError::Unauthorized);
        }
    }
    if required {
        Err(AppError::Unauthorized)
    } else {
        Ok(None)
    }
}
pub(crate) async fn client(
    state: &Runtime,
    h: &HeaderMap,
    endpoint: &str,
) -> Result<Option<KeyPolicy>, AppError> {
    let db_required = match state.app.db.feature_flag("REQUIRE_API_KEY").await {
        Ok(None) => false,
        Ok(Some(v)) => !matches!(v.as_str(), "false" | "0" | "no" | "off"),
        Err(_) => true,
    };
    let required = state.app.config.require_api_key
        || !state.app.config.bind.ip().is_loopback()
        || db_required;
    let key = authenticate(state, h, required)
        .await
        .map_err(|e| match e {
            AppError::Unauthorized => AppError::ClientAuth {
                presented: ["authorization", "x-api-key", "x-goog-api-key"]
                    .iter()
                    .any(|k| h.contains_key(*k)),
            },
            e => e,
        })?;
    if endpoint == "chat"
        && (state.app.config.needs_node_content_policy
            || state
                .app
                .db
                .needs_node_policy()
                .await
                .map_err(|_| AppError::NotReady)?)
    {
        return Err(AppError::NotReady);
    }
    if let Some(k) = &key {
        if !k.endpoints.is_empty() && !k.endpoints.iter().any(|v| v == endpoint) {
            return Err(AppError::Forbidden);
        }
        if endpoint == "chat" && state.app.config.default_rate_limited {
            return Err(AppError::NotReady);
        }
        if endpoint == "chat"
            && state
                .app
                .db
                .metered_policy(&k.id)
                .await
                .map_err(|_| AppError::NotReady)?
        {
            return Err(AppError::NotReady);
        }
    }
    Ok(key)
}
pub(crate) async fn management(state: &Runtime, h: &HeaderMap) -> Result<(), AppError> {
    let k = authenticate(state, h, true)
        .await
        .map_err(|e| {
            if matches!(e, AppError::Unauthorized)
                && (h.contains_key("authorization") || h.contains_key("x-api-key"))
            {
                AppError::Forbidden
            } else {
                e
            }
        })?
        .ok_or(AppError::Unauthorized)?;
    if k.scopes.iter().any(|s| s == "manage" || s == "admin") {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}
