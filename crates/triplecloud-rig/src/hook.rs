//! The hook of one run: Rig's hook calls mapped onto the runtime's trace scope.

use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use opentelemetry::{
    Context,
    global::{self, BoxedTracer},
    trace::{SpanKind, Status, TraceContextExt as _, Tracer as _},
};
use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, ModelSelection, ModelSelectionAction, OutcomeAction, OutcomeEvent, RequestPatch,
    RunSettled, RunStart, RunStartAction,
};
use rig_core::{
    effect::EffectKind,
    error::{ErrorKind, ErrorReport},
};
use triplecloud_sdk::{
    guards::Usage,
    limits::CapacityGrant,
    parameters::ToolDecision,
    pool::{EndpointOutcome, QuotaReport},
    trace::{CallDecision, TraceId, TraceIdentity, TraceScope},
};

use crate::{AdapterOptions, RunSession};

/// The instrumentation scope of the spans the adapter opens.
const TRACER_NAME: &str = "triplecloud-rig";
/// Bytes of a request's JSON per token, for the estimate a call takes from its bucket before the
/// provider counts it.
const BYTES_PER_ESTIMATED_TOKEN: usize = 4;

/// The run's trace: its scope and the context its model call spans are children of.
struct RunTrace {
    scope: Arc<TraceScope>,
    context: Context,
    /// Whether the run opened the span of `context`, and so ends it.
    owns_span: bool,
}

/// The run's last model call. Rig does not retry a model call that failed, so a call has one
/// attempt, and neither the retry budget nor `max_retries_per_call` applies to a Rig run.
struct OpenCall {
    decision: CallDecision,
    /// The context of the call's span; `None` once it ended. Tool calls after it read its
    /// decision.
    span: Option<Context>,
    endpoint: Option<String>,
    grant: Option<CapacityGrant>,
}

#[derive(Default)]
struct RunState {
    trace: Option<RunTrace>,
    call: Option<OpenCall>,
    /// The ticket the session holds after the run's last call.
    ticket: Option<String>,
    /// The ticket the ticket store holds for the session.
    stored_ticket: Option<String>,
}

/// The hook of one run, made by [`TripleCloudRig::hook`](crate::TripleCloudRig::hook). Clones
/// share the run: keep one to read [`Self::ticket`] after it.
#[derive(Clone)]
pub struct RunHook {
    options: Arc<AdapterOptions>,
    session: RunSession,
    parent: Context,
    state: Arc<Mutex<RunState>>,
}

impl fmt::Debug for RunHook {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RunHook")
            .field("config", &self.options.config)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

// Each hook call holds the run's state lock from start to end on purpose: a run's calls of the
// runtime then see its state change in one order.
#[allow(clippy::significant_drop_tightening)]
impl RunHook {
    pub(crate) fn new(options: Arc<AdapterOptions>, session: RunSession, parent: Context) -> Self {
        Self {
            options,
            session,
            parent,
            state: Arc::new(Mutex::new(RunState::default())),
        }
    }

    /// The session ticket after the run, for a caller who keeps it without a ticket store;
    /// `None` until the session holds one.
    pub fn ticket(&self) -> Option<String> {
        self.lock_state().ticket.clone()
    }

    fn tracer() -> BoxedTracer {
        global::tracer(TRACER_NAME)
    }

    /// The ticket the run starts from: the caller's, else the one stored for the session.
    async fn load_ticket(&self) -> Result<Option<String>, String> {
        if let Some(ticket) = &self.session.ticket {
            return Ok(Some(ticket.clone()));
        }
        let (Some(session_id), Some(store)) =
            (&self.session.session_id, &self.options.ticket_store)
        else {
            return Ok(None);
        };
        store
            .load_ticket(session_id)
            .await
            .map_err(|error| format!("the session ticket could not be loaded: {error}"))
    }

