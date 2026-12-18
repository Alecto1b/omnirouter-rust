use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use omniroute_core::{error::UpstreamError, types::ProviderKind};
use omniroute_storage::DbError;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("invalid or missing API key")]
    Unauthorized,
    #[error("client API authentication failed")]
    ClientAuth { presented: bool },
    #[error("API key is not permitted for this request")]
    Forbidden,
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("model `{0}` not found")]
    ModelNotFound(String),
    #[error("no available {} account", .0.as_str())]
    NoAvailableAccount(ProviderKind),
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    #[error("configured admission policy is unavailable")]
    NotReady,
    #[error(transparent)]
    Db(#[from] DbError),
}

impl AppError {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::ClientAuth { .. } | Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            Self::ModelNotFound(_) => StatusCode::BAD_REQUEST,
            Self::NoAvailableAccount(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Upstream(err) => err.client_status(),
            Self::NotReady => StatusCode::SERVICE_UNAVAILABLE,
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub(crate) fn error_type(&self) -> &'static str {
        match self {
            Self::ClientAuth { .. } | Self::Unauthorized => "authentication_error",
            Self::Forbidden => "permission_error",
            Self::InvalidRequest(_) | Self::ModelNotFound(_) => "invalid_request_error",
            Self::NoAvailableAccount(_) | Self::Upstream(_) => "upstream_error",
            Self::NotReady | Self::Db(_) => "server_error",
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let Self::ClientAuth { presented } = self {
            let id = uuid::Uuid::new_v4().to_string();
            return (
                StatusCode::UNAUTHORIZED,[("x-request-id",id.clone()),("x-omniroute-route-class","CLIENT_API".to_string())],
                Json(json!({"error":{"code":"AUTH_002","message":if presented{"Invalid API key"}else{"Authentication required"},"correlation_id":id}}))
            ).into_response();
        }
        let status = self.status();
        let body = json!({
            "error": {
                "message": match &self { Self::Db(_) => "storage unavailable".to_owned(), Self::Upstream(_) => "upstream request failed".to_owned(), _ => self.to_string() },
                "type": self.error_type(),
                "code": status.as_u16(),
            }
        });
        let mut response = (status, Json(body)).into_response();
        if let Self::Upstream(e) = &self
            && let Some(d) = e.retry_after()
            && let Ok(v) = axum::http::HeaderValue::from_str(
                &d.as_secs()
                    .saturating_add(u64::from(d.subsec_nanos() > 0))
                    .max(1)
                    .to_string(),
            )
        {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, v);
        }
        response
    }
}
