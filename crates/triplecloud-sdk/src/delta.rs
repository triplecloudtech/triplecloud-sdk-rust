//! Rebuilding a signed bundle from a delta against the payload a replica holds.

use crate::wire::{BundleDelta, PayloadCopy, SignedBundle, payload_edit};

/// A delta that cannot be applied; the replica discards it and polls with an empty `ETag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BundleDeltaError {
    /// A copy edit names a range that does not lie inside the base payload.
    #[error("a copy edit reaches outside the base payload")]
    CopyOutsideBase,
    /// An edit has neither a copy nor an insert.
    #[error("an edit names neither a copy nor an insert")]
    EmptyEdit,
}

/// The `SignedBundle` the edits of `delta` rebuild from `base_payload`, not yet verified.
///
/// The caller first checks that `delta.base_serial` is the serial of `base_payload`, and verifies
/// the result before holding it; on any failure it polls again with an empty `ETag`.
///
/// # Errors
///
/// [`BundleDeltaError`] when an edit is empty or copies outside `base_payload`.
pub fn apply_bundle_delta(
    base_payload: &[u8],
    delta: &BundleDelta,
) -> Result<SignedBundle, BundleDeltaError> {
    let mut payload = Vec::new();
    for edit in &delta.edits {
        match edit.edit.as_ref().ok_or(BundleDeltaError::EmptyEdit)? {
            payload_edit::Edit::Copy(copy) => {
                payload.extend_from_slice(base_range(base_payload, copy)?);
            }
            payload_edit::Edit::Insert(insert) => payload.extend_from_slice(&insert.bytes),
        }
    }
    Ok(SignedBundle {
        payload,
        key_id: delta.key_id.clone(),
        signed_at: delta.signed_at,
        expires_at: delta.expires_at,
        signature: delta.signature.clone(),
    })
}

/// The bytes of `base` a copy edit names, which must lie wholly inside it.
fn base_range<'a>(base: &'a [u8], copy: &PayloadCopy) -> Result<&'a [u8], BundleDeltaError> {
    let offset = usize::try_from(copy.offset).map_err(|_| BundleDeltaError::CopyOutsideBase)?;
    let length = usize::try_from(copy.length).map_err(|_| BundleDeltaError::CopyOutsideBase)?;
    let end = offset
        .checked_add(length)
        .ok_or(BundleDeltaError::CopyOutsideBase)?;
    base.get(offset..end)
        .ok_or(BundleDeltaError::CopyOutsideBase)
}
