//! Trace scopes: one snapshot per trace, the call sequence, the session ticket and its travel in
//! W3C Baggage.
//!
//! A trace pins the bundle held when its scope opens; every LLM call of the trace is evaluated
//! against it, so a new bundle reaches new traces only. A critical kill is the one exception: a
//! trace in flight takes the bundle held after the kill at its next call, and is killed from then
//! on.
//!
//! Unit ids are canonical here, as M2 hashes them as given: the trace id is the OpenTelemetry trace id as
//! [`TraceId`] writes it, and the call sequence counts the trace's calls from 0 in the order they
//! begin. `test-vectors/runtime/units.json` pins both.

use std::{
    collections::HashSet,
    fmt,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
    time::Instant,
};

use opentelemetry::{
    Context, KeyValue,
    baggage::{Baggage, BaggageExt},
};
use triplecloud_evaluator::{
    context::RequestContext, document::StudyUnit, evaluation::AssignmentReason, ticket::TicketInput,
};

use crate::{
    decision::{ServedConfig, ServedStudy},
    delivery::HeldBundle,
    guards::{Guard, Usage},
    limits::{CapacityGrant, RateLimited},
    parameters::{DefaultReason, Guards, Parameter, ParameterValue, ToolDecision, ValueSource},
    pool::{EndpointOutcome, PoolError},
    runtime::Runtime,
    telemetry::{
        DEFAULTED_PARAMETER_EVENT, EXPOSURE_EVENT, PROVIDER_NAME, add_span_event, attributes,
        exposure_context_id, set_span_attributes,
    },
};

/// The W3C Baggage key the session ticket travels under.
pub const TICKET_BAGGAGE_KEY: &str = "tc.v";
/// The longest ticket written to Baggage, in bytes: half of the 8,192 bytes W3C Baggage allows in
/// all, so the customer's own entries keep room.
pub const MAX_BAGGAGE_TICKET_BYTES: usize = 4096;

/// The id of a trace: the 16 bytes of an OpenTelemetry trace id, never all zero. As a unit id it is
/// written as 32 lowercase hexadecimal characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TraceId([u8; 16]);

/// Why a trace id was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TraceIdError {
    /// The text is not 32 hexadecimal characters.
    #[error("a trace id is 32 hexadecimal characters")]
    Malformed,
    /// Every byte is zero: OpenTelemetry's invalid trace id.
    #[error("the all-zero trace id is invalid")]
    Invalid,
}

impl TraceId {
    /// The trace id of `bytes`.
    ///
    /// # Errors
    ///
    /// [`TraceIdError::Invalid`] for all-zero bytes.
    pub fn from_bytes(bytes: [u8; 16]) -> Result<Self, TraceIdError> {
        if bytes == [0; 16] {
            Err(TraceIdError::Invalid)
        } else {
            Ok(Self(bytes))
        }
    }

    /// The trace id of an OpenTelemetry trace id.
    ///
    /// # Errors
    ///
    /// [`TraceIdError::Invalid`] for [`opentelemetry::trace::TraceId::INVALID`].
    pub fn from_otel(trace_id: opentelemetry::trace::TraceId) -> Result<Self, TraceIdError> {
        Self::from_bytes(trace_id.to_bytes())
    }

    /// The trace id written as hexadecimal text, in either case.
    ///
    /// # Errors
    ///
    /// [`TraceIdError`] when the text is not 32 hexadecimal characters or names the all-zero id.
    pub fn from_hex(text: &str) -> Result<Self, TraceIdError> {
        let digits = text.as_bytes();
        if digits.len() != 32 {
            return Err(TraceIdError::Malformed);
        }
        let mut bytes = [0; 16];
        for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
            *byte = (Self::hex_digit(pair[0])? << 4) | Self::hex_digit(pair[1])?;
        }
        Self::from_bytes(bytes)
    }

    const fn hex_digit(digit: u8) -> Result<u8, TraceIdError> {
        match digit {
            b'0'..=b'9' => Ok(digit - b'0'),
            b'a'..=b'f' => Ok(digit - b'a' + 10),
            b'A'..=b'F' => Ok(digit - b'A' + 10),
            _ => Err(TraceIdError::Malformed),
        }
    }

    /// The 16 bytes.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

