//! A call's endpoint pool and retry budget, read from the bundle: the region filter, a retry sent
//! elsewhere after a failure, a model without a pool, and a retry storm the budget denies, with
//! what each stamps on the call's span.

mod support;

use opentelemetry::{
    KeyValue, Value,
    trace::{Tracer as _, TracerProvider as _},
};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use triplecloud_sdk::{
    delivery::{BundleDelivery, DeliveryOptions},
    pool::{EndpointOutcome, PoolError, QuotaReport},
    runtime::{Runtime, RuntimeOptions},
    telemetry::attributes,
    trace::{RetryDenied, TraceId, TraceIdentity},
};

use self::support::{
    ENVIRONMENT, PollScript, SDK_KEY, StubDelivery, TestSigner, WORKSPACE_ID, full, key_list_body,
    now, payload,
};

const CONFIG: &str = "support-agent";

/// `fast` has an endpoint per region and one in none; `closed` has none enabled. The replica may
/// use `eu` only. The budget allows one retry per window without successes, and none per success.
const DOCUMENT: &str = r#"{
    "parameters": {
        "tc.endpoints": {
            "fast": [
                {"id": "openai-us", "region": "us"},
                {"id": "openai-eu", "region": "eu", "weight": 3},
                {"id": "azure-any"}
            ],
            "closed": [{"id": "off", "enabled": false}]
        },
        "tc.region": ["eu"],
        "tc.retry_budget": {"ratio": 0.0, "min_retries_per_second": 0.1}
    },
    "studies": []
}"#;

async fn runtime() -> (StubDelivery, Runtime) {
    let signer = TestSigner::new("k1", 1);
    let service = StubDelivery::start(key_list_body(&[&signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(5, DOCUMENT)),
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

fn trace(seed: u8) -> TraceId {
    TraceId::from_bytes([seed; 16]).unwrap()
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
async fn a_call_is_sent_within_its_region_and_a_retry_elsewhere_after_a_failure() {
    let (_service, runtime) = runtime().await;
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    let (first, retry) = provider.tracer("test").in_span("llm", |_| {
        let first = call.choose_endpoint("fast", &[]).unwrap().unwrap();
        call.report_endpoint(&first, EndpointOutcome::Failed(Some(503)));
        let retry = call.choose_endpoint("fast", &[&first]).unwrap().unwrap();
        (first, retry)
    });

    let allowed = ["openai-eu", "azure-any"];
    assert!(allowed.contains(&first.as_str()), "{first}");
    assert!(allowed.contains(&retry.as_str()), "{retry}");
    assert_ne!(first, retry);
    let span = &exporter.get_finished_spans().unwrap()[0];
    assert_eq!(
        attribute(&span.attributes, attributes::ENDPOINT_ID),
        Some(&Value::from(retry.clone()))
    );

    // The failed endpoint stays ejected for the next call of another trace; it answers once
    // ejected endpoints are all that is left.
    let next = runtime.join_trace(TraceIdentity::new(trace(2)));
    let next_call = next.begin_call(CONFIG).unwrap();
    for _ in 0..20 {
        assert_eq!(
            next_call.choose_endpoint("fast", &[]).unwrap().as_deref(),
            Some(retry.as_str())
        );
    }
    next_call.report_endpoint(&retry, EndpointOutcome::Failed(None));
    let both_ejected = next_call.choose_endpoint("fast", &[]).unwrap().unwrap();
    assert!(allowed.contains(&both_ejected.as_str()));
    next_call.report_endpoint(
        &both_ejected,
        EndpointOutcome::Answered(QuotaReport::default()),
    );
}

#[tokio::test]
async fn a_model_without_a_pool_uses_the_callers_client_and_an_empty_pool_is_an_error() {
    let (_service, runtime) = runtime().await;
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    assert_eq!(call.choose_endpoint("slow", &[]), Ok(None));
    assert_eq!(
        call.choose_endpoint("closed", &[]),
        Err(PoolError::NoEndpointAvailable("closed".to_owned()))
    );
}

#[tokio::test]
async fn the_retry_budget_denies_a_storm_and_stamps_the_denial() {
    let (_service, runtime) = runtime().await;
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)));
    let call = scope.begin_call(CONFIG).unwrap();

    let outcomes: Vec<_> = provider
        .tracer("test")
        .in_span("storm", |_| (0..50).map(|_| call.try_retry()).collect());

    // The bundle's budget: 0.1 retries per second over the window, and nothing per success.
    assert_eq!(outcomes[0], Ok(()));
    assert!(
        outcomes[1..]
            .iter()
            .all(|outcome| *outcome == Err(RetryDenied::BudgetSpent))
    );
    let span = &exporter.get_finished_spans().unwrap()[0];
    assert_eq!(
        attribute(&span.attributes, attributes::RETRY_DENIED),
        Some(&Value::Bool(true))
    );
    // The budget is the replica's: another trace finds it spent too.
    let other = runtime.join_trace(TraceIdentity::new(trace(2)));
    assert_eq!(
        other.begin_call(CONFIG).unwrap().try_retry(),
        Err(RetryDenied::BudgetSpent)
    );
}