    /// Open the run's trace scope, starting from `ticket`.
    fn open_trace(&self, ticket: Option<String>) -> Result<(), String> {
        let (context, owns_span) = if self.parent.span().span_context().is_valid() {
            (self.parent.clone(), false)
        } else {
            let span = Self::tracer().start_with_context(
                format!("invoke_agent {}", self.options.config),
                &self.parent,
            );
            (self.parent.with_span(span), true)
        };
        // Without a tracer provider the run's span has no trace id: the scope gets one at random.
        let trace_id = TraceId::from_otel(context.span().span_context().trace_id())
            .or_else(|_| Self::draw_trace_id())
            .map_err(|()| "no trace id: the system has no randomness".to_owned())?;
        let session = &self.session;
        let mut identity = TraceIdentity::new(trace_id);
        if let Some(session_id) = &session.session_id {
            identity = identity.with_session_id(session_id.clone());
        }
        if let Some(end_user_id) = &session.end_user_id {
            identity = identity.with_end_user_id(end_user_id.clone());
        }
        if let Some(end_user_org_id) = &session.end_user_org_id {
            identity = identity.with_end_user_org_id(end_user_org_id.clone());
        }
        if let Some(ticket) = &ticket {
            identity = identity.with_ticket(ticket.clone());
        }
        let scope = self
            .options
            .runtime
            .join_trace(identity.with_ticket_from_baggage(&self.parent));
        let mut state = self.lock_state();
        state.ticket = scope.ticket();
        state.stored_ticket = ticket;
        state.trace = Some(RunTrace {
            scope,
            context,
            owns_span,
        });
        Ok(())
    }

