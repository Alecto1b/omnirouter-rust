use super::*;
use crate::accounts::invalid;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

impl Db {
    pub async fn combo_policy(&self, id: &str) -> Result<(bool, Option<Vec<String>>), DbError> {
        let id = id.to_owned();
        self.read(move |c| {
            let (scope, rules): (String, Option<String>) = c.query_row(
                "SELECT catalog_scope, allowed_combos FROM api_keys WHERE id=?1 AND is_active=1 AND is_banned=0 AND revoked_at IS NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let allowed = match rules.as_deref() {
                None | Some("null") => None,
                Some(raw) => Some(serde_json::from_str(raw).map_err(|_| invalid("api_keys", "invalid combo policy"))?),
            };
            Ok((matches!(scope.as_str(), "all" | "combos"), allowed))
        }).await
    }

    pub async fn model_aliases(&self) -> Result<Vec<(String, Value)>, DbError> {
        self.read(|c| {
            let mut query = c.prepare_cached(
                "SELECT key, value FROM key_value WHERE namespace='modelAliases'
                 UNION ALL
                 SELECT j.key, json_quote(j.value) FROM key_value k, json_each(k.value) j
                 WHERE k.namespace='settings' AND k.key='modelAliases' AND json_type(k.value)='object'
                 UNION ALL
                 SELECT j.value ->> 'pattern', j.value -> 'target' FROM key_value k, json_each(k.value) j
                 WHERE k.namespace='settings' AND k.key='wildcardAliases' AND json_type(k.value)='array'
                 AND j.type='object' AND json_type(j.value,'$.pattern')='text' AND json_type(j.value,'$.target')='text'",
            )?;
            let mut rows = query.query([])?;
            let mut aliases = Vec::new();
            while let Some(row) = rows.next()? {
                let raw: String = row.get(1)?;
                if let Ok(target) = serde_json::from_str(&raw) {
                    aliases.push((row.get(0)?, target));
                }
            }
            Ok(aliases)
        }).await
    }

    pub async fn active_antigravity_models(&self) -> Result<Vec<String>, DbError> {
        self.read(|c| {
            let mut query = c.prepare_cached(
                "SELECT CASE m.type WHEN 'text' THEN m.value ELSE m.value ->> 'id' END
                 FROM provider_connections p JOIN key_value k ON k.key=p.provider || ':' || p.id,
                 json_each(k.value) m WHERE p.provider IN ('antigravity','agy') AND p.is_active=1
                 AND k.namespace='syncedAvailableModels' AND (m.type='text' OR
                 (m.type='object' AND json_type(m.value,'$.id')='text'))",
            )?;
            Ok(query
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn routing_combos(&self) -> Result<Vec<(String, Value)>, DbError> {
        self.read(|c| {
            let mut query = c.prepare_cached(
                "SELECT name, data FROM combos ORDER BY sort_order,created_at,id",
            )?;
            let mut rows = query.query([])?;
            let mut combos = Vec::new();
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                if !safe_model(&name) {
                    continue;
                }
                let raw: String = row.get(1)?;
                let mut data: Value = serde_json::from_str(&raw)
                    .map_err(|_| invalid("combos", "invalid combo data"))?;
                if let Some(obj) = data.as_object_mut() {
                    if let Some(config) = obj.get_mut("config").and_then(Value::as_object_mut) {
                        config.retain(|field, _| {
                            matches!(
                                field.as_str(),
                                "stickyRoundRobinLimit" | "stickyWeightedLimit" | "compositeTiers"
                            )
                        });
                    }
                    obj.retain(|field, _| {
                        matches!(
                            field.as_str(),
                            "isActive"
                                | "isHidden"
                                | "enabled"
                                | "disabled"
                                | "strategy"
                                | "config"
                                | "models"
                                | "context_length"
                        )
                    });
                }
                combos.push((name, data));
            }
            Ok(combos)
        })
        .await
    }

    /// Node domain/fallbackPolicy.ts persists an explicit, per-model sorted chain;
    /// a missing chain is never permission to try a different provider.
    pub async fn fallback_chain(&self, model: &str) -> Result<Vec<ProviderKind>, DbError> {
        let model = model.to_owned();
        self.read(move |c| {
            let raw: Option<String> = c
                .query_row(
                    "SELECT chain FROM domain_fallback_chains WHERE model=?1",
                    [model],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(raw) = raw else { return Ok(vec![]) };
            let rows = serde_json::from_str::<Vec<Value>>(&raw)
                .map_err(|_| invalid("domain_fallback_chains", "invalid fallback chain"))?;
            let mut entries = Vec::new();
            for row in rows {
                let Some(provider) = row["provider"]
                    .as_str()
                    .and_then(|v| v.parse::<ProviderKind>().ok())
                else {
                    continue;
                };
                if row
                    .get("enabled")
                    .is_some_and(|v| v.as_bool() != Some(true))
                {
                    continue;
                }
                entries.push((row["priority"].as_i64().unwrap_or_default(), provider));
            }
            entries.sort_by_key(|x| x.0);
            Ok(entries.into_iter().map(|(_, k)| k).collect())
        })
        .await
    }
    /// Unknown-scope upstream throttles must survive a process restart and must
    /// not move traffic to a second key at the same service.
    pub async fn provider_cooldown(
        &self,
        kind: ProviderKind,
    ) -> Result<Option<(u16, DateTime<Utc>)>, DbError> {
        self.read(move |c| {
            let raw: Option<String> = c
                .prepare_cached(
                    "SELECT value FROM key_value WHERE namespace='rustProviderCooldown' AND key=?1",
                )?
                .query_row([kind.as_str()], |r| r.get(0))
                .optional()?;
            let Some(raw) = raw else { return Ok(None) };
            let v: Value = serde_json::from_str(&raw)
                .map_err(|_| invalid("key_value", "invalid provider cooldown"))?;
            let status = v["status"]
                .as_u64()
                .filter(|s| matches!(s, 402 | 429))
                .ok_or(invalid("key_value", "invalid cooldown status"))?
                as u16;
            let until = v["until"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .ok_or(invalid("key_value", "invalid cooldown time"))?
                .to_utc();
            Ok((until > Utc::now()).then_some((status, until)))
        })
        .await
    }
    pub async fn set_provider_cooldown(
        &self,
        kind: ProviderKind,
        id: &str,
        until: DateTime<Utc>,
        status: u16,
    ) -> Result<(), DbError> {
        if !matches!(status, 402 | 429) {
            return Err(invalid("key_value", "unsupported cooldown status"));
        }
        let id = id.to_owned();
        self.read(move|c|{
            let t=rusqlite::Transaction::new_unchecked(c,rusqlite::TransactionBehavior::Immediate)?;
            let iso=until.to_rfc3339_opts(chrono::SecondsFormat::Millis,true);
            t.execute("INSERT INTO key_value(namespace,key,value) VALUES('rustProviderCooldown',?1,?2)
                ON CONFLICT(namespace,key) DO UPDATE SET value=excluded.value WHERE julianday(json_extract(value,'$.until'))<julianday(?3)",
                params![kind.as_str(),json!({"until":iso,"status":status}).to_string(),iso])?;
            t.execute("UPDATE provider_connections SET rate_limited_until=?1,last_error_type=?2,updated_at=?3
                WHERE id=?4 AND provider=?5 AND is_active=1 AND (rate_limited_until IS NULL OR julianday(rate_limited_until)<julianday(?1))",
                params![iso,if status==402{"quota"}else{"rate_limit"},Utc::now().to_rfc3339(),id,kind.as_str()])?;
            t.commit()?;Ok(())
        }).await
    }
}
