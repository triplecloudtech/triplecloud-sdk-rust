//! Reads config bundles of the control plane and resolves configs from them.
//!
//! A bundle is a protobuf payload signed by the control plane. This crate turns the
//! bytes of a payload that has already been verified into typed configs and answers which config a
//! request is served. It does no I/O: it never touches files, the network, a clock or randomness, so
//! every caller gets the same answer from the same bytes. The JSON test vectors under
//! `test-vectors/` are the contract; this crate is one implementation of them.

pub mod bucketing;
pub mod context;
pub mod document;
pub mod evaluation;
pub mod snapshot;
pub mod ticket;
pub mod wire;

/// The SDK feature level this crate implements, on the scale of the control plane's
/// `SdkFeatureLevel`. A bundle whose `min_sdk_feature_level` is above it must be refused.
pub const IMPLEMENTED_FEATURE_LEVEL: u32 = 1;

#[cfg(test)]
mod tests {
    use super::IMPLEMENTED_FEATURE_LEVEL;

    #[test]
    fn implemented_feature_level_is_the_baseline() {
        assert_eq!(IMPLEMENTED_FEATURE_LEVEL, 1);
    }
}
