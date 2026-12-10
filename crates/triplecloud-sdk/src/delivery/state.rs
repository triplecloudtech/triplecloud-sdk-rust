//! What a runtime holds of its environment's bundles, and the rules by which a candidate bundle,
//! a poll answer or a kill changes it. No I/O: the driver in the parent module fetches and stores.

use std::{collections::VecDeque, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use prost::Message as _;
use time::OffsetDateTime;
use triplecloud_evaluator::snapshot::Snapshot;

use super::{
    APPLIED_KILLS_KEPT, AppliedKill, BundleOrigin, DeliveryForm, DeliveryOptions, HeldBundle,
    KeyFetch, KillSeverity, KillStep, PollStep, Refusal, sse::SseFrame,
};
use crate::{
    delta::apply_bundle_delta,
    verification::{BundleVerificationError, SigningKeyList, verify_bundle},
    wire::{self, BundleDelta, KillCommand, KillTarget, PollRequest, SignedBundle},
};

/// A poll answer resolved against the held bundle and keys, which the state has not taken yet.
pub(super) enum PollAnswer {
    /// An answer that offers no bundle to hold, or whose full bundle was refused: its step.
    Step(PollStep),
    /// An accepted bundle, offered with `etag`.
    Accepted {
        bundle: Arc<HeldBundle>,
        etag: String,
        delivery: DeliveryForm,
    },
    /// A delta that was refused, which is discarded.
    DeltaRefused(Refusal),
}

/// A signing key list the service answered with, the body it came in, and its `ETag`.
pub(super) struct FetchedKeys {
    pub(super) keys: SigningKeyList,
    pub(super) body: Vec<u8>,
    pub(super) etag: Option<String>,
}

/// A kill read off the stream, before its bundle is judged.
pub(super) struct ReceivedKill {
    pub(super) serial: u64,
    pub(super) severity: KillSeverity,
    pub(super) target: KillTarget,
}

impl ReceivedKill {
    /// The kill of a `kill` frame and the bundle it carries; `None` when the id is not a serial,
    /// or the data is not the base64 of a `KillCommand` with a target and a bundle.
    pub(super) fn from_frame(frame: &SseFrame) -> Option<(Self, SignedBundle)> {
        let serial = serial_of_event_id(frame.id.as_deref()?)?;
        let bytes = STANDARD.decode(&frame.data).ok()?;
        let command = KillCommand::decode(bytes.as_slice()).ok()?;
        let severity = match wire::KillSeverity::try_from(command.severity) {
            Ok(wire::KillSeverity::BestEffort) => KillSeverity::BestEffort,
            // The wire treats an unspecified severity as critical; a severity this runtime does
            // not know is dropped no less urgently.
            Ok(wire::KillSeverity::Critical | wire::KillSeverity::Unspecified) | Err(_) => {
                KillSeverity::Critical
            }
        };
        let kill = Self {
            serial,
            severity,
            target: command.target?,
        };
        Some((kill, command.bundle?))
    }
}

/// The serial an event id spells: ASCII digits only, and not zero.
fn serial_of_event_id(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|serial| *serial > 0)
}

/// What the state directory is to hold, read from the state at one instant.
pub(super) struct FilesToStore {
    /// The body of the last key list; `None` when none was taken, or when it lacks the key of the
    /// held bundle, which a restart could then not verify.
    pub(super) signing_keys: Option<Vec<u8>>,
    /// The envelope of the held bundle.
    pub(super) bundle: Option<SignedBundle>,
}

/// The held bundle, the `ETag` the next poll sends, the keys bundles are verified with, and the
/// serials the kill cursor is made of.
#[derive(Default)]
pub(super) struct DeliveryState {
    held: Option<Arc<HeldBundle>>,
    etag: Option<String>,
    last_applied_kill: Option<u64>,
    last_polled_serial: Option<u64>,
    applied_kills: VecDeque<AppliedKill>,
    last_critical_kill: Option<u64>,
    keys: SigningKeyList,
    /// The body of the last `200` key list, which the state directory stores as served.
    signing_keys_body: Option<Vec<u8>>,
    signing_keys_etag: Option<String>,
}

impl DeliveryState {
    /// The held bundle.
    pub(super) fn held(&self) -> Option<Arc<HeldBundle>> {
        self.held.clone()
    }

    /// The kills applied, oldest first, at most [`APPLIED_KILLS_KEPT`].
    pub(super) fn applied_kills(&self) -> Vec<AppliedKill> {
        self.applied_kills.iter().cloned().collect()
    }

    /// The serial of the last critical kill applied.
    pub(super) const fn last_critical_kill(&self) -> Option<u64> {
        self.last_critical_kill
    }

