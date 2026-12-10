//! Bringing the environment's signed bundle to the replica.
//!
//! Delivery polls the delivery service, rebuilds deltas, fetches signing keys, follows the kill
//! stream, and keeps the last good bundle on disk so a replica starts and serves while the control
//! plane is unreachable.
//!
//! The rules follow the control plane's reference replica: a bundle is held only once it verifies,
//! is of the replica's environment, and reads into a snapshot; anything refused changes nothing
//! held.

mod kill_stream;
mod sse;
mod state;
mod store;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use arc_swap::ArcSwapOption;
use prost::Message as _;
use reqwest::{StatusCode, header};
use time::OffsetDateTime;
use tokio::{sync::watch, task::JoinHandle};
use triplecloud_evaluator::{IMPLEMENTED_FEATURE_LEVEL, snapshot::Snapshot};

pub use self::store::{BUNDLE_FILE, SIGNING_KEYS_FILE};
use self::{
    state::{DeliveryState, FetchedKeys, PollAnswer},
    store::BundleStore,
};
use crate::{
    delta::BundleDeltaError,
    verification::{BundleVerificationError, SigningKeyList, VerifiedBundle},
    wire::{
        DeltaBundle, FullBundle, KillTarget, PollResponse, SignedBundle, poll_response::Outcome,
    },
};

/// The poll interval until an answer or a bundle names one, the control plane's default.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// The share of the poll interval by which each wait is moved at random, either way, so replicas
/// started together do not poll together.
pub const POLL_JITTER_FRACTION: f64 = 0.1;
/// The longest a poll or a key request may take, connection included; never applied to the kill
/// stream.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest a connection to the delivery service may take to open.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the delivery service sends a heartbeat comment on an idle kill stream.
pub const KILL_STREAM_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// How long a kill stream connection may send nothing before the replica takes it for lost: a
/// multiple of [`KILL_STREAM_HEARTBEAT_INTERVAL`], so a late heartbeat does not end a live
/// connection.
pub const KILL_STREAM_IDLE_TIMEOUT: Duration = KILL_STREAM_HEARTBEAT_INTERVAL.saturating_mul(3);
/// How long the kill stream waits before it connects again after a connection that opened, and
/// before the first retry of one that did not.
pub const KILL_STREAM_RECONNECT_DELAY: Duration = Duration::from_millis(500);
/// The longest the kill stream waits between connections that do not open; each failure doubles
/// the wait up to it.
pub const KILL_STREAM_MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
/// How many applied kills the replica remembers; older ones are dropped.
pub const APPLIED_KILLS_KEPT: usize = 256;
/// The `sdk_name` every poll reports.
pub const SDK_NAME: &str = "triplecloud-sdk-rust";

const PROTOBUF: &str = "application/x-protobuf";

/// Where a replica reaches the delivery service, and what it is.
#[derive(Debug, Clone)]
pub struct DeliveryOptions {
    base_url: String,
    sdk_key: String,
    workspace_id: String,
    environment: String,
    state_dir: Option<PathBuf>,
    sdk_name: String,
    sdk_version: String,
    sdk_feature_level: u32,
    clock: fn() -> OffsetDateTime,
    kill_stream_idle_timeout: Duration,
    kill_stream_reconnect_delay: Duration,
}

