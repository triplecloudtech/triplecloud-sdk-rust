//! The runtime of one replica: the delivery of its environment's bundles, the session ticket key,
//! and the trace scopes open in the process.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Instant,
};

use opentelemetry::logs::Logger;
use triplecloud_evaluator::ticket::{TICKET_KEY_MIN_LENGTH_BYTES, TicketKey, TicketKeyError};

use crate::{
    delivery::BundleDelivery,
    guards::HourlyCost,
    limits::RateBuckets,
    parameters::SdkParameters,
    pool::{EndpointHealth, RetryWindow},
    telemetry::{EvaluationLogger, EvaluationResult},
    trace::{TraceId, TraceIdentity, TraceScope},
};

/// How a runtime runs, past the delivery it is given.
#[derive(Clone, Default)]
pub struct RuntimeOptions {
    ticket_key: Option<TicketKey>,
    evaluation_logger: Option<Arc<dyn EvaluationLogger>>,
}

impl fmt::Debug for RuntimeOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeOptions")
            .field("ticket_key", &self.ticket_key)
            .field("has_evaluation_logger", &self.evaluation_logger.is_some())
            .finish()
    }
}

impl RuntimeOptions {
    /// Options with a session ticket key drawn at random when the runtime starts.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sign and verify session tickets with `key`. Every replica that serves one session MUST
    /// share it: a replica with another key rejects the session's ticket and evaluates the
    /// session afresh. The control plane never sees the key.
    ///
    /// # Errors
    ///
    /// [`TicketKeyError`] when `key` is shorter than [`TICKET_KEY_MIN_LENGTH_BYTES`].
    pub fn with_ticket_key(mut self, key: &[u8]) -> Result<Self, TicketKeyError> {
        self.ticket_key = Some(TicketKey::new(key)?);
        Ok(self)
    }

    /// Emit evaluation results through `logger`, a logger of the customer's OpenTelemetry logger
    /// provider. Without one, [`Runtime::record_evaluation`] records nothing.
    #[must_use]
    pub fn with_evaluation_logger<L>(mut self, logger: L) -> Self
    where
        L: Logger + Send + Sync + 'static,
    {
        self.evaluation_logger = Some(Arc::new(logger));
        self
    }
}

/// Why a runtime did not start.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// No ticket key was given and the system has no randomness to draw one from.
    #[error("no randomness to draw a session ticket key from: {0}")]
    NoRandomness(getrandom::Error),
    /// A drawn ticket key was refused; it is drawn at the minimum length, so this is a defect.
    #[error("the drawn session ticket key was refused: {0}")]
    TicketKey(#[from] TicketKeyError),
}

struct RuntimeShared {
    delivery: BundleDelivery,
    ticket_key: TicketKey,
    evaluation_logger: Option<Arc<dyn EvaluationLogger>>,
    sdk_parameters: SdkParameters,
    endpoint_health: Mutex<EndpointHealth>,
    retry_window: Mutex<RetryWindow>,
    rate_buckets: Mutex<RateBuckets>,
    hourly_cost: Mutex<HourlyCost>,
    /// Weak, so a scope ends when the last caller drops it; [`TraceScope`]'s `Drop` removes its
    /// entry.
    scope_by_trace: Mutex<HashMap<TraceId, Weak<TraceScope>>>,
}

/// The SDK runtime of one replica. Cheap to clone; every clone shares the held bundle and the
/// open trace scopes.
#[derive(Clone)]
pub struct Runtime {
    shared: Arc<RuntimeShared>,
}

