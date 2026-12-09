//! Trace scopes against a stub delivery service: one snapshot per trace, the critical kill that
//! breaks it, the call sequence, safe mode, and sessions that keep their arms across turns,
//! replicas and sub-agents through the session ticket.

// Every temperature compared is a JSON literal read back unchanged, so equality is exact.
#![allow(clippy::float_cmp)]

mod support;

use std::{sync::Arc, time::Duration};

use opentelemetry::{
    Context, KeyValue,
    baggage::{Baggage, BaggageExt},
};
use triplecloud_sdk::{
    delivery::{BundleDelivery, DeliveryOptions, KillStep},
    parameters::{DefaultReason, Parameter, ValueSource},
    runtime::{Runtime, RuntimeOptions},
    trace::{
        MAX_BAGGAGE_TICKET_BYTES, TICKET_BAGGAGE_KEY, TicketPropagation, TraceId, TraceIdentity,
        TraceScope,
    },
    wire,
};

use self::support::{
    ENVIRONMENT, PollScript, SDK_KEY, StubDelivery, TestSigner, WORKSPACE_ID, full, key_list_body,
    kill_event, now, payload,
};

const CONFIG: &str = "support-agent";
const TICKET_KEY: [u8; 32] = [7; 32];
const OTHER_TICKET_KEY: [u8; 32] = [8; 32];

fn temperature() -> Parameter<f64> {
    Parameter::new("temperature", 0.0).call_scoped()
}

fn tone_parameter() -> Parameter<String> {
    Parameter::new("tone", "default".to_owned())
}

fn document_with_temperature(temperature: f64) -> String {
    format!(r#"{{"parameters": {{"temperature": {temperature}}}, "studies": []}}"#)
}

/// A session study on `tone`: arm `short` owns slots `[0, short_end)`. With the stub's workspace
/// and salt `tone-v1`, `session-1` lands in slot 5677 and `session-4` in slot 1936 (computed by
/// an independent Python `hashlib` script).
fn document_with_tone_arm(short_end: u32) -> String {
    format!(
        r#"{{"parameters": {{"tone": "long"}}, "studies": [{{
            "name": "tone", "unit": "session", "layer": "writer", "salt": "tone-v1",
            "fallback": {{"exclude": true}},
            "arms": [{{"name": "short", "slots": [0, {short_end}], "parameters": {{"tone": "short"}}}}]
        }}]}}"#
    )
}

fn trace(seed: u8) -> TraceId {
    TraceId::from_bytes([seed; 16]).unwrap()
}

fn delivery_options(service: &StubDelivery) -> DeliveryOptions {
    DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
        .with_clock(now)
        .with_kill_stream_timing(Duration::from_secs(5), Duration::from_millis(20))
}

/// A service whose first poll brings bundle `serial` of `document`, and a runtime started
/// against it with `ticket_key`.
async fn runtime_at(
    signer: &TestSigner,
    serial: u64,
    document: &str,
    ticket_key: &[u8],
) -> (StubDelivery, Runtime) {
    let service = StubDelivery::start(key_list_body(&[signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(serial, document)),
        &format!("e{serial}"),
    ))]);
    let delivery = BundleDelivery::start(delivery_options(&service))
        .await
        .unwrap();
    let runtime = Runtime::new(
        delivery,
        RuntimeOptions::new().with_ticket_key(ticket_key).unwrap(),
    )
    .unwrap();
    (service, runtime)
}

/// Make the runtime's next poll bring bundle `serial` of `document`.
async fn poll_in(
    service: &StubDelivery,
    runtime: &Runtime,
    signer: &TestSigner,
    serial: u64,
    document: &str,
) {
    service.script([PollScript::Answer(full(
        signer.sign(payload(serial, document)),
        &format!("e{serial}"),
    ))]);
    runtime.delivery().poll().await;
    assert_eq!(runtime.delivery().held().unwrap().serial(), serial);
}

/// The temperature the scope's next call is served, which must come from the bundle.
fn temperature_of(scope: &TraceScope) -> f64 {
    let read = scope
        .begin_call(&[CONFIG])
        .unwrap()
        .read(CONFIG, &temperature());
    assert_eq!(read.source, ValueSource::Override);
    read.value
}