impl DeliveryOptions {
    /// A replica of `environment` in `workspace_id`, polling the delivery service at `base_url`
    /// with `sdk_key`, keeping no state directory, on the wall clock.
    ///
    /// `workspace_id` is the id every accepted bundle must name, as the control plane spells it.
    pub fn new(
        base_url: impl Into<String>,
        sdk_key: impl Into<String>,
        workspace_id: impl Into<String>,
        environment: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            sdk_key: sdk_key.into(),
            workspace_id: workspace_id.into(),
            environment: environment.into(),
            state_dir: None,
            sdk_name: SDK_NAME.to_owned(),
            sdk_version: env!("CARGO_PKG_VERSION").to_owned(),
            sdk_feature_level: IMPLEMENTED_FEATURE_LEVEL,
            clock: OffsetDateTime::now_utc,
            kill_stream_idle_timeout: KILL_STREAM_IDLE_TIMEOUT,
            kill_stream_reconnect_delay: KILL_STREAM_RECONNECT_DELAY,
        }
    }

    /// Keep the last good bundle and its keys in `dir`, and start from them.
    #[must_use]
    pub fn with_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(dir.into());
        self
    }

    /// Judge expiry and key validity at `clock` instead of the wall clock.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> OffsetDateTime) -> Self {
        self.clock = clock;
        self
    }

    /// Take a kill stream connection that sends nothing for `idle_timeout` for lost, and wait
    /// `reconnect_delay` before the next connection. Meant for tests and for networks whose
    /// proxies cut idle streams sooner than the defaults allow.
    #[must_use]
    pub const fn with_kill_stream_timing(
        mut self,
        idle_timeout: Duration,
        reconnect_delay: Duration,
    ) -> Self {
        self.kill_stream_idle_timeout = idle_timeout;
        self.kill_stream_reconnect_delay = reconnect_delay;
        self
    }

    /// Report `name` and `version` as the SDK on every poll; an adapter names itself here.
    #[must_use]
    pub fn with_sdk_identity(
        mut self,
        name: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        self.sdk_name = name.into();
        self.sdk_version = version.into();
        self
    }

    /// The environment the replica serves.
    pub fn environment(&self) -> &str {
        &self.environment
    }

    /// The workspace every accepted bundle names.
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    /// The instant the options judge by now.
    pub fn now(&self) -> OffsetDateTime {
        (self.clock)()
    }
}

/// Where a held bundle came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleOrigin {
    /// A poll answer.
    Poll,
    /// The state directory, at start.
    Disk,
    /// A kill event.
    Kill,
}

/// How a poll delivered a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryForm {
    /// The whole signed bundle.
    Full,
    /// A delta against the held bundle.
    Delta,
}

/// A bundle the replica holds: verified, read into a snapshot, and never changed once held.
#[derive(Debug)]
pub struct HeldBundle {
    bundle: VerifiedBundle,
    snapshot: Snapshot,
    origin: BundleOrigin,
    applied_at: OffsetDateTime,
}

impl HeldBundle {
    /// The verified bundle.
    pub const fn bundle(&self) -> &VerifiedBundle {
        &self.bundle
    }

    /// The evaluator's snapshot of the bundle's payload.
    pub const fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// The bundle's serial.
    pub const fn serial(&self) -> u64 {
        self.bundle.serial()
    }

    /// Where the bundle came from.
    pub const fn origin(&self) -> BundleOrigin {
        self.origin
    }

    /// When the replica took the bundle.
    pub const fn applied_at(&self) -> OffsetDateTime {
        self.applied_at
    }
}

/// How urgently a kill drops its item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillSeverity {
    /// Traces that start after the kill no longer see the item; traces in flight keep it.
    BestEffort,
    /// Every trace, in flight or not, drops the item from its next LLM call, and a trace it
    /// interrupts is flagged `tc.killed`. An unspecified or unknown severity is critical.
    Critical,
}

/// A kill the replica applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedKill {
    /// The kill's serial, its event id.
    pub serial: u64,
    /// How urgently it drops its item.
    pub severity: KillSeverity,
    /// The item it drops.
    pub target: KillTarget,
    /// Whether the kill's bundle replaced the held one; `false` when the held bundle was already
    /// at least as new.
    pub has_swapped: bool,
    /// When the replica applied it.
    pub applied_at: OffsetDateTime,
}

