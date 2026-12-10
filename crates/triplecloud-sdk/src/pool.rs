//! The endpoint pool of a logical model, and the retry budget of the replica.
//!
//! A call's pool is `tc.endpoints` for its logical model, filtered by `tc.region`, without
//! disabled endpoints and, while others remain, without ejected ones. The choice is weighted power
//! of two choices on remaining quota. The health it judges by, ejections and the quota the adapter
//! reports, belongs to the replica and outlives calls and bundles.

use std::{
    cmp::Ordering,
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use crate::parameters::{Endpoint, RetryBudget};

/// How long the first ejection of an endpoint lasts; each ejection that follows before a success
/// doubles it, up to [`MAX_EJECTION`].
pub const BASE_EJECTION: Duration = Duration::from_secs(5);
/// The longest an endpoint is ejected for.
pub const MAX_EJECTION: Duration = Duration::from_mins(5);
/// The sliding window the retry budget counts successes and retries over.
pub const RETRY_BUDGET_WINDOW: Duration = Duration::from_secs(10);

/// What the provider said of an endpoint's remaining quota, from the rate-limit headers of its
/// last response. A missing pair is unknown and does not count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuotaReport {
    /// Requests left in the provider's current window.
    pub remaining_requests: Option<u64>,
    /// Requests the window allows.
    pub limit_requests: Option<u64>,
    /// Tokens left in the provider's current window.
    pub remaining_tokens: Option<u64>,
    /// Tokens the window allows.
    pub limit_tokens: Option<u64>,
}

impl QuotaReport {
    /// The share of quota left: the smaller of the request and token shares that are known; a
    /// whole quota when neither is.
    fn remaining_share(&self) -> QuotaShare {
        let share = |remaining: Option<u64>, limit: Option<u64>| match (remaining, limit) {
            (Some(remaining), Some(limit)) if limit > 0 => Some(QuotaShare {
                remaining: remaining.min(limit),
                limit,
            }),
            _ => None,
        };
        [
            share(self.remaining_requests, self.limit_requests),
            share(self.remaining_tokens, self.limit_tokens),
        ]
        .into_iter()
        .flatten()
        .fold(QuotaShare::WHOLE, Ord::min)
    }
}

/// A share of quota left, `remaining / limit` with `remaining <= limit` and `limit > 0`, compared
/// exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QuotaShare {
    remaining: u64,
    limit: u64,
}

impl QuotaShare {
    const WHOLE: Self = Self {
        remaining: 1,
        limit: 1,
    };
}

impl Ord for QuotaShare {
    fn cmp(&self, other: &Self) -> Ordering {
        (u128::from(self.remaining) * u128::from(other.limit))
            .cmp(&(u128::from(other.remaining) * u128::from(self.limit)))
    }
}

impl PartialOrd for QuotaShare {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// How a call to an endpoint ended, as the adapter reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointOutcome {
    /// The endpoint answered; its rate-limit headers, read into a report.
    Answered(QuotaReport),
    /// The endpoint answered with this HTTP status, or none for a transport failure.
    Failed(Option<u16>),
}

impl EndpointOutcome {
    /// Whether the outcome ejects the endpoint: a 5xx, a 429, or no answer at all.
    const fn is_ejecting(self) -> bool {
        match self {
            Self::Answered(_) => false,
            Self::Failed(None) => true,
            Self::Failed(Some(status)) => status == 429 || status >= 500,
        }
    }
}

/// Why no endpoint was chosen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PoolError {
    /// The logical model has a pool, but none of its endpoints is enabled, allowed by the
    /// region filter, and weighted above zero.
    #[error("no endpoint of logical model `{0}` is enabled in an allowed region")]
    NoEndpointAvailable(String),
}

/// What the replica knows of one endpoint.
#[derive(Debug, Default)]
struct EndpointState {
    ejected_until: Option<Instant>,
    /// Ejections since the last answer; the next one lasts twice as long.
    ejection_count: u32,
    quota: Option<QuotaReport>,
}

/// The health of every endpoint the replica has used.
#[derive(Debug, Default)]
pub(crate) struct EndpointHealth {
    state_by_endpoint: HashMap<String, EndpointState>,
}

