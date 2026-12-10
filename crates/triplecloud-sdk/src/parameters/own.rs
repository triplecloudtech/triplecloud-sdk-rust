//! The SDK's own parameters, all under `tc.`, declared in every [`ParameterSet`] with defaults
//! that change nothing: no pool, no limits, no guards, every tool live. A customer who sets none
//! sees plain calls.
//!
//! The JSON shape of each is the one its type serializes to; the exported schema says the same.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Parameter, ParameterSet};

/// `tc.endpoints`: logical model → the endpoints that serve it.
pub type EndpointPools = BTreeMap<String, Vec<Endpoint>>;
/// `tc.rate_limits`: logical model → priority class → limits.
pub type RateLimits = BTreeMap<String, BTreeMap<String, RateLimit>>;
/// `tc.prices`: provider model → its price.
pub type Prices = BTreeMap<String, ModelPrice>;
/// `tc.tool_modes`: tool name → how it runs.
pub type ToolModes = BTreeMap<String, ToolMode>;

/// One endpoint of a logical model's pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Endpoint {
    /// The id of a client the customer's code registered with the runtime. The bundle never
    /// carries a URL or a credential.
    pub id: String,
    /// The endpoint's share of the pool's calls, against the others' weights.
    #[serde(default = "default_weight")]
    pub weight: u32,
    /// The region it serves from; an endpoint without one passes every region filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Whether the pool may choose it.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

const fn default_weight() -> u32 {
    1
}

const fn default_enabled() -> bool {
    true
}

/// `tc.retry_budget`: how many retries the replica may send against its successful calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RetryBudget {
    /// Retries allowed per successful call, over the budget's sliding window.
    pub ratio: f64,
    /// Retries per second allowed whatever the ratio, so a quiet replica can still retry.
    pub min_retries_per_second: f64,
}

impl Default for RetryBudget {
    fn default() -> Self {
        Self {
            ratio: 0.2,
            min_retries_per_second: 3.0,
        }
    }
}

/// The limits of one logical model and priority class; an absent limit does not limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RateLimit {
    /// Tokens per minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_minute: Option<u64>,
    /// Requests per minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<u64>,
}

/// `tc.guards`: the run guards of a trace, and the hourly cost of an agent on the replica; an
/// absent guard does not trip.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Guards {
    /// LLM calls per trace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    /// Retries of one call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries_per_call: Option<u32>,
    /// Cost of one trace, in US dollars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_run_cost_usd: Option<f64>,
    /// Cost of one agent name on the replica over the last hour, in US dollars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_hourly_cost_usd: Option<f64>,
}

/// The price of a provider model, in US dollars per million tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelPrice {
    /// Input tokens.
    pub input_usd_per_million: f64,
    /// Output tokens.
    pub output_usd_per_million: f64,
    /// Cached input tokens; without it they cost as input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_usd_per_million: Option<f64>,
}

/// How a tool runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    /// As the agent's code runs it.
    Live,
    /// Not run: the caller supplies its recorded output.
    Stub,
    /// Run only if the customer marked it read-only; refused otherwise.
    ReadOnly,
}

impl ToolMode {
    /// What the adapter does with a tool in this mode; `is_read_only` is whether the customer
    /// marked the tool read-only.
    pub const fn decide(self, is_read_only: bool) -> ToolDecision {
        match self {
            Self::Live => ToolDecision::Run,
            Self::Stub => ToolDecision::UseRecordedOutput,
            Self::ReadOnly if is_read_only => ToolDecision::Run,
            Self::ReadOnly => ToolDecision::Refuse,
        }
    }
}

/// What the adapter does with a tool call. The runtime only decides; the adapter enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDecision {
    /// Run the tool.
    Run,
    /// Do not run the tool: answer with the output the caller recorded for it.
    UseRecordedOutput,
    /// Do not run the tool: answer that it is refused in this mode.
    Refuse,
}

/// The SDK's own parameters, as the runtime reads them.
#[derive(Debug, Clone)]
pub struct SdkParameters {
    /// `tc.endpoints`, call-scoped.
    pub endpoints: Parameter<EndpointPools>,
    /// `tc.region`: the regions this replica may use; empty allows every region. The replica's
    /// own setting, so not call-scoped.
    pub region: Parameter<Vec<String>>,
    /// `tc.retry_budget`, call-scoped.
    pub retry_budget: Parameter<RetryBudget>,
    /// `tc.rate_limits`, call-scoped.
    pub rate_limits: Parameter<RateLimits>,
    /// `tc.guards`, trace-scoped.
    pub guards: Parameter<Guards>,
    /// `tc.prices`, call-scoped.
    pub prices: Parameter<Prices>,
    /// `tc.tool_modes`, trace-scoped.
    pub tool_modes: Parameter<ToolModes>,
}

impl SdkParameters {
    /// Every parameter with its default.
    pub fn new() -> Self {
        Self {
            endpoints: Parameter::new("tc.endpoints", EndpointPools::new()).call_scoped(),
            region: Parameter::new("tc.region", Vec::new()),
            retry_budget: Parameter::new("tc.retry_budget", RetryBudget::default()).call_scoped(),
            rate_limits: Parameter::new("tc.rate_limits", RateLimits::new()).call_scoped(),
            guards: Parameter::new("tc.guards", Guards::default()),
            prices: Parameter::new("tc.prices", Prices::new()).call_scoped(),
            tool_modes: Parameter::new("tc.tool_modes", ToolModes::new()),
        }
    }

    /// Declare every parameter in `set`, which holds none of them yet.
    pub(super) fn declare_into(&self, set: &mut ParameterSet) {
        let declared = [
            set.insert(&self.endpoints),
            set.insert(&self.region),
            set.insert(&self.retry_budget),
            set.insert(&self.rate_limits),
            set.insert(&self.guards),
            set.insert(&self.prices),
            set.insert(&self.tool_modes),
        ];
        debug_assert!(
            declared.iter().all(Result::is_ok),
            "the SDK's own declarations are valid"
        );
    }
}

impl Default for SdkParameters {
    fn default() -> Self {
        Self::new()
    }
}
