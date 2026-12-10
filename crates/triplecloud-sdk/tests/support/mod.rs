//! What the runtime's tests share: a signer standing in for the control plane's, bundle payloads,
//! and a stub delivery service that answers polls from a script.

// Each test crate uses a part of this module, the rest being dead to it. Its items are `pub` in a
// private module, as clippy's `redundant_pub_crate` asks, which `unreachable_pub` would flag.
#![allow(dead_code, unreachable_pub)]

use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer as _, SigningKey};
use prost::Message as _;
use time::{OffsetDateTime, macros::datetime};
use tokio::sync::mpsc;
use triplecloud_evaluator::wire::ConfigOverrides;
use triplecloud_sdk::{
    verification::signing_input,
    wire::{
        BundlePayload, DeltaBundle, FullBundle, KillCommand, KillSeverity, KillTarget, NoBundle,
        NotModified, PollRequest, PollResponse, SdkTooOld, SignedBundle, poll_response::Outcome,
    },
};

/// The workspace every test bundle belongs to.
pub const WORKSPACE_ID: &str = "0192f0f0-0000-7000-8000-00000000000a";
/// The environment every test replica serves.
pub const ENVIRONMENT: &str = "production";
/// The SDK key the stub service accepts.
pub const SDK_KEY: &str = "sdk-key";
/// The instant every test judges at.
pub const NOW: OffsetDateTime = datetime!(2026-12-07 10:00 UTC);
/// When every test bundle is signed.
pub const SIGNED_AT: OffsetDateTime = datetime!(2026-12-06 10:00 UTC);
/// When every test bundle's signature expires, unless a test names its own.
pub const EXPIRES_AT: OffsetDateTime = datetime!(2026-12-13 10:00 UTC);

/// The fixed clock of every test replica.
pub const fn now() -> OffsetDateTime {
    NOW
}

/// A workspace signing key: its id and the Ed25519 key behind it.
pub struct TestSigner {
    pub key_id: String,
    key: SigningKey,
}

impl TestSigner {
    pub fn new(key_id: &str, seed: u8) -> Self {
        Self {
            key_id: key_id.to_owned(),
            key: SigningKey::from_bytes(&[seed; 32]),
        }
    }

    /// The key list item of `GET /sdk/v1/signing-keys` for this key, active.
    pub fn key_item(&self) -> serde_json::Value {
        serde_json::json!({
            "key_id": self.key_id,
            "algorithm": "ed25519",
            "public_key": STANDARD.encode(self.key.verifying_key().to_bytes()),
            "created_at": "2026-12-01T00:00:00Z",
            "retired_at": null,
            "valid_until": null,
        })
    }

    /// `payload` signed at [`SIGNED_AT`], expiring at `expires_at`.
    pub fn sign_until(&self, payload: Vec<u8>, expires_at: OffsetDateTime) -> SignedBundle {
        let signed_at = wire_instant(SIGNED_AT);
        let expires_at = wire_instant(expires_at);
        let input = signing_input(&payload, &self.key_id, &signed_at, &expires_at).unwrap();
        SignedBundle {
            payload,
            key_id: self.key_id.clone(),
            signed_at: Some(signed_at),
            expires_at: Some(expires_at),
            signature: self.key.sign(&input).to_bytes().to_vec(),
        }
    }

    /// `payload` signed at [`SIGNED_AT`], expiring at [`EXPIRES_AT`].
    pub fn sign(&self, payload: Vec<u8>) -> SignedBundle {
        self.sign_until(payload, EXPIRES_AT)
    }
}

/// The body of `GET /sdk/v1/signing-keys` listing `signers`.
pub fn key_list_body(signers: &[&TestSigner]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "items": signers.iter().map(|signer| signer.key_item()).collect::<Vec<_>>(),
    }))
    .unwrap()
}

fn wire_instant(at: OffsetDateTime) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: at.unix_timestamp(),
        nanos: i32::try_from(at.nanosecond()).unwrap(),
    }
}

