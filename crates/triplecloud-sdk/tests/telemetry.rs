//! What the runtime writes into OpenTelemetry, received by in-memory exporters: exposures and
//! defaulted parameters as span events, the stamps of an LLM call span, the ticket that did not
//! fit in Baggage, and evaluation results as log records.

// Every temperature compared is a JSON literal read back unchanged, so equality is exact.
#![allow(clippy::float_cmp)]

mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use opentelemetry::{
    Context, KeyValue, Value,
    logs::{AnyValue, LoggerProvider as _},
    trace::{TraceContextExt as _, Tracer as _, TracerProvider as _},
};
use opentelemetry_sdk::{
    logs::{InMemoryLogExporter, SdkLoggerProvider},
    trace::{InMemorySpanExporter, SdkTracerProvider, SpanData},
};
use time::OffsetDateTime;
use triplecloud_sdk::{
    decision::ServedConfig,
    delivery::{BundleDelivery, DeliveryOptions},
    parameters::Parameter,
    runtime::{Runtime, RuntimeOptions},
    telemetry::{EvaluationResult, attributes},
    trace::{MAX_BAGGAGE_TICKET_BYTES, TraceId, TraceIdentity},
};

use self::support::{
    ENVIRONMENT, EXPIRES_AT, PollScript, SDK_KEY, StubDelivery, TestSigner, WORKSPACE_ID, full,
    key_list_body, now, payload,
};

const CONFIG: &str = "support-agent";

/// A session study on `tone` whose one arm takes every slot, a call study on `temperature` whose
/// one arm takes every slot, and `model`, which no study overrides.
const DOCUMENT: &str = r#"{
    "parameters": {"tone": "long", "temperature": 0.2, "model": "base", "max_tokens": "many"},
    "studies": [
        {"name": "tone", "unit": "session", "layer": "writer", "salt": "tone-v1",
         "fallback": {"exclude": true},
         "arms": [{"name": "short", "slots": [0, 10000], "parameters": {"tone": "short"}}]},
        {"name": "per-call", "unit": "llm_request", "layer": "calls", "salt": "calls-v1",
         "fallback": {"exclude": true},
         "arms": [{"name": "hot", "slots": [0, 10000], "parameters": {"temperature": 1.5}}]}
    ]
}"#;

// The hex SHA-256 of `<workspace>:<unit>:<id>`, computed by an independent Python `hashlib`
// script for the stub's workspace.
const SESSION_4_CONTEXT_ID: &str =
    "7256bc6c7e70b968b4eb0136b7e7a503bdfbe8ea33fad25a4a88e9b823a33c91";
const FIRST_CALL_CONTEXT_ID: &str =
    "f60fb93b3f4457322bcf7822c45cb54cffaadfb80ec38c9738251ca3b5c0df73";

fn trace_id() -> TraceId {
    TraceId::from_hex("11111111111111111111111111111111").unwrap()
}

async fn runtime_with(options: DeliveryOptions, runtime_options: RuntimeOptions) -> Runtime {
    let delivery = BundleDelivery::start(options).await.unwrap();
    Runtime::new(delivery, runtime_options).unwrap()
}

async fn serving(signer: &TestSigner, document: &str) -> StubDelivery {
    let service = StubDelivery::start(key_list_body(&[signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(5, document)),
        "e5",
    ))]);
    service
}

fn delivery_options(service: &StubDelivery) -> DeliveryOptions {
    DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT).with_clock(now)
}

fn spans() -> (SdkTracerProvider, InMemorySpanExporter) {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    (provider, exporter)
}

/// Run `body` inside a span named `name` that is current while it runs, then end the span.
fn in_span<T>(provider: &SdkTracerProvider, name: &'static str, body: impl FnOnce() -> T) -> T {
    provider.tracer("test").in_span(name, |_context| body())
}

fn attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a Value> {
    attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| &attribute.value)
}

