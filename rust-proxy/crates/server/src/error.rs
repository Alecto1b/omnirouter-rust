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
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("model `{0}` not found")]
    ModelNotFound(String),
    #[error("no available {} account", .0.as_str())]
    NoAvailableAccount(ProviderKind),
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    #[error("inference is not available until route authorization is configured")]
    NotReady,
    #[error(transparent)]
    Db(#[from] DbError),
}

impl AppError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            Self::ModelNotFound(_) => StatusCode::NOT_FOUND,
            Self::NoAvailableAccount(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Upstream(err) => err.client_status(),
            Self::NotReady => StatusCode::SERVICE_UNAVAILABLE,
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_type(&self) -> &'static str {
        match self {
            Self::Unauthorized => "authentication_error",
            Self::InvalidRequest(_) | Self::ModelNotFound(_) => "invalid_request_error",
            Self::NoAvailableAccount(_) | Self::Upstream(_) => "upstream_error",
            Self::NotReady | Self::Db(_) => "server_error",
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = json!({
            "error": {
                "message": match &self { Self::Db(_) => "storage unavailable".to_owned(), Self::Upstream(_) => "upstream request failed".to_owned(), _ => self.to_string() },
                "type": self.error_type(),
                "code": status.as_u16(),
            }
        });
        (status, Json(body)).into_response()
    }
}
