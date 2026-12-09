//! Generates the Rust types of the bundle contract from `proto/`.
//!
//! The `.proto` file is parsed by `protox`, a pure Rust compiler, and its descriptors go straight to
//! `prost-build`. No `protoc` binary is involved, so the crate builds on a machine and in a
//! container that have none.

use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let proto = root.join("triplecloud/agent_config/v1/bundle.proto");
    println!("cargo:rerun-if-changed={}", proto.display());
    // `wire::BUNDLE_PROTO` includes the text of this same file.
    println!("cargo:rustc-env=BUNDLE_PROTO_PATH={}", proto.display());

    let descriptors = protox::compile([&proto], [&root])?;
    prost_build::Config::new().compile_fds(descriptors)?;
    Ok(())
}