fn finished(exporter: &InMemorySpanExporter, name: &str) -> SpanData {
    exporter
        .get_finished_spans()
        .unwrap()
        .into_iter()
        .find(|span| span.name == name)
        .unwrap_or_else(|| panic!("span {name} finished"))
}

fn events_named<'a>(span: &'a SpanData, name: &str) -> Vec<&'a [KeyValue]> {
    span.events
        .iter()
        .filter(|event| event.name == name)
        .map(|event| event.attributes.as_slice())
        .collect()
}

#[tokio::test]
async fn an_arm_is_exposed_once_per_trace_and_a_per_call_arm_once_per_call() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace_id()).with_session_id("session-4"));
    let tone = Parameter::new("tone", String::new());
    let temperature = Parameter::new("temperature", 0.0);
    let model = Parameter::new("model", String::new());

    in_span(&provider, "first", || {
        let call = scope.begin_call(CONFIG).unwrap();
        call.stamp_span();
        assert_eq!(call.read(&tone).value, "short");
        assert_eq!(call.read(&tone).value, "short");
        assert_eq!(call.read(&temperature).value, 1.5);
        assert_eq!(call.read(&model).value, "base");
    });
    in_span(&provider, "second", || {
        let call = scope.begin_call(CONFIG).unwrap();
        assert_eq!(call.read(&tone).value, "short");
        assert_eq!(call.read(&temperature).value, 1.5);
    });

    let first = finished(&exporter, "first");
    let exposures = events_named(&first, "feature_flag.evaluation");
    assert_eq!(exposures.len(), 2, "tone once, per-call once, model never");
    let expected = [
        (
            "support-agent/tone",
            "short",
            "session",
            "assigned",
            SESSION_4_CONTEXT_ID,
        ),
        (
            "support-agent/per-call",
            "hot",
            "llm_request",
            "assigned",
            FIRST_CALL_CONTEXT_ID,
        ),
    ];
    for (exposure, (key, variant, unit, reason, context_id)) in exposures.iter().zip(expected) {
        let text = |name| attribute(exposure, name).map(Value::as_str);
        assert_eq!(text(attributes::FEATURE_FLAG_KEY).as_deref(), Some(key));
        assert_eq!(
            text(attributes::FEATURE_FLAG_VARIANT).as_deref(),
            Some(variant)
        );
        assert_eq!(text(attributes::UNIT).as_deref(), Some(unit));
        assert_eq!(text(attributes::STUDY_REASON).as_deref(), Some(reason));
        assert_eq!(
            text(attributes::FEATURE_FLAG_CONTEXT_ID).as_deref(),
            Some(context_id)
        );
        assert_eq!(
            text(attributes::FEATURE_FLAG_PROVIDER).as_deref(),
            Some("triplecloud")
        );
        assert_eq!(
            text(attributes::FEATURE_FLAG_VERSION).as_deref(),
            Some("v5")
        );
        assert_eq!(
            attribute(exposure, attributes::BUNDLE_SERIAL),
            Some(&Value::I64(5))
        );
        // The raw unit id never leaves the process.
        assert!(
            exposure
                .iter()
                .all(|attribute| !attribute.value.as_str().contains("session-4"))
        );
    }
    // The second call is a unit of its own for the per-call study, so it is exposed again; the
    // session study is exposed once per trace.
    let second = finished(&exporter, "second");
    let second_exposures = events_named(&second, "feature_flag.evaluation");
    assert_eq!(second_exposures.len(), 1);
    assert_eq!(
        attribute(second_exposures[0], attributes::FEATURE_FLAG_KEY),
        Some(&Value::from("support-agent/per-call"))
    );
    assert_ne!(
        attribute(second_exposures[0], attributes::FEATURE_FLAG_CONTEXT_ID),
        Some(&Value::from(FIRST_CALL_CONTEXT_ID))
    );
}

