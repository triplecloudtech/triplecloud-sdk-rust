//! Runs `test-vectors/verify/vectors.json` and `test-vectors/delta/vectors.json`, which the
//! control plane's signer and delta builder made, against this crate's verifier and delta
//! application.

use std::{fs, path::PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use prost::Message as _;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use triplecloud_sdk::{
    delta::{BundleDeltaError, apply_bundle_delta},
    verification::{BundleVerificationError, SigningKeyList, verify_bundle},
    wire::{BundleDelta, SignedBundle},
};

fn load(relative_path: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-vectors")
        .join(relative_path);
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn decode(text: &str) -> Vec<u8> {
    STANDARD.decode(text).unwrap()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyCase {
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    now: OffsetDateTime,
    bundle: String,
    expected: String,
    serial: Option<u64>,
}

const fn verification_outcome(error: BundleVerificationError) -> &'static str {
    match error {
        BundleVerificationError::UnknownKey => "unknown_key",
        BundleVerificationError::KeyNoLongerValid => "key_no_longer_valid",
        BundleVerificationError::MalformedEnvelope => "malformed_envelope",
        BundleVerificationError::InvalidSignature => "invalid_signature",
        BundleVerificationError::Expired => "expired",
        BundleVerificationError::OtherWorkspace => "other_workspace",
        BundleVerificationError::SdkTooOld { .. } => "sdk_too_old",
    }
}

#[test]
fn verify_vectors_pass() {
    let file = load("verify/vectors.json");
    let keys = SigningKeyList::from_json(
        &serde_json::to_vec(&serde_json::json!({ "items": file["keys"] })).unwrap(),
    )
    .unwrap();
    let workspace_id = file["workspace_id"].as_str().unwrap();
    let level = u32::try_from(file["sdk_feature_level"].as_u64().unwrap()).unwrap();
    let cases: Vec<VerifyCase> = serde_json::from_value(file["cases"].clone()).unwrap();
    assert!(!cases.is_empty());

    let failures: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            let envelope = SignedBundle::decode(decode(&case.bundle).as_slice()).unwrap();
            let outcome = verify_bundle(&envelope, workspace_id, &keys, case.now, level);
            let (actual, serial) = match &outcome {
                Ok(bundle) => ("accepted", Some(bundle.serial())),
                Err(error) => (verification_outcome(*error), None),
            };
            (actual != case.expected || serial != case.serial).then(|| {
                format!(
                    "{}: expected {} {:?}, got {actual} {serial:?}",
                    case.name, case.expected, case.serial
                )
            })
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeltaCase {
    name: String,
    delta: String,
    expected: String,
    bundle: Option<String>,
}

#[test]
fn delta_vectors_pass() {
    let file = load("delta/vectors.json");
    let base = decode(file["base_payload"].as_str().unwrap());
    let cases: Vec<DeltaCase> = serde_json::from_value(file["cases"].clone()).unwrap();
    assert!(!cases.is_empty());

    let failures: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            let delta = BundleDelta::decode(decode(&case.delta).as_slice()).unwrap();
            let outcome = apply_bundle_delta(&base, &delta);
            let (actual, bundle) = match outcome {
                Ok(bundle) => ("applied", Some(bundle.encode_to_vec())),
                Err(BundleDeltaError::CopyOutsideBase) => ("copy_outside_base", None),
                Err(BundleDeltaError::EmptyEdit) => ("empty_edit", None),
            };
            let expected_bundle = case.bundle.as_deref().map(decode);
            (actual != case.expected || bundle != expected_bundle)
                .then(|| format!("{}: expected {}, got {actual}", case.name, case.expected))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}
