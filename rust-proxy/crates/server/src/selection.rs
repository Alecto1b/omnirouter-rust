use axum::http::HeaderMap;
use omniroute_core::types::{
    ChatCompletionRequest, ContentPart, MessageContent, ProviderKind, Role, Tool,
};
use omniroute_storage::Selection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

#[derive(Clone, Copy, Default)]
pub(crate) struct RoutingPolicy {
    pub strategy: Strategy,
    pub ttl_ms: i64,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum Strategy {
    #[default]
    FillFirst,
    RoundRobin(i64),
    LeastUsed,
    ExpiryFirst,
    CostOptimized,
    Random,
    StrictRandom,
    PowerOfTwo,
}

fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())
}

impl RoutingPolicy {
    pub fn from_settings(settings: &BTreeMap<String, Value>, provider: &str) -> Self {
        let overrides = settings
            .get("providerStrategies")
            .and_then(|v| v.get(provider));
        let setting = |name: &str| {
            overrides
                .and_then(|v| v.get(name))
                .filter(|v| !v.is_null())
                .or_else(|| settings.get(name))
        };
        let name = setting("fallbackStrategy")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| settings.get("fallbackStrategy").and_then(Value::as_str));
        let strategy = match name {
            Some("round-robin") => Strategy::RoundRobin(
                setting("stickyRoundRobinLimit")
                    .and_then(number)
                    .unwrap_or(3),
            ),
            Some("least-used") => Strategy::LeastUsed,
            Some("expiry-first") => Strategy::ExpiryFirst,
            Some("cost-optimized") => Strategy::CostOptimized,
            Some("random") => Strategy::Random,
            Some("strict-random") => Strategy::StrictRandom,
            Some("p2c") => Strategy::PowerOfTwo,
            _ => Strategy::FillFirst,
        };
        let ttl_ms = settings
            .get("sessionAffinityTtlMs")
            .filter(|v| !v.is_null())
            .or_else(|| settings.get("codexSessionAffinityTtlMs"))
            .and_then(number)
            .unwrap_or(0);
        Self { strategy, ttl_ms }
    }

    pub fn selection(
        self,
        provider: &str,
        headers: &HeaderMap,
        request: &ChatCompletionRequest,
    ) -> Option<Selection> {
        if self.ttl_ms > 0 {
            let session = session_key(headers, request);
            return Some(Selection::Affinity {
                key: format!("{provider}:{}", hash(&format!("{provider}:{session}"))),
                ttl_ms: self.ttl_ms,
            });
        }
        match self.strategy {
            Strategy::RoundRobin(n) => Some(Selection::RoundRobin(n)),
            Strategy::LeastUsed => Some(Selection::LeastUsed),
            Strategy::ExpiryFirst => Some(Selection::ExpiryFirst),
            Strategy::PowerOfTwo => Some(Selection::PowerOfTwo),
            _ => None,
        }
    }
}

pub(super) fn shuffle<T>(pool: &mut [T]) {
    for i in (1..pool.len()).rev() {
        pool.swap(i, uuid::Uuid::new_v4().as_u128() as usize % (i + 1));
    }
}

#[derive(Default)]
struct Deck {
    members: Vec<String>,
    unused: Vec<String>,
    last: Option<String>,
}

pub(crate) struct Decks<K = ProviderKind>(Mutex<HashMap<K, Deck>>);

impl<K> Default for Decks<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: std::hash::Hash + Eq> Decks<K> {
    pub fn next(&self, key: K, ids: &[String]) -> Result<usize, crate::error::AppError> {
        use crate::error::AppError;
        if ids.len() < 2 {
            return Ok(0);
        }
        let mut members = ids.to_vec();
        members.sort_unstable();
        let mut decks = self.0.lock().map_err(|_| AppError::NotReady)?;
        let deck = decks.entry(key).or_default();
        if deck.members != members || deck.unused.is_empty() {
            deck.unused = members.clone();
            shuffle(&mut deck.unused);
            if deck.members == members && deck.last.as_ref() == deck.unused.last() {
                let last = members.len() - 1;
                deck.unused
                    .swap(last, uuid::Uuid::new_v4().as_u128() as usize % last);
            }
            deck.members = members;
        }
        deck.last = deck.unused.pop();
        ids.iter()
            .position(|id| Some(id) == deck.last.as_ref())
            .ok_or(AppError::NotReady)
    }
}

