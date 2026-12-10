//! Token buckets: one per logical model and priority class, sized from `tc.rate_limits` until M5
//! leases replace them.
//!
//! A call takes its estimated tokens and one request before it starts and settles the difference
//! from the usage it reports after. A call that cannot take is refused at once; the adapter
//! decides whether to wait.

use std::{
    collections::HashMap,
    fmt,
    time::{Duration, Instant},
};

use crate::parameters::RateLimit;

/// A bucket counts in this many parts of a token or request, so that a bucket of `n` per minute
/// gains exactly `n` parts each nanosecond and refills without rounding.
const PARTS_PER_UNIT: i128 = 60_000_000_000;

/// Which limit of a class refused a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// Tokens per minute.
    Tokens,
    /// Requests per minute.
    Requests,
}

impl LimitKind {
    /// The name of the limit in `tc.rate_limits`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tokens => "tokens_per_minute",
            Self::Requests => "requests_per_minute",
        }
    }
}

impl fmt::Display for LimitKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A call the token bucket of its class refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{model}/{priority} has no room under its {limit} for this call")]
pub struct RateLimited {
    model: String,
    priority: String,
    limit: LimitKind,
    retry_after: Option<Duration>,
}

impl RateLimited {
    pub(crate) const fn new(
        model: String,
        priority: String,
        limit: LimitKind,
        retry_after: Option<Duration>,
    ) -> Self {
        Self {
            model,
            priority,
            limit,
            retry_after,
        }
    }

    /// The logical model of the call.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The priority class of the call.
    pub fn priority(&self) -> &str {
        &self.priority
    }

    /// The limit that refused it.
    pub const fn limit(&self) -> LimitKind {
        self.limit
    }

    /// How long until the bucket holds what the call asked for, if nothing else takes from it;
    /// `None` when the call asks for more than the whole limit, which no wait helps.
    pub const fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

/// What a call took from its bucket, to settle once its usage is known.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "settle the grant with the tokens the call used"]
pub struct CapacityGrant {
    model: String,
    priority: String,
    estimated_tokens: u64,
}

impl CapacityGrant {
    pub(crate) const fn new(model: String, priority: String, estimated_tokens: u64) -> Self {
        Self {
            model,
            priority,
            estimated_tokens,
        }
    }

    /// The tokens the call took before it started.
    pub const fn estimated_tokens(&self) -> u64 {
        self.estimated_tokens
    }
}

/// One limit of one class.
#[derive(Debug, Clone)]
struct Bucket {
    per_minute: u64,
    /// In [`PARTS_PER_UNIT`]. Below zero when calls used more than they took: later calls wait
    /// out the debt.
    level: i128,
    refilled_at: Instant,
}

impl Bucket {
    fn full(per_minute: u64, now: Instant) -> Self {
        Self {
            per_minute,
            level: Self::capacity_of(per_minute),
            refilled_at: now,
        }
    }

    fn capacity_of(per_minute: u64) -> i128 {
        i128::from(per_minute) * PARTS_PER_UNIT
    }

    /// Add what the bucket gained since it was last refilled, at its old size, and resize it to
    /// `per_minute`: a smaller limit cuts what the bucket holds down to it.
    fn refill(&mut self, per_minute: u64, now: Instant) {
        let elapsed = now.saturating_duration_since(self.refilled_at).as_nanos();
        let gained = i128::try_from(elapsed)
            .unwrap_or(i128::MAX)
            .saturating_mul(i128::from(self.per_minute));
        self.per_minute = per_minute;
        self.level = self
            .level
            .saturating_add(gained)
            .min(Self::capacity_of(per_minute));
        self.refilled_at = self.refilled_at.max(now);
    }

    /// `Ok` when the bucket holds `amount`; else how long until it does, `None` for never.
    fn wait_for(&self, amount: u64) -> Result<(), Option<Duration>> {
        if amount > self.per_minute {
            return Err(None);
        }
        let missing = i128::from(amount) * PARTS_PER_UNIT - self.level;
        if missing <= 0 {
            return Ok(());
        }
        // `amount <= per_minute` makes `per_minute` non-zero here.
        let per_nanosecond = i128::from(self.per_minute);
        let nanoseconds = (missing + per_nanosecond - 1) / per_nanosecond;
        Err(Some(Duration::from_nanos(
            u64::try_from(nanoseconds).unwrap_or(u64::MAX),
        )))
    }

    fn take(&mut self, amount: u64) {
        self.level -= i128::from(amount) * PARTS_PER_UNIT;
    }

