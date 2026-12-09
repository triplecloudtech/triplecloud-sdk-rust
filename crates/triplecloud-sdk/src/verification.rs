//! Verifying a signed bundle before a replica holds it: the port of the control plane's reference
//! verifier.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use prost::Message as _;
use serde::Deserialize;
use time::OffsetDateTime;

use crate::wire::{BundlePayload, SignedBundle};

/// The first bytes of every signing input. It separates the domain of bundle signatures: a
/// signature made for any other purpose cannot pass as a bundle signature.
pub const BUNDLE_SIGNING_CONTEXT: &[u8] = b"triplecloud.agent_config.v1.SignedBundle\0";

/// The id of a workspace signing key, as an envelope names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub struct SigningKeyId(String);

impl SigningKeyId {
    /// The id as the wire carries it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SigningKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The public half of a workspace signing key and the instant it stops counting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicSigningKey {
    id: SigningKeyId,
    key: VerifyingKey,
    valid_until: Option<OffsetDateTime>,
}

impl PublicSigningKey {
    /// The id a bundle's envelope names.
    pub const fn id(&self) -> &SigningKeyId {
        &self.id
    }

    /// When the key stops being valid; `None` for the active key, which never stops.
    pub const fn valid_until(&self) -> Option<OffsetDateTime> {
        self.valid_until
    }

    /// Whether the key is valid at `at`: it is active, or `at` is before its end.
    pub fn is_valid_at(&self, at: OffsetDateTime) -> bool {
        self.valid_until.is_none_or(|until| at < until)
    }
}

/// Why a key list read off `GET /sdk/v1/signing-keys` is refused.
#[derive(Debug, thiserror::Error)]
pub enum SigningKeyListError {
    /// The body is not the route's JSON shape.
    #[error("the signing key list is not the expected JSON: {0}")]
    Malformed(#[from] serde_json::Error),
    /// A key is not the base64 of an Ed25519 public key.
    #[error("signing key {0} is not an Ed25519 public key")]
    InvalidKey(SigningKeyId),
    /// A key names an algorithm this verifier does not implement.
    #[error("signing key {0} uses an algorithm this SDK does not implement")]
    UnknownAlgorithm(SigningKeyId),
}

/// The workspace's public signing keys, as the delivery service lists them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigningKeyList {
    keys: Vec<PublicSigningKey>,
}

#[derive(Deserialize)]
struct KeyListBody {
    items: Vec<KeyBody>,
}

#[derive(Deserialize)]
struct KeyBody {
    key_id: SigningKeyId,
    algorithm: String,
    public_key: String,
    #[serde(with = "time::serde::rfc3339::option")]
    valid_until: Option<OffsetDateTime>,
}

impl SigningKeyList {
    /// The algorithm every key of the list must use.
    const ED25519: &'static str = "ed25519";

    /// The list of a `GET /sdk/v1/signing-keys` body.
    ///
    /// # Errors
    ///
    /// [`SigningKeyListError`] when the body or one of its keys cannot be read; a list with one
    /// unreadable key is refused whole, so no key is silently missing from it.
    pub fn from_json(body: &[u8]) -> Result<Self, SigningKeyListError> {
        let body: KeyListBody = serde_json::from_slice(body)?;
        let keys = body
            .items
            .into_iter()
            .map(Self::read_key)
            .collect::<Result<_, _>>()?;
        Ok(Self { keys })
    }

    fn read_key(body: KeyBody) -> Result<PublicSigningKey, SigningKeyListError> {
        if body.algorithm != Self::ED25519 {
            return Err(SigningKeyListError::UnknownAlgorithm(body.key_id));
        }
        let key = STANDARD
            .decode(&body.public_key)
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok());
        let Some(key) = key else {
            return Err(SigningKeyListError::InvalidKey(body.key_id));
        };
        Ok(PublicSigningKey {
            id: body.key_id,
            key,
            valid_until: body.valid_until,
        })
    }

    /// The key the list holds under `id`.
    pub fn find(&self, id: &str) -> Option<&PublicSigningKey> {
        self.keys.iter().find(|key| key.id.as_str() == id)
    }

    /// The keys, in the order the service listed them.
    pub fn keys(&self) -> &[PublicSigningKey] {
        &self.keys
    }
}

