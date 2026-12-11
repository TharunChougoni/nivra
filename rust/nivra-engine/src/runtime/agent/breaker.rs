//! One circuit breaker per model provider, shared by every lane. A turn
//! that ends on a usage limit, quota or rate limit parks that provider: lanes
//! whose primary is parked run on their fallback model, or wait until the
//! breaker resets. A success on the provider closes it.
use super::{LaneSettings, ModelSpec};
use std::collections::BTreeMap;

const FIRST_COOLDOWN_MS: i64 = 60_000;
const MAX_COOLDOWN_MS: i64 = 30 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Trip {
    until_ms: i64,
    trips: u32,
}

/// Which model a lane's next turn runs on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Route {
    Primary,
    /// The primary's provider is parked: the fallback carries the turn.
    Fallback(ModelSpec),
    /// Every model the lane may use is parked until then.
    Parked(i64),
}

#[derive(Default)]
pub(crate) struct Breaker {
    open: BTreeMap<String, Trip>,
}

/// Whether a provider error reads as a usage limit, quota or rate limit. It
/// mirrors the agent's own `QUOTA` classifier in `agent/src/fallback.ts`.
pub(crate) fn is_quota(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    let squashed: String = text.chars().filter(char::is_ascii_alphanumeric).collect();
    [
        "usagelimit",
        "quota",
        "ratelimit",
        "toomanyrequests",
        "outofbudget",
        "billing",
        "resourceexhausted",
    ]
    .iter()
    .any(|needle| squashed.contains(needle))
        || text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "429")
}

impl Breaker {
    /// Park `provider` after a quota error; each trip in a row doubles the
    /// wait. Returns when it resets.
    pub(crate) fn trip(&mut self, provider: &str, now: i64) -> i64 {
        let trips = self.open.get(provider).map_or(0, |trip| trip.trips) + 1;
        let cooldown = FIRST_COOLDOWN_MS
            .saturating_mul(1 << trips.saturating_sub(1).min(10))
            .min(MAX_COOLDOWN_MS);
        let until_ms = now.saturating_add(cooldown);
        self.open
            .insert(provider.to_owned(), Trip { until_ms, trips });
        until_ms
    }

    /// A turn on `provider` succeeded: it is no longer parked.
    pub(crate) fn close(&mut self, provider: &str) {
        self.open.remove(provider);
    }

    fn parked_until(&self, provider: &str, now: i64) -> Option<i64> {
        self.open
            .get(provider)
            .map(|trip| trip.until_ms)
            .filter(|until| *until > now)
    }

    pub(crate) fn route(&self, lane: &LaneSettings, now: i64) -> Route {
        let Some(primary) = self.parked_until(&lane.model.provider, now) else {
            return Route::Primary;
        };
        match &lane.fallback {
            Some(fallback) => match self.parked_until(&fallback.provider, now) {
                None => Route::Fallback(fallback.clone()),
                Some(until) => Route::Parked(primary.min(until)),
            },
            None => Route::Parked(primary),
        }
    }

    /// Providers parked now, with when each resets, for the status view.
    pub(crate) fn parked(&self, now: i64) -> BTreeMap<&str, i64> {
        self.open
            .iter()
            .filter(|(_, trip)| trip.until_ms > now)
            .map(|(provider, trip)| (provider.as_str(), trip.until_ms))
            .collect()
    }
}
