//! Runs `test-vectors/runtime/units.json`: the canonical trace id, the call sequence a trace scope
//! gives its calls through to the arm of a study that hashes each call, and the hashed unit of an
//! exposure.

// Every temperature compared is a JSON literal read back unchanged, so equality is exact.
#![allow(clippy::float_cmp)]

mod support;

use std::{fs, path::PathBuf};

use serde::Deserialize;
use serde_json::Value;
use triplecloud_sdk::{
    delivery::{BundleDelivery, DeliveryOptions},
    parameters::Parameter,
    runtime::{Runtime, RuntimeOptions},
    telemetry::exposure_context_id,
    trace::{TraceId, TraceIdError, TraceIdentity},
};

use self::support::{
    ENVIRONMENT, PollScript, SDK_KEY, StubDelivery, TestSigner, full, key_list_body, now, payload,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vectors {
    workspace_id: String,
    config: String,
    document: Value,
    trace_id_bytes_cases: Vec<BytesCase>,
    trace_id_hex_cases: Vec<HexCase>,
    call_cases: Vec<CallCase>,
    exposure_cases: Vec<ExposureCase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExposureCase {
    name: String,
    workspace_id: String,
    unit: String,
    unit_id: String,
    context_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BytesCase {
    name: String,
    bytes: Vec<u8>,
    expect: TraceIdExpectation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HexCase {
    name: String,
    hex: String,
    expect: TraceIdExpectation,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum TraceIdExpectation {
    UnitId { unit_id: String },
    Error(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallCase {
    name: String,
    trace_id_bytes: Vec<u8>,
    calls: Vec<ExpectedCall>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedCall {
    call_sequence: u32,
    unit_id: String,
    /// For ports that expose the slot; the runtime here exposes the arm it leads to.
    #[allow(dead_code)]
    slot: u32,
    arm: String,
}

fn load() -> Vectors {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/runtime/units.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn expectation(trace_id: Result<TraceId, TraceIdError>) -> TraceIdExpectation {
    match trace_id {
        Ok(trace_id) => TraceIdExpectation::UnitId {
            unit_id: trace_id.to_string(),
        },
        Err(TraceIdError::Invalid) => TraceIdExpectation::Error("invalid".to_owned()),
        Err(TraceIdError::Malformed) => TraceIdExpectation::Error("malformed".to_owned()),
    }
}

#[test]
fn trace_ids_are_written_as_the_vectors_say() {
    let vectors = load();
    let mut failures = Vec::new();
    for case in &vectors.trace_id_bytes_cases {
        let bytes: [u8; 16] = case.bytes.as_slice().try_into().unwrap();
        let actual = expectation(TraceId::from_bytes(bytes));
        if actual != case.expect {
            failures.push(format!("{}: {actual:?}", case.name));
        }
    }
    for case in &vectors.trace_id_hex_cases {
        let actual = expectation(TraceId::from_hex(&case.hex));
        if actual != case.expect {
            failures.push(format!("{}: {actual:?}", case.name));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn calls_of_a_trace_hash_the_unit_ids_the_vectors_say() {
    let vectors = load();
    assert_eq!(vectors.workspace_id, support::WORKSPACE_ID);
    assert_eq!(vectors.config, "support-agent");
    let signer = TestSigner::new("k1", 1);
    let service = StubDelivery::start(key_list_body(&[&signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(1, &vectors.document.to_string())),
        "e1",
    ))]);
    let delivery = BundleDelivery::start(
        DeliveryOptions::new(
            service.base_url(),
            SDK_KEY,
            support::WORKSPACE_ID,
            ENVIRONMENT,
        )
        .with_clock(now),
    )
    .await
    .unwrap();
    let runtime = Runtime::new(delivery, RuntimeOptions::new()).unwrap();
    let temperature = Parameter::new("temperature", 0.0);

    let mut failures = Vec::new();
    for case in &vectors.call_cases {
        let bytes: [u8; 16] = case.trace_id_bytes.as_slice().try_into().unwrap();
        let trace_id = TraceId::from_bytes(bytes).unwrap();
        let scope = runtime.join_trace(TraceIdentity::new(trace_id));
        for expected in &case.calls {
            let call = scope.begin_call(&vectors.config).unwrap();
            let unit_id = format!("{trace_id}/{}", call.call_sequence());
            let arm = call.served().and_then(|served| match served {
                triplecloud_sdk::decision::ServedConfig::Evaluated(evaluated) => {
                    evaluated.studies()[0].arm().map(str::to_owned)
                }
                _ => None,
            });
            let served_temperature = call.read(&temperature).value;
            let expected_temperature = if expected.arm == "hot" { 1.5 } else { 0.1 };
            if call.call_sequence() != expected.call_sequence
                || unit_id != expected.unit_id
                || arm.as_deref() != Some(expected.arm.as_str())
                || served_temperature != expected_temperature
            {
                failures.push(format!(
                    "{} call {}: sequence {}, unit {unit_id}, arm {arm:?}, temperature \
                     {served_temperature}",
                    case.name,
                    expected.call_sequence,
                    call.call_sequence()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn exposures_hash_their_unit_as_the_vectors_say() {
    let vectors = load();
    assert!(!vectors.exposure_cases.is_empty());
    let failures: Vec<_> = vectors
        .exposure_cases
        .iter()
        .filter_map(|case| {
            let actual = exposure_context_id(&case.workspace_id, &case.unit, &case.unit_id);
            (actual != case.context_id).then(|| format!("{}: {actual}", case.name))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}