    /// The `ETag` of the last key list, for `If-None-Match`.
    pub(super) fn signing_keys_etag(&self) -> Option<&str> {
        self.signing_keys_etag.as_deref()
    }

    /// Take the outcome of a key request: a fetched list replaces the keys, any other outcome
    /// keeps them.
    pub(super) fn take_key_fetch(&mut self, outcome: Result<FetchedKeys, KeyFetch>) -> KeyFetch {
        match outcome {
            Ok(fetched) => {
                self.keys = fetched.keys;
                self.signing_keys_body = Some(fetched.body);
                self.signing_keys_etag = fetched.etag;
                KeyFetch::Fetched
            }
            Err(fetch) => fetch,
        }
    }

    /// Take a poll answer by the poll rules.
    pub(super) fn take_poll_answer(&mut self, answer: PollAnswer) -> PollStep {
        match answer {
            PollAnswer::Step(step) => step,
            PollAnswer::Accepted {
                bundle,
                etag,
                delivery,
            } => self.hold_polled(bundle, etag, delivery),
            PollAnswer::DeltaRefused(refusal) => {
                self.etag = None;
                PollStep::DeltaDiscarded(refusal)
            }
        }
    }

    /// Take what the state directory held at start: a bundle that passes acceptance with the
    /// stored keys is held with them; a refused one changes nothing.
    pub(super) fn take_stored(
        &mut self,
        bundle: &[u8],
        signing_keys: Vec<u8>,
        options: &DeliveryOptions,
    ) -> Result<(), Refusal> {
        let envelope = SignedBundle::decode(bundle).map_err(|_| Refusal::UnreadableDisk)?;
        let keys = SigningKeyList::from_json(&signing_keys).map_err(|_| Refusal::UnreadableDisk)?;
        let held = Self::accept_with_keys(&envelope, &keys, options, BundleOrigin::Disk)?;
        self.keys = keys;
        self.signing_keys_body = Some(signing_keys);
        self.last_polled_serial = Some(held.serial());
        self.held = Some(Arc::new(held));
        Ok(())
    }

    /// What the state directory is to hold now.
    pub(super) fn files_to_store(&self) -> FilesToStore {
        let lacks_held_key = self
            .held
            .as_ref()
            .is_some_and(|held| self.keys.find(&held.bundle.envelope().key_id).is_none());
        FilesToStore {
            signing_keys: self.signing_keys_body.clone().filter(|_| !lacks_held_key),
            bundle: self
                .held
                .as_ref()
                .map(|held| held.bundle.envelope().clone()),
        }
    }

    /// The poll the runtime sends: the held `ETag`, or empty when it has none.
    pub(super) fn poll_request(&self, options: &DeliveryOptions) -> PollRequest {
        PollRequest {
            environment: options.environment.clone(),
            etag: self.etag.clone().unwrap_or_default(),
            sdk_name: options.sdk_name.clone(),
            sdk_version: options.sdk_version.clone(),
            sdk_feature_level: options.sdk_feature_level,
        }
    }

    /// Accept `envelope` against the held keys, arriving by `origin`. Changes nothing.
    pub(super) fn accept(
        &self,
        envelope: &SignedBundle,
        options: &DeliveryOptions,
        origin: BundleOrigin,
    ) -> Result<HeldBundle, Refusal> {
        Self::accept_with_keys(envelope, &self.keys, options, origin)
    }

    /// Accept `envelope` by the runtime's rules, in order: it verifies against `keys` at the
    /// options' clock and SDK feature level, it is of the options' environment, and the evaluator
    /// reads its payload into a snapshot.
    fn accept_with_keys(
        envelope: &SignedBundle,
        keys: &SigningKeyList,
        options: &DeliveryOptions,
        origin: BundleOrigin,
    ) -> Result<HeldBundle, Refusal> {
        let now: OffsetDateTime = (options.clock)();
        let bundle = verify_bundle(
            envelope,
            &options.workspace_id,
            keys,
            now,
            options.sdk_feature_level,
        )
        .map_err(Refusal::Verification)?;
        if bundle.payload().environment != options.environment {
            return Err(Refusal::OtherEnvironment);
        }
        let snapshot = Snapshot::from_payload(bundle.payload_bytes())
            .map_err(|error| Refusal::InvalidSnapshot(error.to_string()))?;
        Ok(HeldBundle {
            bundle,
            snapshot,
            origin,
            applied_at: now,
        })
    }

    /// Whether `refusal` is one a fresh key list could lift.
    pub(super) const fn needs_keys(refusal: &Refusal) -> bool {
        matches!(
            refusal,
            Refusal::Verification(BundleVerificationError::UnknownKey)
        )
    }

