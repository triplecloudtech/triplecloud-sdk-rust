//! Runs the language-neutral vectors of `test-vectors/resolve.json` against this crate.
//!
//! The format is described in `test-vectors/README.md`. Every case is checked and every failure
//! is collected, so one bad case does not hide the others.

mod support;

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};
use support::{
    VectorBundle, bundle_payload, check_parameter_texts, fail_with, json_objects_match,
    load_vector_file, parse_cases, parse_parameter_values,
};
use triplecloud_evaluator::snapshot::{Resolution, ResolvedConfig, Snapshot, SnapshotError};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorFile {
    bundles: BTreeMap<String, VectorBundle>,
    snapshot_cases: Vec<Value>,
    resolve_cases: Vec<Value>,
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
        (Some(id), None) => bundle_payload(&vectors.bundles, id),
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
    resolved: &ResolvedConfig<'_>,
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
    let actual = parse_parameter_values(
        resolved
            .document()
            .parameters()
            .iter()
            .map(|(name, value)| (name.as_str(), value.get())),
        &mut problems,
    );
    if !json_objects_match(parameters, &actual) {
        problems.push(format!(
            "parameters: expected {parameters:?}, got {actual:?}"
        ));
    }
    check_parameter_texts(
        "parameter_text",
        parameter_text,
        |name| {
            resolved
                .document()
                .parameters()
                .get(name)
                .map(|value| value.get())
        },
        &mut problems,
    );
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

fn check_resolve_case(vectors: &VectorFile, case: &ResolveCase) -> Result<(), String> {
    let payload = bundle_payload(&vectors.bundles, &case.bundle)?;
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

#[test]
fn snapshot_cases_match_the_vectors() {
    let vectors = load_vector_file::<VectorFile>("resolve.json");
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
    let vectors = load_vector_file::<VectorFile>("resolve.json");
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