/// The canonical unit id: 32 lowercase hexadecimal characters.
impl fmt::Display for TraceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl fmt::Debug for TraceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "TraceId({self})")
    }
}

/// What opens a trace scope: the trace, and what the caller knows of the session and end user.
/// The ids are used exactly as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceIdentity {
    trace_id: TraceId,
    session_id: Option<String>,
    end_user_id: Option<String>,
    end_user_org_id: Option<String>,
    ticket: Option<String>,
}

impl TraceIdentity {
    /// The identity of `trace_id`, knowing nothing else.
    pub const fn new(trace_id: TraceId) -> Self {
        Self {
            trace_id,
            session_id: None,
            end_user_id: None,
            end_user_org_id: None,
            ticket: None,
        }
    }

    /// The session the trace belongs to.
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// The end user the trace serves.
    #[must_use]
    pub fn with_end_user_id(mut self, end_user_id: impl Into<String>) -> Self {
        self.end_user_id = Some(end_user_id.into());
        self
    }

    /// The organization of the end user.
    #[must_use]
    pub fn with_end_user_org_id(mut self, end_user_org_id: impl Into<String>) -> Self {
        self.end_user_org_id = Some(end_user_org_id.into());
        self
    }

    /// The session ticket the caller stored after the session's last call.
    #[must_use]
    pub fn with_ticket(mut self, ticket: impl Into<String>) -> Self {
        self.ticket = Some(ticket.into());
        self
    }

    /// The session ticket `context` carries in Baggage under [`TICKET_BAGGAGE_KEY`], unless the
    /// caller already set one: a sub-agent continues the arms of the agent that called it.
    #[must_use]
    pub fn with_ticket_from_baggage(mut self, context: &Context) -> Self {
        if self.ticket.is_none() {
            self.ticket = context
                .baggage()
                .get(TICKET_BAGGAGE_KEY)
                .map(|ticket| ticket.as_str().to_owned());
        }
        self
    }

    /// The trace.
    pub const fn trace_id(&self) -> TraceId {
        self.trace_id
    }

    /// The session ticket the trace starts from.
    pub fn ticket(&self) -> Option<&str> {
        self.ticket.as_deref()
    }
}

/// What a trace scope holds between its calls.
struct ScopeState {
    /// The bundle the trace is evaluated against; `None` in safe mode.
    held: Option<Arc<HeldBundle>>,
    /// The runtime's last critical kill as the trace last saw it.
    seen_critical_kill: Option<u64>,
    is_killed: bool,
    next_call_sequence: u32,
    ticket: Option<String>,
    /// The (config, study, call) the trace has recorded an exposure for. The call sequence is
    /// set only for a request-unit study, whose every call is a unit of its own.
    exposed: HashSet<(String, String, Option<u32>)>,
    /// What the trace's calls cost so far, in US dollars, from the usage they reported.
    cost_usd: f64,
}

/// The scope of one trace in this process. Get one from [`Runtime::join_trace`].
pub struct TraceScope {
    runtime: Runtime,
    identity: TraceIdentity,
    state: Mutex<ScopeState>,
}

impl fmt::Debug for TraceScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TraceScope")
            .field("trace_id", &self.identity.trace_id)
            .finish_non_exhaustive()
    }
}

/// Why a call was refused before it began.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CallRefusal {
    /// The trace began every call sequence number there is.
    #[error("the trace has begun {} calls, the most a trace can", u32::MAX)]
    SequenceExhausted,
    /// A run guard of `tc.guards` tripped: the trace took its steps or spent its cost, or the
    /// agent spent its hourly cost.
    #[error("the {0} run guard tripped")]
    GuardTripped(Guard),
}

