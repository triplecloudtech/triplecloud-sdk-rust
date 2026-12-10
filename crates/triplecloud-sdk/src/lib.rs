//! The SDK runtime: it keeps an agent replica on the current signed config bundle of
//! its environment and serves each LLM call the config that bundle decides.
//!
//! Decisions themselves are the `triplecloud-evaluator` crate's; this crate brings bundles in,
//! checks them, and applies them. The JSON test vectors under `test-vectors/` pin the parts every
//! port must reproduce.

pub mod decision;
pub mod delivery;
pub mod delta;
pub mod guards;
pub mod limits;
pub mod parameters;
pub mod pool;
pub mod runtime;
pub mod telemetry;
pub mod trace;
pub mod verification;
pub mod wire;
