//! Delivery against a stub delivery service: every poll outcome, the signing keys, and the state
//! directory that lets a replica start while the service is down.

mod support;

use axum::http::StatusCode;
use time::macros::datetime;
use triplecloud_sdk::{
    delivery::{
        BUNDLE_FILE, BundleDelivery, BundleOrigin, DeliveryForm, DeliveryOptions, PollStep,
        Refusal, SIGNING_KEYS_FILE,
    },
    verification::BundleVerificationError,
    wire::{BundleDelta, PayloadEdit, PayloadInsert, payload_edit},
};

use self::support::{
    ENVIRONMENT, PollScript, SDK_KEY, StateDir, StubDelivery, TestSigner, WORKSPACE_ID, delta,
    full, key_list_body, no_bundle, not_modified, now, payload, payload_of, sdk_too_old,
};

const DOCUMENT: &str = r#"{"parameters":{"temperature":0.2}}"#;

fn options(service: &StubDelivery) -> DeliveryOptions {
    DeliveryOptions::new(service.base_url(), SDK_KEY, WORKSPACE_ID, ENVIRONMENT).with_clock(now)
}

fn insert_all(base_serial: u64, target: &triplecloud_sdk::wire::SignedBundle) -> BundleDelta {
    BundleDelta {
        base_serial,
        edits: vec![PayloadEdit {
            edit: Some(payload_edit::Edit::Insert(PayloadInsert {
                bytes: target.payload.clone(),
            })),
        }],
        key_id: target.key_id.clone(),
        signed_at: target.signed_at,
        expires_at: target.expires_at,
        signature: target.signature.clone(),
    }
}

async fn service_with(signer: &TestSigner, scripts: Vec<PollScript>) -> StubDelivery {
    let service = StubDelivery::start(key_list_body(&[signer])).await;
    service.script(scripts);
    service
}

#[tokio::test]
async fn start_holds_a_full_bundle_and_polls_with_its_etag_after() {
    let signer = TestSigner::new("k1", 1);
    let service = service_with(
        &signer,
        vec![PollScript::Answer(full(
            signer.sign(payload(5, DOCUMENT)),
            "e5",
        ))],
    )
    .await;

    let delivery = BundleDelivery::start(options(&service)).await.unwrap();
    let held = delivery.held().unwrap();
    assert_eq!(held.serial(), 5);
    assert_eq!(held.origin(), BundleOrigin::Poll);
    assert_eq!(
        delivery.status().last_poll(),
        Some(&PollStep::Applied {
            serial: 5,
            delivery: DeliveryForm::Full
        })
    );

    assert_eq!(delivery.poll().await, PollStep::NotModified);
    let requests = service.poll_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].etag, "");
    assert_eq!(requests[1].etag, "e5");
    assert_eq!(requests[1].environment, ENVIRONMENT);
    assert_eq!(
        requests[1].sdk_feature_level,
        triplecloud_evaluator::IMPLEMENTED_FEATURE_LEVEL
    );
}

#[tokio::test]
async fn a_delta_from_the_held_serial_is_applied() {
    let signer = TestSigner::new("k1", 1);
    let next = signer.sign(payload(6, r#"{"parameters":{"temperature":0.9}}"#));
    let service = service_with(
        &signer,
        vec![
            PollScript::Answer(full(signer.sign(payload(5, DOCUMENT)), "e5")),
            PollScript::Answer(delta(insert_all(5, &next), "e6")),
        ],
    )
    .await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    let step = delivery.poll().await;

    assert_eq!(
        step,
        PollStep::Applied {
            serial: 6,
            delivery: DeliveryForm::Delta
        }
    );
    assert_eq!(delivery.held().unwrap().bundle().envelope(), &next);
}

#[tokio::test]
async fn a_delta_from_another_base_is_discarded_and_the_whole_bundle_polled_again() {
    let signer = TestSigner::new("k1", 1);
    let next = signer.sign(payload(7, DOCUMENT));
    let service = service_with(
        &signer,
        vec![
            PollScript::Answer(full(signer.sign(payload(5, DOCUMENT)), "e5")),
            PollScript::Answer(delta(insert_all(4, &next), "e7")),
            PollScript::Answer(full(next.clone(), "e7")),
        ],
    )
    .await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    let step = delivery.poll().await;

    assert_eq!(
        step,
        PollStep::Applied {
            serial: 7,
            delivery: DeliveryForm::Full
        }
    );
    let requests = service.poll_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2].etag, "",
        "the retry after a discarded delta asks for the whole bundle"
    );
}

