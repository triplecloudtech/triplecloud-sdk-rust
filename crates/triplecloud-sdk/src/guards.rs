//! Run guards, from `tc.guards`, and the cost they count.
//!
//! The guards are the steps of a trace, the retries of one call, the cost of a trace, and the
//! cost of one agent on the replica over the last hour. A tripped guard refuses the next call,
//! or retry, with an error naming it.
//!
//! Cost comes from the usage a call reports and `tc.prices`; a model with no price costs nothing.

use std::{
    collections::HashMap,
    fmt,
    time::{Duration, Instant},
};

use crate::parameters::ModelPrice;

/// How far back the hourly cost of an agent reaches.
pub const HOURLY_COST_WINDOW: Duration = Duration::from_hours(1);
/// The hourly cost is kept per minute: a call's cost leaves the window within a minute of the
/// hour passing.
const HOURLY_COST_SLOT: Duration = Duration::from_mins(1);
const HOURLY_COST_SLOTS: usize = 60;

/// A run guard of `tc.guards`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Guard {
    /// `max_steps`: LLM calls per trace.
    Steps,
    /// `max_retries_per_call`: retries of one call.
    RetriesPerCall,
    /// `max_run_cost_usd`: the cost of one trace.
    RunCost,
    /// `max_hourly_cost_usd`: the cost of one agent on the replica over the last hour.
    HourlyCost,
}

impl Guard {
    /// The guard's name in `tc.guards`, and the value of `tc.guard.tripped`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Steps => "max_steps",
            Self::RetriesPerCall => "max_retries_per_call",
            Self::RunCost => "max_run_cost_usd",
            Self::HourlyCost => "max_hourly_cost_usd",
        }
    }
}

impl fmt::Display for Guard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The token usage a provider reported for one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    provider_model: String,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
}

impl Usage {
    /// `input_tokens` counts the input tokens not read from the provider's cache; those that were
    /// are set apart with [`Self::with_cached_input_tokens`]. `provider_model` is the model the
    /// provider names, the key of `tc.prices`.
    pub fn new(provider_model: impl Into<String>, input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            provider_model: provider_model.into(),
            input_tokens,
            cached_input_tokens: 0,
            output_tokens,
        }
    }

    /// The input tokens read from the provider's cache.
    #[must_use]
    pub const fn with_cached_input_tokens(mut self, cached_input_tokens: u64) -> Self {
        self.cached_input_tokens = cached_input_tokens;
        self
    }

    /// The model the provider names.
    pub fn provider_model(&self) -> &str {
        &self.provider_model
    }

    /// Every token of the call, cached or not, as its token bucket counts them.
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.output_tokens)
    }

    /// The cost of the usage at `price`, in US dollars. Cached input tokens cost as input when
    /// the price sets no price of their own.
    pub fn cost_usd(&self, price: &ModelPrice) -> f64 {
        let cached_price = price
            .cached_input_usd_per_million
            .unwrap_or(price.input_usd_per_million);
        // Token counts of one call stay far below 2^52, where `f64` starts to lose integers.
        #[allow(clippy::cast_precision_loss)]
        let (input, cached, output) = (
            self.input_tokens as f64,
            self.cached_input_tokens as f64,
            self.output_tokens as f64,
        );
        input.mul_add(
            price.input_usd_per_million,
            cached.mul_add(cached_price, output * price.output_usd_per_million),
        ) / 1_000_000.0
    }
}

/// The cost of each agent on the replica over the last [`HOURLY_COST_WINDOW`], kept per minute.
#[derive(Debug)]
pub(crate) struct HourlyCost {
    started_at: Instant,
    /// Config name → (minute since `started_at`, cost of that minute) per slot. A slot whose
    /// minute left the window counts nothing.
    slots_by_config: HashMap<String, [(u64, f64); HOURLY_COST_SLOTS]>,
}

