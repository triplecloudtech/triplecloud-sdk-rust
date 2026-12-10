//! The `TripleCloud` SDK adapter for Rig agents (`rig-agent`): each model call of a run is
//! configured by the runtime through Rig's agent hooks.
//!
//! A run is one trace. Each model call begins a call of the trace's scope and is patched with
//! what the config serves it: system prompt, temperature, max tokens and tools. Its model is the
//! endpoint `tc.endpoints` chooses for its logical model, taken from the bucket of
//! `tc.rate_limits`, and checked against the run guards. Its span, a child of the run's, carries
//! the stamps and exposures; its usage is priced and settled. A tool call is decided by its mode.
//! The session ticket goes back to the [`TicketStore`] after each call that changes it.

mod hook;
mod parameters;
mod tickets;

use std::{collections::HashSet, fmt, sync::Arc};

use opentelemetry::Context;
use triplecloud_sdk::runtime::Runtime;

pub use self::{
    hook::RunHook,
    parameters::RigParameters,
    tickets::{MemoryTickets, TicketFuture, TicketStore},
};

/// The priority class of the calls of an adapter that names none.
pub const DEFAULT_PRIORITY: &str = "default";

/// The outputs recorded for tools in `stub` mode, which the adapter answers with instead of
/// running the tool. M7 replays feed them.
pub trait RecordedOutputs: Send + Sync + 'static {
    /// The output recorded for a call of `tool` with `arguments`, its JSON text; `None` when there
    /// is none, and the call is refused.
    fn recorded_output(&self, tool: &str, arguments: &str) -> Option<String>;
}

impl<F> RecordedOutputs for F
where
    F: Fn(&str, &str) -> Option<String> + Send + Sync + 'static,
{
    fn recorded_output(&self, tool: &str, arguments: &str) -> Option<String> {
        self(tool, arguments)
    }
}

#[derive(Clone)]
struct AdapterOptions {
    runtime: Runtime,
    config: String,
    parameters: RigParameters,
    priority: String,
    read_only_tools: HashSet<String>,
    recorded_outputs: Option<Arc<dyn RecordedOutputs>>,
    ticket_store: Option<Arc<dyn TicketStore>>,
}

/// The adapter of one agent, the config named `config`: it makes the hook of each run.
#[derive(Clone)]
pub struct TripleCloudRig {
    options: Arc<AdapterOptions>,
}

impl fmt::Debug for TripleCloudRig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TripleCloudRig")
            .field("config", &self.options.config)
            .field("priority", &self.options.priority)
            .finish_non_exhaustive()
    }
}

impl TripleCloudRig {
    /// The adapter of the agent whose config is `config`, applying `parameters` to its calls.
    /// Its calls are of [`DEFAULT_PRIORITY`], every tool is a write tool, no output is recorded,
    /// and the caller keeps the session ticket.
    pub fn new(runtime: Runtime, config: impl Into<String>, parameters: RigParameters) -> Self {
        Self {
            options: Arc::new(AdapterOptions {
                runtime,
                config: config.into(),
                parameters,
                priority: DEFAULT_PRIORITY.to_owned(),
                read_only_tools: HashSet::new(),
                recorded_outputs: None,
                ticket_store: None,
            }),
        }
    }

    /// Take the agent's calls from the buckets of priority class `priority` of `tc.rate_limits`.
    #[must_use]
    pub fn with_priority(mut self, priority: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.options).priority = priority.into();
        self
    }

    /// Mark `tools` read-only: in `read_only` mode they run, and the agent's other tools are
    /// refused.
    #[must_use]
    pub fn with_read_only_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Arc::make_mut(&mut self.options)
            .read_only_tools
            .extend(tools.into_iter().map(Into::into));
        self
    }

    /// Answer the calls of tools in `stub` mode from `outputs`.
    #[must_use]
    pub fn with_recorded_outputs(mut self, outputs: impl RecordedOutputs) -> Self {
        Arc::make_mut(&mut self.options).recorded_outputs = Some(Arc::new(outputs));
        self
    }

    /// Keep session tickets in `store`: a run of a session starts from the ticket stored for it
    /// unless its [`RunSession`] carries one, and stores the ticket each call leaves.
    #[must_use]
    pub fn with_ticket_store(mut self, store: impl TicketStore) -> Self {
        Arc::make_mut(&mut self.options).ticket_store = Some(Arc::new(store));
        self
    }

    /// The hook of one run of the agent, for `session`. Add it to the run with Rig's
    /// `add_hook`; a clone of it reads the session ticket after the run.
    ///
    /// The run's trace is the one of the OpenTelemetry context current now: its span is the
    /// parent of the run's model call spans. Without one, the run opens a trace of its own under
    /// an `invoke_agent` span.
    pub fn hook(&self, session: RunSession) -> RunHook {
        RunHook::new(Arc::clone(&self.options), session, Context::current())
    }
}

/// Who a run serves: the session it belongs to and its end user, as the caller knows them. The
/// ids are used exactly as given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSession {
    session_id: Option<String>,
    end_user_id: Option<String>,
    end_user_org_id: Option<String>,
    ticket: Option<String>,
}

impl RunSession {
    /// A run of no known session.
    pub fn new() -> Self {
        Self::default()
    }

    /// The session the run belongs to.
    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// The end user the run serves.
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

    /// The session ticket the caller stored after the session's last run; it wins over the
    /// adapter's ticket store.
    #[must_use]
    pub fn with_ticket(mut self, ticket: impl Into<String>) -> Self {
        self.ticket = Some(ticket.into());
        self
    }
}