/// What one kill stream frame did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillStep {
    /// A comment, which the service sends on an idle stream.
    Heartbeat,
    /// The stream could not say what the replica missed; the replica polled.
    Resync,
    /// A frame that is not a kill the contract carries; the replica polled.
    Unreadable,
    /// A kill at or below the kill cursor: a poll or an earlier kill already brought it.
    Ignored {
        /// The kill's serial.
        serial: u64,
        /// The kill cursor it did not exceed.
        cursor: u64,
    },
    /// A kill that was applied and recorded.
    Applied {
        /// The kill's serial.
        serial: u64,
        /// Whether its bundle replaced the held one.
        has_swapped: bool,
    },
    /// A kill whose bundle was refused; nothing was recorded and the replica polled.
    Refused {
        /// The kill's serial.
        serial: u64,
        /// Why its bundle was refused.
        refusal: Refusal,
    },
}

/// Why a candidate bundle was not taken. A refused candidate changes nothing held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The verifier refused it.
    Verification(BundleVerificationError),
    /// It verifies but is of another environment.
    OtherEnvironment,
    /// It verifies but the evaluator cannot read its payload; the text says why.
    InvalidSnapshot(String),
    /// The answer is not what the contract carries.
    Malformed,
    /// A delta whose base is not the held serial.
    DeltaBase {
        /// The serial held, if any.
        held: Option<u64>,
        /// The delta's base serial.
        base: u64,
    },
    /// A delta that does not apply to the held payload.
    Delta(BundleDeltaError),
    /// Only one of the state directory's two files is present.
    IncompleteDisk,
    /// A file of the state directory cannot be read or does not decode.
    UnreadableDisk,
    /// A kill's bundle is older than the kill.
    BundleOlderThanKill,
}

/// What one poll did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollStep {
    /// No answer: a transport error or a `5xx`.
    Unreachable,
    /// An answer other than `200` and `5xx`; `401` means the SDK key is unknown or revoked.
    Rejected(u16),
    /// The held bundle is current.
    NotModified,
    /// The environment has no signed bundle yet.
    NoBundle,
    /// The current bundle needs a higher SDK feature level; the held bundle stays.
    SdkTooOld {
        /// The level it needs.
        required_level: u32,
    },
    /// A bundle was accepted and is held.
    Applied {
        /// Its serial.
        serial: u64,
        /// How it came.
        delivery: DeliveryForm,
    },
    /// A verified bundle older than the held one; nothing changed.
    Stale {
        /// The held serial.
        held: u64,
        /// The offered serial.
        offered: u64,
    },
    /// A full bundle was refused, or the answer is a `200` that does not carry one as the contract
    /// says.
    Refused(Refusal),
    /// A delta was refused; the held `ETag` was cleared so the next poll asks for the whole bundle.
    DeltaDiscarded(Refusal),
}

/// What one signing key request did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyFetch {
    /// A `200` with a key list, which replaced the held keys.
    Fetched,
    /// A `304`: the held keys are current.
    NotModified,
    /// No answer: a transport error or a `5xx`.
    Unreachable,
    /// An answer other than `200`, `304` and `5xx`.
    Rejected(u16),
    /// A `200` whose body is not a key list; the held keys stay.
    Malformed,
}

/// What a replica can tell its operator about its bundle: what it serves, and how the last poll
/// went. Exposed so a customer can wire it into a health check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryStatus {
    serial: Option<u64>,
    origin: Option<BundleOrigin>,
    applied_at: Option<OffsetDateTime>,
    expires_at: Option<OffsetDateTime>,
    last_poll: Option<PollStep>,
    last_poll_at: Option<OffsetDateTime>,
    poll_interval: Duration,
    disk_refusal: Option<Refusal>,
    kill_cursor: Option<u64>,
    last_kill: Option<KillStep>,
    last_critical_kill: Option<u64>,
    is_kill_stream_open: bool,
}

impl DeliveryStatus {
    const fn new() -> Self {
        Self {
            serial: None,
            origin: None,
            applied_at: None,
            expires_at: None,
            last_poll: None,
            last_poll_at: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            disk_refusal: None,
            kill_cursor: None,
            last_kill: None,
            last_critical_kill: None,
            is_kill_stream_open: false,
        }
    }

    /// The serial of the held bundle; `None` in safe mode.
    pub const fn serial(&self) -> Option<u64> {
        self.serial
    }