#[tokio::test]
async fn a_new_bundle_reaches_new_traces_only() {
    let signer = TestSigner::new("k1", 1);
    let (service, runtime) =
        runtime_at(&signer, 5, &document_with_temperature(0.5), &TICKET_KEY).await;
    let in_flight = runtime.join_trace(TraceIdentity::new(trace(1)));
    assert_eq!(temperature_of(&in_flight), 0.5);

    poll_in(
        &service,
        &runtime,
        &signer,
        6,
        &document_with_temperature(0.9),
    )
    .await;

    assert_eq!(temperature_of(&in_flight), 0.5);
    assert_eq!(in_flight.serial(), Some(5));
    assert!(!in_flight.is_killed());
    let fresh = runtime.join_trace(TraceIdentity::new(trace(2)));
    assert_eq!(temperature_of(&fresh), 0.9);
    assert_eq!(fresh.serial(), Some(6));
}

/// Wait until the delivery's last kill step is `step`.
async fn last_kill_is(delivery: &BundleDelivery, step: &KillStep) {
    let mut status = delivery.subscribe_status();
    tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(|status| status.last_kill() == Some(step)),
    )
    .await
    .unwrap_or_else(|_| panic!("the last kill step became {step:?}"))
    .unwrap();
}

#[tokio::test]
async fn a_best_effort_kill_reaches_new_traces_and_a_critical_one_every_trace_in_flight() {
    let signer = TestSigner::new("k1", 1);
    let (service, runtime) =
        runtime_at(&signer, 5, &document_with_temperature(0.5), &TICKET_KEY).await;
    let stream = runtime.delivery().spawn_kill_stream();
    let connection = service.next_kill_connection().await;
    let in_flight = runtime.join_trace(TraceIdentity::new(trace(1)));
    assert_eq!(temperature_of(&in_flight), 0.5);

    connection.send(kill_event(
        6,
        wire::KillSeverity::BestEffort,
        signer.sign(payload(6, &document_with_temperature(0.6))),
    ));
    last_kill_is(
        runtime.delivery(),
        &KillStep::Applied {
            serial: 6,
            has_swapped: true,
        },
    )
    .await;

    assert_eq!(temperature_of(&in_flight), 0.5);
    assert!(!in_flight.is_killed());
    let after_best_effort = runtime.join_trace(TraceIdentity::new(trace(2)));
    assert_eq!(temperature_of(&after_best_effort), 0.6);

    connection.send(kill_event(
        7,
        wire::KillSeverity::Critical,
        signer.sign(payload(7, &document_with_temperature(0.0))),
    ));
    last_kill_is(
        runtime.delivery(),
        &KillStep::Applied {
            serial: 7,
            has_swapped: true,
        },
    )
    .await;

    // Both traces in flight take the kill's bundle at their next call, and stay killed.
    for scope in [&in_flight, &after_best_effort] {
        let call = scope.begin_call(&[CONFIG]).unwrap();
        assert_eq!(call.read(CONFIG, &temperature()).value, 0.0);
        assert!(call.is_killed());
        assert_eq!(call.bundle().unwrap().serial(), 7);
        assert!(scope.begin_call(&[CONFIG]).unwrap().is_killed());
    }
    // A trace opened after the kill has seen it: it is not killed.
    let after_critical = runtime.join_trace(TraceIdentity::new(trace(3)));
    assert!(!after_critical.begin_call(&[CONFIG]).unwrap().is_killed());
    stream.abort();
}

#[tokio::test]
async fn calls_of_a_trace_are_numbered_from_zero_across_everyone_who_joins_it() {
    let signer = TestSigner::new("k1", 1);
    let (_service, runtime) =
        runtime_at(&signer, 5, &document_with_temperature(0.5), &TICKET_KEY).await;

    let agent = runtime.join_trace(TraceIdentity::new(trace(1)));
    let tool = runtime.join_trace(TraceIdentity::new(trace(1)).with_session_id("ignored"));
    let other = runtime.join_trace(TraceIdentity::new(trace(2)));

    assert!(Arc::ptr_eq(&agent, &tool));
    assert_eq!(runtime.open_trace_count(), 2);
    let sequences: Vec<_> = [&agent, &tool, &agent, &other]
        .iter()
        .map(|scope| scope.begin_call(&[CONFIG]).unwrap().call_sequence())
        .collect();
    assert_eq!(sequences, [0, 1, 2, 0]);

    drop((agent, tool));
    assert_eq!(runtime.open_trace_count(), 1);
    let reopened = runtime.join_trace(TraceIdentity::new(trace(1)));
    assert_eq!(reopened.begin_call(&[CONFIG]).unwrap().call_sequence(), 0);
}

