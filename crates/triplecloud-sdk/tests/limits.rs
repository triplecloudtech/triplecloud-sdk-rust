//! Token buckets, run guards and tool modes, read from the bundle: a bucket refusing and
//! refilling, each guard tripping with what it stamps, the cost of a call, and each tool mode.

#![allow(clippy::float_cmp)]

mod support;

use std::time::Duration;

use opentelemetry::{
    KeyValue, Value,
    trace::{Tracer as _, TracerProvider as _},
};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use triplecloud_sdk::{
    delivery::{BundleDelivery, DeliveryOptions},
    guards::{Guard, Usage},
    limits::LimitKind,
    parameters::ToolDecision,
    runtime::{Runtime, RuntimeOptions},
    telemetry::attributes,
    trace::{CallRefusal, RetryDenied, TraceId, TraceIdentity},
};

use self::support::{
    ENVIRONMENT, PollScript, SDK_KEY, StubDelivery, TestSigner, WORKSPACE_ID, full, key_list_body,
    now, payload,
};

const CONFIG: &str = "support-agent";

async fn runtime(document: &str) -> (StubDelivery, Runtime) {
    let signer = TestSigner::new("k1", 1);
    let service = StubDelivery::start(key_list_body(&[&signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(5, document)),
        "e5",
    ))]);
    let delivery = BundleDelivery::start(
        DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
            .with_clock(now),
    )
    .await
    .unwrap();
    (
        service,
        Runtime::new(delivery, RuntimeOptions::new()).unwrap(),
    )
}

fn document(parameters: &str) -> String {
    format!(r#"{{"parameters": {parameters}, "studies": []}}"#)
}

fn trace(seed: u8) -> TraceId {
    TraceId::from_bytes([seed; 16]).unwrap()
}

fn spans() -> (SdkTracerProvider, InMemorySpanExporter) {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    (provider, exporter)
}

/// The attributes of the only finished span.
fn only_span_attributes(exporter: &InMemorySpanExporter) -> Vec<KeyValue> {
    let spans = exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 1);
    spans[0].attributes.clone()
}

/// The last value set for `key`: the in-memory exporter keeps every write, an OTLP backend the
/// last.
fn attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a Value> {
    attributes
        .iter()
        .rev()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| &attribute.value)
}

#[tokio::test]
async fn a_bucket_refuses_a_call_it_has_no_room_for_and_refills() {
    // 600,000 tokens a minute refill 10 a millisecond.
    let (_service, runtime) = runtime(&document(
        r#"{"tc.rate_limits": {"fast": {"interactive": {"tokens_per_minute": 600000}}}}"#,
    ))
    .await;
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    let grant = call.take_capacity("fast", "interactive", 600_000).unwrap();
    let refused = call
        .take_capacity("fast", "interactive", 600_000)
        .unwrap_err();
    assert_eq!(refused.model(), "fast");
    assert_eq!(refused.priority(), "interactive");
    assert_eq!(refused.limit(), LimitKind::Tokens);
    assert!(
        refused
            .retry_after()
            .is_some_and(|wait| wait > Duration::ZERO && wait <= Duration::from_mins(1))
    );
    assert_eq!(
        call.take_capacity("fast", "interactive", 600_001)
            .unwrap_err()
            .retry_after(),
        None
    );
    // Another class, and a model without limits, are not this bucket.
    let other_class = call.take_capacity("fast", "batch", 600_000).unwrap();
    call.settle_capacity(other_class, 600_000);
    let unlimited = call.take_capacity("slow", "interactive", u64::MAX).unwrap();
    call.settle_capacity(unlimited, u64::MAX);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let refilled = call.take_capacity("fast", "interactive", 100).unwrap();
    call.settle_capacity(refilled, 100);

    // The first call used a tenth of its estimate: the rest is back for the next trace's calls.
    call.settle_capacity(grant, 60_000);
    let next = runtime.join_trace(TraceIdentity::new(trace(2)));
    let next_call = next.begin_call(CONFIG).unwrap();
    let returned = next_call
        .take_capacity("fast", "interactive", 500_000)
        .unwrap();
    next_call.settle_capacity(returned, 500_000);
}

