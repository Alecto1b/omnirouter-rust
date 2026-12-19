use super::*;
use chrono::SecondsFormat;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value};

pub(super) fn invalid(table: &'static str, why: &'static str) -> DbError {
    DbError::InvalidRow {
        table,
        reason: why.into(),
    }
}
fn date(value: Option<String>) -> Result<Option<DateTime<Utc>>, DbError> {
    value
        .map(|s| {
            DateTime::parse_from_rfc3339(&s)
                .map(|d| d.to_utc())
                .map_err(|_| invalid("provider_connections", "invalid timestamp"))
        })
        .transpose()
}
fn decrypt(cipher: Option<&FieldCipher>, value: Option<String>) -> Result<Option<Secret>, DbError> {
    value
        .filter(|s| !s.is_empty())
        .map(|s| match cipher {
            Some(c) => Ok(Secret::new(c.decrypt(&s)?)),
            None if looks_encrypted(&s) => Err(CryptoError::Decrypt.into()),
            None => Ok(Secret::new(s)),
        })
        .transpose()
}
pub struct Recovery {
    id: String,
    status: Option<String>,
    error_at: Option<String>,
    until: Option<String>,
    updated: Option<String>,
}

impl Db {
    pub async fn dispatch_connection(
        &self,
        kind: ProviderKind,
        id: &str,
    ) -> Result<Option<(ProviderConnection, Option<Recovery>)>, DbError> {
        Ok(self
            .load_connections(kind, Some(id.to_owned()))
            .await?
            .pop())
    }

    pub async fn recover(&self, state: Recovery) -> Result<bool, DbError> {
        self.read(move |c| {
            Ok(c.execute("UPDATE provider_connections SET test_status='active',last_error=NULL,last_error_at=NULL,
                last_error_source=NULL,last_error_type=NULL,error_code=NULL,rate_limited_until=NULL,backoff_level=0,updated_at=?1
                WHERE id=?2 AND is_active=1 AND test_status IS ?3 AND last_error_at IS ?4 AND rate_limited_until IS ?5 AND updated_at IS ?6",
                params![Utc::now().to_rfc3339(),state.id,state.status,state.error_at,state.until,state.updated])? == 1)
        }).await
    }