#[tokio::test]
async fn not_modified_no_bundle_and_sdk_too_old_keep_the_held_bundle() {
    let signer = TestSigner::new("k1", 1);
    let service = service_with(
        &signer,
        vec![
            PollScript::Answer(full(signer.sign(payload(5, DOCUMENT)), "e5")),
            PollScript::Answer(not_modified()),
            PollScript::Answer(no_bundle()),
            PollScript::Answer(sdk_too_old(2)),
        ],
    )
    .await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    assert_eq!(delivery.poll().await, PollStep::NotModified);
    assert_eq!(delivery.poll().await, PollStep::NoBundle);
    assert_eq!(
        delivery.poll().await,
        PollStep::SdkTooOld { required_level: 2 }
    );
    assert_eq!(delivery.held().unwrap().serial(), 5);
}

#[tokio::test]
async fn an_older_bundle_is_stale_and_changes_nothing() {
    let signer = TestSigner::new("k1", 1);
    let service = service_with(
        &signer,
        vec![
            PollScript::Answer(full(signer.sign(payload(5, DOCUMENT)), "e5")),
            PollScript::Answer(full(signer.sign(payload(4, DOCUMENT)), "e4")),
        ],
    )
    .await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    assert_eq!(
        delivery.poll().await,
        PollStep::Stale {
            held: 5,
            offered: 4
        }
    );
    assert_eq!(delivery.held().unwrap().serial(), 5);
}

#[tokio::test]
async fn bundles_that_fail_acceptance_are_refused() {
    let signer = TestSigner::new("k1", 1);
    let mut tampered = signer.sign(payload(6, DOCUMENT));
    tampered.signature[0] ^= 1;
    let service = service_with(
        &signer,
        vec![
            PollScript::Answer(full(
                signer.sign(payload_of(5, "staging", 0, DOCUMENT)),
                "e5",
            )),
            PollScript::Answer(full(tampered, "e6")),
            PollScript::Answer(full(
                signer.sign(payload_of(7, ENVIRONMENT, 2, DOCUMENT)),
                "e7",
            )),
            PollScript::Answer(full(signer.sign_until(payload(8, DOCUMENT), now()), "e8")),
        ],
    )
    .await;

    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    assert_eq!(
        delivery.status().last_poll(),
        Some(&PollStep::Refused(Refusal::OtherEnvironment))
    );
    assert_eq!(
        delivery.poll().await,
        PollStep::Refused(Refusal::Verification(
            BundleVerificationError::InvalidSignature
        ))
    );
    assert_eq!(
        delivery.poll().await,
        PollStep::Refused(Refusal::Verification(BundleVerificationError::SdkTooOld {
            required_level: 2
        }))
    );
    assert_eq!(
        delivery.poll().await,
        PollStep::Refused(Refusal::Verification(BundleVerificationError::Expired))
    );
    assert!(delivery.held().is_none());
    assert!(delivery.status().is_safe_mode());
}

#[tokio::test]
async fn a_bundle_signed_by_an_unknown_key_fetches_the_keys_again() {
    let old = TestSigner::new("k1", 1);
    let new = TestSigner::new("k2", 2);
    let service = service_with(&old, Vec::new()).await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();
    assert_eq!(service.key_requests(), 1);
    service.set_keys(key_list_body(&[&old, &new]));
    service.script([PollScript::Answer(full(
        new.sign(payload(5, DOCUMENT)),
        "e5",
    ))]);

    let step = delivery.poll().await;

    assert_eq!(
        step,
        PollStep::Applied {
            serial: 5,
            delivery: DeliveryForm::Full
        }
    );
    assert_eq!(service.key_requests(), 2);
}

#[tokio::test]
async fn a_rejected_or_failing_poll_is_recorded_and_keeps_the_bundle() {
    let signer = TestSigner::new("k1", 1);
    let service = service_with(
        &signer,
        vec![
            PollScript::Answer(full(signer.sign(payload(5, DOCUMENT)), "e5")),
            PollScript::Status(StatusCode::UNAUTHORIZED),
            PollScript::Status(StatusCode::BAD_GATEWAY),
        ],
    )
    .await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    assert_eq!(delivery.poll().await, PollStep::Rejected(401));
    assert_eq!(delivery.poll().await, PollStep::Unreachable);
    assert_eq!(delivery.held().unwrap().serial(), 5);
}

