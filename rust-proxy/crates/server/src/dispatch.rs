use super::*;
use crate::{
    auth, catalog,
    model_lock::{Cooldown, ModelLocks, until},
    selection::{Decks, RoutingPolicy, Strategy, shuffle},
};
use omniroute_core::error::{UpstreamClass, UpstreamError};
use omniroute_core::types::{ProviderConnection, ProviderExecutor, ProviderKind};
use omniroute_storage::{KeyPolicy, QuotaScope, Selection};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

const REFRESH_LEAD: Duration = Duration::from_secs(5 * 60);
const AUTH_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct Dispatch {
    refresh: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    decks: Decks,
    pub(crate) combo_decks: Decks<String>,
    pub(crate) rotations: catalog::Rotations,
    model_locks: ModelLocks,
    pub(crate) breakers: crate::breaker::Breakers,
    pub(crate) metrics: catalog::Metrics,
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
    protected: bool,
    policy: RoutingPolicy,
    cooldown: Cooldown,
}

fn check_history(request: &ChatCompletionRequest, kind: ProviderKind) -> Result<(), AppError> {
    if kind != ProviderKind::Codex && request.requires_codex() {
        return Err(AppError::InvalidRequest(
            "opaque compaction requires Codex".into(),
        ));
    }
    Ok(())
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
    check_history(request, kind)?;
    let mut ids = e.connection_ids;
    let locked = runtime
        .dispatch
        .model_locks
        .filter(kind, &e.raw, &mut ids)?;
    let scoped = e
        .quota_until
        .filter(|_| ids.is_empty())
        .map(|until| (429, until))
        .into_iter()
        .chain(locked)
        .min_by_key(|(_, t)| *t);
    if let Some((status, until)) = runtime.app.db.provider_cooldown(kind).await?.or(scoped) {
        return Err(UpstreamError::Http {
            status,
            class: omniroute_core::error::UpstreamClass::from_status(status),
            message: "upstream cooling down".into(),
            cap_retry_after: false,
            retry_after: Some((until - chrono::Utc::now()).to_std().unwrap_or_default()),
        }
        .into());
    }
    ids.sort_by_key(|(_, p)| {
        if matches!(e.policy.strategy, Strategy::CostOptimized) && *p == 0 {
            999
        } else {
            *p
        }
    });
    if ids.is_empty() {
        return Err(AppError::NoAvailableAccount(kind));
    }
    if e.policy.ttl_ms <= 0 && matches!(e.policy.strategy, Strategy::Random) {
        shuffle(&mut ids);
    }
    Ok(Route {
        kind,
        upstream_model: e.raw,
        connection_ids: ids.into_iter().map(|(id, _)| id).collect(),
        protected: false,
        policy: e.policy,
        cooldown: e.cooldown,
    })
}