    fn draw_trace_id() -> Result<TraceId, ()> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| ())?;
        // All zero is OpenTelemetry's invalid id; any other draw is a trace id.
        bytes[15] |= 1;
        TraceId::from_bytes(bytes).map_err(|_| ())
    }

    /// Begin a model call of the run's trace: open its span, stamped and current while the call
    /// reads its parameters, and patch Rig's request with what the call is served.
    fn begin_model_call(&self) -> CompletionCallAction {
        let mut state = self.lock_state();
        let RunState { trace, call, .. } = &mut *state;
        let Some(trace) = trace else {
            return CompletionCallAction::continue_run();
        };
        let tracer = Self::tracer();
        let span = tracer
            .span_builder("chat")
            .with_kind(SpanKind::Client)
            .start_with_context(&tracer, &trace.context);
        let span = trace.context.with_span(span);
        let _current = span.clone().attach();
        let decision = match trace.scope.begin_call(&self.options.config) {
            Ok(decision) => decision,
            Err(refusal) => {
                Self::end_span(&span, Some(&refusal.to_string()));
                return CompletionCallAction::stop(refusal.to_string());
            }
        };
        decision.stamp_span();
        let patch = self.request_patch(&decision);
        *call = Some(OpenCall {
            decision,
            span: Some(span),
            endpoint: None,
            grant: None,
        });
        CompletionCallAction::patch(patch)
    }

    /// What the call is served for the request Rig sends.
    fn request_patch(&self, decision: &CallDecision) -> RequestPatch {
        let parameters = &self.options.parameters;
        let mut patch =
            RequestPatch::new().preamble(decision.read(&parameters.system_prompt).value);
        if let Some(temperature) = decision.read(&parameters.temperature).value {
            patch = patch.temperature(temperature);
        }
        if let Some(max_tokens) = decision.read(&parameters.max_tokens).value {
            patch = patch.max_tokens(max_tokens);
        }
        if let Some(tools) = decision.read(&parameters.tools).value {
            patch = patch.active_tools(tools);
        }
        patch
    }

    /// Choose the call's model and take its capacity: the endpoint of its logical model's
    /// pool, or the logical model itself, the `model` parameter or the model Rig selected.
    fn select_model(&self, event: &ModelSelection<'_>) -> ModelSelectionAction {
        let mut state = self.lock_state();
        let Some(call) = &mut state.call else {
            return ModelSelectionAction::continue_run();
        };
        let Some(span) = call.span.clone() else {
            return ModelSelectionAction::continue_run();
        };
        let _current = span.clone().attach();
        let logical_model = call
            .decision
            .read(&self.options.parameters.model)
            .value
            .unwrap_or_else(|| event.selected_model.as_str().to_owned());
        let endpoint = match call.decision.choose_endpoint(&logical_model, &[]) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                Self::end_span(&span, Some(&error.to_string()));
                call.span = None;
                return ModelSelectionAction::stop(error.to_string());
            }
        };
        match call.decision.take_capacity(
            &logical_model,
            &self.options.priority,
            Self::estimate_tokens(event),
        ) {
            Ok(grant) => call.grant = Some(grant),
            Err(limited) => {
                Self::end_span(&span, Some(&limited.to_string()));
                call.span = None;
                return ModelSelectionAction::stop(limited.to_string());
            }
        }
        call.endpoint.clone_from(&endpoint);
        let selected = endpoint.unwrap_or(logical_model);
        if selected == event.selected_model.as_str() {
            ModelSelectionAction::continue_run()
        } else {
            ModelSelectionAction::select(selected)
        }
    }

    /// The tokens a request is expected to use: its messages' JSON at
    /// [`BYTES_PER_ESTIMATED_TOKEN`], and the output it allows. Settled from the usage reported.
    fn estimate_tokens(event: &ModelSelection<'_>) -> u64 {
        let input_bytes: usize = std::iter::once(event.prompt)
            .chain(event.history.iter().map(AsRef::as_ref))
            .map(|message| serde_json::to_vec(message).map_or(0, |json| json.len()))
            .sum();
        let input = u64::try_from(input_bytes / BYTES_PER_ESTIMATED_TOKEN).unwrap_or(u64::MAX);
        let output = event
            .request_patch
            .and_then(|patch| patch.max_tokens)
            .unwrap_or(0);
        input.saturating_add(output)
    }

    /// End the model call with `event`'s answer: price and settle what it used, report its
    /// endpoint, and return the session ticket when it changed since it was stored.
    fn end_model_call(&self, event: &OutcomeEvent<'_>) -> Option<String> {
        let mut state = self.lock_state();
        let RunState {
            trace,
            call,
            ticket,
            stored_ticket,
        } = &mut *state;
        let (Some(trace), Some(call)) = (trace, call) else {
            return None;
        };
        let span = call.span.take()?;
        {
            let _current = span.clone().attach();
            let decision = &call.decision;
            if let (Ok(_), Some(response)) = (event.outcome, event.completion()) {
                let reported = &response.usage;
                let input = reported.input_tokens.unwrap_or(0);
                let cached = reported.cached_input_tokens.unwrap_or(0).min(input);
                let origin = &response.origin;
                let usage = Usage::new(
                    origin.response_model.as_deref().unwrap_or(&origin.model),
                    input - cached,
                    reported.output_tokens.unwrap_or(0),
                )
                .with_cached_input_tokens(cached);
                decision.record_usage(&usage);
                if let Some(grant) = call.grant.take() {
                    decision.settle_capacity(grant, usage.total_tokens());
                }
                if let Some(endpoint) = &call.endpoint {
                    // Rig hands hooks no response headers: the pool counts the endpoint full.
                    decision.report_endpoint(
                        endpoint,
                        EndpointOutcome::Answered(QuotaReport::default()),
                    );
                }
                Self::end_span(&span, None);
            } else {
                let report = event.outcome.as_ref().err();
                if let Some(grant) = call.grant.take() {
                    decision.settle_capacity(grant, 0);
                }
                if let Some(endpoint) = &call.endpoint {
                    let status = report.and_then(|report| report.http_status);
                    decision.report_endpoint(endpoint, EndpointOutcome::Failed(status));
                }
                let reason = report.map_or("the call returned no completion", |report| {
                    report.message.as_str()
                });
                Self::end_span(&span, Some(reason));
            }
        }
        let current = trace.scope.ticket();
        ticket.clone_from(&current);
        (current != *stored_ticket).then_some(current).flatten()
    }

    /// Store `ticket` for the run's session, when the adapter has a store.
    async fn store_ticket(&self, ticket: String) -> Result<(), String> {
        let (Some(session_id), Some(store)) =
            (&self.session.session_id, &self.options.ticket_store)
        else {
            return Ok(());
        };
        store
            .save_ticket(session_id, &ticket)
            .await
            .map_err(|error| format!("the session ticket could not be stored: {error}"))?;
        self.lock_state().stored_ticket = Some(ticket);
        Ok(())
    }

    /// What to do with a call of tool `name`, by its mode.
    fn decide_tool(&self, name: &str, arguments: &str) -> DispatchAction {
        let state = self.lock_state();
        let (Some(trace), Some(call)) = (&state.trace, &state.call) else {
            return DispatchAction::proceed();
        };
        let _current = trace.context.clone().attach();
        let options = &self.options;
        match call
            .decision
            .decide_tool(name, options.read_only_tools.contains(name))
        {
            ToolDecision::Run => DispatchAction::proceed(),
            ToolDecision::UseRecordedOutput => options
                .recorded_outputs
                .as_ref()
                .and_then(|outputs| outputs.recorded_output(name, arguments))
                // A skipped call answers the model with the reason given: the recorded output.
                .map_or_else(
                    || {
                        DispatchAction::deny(ErrorReport::new(
                            ErrorKind::Denied,
                            format!("tool {name} is stubbed and has no recorded output"),
                        ))
                    },
                    DispatchAction::skip,
                ),
            ToolDecision::Refuse => DispatchAction::deny(ErrorReport::new(
                ErrorKind::Denied,
                format!("tool {name} is not read-only, and the agent's tools are read-only now"),
            )),
        }
    }

    /// End the run: its open call, the span it opened, and its trace scope.
    fn settle_run(&self) {
        let mut state = self.lock_state();
        if let Some(span) = state.call.take().and_then(|call| call.span) {
            Self::end_span(&span, Some("the run ended during the call"));
        }
        if let Some(trace) = state.trace.take()
            && trace.owns_span
        {
            trace.context.span().end();
        }
    }

    fn end_span(context: &Context, error: Option<&str>) {
        let span = context.span();
        if let Some(error) = error {
            span.set_status(Status::error(error.to_owned()));
        }
        span.end();
    }

    fn lock_state(&self) -> MutexGuard<'_, RunState> {
        // Every change under this lock is a plain assignment; a panic leaves a usable state.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AgentHook for RunHook {
    async fn on_run_start(&self, _context: &HookContext, _event: RunStart<'_>) -> RunStartAction {
        match self
            .load_ticket()
            .await
            .and_then(|ticket| self.open_trace(ticket))
        {
            Ok(()) => RunStartAction::continue_run(),
            Err(reason) => RunStartAction::stop(reason),
        }
    }

    async fn on_run_settled(&self, _context: &HookContext, _event: RunSettled<'_>) {
        self.settle_run();
    }

    fn on_model_select(
        &self,
        _context: &HookContext,
        event: ModelSelection<'_>,
    ) -> ModelSelectionAction {
        self.select_model(&event)
    }

    async fn on_completion_call(
        &self,
        _context: &HookContext,
        _event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        self.begin_model_call()
    }

    async fn on_dispatch(
        &self,
        _context: &HookContext,
        event: DispatchEvent<'_>,
    ) -> DispatchAction {
        match event.kind {
            EffectKind::ToolCall { name, args } => self.decide_tool(name, args),
            _ => DispatchAction::proceed(),
        }
    }

    async fn on_outcome(&self, _context: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if !matches!(event.kind, EffectKind::Completion { .. }) {
            return OutcomeAction::proceed();
        }
        let Some(ticket) = self.end_model_call(&event) else {
            return OutcomeAction::proceed();
        };
        match self.store_ticket(ticket).await {
            Ok(()) => OutcomeAction::proceed(),
            Err(reason) => OutcomeAction::stop(reason),
        }
    }
}
