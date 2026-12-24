# Importing historical OSR data

All imports use the HTTP API and create UUIDv4 records. They are idempotent with explicit source/locator keys. They retain source SHA256, path and collection boundaries; they do not merge executions. Input files remain unchanged.

The scripts store records for the account of the API key in `OSR_API_KEY`. The account can use them at once, and they become public after a [review](api.md#publication), under CC-BY-4.0. With `--private`, they stay private. A second run finds what the same account already stored, and fails if it is run with the other choice.

Install the isolated tooling environment; its editable client dependency points to the sibling `../client` repository:

```bash
uv sync --locked --project scripts/importing --extra test
```

`scripts/verify_import.py` reads the imported records back through the API and checks every block's checksum, width, ordering and totals against an import report:

```bash
uv run --locked --project scripts/importing python scripts/verify_import.py \
  import-report.json --output import-verification.json
```

## Original SQLite database

```bash
# Read-only plan:
uv run --locked --project scripts/importing python scripts/migrate_sqlite.py osr.db
# Append into PostgreSQL through OSR:
uv run --locked --project scripts/importing python scripts/migrate_sqlite.py osr.db \
  --apply --report sqlite-migration.json
```

The SQLite connection uses URI `mode=ro` and `PRAGMA query_only`. The input SHA is checked before and after. Original IDs, ingestion timestamps, tags and circuit hashes remain provenance; new IDs are UUIDv4. Invalid/unknown legacy hash schemes never become confirmed cache keys. Original rows lacked a result-kind field, so migration labels them `unknown_counts`. The old timestamp is not treated as execution time.

The existing eight local SQLite records were migrated and an idempotent second run returned the same IDs. The source hash remained `f76c673e5d39978b3c451d820e3c4af59852b457d2ffe50caf9694da6a1f6525`.
