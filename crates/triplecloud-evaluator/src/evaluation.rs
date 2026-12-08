//! The decision for one request: per config named, the version served, the parameter overrides
//! and, per study, the unit hashed, the arm and why.
//!
//! The layer rules [`ConfigDocument::parse`](crate::document::ConfigDocument::parse) enforces make
//! the order in which assigned arms are laid over the defaults irrelevant: no parameter is
//! overridden from two layers, and a layer holds at most one assigned arm.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::value::RawValue;

use crate::{
    bucketing::compute_slot,
    context::RequestContext,
    document::{Study, StudyArm, StudyUnit},
    snapshot::{InvalidConfig, Resolution, ResolvedConfig},
};

/// What one request is served from the configs it named, in the order it named them.
#[derive(Debug)]
pub struct Decision<'s> {
    configs: Vec<ConfigDecision<'s>>,
}

impl<'s> Decision<'s> {
    pub(crate) const fn new(configs: Vec<ConfigDecision<'s>>) -> Self {
        Self { configs }
    }

    /// One decision per name requested, in request order; a name requested twice is answered
    /// twice.
    pub fn configs(&self) -> &[ConfigDecision<'s>] {
        &self.configs
    }
}

/// The decision for one config name of a request.
#[derive(Debug)]
pub struct ConfigDecision<'s> {
    name: String,
    outcome: ConfigOutcome<'s>,
}

impl<'s> ConfigDecision<'s> {
    /// Evaluates `resolution`, the config `name` resolves to for `context`, in the workspace
    /// whose id the slot hash takes.
    pub(crate) fn new(
        name: &str,
        resolution: Resolution<'s>,
        workspace_id: &str,
        context: &RequestContext<'_>,
    ) -> Self {
        let outcome = match resolution {
            Resolution::NotInBundle => ConfigOutcome::NotInBundle,
            Resolution::Invalid(invalid) => ConfigOutcome::InvalidDocument(invalid),
            Resolution::Resolved(resolved) => ConfigOutcome::Evaluated(
                EvaluatedConfig::from_resolved(&resolved, workspace_id, context),
            ),
        };
        Self {
            name: name.to_owned(),
            outcome,
        }
    }

    /// The config name as the request gave it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What the request is served for this config.
    pub const fn outcome(&self) -> &ConfigOutcome<'s> {
        &self.outcome
    }
}

/// What a request is served for one config.
#[derive(Debug)]
pub enum ConfigOutcome<'s> {
    /// The bundle does not list the config: the environment does not serve it.
    NotInBundle,
    /// The document served is refused by the shape or layer rules; nothing of it is used, and
    /// nothing falls back to another version.
    InvalidDocument(InvalidConfig<'s>),
    /// The document served, evaluated for the request.
    Evaluated(EvaluatedConfig<'s>),
}

/// A config document evaluated for one request.
#[derive(Debug)]
pub struct EvaluatedConfig<'s> {
    version_id: &'s str,
    is_pinned: bool,
    overrides: BTreeMap<&'s str, &'s RawValue>,
    studies: Vec<StudyDecision<'s>>,
}

impl<'s> EvaluatedConfig<'s> {
    /// Evaluates every study of the `resolved` document, in document order.
    fn from_resolved(
        resolved: &ResolvedConfig<'s>,
        workspace_id: &str,
        context: &RequestContext<'_>,
    ) -> Self {
        let document = resolved.document();
        let mut overrides: BTreeMap<&'s str, &'s RawValue> = document
            .parameters()
            .iter()
            .map(|(name, value)| (name.as_str(), &**value))
            .collect();
        let mut taken_layers: BTreeSet<&'s str> = BTreeSet::new();
        let studies = document
            .studies()
            .iter()
            .map(|study| {
                let decision =
                    StudyDecision::from_study(study, workspace_id, context, &taken_layers);
                if let Some(arm) = decision.arm {
                    taken_layers.insert(study.layer());
                    overrides.extend(
                        arm.parameters()
                            .iter()
                            .map(|(name, value)| (name.as_str(), &**value)),
                    );
                }
                decision
            })
            .collect();
        Self {
            version_id: resolved.version_id(),
            is_pinned: resolved.is_pinned(),
            overrides,
            studies,
        }
    }