/// Why a signed bundle is refused. Each check of [`verify_bundle`] has its own variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BundleVerificationError {
    /// The envelope names a key the key list does not hold.
    #[error("the bundle names a key the workspace does not hold")]
    UnknownKey,
    /// The key is retired and its grace period is over.
    #[error("the key that signed the bundle is no longer valid")]
    KeyNoLongerValid,
    /// A timestamp is missing or not normalized, or the payload is not a bundle.
    #[error("the bundle envelope is malformed")]
    MalformedEnvelope,
    /// The signature does not match the envelope.
    #[error("the bundle signature does not verify")]
    InvalidSignature,
    /// The bundle is past its expiry.
    #[error("the bundle has expired")]
    Expired,
    /// The bundle is validly signed but belongs to another workspace.
    #[error("the bundle belongs to another workspace")]
    OtherWorkspace,
    /// The bundle needs a higher SDK feature level than the verifier implements.
    #[error("the bundle needs SDK feature level {required_level}")]
    SdkTooOld {
        /// The minimum level the bundle states.
        required_level: u32,
    },
}

/// A bundle that passed [`verify_bundle`]: its envelope, exactly as signed, and its payload.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedBundle {
    envelope: SignedBundle,
    payload: BundlePayload,
}

impl VerifiedBundle {
    /// The envelope as it was signed, for the replica to persist and to send back nowhere.
    pub const fn envelope(&self) -> &SignedBundle {
        &self.envelope
    }

    /// The decoded payload.
    pub const fn payload(&self) -> &BundlePayload {
        &self.payload
    }

    /// The payload bytes the signature covers, which the evaluator's snapshot reads.
    pub fn payload_bytes(&self) -> &[u8] {
        &self.envelope.payload
    }

    /// The bundle's serial.
    pub const fn serial(&self) -> u64 {
        self.payload.serial
    }

    /// When the signature stops being acceptable.
    pub fn expires_at(&self) -> OffsetDateTime {
        self.envelope
            .expires_at
            .as_ref()
            .and_then(instant_of)
            .expect("a verified envelope has a representable expiry")
    }
}

/// The byte string a bundle signature covers, rebuilt from the envelope fields without any
/// protobuf encoder.
///
/// The layout is [`BUNDLE_SIGNING_CONTEXT`], then the byte length of `key_id` as a big-endian
/// `u32` and its bytes, then the seconds of `signed_at` as a big-endian `i64` and its nanos as a
/// big-endian `u32`, the same two for `expires_at`, and the byte length of `payload` as a
/// big-endian `u64` and the payload.
///
/// # Errors
///
/// [`BundleVerificationError::MalformedEnvelope`] when a `nanos` lies outside
/// `0..1_000_000_000`, or `key_id` is longer than a `u32` can count.
pub fn signing_input(
    payload: &[u8],
    key_id: &str,
    signed_at: &prost_types::Timestamp,
    expires_at: &prost_types::Timestamp,
) -> Result<Vec<u8>, BundleVerificationError> {
    let key_id_len =
        u32::try_from(key_id.len()).map_err(|_| BundleVerificationError::MalformedEnvelope)?;
    let mut input = Vec::with_capacity(
        BUNDLE_SIGNING_CONTEXT.len() + key_id.len() + payload.len() + 4 + 12 + 12 + 8,
    );
    input.extend_from_slice(BUNDLE_SIGNING_CONTEXT);
    input.extend_from_slice(&key_id_len.to_be_bytes());
    input.extend_from_slice(key_id.as_bytes());
    for at in [signed_at, expires_at] {
        let nanos = u32::try_from(at.nanos)
            .ok()
            .filter(|nanos| *nanos < 1_000_000_000)
            .ok_or(BundleVerificationError::MalformedEnvelope)?;
        input.extend_from_slice(&at.seconds.to_be_bytes());
        input.extend_from_slice(&nanos.to_be_bytes());
    }
    input.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    input.extend_from_slice(payload);
    Ok(input)
}

/// The instant of a wire timestamp; `None` when it is not normalized or out of range.
fn instant_of(at: &prost_types::Timestamp) -> Option<OffsetDateTime> {
    let nanos = u32::try_from(at.nanos)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)?;
    let total = i128::from(at.seconds) * 1_000_000_000 + i128::from(nanos);
    OffsetDateTime::from_unix_timestamp_nanos(total).ok()
}

