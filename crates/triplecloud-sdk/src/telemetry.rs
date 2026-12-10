//! What the runtime writes into the customer's OpenTelemetry signals.
//!
//! M6 analyses what each call was served from them without evaluating anything again: exposures
//! and stamps on the current span, and evaluation results as log records.
//!
//! Spans are the current span of the OpenTelemetry context: with no tracer provider installed,
//! every write is a no-op and the decision still applies. The OpenTelemetry API has no global
//! logger provider, so evaluation results go to the logger given in
//! [`RuntimeOptions::with_evaluation_logger`](crate::runtime::RuntimeOptions::with_evaluation_logger).

use std::fmt::Write as _;

use opentelemetry::{
    Key, KeyValue,
    logs::{LogRecord as _, Logger},
    trace::{TraceContextExt as _, get_active_span},
};
use sha2::{Digest as _, Sha256};

/// The name of an exposure event.
pub const EXPOSURE_EVENT: &str = "feature_flag.evaluation";
/// The provider name every exposure carries.
pub const PROVIDER_NAME: &str = "triplecloud";
/// The name of the event recording a parameter served its default for a reason worth seeing.
pub const DEFAULTED_PARAMETER_EVENT: &str = "tc.parameter.defaulted";
/// The event name of an evaluation result log record.
pub const EVALUATION_RESULT_EVENT: &str = "gen_ai.evaluation.result";

/// Attribute keys, as the wire names them.
pub mod attributes {
    /// `<config>/<study>` of an exposure.
    pub const FEATURE_FLAG_KEY: &str = "feature_flag.key";
    /// The arm of an exposure.
    pub const FEATURE_FLAG_VARIANT: &str = "feature_flag.result.variant";
    /// The hashed unit of an exposure.
    pub const FEATURE_FLAG_CONTEXT_ID: &str = "feature_flag.context.id";
    /// Always [`PROVIDER_NAME`](super::PROVIDER_NAME).
    pub const FEATURE_FLAG_PROVIDER: &str = "feature_flag.provider.name";
    /// The config version an exposure was served from.
    pub const FEATURE_FLAG_VERSION: &str = "feature_flag.version";
    /// The unit type that was hashed into the context id.
    pub const UNIT: &str = "tc.unit";
    /// The serial of the bundle the call was evaluated against.
    pub const BUNDLE_SERIAL: &str = "tc.bundle.serial";
    /// Why the call is in the arm: `assigned` or `from_ticket`.
    pub const STUDY_REASON: &str = "tc.study.reason";
    /// The config the call was evaluated for.
    pub const CONFIG_NAME: &str = "tc.config.name";
    /// The version of the config served.
    pub const CONFIG_VERSION: &str = "tc.config.version";
    /// The environment the bundle belongs to.
    pub const ROLLOUT_STAGE: &str = "tc.rollout.stage";
    /// The endpoint the call was sent to.
    pub const ENDPOINT_ID: &str = "tc.endpoint.id";
    /// Whether the retry budget refused a retry of the call.
    pub const RETRY_DENIED: &str = "tc.retry.denied";
    /// The run guard's step count: this call's place in its trace, from 1.
    pub const LIMIT_STEP: &str = "tc.limit.step";
    /// Whether a critical kill reached the trace.
    pub const KILLED: &str = "tc.killed";
    /// The cost of the call in US dollars, when its model has a price.
    pub const COST_USD: &str = "tc.cost.usd";
    /// Whether the call's model has no price in `tc.prices`, so it counted as costing nothing.
    pub const PRICE_UNKNOWN: &str = "tc.price.unknown";
    /// The run guard that refused a call or retry, by its name in `tc.guards`.
    pub const GUARD_TRIPPED: &str = "tc.guard.tripped";
    /// Whether the bundle served is past its expiry.
    pub const BUNDLE_EXPIRED: &str = "tc.bundle.expired";
    /// Whether the call is served code defaults because no bundle was ever held.
    pub const SAFE_MODE: &str = "tc.safe_mode";
    /// Whether the session ticket the call was given was ignored.
    pub const TICKET_REJECTED: &str = "tc.ticket.rejected";
    /// Whether the session ticket reached the context handed to a sub-agent.
    pub const TICKET_PROPAGATED: &str = "tc.ticket.propagated";
    /// The parameter of a defaulted parameter event.
    pub const PARAMETER_NAME: &str = "tc.parameter.name";
    /// Why the parameter was served its default.
    pub const PARAMETER_REASON: &str = "tc.parameter.reason";
    /// The name of an evaluation.
    pub const EVALUATION_NAME: &str = "gen_ai.evaluation.name";
    /// The score of an evaluation.
    pub const EVALUATION_SCORE_VALUE: &str = "gen_ai.evaluation.score.value";
    /// The label of an evaluation's score.
    pub const EVALUATION_SCORE_LABEL: &str = "gen_ai.evaluation.score.label";
    /// Why the evaluation scored as it did.
    pub const EVALUATION_EXPLANATION: &str = "gen_ai.evaluation.explanation";
}

