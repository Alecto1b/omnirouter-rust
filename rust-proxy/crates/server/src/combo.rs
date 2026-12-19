use super::{
    AppError, BTreeMap, BTreeSet, Entry, KeyPolicy, Runtime, Value, bare_codex, canonical_provider,
    entries_with_settings, json, metadata, safe_model, wildcard,
};

#[path = "combo_metrics.rs"]
mod metrics;
pub(crate) use metrics::Metrics;

#[path = "combo_rotation.rs"]
mod rotation;
pub(crate) use rotation::Rotations;

struct Alias {
    order: usize,
    target: Option<String>,
    glob: bool,
}

#[derive(Default)]
pub(super) struct Aliases(BTreeMap<String, Alias>);

impl Aliases {
    pub(super) fn models(&self) -> impl Iterator<Item = &str> {
        self.0.values().filter_map(|alias| alias.target.as_deref())
    }

    fn lookup(&self, name: &str) -> Option<&Alias> {
        if !safe_model(name) || name.contains('/') {
            return None;
        }
        self.0.get(name).or_else(|| {
            self.0
                .iter()
                .filter(|(pattern, alias)| {
                    alias.glob && omniroute_routing::exposure_match(name, pattern)
                })
                .max_by_key(|(pattern, alias)| {
                    (specificity(pattern), std::cmp::Reverse(alias.order))
                })
                .map(|(_, alias)| alias)
        })
    }

    fn add_tiers(&mut self, models: Vec<String>) {
        let ids: BTreeSet<_> = models
            .iter()
            .map(String::as_str)
            .filter(|id| safe_model(id))
            .collect();
        for suffix in ["-high", "-medium", "-low"] {
            for id in &ids {
                if let Some(base) = id.strip_suffix(suffix)
                    && !base.is_empty()
                    && !ids.contains(base)
                    && !self.0.contains_key(base)
                {
                    self.0.insert(
                        base.into(),
                        Alias {
                            order: 0,
                            target: Some(format!("antigravity/{id}")),
                            glob: false,
                        },
                    );
                }
            }
        }
    }
}

fn specificity(pattern: &str) -> i32 {
    pattern
        .bytes()
        .map(|b| match b {
            b'*' => -49,
            b'?' => -4,
            _ => 11,
        })
        .sum()
}

pub(crate) struct Target {
    pub model: String,
    pub execution_key: Option<String>,
    pub connections: Vec<String>,
    pub protected: bool,
    group: usize,
    pub rotation: Option<rotation::Served>,
}

const MAX_DEPTH: usize = 3;

#[derive(Clone, Copy, PartialEq)]
enum Order {
    Priority,
    FillFirst,
    Random,
    StrictRandom,
    Weighted,
    RoundRobin,
    LeastUsed,
    PowerOfTwo,
}

/// Mirrors routingStrategies.ts normalizeRoutingStrategy: unknown names mean priority,
/// while known strategies this proxy cannot order yet fail closed instead of silently
/// degrading to declared order.
fn order(combo: &Value) -> Option<Order> {
    let Some(raw) = combo["strategy"].as_str() else {
        return Some(Order::Priority);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "fill-first" => Some(Order::FillFirst),
        "random" => Some(Order::Random),
        "strict-random" => Some(Order::StrictRandom),
        "weighted" => Some(Order::Weighted),
        "round-robin" => Some(Order::RoundRobin),
        "p2c" => Some(Order::PowerOfTwo),
        "least-used" | "usage" => Some(Order::LeastUsed),
        "context-relay" | "cost-optimized" | "reset-aware" | "reset-window" | "weekly-reset"
        | "reset-window-order" | "headroom" | "quota-weighted" | "auto" | "lkgp"
        | "context-optimized" | "context" | "cache-optimized" | "fusion" | "pipeline"
        | "quota-share" => None,
        _ => Some(Order::Priority),
    }
}

