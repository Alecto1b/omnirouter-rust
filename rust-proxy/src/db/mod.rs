#![expect(dead_code, reason = "scaffold stubs until db-crypto implements them")]

mod crypto;

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::types::{ProviderConnection, ProviderKind, RefreshedTokens, Secret};

pub use crypto::{CryptoError, FieldCipher};

#[derive(Debug, thiserror::Error)]
pub enum DbError {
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
    cipher: Option<Arc<FieldCipher>>,
}

impl Db {
    pub fn open(_path: &Path, _cipher: Option<FieldCipher>) -> Result<Self, DbError> {
        todo!("db-crypto: open WAL connection with busy_timeout=2000, small cache_size, mmap_size=0")
    }

    pub async fn active_connections(
        &self,
        _kind: ProviderKind,
    ) -> Result<Vec<ProviderConnection>, DbError> {
        todo!("db-crypto")
    }

    pub async fn find_api_key(&self, _raw_key: &Secret) -> Result<Option<ApiKeyRecord>, DbError> {
        todo!("db-crypto: match api_keys.key_hash = sha256(raw_key)")
    }

    pub async fn save_tokens(
        &self,
        _connection_id: &str,
        _tokens: &RefreshedTokens,
    ) -> Result<(), DbError> {
        todo!("db-crypto")
    }

    pub async fn mark_rate_limited(
        &self,
        _connection_id: &str,
        _until: DateTime<Utc>,
        _reason: &str,
    ) -> Result<(), DbError> {
        todo!("db-crypto")
    }

    pub async fn set_active(&self, _connection_id: &str, _active: bool) -> Result<(), DbError> {
        todo!("db-crypto")
    }

    pub async fn record_usage(&self, _entry: UsageEntry) -> Result<(), DbError> {
        todo!("db-crypto")
    }

    pub async fn key_values(&self, _namespace: &str) -> Result<Vec<(String, String)>, DbError> {
        todo!("db-crypto")
    }

    pub async fn data_version(&self) -> Result<i64, DbError> {
        todo!("db-crypto: PRAGMA data_version for cache invalidation")
    }
}
