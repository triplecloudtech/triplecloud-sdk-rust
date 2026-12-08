# triplecloud-sdk-rust

The public Rust SDK repository of TripleCloud. Its `triplecloud-evaluator` crate reads the config
bundles that the TripleCloud control plane signs and resolves a config from them, with no I/O.

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo +nightly fmt --all
cargo deny check
```
