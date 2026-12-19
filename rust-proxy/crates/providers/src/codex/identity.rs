use crate::native;
use lru::LruCache;
use omniroute_core::types::{ChatCompletionRequest, ProviderConnection};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

const TURN: &str = "x-codex-turn-metadata";
const STATE: &str = "x-codex-turn-state";
const INSTALL: &str = "x-codex-installation-id";
const WINDOW: &str = "x-codex-window-id";
const ID_HEADERS: [&str; 8] = [
    "session-id",
    "session_id",
    "thread-id",
    "thread_id",
    "x-client-request-id",
    INSTALL,
    WINDOW,
    TURN,
];

pub(super) fn session_id(raw: &str) -> Option<&str> {
    let id = raw.trim();
    ((1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-')))
    .then_some(id)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers.get(name)?.to_str().ok()?.trim();
    (!value.is_empty()).then_some(value)
}

fn client_session(headers: &HeaderMap) -> Option<&str> {
    ["session-id", "session_id"]
        .into_iter()
        .find_map(|k| session_id(header(headers, k)?))
}

pub(super) fn client_version(headers: &HeaderMap) -> Option<&str> {
    if let Some(version) = header(headers, "version").filter(|v| {
        v.len() <= 32
            && v.as_bytes()[0].is_ascii_alphanumeric()
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }) {
        return Some(version);
    }
    header(headers, "user-agent")?
        .split_ascii_whitespace()
        .find_map(|token| {
            let (name, tail) = token.split_once('/')?;
            let name = name.to_ascii_lowercase();
            let suffix = name
                .strip_prefix("codex_")
                .or_else(|| name.strip_prefix("codex-"))?;
            if !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return None;
            }
            let (major, rest) = tail.split_once('.')?;
            let (minor, patch) = rest.split_once('.')?;
            let digits = patch.bytes().take_while(u8::is_ascii_digit).count();
            let len = major.len() + minor.len() + 2 + digits;
            (len <= 32
                && digits > 0
                && [major, minor]
                    .iter()
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
            .then_some(&tail[..len])
        })
}

fn property<'a>(c: &'a ProviderConnection, name: &str) -> Option<&'a str> {
    native::property(c, name).map(str::trim)
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && matches!(value.as_bytes()[14], b'1'..=b'5')
        && matches!(
            value.as_bytes()[19].to_ascii_lowercase(),
            b'8' | b'9' | b'a' | b'b'
        )
        && Uuid::try_parse(value).is_ok()
}

fn derive(input: String, legacy: bool) -> String {
    let mut bytes = Sha256::digest(input);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = if legacy {
        (bytes[8] & 0x0f) | 0xa0
    } else {
        (bytes[8] & 0x3f) | 0x80
    };
    Uuid::from_bytes(std::array::from_fn(|i| bytes[i])).to_string()
}

fn put(headers: &mut HeaderMap, name: &'static str, text: &str) {
    if let Ok(value) = HeaderValue::from_str(text) {
        headers.insert(name, value);
    }
}

fn merged(raw: Option<&str>, fields: &Map<String, Value>) -> String {
    let mut result = raw
        .and_then(|v| serde_json::from_str::<Map<String, Value>>(v).ok())
        .unwrap_or_default();
    result.retain(|k, _| !k.eq_ignore_ascii_case(STATE));
    result.extend(fields.clone());
    Value::Object(result).to_string()
}