/// Why a retry was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RetryDenied {
    /// The replica's retry budget is spent: return the error at once.
    #[error("the replica's retry budget is spent")]
    BudgetSpent,
    /// The call took the retries `max_retries_per_call` allows.
    #[error("the {0} run guard tripped")]
    GuardTripped(Guard),
}

/// Where a ticket written to Baggage went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketPropagation {
    /// The ticket is in the context's Baggage.
    Propagated,
    /// The session holds no ticket; the context is as it was.
    NoTicket,
    /// The ticket is longer than [`MAX_BAGGAGE_TICKET_BYTES`], or the context's Baggage has no
    /// room left for it; the context is as it was, and a sub-agent starts the session afresh.
    TooLarge,
}

impl TraceScope {
    pub(crate) fn open(runtime: Runtime, identity: TraceIdentity) -> Self {
        let delivery = runtime.delivery();
        // The kill marker first: a bundle loaded after it is at least as new as the kill's, so a
        // kill landing between the two loads is not mistaken for one the trace has not seen.
        let seen_critical_kill = delivery.last_critical_kill();
        let held = delivery.held();
        let ticket = identity.ticket.clone();
        Self {
            runtime,
            identity,
            state: Mutex::new(ScopeState {
                held,
                seen_critical_kill,
                is_killed: false,
                next_call_sequence: 0,
                ticket,
                exposed: HashSet::new(),
                cost_usd: 0.0,
            }),
        }
    }

    /// The trace.
    pub const fn trace_id(&self) -> TraceId {
        self.identity.trace_id
    }

    /// The session ticket for the caller to store after the call: the one the trace started from
    /// until a call issues another. `None` until the session holds one.
    pub fn ticket(&self) -> Option<String> {
        self.lock_state().ticket.clone()
    }

    /// Whether a critical kill reached the trace while it was in flight.
    pub fn is_killed(&self) -> bool {
        self.lock_state().is_killed
    }

    /// The serial of the bundle the trace is evaluated against; `None` in safe mode.
    pub fn serial(&self) -> Option<u64> {
        self.lock_state().held.as_ref().map(|held| held.serial())
    }

    /// Begin an LLM call of the trace: take its call sequence number and evaluate `config`, the
    /// config of the agent making the call, against the trace's bundle. A ticket the call issues
    /// replaces the scope's.
    ///
    /// Calls of one trace begin one at a time, so their numbers follow the order they begin in
    /// and each reads the ticket the previous one left. A refused call takes no number and
    /// leaves the ticket as it was.
    ///
    /// # Errors
    ///
    /// [`CallRefusal`] when the call may not begin. A tripped guard is stamped on the current
    /// span as `tc.guard.tripped`.
    pub fn begin_call(self: &Arc<Self>, config: &str) -> Result<CallDecision, CallRefusal> {
        let guards = &self.runtime.sdk_parameters().guards;
        let mut state = self.lock_state();
        let call_sequence = state.next_call_sequence;
        let next_call_sequence = call_sequence
            .checked_add(1)
            .ok_or(CallRefusal::SequenceExhausted)?;
        self.take_critical_kill(&mut state);
        let mut call = CallDecision {
            scope: Arc::clone(self),
            config: config.to_owned(),
            call_sequence,
            held: state.held.clone(),
            served: None,
            is_killed: state.is_killed,
            is_ticket_rejected: false,
            retries: Arc::new(AtomicU32::new(0)),
        };
        let issued_ticket = if let Some(held) = &call.held {
            let trace_id = self.identity.trace_id.to_string();
            let context = self.request_context(&trace_id, call_sequence);
            let ticket_key = self.runtime.ticket_key();
            let ticket = state.ticket.as_deref().map_or_else(
                || TicketInput::new(ticket_key),
                |ticket| TicketInput::new(ticket_key).with_ticket(ticket),
            );
            let decision = held.snapshot().evaluate(&[config], &context, Some(ticket));
            call.served = decision
                .configs()
                .first()
                .map(|served| ServedConfig::from_outcome(served.outcome()));
            call.is_ticket_rejected = decision.is_ticket_rejected();
            decision.ticket().map(str::to_owned)
        } else {
            None
        };
        let guard_value = guards.read(call.served.as_ref());
        if let Some(guard) = self.find_tripped_guard(&state, &call, &guard_value.value) {
            drop(state);
            set_span_attributes([KeyValue::new(attributes::GUARD_TRIPPED, guard.as_str())]);
            return Err(CallRefusal::GuardTripped(guard));
        }
        state.next_call_sequence = next_call_sequence;
        if issued_ticket.is_some() {
            state.ticket = issued_ticket;
        }
        drop(state);
        // The exposure of a study that sets the guards, once the call is sure to begin and
        // outside the lock `expose` takes. A defaulted guard is not recorded as defaulted: every
        // call reads it, so the event would only repeat what the call's own reads record.
        call.expose_studies_of(guards.name());
        Ok(call)
    }