    /// Where the held bundle came from.
    pub const fn origin(&self) -> Option<BundleOrigin> {
        self.origin
    }

    /// When the held bundle was taken.
    pub const fn applied_at(&self) -> Option<OffsetDateTime> {
        self.applied_at
    }

    /// When the held bundle's signature expires.
    pub const fn expires_at(&self) -> Option<OffsetDateTime> {
        self.expires_at
    }

    /// The step of the last poll, `None` before the first.
    pub const fn last_poll(&self) -> Option<&PollStep> {
        self.last_poll.as_ref()
    }

    /// When the last poll ended.
    pub const fn last_poll_at(&self) -> Option<OffsetDateTime> {
        self.last_poll_at
    }

    /// The interval the poll loop waits, before jitter.
    pub const fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    /// Why the state directory's bundle was not held at start.
    pub const fn disk_refusal(&self) -> Option<&Refusal> {
        self.disk_refusal.as_ref()
    }

    /// The serial a kill must exceed to be applied, and the kill stream's `Last-Event-ID`.
    pub const fn kill_cursor(&self) -> Option<u64> {
        self.kill_cursor
    }

    /// The step of the last kill stream frame other than a heartbeat.
    pub const fn last_kill(&self) -> Option<&KillStep> {
        self.last_kill.as_ref()
    }

    /// The serial of the last critical kill applied.
    pub const fn last_critical_kill(&self) -> Option<u64> {
        self.last_critical_kill
    }

    /// Whether the kill stream is connected.
    pub const fn is_kill_stream_open(&self) -> bool {
        self.is_kill_stream_open
    }

    /// Whether no bundle was ever held: every parameter serves its code default.
    pub const fn is_safe_mode(&self) -> bool {
        self.serial.is_none()
    }

    /// Whether the held bundle's signature has expired at `at`. An expired bundle is still served,
    /// since nothing better is held, but the replica is degraded until a poll succeeds.
    pub fn is_expired_at(&self, at: OffsetDateTime) -> bool {
        self.expires_at.is_some_and(|expires_at| at >= expires_at)
    }
}

/// Why delivery could not start.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryStartError {
    /// The HTTP client could not be built.
    #[error("the delivery HTTP client could not be built: {0}")]
    HttpClient(#[from] reqwest::Error),
}

struct Shared {
    options: DeliveryOptions,
    http: reqwest::Client,
    state: Mutex<DeliveryState>,
    held: ArcSwapOption<HeldBundle>,
    /// The serial of the last critical kill applied, plus one; zero for none. Stored after the
    /// held bundle, so a reader that sees a kill loads a bundle at least as new as the kill's.
    critical_kill: AtomicU64,
    status: watch::Sender<DeliveryStatus>,
    /// Held across a write, so writes do not interleave and each stores what the state holds
    /// once it is taken.
    store: Option<tokio::sync::Mutex<BundleStore>>,
}

/// The delivery of one environment's bundles to this replica. Cheap to clone; every clone shares
/// the held bundle.
#[derive(Clone)]
pub struct BundleDelivery {
    shared: Arc<Shared>,
}