impl Runtime {
    /// A runtime serving the bundles `delivery` holds.
    ///
    /// # Errors
    ///
    /// [`RuntimeError`] when no ticket key was given and none can be drawn.
    pub fn new(delivery: BundleDelivery, options: RuntimeOptions) -> Result<Self, RuntimeError> {
        let ticket_key = if let Some(key) = options.ticket_key {
            key
        } else {
            let mut key = [0; TICKET_KEY_MIN_LENGTH_BYTES];
            getrandom::fill(&mut key).map_err(RuntimeError::NoRandomness)?;
            TicketKey::new(&key)?
        };
        let started_at = Instant::now();
        Ok(Self {
            shared: Arc::new(RuntimeShared {
                delivery,
                ticket_key,
                evaluation_logger: options.evaluation_logger,
                sdk_parameters: SdkParameters::new(),
                endpoint_health: Mutex::new(EndpointHealth::default()),
                retry_window: Mutex::new(RetryWindow::new(started_at)),
                rate_buckets: Mutex::new(RateBuckets::default()),
                hourly_cost: Mutex::new(HourlyCost::new(started_at)),
                scope_by_trace: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// The delivery the runtime serves from.
    pub fn delivery(&self) -> &BundleDelivery {
        &self.shared.delivery
    }

    /// Emit `evaluation` as a `gen_ai.evaluation.result` log record tied to the current span. A
    /// no-op without [`RuntimeOptions::with_evaluation_logger`]. The SDK only emits; M6 reads.
    pub fn record_evaluation(&self, evaluation: &EvaluationResult) {
        if let Some(logger) = &self.shared.evaluation_logger {
            logger.emit_evaluation(evaluation);
        }
    }

    /// The SDK's own parameters, as every call reads them.
    pub(crate) fn sdk_parameters(&self) -> &SdkParameters {
        &self.shared.sdk_parameters
    }

    /// The endpoint health of the replica. A panic under the lock leaves whole entries: each
    /// change is a few assignments to one endpoint's state.
    pub(crate) fn endpoint_health(&self) -> MutexGuard<'_, EndpointHealth> {
        self.shared
            .endpoint_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The retry window of the replica, poison-tolerant for the reason [`Self::endpoint_health`]
    /// gives.
    pub(crate) fn retry_window(&self) -> MutexGuard<'_, RetryWindow> {
        self.shared
            .retry_window
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The token buckets of the replica, poison-tolerant for the reason
    /// [`Self::endpoint_health`] gives.
    pub(crate) fn rate_buckets(&self) -> MutexGuard<'_, RateBuckets> {
        self.shared
            .rate_buckets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The hourly cost of each agent on the replica, poison-tolerant for the reason
    /// [`Self::endpoint_health`] gives.
    pub(crate) fn hourly_cost(&self) -> MutexGuard<'_, HourlyCost> {
        self.shared
            .hourly_cost
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn ticket_key(&self) -> &TicketKey {
        &self.shared.ticket_key
    }

    /// The scope of the trace `identity` names: the one open in this process, or a new one that
    /// pins the bundle held now. A scope ends when its last holder drops it.
    ///
    /// Only the scope's opener sets its session, end user, org and ticket: a caller that joins
    /// an open scope continues the session the scope already has, whatever its `identity` says.
    pub fn join_trace(&self, identity: TraceIdentity) -> Arc<TraceScope> {
        let mut scope_by_trace = self.lock_scopes();
        if let Some(scope) = scope_by_trace
            .get(&identity.trace_id())
            .and_then(Weak::upgrade)
        {
            return scope;
        }
        let scope = Arc::new(TraceScope::open(self.clone(), identity));
        scope_by_trace.insert(scope.trace_id(), Arc::downgrade(&scope));
        scope
    }

    /// Forget the scope of `trace_id` unless a live one took its place.
    pub(crate) fn close_trace(&self, trace_id: TraceId) {
        let mut scope_by_trace = self.lock_scopes();
        if scope_by_trace
            .get(&trace_id)
            .is_some_and(|scope| scope.strong_count() == 0)
        {
            scope_by_trace.remove(&trace_id);
        }
    }

    /// How many trace scopes are open in the process.
    pub fn open_trace_count(&self) -> usize {
        self.lock_scopes().len()
    }

    fn lock_scopes(&self) -> MutexGuard<'_, HashMap<TraceId, Weak<TraceScope>>> {
        // A panic under this lock leaves the map whole: each step is one insert or remove.
        self.shared
            .scope_by_trace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
