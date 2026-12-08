//! The config document of the registry: parameters and studies, read from canonical JSON.
//!
//! [`ConfigDocument::parse`] checks the shape of a document, then the rules that span its studies and
//! arms: the control plane's rules that keep a layer exclusive, so that a unit falls in at most one
//! arm per layer and no parameter answers to two layers. They are checked here too because a bundle
//! may have been compiled before a rule existed.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use serde::Deserialize;
use serde_json::value::RawValue;

/// The number of slots a study's units are hashed into; slot ranges are half-open within it.
pub const SLOT_COUNT: u32 = 10_000;

/// Why a document was refused. A refused document is never partly used.
#[derive(Debug, thiserror::Error)]
pub enum DocumentError {
    /// The bytes are not JSON of the document's shape: not JSON at all, a missing or unknown key,
    /// or a value of the wrong type. The message carries serde's line and column.
    #[error("the document is not of the expected shape: {0}")]
    Shape(#[from] serde_json::Error),
    /// A fallback is neither `{"exclude": true}` nor `{"chain": [...]}`.
    #[error("{pointer}: a fallback is exactly `{{\"exclude\": true}}` or `{{\"chain\": [...]}}`")]
    FallbackForm {
        /// JSON Pointer of the fallback.
        pointer: String,
    },
    /// A chain names fewer than two units.
    #[error("{pointer}: a fallback chain needs at least two units, found {found}")]
    ChainTooShort {
        /// JSON Pointer of the fallback.
        pointer: String,
        /// How many units the chain names.
        found: usize,
    },
    /// A chain names one unit more than once.
    #[error("{pointer}: the fallback chain repeats the unit `{unit}`")]
    ChainRepeatsUnit {
        /// JSON Pointer of the fallback.
        pointer: String,
        /// The repeated unit.
        unit: &'static str,
    },
    /// A chain is not headed by the unit of its study.
    #[error(
        "{pointer}: the fallback chain starts at `{found}` but the study's unit is `{expected}`"
    )]
    ChainWrongHead {
        /// JSON Pointer of the fallback.
        pointer: String,
        /// The unit of the study.
        expected: &'static str,
        /// The first unit of the chain.
        found: &'static str,
    },
    /// A slot range is empty, inverted, negative or reaches past [`SLOT_COUNT`].
    #[error("{pointer}: slots [{start}, {end}) must satisfy 0 <= start < end <= {SLOT_COUNT}")]
    SlotsOutOfRange {
        /// JSON Pointer of the slots.
        pointer: String,
        /// The start as written.
        start: i64,
        /// The end as written.
        end: i64,
    },
    /// A study's name, layer or salt, or an arm's name, is the empty string.
    #[error("{pointer}: the string must not be empty")]
    EmptyString {
        /// JSON Pointer of the string.
        pointer: String,
    },
    /// Two studies carry one name.
    #[error("{pointer}: the study name `{name}` is already taken")]
    DuplicateStudyName {
        /// JSON Pointer of the second name.
        pointer: String,
        /// The repeated name.
        name: String,
    },
    /// Two arms of one study carry one name.
    #[error("{pointer}: the arm name `{name}` is already taken in its study")]
    DuplicateArmName {
        /// JSON Pointer of the second name.
        pointer: String,
        /// The repeated name.
        name: String,
    },
    /// A study hashes another kind of unit than the first study of its layer.
    #[error("{pointer}: studies sharing a layer must share a unit")]
    MixedUnitsInLayer {
        /// JSON Pointer of the unit of the first study that differs.
        pointer: String,
    },
    /// Two arms of one study own a slot in common.
    #[error("{pointer}: an arm's slots must not overlap another arm's")]
    OverlappingArms {
        /// JSON Pointer of the slots of the first arm, in document order, that overlaps another.
        pointer: String,
    },
    /// A study carries another salt than the first study of its layer.
    #[error("{pointer}: studies sharing a layer must share a salt")]
    MixedSaltsInLayer {
        /// JSON Pointer of the salt of the first study that differs.
        pointer: String,
    },
    /// Arms of two studies of one layer own a slot in common.
    #[error("{pointer}: an arm's slots must not overlap an arm of another study in its layer")]
    OverlappingArmsInLayer {
        /// JSON Pointer of the slots of the first arm, in document order, that overlaps an arm of
        /// another study.
        pointer: String,
    },
    /// Arms of studies of two layers override one parameter. The document's own `parameters` are
    /// defaults and do not count.
    #[error("{pointer}: a parameter may be overridden by studies of one layer only")]
    ParameterInTwoLayers {
        /// JSON Pointer of the first override, in document order, made from a layer other than
        /// the one that overrode the parameter first.
        pointer: String,
    },
}

/// A parsed config document, holding to every rule [`ConfigDocument::parse`] enforces.
#[derive(Debug, Clone)]
pub struct ConfigDocument {
    parameters: BTreeMap<String, Box<RawValue>>,
    studies: Vec<Study>,
}

