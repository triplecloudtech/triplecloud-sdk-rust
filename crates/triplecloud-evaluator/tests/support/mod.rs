//! What the vector runners share: loading a file, encoding its bundles, reading its contexts,
//! comparing JSON values, and collecting failures. The formats are described in
//! `test-vectors/README.md`.

// Each runner is its own test crate that uses a part of this module, the rest being dead to it.
// Its items are `pub` in a private module, as clippy's `redundant_pub_crate` asks, which
// `unreachable_pub` would flag.
#![allow(dead_code, unreachable_pub)]

use std::{collections::BTreeMap, fs, path::PathBuf};

use prost::Message;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value};
use triplecloud_evaluator::{
    context::RequestContext,
    wire::{BundlePayload, ConfigOverrides, PinnedOverrides},
};

/// Reads `test-vectors/<relative_path>` as `T`.
pub fn load_vector_file<T: for<'de> Deserialize<'de>>(relative_path: &str) -> T {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-vectors")
        .join(relative_path);
    let text = fs::read_to_string(&path).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// The name a case reports under: its `name` when it has one, else its position.
fn case_label(raw: &Value, index: usize) -> String {
    raw.get("name")
        .and_then(Value::as_str)
        .map_or_else(|| format!("case #{index}"), str::to_owned)
}

/// Parses each raw case; a malformed one becomes a failure and the rest still run.
pub fn parse_cases<T: for<'de> Deserialize<'de>>(
    raw_cases: &[Value],
    failures: &mut Vec<String>,
) -> Vec<T> {
    let mut cases = Vec::new();
    for (index, raw) in raw_cases.iter().enumerate() {
        match serde_json::from_value::<T>(raw.clone()) {
            Ok(case) => cases.push(case),
            Err(error) => failures.push(format!(
                "{}: malformed case: {error}",
                case_label(raw, index)
            )),
        }
    }
    cases
}

/// Fails once, listing every failure of `section`.
pub fn fail_with(section: &str, total: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} of {total} {section} failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorBundle {
    serial: u64,
    workspace_id: String,
    environment: String,
    #[serde(default)]
    min_sdk_feature_level: u32,
    configs: Vec<VectorConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorConfig {
    name: String,
    version_id: String,
    document: Option<Value>,
    document_text: Option<String>,
    #[serde(default)]
    pins: Vec<VectorPin>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorPin {
    end_user_org_id: String,
    version_id: String,
    document: Option<Value>,
    document_text: Option<String>,
}

fn document_bytes(document: Option<&Value>, text: Option<&str>) -> Result<Vec<u8>, String> {
    match (document, text) {
        (Some(value), None) => serde_json::to_vec(value).map_err(|error| error.to_string()),
        (None, Some(text)) => Ok(text.as_bytes().to_vec()),
        (Some(_), Some(_)) => Err("both document and document_text are set".to_owned()),
        (None, None) => Err("neither document nor document_text is set".to_owned()),
    }
}

impl VectorBundle {
    /// The bundle encoded as a `BundlePayload`, configs and pins in the order listed.
    fn to_payload(&self) -> Result<Vec<u8>, String> {
        let mut configs = Vec::new();
        for config in &self.configs {
            let mut pins = Vec::new();
            for pin in &config.pins {
                pins.push(PinnedOverrides {
                    end_user_org_id: pin.end_user_org_id.clone(),
                    version_id: pin.version_id.clone(),
                    document: document_bytes(pin.document.as_ref(), pin.document_text.as_deref())
                        .map_err(|reason| {
                        format!("pin {:?}: {reason}", pin.end_user_org_id)
                    })?,
                });
            }
            configs.push(ConfigOverrides {
                name: config.name.clone(),
                version_id: config.version_id.clone(),
                document: document_bytes(config.document.as_ref(), config.document_text.as_deref())
                    .map_err(|reason| format!("config {:?}: {reason}", config.name))?,
                pins,
            });
        }
        Ok(BundlePayload {
            serial: self.serial,
            workspace_id: self.workspace_id.clone(),
            environment: self.environment.clone(),
            configs,
            min_sdk_feature_level: self.min_sdk_feature_level,
            ..Default::default()
        }
        .encode_to_vec())
    }
}

/// The payload of the bundle `id` of `bundles`.
pub fn bundle_payload(
    bundles: &BTreeMap<String, VectorBundle>,
    id: &str,
) -> Result<Vec<u8>, String> {
    let bundle = bundles
        .get(id)
        .ok_or_else(|| format!("unknown bundle {id:?}"))?;
    bundle.to_payload()
}

/// A field that is absent or a value; `null` is refused, as `test-vectors/README.md` states for a
/// context field.
pub fn refuse_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorContext {
    #[serde(default, deserialize_with = "refuse_null")]
    end_user_id: Option<String>,
    #[serde(default, deserialize_with = "refuse_null")]
    end_user_org_id: Option<String>,
    #[serde(default, deserialize_with = "refuse_null")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "refuse_null")]
    trace_id: Option<String>,
    #[serde(default, deserialize_with = "refuse_null")]
    call_sequence: Option<u32>,
}

impl VectorContext {
    pub fn to_request_context(&self) -> RequestContext<'_> {
        let mut context = RequestContext::new();
        if let Some(end_user_id) = &self.end_user_id {
            context = context.with_end_user_id(end_user_id);
        }
        if let Some(end_user_org_id) = &self.end_user_org_id {
            context = context.with_end_user_org_id(end_user_org_id);
        }
        if let Some(session_id) = &self.session_id {
            context = context.with_session_id(session_id);
        }
        if let Some(trace_id) = &self.trace_id {
            context = context.with_trace_id(trace_id);
        }
        if let Some(call_sequence) = self.call_sequence {
            context = context.with_call_sequence(call_sequence);
        }
        context
    }
}

/// Whether two JSON values are equal, numbers compared by value as `test-vectors/README.md` states.
fn json_values_match(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Number(expected), Value::Number(actual)) => numbers_match(expected, actual),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| json_values_match(expected, actual))
        }
        (Value::Object(expected), Value::Object(actual)) => json_objects_match(expected, actual),
        (
            Value::Null
            | Value::Bool(_)
            | Value::String(_)
            | Value::Number(_)
            | Value::Array(_)
            | Value::Object(_),
            _,
        ) => expected == actual,
    }
}

