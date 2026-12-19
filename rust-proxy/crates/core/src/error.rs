use std::time::Duration;

use reqwest::StatusCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamClass {
    Auth,
    Quota,
    RateLimited,
    ModelCapacity,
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
        cap_retry_after: bool,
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
            cap_retry_after: false,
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

/// Retry-After is either decimal seconds or an HTTP date. A service can give an
/// absolute reset several hours away; treating it as a missing header would shorten
/// that limit to the local fallback and retry too early.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    retry_after_at(value, chrono::Utc::now())
}
fn retry_after_at(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // Saturate oversized numeric values instead of abbreviating their limit.
        return Some(Duration::from_secs(
            value.parse::<u64>().unwrap_or(u64::MAX),
        ));
    }
    let instant = chrono::DateTime::parse_from_rfc2822(value).ok()?.to_utc();
    Some((instant - now).to_std().unwrap_or_default())
}
#[cfg(test)]
mod retry_after_tests {
    use super::*;
    #[test]
    fn understands_both_retry_after_forms_without_reducing_long_limits() {
        let now = "2026-12-18T12:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert_eq!(retry_after_at(" 43 ", now), Some(Duration::from_secs(43)));
        assert_eq!(
            retry_after_at("Fri, 18 Dec 2026 17:00:00 GMT", now),
            Some(Duration::from_secs(18000))
        );
        assert_eq!(
            retry_after_at("Fri, 18 Dec 2026 11:00:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(
            retry_after_at("9999999999999999999999999999", now),
            Some(Duration::from_secs(u64::MAX))
        );
        assert_eq!(retry_after_at("invalid", now), None);
    }
}
