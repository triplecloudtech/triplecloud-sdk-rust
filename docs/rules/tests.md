# Tests

Rules every test in this repository follows. Read this file before touching a test.

## Coverage of a change

Build the coverage map of a change before calling it done:

```text
changed behavior -> possible failure -> test layer -> concrete test
```

- **A behavior change ships with a test on the matching layer** — added or updated in the same
  change. The test's job is to guarantee the behavior works, so cover the case matrix — the happy
  path, the boundaries, and the failure path — not only the case that prompted the change. Cases
  on the cheapest layer that holds them cost little; err toward more of them.
- **A boundary is any input with an ordered domain or a limit.** Each gets three cases — below,
  at, above. Degenerate input gets its own: empty, zero, one, many, duplicates, null or missing
  fields.
- **The failure path is behavior, not an extra.** "Better to give an error than invalid data"
  ([`code.md`](code.md#errors)) is testable: assert what the caller sees when a dependency errors, returns
  empty, or carries a failed domain state — on the layer that owns the reaction.
- **Every bug fix carries a regression test** that fails without the fix.
- **A behavior-preserving refactor needs no new tests**, but the existing coverage of what it
  touches is identified.
- **A test guarantees nothing until it has been seen red.** Run a new test against the pre-change
  code (stash the fix, or invert the condition under test) and watch it fail before trusting its
  green — an always-green test is coverage on paper only.
- Judge what a test covers by the branches it exercises, not by the assert going green — an
  assert can pass while the interesting branch was never entered. Nothing measures this for you
  (no coverage tool runs in CI), so the branches are counted by reading: list the branches of the
  changed function, find the case entering each. Every changed branch and error path is covered,
  or its omission is justified.

## Oracles

- **No tautologies:** an expected value is stated literally or comes from the documented
  contract — never produced by the computation under test or its helpers. Importing a production
  constant into the expectation is fine — that constant is the contract; re-running the
  production function to compute `expected` is not. Arrange code may use production builders;
  assertions about the result stay independent of them.
- **Prove the fixture reaches the condition under test** when that is not obvious: that a window
  really closed, that a limit was really crossed, that a filter really excluded a row.
- Assert a count or non-emptiness before inspecting results — never guard an assertion behind an
  emptiness check.
- Compare unordered results after canonicalization, unless the order is the contract; when it is,
  assert the whole order.
- **An error is asserted by its type, never by its message text.**
- **Fixed time.** Timestamps in fixtures and expectations are fixed constants, never a clock read —
  except when "relative to now" is itself the behavior under test. Even then the expectation
  compares against the same instant the fixture data is anchored to, never a fresh clock read: a
  fixture anchor is frozen when its module loads, so a live read silently adds the run's uptime to
  every distance and the test's margin decides whether it fails.

## Writing

- **The name states the case unambiguously.** Don't list cases the test doesn't implement. When
  the behavior under test fires implicitly (an effect, a subscription, a callback, a timer, a
  background task), name the trigger — in the test name or a one-line comment — so the reader
  knows what actually starts the scenario.
- Follow Arrange-Act-Assert as a logical structure; no heading comments when the phases are
  obvious.
- A comment says why a case matters, a non-obvious trigger, or a previous regression — never
  narrates the test body.
- **Table-driven where cases repeat**; merge trivial cases into one test when separate tests add
  ceremony, not clarity.
- A shared helper cuts setup duplication without hiding the inputs and outputs that make the case
  meaningful.
- Do not commit commented-out tests.

## Determinism

- A real sleep never decides correctness or ordering: wait for the condition itself, with a
  bounded timeout that fails with a diagnostic. A test that can hang forever is broken.
- **A flaky test is a defect, not background noise.** Fix the cause — a race in the wait, order
  dependence, live time, shared state — instead of adding one more wait. A test made green by a
  retry is still red.

## Disabled tests

- **A disabled test is not coverage.** A skip or an ignore lives forever and reads as "covered" on
  the map, so it carries its reason and the condition for lifting it in a comment next to it; in
  review, count a skipped case as a gap.
- When the infrastructure a required test needs is unavailable, say which test command was not
  run — never report the suite as passing.

## Reviewing tests

- First build the [coverage map](#coverage-of-a-change) of the change under review. The map alone
  reveals the gaps and the real duplicates.
- **A duplicate is two tests that break from the same commit.** If breaking them takes two
  different commits (one in the pure rule, one in the wiring), they are not duplicates —
  similar-looking assertions across layers are expected.
- Delete a test that asserts the implementation rather than behavior (it breaks on refactors, not
  on bugs), or one so mocked-over that it only verifies its own mocks, or a same-commit duplicate.
  Everything else errs toward keeping: lost coverage costs more than a redundant-looking assert.
- Cost is asymmetric across layers: a unit test is cheap to add and run; a test that needs a
  browser or a container is not. Weigh whether a new slow test earns its runtime — but deleting
  existing coverage is judged by the rules above, not by runtime.