impl ConfigDocument {
    /// Parses canonical JSON bytes of the registry into a document.
    ///
    /// # Errors
    ///
    /// Refuses unknown or missing keys, a value of the wrong type, a fallback that is not
    /// `{"exclude": true}` or a chain of at least two distinct units headed by the study's unit,
    /// slots outside `0 <= start < end <= SLOT_COUNT`, an empty study name, layer, salt or arm name,
    /// a repeated study name, and a repeated arm name within a study.
    ///
    /// Only the first problem is reported. The shape is checked first, so a repeated arm name or
    /// slots out of range are reported before any layer rule, although the control plane files
    /// them under its rule 6. A document of that shape is then refused when it breaks a layer rule,
    /// the first broken one in the control plane's order of those rules (4, 6, 7, 8, 9): studies of
    /// a layer share a unit ([`DocumentError::MixedUnitsInLayer`]), arms of a study do not overlap
    /// ([`DocumentError::OverlappingArms`]), studies of a layer share a salt
    /// ([`DocumentError::MixedSaltsInLayer`]), arms of different studies of a layer do not overlap
    /// ([`DocumentError::OverlappingArmsInLayer`]), and a parameter is overridden from one layer
    /// only ([`DocumentError::ParameterInTwoLayers`]). Within a rule, the first offending member in
    /// document order is named.
    pub fn parse(bytes: &[u8]) -> Result<Self, DocumentError> {
        let document: RawDocument = serde_json::from_slice(bytes)?;
        // A pass of its own, before the studies are consumed, so the names are borrowed, not copied.
        let study_names = document.studies.iter().map(|study| study.name.as_str());
        if let Some((index, name)) = find_repeated_name(study_names) {
            return Err(DocumentError::DuplicateStudyName {
                pointer: format!("/studies/{index}/name"),
                name: name.to_owned(),
            });
        }
        let studies: Vec<Study> = document
            .studies
            .into_iter()
            .enumerate()
            .map(|(index, study)| Study::from_raw(study, index))
            .collect::<Result<_, _>>()?;
        Self::refuse_broken_layer_rules(&studies)?;
        Ok(Self {
            parameters: document.parameters,
            studies,
        })
    }

    /// The layer rules, in the control plane's rule order (its rules 4, 6, 7, 8 and 9); the first
    /// broken one is the error.
    fn refuse_broken_layer_rules(studies: &[Study]) -> Result<(), DocumentError> {
        if let Some(index) = Self::find_layer_mismatch(studies, Study::unit) {
            return Err(DocumentError::MixedUnitsInLayer {
                pointer: format!("/studies/{index}/unit"),
            });
        }
        let mut arms = PlacedArm::place_arms(studies);
        if let Some(position) = PlacedArm::find_first_overlap(&mut arms, |arm| arm.study_index) {
            return Err(DocumentError::OverlappingArms {
                pointer: position.slots_pointer(),
            });
        }
        if let Some(index) = Self::find_layer_mismatch(studies, Study::salt) {
            return Err(DocumentError::MixedSaltsInLayer {
                pointer: format!("/studies/{index}/salt"),
            });
        }
        // The arms of each study are disjoint by now, so every overlap within a layer is between
        // arms of two studies.
        if let Some(position) = PlacedArm::find_first_overlap(&mut arms, |arm| arm.layer) {
            return Err(DocumentError::OverlappingArmsInLayer {
                pointer: position.slots_pointer(),
            });
        }
        if let Some(pointer) = Self::find_parameter_in_two_layers(studies) {
            return Err(DocumentError::ParameterInTwoLayers { pointer });
        }
        Ok(())
    }

    /// The index of the first study whose `member` differs from the first study of its layer.
    fn find_layer_mismatch<'a, T: PartialEq>(
        studies: &'a [Study],
        member: impl Fn(&'a Study) -> T,
    ) -> Option<usize> {
        let mut member_by_layer: BTreeMap<&str, T> = BTreeMap::new();
        studies.iter().enumerate().find_map(|(index, study)| {
            let value = member(study);
            match member_by_layer.entry(study.layer()) {
                Entry::Vacant(vacant_entry) => {
                    vacant_entry.insert(value);
                    None
                }
                Entry::Occupied(occupied_entry) => {
                    (*occupied_entry.get() != value).then_some(index)
                }
            }
        })
    }

    /// The pointer of the first arm parameter, in document order, overridden by a layer other than
    /// the first layer to override it.
    fn find_parameter_in_two_layers(studies: &[Study]) -> Option<String> {
        let mut layer_by_parameter: BTreeMap<&str, &str> = BTreeMap::new();
        for (study_index, study) in studies.iter().enumerate() {
            for (arm_index, arm) in study.arms.iter().enumerate() {
                for name in arm.parameters.keys() {
                    let owner = *layer_by_parameter.entry(name).or_insert(&study.layer);
                    if owner != study.layer {
                        // A JSON Pointer segment escapes `~` before `/`, so `~1` is not read back
                        // as an escaped `/`.
                        let segment = name.replace('~', "~0").replace('/', "~1");
                        return Some(format!(
                            "/studies/{study_index}/arms/{arm_index}/parameters/{segment}"
                        ));
                    }
                }
            }
        }
        None
    }

    /// The parameter values of the config, each as the JSON text it was written with.
    pub const fn parameters(&self) -> &BTreeMap<String, Box<RawValue>> {
        &self.parameters
    }

    /// The studies of the config, in document order.
    pub fn studies(&self) -> &[Study] {
        &self.studies
    }
}

/// A study: units hashed into slots, each arm owning a range of them.
#[derive(Debug, Clone)]
pub struct Study {
    name: String,
    unit: StudyUnit,
    layer: String,
    salt: String,
    fallback: StudyFallback,
    arms: Vec<StudyArm>,
}

