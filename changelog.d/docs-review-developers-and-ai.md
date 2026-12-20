### The documentation is reviewed for both servers: a reference page each, an AI entry point, and the Python-era text gone

Every page under `docs/` and `docs-rust/`, the README and the crate front
pages were read against the Rust servers' source and against running
servers, and corrected.

#### Added

- `docs/mongodb-reference.md`: every command, query and update operator,
  aggregation stage, expression operator, accumulator, window function,
  index and collection type `secantusd-mdb` supports, and the error an
  unsupported one answers with. Written from a running server by
  `tools/probes/mongodb_surface.py`.
- `docs/postgres-server.md`: `secantusd-pg`'s command line, databases,
  connection strings, extensions, durability, backup with `pg_dump`, TLS,
  `pg_hba.conf`, users, and the `PgServer` / `PgBuilder` embedding API.
- `docs/ai.md` and `llms.txt` (served at `/docs/llms.txt`): the facts a
  coding assistant needs on one page, and a plain-text index of the docs.
- `docs/configuration.md` lists every `secantusd-mdb` flag, config key,
  environment variable and exit code.
- `docs-rust/embedded.md` lists every `Builder` method with its default.
- A PostgreSQL example in `docs/examples.md`.

#### Changed

- `docs/sql.md` is rewritten for `secantusd-pg`: it described the deprecated
  Python SQL layer.
- `docs/launcher-api.md` matches the launcher: `MongoServer` runs in-process
  by default, `embedded=False`, `ForkedServerError`.
- The README, `docs/index.md`, `docs/servers.md` and the docs banner present
  the two Rust servers; the crates' front pages no longer call the servers
  surrogates for tests.
- `secantusd.toml.example` matches the keys the server accepts.

#### Fixed

- Restore instructions that could not work: `secantusd-mdb restore` reads a
  store directory, not a `.tar.gz`, and refuses a backup that was extracted
  but never opened.
- Claims the servers had outgrown: no wildcard or hashed indexes, SCRAM-SHA-1
  as opt-in, certificate rotation needing a restart, a `1G` default cache,
  `mapReduce` and `$toObjectId` missing, `EXPLAIN` with zero costs, a key
  with a passphrase unsupported, `secantusd-pg` stopping on SIGHUP.
- `secantusAdmin.*` argument names (`outputPath`, `archiveDir`), and
  `[oplog] archive_dir`, which is a command-line flag only.