    /// Give back `returned` units, or take `-returned` more. What passes the capacity is cut at
    /// the next refill, which every read of the level follows.
    const fn adjust(&mut self, returned: i128) {
        self.level = self
            .level
            .saturating_add(returned.saturating_mul(PARTS_PER_UNIT));
    }
}

/// The buckets of one class; a limit the bundle does not set has none.
#[derive(Debug, Clone, Default)]
struct ClassBuckets {
    tokens: Option<Bucket>,
    requests: Option<Bucket>,
}

impl ClassBuckets {
    /// Bring `bucket` to `per_minute`: a new limit starts full, a removed one is dropped.
    fn resize(bucket: &mut Option<Bucket>, per_minute: Option<u64>, now: Instant) {
        *bucket = match (bucket.take(), per_minute) {
            (_, None) => None,
            (None, Some(per_minute)) => Some(Bucket::full(per_minute, now)),
            (Some(mut kept), Some(per_minute)) => {
                kept.refill(per_minute, now);
                Some(kept)
            }
        };
    }
}

/// The token buckets of the replica.
#[derive(Debug, Default)]
pub(crate) struct RateBuckets {
    classes_by_model: HashMap<String, HashMap<String, ClassBuckets>>,
}

impl RateBuckets {
    /// Take one request and `estimated_tokens` from the class of `model` and `priority`, sized
    /// by `limit`, or nothing when it has no room for either; no limit takes nothing and allows.
    ///
    /// # Errors
    ///
    /// The limit that refused, and how long until it has room; the longer wait when both lack it.
    pub(crate) fn take(
        &mut self,
        model: &str,
        priority: &str,
        limit: Option<&RateLimit>,
        estimated_tokens: u64,
        now: Instant,
    ) -> Result<(), (LimitKind, Option<Duration>)> {
        let limit = limit.filter(|limit| {
            limit.tokens_per_minute.is_some() || limit.requests_per_minute.is_some()
        });
        let Some(limit) = limit else {
            if let Some(classes) = self.classes_by_model.get_mut(model) {
                classes.remove(priority);
            }
            return Ok(());
        };
        let class = self.class_mut(model, priority);
        ClassBuckets::resize(&mut class.tokens, limit.tokens_per_minute, now);
        ClassBuckets::resize(&mut class.requests, limit.requests_per_minute, now);
        let token_wait = class
            .tokens
            .as_ref()
            .map_or(Ok(()), |bucket| bucket.wait_for(estimated_tokens));
        let request_wait = class
            .requests
            .as_ref()
            .map_or(Ok(()), |bucket| bucket.wait_for(1));
        match (token_wait, request_wait) {
            (Ok(()), Ok(())) => {
                if let Some(bucket) = &mut class.tokens {
                    bucket.take(estimated_tokens);
                }
                if let Some(bucket) = &mut class.requests {
                    bucket.take(1);
                }
                Ok(())
            }
            (Err(wait), Ok(())) => Err((LimitKind::Tokens, wait)),
            (Ok(()), Err(wait)) => Err((LimitKind::Requests, wait)),
            (Err(token_wait), Err(request_wait)) => {
                // `None`, never, is the longest wait of all.
                let is_tokens_longer = match (token_wait, request_wait) {
                    (None, _) => true,
                    (Some(_), None) => false,
                    (Some(tokens), Some(requests)) => tokens >= requests,
                };
                if is_tokens_longer {
                    Err((LimitKind::Tokens, token_wait))
                } else {
                    Err((LimitKind::Requests, request_wait))
                }
            }
        }
    }

    /// Settle `grant` against the `used_tokens` the call reported: what it did not use goes back,
    /// what it used past its estimate is taken, into debt if the bucket is short.
    pub(crate) fn settle(&mut self, grant: CapacityGrant, used_tokens: u64, now: Instant) {
        let CapacityGrant {
            model,
            priority,
            estimated_tokens,
        } = grant;
        let Some(bucket) = self
            .classes_by_model
            .get_mut(&model)
            .and_then(|classes| classes.get_mut(&priority))
            .and_then(|class| class.tokens.as_mut())
        else {
            return;
        };
        bucket.refill(bucket.per_minute, now);
        bucket.adjust(i128::from(estimated_tokens) - i128::from(used_tokens));
    }

