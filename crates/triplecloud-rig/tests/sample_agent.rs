//! The sample agent and the done test of the SDK: a Rig support agent whose system prompt a
//! session study varies and whose temperature a call study varies, run against a fake LLM client
//! and a stub delivery service serving signed bundles.
//!
//! Two replicas with one ticket key serve turns of one session alternately and keep it on one
//! arm; a ramp of the study reaches both and does not move the session; a third replica resumes
//! it from the ticket stored with its conversation; and an in-memory OpenTelemetry exporter
//! receives each call's span, with its exposures and stamps.

// Every temperature compared is a JSON literal read back unchanged, so equality is exact.
#![allow(clippy::float_cmp)]

mod fake;
#[path = "../../triplecloud-sdk/tests/support/mod.rs"]
mod support;

use std::time::Duration;

use opentelemetry::{KeyValue, Value, global};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use rig_agent::AgentBuilder;
use rig_memory::MemoryStore;
use triplecloud_rig::{MemoryTickets, RigParameters, RunSession, TripleCloudRig};
use triplecloud_sdk::{
    delivery::{BundleDelivery, DeliveryOptions},
    parameters::ParameterSet,
    runtime::{Runtime, RuntimeOptions},
    telemetry::attributes,
};

use self::{
    fake::{FAKE_MODEL, FakeLlm},
    support::{
        ENVIRONMENT, PollScript, SDK_KEY, StubDelivery, TestSigner, WORKSPACE_ID, full,
        key_list_body, now, payload,
    },
};

/// The agent's config: the stub's bundles carry one config of this name.
const CONFIG: &str = "support-agent";
const TICKET_KEY: [u8; 32] = [7; 32];
const SESSION: &str = "session-1";

const DEFAULT_PROMPT: &str = "You are a support agent.";
const CONCISE_PROMPT: &str = "You are a support agent. Answer in one sentence.";
const FRIENDLY_PROMPT: &str = "You are a support agent. Answer warmly.";

/// The bundle's document: arm `concise` of the prompt study owns slots `[0, concise_end)` and
/// `friendly` the rest; the temperature study splits calls in half. With the stub's workspace and
/// salt `tone-v1`, `session-1` lands in slot 5677 (computed by an independent Python `hashlib`
/// script), so it is `friendly` at 5000 and `concise` once the ramp reaches 9000.
fn document(concise_end: u32) -> String {
    format!(
        r#"{{
            "parameters": {{
                "system_prompt": "{DEFAULT_PROMPT}",
                "tc.prices": {{"{FAKE_MODEL}": {{
                    "input_usd_per_million": 2.0, "output_usd_per_million": 8.0
                }}}}
            }},
            "studies": [
                {{"name": "prompt", "unit": "session", "layer": "prompt", "salt": "tone-v1",
                  "fallback": {{"exclude": true}},
                  "arms": [
                    {{"name": "concise", "slots": [0, {concise_end}],
                      "parameters": {{"system_prompt": "{CONCISE_PROMPT}"}}}},
                    {{"name": "friendly", "slots": [{concise_end}, 10000],
                      "parameters": {{"system_prompt": "{FRIENDLY_PROMPT}"}}}}
                  ]}},
                {{"name": "temperature", "unit": "llm_request", "layer": "sampling",
                  "salt": "temperature-v1", "fallback": {{"exclude": true}},
                  "arms": [
                    {{"name": "cool", "slots": [0, 5000], "parameters": {{"temperature": 0.2}}}},
                    {{"name": "warm", "slots": [5000, 10000], "parameters": {{"temperature": 0.9}}}}
                  ]}}
            ]
        }}"#
    )
}

/// A replica: its delivery stub, runtime, fake LLM client and adapter.
struct Replica {
    service: StubDelivery,
    runtime: Runtime,
    llm: FakeLlm,
    adapter: TripleCloudRig,
}

impl Replica {
    /// A replica whose first poll brings bundle `serial`, keeping tickets in `store`.
    async fn start(
        signer: &TestSigner,
        serial: u64,
        concise_end: u32,
        store: &MemoryStore,
    ) -> Self {
        let service = StubDelivery::start(key_list_body(&[signer])).await;
        service.script([PollScript::Answer(full(
            signer.sign(payload(serial, &document(concise_end))),
            &format!("e{serial}"),
        ))]);
        let delivery = BundleDelivery::start(
            DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
                .with_clock(now)
                .with_kill_stream_timing(Duration::from_secs(5), Duration::from_millis(20)),
        )
        .await
        .unwrap();
        let runtime = Runtime::new(
            delivery,
            RuntimeOptions::new().with_ticket_key(&TICKET_KEY).unwrap(),
        )
        .unwrap();
        let adapter =
            TripleCloudRig::new(runtime.clone(), CONFIG, RigParameters::new(DEFAULT_PROMPT))
                .with_ticket_store(MemoryTickets::new(store.clone()));
        Self {
            service,
            runtime,
            llm: FakeLlm::default(),
            adapter,
        }
    }

    /// One turn of `session-1`, its conversation kept in `store`; the system prompt it was sent.
    async fn turn(&self, store: &MemoryStore, prompt: &str) -> String {
        self.turn_with(&self.adapter, store, prompt).await
    }

    async fn turn_with(
        &self,
        adapter: &TripleCloudRig,
        store: &MemoryStore,
        prompt: &str,
    ) -> String {
        let agent = AgentBuilder::new(self.llm.model())
            .preamble(DEFAULT_PROMPT)
            .memory(store.clone())
            .conversation(SESSION)
            .build();
        agent
            .prompt(prompt)
            .add_hook(adapter.hook(RunSession::new().with_session_id(SESSION)))
            .await
            .unwrap();
        self.llm.last_system_prompt()
    }