/// Whether two JSON objects hold the same keys with matching values.
pub fn json_objects_match(expected: &Map<String, Value>, actual: &Map<String, Value>) -> bool {
    expected.len() == actual.len()
        && expected.iter().all(|(key, expected)| {
            actual
                .get(key)
                .is_some_and(|actual| json_values_match(expected, actual))
        })
}

/// Integers compare exactly; a pair with a float compares as doubles, so `1` equals `1.0`.
fn numbers_match(expected: &Number, actual: &Number) -> bool {
    match (expected.as_i128(), actual.as_i128()) {
        (Some(expected), Some(actual)) => expected == actual,
        (None, _) | (_, None) => expected.as_f64() == actual.as_f64(),
    }
}

/// The parameters of a served config as JSON values, parsed from their JSON text; a value that
/// does not parse is a problem.
pub fn parse_parameter_values<'a>(
    parameters: impl Iterator<Item = (&'a str, &'a str)>,
    problems: &mut Vec<String>,
) -> Map<String, Value> {
    let mut values = Map::new();
    for (name, value_text) in parameters {
        match serde_json::from_str::<Value>(value_text) {
            Ok(value) => {
                values.insert(name.to_owned(), value);
            }
            Err(error) => problems.push(format!("parameter {name:?} is not JSON: {error}")),
        }
    }
    values
}

/// Checks each entry of `expected_texts`, a parameter name and the exact JSON text it is served
/// with, against `served_text`; `field` names the vector field in a problem.
pub fn check_parameter_texts<'a>(
    field: &str,
    expected_texts: &BTreeMap<String, String>,
    served_text: impl Fn(&str) -> Option<&'a str>,
    problems: &mut Vec<String>,
) {
    for (name, expected_text) in expected_texts {
        match served_text(name) {
            Some(text) if text == expected_text => {}
            Some(text) => problems.push(format!(
                "{field} {name:?}: expected {expected_text}, got {text}"
            )),
            None => problems.push(format!("{field} {name:?}: parameter is missing")),
        }
    }
}
