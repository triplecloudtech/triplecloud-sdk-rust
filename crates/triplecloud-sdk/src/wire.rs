//! The protobuf wire types of bundle delivery, generated from `proto/` at build time.
//!
//! The `.proto` file is a copy of the control plane's and holds the contract of every field. The
//! bundle messages it imports are the evaluator crate's types.

// The generated code follows prost's conventions, not this repository's lint and doc rules.
#[allow(missing_docs, unreachable_pub, clippy::pedantic, clippy::nursery)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/triplecloud.agent_config.v1.rs"));
}

pub use generated::{
    BundleDelta, DeltaBundle, FullBundle, KillCommand, KillSeverity, KillTarget, NoBundle,
    NotModified, PayloadCopy, PayloadEdit, PayloadInsert, PollRequest, PollResponse, SdkTooOld,
    payload_edit, poll_response,
};
pub use triplecloud_evaluator::wire::{BundlePayload, SignedBundle};

/// The text of the `.proto` file the delivery types are generated from, byte for byte, so that a
/// consumer holding its own copy can check that both have the same bytes.
pub const DELIVERY_PROTO: &str = include_str!(env!("DELIVERY_PROTO_PATH"));

#[cfg(test)]
mod tests {
    use super::DELIVERY_PROTO;

    #[test]
    fn delivery_proto_is_the_text_the_types_come_from() {
        assert!(DELIVERY_PROTO.contains("message PollResponse"));
        assert!(DELIVERY_PROTO.contains("package triplecloud.agent_config.v1;"));
    }
}
