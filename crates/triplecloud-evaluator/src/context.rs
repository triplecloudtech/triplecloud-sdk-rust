//! What the caller knows about a request, and the unit a study hashes for it.
//!
//! Ids are used exactly as given: nothing here trims, lowercases or re-encodes them. Their canonical
//! form is the SDK runtime's contract, and normalising here would hide a mismatch between what was
//! served and what is replayed later.

use std::borrow::Cow;

use crate::document::{Study, StudyFallback, StudyUnit};

/// The facts about one request that a study can hash. Every field is optional; an absent field and
/// the empty string both mean the context lacks it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestContext<'a> {
    end_user_id: Option<&'a str>,
    end_user_org_id: Option<&'a str>,
    session_id: Option<&'a str>,
    trace_id: Option<&'a str>,
    call_sequence: Option<u32>,
}

impl<'a> RequestContext<'a> {
    /// An empty string counts as missing, so it never reaches the hash.
    fn drop_empty_id(id: &str) -> Option<&str> {
        (!id.is_empty()).then_some(id)
    }

    /// A context that knows nothing.
    pub const fn new() -> Self {
        Self {
            end_user_id: None,
            end_user_org_id: None,
            session_id: None,
            trace_id: None,
            call_sequence: None,
        }
    }

    /// Sets the end user id. The empty string leaves it missing.
    #[must_use]
    pub fn with_end_user_id(mut self, end_user_id: &'a str) -> Self {
        self.end_user_id = Self::drop_empty_id(end_user_id);
        self
    }

    /// Sets the end user org id. The empty string leaves it missing.
    #[must_use]
    pub fn with_end_user_org_id(mut self, end_user_org_id: &'a str) -> Self {
        self.end_user_org_id = Self::drop_empty_id(end_user_org_id);
        self
    }

    /// Sets the session id. The empty string leaves it missing.
    #[must_use]
    pub fn with_session_id(mut self, session_id: &'a str) -> Self {
        self.session_id = Self::drop_empty_id(session_id);
        self
    }

    /// Sets the trace id. The empty string leaves it missing.
    #[must_use]
    pub fn with_trace_id(mut self, trace_id: &'a str) -> Self {
        self.trace_id = Self::drop_empty_id(trace_id);
        self
    }

    /// Sets the number of this LLM call within its trace, counted from 0.
    #[must_use]
    pub const fn with_call_sequence(mut self, call_sequence: u32) -> Self {
        self.call_sequence = Some(call_sequence);
        self
    }

    /// The end user id, if the context has one.
    pub const fn end_user_id(&self) -> Option<&'a str> {
        self.end_user_id
    }

    /// The end user org id, if the context has one.
    pub const fn end_user_org_id(&self) -> Option<&'a str> {
        self.end_user_org_id
    }

    /// The session id, if the context has one.
    pub const fn session_id(&self) -> Option<&'a str> {
        self.session_id
    }

    /// The trace id, if the context has one.
    pub const fn trace_id(&self) -> Option<&'a str> {
        self.trace_id
    }

    /// The number of this LLM call within its trace, if the context has it.
    pub const fn call_sequence(&self) -> Option<u32> {
        self.call_sequence
    }

    /// The id of `unit` in this context: the field of the same name, except that an `llm_request`
    /// is the trace id, `/`, and the decimal call sequence. `None` when a part is missing.
    /// Only `llm_request` allocates.
    pub fn unit_id(&self, unit: StudyUnit) -> Option<Cow<'a, str>> {
        match unit {
            StudyUnit::EndUser => self.end_user_id.map(Cow::Borrowed),
            StudyUnit::EndUserOrg => self.end_user_org_id.map(Cow::Borrowed),
            StudyUnit::Session => self.session_id.map(Cow::Borrowed),
            StudyUnit::Trace => self.trace_id.map(Cow::Borrowed),
            StudyUnit::LlmRequest => {
                let trace_id = self.trace_id?;
                let call_sequence = self.call_sequence?;
                Some(Cow::Owned(format!("{trace_id}/{call_sequence}")))
            }
        }
    }

    /// The unit `study` hashes for this request. `Exclude` tries only the study's unit; `Chain`
    /// tries its units in order, so the unit returned may be a later one than the study's own.
    /// `None` when no tried unit is present: the request is left out of the study.
    pub fn select_unit(&self, study: &Study) -> Option<SelectedUnit<'a>> {
        let own_unit = [study.unit()];
        let candidates: &[StudyUnit] = match study.fallback() {
            StudyFallback::Exclude => &own_unit,
            StudyFallback::Chain(units) => units,
        };
        candidates.iter().find_map(|&candidate| {
            self.unit_id(candidate).map(|id| SelectedUnit {
                unit: candidate,
                id,
            })
        })
    }
}

/// The unit a study hashes for one request, and its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedUnit<'a> {
    unit: StudyUnit,
    id: Cow<'a, str>,
}

impl SelectedUnit<'_> {
    /// Which unit was selected; with a chain it may be a later one than the study's own.
    pub const fn unit(&self) -> StudyUnit {
        self.unit
    }

    /// The id of the unit, never empty.
    pub fn id(&self) -> &str {
        &self.id
    }
}

#[cfg(test)]
mod tests {
    use super::RequestContext;
    use crate::document::{ConfigDocument, Study, StudyUnit};