fn connection_filter(step: &Value) -> Option<Vec<String>> {
    let allowed = match &step["allowedConnectionIds"] {
        Value::Null => Vec::new(),
        Value::Array(ids) => ids
            .iter()
            .map(|id| {
                let id = id.as_str()?.trim();
                (!id.is_empty()).then(|| id.to_owned())
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    match &step["connectionId"] {
        Value::Null => Some(allowed),
        Value::String(id) if id.trim().is_empty() || !allowed.is_empty() => Some(allowed),
        Value::String(id) => Some(vec![id.trim().into()]),
        _ => None,
    }
}

fn alias_target(v: &Value) -> Option<String> {
    let (provider, id) = match v.as_str() {
        Some(s) => s.trim().split_once('/')?,
        None => (v["provider"].as_str()?, v["model"].as_str()?),
    };
    let canonical = canonical_provider(provider);
    (safe_model(id) && canonical.parse::<super::ProviderKind>().is_ok())
        .then(|| format!("{canonical}/{id}"))
}

pub(super) async fn aliases(runtime: &Runtime) -> Result<Aliases, AppError> {
    let mut aliases = Aliases::default();
    for (order, (name, value)) in runtime
        .app
        .db
        .model_aliases()
        .await?
        .into_iter()
        .enumerate()
    {
        if name.contains('/') || !safe_model(&name.replace(['*', '?'], "x")) {
            continue;
        }
        let order = aliases.0.get(&name).map_or(order, |old| old.order);
        aliases.0.insert(
            name,
            Alias {
                order,
                target: alias_target(&value),
                glob: value.is_string(),
            },
        );
    }
    Ok(aliases)
}

struct Routes<'a> {
    combos: BTreeMap<String, Value>,
    allowed: Option<Vec<String>>,
    aliases: Aliases,
    key: Option<&'a KeyPolicy>,
}

impl<'a> Routes<'a> {
    async fn load(
        runtime: &Runtime,
        key: Option<&'a KeyPolicy>,
        listing: bool,
    ) -> Result<Self, AppError> {
        let db = &runtime.app.db;
        let (visible, allowed) = match key {
            Some(k) => db
                .combo_policy(&k.id)
                .await
                .map_err(|_| AppError::NotReady)?,
            None => (true, None),
        };
        let combos = if listing && !visible {
            BTreeMap::new()
        } else {
            db.routing_combos().await?.into_iter().collect()
        };
        let mut aliases = aliases(runtime).await?;
        aliases.add_tiers(db.active_antigravity_models().await?);
        Ok(Self {
            combos,
            allowed,
            aliases,
            key,
        })
    }

    fn allowed(&self, name: &str) -> bool {
        self.allowed.as_ref().is_none_or(|rules| {
            rules.iter().any(|r| {
                let rule = r.trim();
                rule == "combo/*" || rule.strip_prefix("combo/").unwrap_or(rule).trim() == name
            })
        })
    }

    fn model(
        &self,
        name: &str,
        available: &[Entry],
        step: &Value,
        honors_protection: bool,
    ) -> Option<Target> {
        if self
            .key
            .is_some_and(|k| k.blocked.iter().any(|rule| wildcard(name, rule)))
        {
            return None;
        }
        let target = match self.aliases.lookup(name) {
            Some(alias) => alias.target.as_deref()?,
            None => name,
        };
        let mut matches = available.iter().filter(|e| {
            e.id == target || e.canonical == target || (!target.contains('/') && e.raw == target)
        });
        let entry = if bare_codex(target) {
            matches.find(|e| e.owner == "codex")?
        } else {
            let entry = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            entry
        };
        let connections = connection_filter(step)?;
        let eligible = entry
            .connection_ids
            .iter()
            .any(|(id, _)| connections.is_empty() || connections.contains(id));
        (entry.kind?.as_str() == entry.owner && eligible).then(|| Target {
            model: entry.canonical.clone(),
            execution_key: None,
            connections,
            protected: honors_protection && step["fallbackOnlyOnQuotaExhaustion"] == true,
            group: 0,
            rotation: None,
        })
    }

    fn expand(&self, root: &str, available: &[Entry]) -> Option<(Order, Vec<Target>)> {
        let order = order(self.combos.get(root)?)?;
        let honors = order == Order::Priority;
        let protected = |step: &Value| honors && step["fallbackOnlyOnQuotaExhaustion"] == true;
        let mut seen = BTreeSet::new();
        let measured = matches!(order, Order::LeastUsed | Order::PowerOfTwo);
        let mut results: Vec<Target> = Vec::new();
        let mut stack = vec![(root.to_owned(), true, &Value::Null, 0, 0, String::new())];
        while let Some((name, reference, step, depth, group, path)) = stack.pop() {
            let Some(combo) = self.combos.get(&name) else {
                if !reference && let Some(mut target) = self.model(&name, available, step, honors) {
                    target.group = group;
                    target.execution_key = Some(path);
                    if measured
                        || !results.iter().any(|t| {
                            t.group == group
                                && t.model == target.model
                                && t.connections == target.connections
                                && t.protected == target.protected
                        })
                    {
                        results.push(target);
                    }
                } else if protected(step) {
                    break;
                }
                continue;
            };
            if !connection_filter(step).is_some_and(|ids| ids.is_empty()) || protected(step) {
                break;
            }
            if !self.allowed(&name)
                || (depth > 0 && name == root)
                || !seen.insert((group, name))
                || !active(combo)
            {
                continue;
            }
            let Some(steps) = combo["models"].as_array() else {
                continue;
            };
            let tiers = rotation::tier_order(combo);
            let mut indices: Vec<_> = (0..steps.len()).collect();
            if !tiers.is_empty() {
                indices.sort_by_key(|&i| {
                    steps[i]["id"]
                        .as_str()
                        .and_then(|id| tiers.get(id.trim()))
                        .copied()
                        .unwrap_or(usize::MAX)
                });
            }
            for index in indices.into_iter().rev() {
                let step = &steps[index];
                if let Some((name, reference)) = step_target(step) {
                    if depth <= MAX_DEPTH || !(reference || self.combos.contains_key(&name)) {
                        let group = if depth == 0
                            && (measured || matches!(order, Order::Weighted | Order::RoundRobin))
                        {
                            index
                        } else {
                            group
                        };
                        let key = metrics::step_key(&path, step, index, &name);
                        stack.push((name, reference, step, depth + 1, group, key));
                    }
                } else if active(step) && protected(step) {
                    stack.clear();
                }
            }
        }
        Some((order, results))
    }
}

fn active(v: &Value) -> bool {
    v["isActive"] != false
        && v["enabled"] != false
        && v["disabled"] != true
        && v["isHidden"] != true
}

fn step_target(step: &Value) -> Option<(String, bool)> {
    if !active(step) || !(step["prompt"].is_null() || step["prompt"] == "") {
        return None;
    }
    match step["kind"].as_str() {
        Some("combo-ref") => return Some((step["comboName"].as_str()?.into(), true)),
        Some("model") | None => (),
        _ => return None,
    }
    let model = step.as_str().or_else(|| step["model"].as_str())?.trim();
    if !safe_model(model) {
        return None;
    }
    if let Some(name) = model.strip_prefix("combo/") {
        return Some((name.into(), true));
    }
    if let Some(provider) = step["providerId"].as_str() {
        match model.split_once('/') {
            Some((prefix, _)) if canonical_provider(prefix) != canonical_provider(provider) => {
                return None;
            }
            None => return Some((format!("{provider}/{model}"), false)),
            _ => (),
        }
    }
    Some((model.into(), false))
}

pub(super) async fn list(
    runtime: &Runtime,
    key: Option<&KeyPolicy>,
    available: &[Entry],
    data: &mut BTreeMap<String, Value>,
) -> Result<(), AppError> {
    let routes = Routes::load(runtime, key, true).await?;
    for (name, combo) in &routes.combos {
        if routes
            .expand(name, available)
            .is_none_or(|(_, t)| t.is_empty())
        {
            continue;
        }
        let mut row = metadata(name, "combo", name, &Value::Null, false);
        if let Some(n) = combo["context_length"].as_u64().filter(|n| *n > 0) {
            row["context_length"] = json!(n);
        }
        data.insert(name.clone(), row);
    }
    Ok(())
}

pub(crate) async fn targets(
    runtime: &Runtime,
    key: Option<&KeyPolicy>,
    model: &str,
) -> Result<Option<Vec<Target>>, AppError> {
    let routes = Routes::load(runtime, key, false).await?;
    let name = model.strip_prefix("combo/").unwrap_or(model);
    let combo = routes.combos.contains_key(name);
    if combo && !routes.allowed(name) {
        return Err(AppError::Forbidden);
    }
    if !combo && routes.aliases.lookup(model).is_none() && !bare_codex(model) {
        return Ok(None);
    }
    let settings = runtime.app.db.catalog_settings().await?;
    let available = entries_with_settings(runtime, key, true, None, &settings).await?;
    let ordered = if combo {
        let Some((order, mut targets)) = routes.expand(name, &available) else {
            return Err(AppError::ModelNotFound(model.into()));
        };
        match order {
            Order::Weighted | Order::RoundRobin if !targets.is_empty() => {
                runtime.dispatch.rotations.order(
                    name,
                    order,
                    &routes.combos[name],
                    &settings,
                    &mut targets,
                )?;
            }
            Order::LeastUsed => runtime.dispatch.metrics.least_used(name, &mut targets)?,
            Order::PowerOfTwo => runtime.dispatch.metrics.power_of_two(
                name,
                &mut targets,
                &runtime.dispatch.breakers,
            )?,
            Order::Random => crate::selection::shuffle(&mut targets),
            Order::StrictRandom if targets.len() > 1 => {
                let keys: Vec<_> = targets
                    .iter()
                    .map(|t| format!("{}\n{}", t.model, t.connections.join(",")))
                    .collect();
                let first = runtime.dispatch.combo_decks.next(name.to_owned(), &keys)?;
                targets.swap(0, first);
                crate::selection::shuffle(&mut targets[1..]);
            }
            _ => (),
        }
        targets
    } else {
        routes
            .model(model, &available, &Value::Null, true)
            .into_iter()
            .collect()
    };
    if ordered.is_empty() {
        return Err(AppError::ModelNotFound(model.into()));
    }
    Ok(Some(ordered))
}