enum Next {
    Done,
    /// Try another account; optionally park this one for a while.
    Failover(Option<(Duration, &'static str)>),
    Model(u16, Option<Duration>),
    Scope(QuotaScope, Duration),
}
fn classify(route: &Route, result: &Result<ProviderReply, AppError>) -> Next {
    let Err(AppError::Upstream(e)) = result else {
        return Next::Done;
    };
    if let UpstreamError::Http {
        status,
        class,
        retry_after,
        cap_retry_after,
        ..
    } = e
    {
        let hint = if *cap_retry_after {
            retry_after.map(|delay| delay.min(route.cooldown.max))
        } else {
            *retry_after
        };
        match (route.kind, *status, *class) {
            (ProviderKind::Codex, 429, _)
            | (ProviderKind::Antigravity, 429, UpstreamClass::Quota) => {
                let delay = hint.filter(|d| !d.is_zero()).unwrap_or_else(|| {
                    if route.kind == ProviderKind::Codex {
                        route.cooldown.base
                    } else {
                        route.cooldown.daily_reset()
                    }
                });
                return match QuotaScope::for_model(route.kind, &route.upstream_model) {
                    Some(scope) => Next::Scope(scope, delay),
                    None => Next::Model(*status, Some(delay)),
                };
            }
            (ProviderKind::Antigravity, 402 | 403 | 404 | 429 | 501..=599, _)
            | (ProviderKind::Codex, 502 | 503, UpstreamClass::ModelCapacity) => {
                return Next::Model(*status, hint);
            }
            _ => {}
        }
    }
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
fn is_limit(result: &Result<ProviderReply, AppError>) -> bool {
    matches!(
        result,
        Err(AppError::Upstream(UpstreamError::Http {
            status: 402 | 429,
            ..
        }))
    )
}

fn exhausted(result: &Result<ProviderReply, AppError>) -> bool {
    matches!(
        result,
        Err(AppError::Upstream(UpstreamError::Http {
            status: 402 | 403 | 429,
            class: omniroute_core::error::UpstreamClass::Quota,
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
    mut route: Route,
) -> Result<ProviderReply, AppError> {
    let mut last = Err(AppError::NoAvailableAccount(route.kind));
    let mut all_limited = true;
    let mut cooldown = None;
    let selection = route
        .policy
        .selection(route.kind.as_str(), headers, request);
    let mut remaining = std::mem::take(&mut route.connection_ids);
    let mut fallback = false;
    while !remaining.is_empty() {
        let index = if let Some(policy) = &selection {
            if matches!(policy, Selection::PowerOfTwo) && remaining.len() > 2 {
                shuffle(&mut remaining);
            }
            let Some(selected) = runtime
                .app
                .db
                .select_account(route.kind, &remaining, policy, fallback)
                .await?
            else {
                break;
            };
            remaining
                .iter()
                .position(|id| *id == selected)
                .ok_or(AppError::NotReady)?
        } else if matches!(route.policy.strategy, Strategy::StrictRandom) {
            runtime.dispatch.decks.next(route.kind, &remaining)?
        } else {
            0
        };
        let id = remaining.remove(index);
        let Some((connection, recovery)) =
            runtime.app.db.dispatch_connection(route.kind, &id).await?
        else {
            if let Some(Selection::Affinity { key, .. }) = &selection {
                runtime.app.db.evict_affinity(key, &id).await?;
            }
            continue;
        };
        let ticket =
            match runtime
                .dispatch
                .breakers
                .acquire(route.kind, &id, route.cooldown.breaker)
            {
                Ok(ticket) => ticket,
                Err(e @ AppError::Upstream(_)) => {
                    if matches!(last, Err(AppError::NoAvailableAccount(_))) {
                        last = Err(e);
                    }
                    fallback = true;
                    all_limited = false;
                    continue;
                }
                Err(e) => return Err(e),
            };
        let grant = Grant {
            connection,
            upstream_model: route.upstream_model.clone(),
        };
        let started = std::time::Instant::now();
        let (body, codex_turn_state) = match attempt(runtime, headers, key, request, grant).await {
            Ok(reply) => (Ok(reply.body), reply.codex_turn_state),
            Err(error) => (Err(error), None),
        };
        let result = observe(runtime, ticket, recovery, body).await;
        let history = usage::Attempt {
            db: runtime.app.db.clone(),
            provider: route.kind,
            model: route.upstream_model.clone(),
            connection_id: id.clone(),
            api_key_id: key.map(|k| k.id.clone()),
            endpoint: uri.path().to_owned(),
            started,
        };
        let result = history.record(result).await.map(|body| ProviderReply {
            body,
            codex_turn_state,
        });
        if let Err(AppError::Upstream(e)) = &result {
            tracing::warn!(provider = route.kind.as_str(), status = e.client_status().as_u16(), class = ?e.class(), elapsed_ms = started.elapsed().as_millis(), "upstream attempt failed");
        }
        let next = classify(&route, &result);
        if matches!(next, Next::Done) {
            return result;
        }
        fallback = true;
        if let Some(Selection::Affinity { key, .. }) = &selection {
            runtime.app.db.evict_affinity(key, &id).await?;
        }
        all_limited &= is_limit(&result) && matches!(next, Next::Failover(_));
        match next {
            Next::Scope(scope, delay) => {
                runtime
                    .app
                    .db
                    .mark_scope_limited(&id, scope, until(delay))
                    .await?
            }
            Next::Model(status, delay) => runtime.dispatch.model_locks.record(
                route.kind,
                &id,
                &route.upstream_model,
                status,
                delay,
                route.cooldown,
            )?,
            Next::Failover(Some((after, reason))) => {
                let after = after.max(Duration::from_secs(1));
                runtime
                    .app
                    .db
                    .mark_rate_limited(&id, until(after), reason)
                    .await?;
                if is_limit(&result) {
                    cooldown = Some((id.clone(), after));
                }
            }
            _ => {}
        }
        if route.protected && !exhausted(&result) {
            return result;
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

async fn recover(db: &omniroute_storage::Db, recovery: Option<omniroute_storage::Recovery>) {
    if let Some(state) = recovery
        && db.recover(state).await.is_err()
    {
        tracing::warn!("could not clear recovered account state");
    }
}

async fn observe(
    runtime: &Runtime,
    ticket: crate::breaker::Ticket,
    recovery: Option<omniroute_storage::Recovery>,
    result: Result<ProviderResponse, AppError>,
) -> Result<ProviderResponse, AppError> {
    match result {
        Ok(ProviderResponse::Stream(mut stream)) => {
            let dispatch = runtime.dispatch.clone();
            let db = runtime.app.db.clone();
            Ok(ProviderResponse::Stream(Box::pin(async_stream::stream! {
                let mut finished = false;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(chunk) => {
                            finished |= chunk.choices.iter().any(|c| c.finish_reason.is_some());
                            yield Ok(chunk);
                        }
                        Err(e) => {
                            dispatch.breakers.settle(ticket,Some(&e));
                            yield Err(e);
                            return;
                        }
                    }
                }
                if finished {
                    dispatch.breakers.settle(ticket,None);
                    recover(&db,recovery).await;
                }
            })))
        }
        Ok(response) => {
            runtime.dispatch.breakers.settle(ticket, None);
            recover(&runtime.app.db, recovery).await;
            Ok(response)
        }
        Err(error) => {
            if let AppError::Upstream(e) = &error {
                runtime.dispatch.breakers.settle(ticket, Some(e));
            }
            Err(error)
        }
    }
}

pub(super) async fn run(
    runtime: &Runtime,
    headers: &HeaderMap,
    uri: &Uri,
    key: Option<&KeyPolicy>,
    request: &ChatCompletionRequest,
) -> Result<ProviderReply, AppError> {
    if let Some(a) = &runtime.admission {
        let grant = a.authorize(headers, uri, request).await?;
        check_history(request, grant.connection.provider)?;
        return attempt(runtime, headers, key, request, grant).await;
    }
    if (!request.model.contains('/') || request.model.starts_with("combo/"))
        && let Some(targets) = catalog::targets(runtime, key, &request.model).await?
    {
        let started = std::time::Instant::now();
        let combo = request
            .model
            .strip_prefix("combo/")
            .unwrap_or(&request.model);
        let mut alternate = request.clone();
        let mut last = AppError::ModelNotFound(request.model.clone());
        for target in targets {
            let fresh = auth::client(runtime, headers, "chat").await?;
            if fresh.as_ref().map(|p| &p.id) != key.map(|p| &p.id) {
                return Err(AppError::Unauthorized);
            }
            alternate.model = target.model;
            let result = match resolve(runtime, fresh.as_ref(), &alternate).await {
                Ok(mut route) => {
                    if !target.connections.is_empty() {
                        route
                            .connection_ids
                            .retain(|id| target.connections.contains(id));
                    }
                    route.protected = target.protected;
                    across_accounts(runtime, headers, uri, fresh.as_ref(), &alternate, route).await
                }
                Err(e) => Err(e),
            };
            if let Some(execution_key) = target.execution_key {
                runtime.dispatch.metrics.record(
                    combo,
                    execution_key,
                    &alternate.model,
                    result.is_ok(),
                    started.elapsed(),
                );
            }
            if result.is_ok()
                && let Some(served) = target.rotation
            {
                runtime.dispatch.rotations.success(served);
            }
            if target.protected && !exhausted(&result) {
                return result;
            }
            match result {
                Err(e @ (AppError::NoAvailableAccount(_) | AppError::ModelNotFound(_))) => last = e,
                Err(AppError::Upstream(e)) if matches!(e.client_status().as_u16(),401..=404|408|429|500..=599) => {
                    last = e.into()
                }
                other => return other,
            }
        }
        return Err(last);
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
    if !is_limit(&result) || request.requires_codex() {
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
) -> Result<ProviderReply, AppError> {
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
    let result = executor
        .execute_with_headers(&connection, &upstream, request, headers)
        .await;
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
    Ok(executor
        .execute_with_headers(&fresh, &upstream, request, headers)
        .await?)
}