    /// The first guard of `guards` that refuses `call`: the trace's steps and cost, then the
    /// agent's hourly cost.
    fn find_tripped_guard(
        &self,
        state: &ScopeState,
        call: &CallDecision,
        guards: &Guards,
    ) -> Option<Guard> {
        if guards
            .max_steps
            .is_some_and(|max_steps| call.call_sequence >= max_steps)
        {
            return Some(Guard::Steps);
        }
        if guards
            .max_run_cost_usd
            .is_some_and(|max_cost| state.cost_usd >= max_cost)
        {
            return Some(Guard::RunCost);
        }
        let is_hourly_cost_spent = guards.max_hourly_cost_usd.is_some_and(|max_cost| {
            self.runtime
                .hourly_cost()
                .total(&call.config, Instant::now())
                >= max_cost
        });
        is_hourly_cost_spent.then_some(Guard::HourlyCost)
    }

    /// `context` with the session ticket in its Baggage under [`TICKET_BAGGAGE_KEY`], for the
    /// calls the trace makes to sub-agents. A ticket that does not fit is recorded on the current
    /// span as `tc.ticket.propagated = false`.
    pub fn context_with_ticket(&self, context: &Context) -> (Context, TicketPropagation) {
        let propagated = self.propagate_ticket(context);
        if propagated.1 == TicketPropagation::TooLarge {
            set_span_attributes([KeyValue::new(attributes::TICKET_PROPAGATED, false)]);
        }
        propagated
    }

    fn propagate_ticket(&self, context: &Context) -> (Context, TicketPropagation) {
        let Some(ticket) = self.ticket() else {
            return (context.clone(), TicketPropagation::NoTicket);
        };
        if ticket.len() > MAX_BAGGAGE_TICKET_BYTES {
            return (context.clone(), TicketPropagation::TooLarge);
        }
        let mut baggage: Baggage = context
            .baggage()
            .iter()
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect();
        baggage.insert(TICKET_BAGGAGE_KEY, ticket.clone());
        // `insert` leaves the Baggage as it was when the entry would break W3C's limits.
        if baggage
            .get(TICKET_BAGGAGE_KEY)
            .is_some_and(|value| value.as_str() == ticket)
        {
            (context.with_baggage(baggage), TicketPropagation::Propagated)
        } else {
            (context.clone(), TicketPropagation::TooLarge)
        }
    }

    /// After a critical kill the trace has not seen, hold the bundle held now and mark the trace
    /// killed.
    fn take_critical_kill(&self, state: &mut ScopeState) {
        let delivery = self.runtime.delivery();
        let critical_kill = delivery.last_critical_kill();
        if critical_kill != state.seen_critical_kill {
            state.seen_critical_kill = critical_kill;
            state.held = delivery.held();
            state.is_killed = true;
        }
    }

