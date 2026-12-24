# OSR database and data model

## Decisions

OSR uses PostgreSQL (15 or newer) for a multi-user service. Metadata and links are relational; sample payloads are immutable binary blocks. PostgreSQL supports concurrent transactions through MVCC and stores binary values as `bytea` ([concurrency](https://www.postgresql.org/docs/current/mvcc-intro.html), [binary data](https://www.postgresql.org/docs/current/datatype-binary.html)). SQLite is retained as a read-only legacy migration input, not the production storage engine.

Every resource ID is a server-generated UUIDv4. Content hashes identify bytes or exact circuit fingerprints; they are not resource IDs. There is no rate limiting. Upload sizes and numerical validation are resource/data-integrity bounds, documented in the deployment guide.

A collection describes one result distribution. It retains its own source and execution even when clients aggregate counts across runs. Collections, their blocks, and their metadata cannot be edited, and public ones cannot be deleted. Corrections create a new collection with `supersedes_id`; analysis products reference `parents`. Missing acquisition details stay null. Ingestion time is separate from execution time and source filename date labels.

## Entities

| Entity | Information |
| --- | --- |
| `accounts` | Public name chosen by the user, role (`user`, `moderator`), active or not, storage quota and use. No email address, password or other personal data |
| `api_keys` | SHA-256 of each key, label, dates of creation, expiry and revocation |
| `records` | Register of all the records below: kind, owner, size, idempotency key, request, dates of publication and withdrawal |
| `publications` | Requests for publication: owner, state, note, licence, list of records, digest and decision |
| `moderation_log` | Every decision: who, when, what and why. Rows are only added |
| `artifacts` | Original bytes, SHA-256, format and MIME type: bound circuits, problem/solution definitions and partial calibration |
| `sources` | Source URI/path, SHA-256, format and optional original artifact; source metadata |
| `problems` | Problem kind, explicit variable count, ordered variable basis, weighted edges, objective direction and parameters |
| `problem_equivalence` | Per problem and scheme: status, canonical hash and witness, or the reason why there is none |
| `solutions` | Packed state, objective value, feasibility, status (`candidate`, `feasible`, `optimal`, `target`, `forbidden`), provenance/evidence |
| `circuits` | Exact fingerprint/scheme, original artifact references and circuit index, quantum/classical widths, registers, measurement pairs, layouts, depth/gate statistics, problem and QAOA p |
| `calibrations` | Backend, snapshot/property times and units, source/date label, completeness, physical-qubit/gate properties, original artifact |
| `circuit_forms` | Hash and document of the physical form of a circuit, and the measurement that sets each classical bit. Separate from `circuits`, so that forms can be added to circuits already stored |
| `executions` | Backend, bound circuit, optional provider job ID, execution times/date label, options, calibration and physical/measurement mappings |
| `collections` | Result kind, measured width, indexed backend/circuit/problem/p/time/calibration, sampler options, execution, tags, version/parent/source links and totals |
| `collection_chunks` | Sorted disjoint sample/value blocks with checksum, entry/shot totals for computing read positions |
| `uploads`, `upload_chunks` | Staging data of one account; a transaction turns a complete, validated upload into a collection |

Typed definition bodies are retained as JSONB alongside columns used for indexed search. This preserves problem-specific fields and property units without inventing a separate SQL table for every quantum algorithm. Relationships use foreign keys. Definitions and calibration are supplied explicitly; no fake-backend or later-calibration substitution fills missing execution metadata.

```mermaid
erDiagram
  PROBLEMS ||--o{ SOLUTIONS : has
  PROBLEMS ||--o{ PROBLEM_EQUIVALENCE : analysed_as
  PROBLEMS |o--o{ CIRCUITS : describes
  CIRCUITS |o--o{ EXECUTIONS : submitted
  CIRCUITS ||--o{ CIRCUIT_FORMS : "physical form"
  ARTIFACTS ||--o{ CIRCUIT_FORMS : document
  CALIBRATIONS |o--o{ EXECUTIONS : measured_with
  EXECUTIONS |o--o{ COLLECTIONS : produces
  COLLECTIONS ||--|{ COLLECTION_CHUNKS : stores
  SOURCES }o--o{ COLLECTIONS : provenance
  ARTIFACTS |o--o{ SOURCES : retains_bytes
  COLLECTIONS }o--o{ COLLECTIONS : derives_or_corrects
```

## Access control

Every record has a row in `records`, which says who owns it and whether it is public. It exists only with this row: the tables of content refer to it.

**One rule, in one place.** The tables are in the schema `storage`. The schema `visible` has a view with the same name for each of them. All these views go through `visible.records`, which holds the only condition about who can read what: the record is public and was not withdrawn, it belongs to the caller, or it is part of the pending request that the caller reviews as a moderator. The API resolves the names of tables in `visible` alone, so a query that forgets about access control is filtered like the others.

**It fails closed.** The caller is given by settings of each transaction (`osr.scope`, `osr.account`, `osr.request`), which only `src/access.rs` writes. Without them, the views are empty. This does not depend on the database role: row-level security would not apply to a superuser, nor to the owner of the tables. On the side of the server, the pool of connections is private to `src/access.rs`; a handler only gets a `Session`, for a caller whose key was checked. Tests fail if a file starts to read `storage` directly, or if a route has no decision about its callers.

**Nothing reveals a private record.** Someone else's private record is answered like an ID that does not exist: same status, text and headers. This includes the indirect ways to find out:

- Two accounts can store the same bytes and use the same idempotency key.
- A reference to a record that its owner cannot read fails in the same way whether it is private or missing. Triggers check this too.
- Only the owner of a result can correct it, and a private correction only replaces it for its owner.
- Lists, counts, `available_shots` and the `complete` flag of equivalent problems only cover what the caller can read.
- Cursors are positions, not IDs, so that they do not say whether a record exists.
- Answers to a request with a key cannot be stored by shared caches.

One thing remains: a search can take longer when it has to skip many private records. We did not find a way to learn something useful from this, but did not prove that there is none.

**Changes to an account happen one after the other.** Each write locks the row of its account first, then checks the key again. A deletion and a new reference to the same record are therefore ordered, and a revoked key stops an upload that has started.

**Uploads are public by default, after a review.** `records.waiting` marks what its owner uploaded for everyone and is not part of a request yet. It changes nothing to who can read the record. When a moderator asks for work, the server makes one request for each account with what waits. It is made then, and not at each upload, because a request is frozen: an account stores a collection and all that it uses in several HTTP requests, and can still add to them or delete them in the meantime. Triggers refuse a waiting record that refers to a private one of the same owner. So nothing private is ever published because something else refers to it: a request made by the server only has records that were uploaded for everyone.

**What is approved is what was reviewed.** A request lists all its records, with a digest of their IDs and of all that could still be added to a private record. `records.publication_id` marks them as part of it. From then on, triggers treat them like public records: they cannot be deleted, and nothing can be added to them. When the transaction that creates or approves a request ends, a trigger checks that the marked records are exactly the list, that the digest is right, that all or none of them are public, and that everything they refer to is in the list or public. What a moderator leaves out is listed in `publications.left_out`, and leaves the request in the same transaction. Another trigger only lets a record become public through an approved request that did not leave it out, or if it has no owner. A mistake in the server therefore makes an approval fail, and does not publish something else.

`problem_equivalence` is not part of the digest. The server computes it from the problem alone, possibly after the publication, and its owner cannot influence it in another way.

**Decisions are taken one at a time**, under one lock, which is taken before those of the accounts. Two moderators, or a moderator and the owner, cannot both decide about a request, and an approval cannot miss a withdrawal of what it refers to.

**Immutability** is enforced by triggers. No row of content can be updated. A row can be added only while its record can change, that is while it is not public nor part of a pending request. Rows are deleted only with the whole record, by removing its row in `records`, under the same condition and if nothing refers to it. A withdrawal only sets a date and a reason.

**Erasure** is the only exception, for legal requests and personal data. Setting `records.erased_at`, which is possible once and only for a withdrawn record, makes a trigger delete the content. The row of `records` stays without its idempotency key. All references lead to this row, not to the content, so what refers to an erased record remains valid. The view `storage.links` lists all the references; a test compares it with the foreign keys.

**Storage.** `accounts.used_bytes` is kept by triggers, and is the sum of the bytes of the unpublished records and unfinished uploads of the account.

**Keys** have the form `osr_key_<account>_<key ID>_<secret>`, where the secret has 256 bits from the generator of the operating system. The prefix lets scanners recognise a leaked key, and its ID is the one to revoke. The database only holds a SHA-256, compared in constant time. A slow hash would not make a random key harder to guess.

Other ways to sign in, such as GitHub or ORCID, can be added as a table that refers to `accounts`.

## Samples and values

In Rust, a bitstring is `[u64; 4]`: word 0 contains bits 0–63, word 3 bits 192–255. Bit 0 is the least significant integer/classical bit. Measured width is **1–256**; unused high bits must be zero. Display strings are exactly `width` characters, most significant first. Source conventions are recorded explicitly; CPLEX solution strings and array columns are converted using their declared source ordering. Physical wires, circuit width, measured bits and problem variables remain distinct.

Counts use `u32` occurrences, strictly positive. Source observations are aggregated before upload, with occurrence overflow rejected. Duplicate encoded keys are rejected. Collection/aggregate totals use `u64`, bounded by PostgreSQL's signed BIGINT range. Float distributions use finite `f64`; probabilities are nonnegative and sum to one within 1e-9, quasi-probabilities allow negatives and also sum to one. `weighted_samples` supports finite nonnegative unnormalized weights. Hardware, simulation, mitigated, generated and unknown-origin counts are separate kinds. Floating values never become integer counts implicitly.

### OSB1 binary block

The same documented encoding is used for bulk HTTP and stored blocks:

| Offset | Bytes | Meaning |
| --- | ---: | --- |
| 0 | 4 | ASCII `OSB1` |
| 4 | 2 | Measured width, little-endian u16 |
| 6 | 1 | Value encoding: 0 = u32 count, 1 = f64 weight |
| 7 | 1 | Reserved, must be zero |
| 8 | 8 | Entry count, little-endian u64 |
| 16 | repeated | `ceil(width/8)` little-endian state bytes, then 4 count or 8 weight bytes |

At most 65,536 entries per block. Width-aware disk/wire encoding retains the `[u64;4]` processing representation without padding every 24-bit sample to 32 bytes. States are strictly increasing by unsigned numeric value, both within and across blocks. This prevents duplicate keys across an upload and supports deterministic replay. Checksum, width, finite values, zero padding, count bounds, ordering and full byte length are verified before publication. Reads return whole bounded blocks; no endpoint silently truncates a distribution.

An unfinished upload is mutable staging, not a collection. Chunks are numbered contiguously from zero. Replaying identical chunks is idempotent; conflicting bytes fail. Finalization verifies all chunks and totals, and stores metadata/blocks in one transaction. Clients can resume interrupted imports using an explicit idempotency key.

Clients assert the expected chunk count at finalization. The assertion is checked under a lock, so an interrupted longer attempt cannot silently add observations to a shorter retry. A mismatch leaves the upload as it is; identical completed replays still succeed.

## Query and compatibility API

Queries and cache reuse exclude superseded versions by default; include_superseded exposes the full history. `/collections` pages metadata using an immutable ingestion-time/UUID cursor; block reads fetch one chunk at a time. Filters include backend, exact circuit fingerprint, physical form, sampler options, measured width, kind, problem, p, execution time and calibration. Client `results()`, `results_int()`, `.filter()`, `.concat()`, `OSRClient` and `SamplerCache` remain available. Small `/shots` JSON requests/responses remain a compatibility interface; large collections use bulk endpoints, with an explicit error instead of partial JSON results.

Circuit fingerprints use SHA-256 of QASM3 UTF-8 (`qasm3-sha256-v1`), preserving the existing client's quantum-circuit hash convention. The bound circuit retains numerical gate parameters; no mandatory duplicate gamma/beta parameter table is introduced. QAOA p is separate searchable metadata. Artifact-byte fingerprints remain usable when QASM3 export is unavailable, but are a different explicit scheme. If the registers of a circuit do not follow the order of its bits, the client ends the text with a comment that gives their positions: OpenQASM does not show them, and counts depend on them. Unsupported Python objects do not receive repr-based circuit identities.

The physical form of a circuit (`osr-physical-v1`) is a second hash, which ignores names and the order of independent instructions. It is an annotation computed by the client, in a table of its own with one row per circuit and scheme: a later version of the format adds rows without touching the circuits. The server checks the hash of the document, not that the document describes the circuit. Circuits with the same form can put the same measurements in different classical bits, given by `outputs`: this hash groups results for a search, but never lets the server add up their counts.

Sampler cache requests match **raw hardware counts, circuit, backend, measured width and sampler options**. `collections.sampler_options` is NULL for the results stored before the options were recorded, or whose options are not known. NULL never matches, so these results leave the cache, but they can still be read and searched. Two results have the same options only if the whole objects are equal, including the version of the scheme.

The server selects exactly the requested number of observations without replacement from histogram mass; separate requests are separate draws. The Python SamplerCache does not use this endpoint: it lists the runs, checks them, copies them to a private file on the user's machine and draws from there in a fixed order. This is what makes a script replay the same results, and it keeps the server free of any state about these draws.

Neither the server nor the client can tell whether a contributor really measured a result. The checks establish that records are consistent; trust in the content comes from knowing who contributed it. The cache only uses the runs of the caller and public ones, never the private uploads of someone else.

## Problem equivalence

[The API guide](api.md#problem-equivalence) defines when two quadratic problems are equivalent and what is out of scope. This section describes how the hash `qubo-canon-v1` is computed (`src/objective.rs`, `src/labelling.rs`, `src/equivalence.rs`).

1. **Reduce.** The objective is converted to a minimisation over spins, `sum(h_i s_i) + sum(J_ij s_i s_j)`, in exact integer arithmetic. The constant is set aside and the coefficients are divided by their greatest common divisor.
2. **Label.** An individualisation-refinement search, the method behind nauty and Traces, finds an order of the variables and a set of spin flips that only depend on the problem up to equivalence. It works on literals: each variable and its complement are two vertices, so that a flip is a permutation like any other.
3. **Hash.** `canonical_hash` is the SHA-256 of the relabelled problem written as text: the line `qubo-canon-v1`, the line `n <variables>`, then `h <i> <value>` for each nonzero field by increasing `i`, then `J <i> <j> <value>` with `i < j` for each nonzero coupling by increasing `(i, j)`. Every line ends with a newline. The hash covers the whole problem, so two inequivalent problems cannot share it (short of a SHA-256 collision), whatever the labelling does.
4. **Check.** Before anything is stored, the witness is applied to the canonical problem and must give back every coefficient of the original. Otherwise the status is `unknown` and an error is logged.

The witness holds the canonical index and the flip of each variable, and the exact scale and offset from the canonical energy to the stated objective. The mapping between two problems is the first witness followed by the inverse of the second.

The labelling is written for this repository instead of using nauty. The available bindings need libclang at build time, can only be cancelled through a flag shared by the whole process, and call `exit` if an allocation fails; and an upgrade that changes its labellings would silently change every published hash. A fault in the labelling could only separate equivalent problems, never merge different ones. The tests look for that with an exhaustive enumeration of small problems, an unrelated implementation (the MIT-licensed `canonical-form` crate), and disguised copies of highly symmetric graphs. **Any change to the labelling that alters a hash needs a new scheme name**; a test with fixed hashes guards this.

Canonical labelling is exponential in the worst case, and problems come from users. Each labelling has a deterministic work limit, at most two run at once, on threads outside of the async runtime, and requests also have a time limit. A computation stops within about a millisecond of a limit, or of its client disconnecting. Measured with a release build, request included:

| Problem | 50 variables | 100 variables | 256 variables |
| --- | ---: | ---: | ---: |
| Cubic graph | 3 ms | 4 ms | 9 ms |
| Complete graph, Gaussian weights | 12 ms | 38 ms | 0.26 s |
| Complete graph, unit weights | 16 ms | 77 ms | 0.94 s |

Disjoint unions of several different strongly regular graphs reach the work limit, for example 7 random Latin square graphs on 36 vertices each.

`problem_equivalence` is append-only and immutable, like the records it describes. It has one row per attempt, written in the same transaction as the problem. An `unknown` attempt can be followed by another one with more work; a decision is final, and later schemes add their own rows. A problem without a row has the status `unknown`. Every ten minutes, and at startup, the server analyses the problems that are undecided and have not reached the current work limit. This covers problems stored before the scheme existed: their records keep their meaning, and only gain a status. Their edge weights had been rounded to 64-bit numbers when stored, sometimes to a neighbour of the number that was sent, so a weight with 16 digits or more may not match the same problem submitted today.

Equivalence describes ideal problems, not the noise of the qubits that ran them. It is not an input of the sampler cache.

## Import and migration

Raw source files remain unchanged. Import records path, file SHA, array key/index/noise factor, source ordering and association evidence. Separate runs are not merged on ingestion. Artifact copies are linked through identical hashes; equal counts alone do not deduplicate executions.

A source importer streams sorted binary count blocks and registers related graphs/solutions/circuits/partial calibration. Inferred or missing submitted-circuit links remain labeled; exact-fingerprint automatic cache reuse requires a confirmed association. Full execution calibration and precise times are not fabricated from filenames. Legacy SQLite records keep their original ID in provenance and receive UUIDv4 IDs; the old timestamp becomes ingestion provenance, not inferred execution time. Rerunning an import is idempotent, including recovery after a partial upload.

Migration 0007 introduced accounts. The records stored before it have no owner, and are neither public nor visible through the API until the [operator assigns them](deployment.md#records-stored-before-accounts-existed). Their content did not change.

## Operations and verification

Debian deployment files supply PostgreSQL and a systemd service, with explicit environment configuration and graceful shutdown. The service binds only as configured; deployment itself is outside this local makeover. Database migrations are forward-only and never run against the old SQLite file. Integration tests run against real PostgreSQL and cover access control, atomic uploads, concurrent replay, immutable resources, pagination, binary extremes, type separation, provenance/solutions and cache sampling. Cross-repository tests exercise the real client against the server, including modern Qiskit sampler results and a source-data import.
