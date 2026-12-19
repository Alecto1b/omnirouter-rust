use super::{AppError, BTreeMap, BTreeSet, Order, Target, Value};
use std::{collections::VecDeque, sync::Mutex};

const MAX_COUNTERS: usize = 500;

#[derive(Default)]
pub(crate) struct Rotations(Mutex<VecDeque<Counter>>);

struct Counter {
    combo: String,
    weighted: bool,
    next: usize,
    sticky: Option<(String, usize)>,
}

#[derive(PartialEq)]
pub(crate) struct Served {
    combo: String,
    weighted: bool,
    key: String,
    index: usize,
    limit: usize,
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
        .unwrap_or_default()
}

fn limit(weighted: bool, config: &Value, settings: &BTreeMap<String, Value>) -> usize {
    let field = if weighted {
        "stickyWeightedLimit"
    } else {
        "stickyRoundRobinLimit"
    };
    let configured = config.get(field).filter(|v| !v.is_null()).or_else(|| {
        settings
            .get("comboDefaults")?
            .get(field)
            .filter(|v| !v.is_null())
    });
    let value = if weighted {
        configured
    } else {
        configured
            .or_else(|| {
                settings
                    .get("comboStickyRoundRobinLimit")
                    .filter(|v| !v.is_null())
            })
            .or_else(|| settings.get(field))
    };
    value.map_or(if weighted { 1 } else { 3 }, |v| {
        number(v).clamp(1.0, 1000.0) as usize
    })
}

fn key(step: &Value, target: &Target, weighted: bool) -> String {
    let id = step["id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map_or_else(
            || {
                let seed = step
                    .as_str()
                    .or_else(|| step["model"].as_str())
                    .or_else(|| step["comboName"].as_str())
                    .unwrap_or_default();
                format!("{}:{seed}", target.group)
            },
            |id| format!("id:{id}"),
        );
    if weighted {
        id
    } else {
        format!("{id}\n{}\n{:?}", target.model, target.connections)
    }
}

struct Group {
    index: usize,
    weight: f64,
}

fn pick(groups: &[Group], draw: f64) -> usize {
    let total: f64 = groups.iter().map(|g| g.weight).sum();
    if total == 0.0 {
        return groups[(draw * groups.len() as f64) as usize].index;
    }
    let mut remaining = draw * total;
    for group in groups {
        remaining -= group.weight;
        if remaining <= 0.0 && group.weight > 0.0 {
            return group.index;
        }
    }
    groups[groups.len() - 1].index
}

