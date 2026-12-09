//! Runs the language-neutral vectors of `test-vectors/evaluate/studies.json` and
//! `test-vectors/evaluate/tickets.json` against this crate.
//!
//! The format is described in `test-vectors/README.md`. Every case is checked and every failure
//! is collected, so one bad case does not hide the others.

mod support;

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use support::{
    VectorBundle, VectorContext, bundle_payload, check_parameter_texts, fail_with,
    json_objects_match, load_vector_file, parse_cases, parse_parameter_values, refuse_null,
};
use triplecloud_evaluator::{
    document::StudyUnit,
    evaluation::{ConfigDecision, ConfigOutcome, Decision, EvaluatedConfig, StudyDecision},
    snapshot::Snapshot,
    ticket::{TicketInput, TicketKey},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvaluateFile {
    bundles: BTreeMap<String, VectorBundle>,
    cases: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvaluateCase {
    name: String,
    bundle: String,
    configs: Vec<String>,
    context: VectorContext,
    expect: Vec<ConfigExpectation>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ConfigExpectation {
    NotInBundle {
        name: String,
    },
    InvalidDocument {
        name: String,
        version_id: String,
        is_pinned: bool,
    },
    Evaluated {
        name: String,
        version_id: String,
        is_pinned: bool,
        overrides: Map<String, Value>,
        #[serde(default)]
        override_text: BTreeMap<String, String>,
        studies: Vec<StudyExpectation>,
    },
}

impl ConfigExpectation {
    fn name(&self) -> &str {
        match self {
            Self::NotInBundle { name }
            | Self::InvalidDocument { name, .. }
            | Self::Evaluated { name, .. } => name,
        }
    }
}

/// A key that must be present and may be `null`, as `unit` and `arm` of a study are.
fn require_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StudyExpectation {
    study: String,
    layer: String,
    // A plain string, compared with the wire name of the unit served, so the expectation is not
    // read through the crate's own parser.
    #[serde(deserialize_with = "require_nullable")]
    unit: Option<String>,
    #[serde(deserialize_with = "require_nullable")]
    arm: Option<String>,
    reason: String,
}

impl StudyExpectation {
    fn check(&self, actual: &StudyDecision<'_>) -> Result<(), String> {
        let expected = (
            self.study.as_str(),
            self.layer.as_str(),
            self.unit.as_deref(),
            self.arm.as_deref(),
            self.reason.as_str(),
        );
        let found = (
            actual.study(),
            actual.layer(),
            actual.unit().map(StudyUnit::as_str),
            actual.arm(),
            actual.reason().as_str(),
        );
        if expected == found {
            Ok(())
        } else {
            Err(format!(
                "study (name, layer, unit, arm, reason): expected {expected:?}, got {found:?}"
            ))
        }
    }
}

fn check_evaluated(
    evaluated: &EvaluatedConfig<'_>,
    expectation: &ConfigExpectation,
) -> Result<(), String> {
    let ConfigExpectation::Evaluated {
        version_id,
        is_pinned,
        overrides,
        override_text,
        studies,
        ..
    } = expectation
    else {
        return Err("expected another outcome, got evaluated".to_owned());
    };
    let mut problems = Vec::new();
    let found = (evaluated.version_id(), evaluated.is_pinned());
    if found != (version_id.as_str(), *is_pinned) {
        problems.push(format!(
            "(version_id, is_pinned): expected ({version_id:?}, {is_pinned}), got {found:?}"
        ));
    }
    let actual_overrides = parse_parameter_values(
        evaluated
            .overrides()
            .iter()
            .map(|(&name, value)| (name, value.get())),
        &mut problems,
    );
    if !json_objects_match(overrides, &actual_overrides) {
        problems.push(format!(
            "overrides: expected {overrides:?}, got {actual_overrides:?}"
        ));
    }
    check_parameter_texts(
        "override_text",
        override_text,
        |name| evaluated.overrides().get(name).map(|value| value.get()),
        &mut problems,
    );
    if studies.len() == evaluated.studies().len() {
        for (index, (expected, actual)) in studies.iter().zip(evaluated.studies()).enumerate() {
            if let Err(reason) = expected.check(actual) {
                problems.push(format!("studies[{index}]: {reason}"));
            }
        }
    } else {
        problems.push(format!(
            "expected {} studies, got {}",
            studies.len(),
            evaluated.studies().len()
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

fn check_config(
    expectation: &ConfigExpectation,
    decision: &ConfigDecision<'_>,
) -> Result<(), String> {
    if decision.name() != expectation.name() {
        return Err(format!(
            "expected the config {:?}, got {:?}",
            expectation.name(),
            decision.name()
        ));
    }
    match (expectation, decision.outcome()) {
        (ConfigExpectation::NotInBundle { .. }, ConfigOutcome::NotInBundle) => Ok(()),
        (
            ConfigExpectation::InvalidDocument {
                version_id,
                is_pinned,
                ..
            },
            ConfigOutcome::InvalidDocument(invalid),
        ) => {
            let found = (invalid.version_id(), invalid.is_pinned());
            if found == (version_id.as_str(), *is_pinned) {
                Ok(())
            } else {
                Err(format!(
                    "invalid_document (version_id, is_pinned): expected ({version_id:?}, \
                     {is_pinned}), got {found:?}"
                ))
            }
        }
        (expectation, ConfigOutcome::Evaluated(evaluated)) => {
            check_evaluated(evaluated, expectation)
        }
        (expectation, outcome) => Err(format!(
            "expected {expectation:?}, got {}",
            match outcome {
                ConfigOutcome::NotInBundle => "not_in_bundle",
                ConfigOutcome::InvalidDocument(_) => "invalid_document",
                ConfigOutcome::Evaluated(_) => "evaluated",
            }
        )),
    }
}

/// The problems of `decision`'s configs against `expectations`, each labelled with `field` and
/// its index.
fn check_configs(
    field: &str,
    expectations: &[ConfigExpectation],
    decision: &Decision<'_>,
) -> Vec<String> {
    if decision.configs().len() != expectations.len() {
        return vec![format!(
            "expected {} config decisions, got {}",
            expectations.len(),
            decision.configs().len()
        )];
    }
    expectations
        .iter()
        .zip(decision.configs())
        .enumerate()
        .filter_map(|(index, (expectation, config))| {
            check_config(expectation, config)
                .err()
                .map(|reason| format!("{field}[{index}]: {reason}"))
        })
        .collect()
}

fn snapshot_of(bundles: &BTreeMap<String, VectorBundle>, id: &str) -> Result<Snapshot, String> {
    let payload = bundle_payload(bundles, id)?;
    Snapshot::from_payload(&payload).map_err(|error| format!("the bundle was refused: {error}"))
}

fn check_case(vectors: &EvaluateFile, case: &EvaluateCase) -> Result<(), String> {
    let snapshot = snapshot_of(&vectors.bundles, &case.bundle)?;
    let config_names: Vec<&str> = case.configs.iter().map(String::as_str).collect();
    let decision = snapshot.evaluate(&config_names, &case.context.to_request_context(), None);
    let problems = check_configs("expect", &case.expect, &decision);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

#[test]
fn evaluate_cases_match_the_vectors() {
    let vectors = load_vector_file::<EvaluateFile>("evaluate/studies.json");
    let mut failures = Vec::new();
    let cases = parse_cases::<EvaluateCase>(&vectors.cases, &mut failures);
    assert!(!vectors.cases.is_empty(), "no evaluate cases");

    for case in &cases {
        if let Err(reason) = check_case(&vectors, case) {
            failures.push(format!("{}: {reason}", case.name));
        }
    }

    fail_with("evaluate cases", vectors.cases.len(), &failures);
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketFile {
    ticket_key_hex: String,
    bundles: BTreeMap<String, VectorBundle>,
    cases: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketCase {
    name: String,
    bundle: String,
    configs: Vec<String>,
    context: VectorContext,
    #[serde(default, deserialize_with = "refuse_null")]
    ticket: Option<String>,
    #[serde(default, deserialize_with = "refuse_null")]
    ticket_from: Option<String>,
    expect: TicketExpectation,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketExpectation {
    configs: Vec<ConfigExpectation>,
    #[serde(deserialize_with = "require_nullable")]
    ticket: Option<String>,
    is_ticket_rejected: bool,
}

/// The bytes of lowercase or uppercase hexadecimal text.
fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err(format!("{text:?} has an odd number of digits"));
    }
    (0..text.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&text[index..index + 2], 16)
                .map_err(|error| format!("{text:?} is not hexadecimal: {error}"))
        })
        .collect()
}

/// The ticket `case` gives: its own, or the one expected from the earlier case it names.
fn incoming_ticket<'a>(
    case: &'a TicketCase,
    expected_ticket_by_case: &'a BTreeMap<&str, Option<String>>,
) -> Result<Option<&'a str>, String> {
    match (&case.ticket, &case.ticket_from) {
        (None, None) => Ok(None),
        (Some(ticket), None) => Ok(Some(ticket)),
        (None, Some(name)) => match expected_ticket_by_case.get(name.as_str()) {
            Some(Some(ticket)) => Ok(Some(ticket)),
            Some(None) => Err(format!("ticket_from {name:?} expects no ticket")),
            None => Err(format!("ticket_from {name:?} names no earlier case")),
        },
        (Some(_), Some(_)) => Err("both ticket and ticket_from are set".to_owned()),
    }
}

fn check_ticket_case(
    vectors: &TicketFile,
    key: &TicketKey,
    case: &TicketCase,
    incoming: Option<&str>,
) -> Result<(), String> {
    let snapshot = snapshot_of(&vectors.bundles, &case.bundle)?;
    let config_names: Vec<&str> = case.configs.iter().map(String::as_str).collect();
    let input = TicketInput::new(key);
    let input = incoming.map_or(input, |ticket| input.with_ticket(ticket));
    let decision = snapshot.evaluate(
        &config_names,
        &case.context.to_request_context(),
        Some(input),
    );
    let mut problems = check_configs("expect.configs", &case.expect.configs, &decision);
    if decision.ticket() != case.expect.ticket.as_deref() {
        problems.push(format!(
            "ticket: expected {:?}, got {:?}",
            case.expect.ticket,
            decision.ticket()
        ));
    }
    if decision.is_ticket_rejected() != case.expect.is_ticket_rejected {
        problems.push(format!(
            "is_ticket_rejected: expected {}, got {}",
            case.expect.is_ticket_rejected,
            decision.is_ticket_rejected()
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

#[test]
fn ticket_cases_match_the_vectors() {
    let vectors = load_vector_file::<TicketFile>("evaluate/tickets.json");
    let key = TicketKey::new(&decode_hex(&vectors.ticket_key_hex).unwrap()).unwrap();
    let mut failures = Vec::new();
    let cases = parse_cases::<TicketCase>(&vectors.cases, &mut failures);
    assert!(!vectors.cases.is_empty(), "no ticket cases");

    let mut expected_ticket_by_case = BTreeMap::new();
    for case in &cases {
        let outcome = incoming_ticket(case, &expected_ticket_by_case)
            .and_then(|incoming| check_ticket_case(&vectors, &key, case, incoming));
        if let Err(reason) = outcome {
            failures.push(format!("{}: {reason}", case.name));
        }
        expected_ticket_by_case.insert(case.name.as_str(), case.expect.ticket.clone());
    }

    fail_with("ticket cases", vectors.cases.len(), &failures);
}
