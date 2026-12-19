use super::{AppError, Target, Value};
use crate::breaker::{Breakers, Health};
use omniroute_core::types::ProviderKind;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_COMBOS: usize = 500;
const TTL: Duration = Duration::from_secs(3600);

pub(super) fn step_key(path: &str, step: &Value, index: usize, name: &str) -> String {
    if let Some(id) = step["id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return format!("{path}>{id}");
    }
    let pin = step["connectionId"].as_str().unwrap_or_default();
    format!("{path}>{index}:{name}:{pin}")
}

#[derive(Default)]
pub(crate) struct Metrics(Mutex<HashMap<String, Combo>>);

struct Combo {
    last_used: Instant,
    requests: HashMap<String, u64>,
    models: HashMap<String, Stats>,
}

#[derive(Default, Clone, Copy)]
struct Stats {
    requests: u64,
    successes: u64,
    latency_ms: u64,
}

impl Stats {
    fn score(self, health: Health) -> f64 {
        let penalty = match health {
            Health::Open => return f64::NEG_INFINITY,
            Health::HalfOpen => 0.25,
            Health::Closed => 0.0,
        };
        if self.requests == 0 {
            return 0.75 - penalty;
        }
        let rate = (self.successes as f64 * 100.0 / self.requests as f64).round();
        let latency = (self.latency_ms as f64 / self.requests as f64).round();
        let speed = if latency > 0.0 {
            1.0 / (latency + 10.0).log10()
        } else {
            0.25
        };
        rate / 100.0 + speed - penalty
    }
}

impl Metrics {
    pub(crate) fn record(
        &self,
        name: &str,
        key: String,
        model: &str,
        success: bool,
        latency: Duration,
    ) {
        let Ok(mut all) = self.0.lock() else {
            return;
        };
        let now = Instant::now();
        if all.len() >= MAX_COMBOS
            && !all.contains_key(name)
            && let Some(oldest) = all
                .iter()
                .min_by_key(|(_, c)| c.last_used)
                .map(|(k, _)| k.clone())
        {
            all.remove(&oldest);
        }
        let combo = all.entry(name.to_owned()).or_insert_with(|| Combo {
            last_used: now,
            requests: HashMap::new(),
            models: HashMap::new(),
        });
        if now.duration_since(combo.last_used) > TTL {
            combo.requests.clear();
            combo.models.clear();
        }
        combo.last_used = now;
        *combo.requests.entry(key).or_default() += 1;
        let stats = combo.models.entry(model.to_owned()).or_default();
        stats.requests += 1;
        stats.successes += u64::from(success);
        stats.latency_ms += latency.as_millis() as u64;
    }

    pub(super) fn least_used(&self, name: &str, targets: &mut [Target]) -> Result<(), AppError> {
        let all = self.0.lock().map_err(|_| AppError::NotReady)?;
        if let Some(combo) = all.get(name).filter(|c| c.last_used.elapsed() <= TTL) {
            targets.sort_by_cached_key(|target| {
                target
                    .execution_key
                    .as_ref()
                    .and_then(|key| combo.requests.get(key))
                    .copied()
                    .unwrap_or_default()
            });
        }
        Ok(())
    }

    pub(super) fn power_of_two(
        &self,
        name: &str,
        targets: &mut [Target],
        breakers: &Breakers,
    ) -> Result<(), AppError> {
        if targets.len() < 2 {
            return Ok(());
        }
        let draw = uuid::Uuid::new_v4().as_u128();
        let first = draw as usize % targets.len();
        let other = (draw >> 64) as usize % (targets.len() - 1);
        let second = other + usize::from(other >= first);
        let stats = {
            let all = self.0.lock().map_err(|_| AppError::NotReady)?;
            let combo = all.get(name).filter(|c| c.last_used.elapsed() <= TTL);
            [first, second].map(|i| {
                combo
                    .and_then(|c| c.models.get(&targets[i].model))
                    .copied()
                    .unwrap_or_default()
            })
        };
        let score = |i: usize, stats: Stats| -> Result<f64, AppError> {
            let kind = targets[i]
                .model
                .split_once('/')
                .and_then(|(prefix, _)| ProviderKind::from_model_prefix(prefix))
                .ok_or(AppError::NotReady)?;
            Ok(stats.score(breakers.health(kind)?))
        };
        let selected = if score(second, stats[1])? > score(first, stats[0])? {
            second
        } else {
            first
        };
        targets[..=selected].rotate_right(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_of_two_rounds_metrics_before_scoring_and_penalizes_probes() {
        let a = Stats {
            requests: 3,
            successes: 1,
            latency_ms: 380,
        };
        let b = Stats {
            requests: 20,
            successes: 19,
            latency_ms: 14600,
        };
        for (stats, expected) in [
            (a, 0.7980069146012955),
            (b, 1.2985253537116763),
            (Stats::default(), 0.75),
        ] {
            assert!((stats.score(Health::Closed) - expected).abs() < 1e-12);
            assert!((stats.score(Health::HalfOpen) - (expected - 0.25)).abs() < 1e-12);
            assert_eq!(stats.score(Health::Open), f64::NEG_INFINITY);
        }
    }
}