#[tokio::test]
async fn a_call_in_a_baseline_arm_that_overrides_nothing_is_exposed() {
    // `control` holds all slots but the last, so the session lands in it.
    let document = r#"{
        "parameters": {"tone": "long"},
        "studies": [
            {"name": "tone", "unit": "session", "layer": "writer", "salt": "tone-v1",
             "fallback": {"exclude": true},
             "arms": [
                {"name": "control", "slots": [0, 9999], "parameters": {}},
                {"name": "short", "slots": [9999, 10000], "parameters": {"tone": "short"}}
             ]}
        ]
    }"#;
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, document).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace_id()).with_session_id("session-4"));

    in_span(&provider, "call", || {
        let call = scope.begin_call(CONFIG).unwrap();
        let Some(ServedConfig::Evaluated(config)) = call.served() else {
            panic!("the config is evaluated");
        };
        assert_eq!(config.studies()[0].arm(), Some("control"));
        assert_eq!(
            call.read(&Parameter::new("tone", String::new())).value,
            "long"
        );
        call.read(&Parameter::new("unrelated", 0_u32));
    });

    let span = finished(&exporter, "call");
    let exposures = events_named(&span, "feature_flag.evaluation");
    assert_eq!(exposures.len(), 1);
    assert_eq!(
        attribute(exposures[0], attributes::FEATURE_FLAG_VARIANT),
        Some(&Value::from("control"))
    );
    assert_eq!(
        attribute(exposures[0], attributes::FEATURE_FLAG_CONTEXT_ID),
        Some(&Value::from(SESSION_4_CONTEXT_ID))
    );
}

#[tokio::test]
async fn an_arm_kept_by_the_session_ticket_is_exposed_as_from_ticket() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let (provider, exporter) = spans();
    let tone = Parameter::new("tone", String::new());
    let first = runtime.join_trace(TraceIdentity::new(trace_id()).with_session_id("session-4"));
    first.begin_call(CONFIG).unwrap();
    let ticket = first.ticket().unwrap();

    let next_turn = runtime.join_trace(
        TraceIdentity::new(TraceId::from_hex("22222222222222222222222222222222").unwrap())
            .with_session_id("session-4")
            .with_ticket(ticket),
    );
    in_span(&provider, "turn", || {
        next_turn.begin_call(CONFIG).unwrap().read(&tone);
    });

    let span = finished(&exporter, "turn");
    let exposures = events_named(&span, "feature_flag.evaluation");
    assert_eq!(exposures.len(), 1);
    assert_eq!(
        attribute(exposures[0], attributes::STUDY_REASON),
        Some(&Value::from("from_ticket"))
    );
    assert_eq!(
        attribute(exposures[0], attributes::FEATURE_FLAG_CONTEXT_ID),
        Some(&Value::from(SESSION_4_CONTEXT_ID))
    );
}

#[tokio::test]
async fn a_default_served_for_a_reason_worth_seeing_is_recorded_with_it() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace_id()));

    in_span(&provider, "call", || {
        let call = scope.begin_call(CONFIG).unwrap();
        // The document says "many"; the code declares a number.
        assert_eq!(call.read(&Parameter::new("max_tokens", 256_u32)).value, 256);
        assert_eq!(call.read(&Parameter::new("unset", 1_u32)).value, 1);
        let other = scope.begin_call("unknown-agent").unwrap();
        assert_eq!(other.read(&Parameter::new("tone", String::new())).value, "");
    });

    let span = finished(&exporter, "call");
    let defaulted: Vec<_> = events_named(&span, "tc.parameter.defaulted")
        .into_iter()
        .map(|event| {
            let text = |name| attribute(event, name).unwrap().as_str().into_owned();
            (
                text(attributes::CONFIG_NAME),
                text(attributes::PARAMETER_NAME),
                text(attributes::PARAMETER_REASON),
            )
        })
        .collect();
    let owned = |config: &str, name: &str, reason: &str| {
        (config.to_owned(), name.to_owned(), reason.to_owned())
    };
    assert_eq!(
        defaulted,
        [
            owned(CONFIG, "max_tokens", "override_mismatch"),
            owned("unknown-agent", "tone", "not_in_bundle"),
        ]
    );
}

