//! What one LLM call is served for each config it named, owned by the call.
//!
//! The evaluator's decision borrows the snapshot it was made from; a call holds its decision
//! across the awaits of the LLM request, past any borrow of the snapshot the trace pins. So the
//! call keeps an owned copy: the JSON text of every parameter it is served, the version, and what
//! each study did.

use std::collections::BTreeMap;

use serde_json::value::RawValue;
use triplecloud_evaluator::{
    document::StudyUnit,
    evaluation::{AssignmentReason, ConfigOutcome, StudyDecision},
};

/// What a call is served for one config.
#[derive(Debug, Clone)]
pub enum ServedConfig {
    /// The bundle does not list the config: every parameter reads its default.
    NotInBundle,
    /// The document served is refused by the evaluator: every parameter reads its default.
    InvalidDocument {
        /// The id of the version whose document was refused.
        version_id: String,
    },
    /// The document served, evaluated for the call.
    Evaluated(EvaluatedConfig),
}

impl ServedConfig {
    /// The owned copy of `outcome`.
    pub fn from_outcome(outcome: &ConfigOutcome<'_>) -> Self {
        match outcome {
            ConfigOutcome::NotInBundle => Self::NotInBundle,
            ConfigOutcome::InvalidDocument(invalid) => Self::InvalidDocument {
                version_id: invalid.version_id().to_owned(),
            },
            ConfigOutcome::Evaluated(evaluated) => Self::Evaluated(EvaluatedConfig {
                version_id: evaluated.version_id().to_owned(),
                is_pinned: evaluated.is_pinned(),
                overrides: evaluated
                    .overrides()
                    .iter()
                    .map(|(&name, &value)| (name.to_owned(), value.to_owned()))
                    .collect(),
                studies: evaluated
                    .studies()
                    .iter()
                    .map(ServedStudy::from_decision)
                    .collect(),
            }),
        }
    }

    /// The id of the version served; `None` when the bundle does not list the config.
    pub fn version_id(&self) -> Option<&str> {
        match self {
            Self::NotInBundle => None,
            Self::InvalidDocument { version_id } => Some(version_id),
            Self::Evaluated(evaluated) => Some(&evaluated.version_id),
        }
    }
}

/// A config document evaluated for one call.
#[derive(Debug, Clone)]
pub struct EvaluatedConfig {
    version_id: String,
    is_pinned: bool,
    overrides: BTreeMap<String, Box<RawValue>>,
    studies: Vec<ServedStudy>,
}

impl EvaluatedConfig {
    /// The id of the version served: the live version, or the pinned one.
    pub fn version_id(&self) -> &str {
        &self.version_id
    }

    /// Whether the version was served because the call's end user org is pinned to it.
    pub const fn is_pinned(&self) -> bool {
        self.is_pinned
    }

    /// The parameters the call is served, each as the JSON text it was written with: the
    /// document's, with every assigned arm's laid over them.
    pub const fn overrides(&self) -> &BTreeMap<String, Box<RawValue>> {
        &self.overrides
    }

    /// One entry per study of the document, in document order.
    pub fn studies(&self) -> &[ServedStudy] {
        &self.studies
    }
}

/// How one study of a config treated the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedStudy {
    study: String,
    layer: String,
    unit: Option<StudyUnit>,
    arm: Option<String>,
    study_parameter_names: Vec<String>,
    reason: AssignmentReason,
}

impl ServedStudy {
    fn from_decision(decision: &StudyDecision<'_>) -> Self {
        Self {
            study: decision.study().to_owned(),
            layer: decision.layer().to_owned(),
            unit: decision.unit(),
            arm: decision.arm().map(str::to_owned),
            study_parameter_names: Self::collect_study_parameter_names(decision),
            reason: decision.reason(),
        }
    }

    /// The parameters any arm overrides, sorted and without repeats, for a binary search.
    fn collect_study_parameter_names(decision: &StudyDecision<'_>) -> Vec<String> {
        let mut names: Vec<String> = decision
            .study_parameter_names()
            .map(str::to_owned)
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// The study's name.
    pub fn study(&self) -> &str {
        &self.study
    }

    /// The layer the study belongs to.
    pub fn layer(&self) -> &str {
        &self.layer
    }

    /// The unit hashed, or recorded by the session ticket; `None` when nothing was hashed.
    pub const fn unit(&self) -> Option<StudyUnit> {
        self.unit
    }

    /// The arm the call is in; `None` unless assigned or kept from the session ticket.
    pub fn arm(&self) -> Option<&str> {
        self.arm.as_deref()
    }

    /// Whether some arm of the study overrides `parameter`: a call in an arm that reads it is
    /// exposed to the study, whether its own arm overrides it or serves the document's value.
    pub fn is_study_parameter(&self, parameter: &str) -> bool {
        self.study_parameter_names
            .binary_search_by(|name| name.as_str().cmp(parameter))
            .is_ok()
    }

    /// Why the call is, or is not, in an arm.
    pub const fn reason(&self) -> AssignmentReason {
        self.reason
    }
}