    fn class_mut(&mut self, model: &str, priority: &str) -> &mut ClassBuckets {
        // Looked up by `&str` first, so a call of a known class allocates nothing.
        if !self.classes_by_model.contains_key(model) {
            self.classes_by_model
                .insert(model.to_owned(), HashMap::new());
        }
        let classes = self
            .classes_by_model
            .get_mut(model)
            .expect("the model's classes were just inserted or were there");
        if !classes.contains_key(priority) {
            classes.insert(priority.to_owned(), ClassBuckets::default());
        }
        classes
            .get_mut(priority)
            .expect("the class was just inserted or was there")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_mins(1);

    fn limit(tokens_per_minute: Option<u64>, requests_per_minute: Option<u64>) -> RateLimit {
        RateLimit {
            tokens_per_minute,
            requests_per_minute,
        }
    }

    fn grant(estimated_tokens: u64) -> CapacityGrant {
        CapacityGrant::new(
            "fast".to_owned(),
            "interactive".to_owned(),
            estimated_tokens,
        )
    }

    #[test]
    fn a_bucket_refuses_when_empty_and_refills_with_time() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let tokens = limit(Some(600), None);

        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 500, start),
            Ok(())
        );
        // 100 left; 200 more need 100 more, which 600 per minute refill in 10 seconds.
        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 200, start),
            Err((LimitKind::Tokens, Some(Duration::from_secs(10))))
        );
        let almost = (start + Duration::from_secs(10))
            .checked_sub(Duration::from_nanos(1))
            .unwrap();
        assert!(
            buckets
                .take("fast", "interactive", Some(&tokens), 200, almost)
                .is_err()
        );
        assert_eq!(
            buckets.take(
                "fast",
                "interactive",
                Some(&tokens),
                200,
                start + Duration::from_secs(10)
            ),
            Ok(())
        );
    }

    #[test]
    fn a_full_bucket_holds_no_more_than_its_limit() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let tokens = limit(Some(100), None);
        let later = start + 10 * MINUTE;

        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 100, later),
            Ok(())
        );
        assert!(
            buckets
                .take("fast", "interactive", Some(&tokens), 1, later)
                .is_err()
        );
    }

    #[test]
    fn a_call_larger_than_the_limit_never_fits() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();

        assert_eq!(
            buckets.take(
                "fast",
                "interactive",
                Some(&limit(Some(100), None)),
                101,
                start
            ),
            Err((LimitKind::Tokens, None))
        );
        assert_eq!(
            buckets.take("fast", "batch", Some(&limit(None, Some(0))), 0, start),
            Err((LimitKind::Requests, None))
        );
    }

    #[test]
    fn requests_are_limited_apart_from_tokens_and_a_refusal_takes_nothing() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let both = limit(Some(1_000), Some(2));

        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 1, start),
            Ok(())
        );
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 1, start),
            Ok(())
        );
        // The request bucket is empty for 30 seconds; the token bucket still holds 998.
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 998, start),
            Err((LimitKind::Requests, Some(Duration::from_secs(30))))
        );
        let refilled = start + Duration::from_secs(30);
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 998, refilled),
            Ok(())
        );
    }

    #[test]
    fn a_call_both_limits_refuse_is_told_the_longer_wait() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let both = limit(Some(60), Some(2));
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 30, start),
            Ok(())
        );
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 30, start),
            Ok(())
        );

        // Both buckets are empty; a request refills in 30 seconds, a token in one.
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 1, start),
            Err((LimitKind::Requests, Some(MINUTE / 2)))
        );
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 60, start),
            Err((LimitKind::Tokens, Some(MINUTE)))
        );
        assert_eq!(
            buckets.take("fast", "interactive", Some(&both), 61, start),
            Err((LimitKind::Tokens, None))
        );
    }

    #[test]
    fn classes_are_apart_and_a_class_without_a_limit_allows_everything() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let tokens = limit(Some(10), None);

        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 10, start),
            Ok(())
        );
        assert_eq!(
            buckets.take("fast", "batch", Some(&tokens), 10, start),
            Ok(())
        );
        assert_eq!(
            buckets.take("slow", "interactive", Some(&tokens), 10, start),
            Ok(())
        );
        assert_eq!(
            buckets.take("fast", "interactive", None, u64::MAX, start),
            Ok(())
        );
        assert_eq!(
            buckets.take(
                "fast",
                "interactive",
                Some(&limit(None, None)),
                u64::MAX,
                start
            ),
            Ok(())
        );
    }

    #[test]
    fn settling_returns_what_a_call_did_not_use_and_takes_what_it_used_past_its_estimate() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let tokens = limit(Some(600), None);

        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 600, start),
            Ok(())
        );
        buckets.settle(grant(600), 100, start);
        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 500, start),
            Ok(())
        );
        assert!(
            buckets
                .take("fast", "interactive", Some(&tokens), 1, start)
                .is_err()
        );

        // A call that used 600 more than it took leaves a debt of 600: a minute to wait out.
        buckets.settle(grant(0), 600, start);
        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 1, start),
            Err((LimitKind::Tokens, Some(MINUTE + Duration::from_millis(100))))
        );
    }

    #[test]
    fn settling_never_fills_past_the_limit() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();
        let tokens = limit(Some(100), None);

        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 10, start),
            Ok(())
        );
        buckets.settle(grant(1_000), 0, start);
        assert_eq!(
            buckets.take("fast", "interactive", Some(&tokens), 100, start),
            Ok(())
        );
        assert!(
            buckets
                .take("fast", "interactive", Some(&tokens), 1, start)
                .is_err()
        );
    }

    #[test]
    fn a_smaller_limit_cuts_the_bucket_and_a_larger_one_refills_it() {
        let start = Instant::now();
        let mut buckets = RateBuckets::default();

        assert_eq!(
            buckets.take(
                "fast",
                "interactive",
                Some(&limit(Some(1_000), None)),
                0,
                start
            ),
            Ok(())
        );
        let small = limit(Some(100), None);
        assert_eq!(
            buckets.take("fast", "interactive", Some(&small), 101, start),
            Err((LimitKind::Tokens, None))
        );
        assert_eq!(
            buckets.take("fast", "interactive", Some(&small), 100, start),
            Ok(())
        );

        // Grown to 6,000 per minute, the empty bucket gains 100 a second.
        let large = limit(Some(6_000), None);
        assert_eq!(
            buckets.take("fast", "interactive", Some(&large), 100, start),
            Err((LimitKind::Tokens, Some(Duration::from_secs(1))))
        );
    }
}