#[tokio::test]
async fn a_runtime_that_never_held_a_bundle_serves_code_defaults() {
    let delivery = BundleDelivery::start(
        DeliveryOptions::new("http://127.0.0.1:9", SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
            .with_clock(now),
    )
    .await
    .unwrap();
    let runtime = Runtime::new(delivery, RuntimeOptions::new()).unwrap();
    let scope = runtime.join_trace(TraceIdentity::new(trace(1)).with_session_id("session-1"));

    let call = scope.begin_call(&[CONFIG]).unwrap();

    assert!(call.is_safe_mode());
    assert_eq!(call.call_sequence(), 0);
    let read = call.read(CONFIG, &temperature());
    assert_eq!(read.value, 0.0);
    assert_eq!(read.source, ValueSource::Default(DefaultReason::NoDecision));
    assert_eq!(scope.ticket(), None);
    assert_eq!(scope.serial(), None);
}

/// One turn of `session_id`: a new trace starting from `ticket`; the tone it is served and the
/// ticket it leaves.
fn turn(
    runtime: &Runtime,
    trace_seed: u8,
    session_id: &str,
    ticket: Option<String>,
) -> (String, Option<String>) {
    let mut identity = TraceIdentity::new(trace(trace_seed)).with_session_id(session_id);
    if let Some(ticket) = ticket {
        identity = identity.with_ticket(ticket);
    }
    let scope = runtime.join_trace(identity);
    let tone = scope
        .begin_call(&[CONFIG])
        .unwrap()
        .read(CONFIG, &tone_parameter())
        .value;
    (tone, scope.ticket())
}

#[tokio::test]
async fn two_replicas_with_one_ticket_key_keep_a_session_on_its_arm_through_a_ramp() {
    let signer = TestSigner::new("k1", 1);
    let (first_service, first) =
        runtime_at(&signer, 5, &document_with_tone_arm(5000), &TICKET_KEY).await;
    let (second_service, second) =
        runtime_at(&signer, 5, &document_with_tone_arm(5000), &TICKET_KEY).await;

    // At 50%, session-1 (slot 5677) is in no arm and session-4 (slot 1936) is in `short`.
    let (tone_1, ticket_1) = turn(&first, 1, "session-1", None);
    let (tone_4, ticket_4) = turn(&first, 2, "session-4", None);
    assert_eq!((tone_1.as_str(), tone_4.as_str()), ("long", "short"));
    assert!(ticket_1.is_some() && ticket_4.is_some());

    // The ramp to 100% reaches both replicas.
    poll_in(
        &first_service,
        &first,
        &signer,
        6,
        &document_with_tone_arm(10_000),
    )
    .await;
    poll_in(
        &second_service,
        &second,
        &signer,
        6,
        &document_with_tone_arm(10_000),
    )
    .await;

    // Turns alternate between the replicas, each starting from the ticket the last one left.
    let (tone, ticket_1) = turn(&second, 3, "session-1", ticket_1);
    assert_eq!(tone, "long");
    let (tone, ticket_1) = turn(&first, 4, "session-1", ticket_1);
    assert_eq!(tone, "long");
    let (tone, _) = turn(&second, 5, "session-4", ticket_4);
    assert_eq!(tone, "short");

    // Without the ticket, the ramped bundle puts session-1 in `short`: the ticket did the work.
    let (tone, _) = turn(&second, 6, "session-1", None);
    assert_eq!(tone, "short");

    // A sub-agent on another replica, in a trace of its own, reads the ticket from Baggage.
    let parent = first.join_trace(
        TraceIdentity::new(trace(7))
            .with_session_id("session-1")
            .with_ticket(ticket_1.unwrap()),
    );
    let (outgoing, propagation) = parent.context_with_ticket(&Context::new());
    assert_eq!(propagation, TicketPropagation::Propagated);
    let sub_agent = second.join_trace(
        TraceIdentity::new(trace(8))
            .with_session_id("session-1")
            .with_ticket_from_baggage(&outgoing),
    );
    let call = sub_agent.begin_call(&[CONFIG]).unwrap();
    assert_eq!(call.read(CONFIG, &tone_parameter()).value, "long");
    assert!(!call.is_ticket_rejected());
}

#[tokio::test]
async fn a_ticket_signed_with_another_key_is_rejected_and_the_session_evaluated_afresh() {
    let signer = TestSigner::new("k1", 1);
    let (_first_service, first) =
        runtime_at(&signer, 5, &document_with_tone_arm(5000), &TICKET_KEY).await;
    let (_other_service, other) = runtime_at(
        &signer,
        5,
        &document_with_tone_arm(10_000),
        &OTHER_TICKET_KEY,
    )
    .await;
    let (_, ticket) = turn(&first, 1, "session-1", None);

    let scope = other.join_trace(
        TraceIdentity::new(trace(2))
            .with_session_id("session-1")
            .with_ticket(ticket.clone().unwrap()),
    );
    let call = scope.begin_call(&[CONFIG]).unwrap();

    assert!(call.is_ticket_rejected());
    assert_eq!(call.read(CONFIG, &tone_parameter()).value, "short");
    assert_ne!(scope.ticket(), ticket);
}

#[tokio::test]
async fn a_ticket_travels_in_baggage_beside_the_callers_entries_unless_it_does_not_fit() {
    let signer = TestSigner::new("k1", 1);
    let (_service, runtime) =
        runtime_at(&signer, 5, &document_with_tone_arm(5000), &TICKET_KEY).await;
    let incoming = Context::new().with_baggage([KeyValue::new("tenant", "acme")]);

    let without_ticket = runtime.join_trace(TraceIdentity::new(trace(1)));
    let (context, propagation) = without_ticket.context_with_ticket(&incoming);
    assert_eq!(propagation, TicketPropagation::NoTicket);
    assert_eq!(context.baggage().get(TICKET_BAGGAGE_KEY), None);

    let (_, ticket) = turn(&runtime, 2, "session-1", None);
    let ticket = ticket.unwrap();
    let with_ticket = runtime.join_trace(TraceIdentity::new(trace(3)).with_ticket(ticket.clone()));
    let (context, propagation) = with_ticket.context_with_ticket(&incoming);
    assert_eq!(propagation, TicketPropagation::Propagated);
    assert_eq!(
        context.baggage().get(TICKET_BAGGAGE_KEY).unwrap().as_str(),
        ticket
    );
    assert_eq!(context.baggage().get("tenant").unwrap().as_str(), "acme");

    // An explicit ticket wins over the one in Baggage.
    let identity = TraceIdentity::new(trace(4))
        .with_ticket("explicit")
        .with_ticket_from_baggage(&context);
    assert_eq!(identity.ticket(), Some("explicit"));

    // The bound: a ticket one byte past it, and one at it.
    for (length, expected) in [
        (MAX_BAGGAGE_TICKET_BYTES + 1, TicketPropagation::TooLarge),
        (MAX_BAGGAGE_TICKET_BYTES, TicketPropagation::Propagated),
    ] {
        let scope =
            runtime.join_trace(TraceIdentity::new(trace(5)).with_ticket("t".repeat(length)));
        assert_eq!(scope.context_with_ticket(&incoming).1, expected, "{length}");
    }

    // Baggage already near W3C's total limit has no room for the ticket.
    let crowded: Baggage = (0..8)
        .map(|index| KeyValue::new(format!("entry{index}"), "x".repeat(1000)))
        .collect();
    let crowded = Context::new().with_baggage(crowded);
    let (context, propagation) = with_ticket.context_with_ticket(&crowded);
    assert_eq!(propagation, TicketPropagation::TooLarge);
    assert_eq!(context.baggage().get(TICKET_BAGGAGE_KEY), None);
    assert_eq!(context.baggage().len(), 8);
}
