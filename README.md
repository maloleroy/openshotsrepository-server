# Open Shots Repository server

Rust/Axum service for quantum-computing results, backed by PostgreSQL. What an account uploads becomes public after a review, unless it is marked as private. Results are immutable; corrections create new versions. Resource IDs are UUIDv4.

OSR stores counts for up to 256 measured bits using `[u64; 4]` states and `u32` occurrences. Large collections use sorted binary blocks instead of JSON histograms. Circuits, problem graphs and solutions, execution details, layouts, calibration and source provenance have separate linked records. Hardware, simulations and derived distributions are labeled explicitly.

## Run

```bash
# Start PostgreSQL using compose.yaml, after configuring .env (see docs/deployment.md).
DATABASE_URL=postgres://osr:password@127.0.0.1:5432/osr cargo run --locked
```

The server defaults to `127.0.0.1:8000`, runs PostgreSQL migrations and shuts down gracefully. Anyone can read public data. Everything else needs an API key, which the operator issues with the same program. An account can use what it uploads at once. The rest of the world sees it after a [moderator](docs/api.md#publication) approved it, or never if it was uploaded with `?private=true`.

```bash
osr-server account create "Public name"
osr-server key create "Public name"
```

`osr-server --help` lists the other commands. There is no rate limiter. The old SQLite file is preserved as migration input.

Deployment is started by hand, from GitHub Actions: pushing to `main` does not deploy. See [deployment details](docs/deployment.md#debian-deployment).

## Documentation

- [Database design and binary encoding](docs/database-design.md)
- [HTTP API](docs/api.md)
- [Deployment, accounts, backups and tests](docs/deployment.md)
- [Import and SQLite migration](docs/importing.md)
- Python client: `../client`; its README and high-level API are preserved.

## Verify

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
# Isolated PostgreSQL integration tests; test role needs CREATE DATABASE:
DATABASE_URL=postgres://postgres:password@localhost:5432/postgres \
  cargo test --locked --test repository -- --ignored
```