impl EndpointHealth {
    /// Choose among `endpoints`, the pool of `model`, the endpoint for a call at `now`:
    /// endpoints `tried` already by this call are passed over while others remain. `draws` are
    /// two uniform random numbers.
    pub(crate) fn choose<'e>(
        &self,
        model: &str,
        endpoints: &'e [Endpoint],
        regions: &[String],
        tried: &[&str],
        now: Instant,
        draws: [u64; 2],
    ) -> Result<&'e Endpoint, PoolError> {
        let usable: Vec<&Endpoint> = endpoints
            .iter()
            .filter(|endpoint| endpoint.enabled && endpoint.weight > 0)
            .filter(|endpoint| {
                regions.is_empty()
                    || endpoint
                        .region
                        .as_ref()
                        .is_none_or(|region| regions.contains(region))
            })
            .collect();
        // Each narrowing applies only while it leaves an endpoint: ejection never empties a pool,
        // and a retry with nowhere else to go goes back where it was.
        let narrowed = Self::narrow(usable, |endpoint| !self.is_ejected(&endpoint.id, now));
        let candidates = Self::narrow(narrowed, |endpoint| !tried.contains(&endpoint.id.as_str()));
        match candidates.as_slice() {
            [] => Err(PoolError::NoEndpointAvailable(model.to_owned())),
            [only] => Ok(only),
            _ => {
                let first = Self::draw_weighted(&candidates, draws[0], None);
                let second = Self::draw_weighted(&candidates, draws[1], Some(first));
                let share = |index: usize| self.remaining_share(&candidates[index].id);
                Ok(candidates[if share(second) > share(first) {
                    second
                } else {
                    first
                }])
            }
        }
    }

    /// `endpoints` without those `keep` refuses, unless that leaves none.
    fn narrow(endpoints: Vec<&Endpoint>, keep: impl Fn(&Endpoint) -> bool) -> Vec<&Endpoint> {
        if endpoints.iter().any(|endpoint| keep(endpoint)) {
            endpoints
                .into_iter()
                .filter(|endpoint| keep(endpoint))
                .collect()
        } else {
            endpoints
        }
    }

    /// The index of the endpoint `draw` lands on, by weight, among `candidates` without
    /// `excluded`.
    fn draw_weighted(candidates: &[&Endpoint], draw: u64, excluded: Option<usize>) -> usize {
        let weight = |index: usize| {
            if Some(index) == excluded {
                0
            } else {
                u64::from(candidates[index].weight)
            }
        };
        let total: u64 = (0..candidates.len()).map(weight).sum();
        let mut point = draw % total;
        (0..candidates.len())
            .find(|&index| {
                let endpoint_weight = weight(index);
                if point < endpoint_weight {
                    true
                } else {
                    point -= endpoint_weight;
                    false
                }
            })
            .expect("the point lies below the total weight, so some endpoint holds it")
    }

    fn is_ejected(&self, endpoint_id: &str, now: Instant) -> bool {
        self.state_by_endpoint
            .get(endpoint_id)
            .and_then(|state| state.ejected_until)
            .is_some_and(|until| now < until)
    }

    fn remaining_share(&self, endpoint_id: &str) -> QuotaShare {
        self.state_by_endpoint
            .get(endpoint_id)
            .and_then(|state| state.quota)
            .map_or(QuotaShare::WHOLE, |quota| quota.remaining_share())
    }

    /// Take `outcome` of a call to `endpoint_id` at `now`. An answer keeps the quota report and
    /// ends the doubling; an ejecting failure ejects the endpoint.
    pub(crate) fn report(&mut self, endpoint_id: &str, outcome: EndpointOutcome, now: Instant) {
        let state = self
            .state_by_endpoint
            .entry(endpoint_id.to_owned())
            .or_default();
        match outcome {
            EndpointOutcome::Answered(quota) => {
                state.quota = Some(quota);
                state.ejection_count = 0;
                state.ejected_until = None;
            }
            EndpointOutcome::Failed(_) if outcome.is_ejecting() => {
                let ejection = BASE_EJECTION
                    .saturating_mul(2_u32.saturating_pow(state.ejection_count))
                    .min(MAX_EJECTION);
                state.ejected_until = Some(now + ejection);
                state.ejection_count = state.ejection_count.saturating_add(1);
            }
            EndpointOutcome::Failed(_) => {}
        }
    }
}