pub(super) fn tier_order(combo: &Value) -> BTreeMap<&str, usize> {
    let config = &combo["config"]["compositeTiers"];
    let mut ranks = BTreeMap::new();
    let (Some(default), Some(tiers)) =
        (config["defaultTier"].as_str(), config["tiers"].as_object())
    else {
        return ranks;
    };
    if default.trim().is_empty() {
        return ranks;
    }
    let mut visited = BTreeSet::new();
    let mut next = Some(default.trim());
    fn step_id(tier: &Value) -> Option<&str> {
        tier["stepId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }
    while let Some(name) = next
        && visited.insert(name)
        && let Some(tier) = tiers.get(name)
        && let Some(id) = step_id(tier)
    {
        let rank = ranks.len();
        ranks.entry(id).or_insert(rank);
        next = tier["fallbackTier"].as_str().map(str::trim);
    }
    for id in tiers.values().filter_map(step_id) {
        let rank = ranks.len();
        ranks.entry(id).or_insert(rank);
    }
    ranks
}

fn weighted_order(targets: &mut [Target], combo: &Value, pinned: Option<usize>) {
    let steps = &combo["models"];
    let mut groups: Vec<_> = targets
        .chunk_by(|a, b| a.group == b.group)
        .map(|chunk| {
            let index = chunk[0].group;
            Group {
                index,
                weight: number(&steps[index]["weight"]).clamp(0.0, 100.0),
            }
        })
        .collect();
    let selected = pinned.map(|i| targets[i].group).unwrap_or_else(|| {
        let bits = uuid::Uuid::new_v4().as_u128() & ((1 << 53) - 1);
        pick(&groups, bits as f64 / (1_u64 << 53) as f64)
    });
    if tier_order(combo).is_empty() {
        groups.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    }
    let mut ranks = vec![0; steps.as_array().map_or(0, Vec::len)];
    for (rank, group) in groups.iter().enumerate() {
        ranks[group.index] = if group.index == selected { 0 } else { rank + 1 };
    }
    targets.sort_by_key(|t| ranks[t.group]);
}

impl Rotations {
    pub(super) fn order(
        &self,
        name: &str,
        order: Order,
        combo: &Value,
        settings: &BTreeMap<String, Value>,
        targets: &mut [Target],
    ) -> Result<(), AppError> {
        let weighted = order == Order::Weighted;
        let limit = limit(weighted, &combo["config"], settings);
        let steps = &combo["models"];
        if weighted && limit == 1 {
            self.0
                .lock()
                .map_err(|_| AppError::NotReady)?
                .retain(|c| !c.weighted || c.combo != name);
            weighted_order(targets, combo, None);
            return Ok(());
        }
        for (index, target) in targets.iter_mut().enumerate() {
            target.rotation = Some(Served {
                combo: name.into(),
                weighted,
                index,
                limit,
                key: key(&steps[target.group], target, weighted),
            });
        }
        let mut counters = self.0.lock().map_err(|_| AppError::NotReady)?;
        let position = counters
            .iter()
            .position(|c| c.combo == name && c.weighted == weighted)
            .unwrap_or_else(|| {
                if counters.len() >= MAX_COUNTERS {
                    counters.pop_front();
                }
                counters.push_back(Counter {
                    combo: name.into(),
                    weighted,
                    next: 0,
                    sticky: None,
                });
                counters.len() - 1
            });
        let counter = &mut counters[position];
        let pinned = counter.sticky.as_ref().and_then(|(id, count)| {
            if *count >= limit {
                return None;
            }
            targets
                .iter()
                .position(|t| t.rotation.as_ref().is_some_and(|s| s.key == *id))
        });
        if pinned.is_none() {
            counter.sticky = None;
        }
        let start = pinned.unwrap_or(counter.next % targets.len());
        if limit == 1 {
            counter.next += 1;
        }
        drop(counters);
        if weighted {
            weighted_order(targets, combo, pinned);
        } else {
            targets.rotate_left(start);
        }
        Ok(())
    }

    pub(crate) fn success(&self, served: Served) {
        let Ok(mut counters) = self.0.lock() else {
            return;
        };
        let Some(counter) = counters
            .iter_mut()
            .find(|c| c.combo == served.combo && c.weighted == served.weighted)
        else {
            return;
        };
        let count = counter
            .sticky
            .as_ref()
            .filter(|(id, _)| *id == served.key)
            .map_or(1, |(_, n)| n + 1);
        if count < served.limit {
            counter.sticky = Some((served.key, count));
        } else {
            counter.sticky = None;
            if !served.weighted {
                counter.next = served.index + 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn weighted_draw_boundaries_and_uniform_zero_weights() {
        let draws = [0.01, 0.1, 0.11, 0.3, 0.31, 0.99];
        for (weights, expected) in [
            ([10., 20., 70., 0.], [0, 0, 1, 1, 2, 2]),
            ([0.; 4], [0, 0, 0, 1, 1, 3]),
        ] {
            let groups = std::array::from_fn::<_, 4, _>(|index| Group {
                index,
                weight: weights[index],
            });
            assert_eq!(draws.map(|draw| pick(&groups, draw)), expected);
        }
    }

    #[test]
    fn weighted_fallback_sorts_by_weight_unless_tiers_supply_the_order() {
        let mut combo = json!({"models":[{"weight":10},{"weight":20},{"weight":70},{"weight":0}]});
        for expected in [[1, 2, 0, 3], [1, 0, 2, 3]] {
            let mut targets = [0, 1, 2, 3].map(|group| Target {
                model: group.to_string(),
                execution_key: None,
                group,
                connections: vec![],
                protected: false,
                rotation: None,
            });
            weighted_order(&mut targets, &combo, Some(1));
            assert_eq!(targets.map(|t| t.group), expected);
            combo["config"] = json!({"compositeTiers":{"defaultTier":"high","tiers":{"high":{"stepId":"first"}}}});
        }
    }
}
