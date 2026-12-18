//! Read the existing OmniRoute store without creating, migrating, or deleting rows.
//! A key's identity is not an authorization grant: endpoint, model, budget,
//! schedule, IP and other request policies are checked separately by the caller.

mod crypto;

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::time::Duration;

use omniroute_core::types::{ProviderConnection, ProviderKind, RefreshedTokens, Secret};

pub use crypto::{CryptoError, FieldCipher, looks_encrypted};

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database lock poisoned")]
    Poisoned,
    #[error("database operation is not implemented: {0}")]
    Unsupported(&'static str),
    #[error("database did not enter WAL mode")]
    WalUnavailable,
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("credential decryption failed: {0}")]
    Crypto(#[from] CryptoError),
    #[error("database task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("invalid row in {table}: {reason}")]
    InvalidRow { table: &'static str, reason: String },
}

#[derive(Debug, Clone)]
pub struct ApiKeyRecord {
    pub id: String,
    pub name: String,
    pub allowed_models: Vec<String>,
    pub no_log: bool,
}

#[derive(Debug, Clone)]
pub struct UsageEntry {
    pub provider: ProviderKind,
    pub model: String,
    pub connection_id: String,
    pub api_key_id: Option<String>,
    pub api_key_name: Option<String>,
    pub endpoint: String,
    pub tokens_input: u64,
    pub tokens_output: u64,
    pub tokens_cache_read: u64,
    pub tokens_reasoning: u64,
    pub status: u16,
    pub success: bool,
    pub latency_ms: u64,
    pub ttft_ms: u64,
    pub error_code: Option<String>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    _cipher: Option<Arc<FieldCipher>>,
}

impl Db {
    pub fn open(path: &Path, cipher: Option<FieldCipher>) -> Result<Self, DbError> {
        // No CREATE: failing on a typo is preferable to silently starting with an empty account store.
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_millis(2_000))?;
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::WalUnavailable);
        }
        conn.pragma_update(None, "cache_size", -4_000)?;
        conn.pragma_update(None, "mmap_size", 0)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            _cipher: cipher.map(Arc::new),
        })
    }

    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, DbError> + Send + 'static,
    ) -> Result<T, DbError> {
        let shared = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let conn = shared.lock().map_err(|_| DbError::Poisoned)?;
            f(&conn)
        })
        .await?
    }

    pub async fn active_connections(
        &self,
        _kind: ProviderKind,
    ) -> Result<Vec<ProviderConnection>, DbError> {
        Err(DbError::Unsupported("active_connections"))
    }

    /// Finds an active, non-revoked identity, **not** route authorization.
    /// Missing migrated columns error closed; raw keys never enter a SQL statement.
    pub async fn find_api_key(&self, raw_key: &Secret) -> Result<Option<ApiKeyRecord>, DbError> {
        if raw_key.expose().is_empty() {
            return Ok(None);
        }
        let hash = hex::encode(Sha256::digest(raw_key.expose().as_bytes()));
        self.read(move |conn| {
            let mut stmt = conn.prepare("SELECT id,name,allowed_models,no_log,expires_at FROM api_keys
                     WHERE key_hash = ?1 AND is_active = 1 AND is_banned = 0 AND revoked_at IS NULL LIMIT 2")?;
            let mut rows = stmt.query([hash])?;
            let Some(row) = rows.next()? else { return Ok(None); };
            if let Some(expiry) = row.get::<_,Option<String>>(4)? {
                let Ok(when) = DateTime::parse_from_rfc3339(&expiry) else { return Ok(None); };
                if when <= Utc::now() { return Ok(None); }
            }
            let allowed_models = serde_json::from_str::<Vec<String>>(&row.get::<_,String>(2)?)
                .map_err(|_| DbError::InvalidRow { table: "api_keys", reason: "invalid allowed_models".into() })?;
            let record = ApiKeyRecord { id:row.get(0)?, name:row.get(1)?, allowed_models, no_log:row.get(3)? };
            if rows.next()?.is_some() { return Err(DbError::InvalidRow { table:"api_keys", reason:"ambiguous key hash".into() }); }
            Ok(Some(record))
        }).await
    }

    pub async fn save_tokens(
        &self,
        _connection_id: &str,
        _tokens: &RefreshedTokens,
    ) -> Result<(), DbError> {
        Err(DbError::Unsupported("save_tokens"))
    }

    pub async fn mark_rate_limited(
        &self,
        _connection_id: &str,
        _until: DateTime<Utc>,
        _reason: &str,
    ) -> Result<(), DbError> {
        Err(DbError::Unsupported("mark_rate_limited"))
    }

    pub async fn set_active(&self, _connection_id: &str, _active: bool) -> Result<(), DbError> {
        Err(DbError::Unsupported("set_active"))
    }

    pub async fn record_usage(&self, _entry: UsageEntry) -> Result<(), DbError> {
        Err(DbError::Unsupported("record_usage"))
    }

    pub async fn key_values(&self, namespace: &str) -> Result<Vec<(String, String)>, DbError> {
        let ns = namespace.to_owned();
        self.read(move |conn| {
            let mut stmt =
                conn.prepare("SELECT key, value FROM key_value WHERE namespace = ?1 ORDER BY key")?;
            Ok(stmt
                .query_map([ns], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    pub async fn ping(&self) -> Result<bool, DbError> {
        self.read(|c| Ok(c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))? == 1))
            .await
    }

    pub async fn data_version(&self) -> Result<i64, DbError> {
        self.read(|conn| Ok(conn.query_row("PRAGMA data_version", [], |r| r.get(0))?))
            .await
    }
}

#[cfg(test)]
mod tests;
