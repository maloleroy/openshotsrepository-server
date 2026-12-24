# Contributing to the Open Shots Repository server

The [main contributing guide](https://github.com/maloleroy/openshotsrepository/blob/main/CONTRIBUTING.md) covers commits, pull requests, AI use, data submissions and licensing for the whole project. This page only covers working on the Rust server.

## Getting started

You need a stable Rust toolchain that supports edition 2024, and Docker for the database.

```bash
git clone https://github.com/maloleroy/openshotsrepository-server.git
cd openshotsrepository-server
```

To run the server locally, follow [docs/deployment.md](docs/deployment.md#local-development).

## Before you open a pull request

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The database tests are skipped by default. Run them against a throwaway PostgreSQL container, never a database you care about:

```bash
docker run -d --rm --name osr-test-pg -e POSTGRES_PASSWORD=postgres \
  -p 127.0.0.1:55433:5432 postgres:16
DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55433/postgres \
  cargo test --locked --test repository -- --ignored
docker stop osr-test-pg
```

If you change the API, also run the client's integration tests against your local server.

## Ground rules

- **Migrations only go forward.** Add a new file in `migrations/postgres/`; never edit one that has been merged.
- **Records are immutable.** Don't add a way to update them, nor to delete public ones. Corrections are new versions. Only unpublished records can be deleted, by their owner.
- **Private records stay secret, and so does their existence.** Queries that answer a request go through a `Session`, and read the views of the schema `visible`: never the tables of `storage`. Add routes with `Api::on`, and decide who can use them in `tests/repository/matrix.rs`. Never give an error, a count or a flag that depends on a record that the caller cannot read.
- **What is approved is what was reviewed.** A record becomes public only through a request that lists it, and a request made by the server only lists what was uploaded without `private`. A new table with content of a record needs the triggers of migration 0007, and anything that can be added to a stored record belongs in `storage.digest`.
- **Never present uncertain data as certain.** Unknown metadata stays empty, and simulated or processed results are never labelled as raw hardware counts.
- **Assume input is hostile.** Anyone can read, and a key does not make its user trustworthy: validate everything and bound the time and memory each request can use.
- **Keep the documentation in step.** Update `docs/api.md` and `docs/database-design.md` with the code.

## Licence

Contributions are made under the [Apache License 2.0](LICENSE).
