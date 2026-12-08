# Rust

Binding rules for the Rust code under `crates/`, for agents and contributors alike. The rules of the
repository as a whole live in [`AGENTS.md`](../../AGENTS.md); testing lives in
[`tests.md`](tests.md). This file is only about the language.

The lints are set once, in `[workspace.lints]` of the root `Cargo.toml`, and CI denies every
warning — so `missing_docs`, `unreachable_pub` and the clippy `pedantic`/`nursery` sets are hard
errors, and `unsafe` does not compile.

## Core principles

- The main principle when writing code is separation of responsibility: every type, function and
  module has one.
- Correctness over cleverness; clarity over brevity.
- No code beyond what the task requires.
- Maximize reuse (DRY) _after_ responsibility is separated, never before.
- Before adding a method, a struct, or a mechanism, look for the one the same trait or module
  already has for that job and use it. A parallel mechanism for the same job is a defect.

## Naming

The shared naming rules are in [`code.md`](code.md#naming). The forms below
replace verb + object for their kind. A trait method and `main` keep the name their contract fixes.

- **Prefixes:** constructors are `new`, `with_<thing>`, `from_<source>`; a conversion is `as_`
  (cheap, borrows), `to_` (costly), `into_` (consumes `self`); a getter is named after what it
  returns, never `get_` (`scope()`), its setter `set_<field>`; iterators are `iter`, `iter_mut`,
  `into_iter`. Clippy rejects a prefix taking the wrong receiver; the getter rule has no lint.
- **The receiver can be the object.** A `self` method is a bare verb when the verb acts on the
  receiver as a whole (`invite.revoke()`) or is the one responsibility the type is named after
  (`verifier.verify(token)` on `AccessTokenVerifier`) — and only while the type has no second
  method with that verb. A verb acting on what the receiver holds or finds names it; a function
  without `self` always names its object.
- **Builder setters** are named after the setting they set. `try_<verb>` is the fallible form of
  `<verb>`.

## Documentation

`missing_docs` is denied, so every public item carries a doc comment. Write it as a contract. The
rules for every comment are in [`code.md`](code.md#comments).

- A doc comment on a `pub` item states **guarantees, errors, and invariants**, not a trace of the
  implementation. A method whose body is self-evident needs one line, not a paragraph.
- Document what the caller cannot see: what happens under concurrency, what is _not_ durable yet,
  what is validated later rather than here, what a returned empty value actually means.
- `missing_errors_doc` and `missing_panics_doc` are allowed at the lint level, but an `# Errors`
  section is still expected wherever the failure modes are not obvious from the error type alone.
- `# Arguments` / `# Returns` blocks are required only when a name or signature is genuinely
  ambiguous; do not pad self-evident parameters.
- Include a doc example for a public entry point whose usage is not obvious from its signature.
  Doc examples are compiled — keep them building.

## Type system

- **MUST** leverage the type system to prevent bugs at compile time.
- Use newtypes to distinguish semantically different values of the same underlying type
  (`TraceId`, `SpanId`). A raw `String` identifier crossing an API boundary is a defect.
- Prefer `Option<T>` over sentinel values; prefer an enum over a bool pair when the states are not
  independent.
- **A `match` over an enum names every variant.** Listing them is what turns a new variant into a
  compile error at every site that has to answer for it; a `_` arm turns that into silence, and the
  site keeps answering the old way. Use `_` only where the variants cannot be listed — a
  `#[non_exhaustive]` type from a dependency — and say why in a comment.
- Make fields private by default; expose accessors. Prefer `const fn` accessors where possible —
  clippy's `nursery` set asks for it.
- Derive `Debug`, `Clone`, `PartialEq` where appropriate; `Default` only when a sensible default
  exists.
- Use the builder pattern (`with_*`) for optional construction parameters, returning `Result` when
  the value is validated and `Self` when it is not.
- Group a struct's declaration with its `impl`.
- A component's configuration struct lives in the module of the component it configures, next to
  it. A config declared in the module that merely _holds_ the component drifts away from the type
  whose behavior it describes.
- Domain structures and value objects are always in a consistent state.
- Never place logic inside a DTO. DTOs are only data carriers.

## Error handling

- **NEVER** use `.unwrap()` outside tests. `.expect()` only for an invariant violation, with a
  message naming the invariant.
- **NEVER** use `panic!`, `todo!`, or `unimplemented!`; propagate errors to the caller via `Result`.
- **MUST** use `Result<T, E>` for fallible operations and propagate with `?`.
- `thiserror` for a library's error type; `anyhow` with `.context()` saying what was being done
  for startup code: binaries, bootstrap, configuration.
- An error type that drives control flow exposes that decision as a method (`is_retryable`,
  `is_conflict`), not force callers to match on variants.

## Function design

- Keep functions focused on a single responsibility. A function clippy flags as too long or too
  complex wants splitting.
- Prefer borrowing (`&T`, `&mut T`) over ownership when possible.
- Limit parameters to 5; past that, use a config struct.
- Return early to reduce nesting.
- Use iterators and combinators over explicit loops where clearer; `enumerate()` over a manual
  counter.
- **No methods on production types just for tests.** A test that needs a different value
  configures it through the type's own configuration; a second, test-only way to set the same
  field is the parallel mechanism this file forbids. An exception needs an explicit agreement and
  a comment saying why the configuration path could not carry it.
- **A function belongs to the type whose behavior it implements.** A helper called only from the
  methods of one type is an associated function of that type (`fn name(..)` inside its `impl`,
  without `self` when it needs none) — never a free function beside it. A free function is allowed
  only when no single type owns it — it serves several types of the module, or it is a
  module-level conversion with no subject of its own — and its doc comment names the types it
  serves.

## Async and concurrency

- Do not block the executor: no synchronous I/O and no long CPU work in an async fn — offload it
  to the runtime's blocking pool.
- **Do not hold a lock across an `.await`.** Take the value out from under the guard first.
- `std::sync` locks are for short synchronous critical sections; `tokio::sync` locks are for
  sections that span an await point. Pick by that rule, not by habit. Prefer `RwLock` or a
  lock-free structure where reads dominate, and channels for message passing.
- Public types crossing task boundaries need `Send + Sync` bounds; state them rather than relying
  on inference through a `dyn` type.

## Memory and performance

- Avoid unnecessary allocations; prefer `&str` over `String` and slices over `Vec` in signatures.
- Use `Cow<'_, str>` when ownership is conditionally needed.
- Use `Vec::with_capacity` / `HashMap::with_capacity` when the size is known.
- `.clone()` is explicit and deliberate: cloning an `Arc` is cheap and fine, a hidden clone of a
  whole value inside a closure or an iterator is not.

### Cost is justified on its own, never against a neighbor

- Added work — a loop, a pass, an allocation, a copy — **MUST** be justified by what it buys,
  never by what it is smaller than. "Negligible next to the sort", "noise against the network
  call", "there are already two allocations per element" are **NOT** justifications: they pass for
  any addition whatsoever, so they gate nothing, and the service pays CPU and memory for every one
  of them.
- If the same result is available at a lower complexity, take the lower one and move the
  expensive form onto the failing path, where it is paid for by a request that is already lost.
- **One pass is the default.** Build a result in a single pass over a collection; a second pass
  over the same data lives only with a comment naming what one pass cannot produce — an order the
  merged pass would decide by visit order, a value the next pass needs whole. Readability is such
  a reason and is written down as one; "it is only one more pass" is not a reason at all.
- **Acid test:** if the sentence defending the code contains "compared to", "on the background
  of", "anyway", or "one more won't matter", it is not an argument. Replace it with "costs X per
  element, buys Y, and Y is not available cheaper" — or make it cheaper.

## Imports and dependencies

- **MUST** avoid wildcard imports except in test modules (`use super::*`) and preludes.
- Inside a crate, import an item by the path of the module that owns it, never by a short path
  re-exported from `lib.rs`: the path is what shows which layer the importing module depends on.
- Import grouping is `StdExternalCrate`, sorted by nightly rustfmt — do not hand-order imports.
- A new dependency carries a version constraint and a reason in `Cargo.toml`; prefer the standard
  library or an existing dependency first.
- `cargo deny` runs in CI — a dependency with a live advisory or a license
  outside `deny.toml` does not land.

## Security

- **NEVER** store secrets, API keys, or passwords in code. They come from the environment —
  locally from `.env`, which git ignores.
- **NEVER** log sensitive information (passwords, tokens, PII).

## Style

- **NEVER** use emoji, or Unicode that emulates emoji (e.g., ✓, ✗). The only exception is a test of
  multibyte handling.