    /// Record the exposure of `study` of `config` unless the trace already has, or, for a
    /// request-unit study, unless this call already has. The hashed unit is left out when the
    /// call does not know the unit's id: a ticket can keep a unit the call was not given.
    fn expose(&self, call: &CallDecision, study: &ServedStudy) {
        let (Some(arm), Some(unit), Some(held)) = (study.arm(), study.unit(), call.held.as_ref())
        else {
            return;
        };
        let call_sequence = (unit == StudyUnit::LlmRequest).then_some(call.call_sequence);
        let is_new = self.lock_state().exposed.insert((
            call.config.clone(),
            study.study().to_owned(),
            call_sequence,
        ));
        if !is_new {
            return;
        }
        let snapshot = held.snapshot();
        let mut event = vec![
            KeyValue::new(
                attributes::FEATURE_FLAG_KEY,
                format!("{}/{}", call.config, study.study()),
            ),
            KeyValue::new(attributes::FEATURE_FLAG_VARIANT, arm.to_owned()),
            KeyValue::new(attributes::FEATURE_FLAG_PROVIDER, PROVIDER_NAME),
            KeyValue::new(attributes::UNIT, unit.as_str()),
            KeyValue::new(attributes::BUNDLE_SERIAL, Self::serial_attribute(held)),
            KeyValue::new(attributes::STUDY_REASON, study.reason().as_str()),
        ];
        if let Some(version_id) = call.served.as_ref().and_then(ServedConfig::version_id) {
            event.push(KeyValue::new(
                attributes::FEATURE_FLAG_VERSION,
                version_id.to_owned(),
            ));
        }
        let trace_id = self.identity.trace_id.to_string();
        if let Some(unit_id) = self
            .request_context(&trace_id, call.call_sequence)
            .unit_id(unit)
        {
            event.push(KeyValue::new(
                attributes::FEATURE_FLAG_CONTEXT_ID,
                exposure_context_id(snapshot.workspace_id(), unit.as_str(), &unit_id),
            ));
        }
        add_span_event(EXPOSURE_EVENT, event);
    }

    /// A serial as a span attribute, which holds signed 64-bit integers; a serial past them is
    /// written at the largest.
    fn serial_attribute(held: &HeldBundle) -> i64 {
        i64::try_from(held.serial()).unwrap_or(i64::MAX)
    }

    fn request_context<'a>(&'a self, trace_id: &'a str, call_sequence: u32) -> RequestContext<'a> {
        let identity = &self.identity;
        let mut context = RequestContext::new()
            .with_trace_id(trace_id)
            .with_call_sequence(call_sequence);
        if let Some(session_id) = &identity.session_id {
            context = context.with_session_id(session_id);
        }
        if let Some(end_user_id) = &identity.end_user_id {
            context = context.with_end_user_id(end_user_id);
        }
        if let Some(end_user_org_id) = &identity.end_user_org_id {
            context = context.with_end_user_org_id(end_user_org_id);
        }
        context
    }

    fn lock_state(&self) -> MutexGuard<'_, ScopeState> {
        // Every change under this lock is a plain assignment; a panic leaves a usable state.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for TraceScope {
    fn drop(&mut self) {
        self.runtime.close_trace(self.identity.trace_id);
    }
}

/// What one LLM call of a trace is served from the config of the agent making it.
#[derive(Debug, Clone)]
pub struct CallDecision {
    scope: Arc<TraceScope>,
    config: String,
    call_sequence: u32,
    held: Option<Arc<HeldBundle>>,
    /// `None` in safe mode.
    served: Option<ServedConfig>,
    is_killed: bool,
    is_ticket_rejected: bool,
    /// The retries taken, shared by the clones of the decision: they are one call's.
    retries: Arc<AtomicU32>,
}

impl CallDecision {
    /// The config the call was evaluated for.
    pub fn config(&self) -> &str {
        &self.config
    }

    /// The call's place in its trace, from 0.
    pub const fn call_sequence(&self) -> u32 {
        self.call_sequence
    }