/// `envelope` as a verified bundle of `workspace_id` at `now`, judged against `keys`, the public
/// keys of that workspace, by a verifier implementing `sdk_feature_level`.
///
/// The checks run in this order, each with its own error, as the control plane's reference
/// verifier runs them:
///
/// 1. `key_id` names a key in `keys`: [`BundleVerificationError::UnknownKey`].
/// 2. That key is valid at `now`: [`BundleVerificationError::KeyNoLongerValid`].
/// 3. Both timestamps are present and normalized: [`BundleVerificationError::MalformedEnvelope`].
/// 4. The Ed25519 signature over [`signing_input`] verifies:
///    [`BundleVerificationError::InvalidSignature`].
/// 5. `now` is before `expires_at`: [`BundleVerificationError::Expired`]; an `expires_at` outside
///    the representable range is [`BundleVerificationError::MalformedEnvelope`].
/// 6. The payload decodes as a bundle: [`BundleVerificationError::MalformedEnvelope`].
/// 7. Its `workspace_id` is `workspace_id`: [`BundleVerificationError::OtherWorkspace`].
/// 8. Its `min_sdk_feature_level` is at most `sdk_feature_level`:
///    [`BundleVerificationError::SdkTooOld`].
///
/// Expiry and the level are judged only after the signature, because `expires_at` and the
/// payload are untrusted until then.
///
/// # Errors
///
/// The [`BundleVerificationError`] of the first check that fails.
pub fn verify_bundle(
    envelope: &SignedBundle,
    workspace_id: &str,
    keys: &SigningKeyList,
    now: OffsetDateTime,
    sdk_feature_level: u32,
) -> Result<VerifiedBundle, BundleVerificationError> {
    let key = keys
        .find(&envelope.key_id)
        .ok_or(BundleVerificationError::UnknownKey)?;
    if !key.is_valid_at(now) {
        return Err(BundleVerificationError::KeyNoLongerValid);
    }
    let (Some(signed_at), Some(expires_at)) = (&envelope.signed_at, &envelope.expires_at) else {
        return Err(BundleVerificationError::MalformedEnvelope);
    };
    let input = signing_input(&envelope.payload, &envelope.key_id, signed_at, expires_at)?;
    let signature = Signature::from_slice(&envelope.signature)
        .map_err(|_| BundleVerificationError::InvalidSignature)?;
    key.key
        .verify_strict(&input, &signature)
        .map_err(|_| BundleVerificationError::InvalidSignature)?;
    let expires_at = instant_of(expires_at).ok_or(BundleVerificationError::MalformedEnvelope)?;
    if now >= expires_at {
        return Err(BundleVerificationError::Expired);
    }
    let payload = BundlePayload::decode(envelope.payload.as_slice())
        .map_err(|_| BundleVerificationError::MalformedEnvelope)?;
    if payload.workspace_id != workspace_id {
        return Err(BundleVerificationError::OtherWorkspace);
    }
    if payload.min_sdk_feature_level > sdk_feature_level {
        return Err(BundleVerificationError::SdkTooOld {
            required_level: payload.min_sdk_feature_level,
        });
    }
    Ok(VerifiedBundle {
        envelope: envelope.clone(),
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVE_KEY: &str = "6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";

    fn list(items: &str) -> Result<SigningKeyList, SigningKeyListError> {
        SigningKeyList::from_json(format!(r#"{{"items":[{items}]}}"#).as_bytes())
    }

    #[test]
    fn a_key_list_reads_ids_and_validity() {
        let keys = list(&format!(
            r#"{{"key_id":"a","algorithm":"ed25519","public_key":"{ACTIVE_KEY}","valid_until":null}},
               {{"key_id":"b","algorithm":"ed25519","public_key":"{ACTIVE_KEY}","valid_until":"2026-12-19T00:00:00Z"}}"#
        ))
        .unwrap();

        assert_eq!(keys.keys().len(), 2);
        let retired = keys.find("b").unwrap();
        let until = time::macros::datetime!(2026-12-19 00:00 UTC);
        assert!(retired.is_valid_at(until - time::Duration::nanoseconds(1)));
        assert!(!retired.is_valid_at(until));
        assert!(keys.find("a").unwrap().is_valid_at(until));
        assert!(keys.find("c").is_none());
    }

    #[test]
    fn a_key_list_with_an_unknown_algorithm_is_refused() {
        let error = list(&format!(
            r#"{{"key_id":"a","algorithm":"rsa","public_key":"{ACTIVE_KEY}","valid_until":null}}"#
        ))
        .unwrap_err();

        assert!(matches!(error, SigningKeyListError::UnknownAlgorithm(id) if id.as_str() == "a"));
    }

    #[test]
    fn a_key_list_with_a_short_key_is_refused() {
        let error =
            list(r#"{"key_id":"a","algorithm":"ed25519","public_key":"AAAA","valid_until":null}"#)
                .unwrap_err();

        assert!(matches!(error, SigningKeyListError::InvalidKey(id) if id.as_str() == "a"));
    }

    #[test]
    fn a_body_that_is_not_a_key_list_is_refused() {
        let error = SigningKeyList::from_json(b"[]").unwrap_err();

        assert!(matches!(error, SigningKeyListError::Malformed(_)));
    }
}
