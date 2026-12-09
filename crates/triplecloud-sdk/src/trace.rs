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
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

use opentelemetry::{
    Context,
    baggage::{Baggage, BaggageExt},
};
use triplecloud_evaluator::{context::RequestContext, ticket::TicketInput};

use crate::{
    decision::ServedConfig,
    delivery::HeldBundle,
    parameters::{Parameter, ParameterValue},
    runtime::Runtime,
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

    /// Begin an LLM call of the trace: take its call sequence number and evaluate `configs` for
    /// it against the trace's bundle. A ticket the call issues replaces the scope's.
    ///
    /// Calls of one trace begin one at a time, so their numbers follow the order they begin in
    /// and each reads the ticket the previous one left.
    ///
    /// # Errors
    ///
    /// [`CallRefusal`] when the call may not begin.
    pub fn begin_call(&self, configs: &[&str]) -> Result<CallDecision, CallRefusal> {
        let mut state = self.lock_state();
        let call_sequence = state.next_call_sequence;
        state.next_call_sequence = call_sequence
            .checked_add(1)
            .ok_or(CallRefusal::SequenceExhausted)?;
        self.take_critical_kill(&mut state);
        let Some(held) = state.held.clone() else {
            return Ok(CallDecision {
                call_sequence,
                held: None,
                configs: Vec::new(),
                is_killed: state.is_killed,
                is_ticket_rejected: false,
            });
        };
        let trace_id = self.identity.trace_id.to_string();
        let context = self.request_context(&trace_id, call_sequence);
        let ticket_key = self.runtime.ticket_key();
        let ticket = state.ticket.as_deref().map_or_else(
            || TicketInput::new(ticket_key),
            |ticket| TicketInput::new(ticket_key).with_ticket(ticket),
        );
        let decision = held.snapshot().evaluate(configs, &context, Some(ticket));
        let served = decision
            .configs()
            .iter()
            .map(|config| {
                (
                    config.name().to_owned(),
                    ServedConfig::from_outcome(config.outcome()),
                )
            })
            .collect();
        let is_ticket_rejected = decision.is_ticket_rejected();
        if let Some(issued) = decision.ticket() {
            state.ticket = Some(issued.to_owned());
        }
        Ok(CallDecision {
            call_sequence,
            configs: served,
            is_killed: state.is_killed,
            is_ticket_rejected,
            held: Some(held),
        })
    }

    /// `context` with the session ticket in its Baggage under [`TICKET_BAGGAGE_KEY`], for the
    /// calls the trace makes to sub-agents.
    pub fn context_with_ticket(&self, context: &Context) -> (Context, TicketPropagation) {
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

/// What one LLM call of a trace is served.
#[derive(Debug, Clone)]
pub struct CallDecision {
    call_sequence: u32,
    held: Option<Arc<HeldBundle>>,
    configs: Vec<(String, ServedConfig)>,
    is_killed: bool,
    is_ticket_rejected: bool,
}

impl CallDecision {
    /// The call's place in its trace, from 0.
    pub const fn call_sequence(&self) -> u32 {
        self.call_sequence
    }

    /// The bundle the call was evaluated against; `None` in safe mode.
    pub const fn bundle(&self) -> Option<&Arc<HeldBundle>> {
        self.held.as_ref()
    }

    /// What the call is served for `config`; `None` in safe mode, and for a config the call did
    /// not name.
    pub fn config(&self, config: &str) -> Option<&ServedConfig> {
        self.configs
            .iter()
            .find_map(|(name, served)| (name == config).then_some(served))
    }

    /// The configs the call named, in order, with what each is served.
    pub fn configs(&self) -> impl Iterator<Item = (&str, &ServedConfig)> {
        self.configs
            .iter()
            .map(|(name, served)| (name.as_str(), served))
    }

    /// The value of `parameter` of `config` for this call. In safe mode, and for a config the
    /// call did not name, the default with
    /// [`DefaultReason::NoDecision`](crate::parameters::DefaultReason::NoDecision).
    pub fn read<T>(&self, config: &str, parameter: &Parameter<T>) -> ParameterValue<T>
    where
        T: serde::Serialize + serde::de::DeserializeOwned + Clone,
    {
        parameter.read(self.config(config))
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
