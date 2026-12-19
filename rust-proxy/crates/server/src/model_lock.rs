use crate::error::AppError;
use chrono::{DateTime, TimeDelta, Utc};
use omniroute_core::types::ProviderKind;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::Duration,
};

#[derive(Clone, Copy)]
pub(crate) struct Cooldown {
    pub base: Duration,
    pub max: Duration,
    pub steps: u32,
    pub breaker: crate::breaker::Profile,
}

impl Cooldown {
    pub fn read(settings: &BTreeMap<String, Value>, oauth: bool) -> Self {
        let group = if oauth { "oauth" } else { "apikey" };
        let options = settings
            .get("resilienceSettings")
            .and_then(|s| s.get("connectionCooldown"))
            .and_then(|v| v.get(group));
        let breaker = settings
            .get("resilienceSettings")
            .and_then(|s| s.get("providerBreaker"))
            .and_then(|v| v.get(group));
        let model = settings.get("modelLockout");
        let number = |source: Option<&Value>, name: &str, default| {
            source
                .and_then(|s| s.get(name))
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(default)
        };
        let base = number(options, "baseCooldownMs", if oauth { 5000 } else { 3000 });
        let min = number(model, "baseCooldownMs", 120_000).clamp(5000, 600_000);
        Self {
            breaker: crate::breaker::Profile {
                threshold: number(breaker, "failureThreshold", if oauth { 8 } else { 12 })
                    .clamp(1, 1000) as u32,
                reset: Duration::from_millis(
                    number(breaker, "resetTimeoutMs", if oauth { 60000 } else { 30000 })
                        .clamp(1000, 600000),
                ),
            },
            base: Duration::from_millis(base),
            max: Duration::from_millis(
                number(model, "maxCooldownMs", 1_800_000).clamp(min, 3_600_000),
            ),
            steps: number(options, "maxBackoffSteps", if oauth { 8 } else { 5 }).min(20) as u32,
        }
    }
    pub fn daily_reset(self) -> Duration {
        let now = chrono::Local::now();
        now.date_naive()
            .succ_opt()
            .and_then(|day| day.and_hms_opt(0, 0, 0))
            .and_then(|midnight| midnight.and_local_timezone(chrono::Local).earliest())
            .and_then(|reset| (reset - now).to_std().ok())
            .map_or(self.max, |delay| delay.min(self.max))
    }

    pub fn scaled(self, level: u32) -> Duration {
        self.base
            .saturating_mul(1 << level.min(self.steps))
            .min(self.max)
    }
}

pub fn until(after: Duration) -> DateTime<Utc> {
    TimeDelta::from_std(after)
        .ok()
        .and_then(|d| Utc::now().checked_add_signed(d))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

struct Lock {
    status: u16,
    until: DateTime<Utc>,
    failures: u32,
}

type Key = (ProviderKind, String, String);

#[derive(Default)]
pub(crate) struct ModelLocks(Mutex<HashMap<Key, Lock>>);

impl ModelLocks {
    pub fn filter(
        &self,
        kind: ProviderKind,
        model: &str,
        ids: &mut Vec<(String, i64)>,
    ) -> Result<Option<(u16, DateTime<Utc>)>, AppError> {
        let entries = self.0.lock().map_err(|_| AppError::NotReady)?;
        if entries.is_empty() {
            return Ok(None);
        }
        let now = Utc::now();
        let mut next = None;
        ids.retain(|(id, _)| {
            let Some(entry) = entries
                .get(&(kind, id.clone(), model.to_owned()))
                .filter(|lock| lock.until > now)
            else {
                return true;
            };
            if next.is_none_or(|(_, until)| entry.until < until) {
                next = Some((entry.status, entry.until));
            }
            false
        });
        Ok(next.filter(|_| ids.is_empty()))
    }

    pub fn record(
        &self,
        kind: ProviderKind,
        id: &str,
        model: &str,
        status: u16,
        hint: Option<Duration>,
        policy: Cooldown,
    ) -> Result<(), AppError> {
        let mut entries = self.0.lock().map_err(|_| AppError::NotReady)?;
        let key = (kind, id.to_owned(), model.to_owned());
        let now = Utc::now();
        if entries.len() >= 1000 {
            entries.retain(|_, v| v.until > now);
        }
        let previous = entries
            .get(&key)
            .filter(|lock| now - lock.until <= TimeDelta::minutes(30));
        if previous.is_some_and(|lock| lock.until > now) {
            return Ok(());
        }
        let level = previous.map_or(0, |v| v.failures);
        let delay = hint
            .filter(|v| !v.is_zero())
            .unwrap_or_else(|| policy.scaled(level));
        entries.insert(
            key,
            Lock {
                status,
                until: until(delay),
                failures: level.saturating_add(1),
            },
        );
        Ok(())
    }
}
