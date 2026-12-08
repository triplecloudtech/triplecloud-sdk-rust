//! Runs the language-neutral vectors of `test-vectors/hash.json` against this crate.
//!
//! The format is described in `test-vectors/README.md`. Every case is checked and every failure
//! is collected, so one bad case does not hide the others.

use std::{fs, path::PathBuf};

use serde::Deserialize;
use serde_json::Value;
use triplecloud_evaluator::{
    bucketing::compute_slot,
    context::RequestContext,
    document::{SLOT_COUNT, StudyFallback, StudyUnit},
};

fn load_vector_file<T: for<'de> Deserialize<'de>>(file_name: &str) -> T {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-vectors")
        .join(file_name);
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

fn fail_with(section: &str, total: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} of {total} {section} failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HashFile {
    slot_cases: Vec<Value>,
    unit_cases: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotCase {
    name: String,
    salt: String,
    workspace_id: String,
    unit: StudyUnit,
    unit_id: String,
    digest_prefix_hex: String,
    slot: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitCase {
    name: String,
    context: VectorContext,
    unit: StudyUnit,
    fallback: VectorFallback,
    expect: UnitExpectation,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorContext {
    end_user_id: Option<String>,
    end_user_org_id: Option<String>,
    session_id: Option<String>,
    trace_id: Option<String>,
    call_sequence: Option<u32>,
}

impl VectorContext {
    fn to_request_context(&self) -> RequestContext<'_> {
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum VectorFallback {
    Exclude(bool),
    Chain(Vec<StudyUnit>),
}

impl VectorFallback {
    fn to_study_fallback(&self, unit: StudyUnit) -> Result<StudyFallback, String> {
        match self {
            Self::Exclude(true) => Ok(StudyFallback::Exclude),
            Self::Exclude(false) => Err("exclude must be true".to_owned()),
            Self::Chain(units) if units.first() == Some(&unit) && units.len() >= 2 => {
                Ok(StudyFallback::Chain(units.clone()))
            }
            Self::Chain(_) => Err("a chain has two or more units and starts with the unit".into()),
        }
    }
}

/// `"missing"`, or the unit and id selected.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum UnitExpectation {
    Missing(String),
    Selected(SelectedExpectation),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedExpectation {
    unit: StudyUnit,
    unit_id: String,
}

fn decode_hex_u64(hex: &str) -> Result<u64, String> {
    if hex.len() != 16 {
        return Err(format!("digest_prefix_hex {hex:?} is not 8 bytes"));
    }
    u64::from_str_radix(hex, 16)
        .map_err(|error| format!("digest_prefix_hex {hex:?} is not hex: {error}"))
}

fn check_slot_case(case: &SlotCase) -> Result<(), String> {
    let actual = compute_slot(&case.salt, &case.workspace_id, case.unit, &case.unit_id);
    if actual != case.slot {
        return Err(format!("expected slot {}, got {actual}", case.slot));
    }
    // The prefix is a debugging aid; this keeps the file honest about its own slot.
    let prefix = decode_hex_u64(&case.digest_prefix_hex)?;
    if prefix % u64::from(SLOT_COUNT) != u64::from(case.slot) {
        return Err(format!(
            "digest_prefix_hex {} does not reduce to slot {}",
            case.digest_prefix_hex, case.slot
        ));
    }
    Ok(())
}

fn check_unit_case(case: &UnitCase) -> Result<(), String> {
    let fallback = case.fallback.to_study_fallback(case.unit)?;
    let context = case.context.to_request_context();
    let selected = context.select_unit(case.unit, &fallback);
    match (&case.expect, selected) {
        (UnitExpectation::Missing(marker), _) if marker != "missing" => Err(format!(
            "expect {marker:?} is neither \"missing\" nor an object"
        )),
        (UnitExpectation::Missing(_), None) => Ok(()),
        (UnitExpectation::Missing(_), Some(selected)) => Err(format!(
            "expected missing, got {} {:?}",
            selected.unit().as_str(),
            selected.id()
        )),
        (UnitExpectation::Selected(expected), None) => Err(format!(
            "expected {} {:?}, got missing",
            expected.unit.as_str(),
            expected.unit_id
        )),
        (UnitExpectation::Selected(expected), Some(selected)) => {
            if selected.unit() == expected.unit && selected.id() == expected.unit_id {
                Ok(())
            } else {
                Err(format!(
                    "expected {} {:?}, got {} {:?}",
                    expected.unit.as_str(),
                    expected.unit_id,
                    selected.unit().as_str(),
                    selected.id()
                ))
            }
        }
    }
}

#[test]
fn hash_slot_cases_match_the_vectors() {
    let vectors = load_vector_file::<HashFile>("hash.json");
    let mut failures = Vec::new();
    let cases = parse_cases::<SlotCase>(&vectors.slot_cases, &mut failures);
    assert!(!vectors.slot_cases.is_empty(), "no slot cases");

    for case in &cases {
        if let Err(reason) = check_slot_case(case) {
            failures.push(format!("{}: {reason}", case.name));
        }
    }

    fail_with("slot cases", vectors.slot_cases.len(), &failures);
}

#[test]
fn hash_unit_cases_match_the_vectors() {
    let vectors = load_vector_file::<HashFile>("hash.json");
    let mut failures = Vec::new();
    let cases = parse_cases::<UnitCase>(&vectors.unit_cases, &mut failures);
    assert!(!vectors.unit_cases.is_empty(), "no unit cases");

    for case in &cases {
        if let Err(reason) = check_unit_case(case) {
            failures.push(format!("{}: {reason}", case.name));
        }
    }

    fail_with("unit cases", vectors.unit_cases.len(), &failures);
}