pub(super) fn apply(
    c: &ProviderConnection,
    req: &ChatCompletionRequest,
    incoming: &HeaderMap,
    body: &mut Value,
    headers: &mut HeaderMap,
) {
    let mode = property(c, "codexFingerprintMode")
        .or_else(|| property(c, "codex_fingerprint_mode"))
        .unwrap_or("session")
        .to_ascii_lowercase();
    let mut metadata = req
        .extra
        .get("client_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.retain(|k, _| !k.eq_ignore_ascii_case(STATE));
    if mode == "off" {
        for name in ID_HEADERS {
            if let Some(value) = header(incoming, name) {
                put(headers, name, value);
            }
        }
        if !metadata.is_empty() {
            body["client_metadata"] = Value::Object(metadata);
        }
        return;
    }
    let legacy = ["workspaceId", "accountId", "email"]
        .into_iter()
        .find_map(|k| property(c, k));
    let account = if c.id.trim().is_empty() {
        property(c, "connectionId").or(legacy).unwrap_or("default")
    } else {
        c.id.trim()
    };
    let seed = property(c, "codexFingerprintSeed").filter(|s| valid_uuid(s));
    let installation = property(c, "codexInstallationId")
        .filter(|s| valid_uuid(s))
        .map(str::to_owned)
        .unwrap_or_else(|| match seed {
            Some(s) => derive(format!("omniroute:codex-installation:v2:{s}"), false),
            None => derive(
                format!("omniroute-codex-installation:{}", legacy.unwrap_or(account)),
                legacy.is_some(),
            ),
        });
    put(headers, INSTALL, &installation);
    metadata.insert(INSTALL.into(), json!(installation));
    let mut fields = Map::from_iter([("installation_id".into(), json!(installation))]);
    let presented = ID_HEADERS.iter().any(|k| header(incoming, k).is_some())
        || ["prompt_cache_key", "session_id", "conversation_id"]
            .iter()
            .any(|k| {
                req.extra
                    .get(*k)
                    .and_then(Value::as_str)
                    .and_then(session_id)
                    .is_some()
            });
    let converge = mode != "device" && presented;
    if converge {
        let (v, source) = seed.map_or((1, account), |s| (2, s));
        let session = derive(format!("omniroute:codex-session-id:v{v}:{source}"), false);
        let client = client_session(incoming).filter(|_| mode != "full");
        let thread = client
            .map(|id| {
                derive(
                    format!("omniroute:codex-thread-id:v{v}:{source}:{id}"),
                    false,
                )
            })
            .unwrap_or_else(|| session.clone());
        if let Some(id) = client
            && property(c, "codexPromptCacheKeyScope")
                .is_some_and(|s| s.eq_ignore_ascii_case("thread"))
            && req
                .extra
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .and_then(session_id)
                == Some(id)
        {
            body["prompt_cache_key"] = json!(thread);
        }
        let window = format!("{thread}:0");
        let turn = Uuid::new_v4().to_string();
        for (key, value) in [
            ("session-id", &session),
            ("session_id", &session),
            ("thread-id", &thread),
            ("x-client-request-id", &thread),
            (WINDOW, &window),
        ] {
            put(headers, key, value);
        }
        for (key, value) in [
            ("session_id", session),
            ("thread_id", thread),
            ("turn_id", turn),
        ] {
            metadata.insert(key.into(), json!(value));
            fields.insert(key.into(), Value::String(value));
        }
        metadata.insert(WINDOW.into(), json!(window));
        fields.insert("window_id".into(), json!(window));
        fields.insert(
            "turn_started_at_unix_ms".into(),
            json!(chrono::Utc::now().timestamp_millis()),
        );
    }
    let raw = header(incoming, TURN);
    if converge || raw.is_some() {
        put(headers, TURN, &merged(raw, &fields));
    }
    if let Some(value) = metadata.get_mut(TURN) {
        *value = Value::String(merged(value.as_str(), &fields));
    }
    body["client_metadata"] = Value::Object(metadata);
}

pub(super) struct TurnOrigins(Mutex<LruCache<[u8; 32], Instant>>);
impl Default for TurnOrigins {
    fn default() -> Self {
        Self(Mutex::new(LruCache::new(
            4096.try_into().expect("nonzero capacity"),
        )))
    }
}
impl TurnOrigins {
    fn key(c: &ProviderConnection, incoming: &HeaderMap, state: &str) -> Option<[u8; 32]> {
        let session = client_session(incoming)?;
        if c.id.is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        for field in [
            c.id.as_str(),
            super::transport::account_id(c).unwrap_or(""),
            session,
            state,
        ] {
            hash.update(field.len().to_be_bytes());
            hash.update(field.as_bytes());
        }
        Some(hash.finalize().into())
    }
    pub(super) fn echo(
        &self,
        c: &ProviderConnection,
        incoming: &HeaderMap,
        headers: &mut HeaderMap,
    ) {
        if let Some(state) = header(incoming, STATE)
            && let Some(key) = Self::key(c, incoming, state)
            && let Ok(cache) = self.0.lock()
            && cache
                .peek(&key)
                .is_some_and(|time| time.elapsed() < Duration::from_secs(7200))
        {
            let mut value = incoming[STATE].clone();
            value.set_sensitive(true);
            headers.insert(STATE, value);
        }
    }
    pub(super) fn turn_state(response: &HeaderMap) -> Option<reqwest::header::HeaderValue> {
        let mut state = reqwest::header::HeaderValue::from_str(header(response, STATE)?).ok()?;
        state.set_sensitive(true);
        Some(state)
    }
    pub(super) fn record(&self, c: &ProviderConnection, incoming: &HeaderMap, state: &str) {
        if let Some(key) = Self::key(c, incoming, state)
            && let Ok(mut cache) = self.0.lock()
        {
            cache.put(key, Instant::now());
        }
    }
}
