//! The decision for one request: per config named, the version served, the parameter overrides
//! and, per study, the unit hashed, the arm and why; and the session ticket the session holds next.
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
    snapshot::{InvalidConfig, Resolution, ResolvedConfig, Snapshot},
    ticket::{SessionTicket, TicketEntry, TicketInput, TicketKey},
};

/// What one request is served from the configs it named, in the order it named them.
#[derive(Debug)]
pub struct Decision<'s> {
    configs: Vec<ConfigDecision<'s>>,
    ticket: Option<String>,
    is_ticket_rejected: bool,
}

impl<'s> Decision<'s> {
    /// One decision per name requested, in request order; a name requested twice is answered
    /// twice.
    pub fn configs(&self) -> &[ConfigDecision<'s>] {
        &self.configs
    }

    /// The session ticket for the session to hold from now on: every entry of the ticket it held,
    /// plus the frozen studies first evaluated in this call. `None` without a ticket input, for a
    /// context without a session id, and when the session has met no frozen study.
    pub fn ticket(&self) -> Option<&str> {
        self.ticket.as_deref()
    }

    /// Whether the ticket given was ignored: it does not verify with the key, it is bound to
    /// another workspace, environment or session, or the context has no session id. Every study
    /// was then evaluated as for a session that holds no ticket.
    pub const fn is_ticket_rejected(&self) -> bool {
        self.is_ticket_rejected
    }
}

/// The session ticket side of one evaluation call: the ticket the session holds, if it is
/// accepted, and the ticket issued.
pub(crate) struct TicketExchange<'k> {
    issuer: Option<TicketIssuer<'k>>,
    is_rejected: bool,
}

/// Issues the ticket of a call that has a key and a session id.
struct TicketIssuer<'k> {
    key: &'k TicketKey,
    accepted: Option<SessionTicket>,
    /// The entries this call adds, apart from `accepted` so that a config answered twice reads the
    /// same ticket both times.
    added: SessionTicket,
}

impl<'k> TicketExchange<'k> {
    /// Verifies the ticket of `input` and binds it to the snapshot's workspace and environment and
    /// to `session_id`.
    pub(crate) fn from_input(
        input: Option<TicketInput<'k>>,
        snapshot: &Snapshot,
        session_id: Option<&str>,
    ) -> Self {
        let Some(input) = input else {
            return Self {
                issuer: None,
                is_rejected: false,
            };
        };
        let Some(session_id) = session_id else {
            // A ticket cannot be bound to a request without a session: none is read or issued.
            return Self {
                issuer: None,
                is_rejected: input.ticket().is_some(),
            };
        };
        let verified = input.ticket().map(|text| {
            SessionTicket::decode(text, input.key())
                .ok()
                .filter(|ticket| {
                    ticket.is_bound_to(snapshot.workspace_id(), snapshot.environment(), session_id)
                })
        });
        let is_rejected = matches!(verified, Some(None));
        // The serial is the one of a session's first ticket; an accepted ticket keeps its own.
        let added = SessionTicket::new(
            snapshot.workspace_id().to_owned(),
            snapshot.environment().to_owned(),
            session_id.to_owned(),
            snapshot.serial(),
        );
        Self {
            issuer: Some(TicketIssuer {
                key: input.key(),
                accepted: verified.flatten(),
                added,
            }),
            is_rejected,
        }
    }

    /// The ticket the session holds, verified and bound to the request's session.
    pub(crate) fn accepted(&self) -> Option<&SessionTicket> {
        self.issuer.as_ref()?.accepted.as_ref()
    }

    /// Records what `decision` gave the frozen studies the accepted ticket does not hold.
    pub(crate) fn record(&mut self, decision: &ConfigDecision<'_>) {
        let Some(issuer) = &mut self.issuer else {
            return;
        };
        let evaluated = match decision.outcome() {
            ConfigOutcome::Evaluated(evaluated) => evaluated,
            ConfigOutcome::NotInBundle | ConfigOutcome::InvalidDocument(_) => return,
        };
        for study in &evaluated.studies {
            let is_held = issuer
                .accepted
                .as_ref()
                .is_some_and(|ticket| ticket.entry(decision.name(), study.study()).is_some());
            let is_recorded = issuer.added.entry(decision.name(), study.study()).is_some();
            if study.study.unit().is_frozen_for_session() && !is_held && !is_recorded {
                let entry = TicketEntry::new(study.unit, study.arm().map(str::to_owned));
                issuer.added.record(decision.name(), study.study(), entry);
            }
        }
    }

