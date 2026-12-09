//! Parameters as code declares them: each once, with its name, type and default, then read on
//! every call from the decision the held bundle makes.
//!
//! A [`ParameterSet`] holds the declarations of one config and exports the JSON Schema the
//! control plane takes when the customer's CI publishes it: every property carries its
//! `default`, and the markers `x-call-scoped` and `x-prompt` where they are set. The SDK's own
//! parameters, all named under [`RESERVED_PREFIX`], are part of every set.

mod own;

use std::{collections::BTreeMap, fmt};

use schemars::{JsonSchema, Schema, SchemaGenerator, generate::SchemaSettings};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use triplecloud_evaluator::evaluation::ConfigOutcome;

pub use self::own::{
    Endpoint, EndpointPools, Guards, ModelPrice, Prices, RateLimit, RateLimits, RetryBudget,
    SdkParameters, ToolMode, ToolModes,
};

/// The prefix of the SDK's own parameter names; a declaration of the customer's that starts with
/// it is refused.
pub const RESERVED_PREFIX: &str = "tc.";
/// The JSON Schema dialect of every exported schema.
pub const SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

const CALL_SCOPED_KEY: &str = "x-call-scoped";
const PROMPT_KEY: &str = "x-prompt";

/// Where a parameter's schema comes from.
#[derive(Clone)]
enum SchemaSource {
    /// Generated from the type, into the generator of the whole export so shared definitions are
    /// written once.
    Generated(fn(&mut SchemaGenerator) -> Schema),
    /// Given by the code that declares the parameter.
    Explicit(Map<String, Value>),
}

impl fmt::Debug for SchemaSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Generated(_) => formatter.write_str("Generated"),
            Self::Explicit(schema) => formatter.debug_tuple("Explicit").field(schema).finish(),
        }
    }
}

/// One parameter of a config: its flat dotted name, the type its value reads into, and the
/// default served whenever the bundle says nothing usable about it.
#[derive(Debug, Clone)]
pub struct Parameter<T> {
    name: String,
    default: T,
    schema: SchemaSource,
    is_call_scoped: bool,
    is_prompt: bool,
}

impl<T> Parameter<T>
where
    T: Serialize + DeserializeOwned + Clone,
{
    /// A parameter `name` with `default`, whose schema is generated from `T`.
    pub fn new(name: impl Into<String>, default: T) -> Self
    where
        T: JsonSchema,
    {
        Self {
            name: name.into(),
            default,
            schema: SchemaSource::Generated(SchemaGenerator::subschema_for::<T>),
            is_call_scoped: false,
            is_prompt: false,
        }
    }

    /// A parameter `name` with `default`, whose schema is `schema` as given. The export adds the
    /// `default` and the markers to it.
    pub fn with_schema(name: impl Into<String>, default: T, schema: Map<String, Value>) -> Self {
        Self {
            name: name.into(),
            default,
            schema: SchemaSource::Explicit(schema),
            is_call_scoped: false,
            is_prompt: false,
        }
    }

    /// Mark the parameter call-scoped: a study that assigns per call may override it.
    #[must_use]
    pub const fn call_scoped(mut self) -> Self {
        self.is_call_scoped = true;
        self
    }

    /// The parameter's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The value served when the bundle says nothing usable.
    pub const fn default_value(&self) -> &T {
        &self.default
    }

    /// Whether a study that assigns per call may override it.
    pub const fn is_call_scoped(&self) -> bool {
        self.is_call_scoped
    }

    /// Whether the parameter is a prompt.
    pub const fn is_prompt(&self) -> bool {
        self.is_prompt
    }

    /// The value a call is served from `decision`, the outcome the call's evaluation gave this
    /// parameter's config: the override when there is one and it reads into `T`, otherwise the
    /// default. `None` is a call with no decision, as in safe mode.
    pub fn read(&self, decision: Option<&ConfigOutcome<'_>>) -> ParameterValue<T> {
        let raw = match decision {
            None => return self.served_default(DefaultReason::NoDecision),
            Some(ConfigOutcome::NotInBundle) => {
                return self.served_default(DefaultReason::NotInBundle);
            }
            Some(ConfigOutcome::InvalidDocument(_)) => {
                return self.served_default(DefaultReason::InvalidDocument);
            }
            Some(ConfigOutcome::Evaluated(evaluated)) => {
                let Some(raw) = evaluated.overrides().get(self.name.as_str()) else {
                    return self.served_default(DefaultReason::NotOverridden);
                };
                *raw
            }
        };
        serde_json::from_str(raw.get()).map_or_else(
            |_| self.served_default(DefaultReason::OverrideMismatch),
            |value| ParameterValue {
                value,
                source: ValueSource::Override,
            },
        )
    }

    fn served_default(&self, reason: DefaultReason) -> ParameterValue<T> {
        ParameterValue {
            value: self.default.clone(),
            source: ValueSource::Default(reason),
        }
    }
}

impl Parameter<String> {
    /// Mark the parameter a prompt, which the control plane shows and diffs as text.
    #[must_use]
    pub const fn prompt(mut self) -> Self {
        self.is_prompt = true;
        self
    }
}

/// The value a call is served for a parameter, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterValue<T> {
    /// The value.
    pub value: T,
    /// Where it came from.
    pub source: ValueSource,
}

/// Where a served value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueSource {
    /// The decision overrides the parameter: the document's value, or an assigned arm's.
    Override,
    /// The declared default, for the reason given.
    Default(DefaultReason),
}