impl Study {
    fn from_raw(study: RawStudy, index: usize) -> Result<Self, DocumentError> {
        refuse_empty_string(&study.name, || format!("/studies/{index}/name"))?;
        refuse_empty_string(&study.layer, || format!("/studies/{index}/layer"))?;
        refuse_empty_string(&study.salt, || format!("/studies/{index}/salt"))?;
        let fallback = StudyFallback::from_raw(study.fallback, study.unit, index)?;
        // A pass of its own, before the arms are consumed, so the names are borrowed, not copied.
        let arm_names = study.arms.iter().map(|arm| arm.name.as_str());
        if let Some((arm_index, name)) = find_repeated_name(arm_names) {
            return Err(DocumentError::DuplicateArmName {
                pointer: format!("/studies/{index}/arms/{arm_index}/name"),
                name: name.to_owned(),
            });
        }
        let arms = study
            .arms
            .into_iter()
            .enumerate()
            .map(|(arm_index, arm)| StudyArm::from_raw(arm, index, arm_index))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            name: study.name,
            unit: study.unit,
            layer: study.layer,
            salt: study.salt,
            fallback,
            arms,
        })
    }

    /// The study's name, unique within the document.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The kind of unit this study hashes into slots.
    pub const fn unit(&self) -> StudyUnit {
        self.unit
    }

    /// The layer the study belongs to.
    pub fn layer(&self) -> &str {
        &self.layer
    }

    /// The salt mixed into the hash of a unit.
    pub fn salt(&self) -> &str {
        &self.salt
    }

    /// What the study does for a request that lacks its unit.
    pub const fn fallback(&self) -> &StudyFallback {
        &self.fallback
    }

    /// The arms of the study, in document order; names are unique within the study.
    pub fn arms(&self) -> &[StudyArm] {
        &self.arms
    }
}

/// The kind of unit a study hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StudyUnit {
    /// One LLM call.
    LlmRequest,
    /// One trace.
    Trace,
    /// One session.
    Session,
    /// One end user.
    EndUser,
    /// One organization of end users.
    EndUserOrg,
}

impl StudyUnit {
    /// Whether a study of this unit keeps what it gave a session for the whole session, through
    /// the session ticket. A trace or an LLM call ends inside one session, so its own unit already
    /// bounds it.
    pub(crate) const fn is_frozen_for_session(self) -> bool {
        match self {
            Self::Session | Self::EndUser | Self::EndUserOrg => true,
            Self::Trace | Self::LlmRequest => false,
        }
    }

    /// The name of the unit on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LlmRequest => "llm_request",
            Self::Trace => "trace",
            Self::Session => "session",
            Self::EndUser => "end_user",
            Self::EndUserOrg => "end_user_org",
        }
    }
}

/// What a study does for a request that lacks the study's unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudyFallback {
    /// The request is left out of the study.
    Exclude,
    /// The units to try in order. The chain has at least two distinct units and the first is the
    /// unit of the study.
    Chain(Vec<StudyUnit>),
}

impl StudyFallback {
    fn from_raw(
        fallback: RawFallback,
        study_unit: StudyUnit,
        index: usize,
    ) -> Result<Self, DocumentError> {
        let pointer = || format!("/studies/{index}/fallback");
        match fallback {
            RawFallback::Exclude(true) => Ok(Self::Exclude),
            RawFallback::Chain(chain) => {
                let Some(&head) = chain.first() else {
                    return Err(DocumentError::ChainTooShort {
                        pointer: pointer(),
                        found: 0,
                    });
                };
                if chain.len() < 2 {
                    return Err(DocumentError::ChainTooShort {
                        pointer: pointer(),
                        found: chain.len(),
                    });
                }
                if head != study_unit {
                    return Err(DocumentError::ChainWrongHead {
                        pointer: pointer(),
                        expected: study_unit.as_str(),
                        found: head.as_str(),
                    });
                }
                for (position, unit) in chain.iter().enumerate() {
                    if chain[..position].contains(unit) {
                        return Err(DocumentError::ChainRepeatsUnit {
                            pointer: pointer(),
                            unit: unit.as_str(),
                        });
                    }
                }
                Ok(Self::Chain(chain))
            }
            RawFallback::Exclude(false) => Err(DocumentError::FallbackForm { pointer: pointer() }),
        }
    }
}

/// An arm of a study: a range of slots and the parameters its units are served.
#[derive(Debug, Clone)]
pub struct StudyArm {
    name: String,
    slots: SlotRange,
    parameters: BTreeMap<String, Box<RawValue>>,
}

impl StudyArm {
    fn from_raw(arm: RawArm, study_index: usize, arm_index: usize) -> Result<Self, DocumentError> {
        refuse_empty_string(&arm.name, || {
            format!("/studies/{study_index}/arms/{arm_index}/name")
        })?;
        let pointer = format!("/studies/{study_index}/arms/{arm_index}/slots");
        Ok(Self {
            name: arm.name,
            slots: SlotRange::from_bounds(arm.slots[0], arm.slots[1], pointer)?,
            parameters: arm.parameters,
        })
    }

    /// The arm's name, unique within its study.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The slots whose units are served this arm.
    pub const fn slots(&self) -> SlotRange {
        self.slots
    }

    /// The parameter values this arm overrides, each as the JSON text it was written with.
    pub const fn parameters(&self) -> &BTreeMap<String, Box<RawValue>> {
        &self.parameters
    }
}

/// A half-open range of slots, `start < end <= SLOT_COUNT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRange {
    start: u32,
    end: u32,
}

