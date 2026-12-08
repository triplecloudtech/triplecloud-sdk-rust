//! Runs the language-neutral vectors of `test-vectors/resolve.json` against this crate.
//!
//! The format is described in `test-vectors/README.md`. Every case is checked and every failure
//! is collected, so one bad case does not hide the others.

use std::{collections::BTreeMap, fs, path::PathBuf};

use prost::Message;
use serde::Deserialize;
use serde_json::{Map, Number, Value};
use triplecloud_evaluator::{
    snapshot::{Resolution, Snapshot, SnapshotError},
    wire::{BundlePayload, ConfigOverrides, PinnedOverrides},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorFile {
    bundles: BTreeMap<String, VectorBundle>,
    snapshot_cases: Vec<Value>,
    resolve_cases: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorBundle {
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotCase {
    name: String,
    bundle: Option<String>,
    payload_hex: Option<String>,
    expect: SnapshotExpectation,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SnapshotExpectation {
    Error {
        error: String,
    },
    Identity {
        workspace_id: String,
        environment: String,
        serial: u64,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveCase {
    name: String,
    bundle: String,
    config: String,
    end_user_org_id: Option<String>,
    expect: ResolveExpectation,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ResolveExpectation {
    Resolved {
        version_id: String,
        is_pinned: bool,
        parameters: Map<String, Value>,
        #[serde(default)]
        parameter_text: BTreeMap<String, String>,
    },
    InvalidDocument {
        version_id: String,
        is_pinned: bool,
    },
    NotInBundle,
}

fn load_vectors() -> VectorFile {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/resolve.json");
    let text = fs::read_to_string(&path).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn document_bytes(document: Option<&Value>, text: Option<&str>) -> Result<Vec<u8>, String> {
    match (document, text) {
        (Some(value), None) => serde_json::to_vec(value).map_err(|error| error.to_string()),
        (None, Some(text)) => Ok(text.as_bytes().to_vec()),
        (Some(_), Some(_)) => Err("both document and document_text are set".to_owned()),
        (None, None) => Err("neither document nor document_text is set".to_owned()),
    }
}

fn payload_bytes(vector: &VectorBundle) -> Result<Vec<u8>, String> {
    let mut configs = Vec::new();
    for config in &vector.configs {
        let mut pins = Vec::new();
        for pin in &config.pins {
            pins.push(PinnedOverrides {
                end_user_org_id: pin.end_user_org_id.clone(),
                version_id: pin.version_id.clone(),
                document: document_bytes(pin.document.as_ref(), pin.document_text.as_deref())
                    .map_err(|reason| format!("pin {:?}: {reason}", pin.end_user_org_id))?,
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
        serial: vector.serial,
        workspace_id: vector.workspace_id.clone(),
        environment: vector.environment.clone(),
        configs,
        min_sdk_feature_level: vector.min_sdk_feature_level,
        ..Default::default()
    }
    .encode_to_vec())
}

fn bundle_payload(vectors: &VectorFile, id: &str) -> Result<Vec<u8>, String> {
    let bundle = vectors
        .bundles
        .get(id)
        .ok_or_else(|| format!("unknown bundle {id:?}"))?;
    payload_bytes(bundle)
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("payload_hex has an odd number of digits".to_owned());
    }
    (0..hex.len())
        .step_by(2)
        .map(|start| {
            hex.get(start..start + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| format!("payload_hex has a non-hex digit near position {start}"))
        })
        .collect()
}

/// The name a case reports under: its `name` when it has one, else its position.
fn case_label(raw: &Value, index: usize) -> String {
    raw.get("name")
        .and_then(Value::as_str)
        .map_or_else(|| format!("case #{index}"), str::to_owned)
}

/// Parses each raw case; a malformed one becomes a failure and the rest still run.
fn parse_cases<T: for<'de> Deserialize<'de>>(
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

const fn error_kind(error: &SnapshotError) -> &'static str {
    match error {
        SnapshotError::Undecodable(_) => "undecodable",
        SnapshotError::FeatureLevelTooHigh { .. } => "feature_level_too_high",
        SnapshotError::DuplicateConfig(_) => "duplicate_config",
        SnapshotError::DuplicatePin { .. } => "duplicate_pin",
    }
}

fn snapshot_case_payload(vectors: &VectorFile, case: &SnapshotCase) -> Result<Vec<u8>, String> {
    match (&case.bundle, &case.payload_hex) {
        (Some(id), None) => bundle_payload(vectors, id),
        (None, Some(hex)) => decode_hex(hex),
        (Some(_), Some(_)) => Err("both bundle and payload_hex are set".to_owned()),
        (None, None) => Err("neither bundle nor payload_hex is set".to_owned()),
    }
}

fn check_snapshot_case(vectors: &VectorFile, case: &SnapshotCase) -> Result<(), String> {
    let payload = snapshot_case_payload(vectors, case)?;
    let result = Snapshot::from_payload(&payload);
    match (&case.expect, result) {
        (
            SnapshotExpectation::Identity {
                workspace_id,
                environment,
                serial,
            },
            Ok(snapshot),
        ) => {
            let actual = (
                snapshot.workspace_id(),
                snapshot.environment(),
                snapshot.serial(),
            );
            if actual == (workspace_id.as_str(), environment.as_str(), *serial) {
                Ok(())
            } else {
                Err(format!(
                    "expected identity ({workspace_id:?}, {environment:?}, {serial}), got {actual:?}"
                ))
            }
        }
        (SnapshotExpectation::Identity { .. }, Err(error)) => Err(format!(
            "expected a snapshot, got the error {}",
            error_kind(&error)
        )),
        (SnapshotExpectation::Error { error: expected }, Err(error)) => {
            if error_kind(&error) == expected {
                Ok(())
            } else {
                Err(format!(
                    "expected the error {expected}, got {}",
                    error_kind(&error)
                ))
            }
        }
        (SnapshotExpectation::Error { error: expected }, Ok(_)) => {
            Err(format!("expected the error {expected}, got a snapshot"))
        }
    }
}

fn check_resolved(
    resolved: &triplecloud_evaluator::snapshot::ResolvedConfig<'_>,
    expectation: &ResolveExpectation,
) -> Result<(), String> {
    let ResolveExpectation::Resolved {
        version_id,
        is_pinned,
        parameters,
        parameter_text,
    } = expectation
    else {
        return Err("expected another outcome, got resolved".to_owned());
    };
    let mut problems = Vec::new();
    if resolved.version_id() != version_id {
        problems.push(format!(
            "version_id: expected {version_id:?}, got {:?}",
            resolved.version_id()
        ));
    }
    if resolved.is_pinned() != *is_pinned {
        problems.push(format!(
            "is_pinned: expected {is_pinned}, got {}",
            resolved.is_pinned()
        ));
    }
    let mut actual = Map::new();
    for (name, value_text) in resolved.document().parameters() {
        match serde_json::from_str::<Value>(value_text.get()) {
            Ok(value) => {
                actual.insert(name.clone(), value);
            }
            Err(error) => problems.push(format!("parameter {name:?} is not JSON: {error}")),
        }
    }
    if !json_objects_match(parameters, &actual) {
        problems.push(format!(
            "parameters: expected {parameters:?}, got {actual:?}"
        ));
    }
    for (name, expected_text) in parameter_text {
        match resolved.document().parameters().get(name) {
            Some(value_text) if value_text.get() == expected_text => {}
            Some(value_text) => problems.push(format!(
                "parameter_text {name:?}: expected {expected_text}, got {}",
                value_text.get()
            )),
            None => problems.push(format!("parameter_text {name:?}: parameter is missing")),
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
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

fn json_objects_match(expected: &Map<String, Value>, actual: &Map<String, Value>) -> bool {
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

fn check_resolve_case(vectors: &VectorFile, case: &ResolveCase) -> Result<(), String> {
    let payload = bundle_payload(vectors, &case.bundle)?;
    let snapshot = Snapshot::from_payload(&payload)
        .map_err(|error| format!("the bundle was refused: {}", error_kind(&error)))?;
    let resolution = snapshot.resolve(&case.config, case.end_user_org_id.as_deref());
    match (&case.expect, resolution) {
        (ResolveExpectation::NotInBundle, Resolution::NotInBundle) => Ok(()),
        (
            ResolveExpectation::InvalidDocument {
                version_id,
                is_pinned,
            },
            Resolution::Invalid(invalid),
        ) => {
            if invalid.version_id() == version_id && invalid.is_pinned() == *is_pinned {
                Ok(())
            } else {
                Err(format!(
                    "expected invalid_document ({version_id:?}, pinned {is_pinned}), got ({:?}, pinned {})",
                    invalid.version_id(),
                    invalid.is_pinned()
                ))
            }
        }
        (expectation @ ResolveExpectation::Resolved { .. }, Resolution::Resolved(resolved)) => {
            check_resolved(&resolved, expectation)
        }
        (expectation, resolution) => Err(format!(
            "expected {expectation:?}, got {}",
            match resolution {
                Resolution::NotInBundle => "not_in_bundle",
                Resolution::Invalid(_) => "invalid_document",
                Resolution::Resolved(_) => "resolved",
            }
        )),
    }
}

fn fail_with(section: &str, total: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} of {total} {section} failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn snapshot_cases_match_the_vectors() {
    let vectors = load_vectors();
    let mut failures = Vec::new();
    let cases = parse_cases::<SnapshotCase>(&vectors.snapshot_cases, &mut failures);
    assert!(!vectors.snapshot_cases.is_empty(), "no snapshot cases");

    for case in &cases {
        if let Err(reason) = check_snapshot_case(&vectors, case) {
            failures.push(format!("{}: {reason}", case.name));
        }
    }

    fail_with("snapshot cases", vectors.snapshot_cases.len(), &failures);
}

#[test]
fn resolve_cases_match_the_vectors() {
    let vectors = load_vectors();
    let mut failures = Vec::new();
    let cases = parse_cases::<ResolveCase>(&vectors.resolve_cases, &mut failures);
    assert!(!vectors.resolve_cases.is_empty(), "no resolve cases");

    for case in &cases {
        if let Err(reason) = check_resolve_case(&vectors, case) {
            failures.push(format!("{}: {reason}", case.name));
        }
    }

    fail_with("resolve cases", vectors.resolve_cases.len(), &failures);
}