impl BundleDelivery {
    /// Start delivery: hold the state directory's bundle if it passes acceptance, then fetch the
    /// keys, then poll once. An unreachable service or a refused directory is recorded in the
    /// status and does not fail the start: the replica serves the directory's bundle, or code
    /// defaults until a poll brings one.
    ///
    /// # Errors
    ///
    /// [`DeliveryStartError`] only when the HTTP client cannot be built.
    pub async fn start(options: DeliveryOptions) -> Result<Self, DeliveryStartError> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()?;
        let store = options
            .state_dir
            .clone()
            .map(|dir| tokio::sync::Mutex::new(BundleStore::new(dir)));
        let delivery = Self {
            shared: Arc::new(Shared {
                options,
                http,
                state: Mutex::new(DeliveryState::default()),
                held: ArcSwapOption::empty(),
                critical_kill: AtomicU64::new(0),
                status: watch::Sender::new(DeliveryStatus::new()),
                store,
            }),
        };
        delivery.shared.load_stored_bundle().await;
        delivery.shared.fetch_signing_keys().await;
        delivery.shared.poll().await;
        Ok(delivery)
    }

    /// The held bundle; `None` in safe mode. A lock-free read, meant for every LLM call.
    pub fn held(&self) -> Option<Arc<HeldBundle>> {
        self.shared.held.load_full()
    }

    /// The serial of the last critical kill applied; `None` before the first. A lock-free read,
    /// meant for every LLM call: a trace that saw another value at its start drops what the kill
    /// targets by reading [`Self::held`] again, which is at least as new as the kill's bundle.
    pub fn last_critical_kill(&self) -> Option<u64> {
        self.shared
            .critical_kill
            .load(Ordering::Acquire)
            .checked_sub(1)
    }

    /// The kills applied, oldest first, at most [`APPLIED_KILLS_KEPT`]: a kill that a poll
    /// brought before the stream did is not among them.
    pub fn applied_kills(&self) -> Vec<AppliedKill> {
        self.shared.lock_state().applied_kills()
    }

    /// The options delivery runs with.
    pub fn options(&self) -> &DeliveryOptions {
        &self.shared.options
    }

    /// The current status.
    pub fn status(&self) -> DeliveryStatus {
        self.shared.status.borrow().clone()
    }

    /// A receiver that sees every status change.
    pub fn subscribe_status(&self) -> watch::Receiver<DeliveryStatus> {
        self.shared.status.subscribe()
    }

    /// Poll once; after a discarded delta, poll once more with an empty `ETag`. The step of the
    /// last poll.
    pub async fn poll(&self) -> PollStep {
        self.shared.poll().await
    }

    /// Poll at the interval the last answer named, moved at random by
    /// [`POLL_JITTER_FRACTION`], until the returned task is aborted. The first wait comes before
    /// the first poll: [`Self::start`] already polled.
    pub fn spawn_poll_loop(&self) -> JoinHandle<()> {
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            loop {
                let interval = shared.status.borrow().poll_interval;
                tokio::time::sleep(jittered(interval)).await;
                shared.poll().await;
            }
        })
    }

    /// Follow the environment's kill stream, until the returned task is aborted:
    /// `GET /sdk/v1/environments/{environment}/kills` with `Last-Event-ID` = the kill cursor.
    ///
    /// A kill above the cursor whose bundle passes acceptance is applied: its bundle replaces the
    /// held one when newer, and the kill is recorded with its severity. A `resync` event, an
    /// unreadable frame and a refused kill make the replica poll at once. A connection that
    /// sends nothing for three heartbeat intervals is dropped and opened again.
    pub fn spawn_kill_stream(&self) -> JoinHandle<()> {
        tokio::spawn(Arc::clone(&self.shared).follow_kill_stream())
    }
}

/// `interval` moved by a random share of at most [`POLL_JITTER_FRACTION`] either way.
fn jittered(interval: Duration) -> Duration {
    let mut bytes = [0; 4];
    // Without randomness the wait is simply unmoved; jitter only spreads load.
    let draw = getrandom::fill(&mut bytes).map_or(0.5, |()| {
        f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX)
    });
    interval.mul_f64((2.0f64.mul_add(draw, -1.0)).mul_add(POLL_JITTER_FRACTION, 1.0))
}

impl Shared {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, DeliveryState> {
        self.state
            .lock()
            .expect("no delivery state change panics while holding the lock")
    }

    /// Run `change` on the state, then show the state's held bundle to readers and in the status
    /// before the lock is released, so no reader sees a bundle the status does not.
    fn change_state<R>(&self, change: impl FnOnce(&mut DeliveryState) -> R) -> R {
        let mut state = self.lock_state();
        let outcome = change(&mut state);
        self.publish(&state);
        drop(state);
        outcome
    }

