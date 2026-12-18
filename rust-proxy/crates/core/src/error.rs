use std::time::Duration;

use reqwest::StatusCode;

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
            Self::Transport(err) if err.is_timeout() || err.is_connect() => {
                UpstreamClass::Retryable
            }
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

    pub fn client_status(&self) -> StatusCode {
        match self {
            Self::Http { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY)
            }
            Self::Transport(err) if err.is_timeout() => StatusCode::GATEWAY_TIMEOUT,
            Self::Transport(_) | Self::Protocol(_) | Self::Refresh(_) => StatusCode::BAD_GATEWAY,
        }
    }
}
