# Test vectors

The vectors here are the contract every TripleCloud SDK port runs. They are plain JSON, so a port
in any language reads them the same way. Changing an expected value changes the contract: do it
in this repository first, then in every port.

| File | What it pins |
| --- | --- |
| `resolve.json` | Reading a bundle payload into a snapshot, and resolving a config (live or pinned) from it. |
| `hash.json` | The unit a study hashes for a request context, and the slot a unit lands in. |
| `uniformity.json` | Generated ids of every unit type spread evenly over the slots. |
| `anti_shuffle.json` | Ramping an arm's slot range keeps every unit already in an arm in it. |
| `evaluate/studies.json` | Evaluating the configs a request names: versions, overrides and, per study, the unit, arm and reason. |
| `evaluate/tickets.json` | The session ticket: its exact bytes, its verification, and evaluating a session from it. |
| `verify/vectors.json` | Verifying a signed bundle: every check of the reference verifier, in order. |
| `delta/vectors.json` | Rebuilding a signed bundle from a delta against the payload a replica holds. |
| `runtime/units.json` | The unit ids the SDK runtime hands the evaluator (the trace id's text and the call sequence), and the hashed unit of an exposure. |

Later stories add files beside these; each file states its own format here.

## How a port runs a file

1. Read the file as JSON.
2. For each case, build the payload bytes (below), hand them to the port's snapshot reader, and
   compare the result with the case's `expect`.
3. Check every case and collect the failures with each case's `name`; fail once at the end. One
   bad case must not hide the others.
4. An unknown `bundle` id, a case that sets both or neither of two exclusive fields, or an
   unknown field is a failure of the runner, reported like any other.

The Rust runners live in `crates/triplecloud-evaluator/tests/`; `vectors.rs` runs `resolve.json`,
and each other section names its own.

## `resolve.json`

Top-level keys: `bundles`, `snapshot_cases`, `resolve_cases`.

### Bundles

`bundles` maps a bundle id to the bundle a runner encodes as a `BundlePayload`
(`proto/triplecloud/agent_config/v1/bundle.proto`). The id is only a name for cases to refer to.

| Field | Meaning |
| --- | --- |
| `serial`, `workspace_id`, `environment` | The payload fields of the same name. |
| `min_sdk_feature_level` | Optional; absent means 0. |
| `configs` | The configs, encoded in the order listed. |

A config has `name`, `version_id`, a document, and optional `pins`. A pin has `end_user_org_id`,
`version_id` and a document. Version ids are opaque strings here; a vector does not hash anything.

Exactly one of these gives a document's bytes:

- `document`: a JSON value, serialized to bytes by the runner.
- `document_text`: a string used as the bytes verbatim. Use it for text that is not valid JSON,
  and for numbers a double cannot hold, because serializing a parsed value would round them.

`configs` and `pins` are encoded in the order listed, so a vector can send them unsorted, or
repeat a name or an org id, as the wire format allows.

### Snapshot cases

Each case has `name`, `expect`, and exactly one source of bytes:

- `bundle`: the id of a bundle.
- `payload_hex`: the bytes as hexadecimal text, for payloads that no bundle can describe. The
  empty string is the empty payload.

`expect` is one of:

- The identity of the snapshot: `workspace_id`, `environment` and `serial`.
- `{ "error": kind }`, where kind is one of `undecodable`, `feature_level_too_high`,
  `duplicate_config`, `duplicate_pin`. A refused payload yields no snapshot.

The SDK implements feature level 1: a bundle with `min_sdk_feature_level` above 1 is refused.

### Resolve cases

Each case builds the snapshot of its `bundle` (which must be accepted) and resolves `config` for
`end_user_org_id`. Names and org ids match byte for byte, case-sensitive.

`end_user_org_id` is optional. Absent means the request has no org id. Present as `""` means the
empty string, which counts as no org id too: both are served the live version. A vector keeps the
two forms apart so a port proves it treats them alike.

`expect.outcome` is one of:

| Outcome | Meaning | Other fields |
| --- | --- | --- |
| `resolved` | The document served parses. | `version_id`, `is_pinned`, `parameters`, optional `parameter_text` |
| `invalid_document` | The document served is refused by the registry's shape rules or by a layer rule. | `version_id`, `is_pinned` |
| `not_in_bundle` | The bundle does not list the config. | none |

`version_id` is the version served and `is_pinned` says whether the request's org was pinned to
it. Only the request that would be served an invalid document sees `invalid_document`; a valid
pin is served although the live document is invalid, and the reverse.

The layer rules keep a layer exclusive: studies sharing a layer share a unit and a salt, the arms
of one study do not overlap, arms of different studies of one layer do not overlap, and a
parameter is overridden by the arms of studies of one layer only (the document's own `parameters`
do not count). Arms that only touch, `[0, 10)` and `[10, 20)`, do not overlap.

`parameters` is the full parameter map of the served document: a port compares the key set as well
as the values, after parsing each value as JSON. Numbers compare as IEEE-754 doubles, so `1` equals
`1.0`; exact equality, integers beyond 2^53 included, is checked only through `parameter_text`.

`parameter_text` is optional and maps a parameter name to the exact JSON text of its served value.
A port checks it besides `parameters`. It is there for numbers a double cannot hold, which a
port's JSON parser may round: a port must keep the text of such a value and compare it as text.
It is meaningful only for a document given as `document_text`: a document given as `document` is
serialized by the runner, and the text that produces differs from one language to another.

## `hash.json`

Top-level keys: `slot_cases`, `unit_cases`. The Rust runner is
`crates/triplecloud-evaluator/tests/bucketing_vectors.rs`. The expected values were produced by an
independent implementation (Python `hashlib`), never by the crate.

### The slot

A slot is the first 8 bytes, big-endian, of SHA-256 over this message, read as an unsigned 64-bit
number modulo 10,000 (`SLOT_COUNT`):

1. the ASCII bytes `triplecloud.evaluator.v1.slot`, then one `0x00` byte;
2. for each of salt, workspace id, unit wire name and unit id, in that order: its UTF-8 byte length
   as an unsigned 32-bit big-endian number, followed by its bytes.

The length is the number of bytes, not characters. The unit wire name is the unit's JSON name
(`end_user`, `end_user_org`, `session`, `trace`, `llm_request`), so one string used as two kinds of
unit lands in two slots. The hash is defined for empty strings, although a request context never
yields an empty unit id.

### Slot cases

Each case has `name`, `salt`, `workspace_id`, `unit`, `unit_id`, `digest_prefix_hex` and `slot`.
A port computes the slot of the four inputs and compares it with `slot`. `digest_prefix_hex` is the
first 8 bytes of the digest as lowercase hexadecimal: a port also checks it, so a wrong byte layout
shows up before the modulo hides it. It is 16 lowercase hexadecimal digits. The Rust reference
runner checks it only for consistency with `slot`, because the crate exposes no digest. The cases
cover non-ASCII text of 2, 3 and 4 bytes per character, empty fields, a 1,000-character id, every
unit with one id, and pairs that differ only by moving a byte between adjacent fields, which the
length prefixes keep apart.

### Unit cases

Each case has `name`, `context`, `unit`, `fallback` and `expect`.

- `context` is an object with any of `end_user_id`, `end_user_org_id`, `session_id` and `trace_id`
  as strings and `call_sequence` as a non-negative integer that fits 32 bits. A field that is absent
  or `""` is missing; `null` is not allowed.
- `unit` is the unit of the study; `fallback` is `{"exclude": true}` or `{"chain": [unit, ...]}`
  whose first unit is `unit`.
- `expect` is `{"unit": ..., "unit_id": ...}`, the unit selected and its id, or the string
  `"missing"` when the request is left out of the study.

The id of a unit is the context field of the same name (`end_user` takes `end_user_id`, and so on),
except `llm_request`: the trace id, `/`, and the decimal call sequence, missing if either part is.
Ids are used exactly as given. `exclude` tries only `unit`; a chain tries its units in the order
listed and takes the first the context has, which may be a later one than `unit`.

## `uniformity.json`

Keys: `salt`, `workspace_id`, `id_count`, `slot_count`, `statistic`, `chi_square_critical_value`,
`max_chi_square`, `units`.

For each entry of `units` (all five unit types, in `unit`), a port generates `id_count` ids by
replacing `{index}` in `id_template` with the decimal index `0` to `id_count - 1`, computes the slot
of each with the file's `salt` and `workspace_id` and that `unit`, and counts the ids per slot.
`expected` is `id_count / slot_count`. The `llm_request` template is a whole unit id (trace id,
`/`, call sequence), used as given.

The statistic is the chi-square `sum((observed - expected)^2 / expected)` over all slots. A port
passes when, for every unit:

- `sum((observed - expected)^2)` equals `sum_squared_deviation` exactly. It is an integer, so any
  language reproduces it; it pins the distribution, not just its quality.
- That sum divided by `expected` is at most `max_chi_square`, the 0.999 quantile (upper-tail
  p = 0.001) of the chi-square distribution with `slot_count - 1` degrees of freedom.
  `chi_square_critical_value` states how it was computed.

## `anti_shuffle.json`

Keys: `salt`, `workspace_id`, `unit`, `id_template`, `id_count`, `treatment_start`,
`control_start`, `steps`.

Ids are generated as in `uniformity.json`, from `id_template`. A step has a `width` and the two
arms are the slot ranges `[treatment_start, treatment_start + width)` (treatment) and
`[control_start, control_start + width)` (control); the steps ramp the width up. A port passes when,
for every step:

- the number of ids in treatment equals `treatment_count` and in control `control_count`;
- every id that was in an arm at the previous step is in the same arm at this step: a unit never
  moves between arms and never leaves one when an arm grows, it only joins from unassigned slots.

A port assigns the arms through the slot-ownership code its evaluation uses, not with range
arithmetic in the runner; otherwise a port that splits by weight would pass without being tested.
The two arms of a step never overlap; a runner reports a step whose arms do as a failure.

## `evaluate/`

`evaluate/studies.json` pins what one evaluation call decides. The Rust runner is
`crates/triplecloud-evaluator/tests/evaluate_vectors.rs`. The expected values were produced by an
independent implementation (Python `hashlib`), never by the crate.

Top-level keys: `bundles`, encoded as in [`resolve.json`](#bundles), and `cases`.

### Cases

Each case has `name`, `bundle` (which must be accepted), `configs`, `context` and `expect`.

- `configs` lists the config names the request evaluates, in order. A name may repeat and the list
  may be empty.
- `context` is the request context, as in the [unit cases](#unit-cases) of `hash.json`.
- `expect` has one entry per name of `configs`, in the same order, a repeated name answered each
  time.

A port evaluates each name as follows:

1. Resolve the config as a [resolve case](#resolve-cases) does, with the context's
   `end_user_org_id` as the org id.
2. In a resolved document, take every study in document order. A study whose layer holds an arm
   an earlier study of this document was `assigned` is `layer_taken`, before anything else: its
   unit is neither selected nor hashed. Otherwise select its unit as a unit case does. With no
   unit, the study is `unit_missing`. Otherwise compute the slot of the study's `salt`, the
   bundle's `workspace_id`, the unit selected and its id. No arm owning the slot is `no_arm`; else
   the study is `assigned` the arm that owns it. Taken layers are tracked per config answer: a
   repeated name or another config starts with every layer free.
3. The overrides are the document's `parameters` with the `parameters` of every assigned arm laid
   over them. The layer rules make the order irrelevant.

An entry of `expect` has `name`, the name requested, and `outcome`:

| Outcome | Other fields |
| --- | --- |
| `not_in_bundle` | none |
| `invalid_document` | `version_id`, `is_pinned` |
| `evaluated` | `version_id`, `is_pinned`, `overrides`, `studies`, optional `override_text` |

`overrides` compares like the `parameters` of a resolve case, and `override_text` like its
`parameter_text`. `studies` has one entry per study of the document served, in document order,
each with all of these keys:

| Key | Meaning |
| --- | --- |
| `study`, `layer` | The study's name and layer. |
| `unit` | The unit hashed, which a chain may take from past the study's own unit; `null` for `unit_missing` and `layer_taken`. |
| `arm` | The arm the request is in; `null` unless `reason` is `assigned`. |
| `reason` | `assigned`, `no_arm`, `unit_missing` or `layer_taken`. |

Only `assigned` takes a layer: `no_arm` and `unit_missing` leave it free for a later study.
`layer_taken` does not depend on where the study's own unit would have landed.

## `evaluate/tickets.json`

`evaluate/tickets.json` pins the session ticket: the exact string an evaluation issues, which
tickets it rejects, and what a session keeps from one. The Rust runner is
`crates/triplecloud-evaluator/tests/evaluate_vectors.rs`. The expected values were produced by an
independent implementation (Python `hmac`, `hashlib`, `base64`), never by the crate.

Top-level keys: `ticket_key_hex`, the 32-byte key every case signs and verifies with, as
hexadecimal; `bundles`, encoded as in [`resolve.json`](#bundles); and `cases`.

### Ticket cases

Each case has `name`, `bundle`, `configs` and `context` as an [evaluate case](#cases), at most one
of these, and `expect`:

- `ticket`: the ticket the session holds, used verbatim, malformed or not.
- `ticket_from`: the name of an earlier case whose `expect.ticket` the session holds. That case
  must expect a ticket.

With neither, the session holds no ticket. Every case passes the key; an evaluation without a key
is an `evaluate/studies.json` case, which issues no ticket and rejects none.

`expect` has `configs`, the entries an evaluate case's `expect` holds; `ticket`, the exact string
issued or `null`; and `is_ticket_rejected`.

### The ticket

Frozen studies: unit `session`, `end_user` or `end_user_org` (the study's own unit, whatever its
chain hashed). `trace` and `llm_request` studies are always evaluated by hash and never enter a
ticket.

`str(x)` = UTF-8 byte length as `u32` big-endian, then the bytes.

```
payload = 0x01                                  (format version)
        ‖ str(workspace_id) ‖ str(environment) ‖ str(session_id)
        ‖ serial                               (u64 big-endian: the bundle that started the session)
        ‖ entry count                          (u32 big-endian)
        ‖ entries, sorted by (config name bytes, study name bytes), no repeats; each:
            str(config_name) ‖ str(study_name)
            ‖ str(unit wire name, or "" when no unit was hashed)
            ‖ 0x00 (no arm) | 0x01 ‖ str(arm_name)
tag     = HMAC-SHA256(key, b"triplecloud.evaluator.v1.ticket\0" ‖ payload)
ticket  = base64url without padding (payload ‖ tag)
```

The sort compares UTF-8 bytes, not UTF-16 code units: `entries are sorted by UTF-8 bytes` has two
study names that sort the other way in UTF-16. A key is at least 32 bytes.

**Verification**, in this order: base64url decodes (no padding, and the unused bits of the last
character are zero), length ≥ 32 for the tag, tag verifies in constant time, then the payload
parses strictly (version 1, no trailing bytes, valid UTF-8, known unit names, flag 0/1, entries
strictly sorted), then workspace, environment and session id equal the bundle's and the context's.
Any failure: the ticket is ignored, `is_ticket_rejected` is true, and every study is evaluated by
hash. The empty string is a ticket like any other and is rejected. A ticket with a context that
has no `session_id` is rejected, and none is issued.

**Evaluating with a ticket.** Each config answer takes its studies in document order, reading the
ticket the call was given. A study takes its layer when it is `assigned`, `from_ticket` with an
arm, or `arm_gone`: a ticket entry holding an arm takes its layer whether the study still has that
arm or not.

1. A study whose layer an earlier study of this answer took is `layer_taken`, before anything
   else, with unit and arm `null`. A ticket entry it has stays as it was.
2. Otherwise a frozen study the ticket lists, by config name and study name, keeps the recorded
   unit, and its entry stays as it was:
   - with no arm recorded, it is `from_ticket` with arm `null`;
   - with an arm the study still has, it is `from_ticket` with that arm, whose current
     `parameters` are laid over the document's like an assigned arm's;
   - with an arm the study no longer has, it is `arm_gone` with arm `null` and adds nothing.
3. Otherwise a study is `layer_taken` when the ticket holds an arm in another study of the same
   layer of this document, whether the document still has that arm or not, even when that study
   comes later in the document. Otherwise it is evaluated as an evaluate case evaluates it.

So a study recorded `layer_taken` because the study holding its layer comes later in the document
is `from_ticket`, with unit and arm `null`, on the next turn.

**Issuing**, only when the context has a `session_id`: the ticket issued holds every entry of the
accepted ticket, configs not evaluated in this call, invalid or not in the bundle included, plus
one entry per frozen study the accepted ticket does not list: the unit hashed or none, and the arm
or none. A `layer_taken` or `unit_missing` study is recorded with no unit and no arm. A config
answered twice is recorded once; both answers read only the ticket the call was given. The serial
is the accepted ticket's, else the bundle's. With no entry at all, `ticket` is `null`.

## `verify/vectors.json` and `delta/vectors.json`

Both are made by a test in the control plane (`crates/trust-agent-config/tests/sdk_vectors.rs` in
trust) from its own signer and delta builder, and copied here byte for byte; they are never edited
by hand. Bytes are standard padded base64 of protobuf messages
(`proto/triplecloud/agent_config/v1/`). The Rust runner is
`crates/triplecloud-sdk/tests/verification_vectors.rs`.

`verify/vectors.json`: `workspace_id`, `sdk_feature_level`, `keys` (the `items` of
`GET /sdk/v1/signing-keys`) and `cases`. A case has `name`, `now` (RFC 3339), `bundle` (a
`SignedBundle`) and `expected`: `accepted`, with the payload's `serial`, or the first check that
fails (`unknown_key`, `key_no_longer_valid`, `malformed_envelope`, `invalid_signature`, `expired`,
`other_workspace`, `sdk_too_old`).

`delta/vectors.json`: `base_payload` (the payload bytes the replica holds) and `cases`. A case has
`name`, `delta` (a `BundleDelta`) and `expected`: `applied`, with `bundle` the rebuilt
`SignedBundle` compared byte for byte, or the error (`copy_outside_base`, `empty_edit`).

## `runtime/units.json`

Pins the canonical unit ids of the SDK runtime, which M2 hashes as given. The Rust runner is
`crates/triplecloud-sdk/tests/runtime_vectors.rs`. The slots were computed by an independent
implementation (Python `hashlib`), never by the crate.

Top-level keys: `workspace_id`, `config`, `document` (the JSON document of `config` in a bundle of
that workspace), `trace_id_bytes_cases`, `trace_id_hex_cases`, `call_cases` and `exposure_cases`.

- A `trace_id_bytes_cases` case has `name`, `bytes` (the 16 bytes of an OpenTelemetry trace id) and
  `expect`: `{"unit_id": ...}`, the trace id as a unit id, or `"invalid"` for the all-zero id.
- A `trace_id_hex_cases` case has `name`, `hex` (a trace id as text) and `expect`: the unit id, or
  `"malformed"` for text that is not 32 hexadecimal digits, or `"invalid"`. A port that takes trace
  ids only as bytes or numbers skips these.
- A `call_cases` case has `name`, `trace_id_bytes`, and `calls`: the LLM calls of that one trace,
  in the order they begin. Each has `call_sequence`, `unit_id` (the `llm_request` unit id of the
  call), `slot` and `arm`, what the document's study assigns the call.

A trace id is written as 32 lowercase hexadecimal digits, whatever case it arrived in. The calls
of a trace are numbered from 0 in the order they begin, by every caller that joins the trace's
scope.

An `exposure_cases` case has `name`, `workspace_id`, `unit` (a unit's wire name), `unit_id` and
`context_id`: the `feature_flag.context.id` of an exposure, the lowercase hex SHA-256 of the UTF-8
text `<workspace_id>:<unit>:<unit_id>`.