    /// The id of the version served: the live version, or the pinned one.
    pub const fn version_id(&self) -> &'s str {
        self.version_id
    }

    /// Whether the version was served because the request's end user org is pinned to it.
    pub const fn is_pinned(&self) -> bool {
        self.is_pinned
    }

    /// The parameters the request is served: the document's `parameters` with the parameters of
    /// every assigned arm laid over them, each value as the JSON text it was written with.
    pub const fn overrides(&self) -> &BTreeMap<&'s str, &'s RawValue> {
        &self.overrides
    }

    /// One decision per study of the document, in document order.
    pub fn studies(&self) -> &[StudyDecision<'s>] {
        &self.studies
    }
}

/// How one study of a config treated the request.
#[derive(Debug)]
pub struct StudyDecision<'s> {
    study: &'s Study,
    unit: Option<StudyUnit>,
    arm: Option<&'s StudyArm>,
    reason: AssignmentReason,
}

impl<'s> StudyDecision<'s> {
    /// Evaluates `study` for the request; `taken_layers` are the layers of its document holding an
    /// arm assigned earlier in this request.
    fn from_study(
        study: &'s Study,
        workspace_id: &str,
        context: &RequestContext<'_>,
        taken_layers: &BTreeSet<&str>,
    ) -> Self {
        let unassigned = |reason| Self {
            study,
            unit: None,
            arm: None,
            reason,
        };
        if taken_layers.contains(study.layer()) {
            return unassigned(AssignmentReason::LayerTaken);
        }
        let Some(selected) = context.select_unit(study) else {
            return unassigned(AssignmentReason::UnitMissing);
        };
        let slot = compute_slot(study.salt(), workspace_id, selected.unit(), selected.id());
        let arm = study.arms().iter().find(|arm| arm.slots().contains(slot));
        Self {
            study,
            unit: Some(selected.unit()),
            arm,
            reason: if arm.is_some() {
                AssignmentReason::Assigned
            } else {
                AssignmentReason::NoArm
            },
        }
    }

    /// The study's name.
    pub fn study(&self) -> &'s str {
        self.study.name()
    }

    /// The layer the study belongs to.
    pub fn layer(&self) -> &'s str {
        self.study.layer()
    }

    /// The unit hashed: the study's own, or a later unit of its fallback chain. `None` when
    /// nothing was hashed: the request has no unit the study can use, or the layer was taken.
    pub const fn unit(&self) -> Option<StudyUnit> {
        self.unit
    }

    /// The name of the arm the request is in, whose parameters are in the overrides. `None` for
    /// every reason but [`AssignmentReason::Assigned`].
    pub fn arm(&self) -> Option<&'s str> {
        self.arm.map(StudyArm::name)
    }

    /// Why the request is, or is not, in an arm of the study.
    pub const fn reason(&self) -> AssignmentReason {
        self.reason
    }
}

/// Why a request is, or is not, in an arm of a study.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentReason {
    /// The unit's slot lies in an arm, and the request is in it.
    Assigned,
    /// The unit's slot lies in no arm. The layer stays free for a later study.
    NoArm,
    /// The request has no unit the study can use, so nothing was hashed. The layer stays free.
    UnitMissing,
    /// An earlier study of the same layer already assigned the request an arm, so this study is
    /// not evaluated: nothing is hashed, whatever the slot would have been. The first study in
    /// document order to assign an arm keeps the layer.
    LayerTaken,
}

