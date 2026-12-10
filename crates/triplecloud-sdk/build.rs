//! Generates the Rust types of the delivery contract from `proto/`.
//!
//! The bundle messages `delivery.proto` imports are not generated again: they map to the
//! evaluator crate's, so a `SignedBundle` read off a poll is the type the evaluator reads.

use std::path::Path;

const BUNDLE_MESSAGES: [&str; 4] = [
    "BundlePayload",
    "ConfigOverrides",
    "PinnedOverrides",
    "SignedBundle",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let proto = root.join("triplecloud/agent_config/v1/delivery.proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    println!(
        "cargo:rerun-if-changed={}",
        root.join("triplecloud/agent_config/v1/bundle.proto")
            .display()
    );
    // `wire::DELIVERY_PROTO` includes the text of this same file.
    println!("cargo:rustc-env=DELIVERY_PROTO_PATH={}", proto.display());

    let descriptors = protox::compile([&proto], [&root])?;
    let mut config = prost_build::Config::new();
    for message in BUNDLE_MESSAGES {
        config.extern_path(
            format!(".triplecloud.agent_config.v1.{message}"),
            format!("::triplecloud_evaluator::wire::{message}"),
        );
    }
    config.compile_fds(descriptors)?;
    Ok(())
}