    /// The bundle the call was evaluated against; `None` in safe mode.
    pub const fn bundle(&self) -> Option<&Arc<HeldBundle>> {
        self.held.as_ref()
    }

    /// What the call is served for its config; `None` in safe mode.
    pub const fn served(&self) -> Option<&ServedConfig> {
        self.served.as_ref()
    }

    /// The value of `parameter` for this call; in safe mode the default with
    /// [`DefaultReason::NoDecision`].
    ///
    /// An override from an arm the call is in records the exposure of that arm's study on the
    /// current span, the first time in the trace. A default served because the bundle does not
    /// hold the config, its document is refused, or the override does not read into the declared
    /// type is recorded on the current span as a `tc.parameter.defaulted` event with the reason.
    pub fn read<T>(&self, parameter: &Parameter<T>) -> ParameterValue<T>
    where
        T: serde::Serialize + serde::de::DeserializeOwned + Clone,
    {
        let value = parameter.read(self.served.as_ref());
        self.record_read(parameter.name(), value.source);
        value
    }

    fn record_read(&self, parameter: &str, source: ValueSource) {
        self.expose_studies_of(parameter);
        match source {
            ValueSource::Default(
                reason @ (DefaultReason::NotInBundle
                | DefaultReason::InvalidDocument
                | DefaultReason::OverrideMismatch),
            ) => add_span_event(
                DEFAULTED_PARAMETER_EVENT,
                vec![
                    KeyValue::new(attributes::CONFIG_NAME, self.config.clone()),
                    KeyValue::new(attributes::PARAMETER_NAME, parameter.to_owned()),
                    KeyValue::new(attributes::PARAMETER_REASON, reason.as_str()),
                ],
            ),
            ValueSource::Override
            | ValueSource::Default(DefaultReason::NoDecision | DefaultReason::NotOverridden) => {}
        }
    }

    /// Record the exposure of every study the call is in an arm of that `parameter` belongs to,
    /// whatever its own arm serves: a baseline arm that overrides nothing is exposed as its
    /// study's other arms are, so the study's arms can be compared.
    fn expose_studies_of(&self, parameter: &str) {
        let Some(ServedConfig::Evaluated(config)) = &self.served else {
            return;
        };
        for study in config.studies() {
            let is_in_arm = matches!(
                study.reason(),
                AssignmentReason::Assigned | AssignmentReason::FromTicket
            );
            if is_in_arm && study.is_study_parameter(parameter) {
                self.scope.expose(self, study);
            }
        }
    }

    /// Stamp the current span, the span of this LLM call, with what the call was served:
    /// `tc.config.name`, `tc.config.version`, `tc.bundle.serial`, `tc.rollout.stage`,
    /// `tc.limit.step`, `tc.killed`, `tc.bundle.expired`, `tc.safe_mode`, and
    /// `tc.ticket.rejected` when the ticket was ignored. Attributes without a value, such as the
    /// version in safe mode, are left out.
    pub fn stamp_span(&self) {
        let mut stamps = vec![
            KeyValue::new(attributes::CONFIG_NAME, self.config.clone()),
            KeyValue::new(attributes::LIMIT_STEP, i64::from(self.call_sequence) + 1),
            KeyValue::new(attributes::KILLED, self.is_killed),
            KeyValue::new(attributes::SAFE_MODE, self.is_safe_mode()),
        ];
        if let Some(version_id) = self.served.as_ref().and_then(ServedConfig::version_id) {
            stamps.push(KeyValue::new(
                attributes::CONFIG_VERSION,
                version_id.to_owned(),
            ));
        }
        if let Some(held) = &self.held {
            let delivery = self.scope.runtime.delivery();
            let is_expired = held.bundle().expires_at() <= delivery.options().now();
            stamps.extend([
                KeyValue::new(
                    attributes::BUNDLE_SERIAL,
                    TraceScope::serial_attribute(held),
                ),
                KeyValue::new(
                    attributes::ROLLOUT_STAGE,
                    held.snapshot().environment().to_owned(),
                ),
                KeyValue::new(attributes::BUNDLE_EXPIRED, is_expired),
            ]);
        }
        if self.is_ticket_rejected {
            stamps.push(KeyValue::new(attributes::TICKET_REJECTED, true));
        }
        set_span_attributes(stamps);
    }