impl SlotRange {
    fn from_bounds(start: i64, end: i64, pointer: String) -> Result<Self, DocumentError> {
        match (u32::try_from(start), u32::try_from(end)) {
            (Ok(start_slot), Ok(end_slot)) if start_slot < end_slot && end_slot <= SLOT_COUNT => {
                Ok(Self {
                    start: start_slot,
                    end: end_slot,
                })
            }
            _ => Err(DocumentError::SlotsOutOfRange {
                pointer,
                start,
                end,
            }),
        }
    }

    /// The first slot of the range.
    pub const fn start(self) -> u32 {
        self.start
    }

    /// The slot after the last one of the range.
    pub const fn end(self) -> u32 {
        self.end
    }

    /// Whether `slot` lies in the range; the end is excluded.
    pub const fn contains(self, slot: u32) -> bool {
        self.start <= slot && slot < self.end
    }
}

/// An arm's slots and where the arm sits in the document, for the overlap rules of
/// [`ConfigDocument`].
#[derive(Debug, Clone, Copy)]
struct PlacedArm<'a> {
    study_index: usize,
    arm_index: usize,
    layer: &'a str,
    slots: SlotRange,
}

impl<'a> PlacedArm<'a> {
    /// Every arm of `studies`, in document order.
    fn place_arms(studies: &'a [Study]) -> Vec<Self> {
        let arm_count = studies.iter().map(|study| study.arms.len()).sum();
        let mut arms = Vec::with_capacity(arm_count);
        for (study_index, study) in studies.iter().enumerate() {
            for (arm_index, arm) in study.arms.iter().enumerate() {
                arms.push(Self {
                    study_index,
                    arm_index,
                    layer: &study.layer,
                    slots: arm.slots,
                });
            }
        }
        arms
    }

    /// The position, first in document order, of an arm whose slots overlap another arm of its
    /// `group` (its study, or its layer). Reorders `arms`.
    ///
    /// One sort by group and start, then one sweep holding the arm of the group that reaches
    /// furthest so far. An arm overlaps an earlier-starting one exactly when it starts before the
    /// furthest end seen, so it and the held arm are marked. An arm that replaces the held one
    /// without starting before its end overlaps neither it nor anything after it, so every
    /// overlapping arm is marked, not only one of each pair.
    fn find_first_overlap<G: Ord>(
        arms: &mut [Self],
        group: impl Fn(&Self) -> G,
    ) -> Option<ArmPosition> {
        arms.sort_by(|left, right| {
            (group(left), left.slots.start).cmp(&(group(right), right.slots.start))
        });
        let mut first: Option<ArmPosition> = None;
        let mut furthest: Option<&Self> = None;
        for arm in arms.iter() {
            match furthest {
                Some(held) if group(held) == group(arm) && arm.slots.start < held.slots.end => {
                    first = first
                        .into_iter()
                        .chain([arm.position(), held.position()])
                        .min();
                    if arm.slots.end > held.slots.end {
                        furthest = Some(arm);
                    }
                }
                Some(_) | None => furthest = Some(arm),
            }
        }
        first
    }

    const fn position(&self) -> ArmPosition {
        ArmPosition {
            study_index: self.study_index,
            arm_index: self.arm_index,
        }
    }
}

/// Where an arm sits in a document; orders as the document does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ArmPosition {
    study_index: usize,
    arm_index: usize,
}

impl ArmPosition {
    fn slots_pointer(self) -> String {
        format!(
            "/studies/{}/arms/{}/slots",
            self.study_index, self.arm_index
        )
    }
}

/// Refuses `text` when it is empty, naming it by `pointer`; serves the name, layer and salt of a
/// [`Study`] and the name of a [`StudyArm`].
fn refuse_empty_string(text: &str, pointer: impl FnOnce() -> String) -> Result<(), DocumentError> {
    if text.is_empty() {
        return Err(DocumentError::EmptyString { pointer: pointer() });
    }
    Ok(())
}

