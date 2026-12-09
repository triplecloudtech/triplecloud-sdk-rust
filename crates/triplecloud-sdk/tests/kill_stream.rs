//! The kill stream against a stub delivery service: which kills are applied, ignored or refused,
//! the frames that make the replica poll, and the connection's cursor, idle timeout and retries.

mod support;

use std::time::Duration;

use triplecloud_sdk::{
    delivery::{BundleDelivery, BundleOrigin, DeliveryOptions, KillSeverity, KillStep, Refusal},
    wire,
};

use self::support::{
    ENVIRONMENT, PollScript, SDK_KEY, StateDir, StubDelivery, TestSigner, WORKSPACE_ID, full,
    key_list_body, kill_event, now, payload,
};

const DOCUMENT: &str = r#"{"parameters":{"temperature":0.2}}"#;
const IDLE_TIMEOUT: Duration = Duration::from_millis(400);
const RECONNECT_DELAY: Duration = Duration::from_millis(20);

fn options(service: &StubDelivery) -> DeliveryOptions {
    DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
        .with_clock(now)
        .with_kill_stream_timing(IDLE_TIMEOUT, RECONNECT_DELAY)
}

/// A service whose first poll brings bundle `serial`, and a replica started against it.
async fn started_at(signer: &TestSigner, serial: u64) -> (StubDelivery, BundleDelivery) {
    let service = StubDelivery::start(key_list_body(&[signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(serial, DOCUMENT)),
        &format!("e{serial}"),
    ))]);
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();
    (service, delivery)
}

/// Wait until the replica's last kill step is `step`.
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

/// Wait until the service has received `count` polls.
async fn polls_reach(service: &StubDelivery, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while service.poll_requests().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the service received {count} polls"));
}

#[tokio::test]
async fn a_kill_above_the_cursor_swaps_the_bundle_and_is_recorded() {
    let signer = TestSigner::new("k1", 1);
    let dir = StateDir::new();
    let service = StubDelivery::start(key_list_body(&[&signer])).await;
    service.script([PollScript::Answer(full(
        signer.sign(payload(5, DOCUMENT)),
        "e5",
    ))]);
    let delivery = BundleDelivery::start(options(&service).with_state_dir(dir.path()))
        .await
        .unwrap();
    assert_eq!(delivery.last_critical_kill(), None);

    let stream = delivery.spawn_kill_stream();
    let connection = service.next_kill_connection().await;
    assert_eq!(connection.last_event_id.as_deref(), Some("5"));
    connection.send(kill_event(
        6,
        wire::KillSeverity::Critical,
        signer.sign(payload(6, r"{}")),
    ));
    last_kill_is(
        &delivery,
        &KillStep::Applied {
            serial: 6,
            has_swapped: true,
        },
    )
    .await;

    let held = delivery.held().unwrap();
    assert_eq!(held.serial(), 6);
    assert_eq!(held.origin(), BundleOrigin::Kill);
    assert_eq!(delivery.last_critical_kill(), Some(6));
    let status = delivery.status();
    assert_eq!(status.kill_cursor(), Some(6));
    assert!(status.is_kill_stream_open());
    let kills = delivery.applied_kills();
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0].serial, 6);
    assert_eq!(kills[0].severity, KillSeverity::Critical);
    assert_eq!(kills[0].target.pointer, "/parameters/temperature");
    assert!(kills[0].has_swapped);
    assert_eq!(kills[0].applied_at, now());

    // The swap cleared the ETag, so the next poll asks for the whole bundle.
    delivery.poll().await;
    assert_eq!(service.poll_requests().last().unwrap().etag, "");

    // The swap reached the state directory: a restart with the service down holds the kill's
    // bundle.
    stream.abort();
    service.stop();
    let restarted = BundleDelivery::start(
        DeliveryOptions::new("http://127.0.0.1:9", SDK_KEY, WORKSPACE_ID, ENVIRONMENT)
            .with_clock(now)
            .with_state_dir(dir.path()),
    )
    .await
    .unwrap();
    assert_eq!(restarted.held().unwrap().serial(), 6);
}

#[tokio::test]
async fn kills_sharing_a_bundle_are_each_applied_even_after_a_poll_brings_it() {
    let signer = TestSigner::new("k1", 1);
    let (service, delivery) = started_at(&signer, 5).await;
    let latest = signer.sign(payload(7, r"{}"));
    let _stream = delivery.spawn_kill_stream();
    let connection = service.next_kill_connection().await;

    connection.send(kill_event(
        6,
        wire::KillSeverity::BestEffort,
        latest.clone(),
    ));
    last_kill_is(
        &delivery,
        &KillStep::Applied {
            serial: 6,
            has_swapped: true,
        },
    )
    .await;
    assert_eq!(delivery.held().unwrap().serial(), 7);
    assert_eq!(delivery.last_critical_kill(), None);

    // The poll brings the held serial back: a re-sign, which leaves the cursor at the kill.
    service.script([PollScript::Answer(full(latest.clone(), "e7"))]);
    delivery.poll().await;
    assert_eq!(delivery.status().kill_cursor(), Some(6));

    connection.send(kill_event(7, wire::KillSeverity::Unspecified, latest));
    last_kill_is(
        &delivery,
        &KillStep::Applied {
            serial: 7,
            has_swapped: false,
        },
    )
    .await;
    let kills = delivery.applied_kills();
    assert_eq!(
        kills
            .iter()
            .map(|kill| (kill.serial, kill.severity))
            .collect::<Vec<_>>(),
        [(6, KillSeverity::BestEffort), (7, KillSeverity::Critical)]
    );
    assert_eq!(delivery.last_critical_kill(), Some(7));
    assert_eq!(delivery.held().unwrap().origin(), BundleOrigin::Poll);
}