    /// The envelope `delta` rebuilds from the held payload, unverified; refused unless the held
    /// serial is the delta's base.
    pub(super) fn rebuild_from_delta(&self, delta: &BundleDelta) -> Result<SignedBundle, Refusal> {
        let held = self
            .held
            .as_ref()
            .filter(|held| held.serial() == delta.base_serial)
            .ok_or_else(|| Refusal::DeltaBase {
                held: self.held.as_ref().map(|held| held.serial()),
                base: delta.base_serial,
            })?;
        apply_bundle_delta(held.bundle.payload_bytes(), delta).map_err(Refusal::Delta)
    }

    /// Hold a bundle a poll brought, unless it is older than the held one: an equal serial is a
    /// re-sign and is taken.
    fn hold_polled(
        &mut self,
        bundle: Arc<HeldBundle>,
        etag: String,
        delivery: DeliveryForm,
    ) -> PollStep {
        if let Some(held) = &self.held
            && bundle.serial() < held.serial()
        {
            return PollStep::Stale {
                held: held.serial(),
                offered: bundle.serial(),
            };
        }
        let serial = bundle.serial();
        // A re-sign brings no change, so it leaves the kill cursor where it is (see `kill_cursor`).
        if self.held.as_ref().is_none_or(|held| serial > held.serial()) {
            self.last_polled_serial = Some(serial);
        }
        self.held = Some(bundle);
        self.etag = Some(etag).filter(|etag| !etag.is_empty());
        PollStep::Applied { serial, delivery }
    }

    /// The higher of the last applied kill's serial and the serial of the last bundle that a poll
    /// brought as a change (above the held serial, or with nothing held) or the state directory
    /// gave at start; `None` when there is neither. The kill stream's `Last-Event-ID`.
    ///
    /// Kills that commit together carry the same latest bundle, so the held serial would drop
    /// every such kill after the first: the cursor counts kills, not bundles. For the same reason
    /// a polled re-sign of the held serial leaves the cursor: after a kill swap clears the `ETag`,
    /// the next poll brings that bundle back, and it must not pass the kills that share it.
    pub(super) fn kill_cursor(&self) -> Option<u64> {
        self.last_applied_kill.max(self.last_polled_serial)
    }

    /// The step of a kill at or below the kill cursor, which is ignored; `None` for one above it.
    pub(super) fn ignored_kill(&self, serial: u64) -> Option<KillStep> {
        let cursor = self.kill_cursor()?;
        (serial <= cursor).then_some(KillStep::Ignored { serial, cursor })
    }

    /// Take a kill whose bundle passed acceptance. It is ignored at or below the kill cursor,
    /// which may have moved since the frame was read, and refused when its bundle is older than
    /// the kill. Otherwise it is recorded with its severity at `now`, and its bundle replaces the
    /// held one when it is newer, clearing the `ETag` so the next poll asks for the whole bundle.
    pub(super) fn take_kill(
        &mut self,
        kill: ReceivedKill,
        accepted: HeldBundle,
        now: OffsetDateTime,
    ) -> KillStep {
        if let Some(ignored) = self.ignored_kill(kill.serial) {
            return ignored;
        }
        if accepted.serial() < kill.serial {
            return KillStep::Refused {
                serial: kill.serial,
                refusal: Refusal::BundleOlderThanKill,
            };
        }
        let has_swapped = self
            .held
            .as_ref()
            .is_none_or(|held| accepted.serial() > held.serial());
        if has_swapped {
            self.held = Some(Arc::new(accepted));
            self.etag = None;
        }
        self.last_applied_kill = Some(kill.serial);
        if kill.severity == KillSeverity::Critical {
            self.last_critical_kill = Some(kill.serial);
        }
        if self.applied_kills.len() == APPLIED_KILLS_KEPT {
            self.applied_kills.pop_front();
        }
        self.applied_kills.push_back(AppliedKill {
            serial: kill.serial,
            severity: kill.severity,
            target: kill.target,
            has_swapped,
            applied_at: now,
        });
        KillStep::Applied {
            serial: kill.serial,
            has_swapped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::serial_of_event_id;

    #[test]
    fn an_event_id_is_a_serial_only_when_it_is_digits_above_zero() {
        assert_eq!(serial_of_event_id("42"), Some(42));
        assert_eq!(serial_of_event_id("0"), None);
        assert_eq!(serial_of_event_id("+7"), None);
        assert_eq!(serial_of_event_id(" 7"), None);
        assert_eq!(serial_of_event_id(""), None);
        assert_eq!(serial_of_event_id("18446744073709551616"), None);
    }
}
