use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::db::DbError;
use crate::types::ProviderKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamClass {
    Auth,
    Quota,
    RateLimited,
    Retryable,
    Fatal,
}

impl UpstreamClass {
    pub fn from_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::Auth,
            402 => Self::Quota,
            429 => Self::RateLimited,
            408 | 500..=599 => Self::Retryable,
            _ => Self::Fatal,
        }
    }

    pub fn should_failover(self) -> bool {
        !matches!(self, Self::Fatal)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("upstream returned HTTP {status}: {message}")]
    Http {
        status: u16,
        class: UpstreamClass,
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("upstream transport error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("upstream protocol error: {0}")]
    Protocol(String),
    #[error("token refresh failed: {0}")]
    Refresh(String),
}

impl UpstreamError {
    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self::Http {
            status,
            class: UpstreamClass::from_status(status),
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn class(&self) -> UpstreamClass {
        match self {
            Self::Http { class, .. } => *class,
            Self::Transport(err) if err.is_timeout() || err.is_connect() => UpstreamClass::Retryable,
            Self::Transport(_) | Self::Protocol(_) => UpstreamClass::Fatal,
            Self::Refresh(_) => UpstreamClass::Auth,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    fn client_status(&self) -> StatusCode {
        match self {
            Self::Http { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY)
            }
            Self::Transport(err) if err.is_timeout() => StatusCode::GATEWAY_TIMEOUT,
            Self::Transport(_) | Self::Protocol(_) | Self::Refresh(_) => StatusCode::BAD_GATEWAY,
        }
    }
}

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
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_type(&self) -> &'static str {
        match self {
            Self::Unauthorized => "authentication_error",
            Self::InvalidRequest(_) | Self::ModelNotFound(_) => "invalid_request_error",
            Self::NoAvailableAccount(_) | Self::Upstream(_) => "upstream_error",
            Self::Db(_) => "server_error",
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = json!({
            "error": {
                "message": self.to_string(),
                "type": self.error_type(),
                "code": status.as_u16(),
            }
        });
        (status, Json(body)).into_response()
    }
}
