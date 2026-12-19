use super::{
    AppError, BTreeMap, BTreeSet, Entry, KeyPolicy, Runtime, Value, bare_codex, canonical_provider,
    entries, json, metadata, safe_model, wildcard,
};

type Names = BTreeMap<String, String>;

#[derive(PartialEq)]
pub(crate) struct Target {
    pub model: String,
    pub connections: Vec<String>,
    pub protected: bool,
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

pub(super) async fn aliases(runtime: &Runtime) -> Result<Names, AppError> {
    let rows = runtime.app.db.key_values("modelAliases").await?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, raw)| {
            if !safe_model(&name) || name.contains('/') {
                return None;
            }
            let v: Value = serde_json::from_str(&raw).ok()?;
            let (provider, id) = match v.as_str() {
                Some(s) => s.trim().split_once('/')?,
                None => (v["provider"].as_str()?, v["model"].as_str()?),
            };
            let canonical = canonical_provider(provider);
            if !safe_model(id) || canonical.parse::<super::ProviderKind>().is_err() {
                return None;
            }
            Some((name, format!("{canonical}/{id}")))
        })
        .collect())
}

struct Routes<'a> {
    combos: BTreeMap<String, Value>,
    allowed: Option<Vec<String>>,
    aliases: Names,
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
        Ok(Self {
            combos,
            allowed,
            aliases: aliases(runtime).await?,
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

    fn model(&self, name: &str, available: &[Entry], step: &Value) -> Option<Target> {
        if self
            .key
            .is_some_and(|k| k.blocked.iter().any(|rule| wildcard(name, rule)))
        {
            return None;
        }
        let target = self.aliases.get(name).map_or(name, String::as_str);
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
            connections,
            protected: step["fallbackOnlyOnQuotaExhaustion"] == true,
        })
    }

    fn expand(&self, root: &str, available: &[Entry]) -> Vec<Target> {
        let mut seen = BTreeSet::new();
        let mut results = Vec::new();
        let mut stack = vec![(root.to_owned(), true, &Value::Null)];
        while let Some((name, reference, step)) = stack.pop() {
            let Some(combo) = self.combos.get(&name) else {
                if !reference && let Some(target) = self.model(&name, available, step) {
                    if !results.contains(&target) {
                        results.push(target);
                    }
                } else if step["fallbackOnlyOnQuotaExhaustion"] == true {
                    break;
                }
                continue;
            };
            if !connection_filter(step).is_some_and(|ids| ids.is_empty())
                || step["fallbackOnlyOnQuotaExhaustion"] == true
            {
                break;
            }
            if !self.allowed(&name)
                || !seen.insert(name)
                || !active(combo)
                || !matches!(
                    combo["strategy"].as_str(),
                    None | Some("priority" | "fill-first")
                )
            {
                continue;
            }
            let Some(steps) = combo["models"].as_array() else {
                continue;
            };
            for step in steps.iter().rev() {
                if let Some((name, reference)) = step_target(step) {
                    stack.push((name, reference, step));
                } else if active(step) && step["fallbackOnlyOnQuotaExhaustion"] == true {
                    stack.clear();
                }
            }
        }
        results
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
        if routes.expand(name, available).is_empty() {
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
    if !combo && !routes.aliases.contains_key(model) && !bare_codex(model) {
        return Ok(None);
    }
    let available = entries(runtime, key, true, None).await?;
    let ordered = if combo {
        routes.expand(name, &available)
    } else {
        routes
            .model(model, &available, &Value::Null)
            .into_iter()
            .collect()
    };
    if ordered.is_empty() {
        return Err(AppError::ModelNotFound(model.into()));
    }
    Ok(Some(ordered))
}