    /// The endpoint to send the call for logical model `model` to, from the pool `tc.endpoints`
    /// gives it, and stamp it on the current span as `tc.endpoint.id`. `tried` names the endpoints
    /// this call already failed on: a retry goes elsewhere while the pool has elsewhere.
    ///
    /// `None` when `tc.endpoints` has no pool for `model`: the adapter sends the call to the
    /// client it would use without the SDK.
    ///
    /// # Errors
    ///
    /// [`PoolError`] when the pool has no endpoint the call may use.
    pub fn choose_endpoint(
        &self,
        model: &str,
        tried: &[&str],
    ) -> Result<Option<String>, PoolError> {
        let sdk_parameters = self.scope.runtime.sdk_parameters();
        let pools = self.read(&sdk_parameters.endpoints).value;
        let Some(endpoints) = pools.get(model) else {
            return Ok(None);
        };
        let regions = self.read(&sdk_parameters.region).value;
        let chosen = self.scope.runtime.endpoint_health().choose(
            model,
            endpoints,
            &regions,
            tried,
            Instant::now(),
            Self::draw_pair(),
        )?;
        set_span_attributes([KeyValue::new(attributes::ENDPOINT_ID, chosen.id.clone())]);
        Ok(Some(chosen.id.clone()))
    }

    /// Two random numbers for the pool's choice. Without randomness the choice is still a valid
    /// one, only not spread: a fixed pair.
    fn draw_pair() -> [u64; 2] {
        let (mut first, mut second) = ([0; 8], [0; 8]);
        getrandom::fill(&mut first)
            .and_then(|()| getrandom::fill(&mut second))
            .map_or([0, 1], |()| {
                [u64::from_le_bytes(first), u64::from_le_bytes(second)]
            })
    }

    /// Report how the call to `endpoint_id` ended. An answer carries the quota the provider's
    /// rate-limit headers state and counts as a success for the retry budget; a 5xx, a 429 or no
    /// answer ejects the endpoint for a while.
    pub fn report_endpoint(&self, endpoint_id: &str, outcome: EndpointOutcome) {
        let now = Instant::now();
        self.scope
            .runtime
            .endpoint_health()
            .report(endpoint_id, outcome, now);
        if matches!(outcome, EndpointOutcome::Answered(_)) {
            self.scope.runtime.retry_window().record_success(now);
        }
    }