#[tokio::test]
async fn a_cold_start_without_a_service_is_safe_mode() {
    let service = StubDelivery::start(Vec::new()).await;
    let options = options(&service);
    service.stop();

    let delivery = BundleDelivery::start(options).await.unwrap();

    let status = delivery.status();
    assert!(status.is_safe_mode());
    assert_eq!(status.last_poll(), Some(&PollStep::Unreachable));
    assert!(delivery.held().is_none());
}

#[tokio::test]
async fn a_warm_state_directory_serves_while_the_service_is_down() {
    let signer = TestSigner::new("k1", 1);
    let dir = StateDir::new();
    let service = service_with(
        &signer,
        vec![PollScript::Answer(full(
            signer.sign(payload(5, DOCUMENT)),
            "e5",
        ))],
    )
    .await;
    let first = BundleDelivery::start(options(&service).with_state_dir(dir.path()))
        .await
        .unwrap();
    assert_eq!(first.held().unwrap().serial(), 5);
    assert!(dir.path().join(BUNDLE_FILE).exists());
    assert!(dir.path().join(SIGNING_KEYS_FILE).exists());
    let options = options(&service).with_state_dir(dir.path());
    service.stop();

    let restarted = BundleDelivery::start(options).await.unwrap();

    let held = restarted.held().unwrap();
    assert_eq!(held.serial(), 5);
    assert_eq!(held.origin(), BundleOrigin::Disk);
    assert_eq!(restarted.status().last_poll(), Some(&PollStep::Unreachable));
}

#[tokio::test]
async fn a_state_directory_with_one_file_is_refused() {
    let dir = StateDir::new();
    std::fs::write(dir.path().join(BUNDLE_FILE), b"").unwrap();
    let service = StubDelivery::start(Vec::new()).await;

    let delivery = BundleDelivery::start(options(&service).with_state_dir(dir.path()))
        .await
        .unwrap();

    assert_eq!(
        delivery.status().disk_refusal(),
        Some(&Refusal::IncompleteDisk)
    );
    assert!(delivery.status().is_safe_mode());
}

#[tokio::test]
async fn a_held_bundle_past_its_expiry_is_still_served_and_reported_expired() {
    let signer = TestSigner::new("k1", 1);
    let expires_at = datetime!(2026-12-08 10:00 UTC);
    let service = service_with(
        &signer,
        vec![PollScript::Answer(full(
            signer.sign_until(payload(5, DOCUMENT), expires_at),
            "e5",
        ))],
    )
    .await;

    let delivery = BundleDelivery::start(options(&service)).await.unwrap();

    let status = delivery.status();
    assert_eq!(status.expires_at(), Some(expires_at));
    assert!(!status.is_expired_at(expires_at - time::Duration::nanoseconds(1)));
    assert!(status.is_expired_at(expires_at));
    assert_eq!(delivery.held().unwrap().serial(), 5);
}

#[tokio::test]
async fn the_signing_keys_are_fetched_again_with_their_etag() {
    let signer = TestSigner::new("k1", 1);
    let service = service_with(&signer, Vec::new()).await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();
    service.script([PollScript::Answer(full(
        TestSigner::new("k9", 9).sign(payload(5, DOCUMENT)),
        "e5",
    ))]);

    // The unknown key makes the replica ask again; the stub answers 304 to the held ETag.
    let step = delivery.poll().await;

    assert_eq!(
        step,
        PollStep::Refused(Refusal::Verification(BundleVerificationError::UnknownKey))
    );
    assert_eq!(service.key_requests(), 2);
}

#[tokio::test(start_paused = true)]
async fn the_poll_loop_polls_again_after_the_interval() {
    let signer = TestSigner::new("k1", 1);
    let service = service_with(&signer, Vec::new()).await;
    let delivery = BundleDelivery::start(options(&service)).await.unwrap();
    assert_eq!(service.poll_requests().len(), 1);

    let task = delivery.spawn_poll_loop();
    let mut status = delivery.subscribe_status();
    status.borrow_and_update();
    status.changed().await.unwrap();
    task.abort();

    assert!(service.poll_requests().len() >= 2);
}
