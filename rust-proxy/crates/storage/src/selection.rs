use super::{Db, DbError, ProviderKind, accounts::invalid};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

#[derive(Clone)]
pub enum Selection {
    Affinity { key: String, ttl_ms: i64 },
    RoundRobin(i64),
    LeastUsed,
    ExpiryFirst,
    PowerOfTwo,
}

struct Candidate {
    id: String,
    priority: i64,
    used: Option<i64>,
    count: i64,
    backoff: i64,
    errors: i64,
}

impl Candidate {
    fn priority(&self) -> i64 {
        if self.priority == 0 {
            999
        } else {
            self.priority
        }
    }
}

fn candidates(conn: &Connection, kind: ProviderKind, ids: &str) -> Result<Vec<Candidate>, DbError> {
    let mut query = conn.prepare_cached(
        "SELECT p.id,COALESCE(p.priority,0),
            CAST(round((julianday(p.last_used_at)-2440587.5)*86400000) AS INTEGER),
            COALESCE(p.consecutive_use_count,0),COALESCE(p.backoff_level,0),
            CASE WHEN length(p.last_error)>0 THEN 6 ELSE 0 END +
            CASE WHEN lower(p.last_error_type) IN ('rate_limited','quota_exhausted','quota') OR p.error_code='429' THEN 24
                 WHEN p.error_code IN ('401','403') OR lower(p.last_error_source)='oauth' THEN 18
                 WHEN cast(p.error_code AS INTEGER)>=500 THEN 10 ELSE 0 END
         FROM json_each(?1) AS a JOIN provider_connections p ON p.id=a.value
         WHERE p.provider=?2 AND p.is_active=1
            AND lower(trim(COALESCE(p.test_status,''))) NOT IN ('banned','expired','credits_exhausted')
            AND (p.rate_limited_until IS NULL OR julianday(p.rate_limited_until)<=julianday('now'))
         ORDER BY a.key",
    )?;
    let rows = query.query_map(params![ids, kind.as_str()], |r| {
        Ok(Candidate {
            id: r.get(0)?,
            priority: r.get(1)?,
            used: r.get(2)?,
            count: r.get(3)?,
            backoff: r.get(4)?,
            errors: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn pin(conn: &Connection, key: &str, now: DateTime<Utc>) -> Result<Option<Value>, DbError> {
    let raw: Option<String> = conn
        .prepare_cached(
            "SELECT value FROM key_value WHERE namespace='session_account_affinity' AND key=?1",
        )?
        .query_row([key], |r| r.get(0))
        .optional()?;
    Ok(raw
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| {
            v["expiresAt"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                .is_some_and(|expires| expires > now)
        }))
}

impl Selection {
    fn pick<'a>(
        &self,
        conn: &Connection,
        pool: &'a [Candidate],
        fallback: bool,
        now: DateTime<Utc>,
    ) -> Result<(&'a Candidate, i64), DbError> {
        let first = pool
            .first()
            .ok_or_else(|| invalid("provider_connections", "empty pool"))?;
        match self {
            Self::Affinity { key, ttl_ms } => {
                let existing = pin(conn, key, now)?;
                let pinned = existing
                    .as_ref()
                    .and_then(|v| pool.iter().find(|c| v["connectionId"] == c.id));
                let oldest = || {
                    pool.iter()
                        .min_by_key(|c| {
                            (
                                c.used,
                                if c.used.is_some() { c.count } else { 0 },
                                c.priority(),
                            )
                        })
                        .unwrap_or(first)
                };
                let selected = pinned.unwrap_or_else(oldest);
                let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
                let created = pinned
                    .and(existing.as_ref())
                    .and_then(|v| v["createdAt"].as_str())
                    .unwrap_or(&timestamp);
                let expires = TimeDelta::try_milliseconds(*ttl_ms)
                    .and_then(|ttl| now.checked_add_signed(ttl))
                    .ok_or_else(|| invalid("settings", "invalid affinity TTL"))?;
                let value = json!({
                    "connectionId":selected.id, "createdAt":created, "lastUsedAt":timestamp,
                    "expiresAt":expires.to_rfc3339_opts(SecondsFormat::Millis,true)
                });
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('session_account_affinity',?1,?2)"
                )?.execute(params![key,value.to_string()])?;
                Ok((selected, pinned.map_or(1, |c| c.count.saturating_add(1))))
            }
            Self::RoundRobin(limit) if !fallback => {
                let recent = pool
                    .iter()
                    .min_by_key(|c| std::cmp::Reverse(c.used))
                    .unwrap_or(first);
                if recent.used.is_some() && recent.count < *limit {
                    return Ok((recent, recent.count.saturating_add(1)));
                }
                Ok((least_used(pool, first), 1))
            }
            Self::PowerOfTwo => {
                let chosen = pool
                    .iter()
                    .take(2)
                    .min_by_key(|c| {
                        let recency = match c.used.map(|t| now.timestamp_millis().saturating_sub(t))
                        {
                            Some(..15000) => 3,
                            Some(..60000) => 2,
                            Some(..300000) => 1,
                            _ => 0,
                        };
                        let score = c.errors
                            + 8 * c.backoff.clamp(0, 5)
                            + 2 * c.count.clamp(0, 6)
                            + recency
                            + c.priority.clamp(0, 7)
                            - 1;
                        (score, c.priority(), &c.id)
                    })
                    .unwrap_or(first);
                Ok((chosen, chosen.count))
            }
            Self::ExpiryFirst => Ok((first, 1)),
            Self::LeastUsed | Self::RoundRobin(_) => Ok((least_used(pool, first), 1)),
        }
    }
}

fn least_used<'a>(pool: &'a [Candidate], first: &'a Candidate) -> &'a Candidate {
    pool.iter()
        .min_by_key(|c| {
            (
                c.backoff,
                c.used,
                if c.used.is_none() { c.priority() } else { 0 },
            )
        })
        .unwrap_or(first)
}

impl Db {
    pub async fn select_account(
        &self,
        kind: ProviderKind,
        ids: &[String],
        selection: &Selection,
        fallback: bool,
    ) -> Result<Option<String>, DbError> {
        let ids = serde_json::to_string(ids)
            .map_err(|_| invalid("provider_connections", "invalid ids"))?;
        let selection = selection.clone();
        self.read(move |conn| {
            let readonly = matches!(selection, Selection::PowerOfTwo);
            let tx = Transaction::new_unchecked(conn, if readonly {TransactionBehavior::Deferred} else {TransactionBehavior::Immediate})?;
            let pool = candidates(&tx, kind, &ids)?;
            if pool.is_empty() {
                return Ok(None);
            }
            let now = Utc::now();
            let (account, count) = selection.pick(&tx, &pool, fallback, now)?;
            if readonly {
                return Ok(Some(account.id.clone()));
            }
            tx.prepare_cached(
                "UPDATE provider_connections SET last_used_at=?1, updated_at=?1, consecutive_use_count=?2 WHERE id=?3"
            )?.execute(params![now.to_rfc3339_opts(SecondsFormat::Millis,true),count,account.id])?;
            tx.commit()?;
            Ok(Some(account.id.clone()))
        }).await
    }

    pub async fn evict_affinity(&self, key: &str, id: &str) -> Result<(), DbError> {
        let (key, id) = (key.to_owned(), id.to_owned());
        self.read(move |conn| {
            conn.prepare_cached(
                "DELETE FROM key_value WHERE namespace='session_account_affinity' AND key=?1
                    AND CASE WHEN json_valid(value) THEN json_extract(value,'$.connectionId')=?2 ELSE 0 END"
            )?.execute(params![key,id])?;
            Ok(())
        }).await
    }
}
