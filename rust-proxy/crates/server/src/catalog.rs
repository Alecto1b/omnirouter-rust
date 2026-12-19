use crate::{Runtime, auth, error::AppError};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
};
use omniroute_core::types::ProviderKind;
use omniroute_routing::{connection_excludes, wildcard};
use omniroute_storage::{KeyPolicy, RouteAccount, safe_model};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

#[path = "combo.rs"]
mod combo;
pub(crate) use combo::{Metrics, Rotations, targets};

/// Snapshot of the declared chat IDs in the co-located native and Groq registries;
/// no live provider discovery or account credentials are needed to load this file.
static NATIVE: LazyLock<BTreeMap<String, Vec<Value>>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../routing/src/native-models.json"))
        .expect("bundled catalog")
});
#[derive(Clone)]
pub(crate) struct Entry {
    pub id: String,
    pub canonical: String,
    pub raw: String,
    pub owner: String,
    pub connection_ids: Vec<(String, i64)>,
    pub policy: crate::selection::RoutingPolicy,
    pub quota_until: Option<chrono::DateTime<chrono::Utc>>,
    pub cooldown: crate::model_lock::Cooldown,
    pub kind: Option<ProviderKind>,
    pub metadata: Value,
}
fn alias(provider: &str) -> &str {
    match provider {
        "kiro" => "kr",
        "codex" => "cx",
        x => x,
    }
}
fn canonical_provider(prefix: &str) -> &str {
    match prefix {
        "kr" => "kiro",
        "cx" => "codex",
        "agy" => "antigravity",
        other => other,
    }
}

fn bare_codex(raw: &str) -> bool {
    NATIVE["codex"].iter().any(|m| m["id"] == raw)
        && ["gpt-6-astra", "gpt-6.1-sol", "gpt-5.6-", "gpt-5.5"]
            .iter()
            .any(|base| raw.starts_with(base))
}

fn retired_codex(raw: &str) -> bool {
    let id = raw.to_ascii_lowercase();
    matches!(id.as_str(), "codex-auto-review" | "gpt-5.3-codex-spark")
        || id
            .strip_prefix("gpt-5.4")
            .is_some_and(|tail| tail.is_empty() || tail.starts_with(['-', '_', '.']))
}

fn rules(value: Option<&Value>) -> Result<Vec<String>, AppError> {
    match value {
        None | Some(Value::Null) => Ok(vec![]),
        Some(v) => serde_json::from_value(v.clone()).map_err(|_| AppError::NotReady),
    }
}
pub(crate) fn matches_key(k: &KeyPolicy, alias: &str, canonical: &str, raw: &str) -> bool {
    // Match qualified request scopes to their provider and public alias, NOT a bare
    // suffix shared by different providers. Apply blocks conservatively across aliases.
    let blocked = k
        .blocked
        .iter()
        .any(|p| p.len() > 512 || [alias, canonical, raw].iter().any(|v| wildcard(v, p)));
    let allowed = k.models.iter().any(|p| {
        [alias, canonical]
            .iter()
            .any(|v| omniroute_routing::key_allow_match(v, p))
    });
    !blocked && (allowed || (!k.restricted && k.models.is_empty()))
}
type SourceModel = (String, Option<String>, Value, bool);
pub(crate) async fn entries(
    runtime: &Runtime,
    key: Option<&KeyPolicy>,
    configured: bool,
    requested: Option<&str>,
) -> Result<Vec<Entry>, AppError> {
    let settings = runtime.app.db.catalog_settings().await?;
    entries_with_settings(runtime, key, configured, requested, &settings).await
}