    /// Make the replica's next poll bring bundle `serial`.
    async fn poll_in(&self, signer: &TestSigner, serial: u64, concise_end: u32) {
        self.service.script([PollScript::Answer(full(
            signer.sign(payload(serial, &document(concise_end))),
            &format!("e{serial}"),
        ))]);
        self.runtime.delivery().poll().await;
        assert_eq!(self.runtime.delivery().held().unwrap().serial(), serial);
    }
}

fn attribute<'a>(span: &'a SpanData, key: &str) -> Option<&'a Value> {
    span.attributes
        .iter()
        .rev()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| &attribute.value)
}

fn exposures(span: &SpanData) -> Vec<(String, String, String)> {
    span.events
        .iter()
        .filter(|event| event.name == "feature_flag.evaluation")
        .map(|event| {
            let text = |key: &str| {
                event
                    .attributes
                    .iter()
                    .find(|attribute: &&KeyValue| attribute.key.as_str() == key)
                    .unwrap()
                    .value
                    .as_str()
                    .into_owned()
            };
            (
                text(attributes::FEATURE_FLAG_KEY),
                text(attributes::FEATURE_FLAG_VARIANT),
                text(attributes::STUDY_REASON),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_session_keeps_its_arm_across_replicas_a_ramp_and_a_resume() {
    let exporter = InMemorySpanExporter::default();
    global::set_tracer_provider(
        SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build(),
    );
    let signer = TestSigner::new("k1", 1);
    let store = MemoryStore::default();
    let first = Replica::start(&signer, 5, 5000, &store).await;
    let second = Replica::start(&signer, 5, 5000, &store).await;

    // The parameters the agent declares, as its CI publishes them.
    let mut declared = ParameterSet::new(CONFIG);
    RigParameters::new(DEFAULT_PROMPT)
        .declare_into(&mut declared)
        .unwrap();
    assert!(declared.declares("system_prompt") && declared.declares("temperature"));

    // Turns alternate between the replicas: the session is assigned once, then kept.
    assert_eq!(
        first.turn(&store, "Hi, my order is late.").await,
        FRIENDLY_PROMPT
    );
    assert_eq!(
        second.turn(&store, "It is order 42.").await,
        FRIENDLY_PROMPT
    );

    // The ramp reaches both replicas; the session stays where its ticket says.
    first.poll_in(&signer, 6, 9000).await;
    second.poll_in(&signer, 6, 9000).await;
    assert_eq!(first.turn(&store, "Any news?").await, FRIENDLY_PROMPT);
    assert_eq!(second.turn(&store, "Thanks.").await, FRIENDLY_PROMPT);

    // A third replica, started on the ramped bundle, resumes the session from the stored ticket.
    let third = Replica::start(&signer, 6, 9000, &store).await;
    assert_eq!(third.turn(&store, "One more thing.").await, FRIENDLY_PROMPT);
    // Without that ticket the ramped bundle puts the session in `concise`.
    let without_tickets = TripleCloudRig::new(
        third.runtime.clone(),
        CONFIG,
        RigParameters::new(DEFAULT_PROMPT),
    );
    let fresh_store = MemoryStore::default();
    assert_eq!(
        third
            .turn_with(&without_tickets, &fresh_store, "Hello.")
            .await,
        CONCISE_PROMPT
    );
    // The conversation went on across the replicas: the third was sent the turns before it.
    assert!(third.llm.requests()[0].chat_history.len() > 8);

    // Each call's temperature is its arm's.
    for llm in [&first.llm, &second.llm, &third.llm] {
        assert!(
            llm.requests()
                .iter()
                .all(|request| matches!(request.temperature, Some(0.2 | 0.9)))
        );
    }

    let spans = exporter.get_finished_spans().unwrap();
    let calls: Vec<_> = spans.iter().filter(|span| span.name == "chat").collect();
    assert_eq!(calls.len(), 6);
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(
            attribute(call, attributes::CONFIG_NAME),
            Some(&Value::from(CONFIG))
        );
        let serial = if index < 2 { 5 } else { 6 };
        assert_eq!(
            attribute(call, attributes::BUNDLE_SERIAL),
            Some(&Value::I64(serial))
        );
        assert_eq!(
            attribute(call, attributes::LIMIT_STEP),
            Some(&Value::I64(1))
        );
        assert_eq!(
            attribute(call, attributes::COST_USD),
            Some(&Value::F64(0.002 + 0.0008))
        );
        // Each run is its own trace, opened under the agent's `invoke_agent` span.
        let parent = spans
            .iter()
            .find(|span| span.span_context.span_id() == call.parent_span_id)
            .unwrap();
        assert_eq!(parent.name, format!("invoke_agent {CONFIG}"));

        let exposed = exposures(call);
        // The first turn and the turn without a ticket are assigned; the rest keep the ticket's arm.
        let prompt_reason = if index == 0 || index == 5 {
            "assigned"
        } else {
            "from_ticket"
        };
        let prompt_arm = if index == 5 { "concise" } else { "friendly" };
        assert!(exposed.contains(&(
            format!("{CONFIG}/prompt"),
            prompt_arm.to_owned(),
            prompt_reason.to_owned()
        )));
        let temperature = exposed
            .iter()
            .find(|(key, ..)| *key == format!("{CONFIG}/temperature"))
            .unwrap();
        assert!(temperature.1 == "cool" || temperature.1 == "warm");
    }
}
