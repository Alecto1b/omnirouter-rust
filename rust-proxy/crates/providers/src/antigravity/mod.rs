mod schema;
mod transport;

pub(crate) fn retry_hint(body: &str) -> Option<(std::time::Duration, bool)> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let details = value
        .pointer("/error/details")
        .or_else(|| value.get("details"))?
        .as_array()?;
    let retry = details
        .iter()
        .filter(|d| d["@type"].as_str().is_some_and(|t| t.contains("RetryInfo")))
        .find_map(|d| delay(d["retryDelay"].as_str()?));
    if let Some(duration) = retry {
        return Some((duration.min(std::time::Duration::from_secs(86400)), false));
    }
    details.iter().find_map(|d| {
        let metadata = &d["metadata"];
        let timestamp = metadata["quotaResetTimeStamp"]
            .as_str()
            .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok())
            .and_then(|t| (t - chrono::Utc::now()).to_std().ok());
        timestamp
            .or_else(|| delay(metadata["quotaResetDelay"].as_str()?))
            .or_else(|| delay(d["retryDelay"].as_str()?))
            .map(|duration| (duration, true))
    })
}

fn delay(raw: &str) -> Option<std::time::Duration> {
    let text = raw.trim().to_ascii_lowercase();
    let number = |s: &str| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    let millis = if let Some(ms) = text.strip_suffix("ms") {
        number(ms)?
    } else {
        let (hours, rest) = text.split_once('h').unwrap_or(("0", &text));
        let (minutes, rest) = rest.split_once('m').unwrap_or(("0", rest));
        let seconds = if rest.is_empty() {
            0.0
        } else {
            number(rest.strip_suffix('s').unwrap_or(rest))?
        };
        (number(hours)? * 3600.0 + number(minutes)? * 60.0 + seconds) * 1000.0
    };
    let ms = millis.round() as u64;
    (ms > 0).then(|| std::time::Duration::from_millis(ms))
}

pub(crate) fn exhausted(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if lower.contains("reset after 0s") || lower.contains("reset in 0s") {
        return false;
    }
    let matches = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if matches(&[
        "quota_exhausted",
        "quota exhausted",
        "quota reached",
        "enable overages",
        "individual quota",
        "google_one_ai",
        "insufficient credit",
        "not enough credit",
        "credit exhausted",
        "credits exhausted",
        "credit balance",
        "minimumcreditamountforusage",
        "minimum credit",
        "insufficient_g1_credits_balance",
        "g1_credits",
    ]) {
        return true;
    }
    !matches(&[
        "per minute",
        "rpm",
        "rate limit",
        "rate_limit",
        "too many requests",
    ]) && matches(&["free tier", "daily limit", "exhausted your capacity"])
}
pub use transport::AntigravityProvider;
