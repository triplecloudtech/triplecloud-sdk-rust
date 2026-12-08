# AGENTS.md

Rules for AI agents (Claude Code, Gemini Code Assist, etc.) working in this repository. The rules
for code live in [`docs/rules/`](docs/rules): [`code.md`](docs/rules/code.md) for every change,
[`rust.md`](docs/rules/rust.md) for Rust, [`tests.md`](docs/rules/tests.md) for tests. Read them
before touching code.

## General

- Do what has been asked; nothing more, nothing less.
- All code, docs, comments and strings in English. Every file ends with a single trailing newline.
- Create a file only when the goal cannot be reached without it; prefer editing an existing one.
  Never create a documentation file (`*.md`, a README) unless asked.
- Create a branch, a commit or a PR only on an explicit instruction. A commit message carries no
  attribution line. Never commit commented-out code, debug output or credentials.

## Contracts

- The evaluator crate does no I/O: nothing in its `src` touches files, the network, clocks or
  randomness. Tests may read `test-vectors/`.
- `test-vectors/` is the contract every SDK port runs. Changing an expected value is a contract
  change and needs the same change in every port.
- `proto/` is a copy of the control plane's and is never edited here. A change to the wire is
  made in the control plane first, then copied byte for byte.

## Before finishing

- Run `cargo +nightly fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features
  -- -D warnings` and the tests of the crate you changed.
- Report which test commands ran and which did not. Never claim a pass without running it.