/// The payload of bundle `serial` of [`ENVIRONMENT`] with one config whose document is
/// `document`.
pub fn payload(serial: u64, document: &str) -> Vec<u8> {
    payload_of(serial, ENVIRONMENT, 0, document)
}

/// The payload of bundle `serial` of `environment`, needing `min_level`.
pub fn payload_of(serial: u64, environment: &str, min_level: u32, document: &str) -> Vec<u8> {
    BundlePayload {
        serial,
        workspace_id: WORKSPACE_ID.to_owned(),
        environment: environment.to_owned(),
        compiled_at: None,
        configs: vec![ConfigOverrides {
            name: "support-agent".to_owned(),
            version_id: format!("v{serial}"),
            document: document.as_bytes().to_vec(),
            pins: Vec::new(),
        }],
        poll_interval: None,
        min_sdk_feature_level: min_level,
    }
    .encode_to_vec()
}

/// A poll answer carrying `bundle` whole, under `etag`.
pub fn full(bundle: SignedBundle, etag: &str) -> PollResponse {
    PollResponse {
        outcome: Some(Outcome::Full(FullBundle {
            bundle: Some(bundle),
            etag: etag.to_owned(),
        })),
        poll_interval: None,
    }
}

/// A poll answer carrying `delta`, under `etag`.
pub fn delta(delta: triplecloud_sdk::wire::BundleDelta, etag: &str) -> PollResponse {
    PollResponse {
        outcome: Some(Outcome::Delta(DeltaBundle {
            delta: Some(delta),
            etag: etag.to_owned(),
        })),
        poll_interval: None,
    }
}

pub const fn not_modified() -> PollResponse {
    PollResponse {
        outcome: Some(Outcome::NotModified(NotModified {})),
        poll_interval: None,
    }
}

pub const fn no_bundle() -> PollResponse {
    PollResponse {
        outcome: Some(Outcome::NoBundle(NoBundle {})),
        poll_interval: None,
    }
}

pub const fn sdk_too_old(required: u32) -> PollResponse {
    PollResponse {
        outcome: Some(Outcome::SdkTooOld(SdkTooOld {
            required_sdk_feature_level: required,
        })),
        poll_interval: None,
    }
}

/// One scripted answer to a poll.
pub enum PollScript {
    Answer(PollResponse),
    Status(StatusCode),
}

/// The text of a `kill` event with id `serial`, carrying `bundle`.
pub fn kill_event(serial: u64, severity: KillSeverity, bundle: SignedBundle) -> String {
    let command = KillCommand {
        severity: severity.into(),
        target: Some(KillTarget {
            config: "support-agent".to_owned(),
            pointer: "/parameters/temperature".to_owned(),
        }),
        bundle: Some(bundle),
    };
    format!(
        "id: {serial}\nevent: kill\ndata: {}\n\n",
        STANDARD.encode(command.encode_to_vec())
    )
}

/// One connection of the stub's kill stream, as the test sees it.
pub struct KillConnection {
    /// The `Last-Event-ID` it was opened with.
    pub last_event_id: Option<String>,
    frames: mpsc::UnboundedSender<String>,
}

impl KillConnection {
    /// Send `text` down the stream as it is.
    pub fn send(&self, text: impl Into<String>) {
        // A connection the client already dropped takes nothing; the test sees that elsewhere.
        let _ = self.frames.send(text.into());
    }

    /// End the stream.
    pub fn close(self) {
        drop(self.frames);
    }
}

#[derive(Default)]
struct StubState {
    polls: VecDeque<PollScript>,
    keys_body: Vec<u8>,
    poll_requests: Vec<PollRequest>,
    key_requests: usize,
    /// Whether kill stream connections are answered `503` instead of opened.
    refuses_kills: bool,
    kill_connections: Option<mpsc::UnboundedSender<KillConnection>>,
}

