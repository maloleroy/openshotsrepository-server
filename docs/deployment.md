# Running and deploying OSR

OSR 0.2 requires PostgreSQL 15+ and a Rust toolchain supporting edition 2024. Builds use the committed Cargo.lock. The Python client and import tools use their committed uv.lock files. Users identify themselves with [API keys](#accounts-and-keys). No rate limiter is part of the OSR API.

## Local development

```bash
cp .env.example .env
# Replace the password in both OSR_DB_PASSWORD and DATABASE_URL.
docker compose --env-file .env up -d
# Export DATABASE_URL and the other server settings from .env into your shell.
cargo run --locked
```

The PostgreSQL volume survives container restarts. PostgreSQL and OSR listen on localhost by default. The server runs forward migrations at startup, checks the database in `/health`, and drains requests on SIGTERM/Ctrl-C. It never opens `osr.db`. Database URLs and API keys are not logged.

| Setting | Default | Meaning |
| --- | --- | --- |
| DATABASE_URL | required | PostgreSQL URL |
| OSR_BIND_ADDR | 127.0.0.1:8000 | HTTP listen address |
| OSR_DB_CONNECTIONS | 16 | Connection pool maximum |
| OSR_EQUIVALENCE_WORK_LIMIT | 500000000 | Work allowed to [canonicalise](database-design.md#problem-equivalence) one problem, about 4 ns per unit. Problems left unknown are retried after an increase |
| OSR_DEFAULT_QUOTA_BYTES | 1073741824 | Storage of each account for its unpublished records, unless the account has its own |
| RUST_LOG | osr_server=info,tower_http=info | Logging |

Requests are bounded at 64 MiB; OSB1 blocks contain at most 65,536 entries. JSON convenience reads/uploads are limited to 100,000 entries. These are data/memory bounds. Large datasets use the binary collection API. Cache requests permit up to one million observations.

## Accounts and keys

There is no public sign-up. The operator creates accounts with the program of the server, which needs `DATABASE_URL` like the server itself, and the database at the same version. The server does not have to run, and does not have to be restarted.

```bash
osr-server account create "Public name"            # prints the ID of the account
osr-server account create "Another name" --role moderator
osr-server account quota "Public name" 5000000000   # bytes
osr-server key create "Public name" --label laptop --expires-in-days 365
```

`key create` prints the key once, alone on the standard output. **It cannot be shown again**: only its hash is stored. Give it to its user through a private channel. The user can then list, create and revoke keys through the API.

| Command | Effect |
| --- | --- |
| `account list` | Accounts with their role, state, quota and use |
| `account role <account> user\|moderator` | Change a role. The next request uses the new one |
| `account quota <account> [bytes]` | Change the storage of an account. Without a number, it uses the default. Moderators have no limit |
| `account disable <account>`, `account enable <account>` | Refuse or accept the keys of an account. Its records do not change |
| `key list <account>`, `key revoke <key ID>` | The ID is the second group of digits of the key, `osr_key_<account>_<ID>_<secret>` |
| `log` | Last decisions about publications |
| `migrate` | Update the database without starting the server |

`<account>` is an ID or a public name. The name of an account is shown on what it publishes. Do not ask for more personal data than this name.

**At least one moderator is needed for anything to become public**, unless the operator publishes [records without an owner](#records-stored-before-accounts-existed). What users upload waits for a review, and counts in their quota until then, so moderators should look at it regularly. A moderator can approve their own requests, which is recorded and shown on the records. See the [API](api.md#moderators).

An account over its quota can still read, search and delete. The database also needs space for public records and unfinished uploads: watch its size, and choose quotas that fit the disk.

**The connection to users must be encrypted**, because a key gives access to everything its account stores. Put a TLS proxy in front of the server, which listens on localhost only. The proxy must pass the `Authorization` header unchanged. A proxy that uses this header itself, for example for HTTP basic authentication, cannot be combined with API keys: the server refuses any other scheme with 401. The proxy must not log this header, and must respect `Cache-Control` and `Vary` if it caches answers.

## Records stored before accounts existed

Version 0.2 introduced accounts with migration 0007, which runs when the server starts. **The records that were stored before have no owner. After the migration they are not public any more, and the API shows them to nobody**, until the operator decides. The server logs a warning while there are some.

```bash
osr-server records unowned                       # how many there are, by kind
osr-server records assign "Public name" --all    # give them all to an account
osr-server records assign "Public name" <ID>...  # these, and what they refer to
osr-server records publish --reason "..." --all  # or IDs: make them public, for good
```

`records publish` skips the review, and is written to the log of decisions. Everyone can then read these records, which have no contributor. Moderators can withdraw them later, but nobody can make them private again.

Assigned records are private to the account, which can then [ask for their publication](api.md#publishing-private-records). They count in its quota: raise it first if needed. An account that receives more than its quota can use the records, but stores nothing more. The command changes nothing if a record refers to one that another account received, or if the account already used the idempotency key of one of them.

The migration cannot be undone: make a [backup](#backup-and-restore) before. A server of the previous version does not work with the new database, and answers with errors rather than with private data.

## Erasing public data

A moderator can withdraw a public record, which hides it and keeps its content. If the content itself has to go, for example after a legal request or because it holds personal data, erase it:

```bash
osr-server records erase --reason "..." <ID>...            # shows what would be erased
osr-server records erase --reason "..." --confirm <ID>...  # erases it, for good
```

This deletes the content and all the metadata of these records. Only the ID, dates, size and owner stay: everyone who asks for the record gets 410 with the reason. Records that refer to an erased one stay public and keep its ID. The command lists them, and the records that the erased ones use, such as circuits and source files: erase those as well if needed.

**Copies are not reached**: older database backups, and what users downloaded or cached. Delete or replace the backups. The note of a request for publication, the reasons and the names of accounts are not part of a record, and stay.

## Debian deployment

Deployment has not been performed by this makeover. The following files prepare it:

- `deploy/osr.service`: systemd service and process isolation.
- `deploy/server.env.example`: PostgreSQL connection and binding settings.
- `deploy/Caddyfile.example`: optional HTTPS reverse proxy.

Install PostgreSQL and create a dedicated database/role that owns OSR's schema. Keep the database private. Build with `cargo build --release --locked`, install the binary as `/opt/osr/bin/osr-server`, and create an `osr` system user. Copy the environment file to `/etc/osr/server.env`, replacing the password, with root ownership and mode 0600. Install `deploy/osr.service` in `/etc/systemd/system/`, then run `systemctl daemon-reload` and `systemctl enable --now osr`. Configure the reverse proxy hostname and TLS if exposing the public service. For direct HTTP binding, set OSR_BIND_ADDR explicitly.

Only one startup instance should run migrations during a deployment; SQLx serializes migration execution. Data is immutable, including through SQL triggers, except that owners can delete their unpublished records. A correction is an appended version. Use a separate administrative role and an explicit backup/restoration procedure for exceptional database maintenance.

## Backup and restore

Use `pg_dump --format=custom` for a consistent PostgreSQL backup, retaining artifacts and chunks with metadata. Test restoration into a separate database with `pg_restore`, then run the metadata/chunk integrity verifier. Restore the entire graph of records together. Do not copy container files while PostgreSQL is writing. Backups hold the private records of all the accounts, and what they deleted since: keep them private, and do not keep them forever.

## Verification

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
# Requires a disposable PostgreSQL instance and a role allowed to create test databases:
DATABASE_URL=postgres://postgres:...@localhost:5432/postgres \
  cargo test --locked --test repository -- --ignored
cd ../client
uv sync --locked --all-extras
uv run --locked pytest
OSR_INTEGRATION_TESTS=1 uv run --locked pytest tests/test_integration.py
```

SQLx integration tests create isolated temporary databases. They do not truncate the running repository. CI provides PostgreSQL for the server tests; client transport tests run independently, while the cross-repository integration suite needs a running OSR server and the keys of three accounts, see the top of `tests/test_integration.py`.
