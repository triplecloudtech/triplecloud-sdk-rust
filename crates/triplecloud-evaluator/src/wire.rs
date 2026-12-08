//! The protobuf wire types of a config bundle, generated from `proto/` at build time.
//!
//! The `.proto` file is a copy of the control plane's and holds the contract of every field.

// The generated code follows prost's conventions, not this repository's lint and doc rules.
#[allow(missing_docs, unreachable_pub, clippy::pedantic, clippy::nursery)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/triplecloud.agent_config.v1.rs"));
}

pub use generated::{BundlePayload, ConfigOverrides, PinnedOverrides, SignedBundle};

/// The text of the `.proto` file the wire types are generated from, byte for byte, so that a
/// consumer holding its own copy can check that both have the same bytes.
// The same path `build.rs` compiles.
pub const BUNDLE_PROTO: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../proto/triplecloud/agent_config/v1/bundle.proto"
));

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::{BUNDLE_PROTO, BundlePayload, ConfigOverrides, PinnedOverrides};

    #[test]
    fn the_bundle_proto_text_is_the_file_the_types_are_generated_from() {
        assert!(BUNDLE_PROTO.contains("message BundlePayload"));
        assert!(BUNDLE_PROTO.contains("package triplecloud.agent_config.v1;"));
    }

    #[test]
    fn wire_payload_round_trips_through_its_bytes() {
        let payload = BundlePayload {
            serial: 7,
            workspace_id: "2f6c1a52-3a43-4c47-9d4c-6f1f6d6b1a10".to_owned(),
            environment: "prod".to_owned(),
            compiled_at: Some(prost_types::Timestamp {
                seconds: 1_765_000_000,
                nanos: 500,
            }),
            configs: vec![ConfigOverrides {
                name: "support-agent".to_owned(),
                version_id: "a".repeat(64),
                document: br#"{"parameters":{},"studies":[]}"#.to_vec(),
                pins: vec![PinnedOverrides {
                    end_user_org_id: "acme".to_owned(),
                    version_id: "b".repeat(64),
                    document: br#"{"parameters":{},"studies":[]}"#.to_vec(),
                }],
            }],
            poll_interval: Some(prost_types::Duration {
                seconds: 30,
                nanos: 0,
            }),
            min_sdk_feature_level: 1,
        };

        let decoded = BundlePayload::decode(payload.encode_to_vec().as_slice())
            .expect("a payload that was just encoded decodes");

        assert_eq!(decoded, payload);
    }
}
