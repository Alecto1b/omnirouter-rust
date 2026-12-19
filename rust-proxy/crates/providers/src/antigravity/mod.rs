mod schema;
mod transport;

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