/// The id an exposure groups its unit by.
///
/// It is the lowercase hex SHA-256 of the UTF-8 text `<workspace id>:<unit type>:<unit id>`. The
/// raw unit id, an end user's id among them, never leaves the process.
/// `test-vectors/runtime/units.json` pins it.
pub fn exposure_context_id(workspace_id: &str, unit: &str, unit_id: &str) -> String {
    let digest = Sha256::new()
        .chain_update(workspace_id)
        .chain_update(":")
        .chain_update(unit)
        .chain_update(":")
        .chain_update(unit_id)
        .finalize();
    digest
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            // Writing to a `String` cannot fail.
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// Add an event to the current span.
pub(crate) fn add_span_event(name: &'static str, attributes: Vec<KeyValue>) {
    get_active_span(|span| span.add_event(name, attributes));
}

/// Set attributes on the current span.
pub(crate) fn set_span_attributes(attributes: impl IntoIterator<Item = KeyValue>) {
    get_active_span(|span| span.set_attributes(attributes));
}

/// One evaluation of an LLM call's output, as the generative AI semantic conventions record it.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluationResult {
    name: String,
    score: Option<f64>,
    label: Option<String>,
    explanation: Option<String>,
}

impl EvaluationResult {
    /// The result of the evaluation `name`, with nothing scored yet.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            score: None,
            label: None,
            explanation: None,
        }
    }

    /// The score.
    #[must_use]
    pub const fn with_score(mut self, score: f64) -> Self {
        self.score = Some(score);
        self
    }

    /// The label of the score, such as `pass`.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Why the evaluation scored as it did.
    #[must_use]
    pub fn with_explanation(mut self, explanation: impl Into<String>) -> Self {
        self.explanation = Some(explanation.into());
        self
    }
}

/// A logger that takes evaluation results, whatever the type of its log records.
pub(crate) trait EvaluationLogger: Send + Sync {
    /// Emit `evaluation` as a `gen_ai.evaluation.result` log record tied to the current span.
    fn emit_evaluation(&self, evaluation: &EvaluationResult);
}

impl<L> EvaluationLogger for L
where
    L: Logger + Send + Sync,
{
    fn emit_evaluation(&self, evaluation: &EvaluationResult) {
        let mut record = self.create_log_record();
        record.set_event_name(EVALUATION_RESULT_EVENT);
        record.add_attribute(
            Key::from_static_str(attributes::EVALUATION_NAME),
            evaluation.name.clone(),
        );
        if let Some(score) = evaluation.score {
            record.add_attribute(
                Key::from_static_str(attributes::EVALUATION_SCORE_VALUE),
                score,
            );
        }
        if let Some(label) = &evaluation.label {
            record.add_attribute(
                Key::from_static_str(attributes::EVALUATION_SCORE_LABEL),
                label.clone(),
            );
        }
        if let Some(explanation) = &evaluation.explanation {
            record.add_attribute(
                Key::from_static_str(attributes::EVALUATION_EXPLANATION),
                explanation.clone(),
            );
        }
        let context = opentelemetry::Context::current();
        let span_context = context.span().span_context().clone();
        if span_context.is_valid() {
            record.set_trace_context(
                span_context.trace_id(),
                span_context.span_id(),
                Some(span_context.trace_flags()),
            );
        }
        self.emit(record);
    }
}
