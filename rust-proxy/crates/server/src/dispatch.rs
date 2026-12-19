use super::*;
use crate::{auth, catalog};
use omniroute_core::error::UpstreamError;
use omniroute_core::types::{ProviderConnection, ProviderExecutor, ProviderKind};
use omniroute_storage::KeyPolicy;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

const REFRESH_LEAD: Duration = Duration::from_secs(5 * 60);
const AUTH_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct Dispatch {
    refresh: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    rotation: AtomicU64,
}
impl Dispatch {
    fn refresh_lock(&self, id: &str) -> Result<Arc<AsyncMutex<()>>, AppError> {
        let mut entries = self.refresh.lock().map_err(|_| AppError::NotReady)?;
        entries.retain(|_, g| g.strong_count() != 0);
        if let Some(lock) = entries.get(id).and_then(Weak::upgrade) {
            return Ok(lock);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        entries.insert(id.into(), Arc::downgrade(&lock));
        Ok(lock)
    }
}

struct Route {
    kind: ProviderKind,
    upstream_model: String,
    connection_ids: Vec<String>,
}

async fn resolve(
    runtime: &Runtime,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
) -> Result<Route, AppError> {
    if let Some(k) = key {
        let (alias, canonical, raw) = match request.model.split_once('/') {
            Some((prefix, id)) => {
                let k = ProviderKind::from_model_prefix(prefix);
                let canonical = if prefix == "agy" {
                    prefix
                } else {
                    k.map_or(prefix, |x| x.as_str())
                };
                let alias = match canonical {
                    "kiro" => "kr",
                    "codex" => "cx",
                    x => x,
                };
                (
                    format!("{alias}/{id}"),
                    format!("{canonical}/{id}"),
                    id.to_owned(),
                )
            }
            None => (
                request.model.clone(),
                request.model.clone(),
                request.model.clone(),
            ),
        };
        if !catalog::matches_key(k, &alias, &canonical, &raw) {
            return Err(AppError::Forbidden);
        }
    }
    let mut matches = catalog::entries(runtime, key, false, Some(&request.model))
        .await?
        .into_iter()
        .filter(|e| {
            e.id == request.model || e.canonical == request.model || e.raw == request.model
        });
    let e = matches
        .next()
        .filter(|_| matches.next().is_none())
        .ok_or_else(|| AppError::ModelNotFound(request.model.clone()))?;
    let kind = e.kind.ok_or(AppError::NotReady)?;
    // A dynamic provider-node ID is not a grant to use some other account of its parent kind.
    if e.owner != kind.as_str() {
        return Err(AppError::NotReady);
    }
    if let Some((status, until)) = runtime.app.db.provider_cooldown(kind).await? {
        return Err(UpstreamError::Http {
            status,
            class: omniroute_core::error::UpstreamClass::from_status(status),
            message: "upstream cooling down".into(),
            retry_after: Some((until - chrono::Utc::now()).to_std().unwrap_or_default()),
        }
        .into());
    }
    let mut ids = e.connection_ids;
    ids.sort_by_key(|(_, p)| *p);
    let best = ids.first().ok_or(AppError::NoAvailableAccount(kind))?.1;
    if !e.fill_first {
        let group = ids.iter().take_while(|(_, p)| *p == best).count();
        let offset = (runtime.dispatch.rotation.fetch_add(1, Ordering::Relaxed) as usize) % group;
        ids[..group].rotate_left(offset);
    }
    Ok(Route {
        kind,
        upstream_model: e.raw,
        connection_ids: ids.into_iter().map(|(id, _)| id).collect(),
    })
}

fn until(after: Duration) -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    chrono::TimeDelta::from_std(after)
        .ok()
        .and_then(|d| now.checked_add_signed(d))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

enum Next {
    Done,
    /// Try another account; optionally park this one for a while.
    Failover(Option<(Duration, &'static str)>),
}
fn classify(result: &Result<ProviderResponse, AppError>) -> Next {
    let Err(AppError::Upstream(e)) = result else {
        return Next::Done;
    };
    match e {
        UpstreamError::Http {
            status: 402,
            retry_after,
            ..
        } => Next::Failover(Some((
            retry_after.unwrap_or(Duration::from_secs(3600)),
            "quota",
        ))),
        UpstreamError::Http {
            status: 429,
            retry_after,
            ..
        } => Next::Failover(Some((
            retry_after.unwrap_or(Duration::from_secs(60)),
            "rate_limit",
        ))),
        UpstreamError::Http {
            status: 401 | 403, ..
        }
        | UpstreamError::Refresh(_) => Next::Failover(Some((AUTH_FAILURE_COOLDOWN, "auth"))),
        UpstreamError::Http { status, .. } if *status >= 500 => Next::Failover(None),
        UpstreamError::Transport(_) => Next::Failover(None),
        _ => Next::Done,
    }
}
fn is_limit(result: &Result<ProviderResponse, AppError>) -> bool {
    matches!(
        result,
        Err(AppError::Upstream(UpstreamError::Http {
            status: 402 | 429,
            ..
        }))
    )
}

async fn across_accounts(
    runtime: &Runtime,
    headers: &HeaderMap,
    uri: &Uri,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
    route: Route,
) -> Result<ProviderResponse, AppError> {
    let mut last = Err(AppError::NoAvailableAccount(route.kind));
    let mut all_limited = true;
    let mut cooldown = None;
    for id in &route.connection_ids {
        let Some(connection) = runtime.app.db.connection(route.kind, id).await? else {
            continue;
        };
        let grant = Grant {
            connection,
            upstream_model: route.upstream_model.clone(),
        };
        let started = std::time::Instant::now();
        let result = attempt(runtime, headers, key, request, grant).await;
        let history = usage::Attempt {
            db: runtime.app.db.clone(),
            provider: route.kind,
            model: route.upstream_model.clone(),
            connection_id: id.clone(),
            api_key_id: key.map(|k| k.id.clone()),
            endpoint: uri.path().to_owned(),
            started,
        };
        let result = history.record(result).await;
        if let Err(AppError::Upstream(e)) = &result {
            tracing::warn!(provider = route.kind.as_str(), status = e.client_status().as_u16(), class = ?e.class(), elapsed_ms = started.elapsed().as_millis(), "upstream attempt failed");
        }
        let Next::Failover(park) = classify(&result) else {
            return result;
        };
        all_limited &= is_limit(&result);
        if let Some((after, reason)) = park {
            let after = after.max(Duration::from_secs(1));
            runtime
                .app
                .db
                .mark_rate_limited(id, until(after), reason)
                .await?;
            if is_limit(&result) {
                cooldown = Some((id.clone(), after));
            }
        }
        last = result;
    }
    if all_limited
        && is_limit(&last)
        && let Some((id, after)) = cooldown
        && let Err(AppError::Upstream(UpstreamError::Http { status, .. })) = &last
    {
        runtime
            .app
            .db
            .set_provider_cooldown(route.kind, &id, until(after), *status)
            .await?;
    }
    last
}

pub(super) async fn run(
    runtime: &Runtime,
    headers: &HeaderMap,
    uri: &Uri,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
) -> Result<ProviderResponse, AppError> {
    if let Some(a) = &runtime.admission {
        let grant = a.authorize(headers, uri, request).await?;
        return attempt(runtime, headers, key, request, grant).await;
    }
    let (base_kind, raw, result) = match resolve(runtime, key, request).await {
        Ok(route) => {
            let (k, raw) = (route.kind, route.upstream_model.clone());
            (
                k,
                raw,
                across_accounts(runtime, headers, uri, key, request, route).await,
            )
        }
        Err(
            e @ AppError::Upstream(UpstreamError::Http {
                status: 402 | 429, ..
            }),
        ) => {
            let Some((k, raw)) = omniroute_routing::split_model(&request.model) else {
                return Err(e);
            };
            (k, raw.to_owned(), Err(e))
        }
        Err(e) => return Err(e),
    };
    if !is_limit(&result) {
        return result;
    }
    // No retry after a returned Stream. One explicit cross-service fallback at most.
    // Only supported independent native services qualify; compatible URLs can alias
    // the very same quota authority and are deliberately not treated as independent.
    use omniroute_core::types::ProviderKind::OpenAiCompatible;
    if base_kind == OpenAiCompatible {
        return result;
    }
    let candidates = runtime.app.db.fallback_chain(&request.model).await?;
    for next in candidates {
        if next == base_kind
            || next == OpenAiCompatible
            || runtime.app.providers.get(next).is_none()
        {
            continue;
        }
        let fresh = auth::client(runtime, headers, "chat").await?;
        if fresh.as_ref().map(|p| &p.id) != key.map(|p| &p.id) {
            return Err(AppError::Unauthorized);
        }
        let mut alternate = request.clone();
        alternate.model = format!("{}/{raw}", next.as_str());
        let route = match resolve(runtime, fresh.as_ref(), &alternate).await {
            Ok(r) if r.kind == next => r,
            Err(
                AppError::Forbidden | AppError::ModelNotFound(_) | AppError::NoAvailableAccount(_),
            ) => continue,
            _ => return result,
        };
        return across_accounts(runtime, headers, uri, fresh.as_ref(), &alternate, route).await;
    }
    result
}

fn expiring(c: &ProviderConnection) -> bool {
    c.refresh_token.is_some()
        && c.expires_at.is_some_and(|at| {
            at - chrono::Utc::now() < chrono::TimeDelta::from_std(REFRESH_LEAD).unwrap_or_default()
        })
}

/// Single-flight refresh with compare-and-set: only the holder whose credentials
/// still match the stored row calls the issuer; everyone else reuses its result.
async fn refresh(
    runtime: &Runtime,
    executor: &Arc<dyn ProviderExecutor>,
    stale: &ProviderConnection,
) -> Result<ProviderConnection, AppError> {
    let kind = stale.provider;
    let lock = runtime.dispatch.refresh_lock(&stale.id)?;
    let _hold = lock.lock().await;
    let latest = runtime
        .app
        .db
        .connection(kind, &stale.id)
        .await?
        .ok_or(AppError::NoAvailableAccount(kind))?;
    if latest.access_token == stale.access_token && latest.refresh_token == stale.refresh_token {
        if !runtime.app.db.can_store_credentials() {
            return Err(AppError::NotReady);
        }
        let tokens = executor.refresh(&latest).await?;
        if !runtime.app.db.save_refreshed(&latest, &tokens).await? {
            tracing::warn!(
                provider = kind.as_str(),
                "refreshed token lost compare-and-set"
            );
        }
    }
    runtime
        .app
        .db
        .connection(kind, &stale.id)
        .await?
        .ok_or(AppError::NoAvailableAccount(kind))
}

async fn attempt(
    runtime: &Runtime,
    headers: &HeaderMap,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
    grant: Grant,
) -> Result<ProviderResponse, AppError> {
    let production = runtime.admission.is_none();
    let may_refresh = production && runtime.app.config.token_refresh;
    if grant.upstream_model.trim().is_empty() || !grant.connection.is_active {
        return Err(AppError::Unauthorized);
    }
    let kind = grant.connection.provider;
    let id = grant.connection.id.clone();
    let upstream = grant.upstream_model;
    let executor = runtime
        .app
        .providers
        .get(kind)
        .ok_or(AppError::NoAvailableAccount(kind))?;
    let connection = if may_refresh && expiring(&grant.connection) {
        refresh(runtime, executor, &grant.connection).await?
    } else {
        grant.connection
    };
    let result = executor.execute(&connection, &upstream, request).await;
    let unauthorized = matches!(&result, Err(UpstreamError::Http { status: 401, .. }));
    if !(may_refresh && connection.refresh_token.is_some() && unauthorized) {
        return Ok(result?);
    }
    let fresh = refresh(runtime, executor, &connection).await?;
    // Re-read authorisation. The retry remains pinned to the failed connection,
    // not a different user/lease that appeared while refresh ran.
    let fresh_key = auth::client(runtime, headers, "chat").await?;
    if fresh_key.as_ref().map(|p| &p.id) != key.map(|p| &p.id) {
        return Err(AppError::Unauthorized);
    }
    let eligible = catalog::entries(runtime, fresh_key.as_ref(), true, Some(&upstream))
        .await?
        .into_iter()
        .any(|e| {
            e.kind == Some(kind)
                && e.raw == upstream
                && e.connection_ids.iter().any(|(v, _)| v == &id)
        });
    if !eligible {
        return Err(AppError::Forbidden);
    }
    Ok(executor.execute(&fresh, &upstream, request).await?)
}
