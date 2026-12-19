use super::*;
use crate::accounts::invalid;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct KeyPolicy {
    pub id: String,
    pub scopes: Vec<String>,
    pub models: Vec<String>,
    pub blocked: Vec<String>,
    pub endpoints: Vec<String>,
    pub connections: Vec<String>,
    pub restricted: bool,
    pub catalog_models: bool,
    pub unsupported: bool,
}
/// Metadata projection; credentials and contact details are never loaded by catalog reads.
#[derive(Debug, Clone)]
pub struct RouteAccount {
    pub id: String,
    pub provider: String,
    pub prefix: Option<String>,
    pub kind: Option<ProviderKind>,
    pub priority: i64,
    pub oauth: bool,
    pub exclusions: Vec<String>,
    pub ready: bool,
    pub quota_until: Option<DateTime<Utc>>,
}
fn string_list(raw: Option<String>, table: &'static str) -> Result<Vec<String>, DbError> {
    match raw.as_deref() {
        None | Some("") | Some("null") => Ok(Vec::new()),
        Some(s) => serde_json::from_str(s).map_err(|_| invalid(table, "invalid policy list")),
    }
}
impl Db {
    pub async fn feature_flag(&self, key: &'static str) -> Result<Option<String>, DbError> {
        self.read(move |c| {
            Ok(c.prepare_cached(
                "SELECT value FROM key_value WHERE namespace='feature_flags' AND key=?1",
            )?
            .query_row([key], |r| r.get(0))
            .optional()?)
        })
        .await
    }
    /// Proxy/redaction/injection settings belong to the Node enforcement pipeline
    /// until this binary can apply them. Inspect predicates only, not secret values.
    pub async fn needs_node_policy(&self) -> Result<bool, DbError> {
        self.read(|c| Ok(c.prepare_cached("SELECT EXISTS(SELECT 1 FROM key_value WHERE
             (namespace='feature_flags' AND ((key IN ('PII_REDACTION_ENABLED','PII_RESPONSE_SANITIZATION') AND lower(value) NOT IN ('false','0','off','no','')) OR
             (key='INJECTION_GUARD_MODE' AND lower(value) NOT IN ('off','')))) OR
             (namespace IN ('proxyConfig','guardrails','guardrailPolicies') AND value NOT IN ('null','false','[]','{}','')))")?.query_row([],|r|r.get(0))?)).await
    }
    pub async fn known_key(&self, raw: &Secret) -> Result<bool, DbError> {
        let hash = hex::encode(Sha256::digest(raw.expose().as_bytes()));
        self.read(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM api_keys WHERE key_hash=?1)",
                [hash],
                |r| r.get(0),
            )?)
        })
        .await
    }
    /// The identity gate is intentionally separate. On a partial migration or unavailable
    /// accounting backend the caller gets 503, never an unrestricted key.
    pub async fn policy(&self, id: &str) -> Result<KeyPolicy, DbError> {
        let id = id.to_owned();
        self.read(move|c|{
            let mut q=c.prepare_cached("SELECT scopes,allowed_models,blocked_models,allowed_endpoints,allowed_connections,model_access_mode,catalog_scope,
                    ((access_schedule IS NOT NULL AND access_schedule NOT IN ('','null','{}')) OR
                    COALESCE(rate_limits,'[]') NOT IN ('','[]','null') OR COALESCE(ip_allowlist,'[]') NOT IN ('','[]','null') OR
                    COALESCE(allowed_quotas,'[]') NOT IN ('','[]','null') OR
                    COALESCE(max_requests_per_day,0)<>0 OR COALESCE(max_requests_per_minute,0)<>0 OR COALESCE(max_sessions,0)<>0 OR
                    COALESCE(throttle_delay_ms,0)<>0 OR COALESCE(usage_limit_enabled,0)<>0 OR COALESCE(disable_non_public_models,0)<>0 OR
                    COALESCE(proxy_id,'')<>'' OR COALESCE(chaos_mode_enabled,0)<>0)
                FROM api_keys WHERE id=?1 AND is_active=1 AND is_banned=0 AND revoked_at IS NULL AND
                (expires_at IS NULL OR julianday(expires_at)>julianday('now'))")?;
            let mut rows=q.query([&id])?;let row=rows.next()?.ok_or(invalid("api_keys","identity unavailable"))?;
            let scopes=string_list(row.get(0)?,"api_keys")?;
            let mode:String=row.get(5)?;let catalog:String=row.get(6)?;
            let unsupported:bool=row.get(7)?;
            let unsupported=unsupported || !matches!(mode.as_str(),"all"|"restricted") || !matches!(catalog.as_str(),"all"|"models"|"combos")
                || scopes.iter().any(|s|!matches!(s.as_str(),"manage"|"admin"|"self:usage"));
            Ok(KeyPolicy {id,scopes,models:string_list(row.get(1)?,"api_keys")?,blocked:string_list(row.get(2)?,"api_keys")?,
                endpoints:string_list(row.get(3)?,"api_keys")?,connections:string_list(row.get(4)?,"api_keys")?,
                restricted:mode=="restricted",catalog_models:catalog!="combos",unsupported})
        }).await
    }
    pub async fn metered_policy(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.read(move |c| {
            Ok(c.prepare_cached(
                "SELECT
            EXISTS(SELECT 1 FROM domain_budgets WHERE api_key_id=?1) OR
            EXISTS(SELECT 1 FROM api_key_token_limits WHERE api_key_id=?1 AND enabled=1) OR
            EXISTS(SELECT 1 FROM api_key_quota_limits WHERE api_key_id=?1) OR
            EXISTS(SELECT 1 FROM quota_allocations WHERE api_key_id=?1)",
            )?
            .query_row([id], |r| r.get(0))?)
        })
        .await
    }
    pub async fn setup_complete(&self) -> Result<bool, DbError> {
        self.read(|c|{
            let value:Option<String>=c.query_row("SELECT value FROM key_value WHERE namespace='settings' AND key='setupComplete'",[],|r|r.get(0)).optional()?;
            match value {None=>Ok(false),Some(v)=>serde_json::from_str::<bool>(&v).map_err(|_|invalid("key_value","invalid setupComplete"))}
        }).await
    }
    /// Public settings only. Never select an entire settings namespace: it can contain secrets.
    pub async fn catalog_settings(&self) -> Result<BTreeMap<String, Value>, DbError> {
        self.read(|c|{
            let mut s=c.prepare_cached("SELECT key,value FROM key_value WHERE namespace='settings' AND key IN (
                'blockedProviders','hidePaidModels','modelVisibilityAllowlist','modelVisibilityDenylist',
                'modelsCatalogPrefixMode','fallbackStrategy','providerStrategies','stickyRoundRobinLimit',
                'comboStickyRoundRobinLimit','comboDefaults',
                'sessionAffinityTtlMs','codexSessionAffinityTtlMs','resilienceSettings','modelLockout')")?;
            let mut out=BTreeMap::new();let mut rows=s.query([])?;
            while let Some(r)=rows.next()?{let v:String=r.get(1)?;out.insert(r.get(0)?,serde_json::from_str(&v).map_err(|_|invalid("settings","invalid catalog setting"))?);}Ok(out)
        }).await
    }
    pub async fn route_accounts(
        &self,
        requested: Option<&str>,
    ) -> Result<Vec<RouteAccount>, DbError> {
        let path = |kind| {
            requested
                .and_then(|s| QuotaScope::for_model(kind, s))
                .map(QuotaScope::path)
        };
        let codex = path(ProviderKind::Codex);
        let agy = path(ProviderKind::Antigravity);
        self.read(move |c|{
            let mut q=c.prepare_cached("SELECT p.id,p.provider,n.prefix,n.type,COALESCE(p.priority,0),
                COALESCE(json_extract(p.provider_specific_data,'$.excludedModels'),json_extract(p.provider_specific_data,'$.excluded_models')),
                (p.rate_limited_until IS NULL OR COALESCE(julianday(p.rate_limited_until)<=julianday('now'),0))
                AND lower(trim(COALESCE(p.test_status,''))) NOT IN ('banned','expired','credits_exhausted')
                AND COALESCE(p.max_concurrent,0)=0 AND COALESCE(p.per_key_proxy_enabled,0)=0
                AND COALESCE(p.rate_limit_protection,0)=0 AND COALESCE(p.quota_window_thresholds_json,'{}') IN ('{}','null','')
                AND COALESCE(p.rate_limit_overrides_json,'{}') IN ('{}','null','')
                AND NOT EXISTS(SELECT 1 FROM api_keys k, json_each(k.allowed_connections) lease WHERE k.is_active=1 AND k.revoked_at IS NULL AND lease.value=p.id AND EXISTS(SELECT 1 FROM json_each(k.scopes) WHERE value='lease:exclusive'))
                AND NOT EXISTS(SELECT 1 FROM quota_pool_connections WHERE connection_id=p.id)
                AND NOT EXISTS(SELECT 1 FROM provider_quota_state WHERE connection_id=p.id AND token_limit>0),
                COALESCE(p.auth_type='oauth',0),
                CAST(CASE p.provider
                    WHEN 'codex' THEN json_extract(p.provider_specific_data,?1)
                    WHEN 'antigravity' THEN json_extract(p.provider_specific_data,?2)
                END AS TEXT)
                FROM provider_connections p LEFT JOIN provider_nodes n ON n.id=p.provider WHERE p.is_active=1 AND
                (p.provider<>'groq' OR (p.auth_type='apikey' AND p.api_key IS NOT NULL AND length(p.api_key)>0)) ORDER BY p.priority,p.updated_at DESC,p.id")?;
            let mut rows=q.query(params![codex,agy])?;let mut out=Vec::new();
            while let Some(r)=rows.next()?{
                let provider:String=r.get(1)?;let parent:Option<String>=r.get(3)?;let kind=provider.parse().ok().or_else(||parent.as_deref().and_then(|x|x.parse().ok()));
                let raw:Option<String>=r.get(5)?;
                let exclusions=match raw.as_deref(){None=>vec![],Some(s) if s.starts_with('[')=>string_list(raw,"provider_connections")?,
                    Some(s)=>s.split(',').map(|x|x.trim().to_owned()).filter(|x|!x.is_empty()).collect()};
                out.push(RouteAccount{id:r.get(0)?,provider,prefix:r.get(2)?,kind,priority:r.get(4)?,exclusions,ready:r.get(6)?,oauth:r.get(7)?, quota_until: quota_scope::parse_until(r.get(8)?)});
            }Ok(out)
        }).await
    }
    pub async fn provider_metadata(&self) -> Result<Vec<Value>, DbError> {
        self.read(|c|{
            // Names/display names can hold e-mail and json_extra can hold credentials.
            let mut q=c.prepare("SELECT id,provider,priority,is_active FROM provider_connections ORDER BY priority,id")?;
            let out=q.query_map([],|r|{
                let id:String=r.get(0)?;let provider:String=r.get(1)?;let mut v=json!({"priority":r.get::<_,Option<i64>>(2)?.unwrap_or(0),"isActive":r.get::<_,bool>(3)?});
                if safe_identifier(&id){v["id"]=id.into();}
                if safe_identifier(&provider){v["provider"]=provider.into();}Ok(v)
            })?.collect::<Result<Vec<_>,_>>()?;Ok(out)
        }).await
    }
    pub async fn combos(&self, limit: i64, offset: i64) -> Result<(Vec<Value>, i64), DbError> {
        self.read(move|c|{
            let total=c.query_row("SELECT count(*) FROM combos",[],|r|r.get(0))?;
            let mut q=c.prepare("SELECT id,name,data FROM combos ORDER BY sort_order,created_at,id LIMIT ?1 OFFSET ?2")?;
            let mut rows=q.query(params![limit,offset])?;let mut out=vec![];
            while let Some(r)=rows.next()?{
                let s:String=r.get(2)?;let value:Value=serde_json::from_str(&s).map_err(|_|invalid("combos","invalid combo data"))?;
                let mut v=json!({});if let Some(n)=value["context_length"].as_u64().filter(|n|*n>0){v["context_length"]=n.into();v["computed_context_length"]=n.into();}for (i,k) in [(0,"id"),(1,"name")]{let t:String=r.get(i)?;if safe_identifier(&t){v[k]=t.into()}}
                if let Some(models)=value.get("models").and_then(Value::as_array){v["models"]=Value::Array(models.iter().filter_map(|x|{
                    if let Some(s)=x.as_str(){return safe_model(s).then(||Value::String(s.into()))}
                    let s=x.get("model")?.as_str()?;safe_model(s).then(||json!({"model":s}))
                }).collect())}
                out.push(v)
            }Ok((out,total))
        }).await
    }
}
pub fn safe_model(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:[]".contains(&b))
        && !s.starts_with("sk-")
        && !s.starts_with("eyJ")
}
fn safe_identifier(s: &str) -> bool {
    safe_model(s) && !s.contains('/')
}