#[tokio::test]
async fn the_steps_guard_refuses_the_call_past_it_and_stamps_it() {
    let (_service, runtime) = runtime(&document(r#"{"tc.guards": {"max_steps": 2}}"#)).await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));

    assert_eq!(scope.begin_call(CONFIG).unwrap().call_sequence(), 0);
    assert_eq!(scope.begin_call(CONFIG).unwrap().call_sequence(), 1);
    let refused = provider
        .tracer("test")
        .in_span("third", |_| scope.begin_call(CONFIG).unwrap_err());

    assert_eq!(refused, CallRefusal::GuardTripped(Guard::Steps));
    assert_eq!(
        attribute(&only_span_attributes(&exporter), attributes::GUARD_TRIPPED),
        Some(&Value::from("max_steps"))
    );
    // A refused call takes no number: the guard stays tripped, and the trace's steps stay two.
    assert_eq!(
        scope.begin_call(CONFIG).unwrap_err(),
        CallRefusal::GuardTripped(Guard::Steps)
    );
    // A config the bundle does not hold has no guards.
    assert_eq!(
        scope.begin_call("unknown-agent").unwrap().call_sequence(),
        2
    );
    let other = runtime.join_trace(TraceIdentity::new(trace(2)));
    assert_eq!(other.begin_call(CONFIG).unwrap().call_sequence(), 0);
}

#[tokio::test]
async fn the_retries_guard_refuses_a_calls_retry_past_it_and_stamps_it() {
    let (_service, runtime) = runtime(&document(
        r#"{
            "tc.guards": {"max_retries_per_call": 2},
            "tc.retry_budget": {"ratio": 0.0, "min_retries_per_second": 100.0}
        }"#,
    ))
    .await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    let outcomes: Vec<_> = provider.tracer("test").in_span("call", |_| {
        (0..3).map(|_| call.clone().try_retry()).collect()
    });

    assert_eq!(
        outcomes,
        [
            Ok(()),
            Ok(()),
            Err(RetryDenied::GuardTripped(Guard::RetriesPerCall))
        ]
    );
    let stamps = only_span_attributes(&exporter);
    assert_eq!(
        attribute(&stamps, attributes::GUARD_TRIPPED),
        Some(&Value::from("max_retries_per_call"))
    );
    assert_eq!(attribute(&stamps, attributes::RETRY_DENIED), None);
    // The next call of the trace has retries of its own.
    assert_eq!(scope.begin_call(CONFIG).unwrap().try_retry(), Ok(()));
}

#[tokio::test]
async fn a_retry_the_budget_denies_is_not_counted_against_the_guard() {
    let (_service, runtime) = runtime(&document(
        r#"{
            "tc.guards": {"max_retries_per_call": 1},
            "tc.retry_budget": {"ratio": 0.0, "min_retries_per_second": 0.0}
        }"#,
    ))
    .await;
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    for _ in 0..3 {
        assert_eq!(call.try_retry(), Err(RetryDenied::BudgetSpent));
    }
}

const PRICED: &str = r#"
    "tc.prices": {
        "gpt-x": {"input_usd_per_million": 2.0, "output_usd_per_million": 8.0},
        "gpt-y": {
            "input_usd_per_million": 1.0,
            "output_usd_per_million": 1.0,
            "cached_input_usd_per_million": 0.0
        }
    }"#;

#[tokio::test]
async fn the_run_cost_guard_trips_on_the_cost_the_trace_reported() {
    let (_service, runtime) = runtime(&document(&format!(
        r#"{{"tc.guards": {{"max_run_cost_usd": 0.01}}, {PRICED}}}"#
    )))
    .await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    // 1,000 input and 1,000 output tokens of gpt-x: 0.002 + 0.008.
    let cost = provider.tracer("test").in_span("call", |_| {
        call.record_usage(&Usage::new("gpt-x", 1_000, 1_000))
    });

    assert_eq!(cost, Some(0.01));
    let stamps = only_span_attributes(&exporter);
    assert_eq!(
        attribute(&stamps, attributes::COST_USD),
        Some(&Value::F64(0.01))
    );
    assert_eq!(attribute(&stamps, attributes::PRICE_UNKNOWN), None);
    assert_eq!(
        scope.begin_call(CONFIG).unwrap_err(),
        CallRefusal::GuardTripped(Guard::RunCost)
    );
    // The guard is the trace's: another trace of the agent begins.
    let other = runtime.join_trace(TraceIdentity::new(trace(2)));
    other.begin_call(CONFIG).unwrap();
}