#[tokio::test]
async fn an_llm_call_span_is_stamped_with_what_the_call_was_served() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace_id()));

    for name in ["first", "second"] {
        in_span(&provider, name, || {
            scope.begin_call(CONFIG).unwrap().stamp_span();
        });
    }

    let second = finished(&exporter, "second");
    let stamp = |key| attribute(&second.attributes, key).cloned();
    assert_eq!(stamp(attributes::CONFIG_NAME), Some(Value::from(CONFIG)));
    assert_eq!(stamp(attributes::CONFIG_VERSION), Some(Value::from("v5")));
    assert_eq!(stamp(attributes::BUNDLE_SERIAL), Some(Value::I64(5)));
    assert_eq!(
        stamp(attributes::ROLLOUT_STAGE),
        Some(Value::from(ENVIRONMENT))
    );
    assert_eq!(stamp(attributes::LIMIT_STEP), Some(Value::I64(2)));
    assert_eq!(stamp(attributes::KILLED), Some(Value::Bool(false)));
    assert_eq!(stamp(attributes::BUNDLE_EXPIRED), Some(Value::Bool(false)));
    assert_eq!(stamp(attributes::SAFE_MODE), Some(Value::Bool(false)));
    assert_eq!(stamp(attributes::TICKET_REJECTED), None);
}

#[tokio::test]
async fn a_call_in_safe_mode_is_stamped_without_a_bundle() {
    let runtime = runtime_with(
        DeliveryOptions::new("http://127.0.0.1:9", SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
            .with_clock(now),
        RuntimeOptions::new(),
    )
    .await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace_id()));

    in_span(&provider, "call", || {
        let call = scope.begin_call(CONFIG).unwrap();
        call.stamp_span();
        call.read(&Parameter::new("tone", String::new()));
    });

    let span = finished(&exporter, "call");
    let stamp = |key| attribute(&span.attributes, key).cloned();
    assert_eq!(stamp(attributes::SAFE_MODE), Some(Value::Bool(true)));
    assert_eq!(stamp(attributes::LIMIT_STEP), Some(Value::I64(1)));
    for absent in [
        attributes::CONFIG_VERSION,
        attributes::BUNDLE_SERIAL,
        attributes::ROLLOUT_STAGE,
        attributes::BUNDLE_EXPIRED,
    ] {
        assert_eq!(stamp(absent), None, "{absent}");
    }
    // Safe mode is in the stamps and the status; a read records nothing more.
    assert!(span.events.is_empty());
}

static IS_LATE: AtomicBool = AtomicBool::new(false);

/// The stub's instant until a test turns it late: a day past every test bundle's expiry.
fn moving_clock() -> OffsetDateTime {
    if IS_LATE.load(Ordering::Acquire) {
        EXPIRES_AT + Duration::from_hours(24)
    } else {
        now()
    }
}

#[tokio::test]
async fn a_bundle_held_past_its_expiry_is_stamped_expired_and_still_served() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(
        DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
            .with_clock(moving_clock),
        RuntimeOptions::new(),
    )
    .await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(TraceIdentity::new(trace_id()));

    IS_LATE.store(true, Ordering::Release);
    let temperature = in_span(&provider, "late", || {
        let call = scope.begin_call(CONFIG).unwrap();
        call.stamp_span();
        call.read(&Parameter::new("temperature", 0.0)).value
    });

    assert_eq!(temperature, 1.5);
    let span = finished(&exporter, "late");
    assert_eq!(
        attribute(&span.attributes, attributes::BUNDLE_EXPIRED),
        Some(&Value::Bool(true))
    );
}