async fn entries_with_settings(
    runtime: &Runtime,
    key: Option<&KeyPolicy>,
    configured: bool,
    requested: Option<&str>,
    settings: &BTreeMap<String, Value>,
) -> Result<Vec<Entry>, AppError> {
    let candidate = |raw: &str| {
        requested.is_none_or(|model| {
            model == raw
                || model
                    .strip_suffix(raw)
                    .is_some_and(|prefix| prefix.ends_with('/'))
        })
    };
    let db = &runtime.app.db;
    let blocked = rules(settings.get("blockedProviders"))?;
    let allowed_visibility = rules(settings.get("modelVisibilityAllowlist"))?;
    let denied_visibility = rules(settings.get("modelVisibilityDenylist"))?;
    let hide_paid = settings
        .get("hidePaidModels")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let accounts = db.route_accounts(requested).await?;
    let mut sources: Vec<SourceModel> = NATIVE
        .iter()
        .flat_map(|(provider, items)| {
            items
                .iter()
                .filter(|row| row["id"].as_str().is_some_and(candidate))
                .map(move |row| (provider.clone(), None, row.clone(), false))
        })
        .collect();
    for target in combo::aliases(runtime).await?.models() {
        if let Some((provider, raw)) = target.split_once('/')
            && candidate(raw)
            && !sources
                .iter()
                .any(|(p, _, v, _)| p == provider && v["id"] == raw)
        {
            sources.push((provider.into(), None, json!({"id":raw}), true));
        }
    }
    let mut hidden = BTreeSet::new();
    let mut inventories: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for ns in [
        "syncedAvailableModels",
        "customModels",
        "modelCompatOverrides",
    ] {
        for (k, raw) in db.key_values(ns).await? {
            let (owner, connection) = if ns == "syncedAvailableModels" {
                match k.split_once(':') {
                    Some((a, c)) => (a, Some(c.to_string())),
                    None => (k.as_str(), None),
                }
            } else {
                (k.as_str(), None)
            };
            let owner = canonical_provider(owner);
            let models: Vec<Value> = serde_json::from_str(&raw).map_err(|_| AppError::NotReady)?;
            for v in models {
                let id = v.get("id").and_then(Value::as_str).or_else(|| {
                    if ns == "syncedAvailableModels" {
                        v.as_str()
                    } else {
                        None
                    }
                });
                let Some(id) = id.filter(|x| safe_model(x)) else {
                    continue;
                };
                let excluded = v.get("isHidden") == Some(&Value::Bool(true))
                    || v["isActive"] == false
                    || v["disabled"] == true
                    || v["enabled"] == false
                    || v["visibility"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("hide"))
                    || v["supportedInApi"] == false
                    || v.pointer("/hiddenModalities/chat") == Some(&Value::Bool(true));
                if let Some(c) = &connection {
                    let inventory = inventories
                        .entry((owner.to_string(), c.clone()))
                        .or_default();
                    if excluded || !candidate(id) {
                        continue;
                    }
                    inventory.insert(id.to_string());
                } else if !candidate(id) {
                    continue;
                } else if excluded {
                    hidden.insert((owner.to_owned(), id.to_owned()));
                    continue;
                }
                if ns != "modelCompatOverrides" {
                    sources.push((
                        owner.to_owned(),
                        connection.clone(),
                        if v.is_string() { json!({"id":id}) } else { v },
                        ns == "customModels",
                    ));
                }
            }
        }
    }
    let mut result: BTreeMap<String, Entry> = BTreeMap::new();
    for (provider, scope, v, custom) in sources {
        let raw = v["id"].as_str().unwrap_or("");
        if !safe_model(raw)
            || hidden.contains(&(provider.clone(), raw.into()))
            || (provider == "codex"
                && (retired_codex(raw) || hidden.contains(&("openai".into(), raw.into()))))
        {
            continue;
        }
        if hide_paid && v.get("isFree") != Some(&Value::Bool(true)) {
            continue;
        }
        if let Some(ends) = v["supportedEndpoints"].as_array()
            && !ends.iter().any(|x| {
                matches!(
                    x.as_str(),
                    Some("chat" | "chat-completions" | "responses" | "messages")
                )
            })
        {
            continue;
        }
        let group: Vec<&RouteAccount> = accounts
            .iter()
            .filter(|a| {
                a.provider == provider
                    && key.is_none_or(|k| k.connections.is_empty() || k.connections.contains(&a.id))
            })
            .collect();
        let Some(first) = group.first() else { continue };
        if !first
            .kind
            .is_some_and(|k| runtime.app.providers.get(k).is_some())
        {
            continue;
        }
        let prefix = first
            .prefix
            .as_deref()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| alias(&provider));
        let public_owner = if first.prefix.is_some() {
            prefix
        } else {
            provider.as_str()
        };
        if !safe_model(prefix) || blocked.iter().any(|x| x == prefix || x == &provider) {
            continue;
        }
        let id = format!("{prefix}/{raw}");
        let canonical = format!("{public_owner}/{raw}");
        if !allowed_visibility.is_empty()
            && !allowed_visibility.iter().any(|p| {
                [id.as_str(), canonical.as_str(), raw]
                    .iter()
                    .any(|s| omniroute_routing::exposure_match(s, p))
            })
        {
            continue;
        }
        if denied_visibility.iter().any(|p| {
            if p.len() > 512 {
                return true;
            }
            [id.as_str(), canonical.as_str(), raw]
                .iter()
                .any(|s| omniroute_routing::exposure_match(s, p))
        }) {
            continue;
        }
        if key.is_some_and(|k| !matches_key(k, &id, &canonical, raw)) {
            continue;
        }
        let policy = if requested.is_some() {
            crate::selection::RoutingPolicy::from_settings(settings, &provider)
        } else {
            Default::default()
        };
        let oauth_pool = group.iter().all(|a| a.oauth);
        let previous = result.get(&id);
        let mut quota_until = previous.and_then(|e| e.quota_until);
        let usable: Vec<_> = group
            .iter()
            .filter(|a| {
                if previous.is_some_and(|old| old.connection_ids.iter().any(|(id, _)| id == &a.id))
                {
                    return true;
                }
                a.ready
                    && scope.as_ref().is_none_or(|sc| sc == &a.id)
                    && !connection_excludes(&a.exclusions, raw)
                    && inventories
                        .get(&(provider.clone(), a.id.clone()))
                        .is_none_or(|set| set.contains(raw))
            })
            .filter_map(|a| {
                if let Some(until) = a.quota_until {
                    quota_until = Some(quota_until.map_or(until, |prev| prev.min(until)));
                    return None;
                }
                let priority = if oauth_pool && a.priority == 0 {
                    999
                } else {
                    a.priority
                };
                Some((a.id.clone(), priority))
            })
            .collect();
        if requested.is_none() && (configured || custom || scope.is_some()) && usable.is_empty() {
            continue;
        }
        let meta = if requested.is_some() {
            Value::Null
        } else {
            metadata(&id, public_owner, raw, &v, custom)
        };
        result.insert(
            id.clone(),
            Entry {
                id,
                canonical,
                raw: raw.into(),
                owner: public_owner.into(),
                kind: first.kind,
                connection_ids: usable,
                policy,
                quota_until,
                cooldown: crate::model_lock::Cooldown::read(settings, oauth_pool),
                metadata: meta,
            },
        );
    }
    Ok(result.into_values().collect())
}
fn metadata(id: &str, owner: &str, raw: &str, source: &Value, custom: bool) -> Value {
    let mut meta = json!({"id":id,"object":"model","created":chrono::Utc::now().timestamp(),"owned_by":owner,"permission":[],"root":raw,"parent":null});
    if custom {
        meta["custom"] = true.into();
    }
    for (dst, src) in [
        ("context_length", ["inputTokenLimit", "contextLength"]),
        ("max_output_tokens", ["outputTokenLimit", "maxOutputTokens"]),
    ] {
        if let Some(n) = src.into_iter().find_map(|k| source[k].as_u64()) {
            meta[dst] = n.into();
        }
    }
    meta
}
pub(crate) async fn get(
    State(state): State<Runtime>,
    h: HeaderMap,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, AppError> {
    let k = auth::client(&state, &h, "models").await?;
    let default = state
        .app
        .db
        .feature_flag("MODELS_CATALOG_PREFIX_MODE")
        .await?
        .unwrap_or_else(|| state.app.config.catalog_prefix.clone());
    let mode = params
        .get("prefix")
        .filter(|v| matches!(v.as_str(), "alias" | "canonical" | "dual"))
        .unwrap_or(&default)
        .as_str();
    let mut data = BTreeMap::new();
    let available = entries(&state, k.as_ref(), true, None).await?;
    combo::list(&state, k.as_ref(), &available, &mut data).await?;
    if k.as_ref().is_none_or(|k| k.catalog_models) {
        for e in available {
            if mode == "dual" && e.owner == "codex" && bare_codex(&e.raw) {
                let mut bare = e.metadata.clone();
                bare["id"] = e.raw.clone().into();
                bare["parent"] = e.canonical.clone().into();
                data.entry(e.raw.clone()).or_insert(bare);
            }
            if mode != "canonical" || e.id == e.canonical {
                data.insert(e.id.clone(), e.metadata.clone());
            }
            if mode != "alias" && e.id != e.canonical {
                let mut value = e.metadata;
                value["id"] = e.canonical.clone().into();
                if mode != "canonical" {
                    value["parent"] = e.id.into();
                }
                data.insert(e.canonical, value);
            }
        }
    }
    let mut rows: Vec<_> = data.into_values().collect();
    let after = params.get("after").filter(|s| !s.is_empty());
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(10000));
    let mut body = json!({"object":"list"});
    if after.is_some() || limit.is_some() {
        let start = after
            .and_then(|a| {
                rows.iter()
                    .position(|v| v["id"].as_str() == Some(a.as_str()))
            })
            .map_or(0, |n| n + 1);
        rows.drain(..start);
        body["has_more"] = limit.is_some_and(|n| n < rows.len()).into();
        if let Some(n) = limit {
            rows.truncate(n)
        }
        if let Some(last) = rows.last() {
            body["last_id"] = last["id"].clone()
        }
    }
    body["data"] = Value::Array(rows);
    Ok(Json(body))
}
pub(crate) async fn head(
    State(state): State<Runtime>,
    h: HeaderMap,
) -> Result<impl IntoResponse, AppError> {
    auth::client(&state, &h, "models").await?;
    Ok((StatusCode::OK, [(header::CONTENT_TYPE, "application/json")]))
}
pub(crate) async fn options() -> impl IntoResponse {
    (
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "*"),
        ],
        (),
    )
}