    /// The decision of the call: `configs`, and the ticket issued from the accepted one and the
    /// entries recorded.
    pub(crate) fn close(self, configs: Vec<ConfigDecision<'_>>) -> Decision<'_> {
        let ticket = self.issuer.and_then(|issuer| {
            let ticket = match issuer.accepted {
                Some(mut accepted) => {
                    accepted.record_all(issuer.added);
                    accepted
                }
                None => issuer.added,
            };
            (!ticket.is_empty()).then(|| ticket.encode(issuer.key))
        });
        Decision {
            configs,
            ticket,
            is_ticket_rejected: self.is_rejected,
        }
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
    /// whose id the slot hash takes, keeping what the session `ticket` holds.
    pub(crate) fn new(
        name: &str,
        resolution: Resolution<'s>,
        workspace_id: &str,
        context: &RequestContext<'_>,
        ticket: Option<&SessionTicket>,
    ) -> Self {
        let outcome = match resolution {
            Resolution::NotInBundle => ConfigOutcome::NotInBundle,
            Resolution::Invalid(invalid) => ConfigOutcome::InvalidDocument(invalid),
            Resolution::Resolved(resolved) => ConfigOutcome::Evaluated(
                EvaluatedConfig::from_resolved(&resolved, name, workspace_id, context, ticket),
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
    /// Evaluates every study of the `resolved` document of `config_name`, in document order.
    fn from_resolved(
        resolved: &ResolvedConfig<'s>,
        config_name: &str,
        workspace_id: &str,
        context: &RequestContext<'_>,
        ticket: Option<&SessionTicket>,
    ) -> Self {
        let document = resolved.document();
        let mut overrides: BTreeMap<&'s str, &'s RawValue> = document
            .parameters()
            .iter()
            .map(|(name, value)| (name.as_str(), &**value))
            .collect();
        // A pass of its own: the study whose arm the ticket holds may come after a study of its
        // layer that it keeps out.
        let held_by_ticket = document
            .studies()
            .iter()
            .filter(|study| {
                Self::find_ticket_entry(ticket, config_name, study)
                    .is_some_and(|entry| entry.arm().is_some())
            })
            .map(Study::layer)
            .collect();
        let mut layers = TakenLayers {
            held_by_ticket,
            taken: BTreeSet::new(),
        };
        let studies = document
            .studies()
            .iter()
            .map(|study| {
                let ticket_entry = Self::find_ticket_entry(ticket, config_name, study);
                let decision =
                    StudyDecision::from_study(study, workspace_id, context, &layers, ticket_entry);
                if decision.takes_layer() {
                    layers.taken.insert(study.layer());
                }
                if let Some(arm) = decision.arm {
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

    /// What `ticket` holds for `study` of `config_name`; only a frozen study is read from it.
    fn find_ticket_entry<'t>(
        ticket: Option<&'t SessionTicket>,
        config_name: &str,
        study: &Study,
    ) -> Option<&'t TicketEntry> {
        if study.unit().is_frozen_for_session() {
            ticket?.entry(config_name, study.name())
        } else {
            None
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

/// The layers of one config answer that a study can no longer take.
struct TakenLayers<'s> {
    /// Layers where the session ticket holds an arm in a study of the document.
    held_by_ticket: BTreeSet<&'s str>,
    /// Layers an earlier study of this answer took: see [`StudyDecision::takes_layer`].
    taken: BTreeSet<&'s str>,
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
    /// Evaluates `study` for the request: `layer_taken` when an earlier study of this config
    /// answer took the layer, else from `ticket_entry` when the session ticket holds the study,
    /// else by hash unless the ticket holds an arm in another study of the layer.
    fn from_study(
        study: &'s Study,
        workspace_id: &str,
        context: &RequestContext<'_>,
        layers: &TakenLayers<'_>,
        ticket_entry: Option<&TicketEntry>,
    ) -> Self {
        let unassigned = |reason| Self {
            study,
            unit: None,
            arm: None,
            reason,
        };
        if layers.taken.contains(study.layer()) {
            return unassigned(AssignmentReason::LayerTaken);
        }
        if let Some(entry) = ticket_entry {
            return Self::from_ticket_entry(study, entry);
        }
        if layers.held_by_ticket.contains(study.layer()) {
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

    /// Keeps the unit and the arm `entry` holds for `study`.
    fn from_ticket_entry(study: &'s Study, entry: &TicketEntry) -> Self {
        let Some(arm_name) = entry.arm() else {
            return Self {
                study,
                unit: entry.unit(),
                arm: None,
                reason: AssignmentReason::FromTicket,
            };
        };
        let arm = study.arms().iter().find(|arm| arm.name() == arm_name);
        Self {
            study,
            unit: entry.unit(),
            arm,
            reason: if arm.is_some() {
                AssignmentReason::FromTicket
            } else {
                AssignmentReason::ArmGone
            },
        }
    }

    /// Whether the study takes its layer for the later studies of its config answer: it holds an
    /// arm, or the session ticket holds an arm for it that the study no longer has.
    const fn takes_layer(&self) -> bool {
        match self.reason {
            AssignmentReason::Assigned | AssignmentReason::FromTicket => self.arm.is_some(),
            AssignmentReason::ArmGone => true,
            AssignmentReason::NoArm
            | AssignmentReason::UnitMissing
            | AssignmentReason::LayerTaken => false,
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

    /// The unit hashed: the study's own, or a later unit of its fallback chain; for a study the
    /// session ticket holds, the unit it recorded. `None` when nothing was hashed: the request has
    /// no unit the study can use, or the layer was taken.
    pub const fn unit(&self) -> Option<StudyUnit> {
        self.unit
    }

    /// The name of the arm the request is in, whose parameters are in the overrides. `None` for
    /// every reason but [`AssignmentReason::Assigned`] and [`AssignmentReason::FromTicket`].
    pub fn arm(&self) -> Option<&'s str> {
        self.arm.map(StudyArm::name)
    }

    /// Why the request is, or is not, in an arm of the study.
    pub const fn reason(&self) -> AssignmentReason {
        self.reason
    }

    /// The names of the parameters the arm the request is in lays over the document's, in name
    /// order; none when the request is in no arm.
    pub fn arm_parameter_names(&self) -> impl Iterator<Item = &'s str> + use<'s> {
        self.arm
            .into_iter()
            .flat_map(|arm| arm.parameters().keys().map(String::as_str))
    }

    /// The names of the parameters any arm of the study lays over the document's, whatever arm
    /// the request is in: what reading tells a request in the study from one outside it. A name
    /// several arms override comes once per arm.
    pub fn study_parameter_names(&self) -> impl Iterator<Item = &'s str> + use<'s> {
        self.study
            .arms()
            .iter()
            .flat_map(|arm| arm.parameters().keys().map(String::as_str))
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
    /// The study's layer is taken, so the study is not evaluated. A layer is taken in two ways:
    /// - a study earlier in the same config answer took it, being [`AssignmentReason::Assigned`],
    ///   [`AssignmentReason::FromTicket`] with an arm, or [`AssignmentReason::ArmGone`];
    /// - for a study the session ticket does not hold, the ticket holds an arm in another study of
    ///   the layer in this document, before or after it, whether the document still has that arm
    ///   or not.
    ///
    /// Nothing is hashed, whatever the slot would have been, and a ticket entry the study has
    /// stays as it was. A frozen study first evaluated so is recorded in the ticket with no unit
    /// and no arm.
    LayerTaken,
    /// The session ticket holds the study: the request keeps the unit and the arm it recorded,
    /// with the arm's parameters as the document now states them, or no arm when it recorded none.
    /// An arm kept so takes the layer as an assigned arm does.
    FromTicket,
    /// The session ticket holds an arm the study no longer has: the study gives the request
    /// nothing, and the ticket keeps the entry as it was. The study still takes its layer.
    ArmGone,
}

impl AssignmentReason {
    /// The name of the reason in a decision and in the test vectors.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assigned => "assigned",
            Self::NoArm => "no_arm",
            Self::UnitMissing => "unit_missing",
            Self::LayerTaken => "layer_taken",
            Self::FromTicket => "from_ticket",
            Self::ArmGone => "arm_gone",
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
        ticket::{SessionTicket, TicketEntry, TicketInput, TicketKey},
        wire::{BundlePayload, ConfigOverrides, PinnedOverrides},
    };

    const WORKSPACE_ID: &str = "0b6a2e4c-9d1f-4c3e-8a7b-5f2d1e0c9b8a";
    const SALT: &str = "layer-salt";
    // Slots of `SALT` and `WORKSPACE_ID`, computed by an independent Python `hashlib` script:
    // end_user u1 -> 1042, end_user u2 -> 5015, trace t1 -> 9715.
    const U1_SLOT: u32 = 1042;

    fn snapshot(configs: Vec<ConfigOverrides>) -> Snapshot {
        bundle_snapshot(WORKSPACE_ID, "prod", 7, configs)
    }

    fn bundle_snapshot(
        workspace_id: &str,
        environment: &str,
        serial: u64,
        configs: Vec<ConfigOverrides>,
    ) -> Snapshot {
        let payload = BundlePayload {
            serial,
            workspace_id: workspace_id.to_owned(),
            environment: environment.to_owned(),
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
        snapshot.evaluate(&[name], context, None)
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
    fn a_study_names_the_parameters_of_its_arm_and_none_without_one() {
        let arms = [
            arm(
                "both",
                0,
                U1_SLOT + 1,
                &json!({ "tone": "short", "model": "o5" }),
            ),
            arm("none", U1_SLOT + 1, 10_000, &json!({})),
        ];
        let snapshot = snapshot(vec![config(
            "assistant",
            "v1",
            &document(
                &json!({ "model": "base", "tone": "long" }),
                &[study("planner", "end_user", "l", &exclude(), &arms)],
            ),
        )]);
        let cases = [
            (
                RequestContext::new().with_end_user_id("u1"),
                vec!["model", "tone"],
            ),
            (RequestContext::new().with_end_user_id("u2"), vec![]),
            (RequestContext::new(), vec![]),
        ];
        for (context, expected) in cases {
            let decision = evaluate_one(&snapshot, "assistant", &context);
            let names: Vec<_> = evaluated(&decision).studies()[0]
                .arm_parameter_names()
                .collect();
            assert_eq!(names, expected, "{context:?}");
        }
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

        let decision = snapshot.evaluate(&["c", "c"], &context, None);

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

        let decision = snapshot.evaluate(&["valid", "missing", "invalid", "valid"], &context, None);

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
        assert!(snapshot.evaluate(&[], &context, None).configs().is_empty());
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

    // Session tickets. Slots of `SALT` and `WORKSPACE_ID`, computed by an independent Python
    // `hashlib` script: end_user u1 -> 1042, u2 -> 5015, u3 -> 8587; session s1 -> 1742,
    // s2 -> 9969; trace t1 -> 9715.

    fn ticket_key() -> TicketKey {
        TicketKey::new(&[7; 32]).unwrap()
    }

    fn by_user(arms: &[Value]) -> Value {
        study("by-user", "end_user", "users", &exclude(), arms)
    }

    fn by_session() -> Value {
        study(
            "by-session",
            "session",
            "sessions",
            &exclude(),
            &[arm("s", 0, 5000, &json!({ "r": 1 }))],
        )
    }

    fn by_trace() -> Value {
        study(
            "by-trace",
            "trace",
            "traces",
            &exclude(),
            &[arm("t", 0, 10_000, &json!({ "q": 1 }))],
        )
    }

    /// A study added to the `users` layer after a session started, listed before `by-user`.
    fn late() -> Value {
        study(
            "late",
            "end_user",
            "users",
            &exclude(),
            &[arm("c", 6000, 10_000, &json!({ "p": 3 }))],
        )
    }

    fn arm_a() -> Value {
        arm("a", 0, 3000, &json!({ "p": 1 }))
    }

    fn arm_b() -> Value {
        arm("b", 3000, 6000, &json!({ "p": 2 }))
    }

    fn defaults() -> Value {
        json!({ "p": 0, "q": 0, "r": 0 })
    }

    /// The bundle a session starts at, of `workspace_id` and `environment`: u1 lands in `a`, s1
    /// in `s`.
    fn first_bundle_of(workspace_id: &str, environment: &str) -> Snapshot {
        bundle_snapshot(
            workspace_id,
            environment,
            7,
            vec![config(
                "c",
                "v1",
                &document(
                    &defaults(),
                    &[by_user(&[arm_a(), arm_b()]), by_session(), by_trace()],
                ),
            )],
        )
    }

    fn first_bundle() -> Snapshot {
        first_bundle_of(WORKSPACE_ID, "prod")
    }

    /// A later bundle of the environment whose config `c` has these studies.
    fn later_bundle(studies: &[Value]) -> Snapshot {
        bundle_snapshot(
            WORKSPACE_ID,
            "prod",
            8,
            vec![config("c", "v2", &document(&defaults(), studies))],
        )
    }

    fn evaluate_with_ticket<'s>(
        snapshot: &'s Snapshot,
        names: &[&str],
        context: &RequestContext<'_>,
        ticket: Option<&str>,
    ) -> Decision<'s> {
        let key = ticket_key();
        let input = TicketInput::new(&key);
        let input = ticket.map_or(input, |text| input.with_ticket(text));
        snapshot.evaluate(names, context, Some(input))
    }

    type EntryRow = (String, String, Option<StudyUnit>, Option<String>);

    fn entry_row(
        config: &str,
        study: &str,
        unit: Option<StudyUnit>,
        arm: Option<&str>,
    ) -> EntryRow {
        (
            config.to_owned(),
            study.to_owned(),
            unit,
            arm.map(str::to_owned),
        )
    }

    /// The serial and entries of an issued ticket, which must verify and be bound to `session_id`.
    fn read_ticket(decision: &Decision<'_>, session_id: &str) -> (u64, Vec<EntryRow>) {
        let text = decision.ticket().expect("a ticket is issued");
        let ticket = SessionTicket::decode(text, &ticket_key()).unwrap();
        assert!(ticket.is_bound_to(WORKSPACE_ID, "prod", session_id));
        let entries = ticket
            .entries()
            .map(|(config, study, entry)| entry_row(config, study, entry.unit(), entry.arm()))
            .collect();
        (ticket.serial(), entries)
    }

    fn first_turn_context() -> RequestContext<'static> {
        RequestContext::new()
            .with_end_user_id("u1")
            .with_session_id("s1")
            .with_trace_id("t1")
    }

    /// The ticket a session holds after its first turn at `snapshot`, signed with `key`.
    fn issue_first_ticket(
        snapshot: &Snapshot,
        context: &RequestContext<'_>,
        key: &TicketKey,
    ) -> String {
        let decision = snapshot.evaluate(&["c"], context, Some(TicketInput::new(key)));
        decision.ticket().unwrap().to_owned()
    }

    /// The ticket session s1 holds after its first turn at `first_bundle`.
    fn first_turn_ticket() -> String {
        issue_first_ticket(&first_bundle(), &first_turn_context(), &ticket_key())
    }

    #[test]
    fn a_first_turn_issues_a_ticket_of_the_frozen_studies_only() {
        let snapshot = first_bundle();

        let decision = evaluate_with_ticket(&snapshot, &["c"], &first_turn_context(), None);

        assert!(!decision.is_ticket_rejected());
        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![
                (
                    "by-user",
                    "users",
                    Some(StudyUnit::EndUser),
                    Some("a"),
                    AssignmentReason::Assigned
                ),
                (
                    "by-session",
                    "sessions",
                    Some(StudyUnit::Session),
                    Some("s"),
                    AssignmentReason::Assigned
                ),
                (
                    "by-trace",
                    "traces",
                    Some(StudyUnit::Trace),
                    Some("t"),
                    AssignmentReason::Assigned
                ),
            ]
        );
        assert_eq!(
            read_ticket(&decision, "s1"),
            (
                7,
                vec![
                    entry_row("c", "by-session", Some(StudyUnit::Session), Some("s")),
                    entry_row("c", "by-user", Some(StudyUnit::EndUser), Some("a")),
                ]
            )
        );
    }

    #[test]
    fn a_first_turn_records_a_missing_unit_and_a_slot_in_no_arm_as_no_arm() {
        let snapshot = first_bundle();
        // s2 lands outside `s`; the context has no end user.
        let context = RequestContext::new().with_session_id("s2");

        let decision = evaluate_with_ticket(&snapshot, &["c"], &context, None);

        assert_eq!(
            read_ticket(&decision, "s2").1,
            vec![
                entry_row("c", "by-session", Some(StudyUnit::Session), None),
                entry_row("c", "by-user", None, None),
            ]
        );
    }

    #[test]
    fn a_later_turn_keeps_the_arms_and_units_the_ticket_holds() {
        let snapshot = first_bundle();
        let ticket = first_turn_ticket();
        // u2 would hash into `b` and s2 outside `s`; the ticket holds `a` and `s`.
        let context = RequestContext::new()
            .with_end_user_id("u2")
            .with_session_id("s1")
            .with_trace_id("t1");

        let decision = evaluate_with_ticket(&snapshot, &["c"], &context, Some(&ticket));

        assert!(!decision.is_ticket_rejected());
        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![
                (
                    "by-user",
                    "users",
                    Some(StudyUnit::EndUser),
                    Some("a"),
                    AssignmentReason::FromTicket
                ),
                (
                    "by-session",
                    "sessions",
                    Some(StudyUnit::Session),
                    Some("s"),
                    AssignmentReason::FromTicket
                ),
                (
                    "by-trace",
                    "traces",
                    Some(StudyUnit::Trace),
                    Some("t"),
                    AssignmentReason::Assigned
                ),
            ]
        );
        assert_eq!(
            override_texts(config),
            vec![("p", "1"), ("q", "1"), ("r", "1")]
        );
        assert_eq!(decision.ticket(), Some(ticket.as_str()));
    }

    #[test]
    fn a_ramp_mid_session_keeps_the_arm_with_its_current_parameters_and_the_first_serial() {
        let ticket = first_turn_ticket();
        // u1 (1042) now hashes into `b`, and `a` overrides `p` with another value.
        let snapshot = later_bundle(&[
            by_user(&[
                arm("a", 0, 1000, &json!({ "p": 10 })),
                arm("b", 1000, 6000, &json!({ "p": 2 })),
            ]),
            by_session(),
        ]);

        let decision =
            evaluate_with_ticket(&snapshot, &["c"], &first_turn_context(), Some(&ticket));

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config)[0],
            (
                "by-user",
                "users",
                Some(StudyUnit::EndUser),
                Some("a"),
                AssignmentReason::FromTicket
            )
        );
        assert_eq!(
            override_texts(config),
            vec![("p", "10"), ("q", "0"), ("r", "1")]
        );
        assert_eq!(decision.ticket(), Some(ticket.as_str()));
        assert_eq!(read_ticket(&decision, "s1").0, 7);
    }

    #[test]
    fn a_removed_arm_is_arm_gone_and_the_ticket_keeps_its_entries() {
        let ticket = first_turn_ticket();
        // `a` is gone, and so is the whole `by-session` study.
        let snapshot = later_bundle(&[by_user(&[arm_b()])]);

        let decision =
            evaluate_with_ticket(&snapshot, &["c"], &first_turn_context(), Some(&ticket));

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config),
            vec![(
                "by-user",
                "users",
                Some(StudyUnit::EndUser),
                None,
                AssignmentReason::ArmGone
            )]
        );
        assert_eq!(
            override_texts(config),
            vec![("p", "0"), ("q", "0"), ("r", "0")]
        );
        assert_eq!(decision.ticket(), Some(ticket.as_str()));
    }

    #[test]
    fn a_new_study_in_a_layer_the_ticket_holds_is_layer_taken_and_recorded() {
        let ticket = first_turn_ticket();
        let cases = [
            // `late` comes before `by-user`, whose arm the ticket holds.
            (
                "held arm",
                vec![late(), by_user(&[arm_a(), arm_b()]), by_session()],
                AssignmentReason::FromTicket,
                Some("a"),
                vec![("p", "1"), ("q", "0"), ("r", "1")],
            ),
            // The arm the ticket holds is gone: the ticket still holds the layer.
            (
                "gone arm",
                vec![late(), by_user(&[arm_b()]), by_session()],
                AssignmentReason::ArmGone,
                None,
                vec![("p", "0"), ("q", "0"), ("r", "1")],
            ),
        ];
        // u3 (8587) would hash into `late`'s arm.
        let context = RequestContext::new()
            .with_end_user_id("u3")
            .with_session_id("s1");
        for (case, studies, by_user_reason, by_user_arm, overrides) in cases {
            let snapshot = later_bundle(&studies);

            let decision = evaluate_with_ticket(&snapshot, &["c"], &context, Some(&ticket));

            let config = evaluated(&decision);
            assert_eq!(
                study_rows(config),
                vec![
                    ("late", "users", None, None, AssignmentReason::LayerTaken),
                    (
                        "by-user",
                        "users",
                        Some(StudyUnit::EndUser),
                        by_user_arm,
                        by_user_reason
                    ),
                    (
                        "by-session",
                        "sessions",
                        Some(StudyUnit::Session),
                        Some("s"),
                        AssignmentReason::FromTicket
                    ),
                ],
                "{case}"
            );
            assert_eq!(override_texts(config), overrides, "{case}");
            assert_eq!(
                read_ticket(&decision, "s1"),
                (
                    7,
                    vec![
                        entry_row("c", "by-session", Some(StudyUnit::Session), Some("s")),
                        entry_row("c", "by-user", Some(StudyUnit::EndUser), Some("a")),
                        entry_row("c", "late", None, None),
                    ]
                ),
                "{case}"
            );
        }
    }

    #[test]
    fn a_new_study_in_a_free_layer_is_hashed_and_added() {
        let ticket = first_turn_ticket();
        let snapshot = later_bundle(&[
            by_user(&[arm_a(), arm_b()]),
            by_session(),
            study(
                "by-org",
                "end_user_org",
                "orgs",
                &exclude(),
                &[arm("o", 0, 10_000, &json!({ "w": 1 }))],
            ),
        ]);
        let context = first_turn_context().with_end_user_org_id("o1");

        let decision = evaluate_with_ticket(&snapshot, &["c"], &context, Some(&ticket));

        assert_eq!(
            study_rows(evaluated(&decision))[2],
            (
                "by-org",
                "orgs",
                Some(StudyUnit::EndUserOrg),
                Some("o"),
                AssignmentReason::Assigned
            )
        );
        assert_eq!(
            read_ticket(&decision, "s1").1[0],
            entry_row("c", "by-org", Some(StudyUnit::EndUserOrg), Some("o"))
        );
    }

    #[test]
    fn a_unit_that_turns_up_mid_session_leaves_the_study_without_an_arm() {
        let snapshot = first_bundle();
        let anonymous = RequestContext::new().with_session_id("s1");
        let logged_in = anonymous.with_end_user_id("u1");
        let first = evaluate_with_ticket(&snapshot, &["c"], &anonymous, None);
        let ticket = first.ticket().unwrap().to_owned();

        let decision = evaluate_with_ticket(&snapshot, &["c"], &logged_in, Some(&ticket));

        let config = evaluated(&decision);
        assert_eq!(
            study_rows(config)[0],
            ("by-user", "users", None, None, AssignmentReason::FromTicket)
        );
        assert_eq!(
            override_texts(config),
            vec![("p", "0"), ("q", "0"), ("r", "1")]
        );
        assert_eq!(decision.ticket(), Some(ticket.as_str()));
    }

    #[test]
    fn a_later_listed_study_of_a_layer_an_earlier_ticket_entry_took_is_layer_taken() {
        // Tickets that only a study moving between layers across bundles leads to: entries in two
        // studies of one layer, `late` first in document order.
        let cases = [
            (
                "both arms exist",
                Some("c"),
                Some("a"),
                (
                    Some(StudyUnit::EndUser),
                    Some("c"),
                    AssignmentReason::FromTicket,
                ),
                vec![("p", "3"), ("q", "0"), ("r", "0")],
            ),
            (
                "the earlier arm is gone",
                Some("gone"),
                Some("a"),
                (Some(StudyUnit::EndUser), None, AssignmentReason::ArmGone),
                vec![("p", "0"), ("q", "0"), ("r", "0")],
            ),
            (
                "the later entry holds no arm",
                Some("c"),
                None,
                (
                    Some(StudyUnit::EndUser),
                    Some("c"),
                    AssignmentReason::FromTicket,
                ),
                vec![("p", "3"), ("q", "0"), ("r", "0")],
            ),
        ];
        let snapshot = later_bundle(&[late(), by_user(&[arm_a(), arm_b()])]);
        let context = RequestContext::new()
            .with_end_user_id("u1")
            .with_session_id("s1");
        for (case, late_arm, by_user_arm, late_row, overrides) in cases {
            let mut held = SessionTicket::new(
                WORKSPACE_ID.to_owned(),
                "prod".to_owned(),
                "s1".to_owned(),
                7,
            );
            for (study, arm) in [("late", late_arm), ("by-user", by_user_arm)] {
                let entry = TicketEntry::new(Some(StudyUnit::EndUser), arm.map(str::to_owned));
                held.record("c", study, entry);
            }
            let ticket = held.encode(&ticket_key());

            let decision = evaluate_with_ticket(&snapshot, &["c"], &context, Some(&ticket));

            let config = evaluated(&decision);
            assert_eq!(
                study_rows(config),
                vec![
                    ("late", "users", late_row.0, late_row.1, late_row.2),
                    ("by-user", "users", None, None, AssignmentReason::LayerTaken),
                ],
                "{case}"
            );
            assert_eq!(override_texts(config), overrides, "{case}");
            assert_eq!(decision.ticket(), Some(ticket.as_str()), "{case}");
        }
    }

    #[test]
    fn a_rejected_ticket_is_ignored_and_a_fresh_one_issued() {
        let ticket = first_turn_ticket();
        let key = ticket_key();
        let other_workspace = issue_first_ticket(
            &first_bundle_of("ws-other", "prod"),
            &first_turn_context(),
            &key,
        );
        let other_environment = issue_first_ticket(
            &first_bundle_of(WORKSPACE_ID, "staging"),
            &first_turn_context(),
            &key,
        );
        let other_session = issue_first_ticket(
            &first_bundle(),
            &first_turn_context().with_session_id("s2"),
            &key,
        );
        let other_key = issue_first_ticket(
            &first_bundle(),
            &first_turn_context(),
            &TicketKey::new(&[8; 32]).unwrap(),
        );
        let mut tampered: Vec<char> = ticket.chars().collect();
        tampered[10] = if tampered[10] == 'A' { 'B' } else { 'A' };
        // u2 would hash into `b`: a ticket honoured by mistake would keep `a`.
        let context = RequestContext::new()
            .with_end_user_id("u2")
            .with_session_id("s1");
        let snapshot = first_bundle();
        let without_ticket = evaluate_with_ticket(&snapshot, &["c"], &context, None);
        let cases = [
            ("another workspace", other_workspace),
            ("another environment", other_environment),
            ("another session", other_session),
            ("another key", other_key),
            ("a changed character", tampered.into_iter().collect()),
            ("a truncated ticket", ticket[..ticket.len() - 4].to_owned()),
            ("not base64", "!!".to_owned()),
            ("the empty string", String::new()),
        ];
        for (case, rejected) in cases {
            let decision = evaluate_with_ticket(&snapshot, &["c"], &context, Some(&rejected));

            assert!(decision.is_ticket_rejected(), "{case}");
            assert_eq!(
                study_rows(evaluated(&decision)),
                vec![
                    (
                        "by-user",
                        "users",
                        Some(StudyUnit::EndUser),
                        Some("b"),
                        AssignmentReason::Assigned
                    ),
                    (
                        "by-session",
                        "sessions",
                        Some(StudyUnit::Session),
                        Some("s"),
                        AssignmentReason::Assigned
                    ),
                    (
                        "by-trace",
                        "traces",
                        None,
                        None,
                        AssignmentReason::UnitMissing
                    ),
                ],
                "{case}"
            );
            assert_eq!(decision.ticket(), without_ticket.ticket(), "{case}");
            assert!(decision.ticket().is_some(), "{case}");
        }
    }

    #[test]
    fn no_ticket_is_issued_for_a_request_without_a_session_id() {
        let snapshot = first_bundle();
        let ticket = first_turn_ticket();
        let context = RequestContext::new().with_end_user_id("u2");

        let without_ticket = evaluate_with_ticket(&snapshot, &["c"], &context, None);
        let with_ticket = evaluate_with_ticket(&snapshot, &["c"], &context, Some(&ticket));

        assert_eq!(
            (without_ticket.ticket(), without_ticket.is_ticket_rejected()),
            (None, false)
        );
        // A ticket cannot be bound to a request without a session: it is rejected.
        assert_eq!(
            (with_ticket.ticket(), with_ticket.is_ticket_rejected()),
            (None, true)
        );
        assert_eq!(
            study_rows(evaluated(&with_ticket))[0],
            (
                "by-user",
                "users",
                Some(StudyUnit::EndUser),
                Some("b"),
                AssignmentReason::Assigned
            )
        );
    }

    #[test]
    fn without_a_ticket_input_nothing_is_issued_or_rejected() {
        let snapshot = first_bundle();

        let decision = snapshot.evaluate(&["c"], &first_turn_context(), None);

        assert_eq!(
            (decision.ticket(), decision.is_ticket_rejected()),
            (None, false)
        );
    }

    #[test]
    fn no_ticket_is_issued_without_a_frozen_study() {
        let snapshot = snapshot(vec![
            config("traces", "v1", &document(&defaults(), &[by_trace()])),
            config("plain", "v1", &document(&defaults(), &[])),
        ]);

        let decision = evaluate_with_ticket(
            &snapshot,
            &["traces", "plain", "missing"],
            &first_turn_context(),
            None,
        );

        assert_eq!(decision.configs().len(), 3);
        assert_eq!(
            (decision.ticket(), decision.is_ticket_rejected()),
            (None, false)
        );
    }

    #[test]
    fn a_ticket_carries_the_entries_of_configs_not_evaluated_now() {
        let ticket = first_turn_ticket();
        let d = config(
            "d",
            "d-v1",
            &document(
                &json!({}),
                &[study(
                    "d-session",
                    "session",
                    "l",
                    &exclude(),
                    &[arm("x", 0, 10_000, &json!({ "w": 1 }))],
                )],
            ),
        );
        let snapshot = bundle_snapshot(
            WORKSPACE_ID,
            "prod",
            8,
            vec![config("c", "broken", b"not json"), d],
        );

        // `c` is now invalid, `missing` is not in the bundle, `d` is evaluated.
        let decision = evaluate_with_ticket(
            &snapshot,
            &["c", "missing", "d"],
            &first_turn_context(),
            Some(&ticket),
        );

        assert_eq!(
            read_ticket(&decision, "s1"),
            (
                7,
                vec![
                    entry_row("c", "by-session", Some(StudyUnit::Session), Some("s")),
                    entry_row("c", "by-user", Some(StudyUnit::EndUser), Some("a")),
                    entry_row("d", "d-session", Some(StudyUnit::Session), Some("x")),
                ]
            )
        );
    }

    #[test]
    fn a_repeated_config_is_answered_alike_and_recorded_once() {
        let snapshot = first_bundle();

        let decision = evaluate_with_ticket(&snapshot, &["c", "c"], &first_turn_context(), None);

        assert_eq!(
            study_rows(evaluated_at(&decision, 0)),
            study_rows(evaluated_at(&decision, 1))
        );
        assert_eq!(
            study_rows(evaluated_at(&decision, 1))[0].4,
            AssignmentReason::Assigned
        );
        assert_eq!(read_ticket(&decision, "s1").1.len(), 2);
    }

    #[test]
    fn reasons_have_their_wire_names() {
        let reasons = [
            (AssignmentReason::Assigned, "assigned"),
            (AssignmentReason::NoArm, "no_arm"),
            (AssignmentReason::UnitMissing, "unit_missing"),
            (AssignmentReason::LayerTaken, "layer_taken"),
            (AssignmentReason::FromTicket, "from_ticket"),
            (AssignmentReason::ArmGone, "arm_gone"),
        ];
        for (reason, wire_name) in reasons {
            assert_eq!(reason.as_str(), wire_name);
        }
    }
}
