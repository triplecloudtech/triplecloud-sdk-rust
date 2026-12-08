//! Runs the language-neutral vectors of `test-vectors/{hash,uniformity,anti_shuffle}.json` against
//! this crate.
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

const INDEX_PLACEHOLDER: &str = "{index}";

fn render_id(id_template: &str, index: u32) -> Result<String, String> {
    if id_template.matches(INDEX_PLACEHOLDER).count() != 1 {
        return Err(format!(
            "id_template {id_template:?} must contain {INDEX_PLACEHOLDER} exactly once"
        ));
    }
    Ok(id_template.replace(INDEX_PLACEHOLDER, &index.to_string()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UniformityFile {
    salt: String,
    workspace_id: String,
    id_count: u32,
    slot_count: u32,
    statistic: String,
    chi_square_critical_value: String,
    max_chi_square: f64,
    units: Vec<UniformityUnit>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UniformityUnit {
    unit: StudyUnit,
    id_template: String,
    sum_squared_deviation: u64,
}

/// The exact sum of squared deviations of the per-slot counts from the expected count.
fn sum_squared_deviation(vectors: &UniformityFile, unit: &UniformityUnit) -> Result<u64, String> {
    let mut observed = vec![0_u64; SLOT_COUNT as usize];
    for index in 0..vectors.id_count {
        let id = render_id(&unit.id_template, index)?;
        let slot = compute_slot(&vectors.salt, &vectors.workspace_id, unit.unit, &id);
        observed[slot as usize] += 1;
    }
    let expected = u64::from(vectors.id_count / vectors.slot_count);
    Ok(observed
        .iter()
        .map(|&count| count.abs_diff(expected).pow(2))
        .sum())
}

fn check_uniformity_unit(vectors: &UniformityFile, unit: &UniformityUnit) -> Result<(), String> {
    let sum = sum_squared_deviation(vectors, unit)?;
    if sum != unit.sum_squared_deviation {
        return Err(format!(
            "expected sum_squared_deviation {}, got {sum}",
            unit.sum_squared_deviation
        ));
    }
    let expected = f64::from(vectors.id_count) / f64::from(vectors.slot_count);
    #[allow(clippy::cast_precision_loss, reason = "the sum is far below 2^53")]
    let chi_square = sum as f64 / expected;
    if chi_square > vectors.max_chi_square {
        return Err(format!(
            "chi-square {chi_square} is above the maximum {}",
            vectors.max_chi_square
        ));
    }
    Ok(())
}

#[test]
fn uniformity_matches_the_vectors() {
    let vectors = load_vector_file::<UniformityFile>("uniformity.json");
    let mut failures = Vec::new();
    assert_eq!(
        vectors.slot_count, SLOT_COUNT,
        "slot_count is the contract's"
    );
    assert_eq!(
        vectors.id_count % vectors.slot_count,
        0,
        "id_count is a multiple of slot_count"
    );
    assert!(!vectors.statistic.is_empty(), "no statistic stated");
    assert!(
        !vectors.chi_square_critical_value.is_empty(),
        "no critical value method stated"
    );
    assert_eq!(vectors.units.len(), 5, "every unit type has an entry");

    for unit in &vectors.units {
        if let Err(reason) = check_uniformity_unit(&vectors, unit) {
            failures.push(format!("{}: {reason}", unit.unit.as_str()));
        }
    }

    fail_with("uniformity units", vectors.units.len(), &failures);
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AntiShuffleFile {
    salt: String,
    workspace_id: String,
    unit: StudyUnit,
    id_template: String,
    id_count: u32,
    treatment_start: u32,
    control_start: u32,
    steps: Vec<AntiShuffleStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AntiShuffleStep {
    width: u32,
    treatment_count: u32,
    control_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    Treatment,
    Control,
}

impl AntiShuffleFile {
    fn arm_of(&self, slot: u32, width: u32) -> Option<Arm> {
        let in_arm = |start: u32| (start..start + width).contains(&slot);
        if in_arm(self.treatment_start) {
            Some(Arm::Treatment)
        } else if in_arm(self.control_start) {
            Some(Arm::Control)
        } else {
            None
        }
    }
}

#[test]
fn anti_shuffle_matches_the_vectors() {
    let vectors = load_vector_file::<AntiShuffleFile>("anti_shuffle.json");
    assert!(
        vectors
            .steps
            .windows(2)
            .all(|pair| pair[0].width < pair[1].width),
        "steps ramp up: widths strictly increase"
    );
    assert!(
        vectors.steps.iter().all(|step| {
            vectors.treatment_start + step.width <= vectors.control_start
                && vectors.control_start + step.width <= SLOT_COUNT
        }),
        "the arms never overlap and stay inside the slots"
    );
    assert!(vectors.steps.len() >= 3, "a ramp has at least three steps");
    let mut counts = vec![(0_u32, 0_u32); vectors.steps.len()];
    let mut failures = Vec::new();

    for index in 0..vectors.id_count {
        let id = render_id(&vectors.id_template, index).unwrap();
        let slot = compute_slot(&vectors.salt, &vectors.workspace_id, vectors.unit, &id);
        let mut earlier: Option<Arm> = None;
        for (step, count) in vectors.steps.iter().zip(&mut counts) {
            let arm = vectors.arm_of(slot, step.width);
            match arm {
                Some(Arm::Treatment) => count.0 += 1,
                Some(Arm::Control) => count.1 += 1,
                None => {}
            }
            if earlier.is_some() && arm != earlier {
                failures.push(format!(
                    "{id}: was in {earlier:?} before width {} and is in {arm:?} after",
                    step.width
                ));
            }
            earlier = arm;
        }
    }

    for (step, &(treatment, control)) in vectors.steps.iter().zip(&counts) {
        if (treatment, control) != (step.treatment_count, step.control_count) {
            failures.push(format!(
                "width {}: expected counts ({}, {}), got ({treatment}, {control})",
                step.width, step.treatment_count, step.control_count
            ));
        }
    }

    fail_with("anti-shuffle checks", vectors.steps.len(), &failures);
}
