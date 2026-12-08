//! Puts a unit in a slot.
//!
//! The slot is a function of the study's salt, the workspace, the kind of unit and its id, so one
//! unit always lands in the same slot of the same study, and one string used as two kinds of unit
//! lands in two slots. `test-vectors/hash.json` pins the layout byte for byte.

use sha2::{Digest, Sha256};

use crate::document::{SLOT_COUNT, StudyUnit};

/// What the hashed message starts with: the ASCII name of the hash, then a zero byte.
pub const SLOT_HASH_DOMAIN: &[u8] = b"triplecloud.evaluator.v1.slot\0";

/// The slot of a unit, in `0..SLOT_COUNT`.
///
/// It is the first 8 bytes, big-endian, of SHA-256 over [`SLOT_HASH_DOMAIN`] and then, for the salt,
/// the workspace id, the wire name of the unit and the unit id, the UTF-8 byte length as a
/// big-endian `u32` followed by the bytes, taken modulo `SLOT_COUNT`. The empty string hashes like
/// any other; the context never yields an empty id.
pub fn compute_slot(salt: &str, workspace_id: &str, unit: StudyUnit, unit_id: &str) -> u32 {
    let mut hasher = Sha256::new();
    hasher.update(SLOT_HASH_DOMAIN);
    for field in [salt, workspace_id, unit.as_str(), unit_id] {
        // A field over u32::MAX bytes is a 4 GiB id, which no context the SDK accepts can hold.
        let length = u32::try_from(field.len()).expect("a hashed field is shorter than 4 GiB");
        hasher.update(length.to_be_bytes());
        hasher.update(field.as_bytes());
    }
    let digest = hasher.finalize();
    let mut prefix = [0_u8; 8];
    prefix.copy_from_slice(&digest[..8]);
    let slot = u64::from_be_bytes(prefix) % u64::from(SLOT_COUNT);
    u32::try_from(slot).expect("a remainder below SLOT_COUNT fits in u32")
}

#[cfg(test)]
mod tests {
    use super::compute_slot;
    use crate::document::{SLOT_COUNT, StudyUnit};

    #[test]
    fn slot_is_below_the_slot_count() {
        for unit_id in [
            "",
            "a",
            "user-42",
            "\u{7528}\u{6237}",
            "x".repeat(5000).as_str(),
        ] {
            let slot = compute_slot("salt", "ws", StudyUnit::Trace, unit_id);
            assert!(slot < SLOT_COUNT, "{unit_id:?} gave {slot}");
        }
    }

    // Computed by an independent Python `hashlib` script; see `test-vectors/hash.json`.
    #[test]
    fn slot_matches_a_hand_checked_literal() {
        let slot = compute_slot("checkout-v1", "ws_123", StudyUnit::EndUser, "user-42");
        assert_eq!(slot, 1483);
    }

    #[test]
    fn moving_a_byte_between_adjacent_fields_changes_the_slot() {
        let first_slot = compute_slot("ab", "c", StudyUnit::EndUser, "u1");
        let second_slot = compute_slot("a", "bc", StudyUnit::EndUser, "u1");
        assert_eq!((first_slot, second_slot), (6348, 2346));
    }
}