fn hash(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn normalized(prefix: &str, raw: &str) -> Option<String> {
    if raw.encode_utf16().take(4097).count() > 4096 {
        return None;
    }
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if value.len() <= 180
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    {
        return Some(format!("{prefix}:{value}"));
    }
    Some(format!("{prefix}:sha256:{}", hash(value)))
}

fn input_hash<'a>(parts: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut text = Vec::new();
    for part in parts {
        if text.len() >= 4096 {
            break;
        }
        let separator = usize::from(!text.is_empty());
        let piece: Vec<_> = part
            .encode_utf16()
            .take(4096 - text.len() - separator)
            .collect();
        if String::from_utf16_lossy(&piece).trim().is_empty() {
            continue;
        }
        if separator > 0 {
            text.push(10);
        }
        text.extend(piece);
    }
    (!text.is_empty()).then(|| format!("input:sha256:{}", hash(&String::from_utf16_lossy(&text))))
}

fn content_hash(content: &MessageContent) -> Option<String> {
    match content {
        MessageContent::Text(s) => input_hash(std::iter::once(s.as_str())),
        MessageContent::Parts(parts) => input_hash(parts.iter().filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })),
    }
}

fn fingerprint(request: &ChatCompletionRequest) -> String {
    let mut parts = vec![format!("model:{}", request.model)];
    for (name, roles) in [
        ("sys", &[Role::System, Role::Developer][..]),
        ("user0", &[Role::User][..]),
    ] {
        if let Some(content) = request
            .messages
            .iter()
            .find(|m| roles.contains(&m.role))
            .and_then(|m| m.content.as_ref())
        {
            let text = match content {
                MessageContent::Text(s) => s.clone(),
                MessageContent::Parts(_) => serde_json::to_string(content).unwrap_or_default(),
            };
            if !text.is_empty() {
                parts.push(format!("{name}:{}", &hash(&text)[..8]));
            }
        }
    }
    if let Some(tools) = &request.tools {
        let mut names: Vec<_> = tools
            .iter()
            .map(|Tool::Function { function }| function.name.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        names.sort_unstable();
        if !names.is_empty() {
            parts.push(format!("tools:{}", &hash(&names.join(","))[..8]));
        }
    }
    hash(&parts.join("|"))[..16].to_owned()
}

fn session_key(headers: &HeaderMap, request: &ChatCompletionRequest) -> String {
    let header = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    if let Some(key) = ["x-codex-session-id", "x-session-id", "x-omniroute-session"]
        .into_iter()
        .find_map(header)
        .and_then(|v| normalized("header", v))
    {
        return key;
    }
    let field = |name: &str| request.extra.get(name)?.as_str();
    let metadata = |name: &str| request.extra.get("metadata")?.get(name)?.as_str();
    if let Some(key) = [
        ("metadata", metadata("session_id")),
        ("metadata", metadata("sessionId")),
        ("conversation", field("conversation_id")),
        ("session", field("session_id")),
        ("prompt-cache", field("prompt_cache_key")),
    ]
    .into_iter()
    .find_map(|(prefix, value)| normalized(prefix, value?))
    {
        return key;
    }
    if let Some(key) = request
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .or_else(|| request.messages.first())
        .and_then(|m| m.content.as_ref())
        .and_then(content_hash)
    {
        return key;
    }
    if let Some(key) = ["prompt", "query", "instruction"]
        .into_iter()
        .filter_map(field)
        .find_map(|v| input_hash(std::iter::once(v)))
    {
        return key;
    }
    if let Some(id) = [
        "x-session-id",
        "x_session_id",
        "x-omniroute-session",
        "session-id",
    ]
    .into_iter()
    .find_map(header)
    {
        return format!(
            "ext:{}",
            String::from_utf16_lossy(&id.encode_utf16().take(64).collect::<Vec<_>>())
        );
    }
    fingerprint(request)
}
