use super::*;
use crate::{auth, catalog};
use omniroute_core::error::UpstreamError;
use omniroute_storage::KeyPolicy;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::Mutex as AsyncMutex;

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
async fn resolve(
    runtime: &Runtime,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
) -> Result<Grant, AppError> {
    if let Some(k) = key {
        let (alias, canonical, raw) = match request.model.split_once('/') {
            Some((prefix, id)) => {
                let k = omniroute_core::types::ProviderKind::from_model_prefix(prefix);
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
    let mut matches = catalog::entries(runtime, key, false, true)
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
    let best = e
        .connection_ids
        .iter()
        .map(|(_, p)| *p)
        .min()
        .ok_or(AppError::NoAvailableAccount(kind))?;
    let group: Vec<_> = e
        .connection_ids
        .iter()
        .filter(|(_, p)| *p == best)
        .collect();
    let index = (runtime.dispatch.rotation.fetch_add(1, Ordering::Relaxed) as usize) % group.len();
    let connection = runtime
        .app
        .db
        .connection(kind, &group[index].0)
        .await?
        .ok_or(AppError::NoAvailableAccount(kind))?;
    Ok(Grant {
        connection,
        upstream_model: e.raw,
    })
}
fn is_401(result: &Result<ProviderResponse, UpstreamError>) -> bool {
    matches!(result, Err(UpstreamError::Http { status: 401, .. }))
}
pub(super) async fn run(
    runtime: &Runtime,
    headers: &HeaderMap,
    uri: &Uri,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
) -> Result<ProviderResponse, AppError> {
    let production = runtime.admission.is_none();
    let found = if let Some(a) = &runtime.admission {
        a.authorize(headers, uri, request).await
    } else {
        resolve(runtime, key, request).await
    };
    let (base_kind, raw, result) = match found {
        Ok(g) => {
            let k = g.connection.provider;
            let raw = g.upstream_model.clone();
            (k, raw, attempt(runtime, headers, key, request, g).await)
        }
        Err(
            e @ AppError::Upstream(UpstreamError::Http {
                status: 402 | 429, ..
            }),
        ) if production => {
            let Some((k, raw)) = omniroute_routing::split_model(&request.model) else {
                return Err(e);
            };
            (k, raw.to_owned(), Err(e))
        }
        Err(e) => return Err(e),
    };
    if !production
        || !matches!(
            &result,
            Err(AppError::Upstream(UpstreamError::Http {
                status: 402 | 429,
                ..
            }))
        )
    {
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
        let grant = match resolve(runtime, fresh.as_ref(), &alternate).await {
            Ok(g) if g.connection.provider == next => g,
            Err(
                AppError::Forbidden | AppError::ModelNotFound(_) | AppError::NoAvailableAccount(_),
            ) => continue,
            _ => return result,
        };
        return attempt(runtime, headers, fresh.as_ref(), &alternate, grant).await;
    }
    result
}
async fn attempt(
    runtime: &Runtime,
    headers: &HeaderMap,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
    grant: Grant,
) -> Result<ProviderResponse, AppError> {
    let production = runtime.admission.is_none();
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
    let mut result = executor
        .execute(&grant.connection, &upstream, request)
        .await;
    if production && grant.connection.refresh_token.is_some() && is_401(&result) {
        let lock = runtime.dispatch.refresh_lock(&id)?;
        {
            let _hold = lock.lock().await;
            let latest = runtime
                .app
                .db
                .connection(kind, &id)
                .await?
                .ok_or(AppError::NoAvailableAccount(kind))?;
            if latest.access_token == grant.connection.access_token
                && latest.refresh_token == grant.connection.refresh_token
            {
                if !runtime.app.db.can_store_credentials() {
                    return Err(AppError::NotReady);
                }
                let tokens = executor.refresh(&latest).await?;
                runtime.app.db.save_refreshed(&latest, &tokens).await?;
            }
        }
        // Re-read account and authorisation. The retry remains pinned to the failed
        // connection, not a different user/lease that appeared while refresh ran.
        let fresh_key = auth::client(runtime, headers, "chat").await?;
        if fresh_key.as_ref().map(|p| &p.id) != key.map(|p| &p.id) {
            return Err(AppError::Unauthorized);
        }
        let eligible = catalog::entries(runtime, fresh_key.as_ref(), true, true)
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
        let fresh = runtime
            .app
            .db
            .connection(kind, &id)
            .await?
            .ok_or(AppError::NoAvailableAccount(kind))?;
        result = executor.execute(&fresh, &upstream, request).await;
    }
    if production
        && let Err(UpstreamError::Http {
            status: status @ (402 | 429),
            retry_after,
            ..
        }) = &result
    {
        let duration = retry_after
            .unwrap_or(std::time::Duration::from_secs(60))
            .max(std::time::Duration::from_secs(1));
        let now = chrono::Utc::now();
        let until = chrono::TimeDelta::from_std(duration)
            .ok()
            .and_then(|d| now.checked_add_signed(d))
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
        runtime
            .app
            .db
            .set_provider_cooldown(kind, &id, until, *status)
            .await?;
    }
    Ok(result?)
}
