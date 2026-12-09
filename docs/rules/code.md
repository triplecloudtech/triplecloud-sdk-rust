# Code

Binding rules for the code of this repository, for agents and contributors alike. Rust adds its own
in [`rust.md`](rust.md); testing lives in [`tests.md`](tests.md).

## Errors

- It is better to give an error than to use/calculate/show invalid data.

## Naming

Rules for every identifier; Rust adds its own in [`rust.md`](rust.md#naming).

- **A name gives an unambiguous understanding of its responsibility** — functions, types,
  components, constants, and variables alike.
- Name by responsibility and subject, not by the current implementation detail (key, mechanism,
  storage) — the detail can change and the name would then lie. Disambiguate similar things by
  subject, not by mechanism. An implementation detail belongs in a name only where it is literally
  that thing's responsibility at its layer.
- **A function is verb + object by default** — a verb (the action) plus the noun it acts on:
  `decode_cursor`, `parsePathname`. **NEVER** an adjective, participle, or state word in the
  object's place — the call site then names nothing (`ensure_staged`, `rebuildStale`). A form that
  `rust.md` names for a kind of function replaces this default for that kind.
  A test function states its case instead ([`tests.md`](tests.md)).
- **The verb MUST NOT lie about behavior.** `find` must not write, `restore` must not create.
- **A name a contract fixes keeps that contract's spelling** — a trait method, an entry point, a
  framework export, a wire field. It wins over every naming rule here.
- **Variables, parameters, props, and fields MUST be nouns** naming what the value _is_ — the type
  is already in the signature. One holding a function is named as a function (`sendInvite`). An
  adjective is allowed **only** as a qualifier on a noun (`openIssues`), **never** standalone.
  Banned as standalone names: `pending`, `staged`, `current`, `data`, `val`, `tmp`, `item`,
  `result`, `res`, `obj`. Collections take a plural noun.
- **Anything boolean MUST read as a predicate** — a variable, a field, a function: `is_expired`,
  `has_identity`, `isLive`.
- **A number with a unit names the unit as a suffix:** `duration_ms`, `HINT_OPEN_DELAY_MS`.
- **A keyed collection is `<value>By<key>`:** `traceById`, `spendByModel`.
- **No abbreviations** except domain-canonical ones (`id`, `url`, `dto`, `org`, `ws`). The same
  concept **MUST** share one name across the codebase; different concepts **MUST NOT** share one.
- **Acid test:** the name, read at the call site with its receiver and arguments, **MUST** be
  understandable without reading the body.

## Comments

Rules for every comment.

- A comment **MUST** add what the code cannot state itself: the reason for a decision, a non-obvious
  invariant, a trap, a cross-reference.
- **NEVER** restate the body in prose. If deleting the comment loses no information a reader could
  not get from the code, delete it.
- **Acid test:** a good comment answers a question that arises _after_ reading the code. One that
  answers "what does this line do" is noise.
- **Budget:** a comment on a non-public item is one or two lines. Go past that only for an invariant,
  a trap, or a decision whose alternative the code does not show. A doc comment on a public item is
  as long as its contract needs and not a line longer — a justification written for whoever reviews
  the change does not belong in the file the change lands in.
- A shared mechanism is documented **once** at its definition; call sites **MUST NOT** repeat the
  explanation.
- Never write the exact value of a constant into a comment: name the constant.
- `TODO` markers carry a severity: `TODO(low)`, `TODO(med)`, `TODO(high)`. Keep the prefix when
  adding one.
- Keep comments up to date with the code they describe.
- Never delete a `TODO` comment unless the change fully covers what it asks.
- Before finishing, re-read every comment the change added and delete the ones that fail the acid
  test or the budget. This pass is a separate step because a comment that restates the code is
  written far more easily than it is noticed afterwards.