#[tokio::test]
async fn a_model_without_a_price_costs_nothing_and_says_so() {
    let (_service, runtime) = runtime(&document(&format!(
        r#"{{"tc.guards": {{"max_run_cost_usd": 0.000001}}, {PRICED}}}"#
    )))
    .await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    let (unknown, cached) = provider.tracer("test").in_span("call", |_| {
        (
            call.record_usage(&Usage::new("gpt-unknown", 1_000_000, 1_000_000)),
            call.record_usage(&Usage::new("gpt-y", 0, 0).with_cached_input_tokens(1_000_000)),
        )
    });

    assert_eq!((unknown, cached), (None, Some(0.0)));
    let stamps = only_span_attributes(&exporter);
    assert_eq!(
        attribute(&stamps, attributes::PRICE_UNKNOWN),
        Some(&Value::Bool(true))
    );
    scope.begin_call(CONFIG).unwrap();
}

#[tokio::test]
async fn the_hourly_cost_guard_trips_for_the_agent_across_its_traces() {
    let (_service, runtime) = runtime(&document(&format!(
        r#"{{"tc.guards": {{"max_hourly_cost_usd": 0.02}}, {PRICED}}}"#
    )))
    .await;
    let (provider, exporter) = spans();

    for seed in 1..=2 {
        let scope = runtime.join_trace(TraceIdentity::new(trace(seed)));
        scope
            .begin_call(CONFIG)
            .unwrap()
            .record_usage(&Usage::new("gpt-x", 1_000, 1_000));
    }
    let scope = runtime.join_trace(TraceIdentity::new(trace(3)));
    let refused = provider
        .tracer("test")
        .in_span("call", |_| scope.begin_call(CONFIG).unwrap_err());

    assert_eq!(refused, CallRefusal::GuardTripped(Guard::HourlyCost));
    assert_eq!(
        attribute(&only_span_attributes(&exporter), attributes::GUARD_TRIPPED),
        Some(&Value::from("max_hourly_cost_usd"))
    );
    // The cost is the agent's: another agent on the replica begins.
    scope.begin_call("unknown-agent").unwrap();
}

#[tokio::test]
async fn each_tool_mode_decides_what_the_adapter_does() {
    let (_service, runtime) = runtime(&document(
        r#"{"tc.tool_modes": {"search": "live", "payments": "stub", "files": "read_only"}}"#,
    ))
    .await;
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    assert_eq!(call.decide_tool("search", false), ToolDecision::Run);
    assert_eq!(
        call.decide_tool("payments", true),
        ToolDecision::UseRecordedOutput
    );
    assert_eq!(call.decide_tool("files", true), ToolDecision::Run);
    assert_eq!(call.decide_tool("files", false), ToolDecision::Refuse);
    assert_eq!(call.decide_tool("calendar", false), ToolDecision::Run);
    // A config the bundle does not hold runs every tool live.
    let unknown = scope.begin_call("unknown-agent").unwrap();
    assert_eq!(unknown.decide_tool("payments", false), ToolDecision::Run);
}

#[tokio::test]
async fn a_study_of_the_guards_records_its_exposure_when_the_call_begins() {
    let (_service, runtime) = runtime(
        r#"{
            "parameters": {},
            "studies": [
                {"name": "short-runs", "unit": "session", "layer": "guards", "salt": "guards-v1",
                 "fallback": {"exclude": true},
                 "arms": [{"name": "one-step", "slots": [0, 10000],
                           "parameters": {"tc.guards": {"max_steps": 1}}}]}
            ]
        }"#,
    )
    .await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)).with_session_id("session-1"));

    provider.tracer("test").in_span("call", |_| {
        scope.begin_call(CONFIG).unwrap();
    });

    let spans = exporter.get_finished_spans().unwrap();
    let exposure = spans[0]
        .events
        .iter()
        .find(|event| event.name == "feature_flag.evaluation")
        .unwrap();
    assert_eq!(
        attribute(&exposure.attributes, attributes::FEATURE_FLAG_KEY),
        Some(&Value::from("support-agent/short-runs"))
    );
    assert_eq!(
        scope.begin_call(CONFIG).unwrap_err(),
        CallRefusal::GuardTripped(Guard::Steps)
    );
}
