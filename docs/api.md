# OSR 0.2 HTTP API

JSON is UTF-8. IDs are UUIDv4. SHA256 values are lowercase hex. Application errors contain `{"error":"..."}` with these statuses:

| Status | Meaning |
| --- | --- |
| 400 | Invalid input, or a reference to a record that you cannot read |
| 401 | An API key is missing, or is not valid |
| 403 | Your account does not have this right |
| 404 | No such record, or it is private to someone else: nothing tells which |
| 409 | Conflict with what is stored: another retry, a record that is used, or one that cannot change |
| 410 | A public record that was withdrawn. `reason` says why |
| 413 | Storage quota reached, or a result that needs the bulk API |
| 500 | Internal failure |

Axum extraction errors use text responses: invalid query fields return 400; JSON that does not match a request type returns 422. Query parameters and typed collection/cache/source-link fields reject unknown names; extensible scientific metadata belongs in metadata/data/locator objects. Records have no edit operation; create a correction with `supersedes_id`.

`GET /` and `GET /health` check the connection to the database, and need no key. They return `{"status":"ok","version":"0.2.0"}`, or HTTP 503 when the database is unavailable.

The public server is planned at `https://malo.cs-campus.fr/osr/`, where the paths below start with `/osr`.

## Accounts and keys

Without a key, a request reads public data only. Every write needs a key, sent as `Authorization: Bearer osr_key_...`. The operator issues the first one, see [deployment](deployment.md#accounts-and-keys). A key that is wrong, expired or revoked gives 401 on every route, and never falls back to anonymous access. Send keys over HTTPS only.

| Request | Answer |
| --- | --- |
| `GET /account` | Your account: id, public name, role, `used_bytes`, `quota_bytes`, and the ID of the key in use |
| `GET /keys` | Your keys, with their label, dates, and the key that created them. Never the keys themselves |
| `POST /keys` | A new key, from an optional `label` and `expires_at`. **`key` is shown only in this answer** |
| `DELETE /keys/{id}` | Revoke one of your keys, which stops working at once, even for an upload in progress |

A key that expires can only create keys that expire before it. An account has at most 50 valid keys.

## Who can read a record

**What you upload is meant to be public.** You can read it, search it, reuse it and refer to it at once. Everyone else sees it when a moderator has approved it, and cannot find out that it exists before. You have nothing more to do. By uploading, you accept the licence [CC-BY-4.0](#publication) and confirm that you have the right to publish the data.

Add `?private=true` to keep something for yourself. All the requests that store something take it: `POST` to `/artifacts`, `/uploads`, `/collections`, `/shots` and `/{resource}`. You can [ask for its publication](#publishing-private-records) later.

Every record and list item has an `access` object:

```json
"access": {"state": "pending", "contributor": "Public name", "published_at": null}
```

| State | Who can read the record |
| --- | --- |
| `private` | Its owner |
| `pending` | Its owner, until a moderator reviews it. Then it is part of the request `request_id`, which the moderators can read, and it is frozen: its owner cannot delete it, nor complete it |
| `public` | Everyone. `published_at` is the date of the approval, and `approved_by_contributor` is true if its contributor approved it as a moderator |

Moderation is only for publishing. It is not needed to upload or use your own data.

`contributor` is the public name of the account that uploaded it. It is null for a record without an owner, stored before accounts existed.

Lists, filters, `/cache/sample` and `/problems/{id}/equivalents` cover the public records and your own. The same request can therefore give different answers to different callers: never share cached answers between them.

You can only refer to records that you can read. What will be public cannot refer to one of your private records: the request fails with 409 and names it. Two accounts that store the same bytes get two artifacts, and an `Idempotency-Key` only concerns the account that sent it. If you send again bytes that you kept private, without `private`, your copy will be public too.

| Request | Answer |
| --- | --- |
| `GET /records` | Your records of all kinds, newest first. Filters: `kind` (the name of a resource, `artifacts` or `collections`), `state` |
| `GET /records/{id}` | Kind, size, date and `access` of a record of any kind |
| `DELETE /records/{id}` | Delete one of your records that is not public, with its content. With `?unused=true`, also delete those that only it used. Returns the IDs in `deleted` |
| `GET /uploads` | Your uploads that are not complete |
| `DELETE /uploads/{id}` | Abandon one of them |

A deletion is final. A record that others refer to cannot be deleted (409, with the IDs of what uses it), and neither can a public one, or one that is part of a pending request.

Records that are not public yet and unfinished uploads count in the storage quota of the account: their content, and 1 KiB for each record. Moderators have no quota: their `quota_bytes` is null. A request that would exceed the quota fails with 413 and stores nothing. Public records do not count.

## Publication

A publication is final and visible to everyone. A moderator decides about it.

What you upload without `private` waits for its review. When a moderator looks for work, the server makes one request with all that your account has waiting, up to about 10,000 records, the oldest first. What you upload during the review is for the next one. These requests have `"automatic": true`. They need nothing from you, and you can follow them like the others.

A moderator can approve the request without some of its records: `left_out` has their IDs, which only you can see, and `n_left_out` their number. These records, or all of them if the request is rejected or if you withdraw it, are private again, and so is what waits and refers to them. Read the `reason`, then [ask again](#publishing-private-records) for what can be published.

| Request | Answer |
| --- | --- |
| `POST /publications/keep-private` | Keep private some `records` (1 to 1000 IDs) that wait and are not part of a request yet, with those that refer to them. Returns the IDs that changed in `kept_private` |
| `POST /publications/preview` | Everything that publishing `records` (1 to 1000 IDs, usually of collections) would make public. Changes nothing |
| `POST /publications` | Ask for the publication of private records |
| `GET /publications`, `GET /publications/{id}` | Your requests, newest first (filter: `state`), and one of them with its records |
| `POST /publications/{id}/withdraw` | Take back a pending request |

### Publishing private records

You do not need this for what you uploaded without `private`.

A preview covers the records that you chose and all those that they refer to, up to 10,000:

```json
{"records": [{"id": "...", "kind": "executions", "bytes": 1100, "created_at": "...", "access": {"...": "..."},
              "summary": {"backend": "device", "job_id": "...", "circuit_id": "..."}, "metadata_fields": ["options"]}],
 "n_records": 10, "requested": ["..."], "public_references": [], "solutions_left_out": ["..."],
 "computed_by_the_server": "...", "licence": "CC-BY-4.0", "digest": "<SHA256>"}
```

`summary` and `metadata_fields` (the names in `data` or `metadata`) tell what to look at. **Read the records themselves before you publish them**: they can hold job IDs, dates and paths. Solutions are only included if you choose them, or with `"include_solutions": true`: `solutions_left_out` lists those of the same problems that you keep private. `public_references` are already public.

To ask for the publication, send the same `records` and `include_solutions` with:

| Field | Meaning |
| --- | --- |
| digest | That of the preview. If your records changed since, the request fails with 409 |
| licence | `"CC-BY-4.0"`: you accept that anyone can reuse the data under this licence, with credit to your public name |
| confirms_rights | `true`: you have the right to publish these data |
| note | Optional text for the moderators, up to 4000 characters |

A request is `pending`, then `approved`, `rejected` with a `reason`, or `withdrawn` by you. **What is approved is exactly what was reviewed**: the list and its records are frozen while the request waits, and what you store later is not part of it. The approval makes the whole list public at once, except what the moderator left out. After a rejection or a withdrawal, your records are private again, and you can ask again. The only thing that can appear later is the [equivalence](#problem-equivalence) of a problem, because the server computes it from the content of the problem alone.

A record is part of one pending request at most. An account has at most 100 pending requests, and sends at most 200 in a day. Automatic requests do not count.

A correction of a public result (`supersedes_id`) only replaces the earlier version for you. It replaces it for everyone once it is approved.

### Withdrawn records

A moderator can withdraw a public record. It leaves all the lists, searches and `/cache/sample`, and its ID answers 410 with the `reason`, for its owner too. Its content is kept, unless the operator [erases](deployment.md#erasing-public-data) it. A result that it corrected is current again.

Records that refer to it stay readable. They keep its ID, and filters by this ID still find them, but nothing new can refer to it. `/cache/sample` does not use a run whose circuit or execution was withdrawn, because nobody can check what it measured. A record that refers to it and is not public yet stays private: its owner can still use and delete it, but has to store it again without this reference to publish it.

### Moderators

These routes answer 403 to other accounts, whatever they ask for.

| Request | Answer |
| --- | --- |
| `POST /moderation/requests` | Make the automatic requests, one for each account with records that wait, unless its last one is still pending. Returns the IDs of the new ones in `requests` |
| `GET /moderation/requests` | Requests of all the accounts. Filter: `state` |
| `GET /moderation/requests/{request}` | One request, with its records as in the preview |
| `GET /moderation/requests/{request}/content/...` | Read one of its records, by its usual address: `records/{id}`, `artifacts/{id}`, `collections/{id}`, `collections/{id}/chunks/{index}`, `{resource}/{id}` |
| `POST /moderation/requests/{request}/approve` | Publish it. `digest` is that of the request that was reviewed. Optional `reason`. To keep some records private, name them in `leave_out`, with a `reason` for their owner: those of the request that refer to them are left out as well |
| `POST /moderation/requests/{request}/reject` | Reject it, with a `reason` for its owner |
| `POST /moderation/withdrawals` | Withdraw public `records` (1 to 1000 IDs) with a public `reason` |
| `GET /moderation/log` | Every decision: who, when, what and why |

Start with `POST /moderation/requests`, then list the pending ones. Something can wait for longer than that: what refers to a record of another pending request waits for its decision.

Moderators see the content of a request while they review it, and nothing else that is not public. The other routes treat them like any account. After a request was rejected or withdrawn, they only see who sent it, when, and the decision. They do not see what was left out of an approved one.

An approval fails with 409 if the request refers to a public record that was withdrawn since, unless what refers to it is left out, or if the account of its owner is disabled. A moderator can decide about their own request: the log (`own_request`) and the records (`approved_by_contributor`) show it.

If public records refer to those to withdraw, the answer is 409 with their IDs. Withdraw them as well, or send `"leave_dependents": true`. The answer to a withdrawal gives these `dependents`, the records that the withdrawn ones referred to and that are `references_still_public`, and the earlier versions that are `current_again`.


## Definitions

`POST /artifacts?format=qpy&media_type=application/octet-stream` takes original raw bytes and returns ID, SHA256, size and timestamps. `GET /artifacts/{id}` returns bytes and `X-Content-SHA256`. Bytes that your account already stored give the same artifact again; another format or media type for these bytes is rejected.

`POST /{resource}` and `GET /{resource}/{id}` support:

| Resource | Required fields | Optional links/metadata |
| --- | --- | --- |
| sources | uri, sha256 | artifact_id, data |
| problems | kind, n_variables | data: weighted edges `[u,v,weight]`, vertex ordering, constraints/objective, `quadratic_objective` ([equivalence](#problem-equivalence)) |
| solutions | problem_id, state, status | objective, data: solver/evidence/source |
| circuits | circuit_hash, fingerprint_scheme, fingerprint_artifact_id, n_qubits, n_clbits | problem_id, qaoa_p, data (bound must be true), `physical` ([physical form](#physical-form-of-a-circuit)) |
| calibrations | backend | measured_at, data: partial/complete properties, units, physical wires, per-property times |
| executions | data (defaults to {}) | backend, circuit_id, calibration_id, job_id, executed_at |

Definition `data` is an extensible object. Problem-specific objective conventions and parameter names belong there. Solutions accept a fixed-width binary state, matching the problem width, and return a 32-byte little-endian PostgreSQL bytea hex representation. Status is candidate/feasible/optimal/target/forbidden; membership of a solver pool does not establish optimality. Numeric objective is optional. Circuits require a bound artifact: `qasm3-sha256-v1` fingerprints the QASM3 artifact, or `artifact-sha256-v1` identifies the bytes of another declared format. Original QPY archive and circuit index can be retained in data.

`GET /{resource}?limit=100&cursor={cursor}` returns `{"items":[...],"next_cursor":null|string}`. Resource filters include problem_id/status for solutions, problem_id/circuit_hash/physical_hash/qaoa_p for circuits, backend for executions/calibrations, and kind/n_variables/canonical_hash for problems. Unsupported filters return 400. Pagination follows immutable `(created_at,id)` descending order. A cursor is a position in this order, which stays valid if records are deleted. Use returned cursors; do not derive them from a client clock.

An optional `Idempotency-Key` on definition POSTs and upload creation gives safe retries. Reusing a key for different content, or for another value of `private`, returns 409. A retry never changes who can read a record. Without a key, equal execution metadata creates separate executions.

## Physical form of a circuit

`circuit_hash` identifies the exact text of a circuit: renaming a register changes it. The optional `physical` object of a circuit adds a hash that stays the same when a circuit is rewritten without changing what the hardware does. Clients compute it; the format is described in the client's `API.md`.

```json
"physical": {
  "scheme": "osr-physical-v1",
  "hash": "<SHA256 of the artifact>",
  "artifact_id": "<UUID of an artifact of format osr-physical-v1>",
  "outputs": [[4, 0], null]
}
```

`outputs` says, for each classical bit, which measurement sets it: a qubit, and the rank of the measurement among those of this qubit. It is null for a bit that is never set. **Circuits with the same physical hash can have different `outputs`.** The results that `/collections` and `/shots` list for a `physical_hash` keep the bit order of their own circuits: read `outputs` before you compare or add their counts, as the Python client does.

A circuit without this object, or stored before it existed, returns `"physical": null`; repeating its creation with the same `Idempotency-Key` can add the form while the circuit is not public nor part of a pending request, but never change it.

The server checks that the hash is the one of the artifact. **It does not check that the form describes the circuit**: a reader that relies on it has to compare them, or to trust the contributor.

## Problem equivalence

Two optimisation problems over binary variables are equivalent under the scheme `qubo-canon-v1` when one becomes the other through any combination of:

1. relabelling variables;
2. complementing variables (`x -> 1-x`, the spin flip `s -> -s`);
3. multiplying the objective by a positive constant;
4. adding a constant.

Maximising a function is the same as minimising its opposite. Variables that appear in no term still count: a problem is never equivalent to one with a different `n_variables`. Other relations are out of scope and are **not** detected: general linear changes of variables, and problems that only share their optimum, such as two penalty weights for the same constraint.

### Stating the objective

`data.quadratic_objective` states the complete objective of a problem of any `kind`:

```json
{
  "kind": "portfolio",
  "n_variables": 3,
  "data": {
    "quadratic_objective": {
      "form": "qubo",
      "sense": "minimize",
      "linear": [[0, -1.5], [2, 3]],
      "quadratic": [[0, 1, 0.1], [1, 2, 4]],
      "offset": 7
    }
  }
}
```

| Field | Meaning |
| --- | --- |
| form | `qubo`: variables are bits `x` in {0, 1}. `ising`: variables are spins, `s = 1 - 2x`, so bit 0 is spin +1 and bit 1 is spin -1 |
| sense | `minimize` or `maximize` |
| linear | Optional list of `[i, a]`, the terms `a * x_i` |
| quadratic | Optional list of `[i, j, b]`, the terms `b * x_i * x_j`, each pair listed once |
| offset | Optional constant |

The request is rejected with 400 if an index is not an integer in `0..n_variables`, a variable or a pair (in either order) appears twice, a pair joins a variable to itself (put `x_i * x_i = x_i` in `linear`), a coefficient is not a JSON number or has more than 400 digits on either side of the decimal point, or a field is unknown. Zero coefficients are allowed and mean the same as no term.

Without this field, the objective is derived for one kind of problem only: a `maxcut` (case, `-`, `_` and spaces are ignored) whose `data` holds valid `edges` and nothing that could change its meaning. Next to `edges`, only `comment`, `description`, `generator`, `isolated_vertices`, `label`, `metadata`, `name`, `provenance`, `references`, `seed`, `source`, `source_id`, `tags`, and an identity `vertex_order` or `vertex_ordering` are accepted. Edges with self-loops or duplicate pairs are still stored, but no objective is derived from them. If a `maxcut` has both `edges` and `quadratic_objective`, they must be the same function up to a positive scale and a constant, or the request is rejected.

If the problem has constraints, only its objective is compared, never the constraints.

### Numbers are exact

Coefficients are read as exact decimals: 0.1 is 1/10. There is no tolerance, so problems whose coefficients differ by rounding noise do not match: 0.30000000000000004 is not 0.3, and couplings of 0.333 and 1 are not a scaled copy of 1 and 3. Prefer integers when you can. The exact decimals are kept in the database, but JSON responses still show 64-bit numbers.

### Status

Every problem in a response has an `equivalence` object:

```json
{"scheme": "qubo-canon-v1", "status": "canonical", "canonical_hash": "<64 hex>", "detail": null}
```

| Status | Meaning |
| --- | --- |
| canonical | Two problems with this status are equivalent if and only if their `canonical_hash` is the same |
| not_applicable | No quadratic objective is stated or can be derived; `detail` says why |
| unknown | Not decided: not computed yet, or a limit was reached. **This does not mean "not equivalent"** |

A few highly regular problems reach the work limit (about two seconds of computation). They are stored normally. A request waits at most 10 seconds for its analysis; problems left undecided by a busy server are settled later in the background.

### Listing equivalent problems

`GET /problems?canonical_hash=<hash>` filters problems by hash. `GET /problems/{id}/equivalents?limit=100&cursor={cursor}` lists the other problems equivalent to one, with the translation of its states:

```json
{
  "problem_id": "<id>",
  "equivalence": {"scheme": "qubo-canon-v1", "status": "canonical", "canonical_hash": "<64 hex>", "detail": null},
  "complete": true,
  "items": [
    {
      "problem": {"id": "<UUID>", "kind": "maxcut", "n_variables": 3},
      "mapping": {
        "variables": [2, 0, 1],
        "flips": [false, true, true],
        "objective_scale": "-2",
        "objective_offset": "4"
      }
    }
  ],
  "next_cursor": null
}
```

(Fields of `problem` are abridged.) The mapping goes from the problem in the URL to the listed one. Bit `variables[i]` of the listed problem is bit `i` of the first, complemented when `flips[i]` is true. As everywhere, bit `i` is variable `i`, bit 0 is the least significant, and strings show the most significant bit first. For every state, `listed objective = objective_scale * first objective + objective_offset`; both are exact fractions written as strings. The scale is negative when one problem is a maximisation and the other a minimisation. Symmetric problems have several valid mappings, and one of them is returned.

`complete` is false when another problem of the same size that you can read is still undecided, or when the status of the first problem is not `canonical`: more equivalent problems may then exist.

Equivalence relates **ideal** problems. The same circuit family run on two equivalent problems uses different qubits, couplers and gates, so the noise differs and the measured counts are not interchangeable. Equivalence is never used by `/cache/sample`.

## Collections

`POST /uploads` takes:

```json
{
  "result_kind": "hardware_counts",
  "n_qubits": 49,
  "backend": "ibm_boston",
  "circuit_hash": "<64 lowercase hex characters>",
  "circuit_association": "confirmed",
  "circuit_id": "<optional UUID>",
  "problem_id": "<optional UUID>",
  "execution_id": "<optional UUID>",
  "calibration_id": "<optional UUID>",
  "qaoa_p": 3,
  "executed_at": null,
  "metadata": {"layout": {"logical_to_physical": [0,1,2]}},
  "sampler_options": {"scheme": "sampler-options-v1", "sampler": "qiskit-ibm-runtime/server-side", "options": {"dynamical_decoupling.enable": true}},
  "sources": [{"source_id":"<UUID>","locator":{"array_key":"data_0"}}],
  "parents": [],
  "supersedes_id": null
}
```

`sampler_options` lists the options that can change the measured distribution, such as dynamical decoupling and twirling. It holds `scheme`, `sampler` (the program that applied the options), `options` (at most 64 names with boolean, number or string values) and an optional `backend` object of the same kind, for settings of the loaded backend. An option that was left to the provider is not listed, which is different from giving it the provider's default value. Leave `sampler_options` out, or null, if the options are not known: the result can still be read and searched, but `/cache/sample` never uses it.

The illustrative layout is incomplete; supplied mappings must describe their basis and completeness. Fields with unavailable values may be omitted or null. `n_qubits` means measured classical width, 1–256, for compatibility with the original client. Circuit quantum width is separate. `executed_at` must be a timestamp with timezone, not an inferred filename date. Circuit association is confirmed/inferred/unknown; confirmed requires a fingerprint. Related circuits/executions/calibrations must agree with collection metadata. Source links, parents and all other references must be records that you can read. Only the contributor of a result can correct it with `supersedes_id`, and a private correction hides the earlier version from its owner only.

Counts kinds: hardware_counts, simulation_counts, mitigated_counts, generated_counts, unknown_counts. Float kinds: probabilities, quasi_probabilities, weighted_samples. Hardware counts require a backend. Probability sums must be one within 1e-9; only quasi-probabilities may be negative. Source shot order is not stored.

`?private=true` belongs to this request, not to the next ones. Upload creation returns `{"id":"...","completed":false}`. Send OSB1 bytes (see database-design.md) to `PUT /uploads/{id}/chunks/{index}`. Indices start at zero. Uploading the same chunk again succeeds; different bytes at that index conflict. Inspect `GET /uploads/{id}` to resume. `POST /uploads/{id}/finalize` stores all chunks and links atomically as a collection and returns its metadata. Repeating finalization returns the same collection. Incomplete/invalid staging never appears in result queries.

Use `POST /uploads/{id}/finalize?expected_chunks=N` to assert the intended number of blocks. The check occurs under a lock and rejects a mismatch with HTTP 409, including on the replay of a completed upload. This prevents a shorter retry from storing extra chunks left by an interrupted request. The Python client always supplies this assertion. Custom importers should supply it too; omitting it stores all staged blocks. `N` must be positive.

`POST /collections` is a convenience form of the same metadata plus either `counts` or `weights` as fixed-width binary-string keys. It accepts up to 100,000 entries, and stores all or nothing. Larger inputs use binary uploads.

`GET /collections` returns paginated metadata, excluding superseded versions by default. Set include_superseded=true to inspect history; GET by ID always gives access to the original versions. Filters: backend, circuit_hash, physical_hash, sampler_options (the whole object, as JSON text), n_qubits, result_kind (`counts` means all integer count kinds), circuit_association, problem_id, execution_id, circuit_id, supersedes_id, qaoa_p, calibration_id, executed_after, executed_before. Unknown execution times are excluded by time filters. `GET /collections/{id}` includes source/parent links. `GET /collections/{id}/chunks/{index}` returns OSB1 bytes and X-Content-SHA256. Metadata contains entries, shots (null for weights), weight_sum (null for counts) and chunk count. Chunks are sorted and disjoint. Client readers verify checksums, shape/order and counts totals.

Small compatibility endpoints remain: `POST /shots`, `GET /shots`, `GET /shots/{id}`. Their timestamp is ingestion time. Use the collection API for large results and full provenance. `/shots` reads fail explicitly above the response budget instead of returning truncated histograms.

## Cache

`POST /cache/sample` draws shots at random from the stored results of a circuit:

```json
{
  "backend": "ibm_boston",
  "circuit_hash": "<64 lowercase hex characters>",
  "n_qubits": 49,
  "shots": 1024,
  "sampler_options": {"scheme": "sampler-options-v1", "sampler": "qiskit-ibm-runtime/server-side", "options": {}}
}
```

circuit_hash is required: circuits that only share their physical form can put their results in different classical bits, so their counts cannot be added up. sampler_options is required and must be equal to the stored one. executed_after, executed_before and calibration_id are optional.

It searches only confirmed raw hardware counts with that backend, circuit, width and options, and samples exactly the requested number of observations without replacement across eligible historical runs. Runs remain separate in storage. It returns either `{"hit":false,"available_shots":...}` or hit=true, counts, shots, available_shots, collection_ids and shot_order="reconstructed_from_counts". The reconstructed order does not reproduce the hardware's original chronology.

Two requests are separate draws from the same runs, so they can return the same observations. They are not independent repetitions of an experiment. The Python SamplerCache reads whole runs instead, and keeps track of the shots that it has already returned.

**Results are as trustworthy as their contributors.** The cache only uses your own runs and public ones. `hardware_counts` and `confirmed` are statements of the contributor: the server checks that a result is well formed, not that it was measured.