/// Why a call is served a parameter's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultReason {
    /// The call has no decision: no bundle was ever held.
    NoDecision,
    /// The bundle does not list the config.
    NotInBundle,
    /// The document served for the config is refused by the evaluator.
    InvalidDocument,
    /// The decision does not override the parameter.
    NotOverridden,
    /// The override does not read into the declared type: the code changed since the document
    /// was saved.
    OverrideMismatch,
}

impl DefaultReason {
    /// The reason as a span records it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoDecision => "no_decision",
            Self::NotInBundle => "not_in_bundle",
            Self::InvalidDocument => "invalid_document",
            Self::NotOverridden => "not_overridden",
            Self::OverrideMismatch => "override_mismatch",
        }
    }
}

/// Why a declaration was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeclarationError {
    /// The name is empty.
    #[error("a parameter name must not be empty")]
    EmptyName,
    /// The name starts with [`RESERVED_PREFIX`], which is the SDK's.
    #[error("parameter `{0}` starts with `{RESERVED_PREFIX}`, which the SDK reserves")]
    Reserved(String),
    /// The set already declares the name.
    #[error("parameter `{0}` is already declared")]
    Duplicate(String),
    /// The default does not serialize to JSON; the text says why.
    #[error("the default of parameter `{name}` does not serialize: {reason}")]
    Default {
        /// The parameter.
        name: String,
        /// Why.
        reason: String,
    },
}

/// A parameter as a set holds it, apart from its type.
#[derive(Debug, Clone)]
struct Declared {
    default: Value,
    schema: SchemaSource,
    is_call_scoped: bool,
    is_prompt: bool,
}

/// The parameters of one config: the SDK's own, and those the customer's code declares.
#[derive(Debug, Clone)]
pub struct ParameterSet {
    config: String,
    declared: BTreeMap<String, Declared>,
}

impl ParameterSet {
    /// The set of config `config`, holding the SDK's own parameters.
    pub fn new(config: impl Into<String>) -> Self {
        let mut set = Self {
            config: config.into(),
            declared: BTreeMap::new(),
        };
        SdkParameters::new().declare_into(&mut set);
        set
    }

    /// The config the set belongs to.
    pub fn config(&self) -> &str {
        &self.config
    }

    /// Whether the set declares `name`.
    pub fn declares(&self, name: &str) -> bool {
        self.declared.contains_key(name)
    }

    /// The declared names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.declared.keys().map(String::as_str)
    }

    /// Declare `parameter`.
    ///
    /// # Errors
    ///
    /// [`DeclarationError`] when the name is empty, reserved or already declared, or the default
    /// does not serialize.
    pub fn declare<T>(&mut self, parameter: &Parameter<T>) -> Result<&mut Self, DeclarationError>
    where
        T: Serialize + DeserializeOwned + Clone,
    {
        if parameter.name.starts_with(RESERVED_PREFIX) {
            return Err(DeclarationError::Reserved(parameter.name.clone()));
        }
        self.insert(parameter)?;
        Ok(self)
    }

    /// Declare `parameter` without the reserved-prefix rule: the SDK's own declarations.
    fn insert<T>(&mut self, parameter: &Parameter<T>) -> Result<(), DeclarationError>
    where
        T: Serialize + DeserializeOwned + Clone,
    {
        if parameter.name.is_empty() {
            return Err(DeclarationError::EmptyName);
        }
        if self.declares(&parameter.name) {
            return Err(DeclarationError::Duplicate(parameter.name.clone()));
        }
        let default = serde_json::to_value(&parameter.default).map_err(|error| {
            DeclarationError::Default {
                name: parameter.name.clone(),
                reason: error.to_string(),
            }
        })?;
        self.declared.insert(
            parameter.name.clone(),
            Declared {
                default,
                schema: parameter.schema.clone(),
                is_call_scoped: parameter.is_call_scoped,
                is_prompt: parameter.is_prompt,
            },
        );
        Ok(())
    }

    /// The JSON Schema of the set, as the control plane takes it: an object whose `properties`
    /// are the parameters, each with its `default` and its markers, and whose `$defs` hold the
    /// definitions the generated schemas share.
    pub fn export_schema(&self) -> Value {
        let mut generator = SchemaSettings::draft2020_12().into_generator();
        let mut properties = Map::new();
        for (name, declared) in &self.declared {
            let mut schema = match &declared.schema {
                SchemaSource::Generated(generate) => object_schema(generate(&mut generator)),
                SchemaSource::Explicit(schema) => schema.clone(),
            };
            schema.insert("default".to_owned(), declared.default.clone());
            if declared.is_call_scoped {
                schema.insert(CALL_SCOPED_KEY.to_owned(), Value::Bool(true));
            }
            if declared.is_prompt {
                schema.insert(PROMPT_KEY.to_owned(), Value::Bool(true));
            }
            properties.insert(name.clone(), Value::Object(schema));
        }
        let mut document = Map::new();
        document.insert("$schema".to_owned(), Value::from(SCHEMA_DIALECT));
        document.insert("title".to_owned(), Value::from(self.config.as_str()));
        document.insert("type".to_owned(), Value::from("object"));
        document.insert("properties".to_owned(), Value::Object(properties));
        let definitions = generator.take_definitions(true);
        if !definitions.is_empty() {
            document.insert("$defs".to_owned(), Value::Object(definitions));
        }
        Value::Object(document)
    }
}

/// `schema` as an object, so a default and markers can sit beside its keywords: `true` is `{}`
/// and `false` is `{"not": {}}`.
fn object_schema(schema: Schema) -> Map<String, Value> {
    match schema.to_value() {
        Value::Object(object) => object,
        Value::Bool(false) => Map::from_iter([("not".to_owned(), Value::Object(Map::new()))]),
        _ => Map::new(),
    }
}