    /// Take a retry of this call: one of the retries `tc.guards` allows a call, then one from
    /// the replica's retry budget, `tc.retry_budget`.
    ///
    /// # Errors
    ///
    /// [`RetryDenied`] when the guard trips, stamped `tc.guard.tripped`, or the budget is spent,
    /// stamped `tc.retry.denied = true`; the adapter returns the error at once.
    pub fn try_retry(&self) -> Result<(), RetryDenied> {
        let sdk_parameters = self.scope.runtime.sdk_parameters();
        let max_retries = self.read(&sdk_parameters.guards).value.max_retries_per_call;
        let is_within_guard = self
            .retries
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |retries| {
                (max_retries.is_none_or(|max_retries| retries < max_retries))
                    .then(|| retries.saturating_add(1))
            })
            .is_ok();
        if !is_within_guard {
            let guard = Guard::RetriesPerCall;
            set_span_attributes([KeyValue::new(attributes::GUARD_TRIPPED, guard.as_str())]);
            return Err(RetryDenied::GuardTripped(guard));
        }
        let budget = self.read(&sdk_parameters.retry_budget).value;
        if self
            .scope
            .runtime
            .retry_window()
            .try_retry(&budget, Instant::now())
        {
            Ok(())
        } else {
            // A retry the budget denied is not one the call took.
            self.retries.fetch_sub(1, Ordering::AcqRel);
            set_span_attributes([KeyValue::new(attributes::RETRY_DENIED, true)]);
            Err(RetryDenied::BudgetSpent)
        }
    }

    /// Take `estimated_tokens` and one request from the token bucket of logical model `model`
    /// and priority class `priority`, sized by `tc.rate_limits`. A class without limits takes
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`RateLimited`] when the bucket has no room: nothing is taken, and the adapter decides
    /// whether to wait [`RateLimited::retry_after`] or return the error.
    pub fn take_capacity(
        &self,
        model: &str,
        priority: &str,
        estimated_tokens: u64,
    ) -> Result<CapacityGrant, RateLimited> {
        let rate_limits = self
            .read(&self.scope.runtime.sdk_parameters().rate_limits)
            .value;
        let limit = rate_limits
            .get(model)
            .and_then(|by_priority| by_priority.get(priority));
        self.scope
            .runtime
            .rate_buckets()
            .take(model, priority, limit, estimated_tokens, Instant::now())
            .map_err(|(limit, retry_after)| {
                RateLimited::new(model.to_owned(), priority.to_owned(), limit, retry_after)
            })?;
        Ok(CapacityGrant::new(
            model.to_owned(),
            priority.to_owned(),
            estimated_tokens,
        ))
    }

    /// Settle `grant` with the tokens the call used, [`Usage::total_tokens`]: what it did not
    /// use goes back to the bucket, what it used past its estimate is taken from it.
    pub fn settle_capacity(&self, grant: CapacityGrant, used_tokens: u64) {
        self.scope
            .runtime
            .rate_buckets()
            .settle(grant, used_tokens, Instant::now());
    }

    /// Record the usage the provider reported for the call: price it from `tc.prices`, stamp the
    /// current span with `tc.cost.usd`, and count the cost against the trace's and the agent's
    /// guards. A model without a price costs nothing and is stamped `tc.price.unknown = true`.
    ///
    /// Returns the cost, `None` when the price is unknown.
    pub fn record_usage(&self, usage: &Usage) -> Option<f64> {
        let prices = self.read(&self.scope.runtime.sdk_parameters().prices).value;
        let cost_usd = prices
            .get(usage.provider_model())
            .map(|price| usage.cost_usd(price));
        if let Some(cost_usd) = cost_usd {
            set_span_attributes([KeyValue::new(attributes::COST_USD, cost_usd)]);
            self.scope.lock_state().cost_usd += cost_usd;
            self.scope
                .runtime
                .hourly_cost()
                .add(&self.config, cost_usd, Instant::now());
        } else {
            set_span_attributes([KeyValue::new(attributes::PRICE_UNKNOWN, true)]);
        }
        cost_usd
    }

    /// What the adapter does with a call of tool `tool`, by its mode in `tc.tool_modes`; a tool
    /// the parameter does not name is live. `is_read_only` is whether the customer marked the
    /// tool read-only.
    pub fn decide_tool(&self, tool: &str, is_read_only: bool) -> ToolDecision {
        self.read(&self.scope.runtime.sdk_parameters().tool_modes)
            .value
            .get(tool)
            .map_or(ToolDecision::Run, |mode| mode.decide(is_read_only))
    }

    /// Whether the call's trace was reached by a critical kill.
    pub const fn is_killed(&self) -> bool {
        self.is_killed
    }

    /// Whether the session ticket the call was given was ignored: it was signed with another key,
    /// or belongs to another workspace, environment or session.
    pub const fn is_ticket_rejected(&self) -> bool {
        self.is_ticket_rejected
    }

    /// Whether the call is served code defaults because no bundle was ever held.
    pub const fn is_safe_mode(&self) -> bool {
        self.held.is_none()
    }
}