impl HourlyCost {
    pub(crate) fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            slots_by_config: HashMap::new(),
        }
    }

    pub(crate) fn add(&mut self, config: &str, cost_usd: f64, now: Instant) {
        let minute = self.minute_of(now);
        if !self.slots_by_config.contains_key(config) {
            self.slots_by_config
                .insert(config.to_owned(), [(0, 0.0); HOURLY_COST_SLOTS]);
        }
        let slots = self
            .slots_by_config
            .get_mut(config)
            .expect("the config's slots were just inserted or were there");
        let slot = &mut slots[Self::slot_of(minute)];
        if slot.0 == minute {
            slot.1 += cost_usd;
        } else {
            *slot = (minute, cost_usd);
        }
    }

    /// The cost of `config` over the window that ends at `now`.
    pub(crate) fn total(&self, config: &str, now: Instant) -> f64 {
        let minute = self.minute_of(now);
        let oldest_kept = minute.saturating_sub(HOURLY_COST_SLOTS as u64 - 1);
        self.slots_by_config.get(config).map_or(0.0, |slots| {
            slots
                .iter()
                .filter(|(slot_minute, _)| (oldest_kept..=minute).contains(slot_minute))
                .map(|(_, cost_usd)| cost_usd)
                .sum()
        })
    }

    fn minute_of(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started_at).as_secs() / HOURLY_COST_SLOT.as_secs()
    }

    const fn slot_of(minute: u64) -> usize {
        // The remainder is below the slot count, so it fits a `usize`.
        #[allow(clippy::cast_possible_truncation)]
        let slot = (minute % HOURLY_COST_SLOTS as u64) as usize;
        slot
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::*;

    fn price(input: f64, output: f64, cached_input: Option<f64>) -> ModelPrice {
        ModelPrice {
            input_usd_per_million: input,
            output_usd_per_million: output,
            cached_input_usd_per_million: cached_input,
        }
    }

    #[test]
    fn usage_is_priced_per_million_tokens_with_cached_input_apart() {
        let usage = Usage::new("gpt-x", 1_000_000, 500_000).with_cached_input_tokens(2_000_000);

        assert_eq!(usage.cost_usd(&price(2.0, 8.0, Some(0.5))), 2.0 + 1.0 + 4.0);
        assert_eq!(usage.cost_usd(&price(2.0, 8.0, None)), 2.0 + 4.0 + 4.0);
        assert_eq!(usage.total_tokens(), 3_500_000);
    }

    #[test]
    fn the_hourly_cost_sums_an_agents_last_hour_and_forgets_what_left_it() {
        let start = Instant::now();
        let mut hourly = HourlyCost::new(start);
        hourly.add("support-agent", 1.0, start);
        hourly.add("support-agent", 2.0, start + Duration::from_secs(30));
        hourly.add("support-agent", 4.0, start + Duration::from_mins(30));
        hourly.add("billing-agent", 8.0, start);

        assert_eq!(
            hourly.total("support-agent", start + Duration::from_mins(30)),
            7.0
        );
        assert_eq!(hourly.total("billing-agent", start), 8.0);
        assert_eq!(hourly.total("unknown-agent", start), 0.0);
        let last_minute_in = (start + HOURLY_COST_WINDOW)
            .checked_sub(Duration::from_secs(1))
            .unwrap();
        assert_eq!(hourly.total("support-agent", last_minute_in), 7.0);
        assert_eq!(
            hourly.total("support-agent", start + HOURLY_COST_WINDOW),
            4.0
        );

        // The slot of minute 0 is reused at minute 60 and starts from nothing.
        hourly.add("support-agent", 16.0, start + HOURLY_COST_WINDOW);
        assert_eq!(
            hourly.total("support-agent", start + HOURLY_COST_WINDOW),
            20.0
        );
        assert_eq!(
            hourly.total("support-agent", start + 2 * HOURLY_COST_WINDOW),
            0.0
        );
    }
}
