use super::{DateTime, Db, DbError, ProviderKind, Utc, accounts::invalid};
use chrono::SecondsFormat;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuotaScope {
    Codex,
    Spark,
    Gemini,
    Claude,
}

impl QuotaScope {
    pub fn for_model(kind: ProviderKind, model: &str) -> Option<Self> {
        let model = model.trim().to_ascii_lowercase();
        match kind {
            ProviderKind::Codex if model.contains("spark") || model.contains("bengalfox") => {
                Some(Self::Spark)
            }
            ProviderKind::Codex => Some(Self::Codex),
            ProviderKind::Antigravity => {
                let raw = model
                    .strip_prefix("antigravity/")
                    .or_else(|| model.strip_prefix("agy/"))
                    .unwrap_or(&model);
                let bare = raw.split_once('/').map_or(raw, |(_, id)| id);
                if bare.contains("gemini") {
                    return Some(Self::Gemini);
                }
                (bare.starts_with("claude-")
                    || bare.starts_with("cloud-")
                    || bare.contains("/claude-")
                    || bare.contains("/cloud-")
                    || bare.contains("anthropic"))
                .then_some(Self::Claude)
            }
            _ => None,
        }
    }

    fn provider(self) -> ProviderKind {
        match self {
            Self::Codex | Self::Spark => ProviderKind::Codex,
            Self::Gemini | Self::Claude => ProviderKind::Antigravity,
        }
    }

    fn field(self) -> &'static str {
        match self {
            Self::Codex | Self::Spark => "codexScopeRateLimitedUntil",
            Self::Gemini | Self::Claude => "antigravityFamilyRateLimitedUntil",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Spark => "spark",
            Self::Gemini => "gemini",
            Self::Claude => "claude",
        }
    }

    pub(super) fn path(self) -> String {
        format!("$.{}.{}", self.field(), self.name())
    }

    pub fn active_until(self, data: &Map<String, Value>) -> Option<DateTime<Utc>> {
        let v = data.get(self.field())?.get(self.name())?;
        parse_until(
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string())),
        )
    }
}

pub(super) fn parse_until(raw: Option<String>) -> Option<DateTime<Utc>> {
    let raw = raw?;
    let time = raw
        .parse::<DateTime<Utc>>()
        .ok()
        .or_else(|| DateTime::from_timestamp_millis(raw.parse().ok()?))?;
    (time > Utc::now()).then_some(time)
}

impl Db {
    pub async fn mark_scope_limited(
        &self,
        id: &str,
        scope: QuotaScope,
        until: DateTime<Utc>,
    ) -> Result<(), DbError> {
        let id = id.to_owned();
        self.read(move |conn| {
            let tx = Transaction::new_unchecked(conn,TransactionBehavior::Immediate)?;
            let current: Option<String> = tx.query_row(
                "SELECT COALESCE(provider_specific_data,'{}') FROM provider_connections
                 WHERE id=?1 AND provider=?2 AND is_active=1",
                params![id,scope.provider().as_str()], |r|r.get(0)
            ).optional()?;
            let Some(raw) = current else { return Ok(()) };
            let mut data: Map<String,Value> = serde_json::from_str(&raw)
                .map_err(|_|invalid("provider_connections","invalid provider data"))?;
            if let Some(active) = scope.active_until(&data)
                && (scope.provider() == ProviderKind::Codex || active >= until) {
                return Ok(());
            }
            let mut set = |field: &str, value: Value| {
                let entry = data.entry(field).or_insert_with(||json!({}));
                if !entry.is_object() {
                    *entry = json!({});
                }
                entry[scope.name()] = value;
            };
            set(scope.field(),json!(until.to_rfc3339_opts(SecondsFormat::Millis,true)));
            if scope.provider() == ProviderKind::Codex {
                set("codexScopeRateLimitSource",json!("fallback"));
            }
            tx.execute("UPDATE provider_connections SET provider_specific_data=?1,updated_at=?2 WHERE id=?3",
                params![Value::Object(data).to_string(),Utc::now().to_rfc3339_opts(SecondsFormat::Millis,true),id])?;
            tx.commit()?;
            Ok(())
        }).await
    }
}
