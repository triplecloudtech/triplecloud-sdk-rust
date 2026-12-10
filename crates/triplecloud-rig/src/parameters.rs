//! The parameters of a Rig agent the adapter applies to each model call.

use triplecloud_sdk::parameters::{DeclarationError, Parameter, ParameterSet};

/// The parameters the adapter applies to each model call of the agent. Declare them in the
/// agent's [`ParameterSet`] with [`Self::declare_into`], so the control plane knows them.
///
/// The system prompt replaces the agent's preamble; each other parameter leaves the agent's own
/// setting in place while it serves its default, `None`.
#[derive(Debug, Clone)]
pub struct RigParameters {
    /// `system_prompt`: the preamble of every call of the run. A session-unit study keeps one
    /// session on one prompt.
    pub system_prompt: Parameter<String>,
    /// `temperature`, call-scoped.
    pub temperature: Parameter<Option<f64>>,
    /// `max_tokens`: the most output tokens of one call, call-scoped.
    pub max_tokens: Parameter<Option<u64>>,
    /// `tools`: the names of the tools a call offers the model, out of the agent's tools.
    pub tools: Parameter<Option<Vec<String>>>,
    /// `model`: the logical model of a call, the label of a model the agent registered unless
    /// `tc.endpoints` gives it a pool. Call-scoped.
    pub model: Parameter<Option<String>>,
}

impl RigParameters {
    /// The parameters, with `system_prompt` the prompt the agent's code gives as the default.
    pub fn new(system_prompt: impl Into<String>) -> Self {
        Self {
            system_prompt: Parameter::new("system_prompt", system_prompt.into()).prompt(),
            temperature: Parameter::new("temperature", None).call_scoped(),
            max_tokens: Parameter::new("max_tokens", None).call_scoped(),
            tools: Parameter::new("tools", None),
            model: Parameter::new("model", None).call_scoped(),
        }
    }

    /// Declare every parameter in `set`.
    ///
    /// # Errors
    ///
    /// [`DeclarationError`] when `set` already declares one of their names.
    pub fn declare_into(&self, set: &mut ParameterSet) -> Result<(), DeclarationError> {
        set.declare(&self.system_prompt)?
            .declare(&self.temperature)?
            .declare(&self.max_tokens)?
            .declare(&self.tools)?
            .declare(&self.model)?;
        Ok(())
    }
}