/// The successes and retries of the last [`RETRY_BUDGET_WINDOW`], whole seconds at a time.
#[derive(Debug)]
pub(crate) struct RetryWindow {
    started_at: Instant,
    /// (second since `started_at`, successes, retries), oldest first.
    counts_by_second: VecDeque<(u64, u64, u64)>,
}

impl RetryWindow {
    pub(crate) const fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            counts_by_second: VecDeque::new(),
        }
    }

    pub(crate) fn record_success(&mut self, now: Instant) {
        self.current_second(now).1 += 1;
    }

    /// Take a retry at `now` if `budget` allows one: the window's retries, this one included,
    /// stay within its share of the window's successes plus the minimum over the window.
    pub(crate) fn try_retry(&mut self, budget: &RetryBudget, now: Instant) -> bool {
        self.current_second(now);
        let (successes, retries) = self.counts_by_second.iter().fold(
            (0, 0),
            |(successes, retries), &(_, second_successes, second_retries)| {
                (successes + second_successes, retries + second_retries)
            },
        );
        // Counts of one window stay far below 2^52, where `f64` starts to lose integers.
        #[allow(clippy::cast_precision_loss)]
        let (successes, retries) = (successes as f64, retries as f64);
        let allowance = budget.ratio.mul_add(
            successes,
            budget.min_retries_per_second * RETRY_BUDGET_WINDOW.as_secs_f64(),
        );
        if retries + 1.0 <= allowance {
            self.current_second(now).2 += 1;
            true
        } else {
            false
        }
    }

    /// The counts of the second `now` falls in, after dropping the seconds the window has left.
    fn current_second(&mut self, now: Instant) -> &mut (u64, u64, u64) {
        let second = now.saturating_duration_since(self.started_at).as_secs();
        let oldest_kept = second.saturating_sub(RETRY_BUDGET_WINDOW.as_secs() - 1);
        while self
            .counts_by_second
            .front()
            .is_some_and(|&(kept, ..)| kept < oldest_kept)
        {
            self.counts_by_second.pop_front();
        }
        if self
            .counts_by_second
            .back()
            .is_none_or(|&(last, ..)| last < second)
        {
            self.counts_by_second.push_back((second, 0, 0));
        }
        self.counts_by_second
            .back_mut()
            .expect("the current second was just pushed or was already last")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(id: &str, weight: u32, region: Option<&str>) -> Endpoint {
        Endpoint {
            id: id.to_owned(),
            weight,
            region: region.map(str::to_owned),
            enabled: true,
        }
    }

    fn quota(remaining: u64, limit: u64) -> EndpointOutcome {
        EndpointOutcome::Answered(QuotaReport {
            remaining_requests: Some(remaining),
            limit_requests: Some(limit),
            ..QuotaReport::default()
        })
    }

    const NO_REGIONS: &[String] = &[];

    /// The ids chosen for draw pairs `(first, second)` over every value below `range`.
    fn tally(
        health: &EndpointHealth,
        endpoints: &[Endpoint],
        regions: &[String],
        tried: &[&str],
        now: Instant,
        range: u64,
    ) -> HashMap<String, u64> {
        let mut chosen = HashMap::new();
        for first in 0..range {
            for second in 0..range {
                let endpoint = health
                    .choose("fast", endpoints, regions, tried, now, [first, second])
                    .unwrap();
                *chosen.entry(endpoint.id.clone()).or_default() += 1;
            }
        }
        chosen
    }

    #[test]
    fn with_no_reports_both_draws_count_and_the_first_wins_ties_so_weights_set_the_share() {
        let now = Instant::now();
        let endpoints = [endpoint("a", 3, None), endpoint("b", 1, None)];

        // Draw values 0..4 cover the total weight once: a holds 0..3 and b holds 3.
        let chosen = tally(
            &EndpointHealth::default(),
            &endpoints,
            NO_REGIONS,
            &[],
            now,
            4,
        );

        // Ties keep the first draw, so the share is the first draw's: 3 of 4 for a.
        assert_eq!(chosen["a"], 12);
        assert_eq!(chosen["b"], 4);
    }

    #[test]
    fn the_draw_with_more_quota_left_wins() {
        let now = Instant::now();
        let endpoints = [endpoint("a", 1, None), endpoint("b", 1, None)];
        let mut health = EndpointHealth::default();
        health.report("a", quota(10, 100), now);
        health.report("b", quota(90, 100), now);

        // The second draw always differs from the first, so every choice compares a with b.
        let chosen = tally(&health, &endpoints, NO_REGIONS, &[], now, 2);

        assert_eq!(chosen.get("a"), None);
        assert_eq!(chosen["b"], 4);
    }

    #[test]
    fn the_remaining_share_is_the_smaller_known_one_and_whole_when_none_is_known() {
        let share = |remaining, limit| QuotaShare { remaining, limit };
        let cases = [
            (QuotaReport::default(), QuotaShare::WHOLE),
            (
                QuotaReport {
                    remaining_requests: Some(50),
                    limit_requests: Some(100),
                    remaining_tokens: Some(10),
                    limit_tokens: Some(100),
                },
                share(10, 100),
            ),
            (
                QuotaReport {
                    remaining_tokens: Some(30),
                    limit_tokens: Some(0),
                    remaining_requests: Some(3),
                    limit_requests: None,
                },
                QuotaShare::WHOLE,
            ),
            (
                QuotaReport {
                    remaining_requests: Some(200),
                    limit_requests: Some(100),
                    ..QuotaReport::default()
                },
                share(100, 100),
            ),
        ];
        for (report, expected) in cases {
            assert_eq!(
                report.remaining_share().cmp(&expected),
                Ordering::Equal,
                "{report:?}"
            );
        }
        // Exact at sizes a double would round: one token apart out of 2^60.
        let limit = 1_u64 << 60;
        assert!(share(limit - 1, limit) < share(limit, limit));
    }

    #[test]
    fn disabled_zero_weight_and_other_region_endpoints_are_never_chosen() {
        let now = Instant::now();
        let mut disabled = endpoint("disabled", 5, None);
        disabled.enabled = false;
        let endpoints = [
            disabled,
            endpoint("zero", 0, None),
            endpoint("west", 5, Some("us-west")),
            endpoint("east", 1, Some("us-east")),
            endpoint("anywhere", 1, None),
        ];
        let regions = ["us-east".to_owned()];

        let chosen = tally(
            &EndpointHealth::default(),
            &endpoints,
            &regions,
            &[],
            now,
            4,
        );

        let mut ids: Vec<_> = chosen.keys().map(String::as_str).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["anywhere", "east"]);
    }

    #[test]
    fn a_pool_with_nothing_usable_is_an_error() {
        let now = Instant::now();
        let endpoints = [
            endpoint("west", 1, Some("us-west")),
            endpoint("zero", 0, None),
        ];

        let error = EndpointHealth::default()
            .choose(
                "fast",
                &endpoints,
                &["us-east".to_owned()],
                &[],
                now,
                [0, 0],
            )
            .unwrap_err();

        assert_eq!(error, PoolError::NoEndpointAvailable("fast".to_owned()));
        assert!(
            EndpointHealth::default()
                .choose("fast", &[], NO_REGIONS, &[], now, [0, 0])
                .is_err()
        );
    }

    #[test]
    fn an_ejected_endpoint_is_passed_over_until_its_time_runs_out_and_doubles_on_repeat() {
        let start = Instant::now();
        let endpoints = [endpoint("a", 1, None), endpoint("b", 1, None)];
        let mut health = EndpointHealth::default();
        let chosen_at = |health: &EndpointHealth, now| {
            tally(health, &endpoints, NO_REGIONS, &[], now, 2)
                .into_keys()
                .collect::<Vec<_>>()
        };

        health.report("a", EndpointOutcome::Failed(Some(503)), start);
        assert_eq!(chosen_at(&health, start), ["b"]);
        assert_eq!(
            chosen_at(
                &health,
                (start + BASE_EJECTION)
                    .checked_sub(Duration::from_millis(1))
                    .unwrap()
            ),
            ["b"]
        );
        assert_eq!(chosen_at(&health, start + BASE_EJECTION).len(), 2);

        // A second failure before any answer ejects for twice as long.
        let again = start + BASE_EJECTION;
        health.report("a", EndpointOutcome::Failed(Some(429)), again);
        assert_eq!(chosen_at(&health, again + BASE_EJECTION), ["b"]);
        assert_eq!(chosen_at(&health, again + BASE_EJECTION * 2).len(), 2);

        // An answer ends the doubling: the next ejection is the base again.
        let recovered = again + BASE_EJECTION * 2;
        health.report("a", quota(1, 1), recovered);
        health.report("a", EndpointOutcome::Failed(None), recovered);
        assert_eq!(chosen_at(&health, recovered + BASE_EJECTION).len(), 2);
    }

    #[test]
    fn ejection_is_capped() {
        let start = Instant::now();
        let endpoints = [endpoint("a", 1, None), endpoint("b", 1, None)];
        let mut health = EndpointHealth::default();
        for _ in 0..40 {
            health.report("a", EndpointOutcome::Failed(Some(500)), start);
        }

        let chosen = tally(
            &health,
            &endpoints,
            NO_REGIONS,
            &[],
            start + MAX_EJECTION,
            2,
        );

        assert_eq!(chosen.len(), 2);
    }

    #[test]
    fn a_client_error_other_than_429_does_not_eject() {
        let now = Instant::now();
        let endpoints = [endpoint("a", 1, None), endpoint("b", 1, None)];
        let mut health = EndpointHealth::default();
        for status in [400, 401, 404, 499] {
            health.report("a", EndpointOutcome::Failed(Some(status)), now);
        }

        assert_eq!(tally(&health, &endpoints, NO_REGIONS, &[], now, 2).len(), 2);
    }

    #[test]
    fn the_last_endpoint_is_never_ejected_out_of_its_pool() {
        let now = Instant::now();
        let endpoints = [endpoint("a", 1, None), endpoint("b", 1, None)];
        let mut health = EndpointHealth::default();
        health.report("a", EndpointOutcome::Failed(Some(500)), now);
        health.report("b", EndpointOutcome::Failed(Some(500)), now);

        assert_eq!(tally(&health, &endpoints, NO_REGIONS, &[], now, 2).len(), 2);
        let alone = [endpoint("a", 1, None)];
        assert_eq!(
            health
                .choose("fast", &alone, NO_REGIONS, &[], now, [0, 0])
                .unwrap()
                .id,
            "a"
        );
    }

    #[test]
    fn a_retry_goes_to_an_endpoint_it_has_not_tried_while_one_remains() {
        let now = Instant::now();
        let endpoints = [endpoint("a", 1, None), endpoint("b", 1, None)];
        let health = EndpointHealth::default();

        assert_eq!(
            tally(&health, &endpoints, NO_REGIONS, &["a"], now, 2)
                .into_keys()
                .collect::<Vec<_>>(),
            ["b"]
        );
        assert_eq!(
            tally(&health, &endpoints, NO_REGIONS, &["a", "b"], now, 2).len(),
            2
        );
    }

    fn budget(ratio: f64, min_retries_per_second: f64) -> RetryBudget {
        RetryBudget {
            ratio,
            min_retries_per_second,
        }
    }

    #[test]
    fn the_budget_allows_its_minimum_then_its_share_of_successes_and_denies_a_storm() {
        let start = Instant::now();
        let mut window = RetryWindow::new(start);
        // A minimum of 0.1 per second over the window allows one retry with no success at all.
        let policy = budget(0.5, 0.1);

        assert!(window.try_retry(&policy, start));
        assert!(!window.try_retry(&policy, start));
        for _ in 0..4 {
            window.record_success(start);
        }
        // 1 (the minimum) + 0.5 * 4 successes = 3 retries in all, 1 of them taken.
        assert!(window.try_retry(&policy, start));
        assert!(window.try_retry(&policy, start));
        let storm = (0..100)
            .filter(|_| window.try_retry(&policy, start))
            .count();
        assert_eq!(storm, 0);
    }

    #[test]
    fn the_budget_forgets_what_left_the_window() {
        let start = Instant::now();
        let mut window = RetryWindow::new(start);
        let policy = budget(0.0, 0.1);
        assert!(window.try_retry(&policy, start));
        let last_second_in = (start + RETRY_BUDGET_WINDOW)
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        assert!(!window.try_retry(&policy, last_second_in));

        assert!(window.try_retry(&policy, start + RETRY_BUDGET_WINDOW));
    }

    #[test]
    fn the_budget_counts_successes_across_the_window() {
        let start = Instant::now();
        let mut window = RetryWindow::new(start);
        let policy = budget(1.0, 0.0);
        window.record_success(start);
        window.record_success(start + Duration::from_secs(5));

        let later = start + Duration::from_secs(9);
        assert!(window.try_retry(&policy, later));
        assert!(window.try_retry(&policy, later));
        assert!(!window.try_retry(&policy, later));
    }
}