    fn publish(&self, state: &DeliveryState) {
        let held = state.held();
        let kill_cursor = state.kill_cursor();
        let last_critical_kill = state.last_critical_kill();
        self.status.send_modify(|status| {
            status.serial = held.as_ref().map(|held| held.serial());
            status.origin = held.as_ref().map(|held| held.origin);
            status.applied_at = held.as_ref().map(|held| held.applied_at);
            status.expires_at = held.as_ref().map(|held| held.bundle.expires_at());
            status.kill_cursor = kill_cursor;
            status.last_critical_kill = last_critical_kill;
        });
        self.held.store(held);
        self.critical_kill.store(
            last_critical_kill.map_or(0, |serial| serial.saturating_add(1)),
            Ordering::Release,
        );
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.options.base_url)
    }

    /// Unlike a polled candidate, an unknown key fetches no keys: the stored list is the one the
    /// stored bundle was accepted with.
    async fn load_stored_bundle(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let stored = store.lock().await.load().await;
        let outcome = match stored {
            Ok(None) => return,
            Ok(Some(stored)) => self.change_state(|state| {
                state.take_stored(&stored.bundle, stored.signing_keys, &self.options)
            }),
            Err(refusal) => Err(refusal),
        };
        if let Err(refusal) = outcome {
            self.status
                .send_modify(|status| status.disk_refusal = Some(refusal));
        }
    }

    /// Write the key list, then the bundle, both as the state holds them once the store's lock is
    /// taken, so the keys of a stored bundle always reach the disk first.
    // The store's lock is held across both writes on purpose: it orders them against another
    // persist.
    #[allow(clippy::significant_drop_tightening)]
    async fn persist(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let store = store.lock().await;
        let files = self.lock_state().files_to_store();
        if let Some(body) = files.signing_keys
            && store.write_signing_keys(body).await.is_err()
        {
            // A stored bundle whose key is not stored would be refused at the next start.
            return;
        }
        if let Some(envelope) = files.bundle {
            // A failed write leaves the previous good bundle on disk, which still starts a replica.
            let _ = store.write_bundle(&envelope).await;
        }
    }

    async fn poll(&self) -> PollStep {
        let step = self.poll_once().await;
        if matches!(step, PollStep::DeltaDiscarded(_)) {
            return self.poll_once().await;
        }
        step
    }

    async fn poll_once(&self) -> PollStep {
        let (answer, poll_interval) = match self.send_poll().await {
            Ok(response) => {
                let poll_interval = response
                    .poll_interval
                    .and_then(|interval| Duration::try_from(interval).ok());
                (self.resolve_poll_response(response).await, poll_interval)
            }
            Err(step) => (PollAnswer::Step(step), None),
        };
        let step = self.change_state(|state| state.take_poll_answer(answer));
        let now = self.options.now();
        self.status.send_modify(|status| {
            if let Some(poll_interval) = poll_interval {
                status.poll_interval = poll_interval;
            }
            status.last_poll = Some(step.clone());
            status.last_poll_at = Some(now);
        });
        if matches!(step, PollStep::Applied { .. }) {
            self.persist().await;
        }
        step
    }

    async fn resolve_poll_response(&self, response: PollResponse) -> PollAnswer {
        match response.outcome {
            None => PollAnswer::Step(PollStep::Refused(Refusal::Malformed)),
            Some(Outcome::NotModified(_)) => PollAnswer::Step(PollStep::NotModified),
            Some(Outcome::NoBundle(_)) => PollAnswer::Step(PollStep::NoBundle),
            Some(Outcome::SdkTooOld(too_old)) => PollAnswer::Step(PollStep::SdkTooOld {
                required_level: too_old.required_sdk_feature_level,
            }),
            Some(Outcome::Full(full)) => self.resolve_full(full).await,
            Some(Outcome::Delta(delta)) => self.resolve_delta(delta).await,
        }
    }

    /// The service's answer to a poll, or the step of a poll it did not answer with one.
    async fn send_poll(&self) -> Result<PollResponse, PollStep> {
        let request = self.lock_state().poll_request(&self.options);
        let response = self
            .http
            .post(self.url("/sdk/v1/poll"))
            .bearer_auth(&self.options.sdk_key)
            .header(header::CONTENT_TYPE, PROTOBUF)
            .timeout(REQUEST_TIMEOUT)
            .body(request.encode_to_vec())
            .send()
            .await
            .map_err(|_| PollStep::Unreachable)?;
        let status = response.status();
        if status.is_server_error() {
            return Err(PollStep::Unreachable);
        }
        if status != StatusCode::OK {
            return Err(PollStep::Rejected(status.as_u16()));
        }
        let body = response.bytes().await.map_err(|_| PollStep::Unreachable)?;
        PollResponse::decode(body).map_err(|_| PollStep::Refused(Refusal::Malformed))
    }

    async fn resolve_full(&self, full: FullBundle) -> PollAnswer {
        let Some(envelope) = full.bundle else {
            return PollAnswer::Step(PollStep::Refused(Refusal::Malformed));
        };
        match self.accept_bundle(&envelope, BundleOrigin::Poll).await {
            Ok(bundle) => PollAnswer::Accepted {
                bundle: Arc::new(bundle),
                etag: full.etag,
                delivery: DeliveryForm::Full,
            },
            Err(refusal) => PollAnswer::Step(PollStep::Refused(refusal)),
        }
    }

    async fn resolve_delta(&self, delta: DeltaBundle) -> PollAnswer {
        let rebuilt = delta.delta.map_or(Err(Refusal::Malformed), |bundle_delta| {
            self.lock_state().rebuild_from_delta(&bundle_delta)
        });
        let accepted = match rebuilt {
            Ok(envelope) => self.accept_bundle(&envelope, BundleOrigin::Poll).await,
            Err(refusal) => Err(refusal),
        };
        match accepted {
            Ok(bundle) => PollAnswer::Accepted {
                bundle: Arc::new(bundle),
                etag: delta.etag,
                delivery: DeliveryForm::Delta,
            },
            Err(refusal) => PollAnswer::DeltaRefused(refusal),
        }
    }

    /// Accept `envelope`; a key the held list lacks makes the replica fetch the keys once, with
    /// `If-None-Match`, and judge it again.
    async fn accept_bundle(
        &self,
        envelope: &SignedBundle,
        origin: BundleOrigin,
    ) -> Result<HeldBundle, Refusal> {
        let first = self.lock_state().accept(envelope, &self.options, origin);
        match first {
            Err(refusal) if DeliveryState::needs_keys(&refusal) => {
                self.fetch_signing_keys().await;
                self.lock_state().accept(envelope, &self.options, origin)
            }
            first => first,
        }
    }

    async fn fetch_signing_keys(&self) -> KeyFetch {
        let etag = self.lock_state().signing_keys_etag().map(str::to_owned);
        let mut request = self
            .http
            .get(self.url("/sdk/v1/signing-keys"))
            .bearer_auth(&self.options.sdk_key)
            .timeout(REQUEST_TIMEOUT);
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let outcome = match request.send().await {
            Err(_) => Err(KeyFetch::Unreachable),
            Ok(response) => Self::read_signing_keys(response).await,
        };
        let fetch = self.lock_state().take_key_fetch(outcome);
        if fetch == KeyFetch::Fetched {
            self.persist().await;
        }
        fetch
    }

    /// The key list of a signing key answer, or the outcome of one that carries none.
    async fn read_signing_keys(response: reqwest::Response) -> Result<FetchedKeys, KeyFetch> {
        let status = response.status();
        if status == StatusCode::NOT_MODIFIED {
            return Err(KeyFetch::NotModified);
        }
        if status.is_server_error() {
            return Err(KeyFetch::Unreachable);
        }
        if status != StatusCode::OK {
            return Err(KeyFetch::Rejected(status.as_u16()));
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response.bytes().await.map_err(|_| KeyFetch::Unreachable)?;
        let keys = SigningKeyList::from_json(&body).map_err(|_| KeyFetch::Malformed)?;
        Ok(FetchedKeys {
            keys,
            body: body.to_vec(),
            etag,
        })
    }
}