    /// The one study of a document that has the given unit and fallback (JSON text).
    fn parse_study(unit: &str, fallback: &str) -> Study {
        let document = format!(
            r#"{{"parameters": {{}}, "studies": [{{"name": "s", "unit": "{unit}", "layer": "l",
            "salt": "x", "fallback": {fallback},
            "arms": [{{"name": "a", "slots": [0, 10], "parameters": {{}}}}]}}]}}"#
        );
        ConfigDocument::parse(document.as_bytes())
            .unwrap()
            .studies()[0]
            .clone()
    }

    fn build_full_context() -> RequestContext<'static> {
        RequestContext::new()
            .with_end_user_id("u1")
            .with_end_user_org_id("o1")
            .with_session_id("s1")
            .with_trace_id("t1")
            .with_call_sequence(7)
    }

    #[test]
    fn every_unit_maps_to_its_field() {
        let cases = [
            (StudyUnit::EndUser, "u1"),
            (StudyUnit::EndUserOrg, "o1"),
            (StudyUnit::Session, "s1"),
            (StudyUnit::Trace, "t1"),
            (StudyUnit::LlmRequest, "t1/7"),
        ];
        for (unit, expected) in cases {
            assert_eq!(
                build_full_context().unit_id(unit).as_deref(),
                Some(expected),
                "{unit:?}"
            );
        }
    }

    #[test]
    fn llm_request_counts_the_sequence_in_decimal_from_zero_to_the_maximum() {
        let cases = [(0, "t1/0"), (4_294_967_295, "t1/4294967295")];
        for (call_sequence, expected) in cases {
            let context = RequestContext::new()
                .with_trace_id("t1")
                .with_call_sequence(call_sequence);
            assert_eq!(
                context.unit_id(StudyUnit::LlmRequest).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn llm_request_is_missing_with_only_one_of_its_parts() {
        let trace_only = RequestContext::new().with_trace_id("t1");
        let sequence_only = RequestContext::new().with_call_sequence(0);
        assert_eq!(trace_only.unit_id(StudyUnit::LlmRequest), None);
        assert_eq!(sequence_only.unit_id(StudyUnit::LlmRequest), None);
    }

    #[test]
    fn an_empty_string_leaves_the_field_missing() {
        let cases = [
            (
                RequestContext::new().with_end_user_id(""),
                StudyUnit::EndUser,
            ),
            (
                RequestContext::new().with_end_user_org_id(""),
                StudyUnit::EndUserOrg,
            ),
            (
                RequestContext::new().with_session_id(""),
                StudyUnit::Session,
            ),
            (RequestContext::new().with_trace_id(""), StudyUnit::Trace),
        ];
        for (context, unit) in cases {
            assert_eq!(context.unit_id(unit), None, "{unit:?}");
        }
        let empty_trace = RequestContext::new()
            .with_trace_id("")
            .with_call_sequence(0);
        assert_eq!(empty_trace.unit_id(StudyUnit::LlmRequest), None);
    }

    #[test]
    fn a_later_empty_string_clears_an_earlier_value() {
        let context = RequestContext::new()
            .with_session_id("s1")
            .with_session_id("");
        assert_eq!(context.session_id(), None);
    }

    #[test]
    fn exclude_tries_only_the_study_unit() {
        let study = parse_study("session", r#"{"exclude": true}"#);
        let session_context = RequestContext::new().with_session_id("s1");
        let selected = session_context.select_unit(&study).unwrap();
        assert_eq!((selected.unit(), selected.id()), (StudyUnit::Session, "s1"));

        let others_only = RequestContext::new()
            .with_end_user_id("u1")
            .with_trace_id("t1");
        assert_eq!(others_only.select_unit(&study), None);
    }

    #[test]
    fn a_chain_takes_the_first_unit_in_its_own_order() {
        let study = parse_study("session", r#"{"chain": ["session", "end_user", "trace"]}"#);
        let select = |context: RequestContext<'_>| {
            context
                .select_unit(&study)
                .map(|selected| (selected.unit(), selected.id().to_owned()))
        };
        let end_user_and_trace = RequestContext::new()
            .with_end_user_id("u1")
            .with_trace_id("t1");

        assert_eq!(
            select(build_full_context()),
            Some((StudyUnit::Session, "s1".to_owned()))
        );
        assert_eq!(
            select(end_user_and_trace),
            Some((StudyUnit::EndUser, "u1".to_owned()))
        );
        assert_eq!(
            select(RequestContext::new().with_trace_id("t1")),
            Some((StudyUnit::Trace, "t1".to_owned()))
        );
        assert_eq!(
            select(RequestContext::new().with_end_user_org_id("o1")),
            None
        );
        assert_eq!(select(RequestContext::new()), None);
    }

    #[test]
    fn a_chain_skips_an_empty_end_user_id() {
        let study = parse_study("end_user", r#"{"chain": ["end_user", "session"]}"#);
        let context = RequestContext::new()
            .with_end_user_id("")
            .with_session_id("s1");
        let selected = context.select_unit(&study).unwrap();
        assert_eq!((selected.unit(), selected.id()), (StudyUnit::Session, "s1"));
    }

    #[test]
    fn a_chain_falls_through_an_llm_request_missing_a_part() {
        let study = parse_study("llm_request", r#"{"chain": ["llm_request", "trace"]}"#);
        let trace_only = RequestContext::new().with_trace_id("t1");
        let selected = trace_only.select_unit(&study).unwrap();
        assert_eq!((selected.unit(), selected.id()), (StudyUnit::Trace, "t1"));

        let sequence_only = RequestContext::new().with_call_sequence(3);
        assert_eq!(sequence_only.select_unit(&study), None);
    }
}