impl AssignmentReason {
    /// The name of the reason in a decision and in the test vectors.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assigned => "assigned",
            Self::NoArm => "no_arm",
            Self::UnitMissing => "unit_missing",
            Self::LayerTaken => "layer_taken",
        }
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;
    use serde_json::{Value, json};

    use super::{AssignmentReason, ConfigOutcome, Decision, EvaluatedConfig};
    use crate::{
        context::RequestContext,
        document::StudyUnit,
        snapshot::Snapshot,
        wire::{BundlePayload, ConfigOverrides, PinnedOverrides},
    };

    const WORKSPACE_ID: &str = "0b6a2e4c-9d1f-4c3e-8a7b-5f2d1e0c9b8a";
    const SALT: &str = "layer-salt";
    // Slots of `SALT` and `WORKSPACE_ID`, computed by an independent Python `hashlib` script:
    // end_user u1 -> 1042, end_user u2 -> 5015, trace t1 -> 9715.
    const U1_SLOT: u32 = 1042;

    fn snapshot(configs: Vec<ConfigOverrides>) -> Snapshot {
        let payload = BundlePayload {
            serial: 7,
            workspace_id: WORKSPACE_ID.to_owned(),
            environment: "prod".to_owned(),
            configs,
            ..Default::default()
        };
        Snapshot::from_payload(&payload.encode_to_vec()).expect("the fixture payload is valid")
    }

    fn config(name: &str, version_id: &str, document: &[u8]) -> ConfigOverrides {
        ConfigOverrides {
            name: name.to_owned(),
            version_id: version_id.to_owned(),
            document: document.to_vec(),
            pins: Vec::new(),
        }
    }

    fn document(parameters: &Value, studies: &[Value]) -> Vec<u8> {
        json!({ "parameters": parameters, "studies": studies })
            .to_string()
            .into_bytes()
    }

    fn study(name: &str, unit: &str, layer: &str, fallback: &Value, arms: &[Value]) -> Value {
        json!({
            "name": name, "unit": unit, "layer": layer, "salt": SALT,
            "fallback": fallback, "arms": arms,
        })
    }

    fn arm(name: &str, start: u32, end: u32, parameters: &Value) -> Value {
        json!({ "name": name, "slots": [start, end], "parameters": parameters })
    }

    fn exclude() -> Value {
        json!({ "exclude": true })
    }

    fn evaluate_one<'s>(
        snapshot: &'s Snapshot,
        name: &str,
        context: &RequestContext<'_>,
    ) -> Decision<'s> {
        snapshot.evaluate(&[name], context)
    }

    /// The config of a decision for one name, which must be evaluated.
    fn evaluated<'d, 's>(decision: &'d Decision<'s>) -> &'d EvaluatedConfig<'s> {
        assert_eq!(decision.configs().len(), 1);
        evaluated_at(decision, 0)
    }

    fn evaluated_at<'d, 's>(decision: &'d Decision<'s>, index: usize) -> &'d EvaluatedConfig<'s> {
        match decision.configs()[index].outcome() {
            ConfigOutcome::Evaluated(evaluated) => evaluated,
            outcome @ (ConfigOutcome::NotInBundle | ConfigOutcome::InvalidDocument(_)) => {
                panic!("expected an evaluated config, got {outcome:?}")
            }
        }
    }

    type StudyRow<'a> = (
        &'a str,
        &'a str,
        Option<StudyUnit>,
        Option<&'a str>,
        AssignmentReason,
    );

    fn study_rows<'a>(config: &'a EvaluatedConfig<'_>) -> Vec<StudyRow<'a>> {
        config
            .studies()
            .iter()
            .map(|study| {
                (
                    study.study(),
                    study.layer(),
                    study.unit(),
                    study.arm(),
                    study.reason(),
                )
            })
            .collect()
    }

    fn override_texts<'a>(config: &'a EvaluatedConfig<'_>) -> Vec<(&'a str, &'a str)> {
        config
            .overrides()
            .iter()
            .map(|(&name, value)| (name, value.get()))
            .collect()
    }

    #[test]
    fn an_arm_owning_the_slot_assigns_the_request_and_overrides_the_defaults() {
        let snapshot = snapshot(vec![config(
            "assistant",
            "v1",
            &document(
                &json!({ "model": "base", "tone": "long" }),
                &[study(
                    "planner",
                    "end_user",
                    "l",
                    &exclude(),
                    &[arm("treatment", 0, 10_000, &json!({ "model": "o5" }))],
                )],
            ),
        )]);
        let context = RequestContext::new().with_end_user_id("u1");

        let decision = evaluate_one(&snapshot, "assistant", &context);

        assert_eq!(decision.configs()[0].name(), "assistant");
        let config = evaluated(&decision);
        assert_eq!((config.version_id(), config.is_pinned()), ("v1", false));
        assert_eq!(
            study_rows(config),
            vec![(
                "planner",
                "l",
                Some(StudyUnit::EndUser),
                Some("treatment"),
                AssignmentReason::Assigned
            )]
        );
        assert_eq!(
            override_texts(config),
            vec![("model", "\"o5\""), ("tone", "\"long\"")]
        );
    }

    #[test]
    fn the_slot_is_owned_by_the_arm_whose_range_holds_it_with_the_end_excluded() {
        let cases = [
            (0, U1_SLOT, None, AssignmentReason::NoArm),
            (U1_SLOT, U1_SLOT + 1, Some("a"), AssignmentReason::Assigned),
            (U1_SLOT + 1, 10_000, None, AssignmentReason::NoArm),
        ];
        let context = RequestContext::new().with_end_user_id("u1");
        for (start, end, expected_arm, expected_reason) in cases {
            let snapshot = snapshot(vec![config(
                "c",
                "v1",
                &document(
                    &json!({ "p": 0 }),
                    &[study(
                        "s",
                        "end_user",
                        "l",
                        &exclude(),
                        &[arm("a", start, end, &json!({ "p": 1 }))],
                    )],
                ),
            )]);

            let decision = evaluate_one(&snapshot, "c", &context);

            let config = evaluated(&decision);
            let expected_p = if expected_arm.is_some() { "1" } else { "0" };
            assert_eq!(
                study_rows(config),
                vec![(
                    "s",
                    "l",
                    Some(StudyUnit::EndUser),
                    expected_arm,
                    expected_reason
                )],
                "[{start}, {end})"
            );
            assert_eq!(
                override_texts(config),
                vec![("p", expected_p)],
                "[{start}, {end})"
            );
        }
    }

    #[test]
    fn a_missing_unit_with_exclude_skips_the_study_and_the_next_one_still_evaluates() {
        let snapshot = snapshot(vec![config(
            "c",
            "v1",
            &document(
                &json!({ "p": 0 }),
                &[
                    study(
                        "by-session",
                        "session",
                        "l1",
                        &exclude(),
                        &[arm("a", 0, 10_000, &json!({ "p": 1 }))],
                    ),
                    study(
                        "by-user",
                        "end_user",
                        "l2",
                        &exclude(),
                        &[arm("b", 0, 10_000, &json!({ "q": 2 }))],
                    ),
                ],
            ),
        )]);
        let context = RequestContext::new().with_end_user_id("u1");

        let decision = evaluate_one(&snapshot, "c", &context);

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![
                (
                    "by-session",
                    "l1",
                    None,
                    None,
                    AssignmentReason::UnitMissing
                ),
                (
                    "by-user",
                    "l2",
                    Some(StudyUnit::EndUser),
                    Some("b"),
                    AssignmentReason::Assigned
                ),
            ]
        );
        assert_eq!(override_texts(config), vec![("p", "0"), ("q", "2")]);
    }

    #[test]
    fn a_chain_records_the_unit_it_hashed() {
        let snapshot = snapshot(vec![config(
            "c",
            "v1",
            &document(
                &json!({}),
                &[study(
                    "s",
                    "session",
                    "l",
                    &json!({ "chain": ["session", "end_user"] }),
                    &[arm("a", 0, 10_000, &json!({}))],
                )],
            ),
        )]);
        let cases = [
            (
                RequestContext::new().with_end_user_id("u1"),
                StudyUnit::EndUser,
            ),
            (
                RequestContext::new()
                    .with_end_user_id("u1")
                    .with_session_id("s1"),
                StudyUnit::Session,
            ),
        ];
        for (context, expected_unit) in cases {
            let decision = evaluate_one(&snapshot, "c", &context);

            assert_eq!(
                study_rows(evaluated(&decision)),
                vec![(
                    "s",
                    "l",
                    Some(expected_unit),
                    Some("a"),
                    AssignmentReason::Assigned
                )]
            );
        }
    }

    /// Two studies of one layer that share a unit and a salt, whose chains fall through to
    /// different units: `first` hashes the end user into `[0, 5000)`, `second` the trace into
    /// `[5000, 10000)`.
    fn layer_with_diverging_chains() -> Snapshot {
        snapshot(vec![config(
            "c",
            "v1",
            &document(
                &json!({ "p": 0 }),
                &[
                    study(
                        "first",
                        "session",
                        "l",
                        &json!({ "chain": ["session", "end_user"] }),
                        &[arm("a", 0, 5000, &json!({ "p": 1 }))],
                    ),
                    study(
                        "second",
                        "session",
                        "l",
                        &json!({ "chain": ["session", "trace"] }),
                        &[arm("b", 5000, 10_000, &json!({ "p": 2, "q": 2 }))],
                    ),
                ],
            ),
        )])
    }

    #[test]
    fn a_study_whose_layer_already_holds_an_arm_is_layer_taken() {
        let snapshot = layer_with_diverging_chains();
        // u1 lands in `first`'s arm and t1 in `second`'s.
        let context = RequestContext::new()
            .with_end_user_id("u1")
            .with_trace_id("t1");

        let decision = evaluate_one(&snapshot, "c", &context);

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![
                (
                    "first",
                    "l",
                    Some(StudyUnit::EndUser),
                    Some("a"),
                    AssignmentReason::Assigned
                ),
                ("second", "l", None, None, AssignmentReason::LayerTaken),
            ]
        );
        assert_eq!(override_texts(config), vec![("p", "1")]);
    }

    #[test]
    fn a_taken_layer_is_layer_taken_whatever_the_study_would_hash() {
        let snapshot = layer_with_diverging_chains();
        let cases = [
            // `second` has no unit: its chain offers neither a session nor a trace.
            RequestContext::new().with_end_user_id("u1"),
            // Both studies hash s1 (slot 1742), which only `first`'s arm owns.
            RequestContext::new().with_session_id("s1"),
        ];
        for context in cases {
            let decision = evaluate_one(&snapshot, "c", &context);

            let config = evaluated(&decision);
            let rows = study_rows(config);
            assert_eq!(rows.len(), 2);
            assert_eq!(
                (rows[0].3, rows[0].4),
                (Some("a"), AssignmentReason::Assigned),
                "{context:?}"
            );
            assert_eq!(
                rows[1],
                ("second", "l", None, None, AssignmentReason::LayerTaken),
                "{context:?}"
            );
            assert_eq!(override_texts(config), vec![("p", "1")], "{context:?}");
        }
    }

    #[test]
    fn a_missing_unit_leaves_the_layer_free() {
        let snapshot = layer_with_diverging_chains();
        // `first` offers neither a session nor an end user; t1 lands in `second`'s arm.
        let context = RequestContext::new().with_trace_id("t1");

        let decision = evaluate_one(&snapshot, "c", &context);

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![
                ("first", "l", None, None, AssignmentReason::UnitMissing),
                (
                    "second",
                    "l",
                    Some(StudyUnit::Trace),
                    Some("b"),
                    AssignmentReason::Assigned
                ),
            ]
        );
        assert_eq!(override_texts(config), vec![("p", "2"), ("q", "2")]);
    }

    #[test]
    fn taken_layers_are_tracked_per_config_answer() {
        let snapshot = layer_with_diverging_chains();
        let context = RequestContext::new()
            .with_end_user_id("u1")
            .with_trace_id("t1");

        let decision = snapshot.evaluate(&["c", "c"], &context);

        assert_eq!(decision.configs().len(), 2);
        for index in 0..2 {
            let config = evaluated_at(&decision, index);
            assert_eq!(
                study_rows(config),
                vec![
                    (
                        "first",
                        "l",
                        Some(StudyUnit::EndUser),
                        Some("a"),
                        AssignmentReason::Assigned
                    ),
                    ("second", "l", None, None, AssignmentReason::LayerTaken),
                ],
                "answer {index}"
            );
            assert_eq!(override_texts(config), vec![("p", "1")], "answer {index}");
        }
    }

    #[test]
    fn a_slot_in_no_arm_leaves_the_layer_free() {
        let snapshot = layer_with_diverging_chains();
        // u2 lands outside `first`'s arm; t1 lands in `second`'s.
        let context = RequestContext::new()
            .with_end_user_id("u2")
            .with_trace_id("t1");

        let decision = evaluate_one(&snapshot, "c", &context);

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![
                (
                    "first",
                    "l",
                    Some(StudyUnit::EndUser),
                    None,
                    AssignmentReason::NoArm
                ),
                (
                    "second",
                    "l",
                    Some(StudyUnit::Trace),
                    Some("b"),
                    AssignmentReason::Assigned
                ),
            ]
        );
        assert_eq!(override_texts(config), vec![("p", "2"), ("q", "2")]);
    }

    #[test]
    fn each_name_is_answered_in_request_order() {
        let snapshot = snapshot(vec![
            config("valid", "valid-v1", &document(&json!({ "p": 1 }), &[])),
            config("invalid", "invalid-v1", b"not json"),
        ]);
        let context = RequestContext::new();

        let decision = snapshot.evaluate(&["valid", "missing", "invalid", "valid"], &context);

        let answers: Vec<(&str, &str)> = decision
            .configs()
            .iter()
            .map(|config| {
                let outcome = match config.outcome() {
                    ConfigOutcome::NotInBundle => "not_in_bundle",
                    ConfigOutcome::InvalidDocument(invalid) => {
                        assert_eq!(invalid.version_id(), "invalid-v1");
                        "invalid_document"
                    }
                    ConfigOutcome::Evaluated(evaluated) => {
                        assert_eq!(override_texts(evaluated), vec![("p", "1")]);
                        "evaluated"
                    }
                };
                (config.name(), outcome)
            })
            .collect();
        assert_eq!(
            answers,
            vec![
                ("valid", "evaluated"),
                ("missing", "not_in_bundle"),
                ("invalid", "invalid_document"),
                ("valid", "evaluated"),
            ]
        );
        assert!(snapshot.evaluate(&[], &context).configs().is_empty());
    }

    #[test]
    fn the_context_org_selects_a_pin_and_an_invalid_pin_spares_the_others() {
        let mut pinned = config("c", "live", &document(&json!({ "p": "live" }), &[]));
        pinned.pins = vec![
            PinnedOverrides {
                end_user_org_id: "org-a".to_owned(),
                version_id: "pin-a".to_owned(),
                document: b"not json".to_vec(),
            },
            PinnedOverrides {
                end_user_org_id: "org-b".to_owned(),
                version_id: "pin-b".to_owned(),
                document: document(&json!({ "p": "pin" }), &[]),
            },
        ];
        let snapshot = snapshot(vec![pinned]);
        let broken_pin_org = RequestContext::new().with_end_user_org_id("org-a");
        let valid_pin_org = RequestContext::new().with_end_user_org_id("org-b");

        let broken_pin_decision = evaluate_one(&snapshot, "c", &broken_pin_org);
        let valid_pin_decision = evaluate_one(&snapshot, "c", &valid_pin_org);
        let live_decision = evaluate_one(&snapshot, "c", &RequestContext::new());

        assert!(matches!(
            broken_pin_decision.configs()[0].outcome(),
            ConfigOutcome::InvalidDocument(invalid)
                if invalid.version_id() == "pin-a" && invalid.is_pinned()
        ));
        let valid_pin_config = evaluated(&valid_pin_decision);
        assert_eq!(
            (valid_pin_config.version_id(), valid_pin_config.is_pinned()),
            ("pin-b", true)
        );
        assert_eq!(override_texts(valid_pin_config), vec![("p", "\"pin\"")]);
        let live_config = evaluated(&live_decision);
        assert_eq!(
            (live_config.version_id(), live_config.is_pinned()),
            ("live", false)
        );
        assert_eq!(override_texts(live_config), vec![("p", "\"live\"")]);
    }

    #[test]
    fn a_big_integer_override_keeps_its_json_text() {
        let text = br#"{"parameters": {"limit": 1}, "studies": [{"name": "s", "unit": "end_user",
            "layer": "l", "salt": "layer-salt", "fallback": {"exclude": true}, "arms": [
            {"name": "a", "slots": [0, 10000],
             "parameters": {"limit": 123456789012345678901234567890}}]}]}"#;
        let snapshot = snapshot(vec![config("c", "v1", text)]);
        let context = RequestContext::new().with_end_user_id("u1");

        let decision = evaluate_one(&snapshot, "c", &context);

        assert_eq!(
            override_texts(evaluated(&decision)),
            vec![("limit", "123456789012345678901234567890")]
        );
    }

    #[test]
    fn reasons_have_their_wire_names() {
        let reasons = [
            (AssignmentReason::Assigned, "assigned"),
            (AssignmentReason::NoArm, "no_arm"),
            (AssignmentReason::UnitMissing, "unit_missing"),
            (AssignmentReason::LayerTaken, "layer_taken"),
        ];
        for (reason, wire_name) in reasons {
            assert_eq!(reason.as_str(), wire_name);
        }
    }
}