    /// Read a single provider's currently eligible native accounts. Bad cooldowns are
    /// never treated as expired. No cross-provider credentials or suspended accounts.
    pub async fn active_connections(
        &self,
        kind: ProviderKind,
    ) -> Result<Vec<ProviderConnection>, DbError> {
        Ok(self
            .load_connections(kind, None)
            .await?
            .into_iter()
            .map(|(c, _)| c)
            .collect())
    }
    pub async fn connection(
        &self,
        kind: ProviderKind,
        id: &str,
    ) -> Result<Option<ProviderConnection>, DbError> {
        Ok(self.dispatch_connection(kind, id).await?.map(|(c, _)| c))
    }
    async fn load_connections(
        &self,
        kind: ProviderKind,
        id: Option<String>,
    ) -> Result<Vec<(ProviderConnection, Option<Recovery>)>, DbError> {
        let cipher = self.cipher.clone();
        self.read(move |c|{
            let mut q=c.prepare_cached("SELECT id,auth_type,priority,access_token,refresh_token,expires_at,
                project_id,provider_specific_data,rate_limited_until,backoff_level,last_used_at,api_key,
                test_status,last_error_at,updated_at,(COALESCE(test_status,'') NOT IN ('','active') OR rate_limited_until IS NOT NULL
                OR last_error IS NOT NULL OR last_error_source IS NOT NULL OR last_error_type IS NOT NULL OR error_code IS NOT NULL)
                FROM provider_connections WHERE provider=?1 AND is_active=1 AND (?2 IS NULL OR id=?2)
                AND lower(trim(COALESCE(test_status,''))) NOT IN ('banned','expired','credits_exhausted')
                AND (provider<>'groq' OR (auth_type='apikey' AND api_key IS NOT NULL AND length(api_key)>0))
                AND (rate_limited_until IS NULL OR julianday(rate_limited_until)<=julianday('now'))
                ORDER BY COALESCE(priority,0) ASC, last_used_at ASC, id ASC")?;
            let mut rows=q.query(params![kind.as_str(),id])?;let mut result=Vec::new();
            while let Some(r)=rows.next()? {
                let raw:String=r.get::<_,Option<String>>(7)?.unwrap_or_else(||"{}".into());
                let map:Map<String,Value>=serde_json::from_str(&raw).map_err(|_|invalid("provider_connections","invalid provider data"))?;
                let data=if let Some(cf)=cipher.as_deref(){cf.decrypt_provider_specific_data(&map)?}
                    else if raw.contains("enc:v1:"){return Err(CryptoError::Decrypt.into())}else{map};
                let auth_type:Option<String>=r.get(1)?;
                let token=match auth_type.as_deref(){
                    Some("apikey") | Some("api_key") => r.get::<_,Option<String>>(11)?,
                    _=>r.get(3)?,
                };
                let recovery = if r.get::<_,bool>(15)? {Some(Recovery {id:r.get(0)?,status:r.get(12)?,error_at:r.get(13)?,until:r.get(8)?,updated:r.get(14)?})} else {None};
                result.push((ProviderConnection{id:r.get(0)?,provider:kind,auth_type,name:None,priority:r.get::<_,Option<i64>>(2)?.unwrap_or_default(),is_active:true,
                    access_token:decrypt(cipher.as_deref(),token)?,refresh_token:if kind==ProviderKind::Groq{None}else{decrypt(cipher.as_deref(),r.get(4)?)?},expires_at:date(r.get(5)?)?,
                    project_id:r.get(6)?,provider_specific_data:data,rate_limited_until:date(r.get(8)?)?,backoff_level:r.get::<_,Option<i64>>(9)?.unwrap_or_default(),
                    last_used_at:date(r.get(10)?)?}, recovery));
            } Ok(result)
        }).await
    }

    /// CAS against the refresh and access credentials that actually received the 401.
    /// If another process refreshed or disabled the row, never replace its credentials.
    /// Never downgrade to plaintext; preserve rotated tokens, project ID and opaque data.
    pub async fn save_refreshed(
        &self,
        previous: &ProviderConnection,
        tokens: &RefreshedTokens,
    ) -> Result<bool, DbError> {
        let Some(cipher) = self.cipher.clone() else {
            return Err(DbError::Unsupported(
                "encrypted credential persistence requires storage key",
            ));
        };
        if tokens.access_token.expose().is_empty()
            || tokens
                .refresh_token
                .as_ref()
                .is_some_and(|x| x.expose().is_empty())
        {
            return Err(invalid("provider_connections", "empty rotated token"));
        }
        let old = previous.clone();
        let tokens = tokens.clone();
        self.read(move |c|{
            let t=Transaction::new_unchecked(c,TransactionBehavior::Immediate)?;
            let current=t.query_row("SELECT access_token,refresh_token,provider_specific_data FROM provider_connections WHERE id=?1 AND provider=?2 AND is_active=1",
                params![old.id,old.provider.as_str()],|r| Ok((r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?))).optional()?;
            let Some((a,b,psd))=current else{return Ok(false)};
            if decrypt(Some(&cipher),a)?!=old.access_token || decrypt(Some(&cipher),b)?!=old.refresh_token {return Ok(false)}
            let next_psd=if let Some(patch)=tokens.provider_specific_data {
                let mut map=serde_json::from_str::<Map<String,Value>>(psd.as_deref().unwrap_or("{}")).map_err(|_|invalid("provider_connections","invalid provider data"))?;
                map.extend(cipher.encrypt_provider_specific_data(&patch)?);
                Some(Value::Object(map).to_string())
            }else{None};
            let expiry=tokens.expires_at.map(|x|x.to_rfc3339_opts(SecondsFormat::Millis,true));
            let updated=t.execute("UPDATE provider_connections SET access_token=?1,refresh_token=COALESCE(?2,refresh_token),
                expires_at=COALESCE(?3,expires_at),token_expires_at=COALESCE(?3,token_expires_at),provider_specific_data=COALESCE(?4,provider_specific_data),
                updated_at=?5 WHERE id=?6 AND provider=?7 AND is_active=1",params![cipher.encrypt(tokens.access_token.expose())?,
                    tokens.refresh_token.map(|x|cipher.encrypt(x.expose())).transpose()?,expiry,next_psd,Utc::now().to_rfc3339(),old.id,old.provider.as_str()])?;
            t.commit()?;Ok(updated==1)
        }).await
    }
    pub async fn mark_rate_limited(
        &self,
        id: &str,
        until: DateTime<Utc>,
        reason: &str,
    ) -> Result<(), DbError> {
        let id = id.to_owned();
        let standard = match reason {
            "quota" => "quota",
            "rate_limit" => "rate_limit",
            _ => "upstream_limit",
        };
        self.read(move |c|{c.execute("UPDATE provider_connections SET rate_limited_until=?1, last_error_type=?2, updated_at=?3
            WHERE id=?4 AND is_active=1 AND (rate_limited_until IS NULL OR julianday(rate_limited_until)<julianday(?1))",
            params![until.to_rfc3339_opts(SecondsFormat::Millis,true),standard,Utc::now().to_rfc3339(),id])?;Ok(())}).await
    }
    pub async fn set_active(&self, id: &str, active: bool) -> Result<(), DbError> {
        let id = id.to_owned();
        self.read(move |c| {
            let count = c.execute(
                "UPDATE provider_connections SET is_active=?1,updated_at=?2 WHERE id=?3",
                params![active, Utc::now().to_rfc3339(), id],
            )?;
            if count != 1 {
                return Err(invalid("provider_connections", "missing connection"));
            }
            Ok(())
        })
        .await
    }
    pub async fn record_usage(&self, entry: UsageEntry) -> Result<(), DbError> {
        self.read(move |conn| {
            let has_endpoint = conn
                .prepare_cached("SELECT * FROM usage_history LIMIT 0")?
                .column_index("endpoint")
                .is_ok();
            let columns = "provider,model,connection_id,api_key_id,api_key_name,tokens_input,
                tokens_output,tokens_cache_read,tokens_reasoning,status,success,latency_ms,
                ttft_ms,error_code,timestamp";
            let (endpoint, param) = if has_endpoint {
                (",endpoint", ",?16")
            } else {
                ("", "")
            };
            let sql = format!(
                "INSERT INTO usage_history ({columns}{endpoint})
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15{param})"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let counter =
                |n: u64| i64::try_from(n).map_err(|_| invalid("usage_history", "counter overflow"));
            let values = params![
                entry.provider.as_str(),
                entry.model,
                entry.connection_id,
                entry.api_key_id,
                entry.api_key_name,
                counter(entry.tokens_input)?,
                counter(entry.tokens_output)?,
                counter(entry.tokens_cache_read)?,
                counter(entry.tokens_reasoning)?,
                entry.status.to_string(),
                entry.success,
                counter(entry.latency_ms)?,
                counter(entry.ttft_ms)?,
                entry.error_code,
                entry.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true),
                entry.endpoint,
            ];
            let count = stmt.parameter_count();
            stmt.execute(&values[..count])?;
            Ok(())
        })
        .await
    }
}