#[tokio::test]
async fn a_kill_at_or_below_the_cursor_is_ignored_without_a_poll() {
    let signer = TestSigner::new("k1", 1);
    let (service, delivery) = started_at(&signer, 5).await;
    let _stream = delivery.spawn_kill_stream();
    let connection = service.next_kill_connection().await;

    connection.send(kill_event(
        5,
        wire::KillSeverity::Critical,
        signer.sign(payload(9, r"{}")),
    ));
    last_kill_is(
        &delivery,
        &KillStep::Ignored {
            serial: 5,
            cursor: 5,
        },
    )
    .await;

    assert_eq!(delivery.held().unwrap().serial(), 5);
    assert!(delivery.applied_kills().is_empty());
    assert_eq!(service.poll_requests().len(), 1);
}

#[tokio::test]
async fn a_refused_kill_records_nothing_and_polls() {
    let signer = TestSigner::new("k1", 1);
    let stranger = TestSigner::new("k9", 9);
    let (service, delivery) = started_at(&signer, 5).await;
    let _stream = delivery.spawn_kill_stream();
    let connection = service.next_kill_connection().await;

    connection.send(kill_event(
        7,
        wire::KillSeverity::Critical,
        signer.sign(payload(6, r"{}")),
    ));
    last_kill_is(
        &delivery,
        &KillStep::Refused {
            serial: 7,
            refusal: Refusal::BundleOlderThanKill,
        },
    )
    .await;
    polls_reach(&service, 2).await;

    connection.send(kill_event(
        8,
        wire::KillSeverity::Critical,
        stranger.sign(payload(8, r"{}")),
    ));
    last_kill_is(
        &delivery,
        &KillStep::Refused {
            serial: 8,
            refusal: Refusal::Verification(
                triplecloud_sdk::verification::BundleVerificationError::UnknownKey,
            ),
        },
    )
    .await;
    polls_reach(&service, 3).await;

    assert_eq!(delivery.held().unwrap().serial(), 5);
    assert!(delivery.applied_kills().is_empty());
    assert_eq!(delivery.status().kill_cursor(), Some(5));
}

#[tokio::test]
async fn resync_and_unreadable_frames_poll_and_heartbeats_do_not() {
    let signer = TestSigner::new("k1", 1);
    let (service, delivery) = started_at(&signer, 5).await;
    let _stream = delivery.spawn_kill_stream();
    let connection = service.next_kill_connection().await;

    connection.send(": heartbeat\n\n");
    connection.send("event: resync\ndata:\n\n");
    last_kill_is(&delivery, &KillStep::Resync).await;
    polls_reach(&service, 2).await;

    connection.send("event: something-new\ndata: 1\n\n");
    last_kill_is(&delivery, &KillStep::Unreadable).await;
    polls_reach(&service, 3).await;

    // Resync first, so the unreadable kill below is a new last step.
    connection.send("event: resync\n\n");
    last_kill_is(&delivery, &KillStep::Resync).await;
    polls_reach(&service, 4).await;
    connection.send("id: 6\nevent: kill\ndata: not base64!\n\n");
    last_kill_is(&delivery, &KillStep::Unreadable).await;
    polls_reach(&service, 5).await;

    connection.send("event: resync\n\n");
    last_kill_is(&delivery, &KillStep::Resync).await;
    polls_reach(&service, 6).await;
    connection.send(format!(
        "id: x6\n{}",
        kill_event(
            6,
            wire::KillSeverity::Critical,
            signer.sign(payload(6, r"{}"))
        )
        .split_once('\n')
        .unwrap()
        .1
    ));
    last_kill_is(&delivery, &KillStep::Unreadable).await;
    polls_reach(&service, 7).await;
    assert!(delivery.applied_kills().is_empty());
}

#[tokio::test]
async fn a_silent_or_closed_connection_is_replaced_from_the_cursor_as_it_is_then() {
    let signer = TestSigner::new("k1", 1);
    let (service, delivery) = started_at(&signer, 5).await;
    let _stream = delivery.spawn_kill_stream();

    let first = service.next_kill_connection().await;
    assert_eq!(first.last_event_id.as_deref(), Some("5"));
    first.send(kill_event(
        6,
        wire::KillSeverity::BestEffort,
        signer.sign(payload(6, r"{}")),
    ));
    last_kill_is(
        &delivery,
        &KillStep::Applied {
            serial: 6,
            has_swapped: true,
        },
    )
    .await;

    // The first connection stays open but sends nothing: the replica drops it.
    let second = service.next_kill_connection().await;
    assert_eq!(second.last_event_id.as_deref(), Some("6"));
    drop(first);

    // Heartbeats keep a connection: nothing new opens while they come.
    for _ in 0..4 {
        tokio::time::sleep(IDLE_TIMEOUT / 2).await;
        second.send(": heartbeat\n\n");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), service.next_kill_connection())
            .await
            .is_err()
    );

    second.close();
    let third = service.next_kill_connection().await;
    assert_eq!(third.last_event_id.as_deref(), Some("6"));
}

#[tokio::test]
async fn a_refused_connection_is_retried_until_the_stream_opens() {
    let signer = TestSigner::new("k1", 1);
    let (service, delivery) = started_at(&signer, 5).await;
    service.refuse_kills(true);
    let _stream = delivery.spawn_kill_stream();

    tokio::time::sleep(RECONNECT_DELAY * 4).await;
    assert!(!delivery.status().is_kill_stream_open());

    service.refuse_kills(false);
    let _connection = service.next_kill_connection().await;
    let mut status = delivery.subscribe_status();
    tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(triplecloud_sdk::delivery::DeliveryStatus::is_kill_stream_open),
    )
    .await
    .unwrap()
    .unwrap();
}