#[tokio::test]
async fn a_ticket_too_large_for_baggage_is_recorded_on_the_span() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let (provider, exporter) = spans();
    let scope = runtime.join_trace(
        TraceIdentity::new(trace_id()).with_ticket("t".repeat(MAX_BAGGAGE_TICKET_BYTES + 1)),
    );

    in_span(&provider, "handoff", || {
        scope.context_with_ticket(&Context::current());
    });
    in_span(&provider, "no-ticket", || {
        runtime
            .join_trace(TraceIdentity::new(
                TraceId::from_hex(&"3".repeat(32)).unwrap(),
            ))
            .context_with_ticket(&Context::current());
    });

    assert_eq!(
        attribute(
            &finished(&exporter, "handoff").attributes,
            attributes::TICKET_PROPAGATED
        ),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        attribute(
            &finished(&exporter, "no-ticket").attributes,
            attributes::TICKET_PROPAGATED
        ),
        None
    );
}

#[tokio::test]
async fn an_evaluation_result_is_a_log_record_tied_to_the_current_span() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let logs = InMemoryLogExporter::default();
    let logger_provider = SdkLoggerProvider::builder()
        .with_simple_exporter(logs.clone())
        .build();
    let runtime = runtime_with(
        delivery_options(&service),
        RuntimeOptions::new().with_evaluation_logger(logger_provider.logger("triplecloud")),
    )
    .await;
    let (provider, _spans) = spans();

    let span_context = in_span(&provider, "judged", || {
        runtime.record_evaluation(
            &EvaluationResult::new("helpfulness")
                .with_score(0.8)
                .with_label("pass")
                .with_explanation("answered the question"),
        );
        runtime.record_evaluation(&EvaluationResult::new("toxicity"));
        Context::current().span().span_context().clone()
    });

    let records = logs.get_emitted_logs().unwrap();
    assert_eq!(records.len(), 2);
    let full_record = &records[0].record;
    assert_eq!(full_record.event_name(), Some("gen_ai.evaluation.result"));
    let value = |record: &opentelemetry_sdk::logs::SdkLogRecord, key: &str| {
        record
            .attributes_iter()
            .find(|(name, _)| name.as_str() == key)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(
        value(full_record, attributes::EVALUATION_NAME),
        Some(AnyValue::from("helpfulness"))
    );
    assert_eq!(
        value(full_record, attributes::EVALUATION_SCORE_VALUE),
        Some(AnyValue::Double(0.8))
    );
    assert_eq!(
        value(full_record, attributes::EVALUATION_SCORE_LABEL),
        Some(AnyValue::from("pass"))
    );
    assert_eq!(
        value(full_record, attributes::EVALUATION_EXPLANATION),
        Some(AnyValue::from("answered the question"))
    );
    let trace_context = full_record.trace_context().unwrap();
    assert_eq!(trace_context.trace_id, span_context.trace_id());
    assert_eq!(trace_context.span_id, span_context.span_id());
    let bare_record = &records[1].record;
    assert_eq!(
        value(bare_record, attributes::EVALUATION_NAME),
        Some(AnyValue::from("toxicity"))
    );
    for absent in [
        attributes::EVALUATION_SCORE_VALUE,
        attributes::EVALUATION_SCORE_LABEL,
        attributes::EVALUATION_EXPLANATION,
    ] {
        assert_eq!(value(bare_record, absent), None, "{absent}");
    }
}

#[tokio::test]
async fn without_a_span_or_a_logger_the_decision_still_applies() {
    let signer = TestSigner::new("k1", 1);
    let service = serving(&signer, DOCUMENT).await;
    let runtime = runtime_with(delivery_options(&service), RuntimeOptions::new()).await;
    let scope = Arc::clone(&runtime.join_trace(TraceIdentity::new(trace_id())));

    let call = scope.begin_call(CONFIG).unwrap();
    call.stamp_span();
    runtime.record_evaluation(&EvaluationResult::new("helpfulness").with_score(1.0));

    assert_eq!(call.read(&Parameter::new("temperature", 0.0)).value, 1.5);
}