/// A delivery service on a loopback port that answers polls from a script (`NotModified` once it
/// runs out), serves a key list whose `ETag` is its length, and opens kill stream connections
/// that the test writes to.
pub struct StubDelivery {
    pub addr: SocketAddr,
    state: Arc<Mutex<StubState>>,
    kill_connections: tokio::sync::Mutex<mpsc::UnboundedReceiver<KillConnection>>,
    task: tokio::task::JoinHandle<()>,
}

impl StubDelivery {
    pub async fn start(keys_body: Vec<u8>) -> Self {
        let (connections, kill_connections) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(StubState {
            keys_body,
            kill_connections: Some(connections),
            ..StubState::default()
        }));
        let app = Router::new()
            .route("/sdk/v1/poll", post(poll))
            .route("/sdk/v1/signing-keys", get(signing_keys))
            .route("/sdk/v1/environments/{environment}/kills", get(kills))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            addr,
            state,
            kill_connections: tokio::sync::Mutex::new(kill_connections),
            task,
        }
    }

    /// The next kill stream connection a client opens; waits for it.
    pub async fn next_kill_connection(&self) -> KillConnection {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.kill_connections.lock().await.recv(),
        )
        .await
        .expect("a kill stream connection opens")
        .expect("the stub runs")
    }

    /// Answer kill stream connections `503` while `refuses` holds.
    pub fn refuse_kills(&self, refuses: bool) {
        self.state.lock().unwrap().refuses_kills = refuses;
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Answer the next polls with `scripts`, after any already scripted.
    pub fn script(&self, scripts: impl IntoIterator<Item = PollScript>) {
        self.state.lock().unwrap().polls.extend(scripts);
    }

    pub fn set_keys(&self, body: Vec<u8>) {
        self.state.lock().unwrap().keys_body = body;
    }

    /// Every poll request received, in order.
    pub fn poll_requests(&self) -> Vec<PollRequest> {
        self.state.lock().unwrap().poll_requests.clone()
    }

    /// How many key requests were received.
    pub fn key_requests(&self) -> usize {
        self.state.lock().unwrap().key_requests
    }

    /// Stop answering: every later request finds the port closed.
    pub fn stop(self) {
        self.task.abort();
    }
}

fn is_authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some(&format!("Bearer {SDK_KEY}"))
}

async fn poll(
    State(state): State<Arc<Mutex<StubState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut state = state.lock().unwrap();
    state.poll_requests.push(PollRequest::decode(body).unwrap());
    match state.polls.pop_front() {
        Some(PollScript::Status(status)) => status.into_response(),
        Some(PollScript::Answer(answer)) => answer.encode_to_vec().into_response(),
        None => not_modified().encode_to_vec().into_response(),
    }
}

async fn signing_keys(State(state): State<Arc<Mutex<StubState>>>, headers: HeaderMap) -> Response {
    let mut state = state.lock().unwrap();
    state.key_requests += 1;
    let etag = format!("\"{}\"", state.keys_body.len());
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str())
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    ([(header::ETAG, etag)], state.keys_body.clone()).into_response()
}

async fn kills(State(state): State<Arc<Mutex<StubState>>>, headers: HeaderMap) -> Response {
    if !is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (refuses_kills, connections) = {
        let state = state.lock().unwrap();
        (state.refuses_kills, state.kill_connections.clone().unwrap())
    };
    if refuses_kills {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let (frames, received) = mpsc::unbounded_channel::<String>();
    let connection = KillConnection {
        last_event_id: headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        frames,
    };
    connections.send(connection).unwrap();
    let body = futures_util::stream::unfold(received, |mut received| async move {
        let text = received.recv().await?;
        Some((Ok::<_, std::convert::Infallible>(text), received))
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(body),
    )
        .into_response()
}

/// A fresh directory under the system temp directory, removed on drop.
pub struct StateDir {
    path: PathBuf,
}

impl StateDir {
    pub fn new() -> Self {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).unwrap();
        let path =
            std::env::temp_dir().join(format!("triplecloud-sdk-{}", u64::from_le_bytes(bytes)));
        std::fs::create_dir(&path).unwrap();
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
