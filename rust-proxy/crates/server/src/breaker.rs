use crate::error::AppError;
use omniroute_core::error::UpstreamError;
use omniroute_core::types::ProviderKind;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub struct Profile {
    pub threshold: u32,
    pub reset: Duration,
}

#[derive(Default)]
struct State {
    failures: u32,
    last_failure: Option<Instant>,
    opens: u32,
    until: Option<Instant>,
    probe: Option<Instant>,
}

impl State {
    fn blocked(&self, now: Instant, profile: Profile) -> Option<Duration> {
        self.probe
            .map(|at| at + profile.reset)
            .or(self.until)
            .filter(|until| *until > now)
            .map(|until| until - now)
    }

    fn settle(
        &mut self,
        start: Instant,
        now: Instant,
        outcome: Outcome,
        profile: Profile,
        dedup: Duration,
    ) {
        if self.until.is_some() && self.probe != Some(start) {
            return;
        }
        let probing = self.probe.take().is_some();
        match outcome {
            Outcome::Success if probing => *self = Self::default(),
            Outcome::Success => {
                self.failures = self.failures.saturating_sub(1);
                self.last_failure = None;
            }
            Outcome::Ignore => (),
            Outcome::Failure => {
                if !probing
                    && self
                        .last_failure
                        .is_some_and(|at| now.duration_since(at) < dedup)
                {
                    return;
                }
                self.failures += 1;
                self.last_failure = Some(now);
                if probing || self.failures >= profile.threshold {
                    self.until = Some(now + profile.reset * (1 << self.opens.min(4)));
                    self.opens += 1;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Success,
    Failure,
    Ignore,
}

type Key = (ProviderKind, Option<String>);
#[derive(Default)]
pub struct Breakers(Mutex<HashMap<Key, State>>);

pub struct Ticket {
    keys: [Key; 2],
    start: Instant,
    profile: Profile,
}

pub(crate) enum Health {
    Closed,
    HalfOpen,
    Open,
}

impl Breakers {
    pub(crate) fn health(&self, provider: ProviderKind) -> Result<Health, AppError> {
        let states = self.0.lock().map_err(|_| AppError::NotReady)?;
        Ok(
            match states.get(&(provider, None)).and_then(|state| state.until) {
                Some(until) if until > Instant::now() => Health::Open,
                Some(_) => Health::HalfOpen,
                None => Health::Closed,
            },
        )
    }

    pub fn acquire(
        &self,
        provider: ProviderKind,
        id: &str,
        profile: Profile,
    ) -> Result<Ticket, AppError> {
        let keys = [(provider, None), (provider, Some(id.to_owned()))];
        let mut states = self.0.lock().map_err(|_| AppError::NotReady)?;
        let start = Instant::now();
        if let Some(after) = keys
            .iter()
            .filter_map(|key| states.get(key)?.blocked(start, profile))
            .max()
        {
            return Err(UpstreamError::Http {
                status: 503,
                class: omniroute_core::error::UpstreamClass::from_status(503),
                message: "upstream circuit open".into(),
                retry_after: Some(after),
                cap_retry_after: false,
            }
            .into());
        }
        for key in &keys {
            if let Some(state) = states.get_mut(key)
                && state.until.is_some()
            {
                state.probe = Some(start);
            }
        }
        Ok(Ticket {
            keys,
            start,
            profile,
        })
    }

    pub fn settle(&self, ticket: Ticket, error: Option<&UpstreamError>) {
        use Outcome::*;
        let outcomes = match error {
            None => [Success, Success],
            Some(UpstreamError::Transport(_)) => [Failure, Ignore],
            Some(UpstreamError::Http {
                status: 408 | 500 | 502 | 503 | 504,
                class,
                ..
            }) if *class != omniroute_core::error::UpstreamClass::ModelCapacity => {
                [Ignore, Failure]
            }
            _ => [Ignore, Ignore],
        };
        let Ok(mut states) = self.0.lock() else {
            return;
        };
        let now = Instant::now();
        for (key, outcome) in ticket.keys.into_iter().zip(outcomes) {
            let dedup = Duration::from_secs(if key.1.is_none() { 10 } else { 5 });
            if matches!(outcome, Failure) {
                states.entry(key).or_default().settle(
                    ticket.start,
                    now,
                    outcome,
                    ticket.profile,
                    dedup,
                );
            } else if let Some(state) = states.get_mut(&key) {
                state.settle(ticket.start, now, outcome, ticket.profile, dedup);
                if state.failures == 0 {
                    states.remove(&key);
                }
            }
        }
    }
}