/// The position and text of the first name that repeats an earlier one; serves the study names of
/// a [`ConfigDocument`] and the arm names of a [`Study`].
fn find_repeated_name<'a>(names: impl Iterator<Item = &'a str>) -> Option<(usize, &'a str)> {
    let mut earlier_names = BTreeSet::new();
    names
        .enumerate()
        .find(|&(_, name)| !earlier_names.insert(name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDocument {
    parameters: BTreeMap<String, Box<RawValue>>,
    studies: Vec<RawStudy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStudy {
    name: String,
    unit: StudyUnit,
    layer: String,
    salt: String,
    fallback: RawFallback,
    arms: Vec<RawArm>,
}

// Externally tagged, so serde itself refuses an object that is not exactly one of the two forms:
// an empty one, one with both keys, and one whose second key is an explicit `null`.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawFallback {
    Exclude(bool),
    Chain(Vec<StudyUnit>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArm {
    name: String,
    // Wide enough to see `-1` and `10001`, so a bound is refused rather than wrapped.
    slots: [i64; 2],
    parameters: BTreeMap<String, Box<RawValue>>,
}

#[cfg(test)]
mod tests {
    use super::{ConfigDocument, DocumentError, StudyFallback, StudyUnit};

    const REGISTRY_EXAMPLE: &str = r#"{
        "parameters": { "model.primary": "gpt-5", "prompt.system": "You are..." },
        "studies": [
            {
                "name": "planner-model",
                "unit": "end_user",
                "layer": "planner",
                "salt": "c41f",
                "fallback": { "chain": ["end_user", "session"] },
                "arms": [
                    { "name": "control", "slots": [0, 5000], "parameters": {} },
                    { "name": "treatment", "slots": [5000, 10000],
                      "parameters": { "model.primary": "o5" } }
                ]
            }
        ]
    }"#;

    /// A document with one study, its fallback and arms spliced in as JSON text.
    fn study_document(unit: &str, fallback: &str, arms: &str) -> String {
        format!(
            r#"{{"parameters": {{}}, "studies": [{{"name": "s", "unit": "{unit}", "layer": "l",
            "salt": "x", "fallback": {fallback}, "arms": {arms}}}]}}"#
        )
    }

    /// A document with one study whose name, layer and salt are spliced in as text.
    fn labelled_study_document(name: &str, layer: &str, salt: &str) -> String {
        format!(
            r#"{{"parameters": {{}}, "studies": [{{"name": "{name}", "unit": "trace",
            "layer": "{layer}", "salt": "{salt}", "fallback": {{"exclude": true}},
            "arms": {ONE_ARM}}}]}}"#
        )
    }

    const ONE_ARM: &str = r#"[{"name": "a", "slots": [0, 10], "parameters": {}}]"#;

    #[test]
    fn a_valid_document_keeps_its_parameters_and_studies() {
        let document = ConfigDocument::parse(REGISTRY_EXAMPLE.as_bytes()).unwrap();

        assert_eq!(document.parameters()["model.primary"].get(), "\"gpt-5\"");
        assert_eq!(document.studies().len(), 1);
        let study = &document.studies()[0];
        assert_eq!(study.name(), "planner-model");
        assert_eq!(study.unit(), StudyUnit::EndUser);
        assert_eq!(study.layer(), "planner");
        assert_eq!(study.salt(), "c41f");
        assert_eq!(
            study.fallback(),
            &StudyFallback::Chain(vec![StudyUnit::EndUser, StudyUnit::Session])
        );
        assert_eq!(study.arms().len(), 2);
        assert_eq!(study.arms()[0].name(), "control");
        assert!(study.arms()[0].parameters().is_empty());
        let treatment = &study.arms()[1];
        assert_eq!(treatment.name(), "treatment");
        assert_eq!(treatment.parameters()["model.primary"].get(), "\"o5\"");
        assert_eq!(
            (treatment.slots().start(), treatment.slots().end()),
            (5000, 10_000)
        );
        assert!(treatment.slots().contains(5000));
        assert!(!treatment.slots().contains(4999));
        assert!(treatment.slots().contains(9999));
        assert!(!treatment.slots().contains(10_000));
    }

    #[test]
    fn an_exclude_fallback_is_kept() {
        let json = study_document("trace", r#"{"exclude": true}"#, ONE_ARM);

        let document = ConfigDocument::parse(json.as_bytes()).unwrap();

        assert_eq!(document.studies()[0].fallback(), &StudyFallback::Exclude);
    }

    #[test]
    fn unit_names_are_the_wire_names() {
        let units = [
            (StudyUnit::LlmRequest, "llm_request"),
            (StudyUnit::Trace, "trace"),
            (StudyUnit::Session, "session"),
            (StudyUnit::EndUser, "end_user"),
            (StudyUnit::EndUserOrg, "end_user_org"),
        ];
        for (unit, wire_name) in units {
            assert_eq!(unit.as_str(), wire_name);
            let json = study_document(wire_name, r#"{"exclude": true}"#, ONE_ARM);
            let document = ConfigDocument::parse(json.as_bytes()).unwrap();
            assert_eq!(document.studies()[0].unit(), unit, "{wire_name}");
        }
    }

    #[test]
    fn parameter_values_keep_their_json_text() {
        let json = r#"{"parameters": {"big": 123456789012345678901234567890,
            "fine": 0.1000000000000000000001}, "studies": []}"#;

        let document = ConfigDocument::parse(json.as_bytes()).unwrap();

        assert_eq!(
            document.parameters()["big"].get(),
            "123456789012345678901234567890"
        );
        assert_eq!(
            document.parameters()["fine"].get(),
            "0.1000000000000000000001"
        );
    }

    #[test]
    fn refuses_a_document_that_is_not_the_m1_shape() {
        let chain_of =
            |units: &str| study_document("end_user", &format!(r#"{{"chain": {units}}}"#), ONE_ARM);
        let cases: Vec<(&str, String)> = vec![
            ("not json", "not json".to_owned()),
            ("a json array", "[]".to_owned()),
            ("missing parameters", r#"{"studies": []}"#.to_owned()),
            ("missing studies", r#"{"parameters": {}}"#.to_owned()),
            (
                "unknown top-level key",
                r#"{"parameters": {}, "studies": [], "extra": 1}"#.to_owned(),
            ),
            (
                "parameters not an object",
                r#"{"parameters": [], "studies": []}"#.to_owned(),
            ),
            (
                "study without fallback",
                format!(
                    r#"{{"parameters": {{}}, "studies": [{{"name": "s", "unit": "trace",
                    "layer": "l", "salt": "x", "arms": {ONE_ARM}}}]}}"#
                ),
            ),
            (
                "unknown study key",
                format!(
                    r#"{{"parameters": {{}}, "studies": [{{"name": "s", "unit": "trace",
                    "layer": "l", "salt": "x", "fallback": {{"exclude": true}}, "arms": {ONE_ARM},
                    "extra": 1}}]}}"#
                ),
            ),
            (
                "unknown unit",
                study_document("user", r#"{"exclude": true}"#, ONE_ARM),
            ),
            ("chain of one unit", chain_of(r#"["end_user"]"#)),
            ("empty chain", chain_of("[]")),
            (
                "chain with a repeated unit",
                chain_of(r#"["end_user", "session", "session"]"#),
            ),
            (
                "chain not headed by the study's unit",
                chain_of(r#"["session", "end_user"]"#),
            ),
            (
                "exclude false",
                study_document("end_user", r#"{"exclude": false}"#, ONE_ARM),
            ),
            (
                "exclude and chain together",
                study_document(
                    "end_user",
                    r#"{"exclude": true, "chain": ["end_user", "session"]}"#,
                    ONE_ARM,
                ),
            ),
            ("empty fallback", study_document("end_user", "{}", ONE_ARM)),
            (
                "exclude with a null chain",
                study_document("end_user", r#"{"exclude": true, "chain": null}"#, ONE_ARM),
            ),
            (
                "chain with a null exclude",
                study_document(
                    "end_user",
                    r#"{"exclude": null, "chain": ["end_user", "session"]}"#,
                    ONE_ARM,
                ),
            ),
        ];

        for (label, json) in &cases {
            assert!(ConfigDocument::parse(json.as_bytes()).is_err(), "{label}");
        }
    }

    #[test]
    fn refuses_slots_arms_and_names_that_are_not_the_m1_shape() {
        let arm_with_slots = |slots: &str| {
            study_document(
                "end_user",
                r#"{"exclude": true}"#,
                &format!(r#"[{{"name": "a", "slots": {slots}, "parameters": {{}}}}]"#),
            )
        };
        let cases: Vec<(&str, String)> = vec![
            ("empty slot range", arm_with_slots("[5000, 5000]")),
            ("inverted slot range", arm_with_slots("[10, 5]")),
            ("end above the slot count", arm_with_slots("[0, 10001]")),
            ("negative start", arm_with_slots("[-1, 10]")),
            ("three slot numbers", arm_with_slots("[0, 5, 10]")),
            ("one slot number", arm_with_slots("[0]")),
            ("fractional slot", arm_with_slots("[0.5, 10]")),
            (
                "arm without parameters",
                study_document(
                    "end_user",
                    r#"{"exclude": true}"#,
                    r#"[{"name": "a", "slots": [0, 10]}]"#,
                ),
            ),
            (
                "unknown arm key",
                study_document(
                    "end_user",
                    r#"{"exclude": true}"#,
                    r#"[{"name": "a", "slots": [0, 10], "parameters": {}, "extra": 1}]"#,
                ),
            ),
            (
                "two studies named alike",
                r#"{"parameters": {}, "studies": [
                    {"name": "s", "unit": "trace", "layer": "l", "salt": "x",
                     "fallback": {"exclude": true}, "arms": []},
                    {"name": "s", "unit": "trace", "layer": "m", "salt": "y",
                     "fallback": {"exclude": true}, "arms": []}]}"#
                    .to_owned(),
            ),
            (
                "two arms named alike in one study",
                study_document(
                    "end_user",
                    r#"{"exclude": true}"#,
                    r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                        {"name": "a", "slots": [10, 20], "parameters": {}}]"#,
                ),
            ),
            ("empty study name", labelled_study_document("", "l", "x")),
            ("empty layer", labelled_study_document("s", "", "x")),
            ("empty salt", labelled_study_document("s", "l", "")),
            (
                "empty arm name",
                study_document(
                    "end_user",
                    r#"{"exclude": true}"#,
                    r#"[{"name": "", "slots": [0, 10], "parameters": {}}]"#,
                ),
            ),
        ];

        for (label, json) in &cases {
            assert!(ConfigDocument::parse(json.as_bytes()).is_err(), "{label}");
        }
    }

    #[test]
    fn a_rule_refusal_names_the_pointer_of_the_offending_part() {
        let wrong_head =
            study_document("end_user", r#"{"chain": ["session", "end_user"]}"#, ONE_ARM);
        let slots = study_document(
            "end_user",
            r#"{"exclude": true}"#,
            r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                {"name": "b", "slots": [10, 10001], "parameters": {}}]"#,
        );
        let arms = study_document(
            "end_user",
            r#"{"exclude": true}"#,
            r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                {"name": "a", "slots": [10, 20], "parameters": {}}]"#,
        );

        let empty_salt = labelled_study_document("s", "l", "");
        let empty_arm_name = study_document(
            "end_user",
            r#"{"exclude": true}"#,
            r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                {"name": "", "slots": [10, 20], "parameters": {}}]"#,
        );

        let wrong_head_error = ConfigDocument::parse(wrong_head.as_bytes()).unwrap_err();
        let slots_error = ConfigDocument::parse(slots.as_bytes()).unwrap_err();
        let arms_error = ConfigDocument::parse(arms.as_bytes()).unwrap_err();
        let empty_salt_error = ConfigDocument::parse(empty_salt.as_bytes()).unwrap_err();
        let empty_arm_name_error = ConfigDocument::parse(empty_arm_name.as_bytes()).unwrap_err();

        assert!(
            matches!(&wrong_head_error, DocumentError::ChainWrongHead { pointer, .. } if pointer == "/studies/0/fallback"),
            "{wrong_head_error:?}"
        );
        assert!(
            matches!(&slots_error, DocumentError::SlotsOutOfRange { pointer, start: 10, end: 10_001 } if pointer == "/studies/0/arms/1/slots"),
            "{slots_error:?}"
        );
        assert!(
            matches!(&arms_error, DocumentError::DuplicateArmName { pointer, .. } if pointer == "/studies/0/arms/1/name"),
            "{arms_error:?}"
        );
        assert!(
            matches!(&empty_salt_error, DocumentError::EmptyString { pointer } if pointer == "/studies/0/salt"),
            "{empty_salt_error:?}"
        );
        assert!(
            matches!(&empty_arm_name_error, DocumentError::EmptyString { pointer } if pointer == "/studies/0/arms/1/name"),
            "{empty_arm_name_error:?}"
        );
    }

    /// A document of one study per entry `(layer, unit, salt, arms as JSON text)`, the studies
    /// named `s0`, `s1`, ... in order.
    fn layered_document(studies: &[(&str, &str, &str, &str)]) -> String {
        let studies: Vec<String> = studies
            .iter()
            .enumerate()
            .map(|(index, (layer, unit, salt, arms))| {
                format!(
                    r#"{{"name": "s{index}", "unit": "{unit}", "layer": "{layer}",
                    "salt": "{salt}", "fallback": {{"exclude": true}}, "arms": {arms}}}"#
                )
            })
            .collect();
        format!(
            r#"{{"parameters": {{"shared": 0}}, "studies": [{}]}}"#,
            studies.join(", ")
        )
    }

    /// The pointer a layer rule refusal names, with the name of its variant.
    fn layer_rule_refusal(error: &DocumentError) -> Option<(&'static str, &str)> {
        match error {
            DocumentError::MixedUnitsInLayer { pointer } => Some(("mixed_units", pointer)),
            DocumentError::OverlappingArms { pointer } => Some(("overlapping_arms", pointer)),
            DocumentError::MixedSaltsInLayer { pointer } => Some(("mixed_salts", pointer)),
            DocumentError::OverlappingArmsInLayer { pointer } => {
                Some(("overlapping_arms_in_layer", pointer))
            }
            DocumentError::ParameterInTwoLayers { pointer } => {
                Some(("parameter_in_two_layers", pointer))
            }
            DocumentError::Shape(_)
            | DocumentError::FallbackForm { .. }
            | DocumentError::ChainTooShort { .. }
            | DocumentError::ChainRepeatsUnit { .. }
            | DocumentError::ChainWrongHead { .. }
            | DocumentError::SlotsOutOfRange { .. }
            | DocumentError::EmptyString { .. }
            | DocumentError::DuplicateStudyName { .. }
            | DocumentError::DuplicateArmName { .. } => None,
        }
    }

    const ARM_0_10: &str = r#"[{"name": "a", "slots": [0, 10], "parameters": {}}]"#;
    const ARM_20_30: &str = r#"[{"name": "a", "slots": [20, 30], "parameters": {}}]"#;

    /// Asserts each case `(label, document, rule, pointer)` is refused by that layer rule, naming
    /// that pointer.
    fn assert_layer_refusals(cases: &[(&str, String, &str, &str)]) {
        for (label, json, expected_rule, expected_pointer) in cases {
            let error = ConfigDocument::parse(json.as_bytes()).unwrap_err();
            assert_eq!(
                layer_rule_refusal(&error),
                Some((*expected_rule, *expected_pointer)),
                "{label}: {error:?}"
            );
        }
    }

    #[test]
    fn refuses_a_unit_or_salt_other_than_the_first_of_the_layer() {
        assert_layer_refusals(&[
            (
                "a unit other than the layer's, behind a study of another layer",
                layered_document(&[
                    ("l", "trace", "x", ARM_0_10),
                    ("m", "session", "y", ARM_0_10),
                    ("l", "session", "x", ARM_20_30),
                ]),
                "mixed_units",
                "/studies/2/unit",
            ),
            (
                "a salt other than the layer's",
                layered_document(&[
                    ("l", "trace", "x", ARM_0_10),
                    ("l", "trace", "y", ARM_20_30),
                ]),
                "mixed_salts",
                "/studies/1/salt",
            ),
        ]);
    }

    #[test]
    fn refuses_overlapping_arms_of_a_study_naming_the_first_in_document_order() {
        assert_layer_refusals(&[
            (
                "two arms of one study overlap; the held arm is the first",
                layered_document(&[
                    ("l", "trace", "x", ARM_0_10),
                    (
                        "m",
                        "trace",
                        "y",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                            {"name": "b", "slots": [20, 30], "parameters": {}},
                            {"name": "c", "slots": [25, 40], "parameters": {}}]"#,
                    ),
                ]),
                "overlapping_arms",
                "/studies/1/arms/1/slots",
            ),
            (
                "an arm inside a longer arm of its study, listed first",
                layered_document(&[(
                    "l",
                    "trace",
                    "x",
                    r#"[{"name": "a", "slots": [40, 50], "parameters": {}},
                        {"name": "b", "slots": [0, 100], "parameters": {}}]"#,
                )]),
                "overlapping_arms",
                "/studies/0/arms/0/slots",
            ),
            (
                "an arm reached only by an arm that outgrew the first one held",
                layered_document(&[(
                    "l",
                    "trace",
                    "x",
                    r#"[{"name": "a", "slots": [50, 60], "parameters": {}},
                        {"name": "b", "slots": [0, 10], "parameters": {}},
                        {"name": "c", "slots": [5, 100], "parameters": {}}]"#,
                )]),
                "overlapping_arms",
                "/studies/0/arms/0/slots",
            ),
        ]);
    }

    #[test]
    fn refuses_overlapping_arms_of_a_layer_naming_the_first_in_document_order() {
        assert_layer_refusals(&[
            (
                "a later arm inside an earlier study's arm of the layer",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 100], "parameters": {}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [50, 60], "parameters": {}}]"#,
                    ),
                ]),
                "overlapping_arms_in_layer",
                "/studies/0/arms/0/slots",
            ),
            (
                "an overlap behind a longer arm of a third study",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [90, 100], "parameters": {}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 95], "parameters": {}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [10, 20], "parameters": {}}]"#,
                    ),
                ]),
                "overlapping_arms_in_layer",
                "/studies/0/arms/0/slots",
            ),
            (
                "an overlap between the second arms of two studies",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                            {"name": "b", "slots": [30, 40], "parameters": {}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [10, 20], "parameters": {}},
                            {"name": "b", "slots": [39, 50], "parameters": {}}]"#,
                    ),
                ]),
                "overlapping_arms_in_layer",
                "/studies/0/arms/1/slots",
            ),
        ]);
    }

    #[test]
    fn refuses_a_parameter_overridden_from_a_second_layer() {
        assert_layer_refusals(&[(
            "a parameter overridden from a second layer",
            layered_document(&[
                (
                    "l",
                    "trace",
                    "x",
                    r#"[{"name": "a", "slots": [0, 10], "parameters": {"a/b~c": 1}}]"#,
                ),
                (
                    "m",
                    "session",
                    "y",
                    r#"[{"name": "a", "slots": [0, 10], "parameters": {"other": 1}},
                            {"name": "b", "slots": [10, 20], "parameters": {"a/b~c": 2}}]"#,
                ),
            ]),
            "parameter_in_two_layers",
            "/studies/1/arms/1/parameters/a~1b~0c",
        )]);
    }

    #[test]
    fn reports_only_the_first_broken_layer_rule_in_rule_order() {
        let overlapping_arms = r#"[{"name": "a", "slots": [0, 10], "parameters": {"p": 1}},
            {"name": "b", "slots": [5, 15], "parameters": {}}]"#;
        let cases: Vec<(&str, String, &str)> = vec![
            (
                "mixed units in a later study beat overlapping arms in an earlier one",
                layered_document(&[
                    ("l", "trace", "x", overlapping_arms),
                    ("l", "session", "y", ARM_0_10),
                ]),
                "mixed_units",
            ),
            (
                "overlapping arms beat mixed salts",
                layered_document(&[
                    ("l", "trace", "x", ARM_0_10),
                    ("l", "trace", "y", overlapping_arms),
                ]),
                "overlapping_arms",
            ),
            (
                "mixed salts beat an overlap in the layer",
                layered_document(&[("l", "trace", "x", ARM_0_10), ("l", "trace", "y", ARM_0_10)]),
                "mixed_salts",
            ),
            (
                "an overlap in the layer beats a parameter in two layers",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {"p": 1}}]"#,
                    ),
                    (
                        "m",
                        "trace",
                        "y",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {"p": 2}}]"#,
                    ),
                    ("m", "trace", "y", ARM_0_10),
                ]),
                "overlapping_arms_in_layer",
            ),
        ];

        for (label, json, expected_rule) in &cases {
            let error = ConfigDocument::parse(json.as_bytes()).unwrap_err();
            assert_eq!(
                layer_rule_refusal(&error).map(|(rule, _)| rule),
                Some(*expected_rule),
                "{label}: {error:?}"
            );
        }
    }

    #[test]
    fn accepts_layouts_the_layer_rules_allow() {
        let cases: Vec<(&str, String)> = vec![
            (
                "one study per layer, units, salts and slots all different or overlapping",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 100], "parameters": {"p": 1}}]"#,
                    ),
                    (
                        "m",
                        "session",
                        "y",
                        r#"[{"name": "a", "slots": [50, 60], "parameters": {"q": 1}}]"#,
                    ),
                    (
                        "n",
                        "end_user",
                        "z",
                        r#"[{"name": "a", "slots": [0, 10000], "parameters": {"shared": 1}}]"#,
                    ),
                ]),
            ),
            (
                "two studies of one layer with one salt and disjoint arms",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                            {"name": "b", "slots": [50, 60], "parameters": {}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [20, 40], "parameters": {}}]"#,
                    ),
                ]),
            ),
            (
                "arms touching at a boundary, in one study and across studies of a layer",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {}},
                            {"name": "b", "slots": [10, 20], "parameters": {}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [20, 30], "parameters": {}}]"#,
                    ),
                ]),
            ),
            (
                "one parameter overridden by two studies of one layer",
                layered_document(&[
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [0, 10], "parameters": {"p": 1}}]"#,
                    ),
                    (
                        "l",
                        "trace",
                        "x",
                        r#"[{"name": "a", "slots": [10, 20], "parameters": {"p": 2}}]"#,
                    ),
                ]),
            ),
        ];

        for (label, json) in &cases {
            let parsed = ConfigDocument::parse(json.as_bytes());
            assert!(parsed.is_ok(), "{label}: {parsed:?}");
        }
    }
}
