### One documentation tree

The documentation had two Sphinx trees: the main one, covering both servers,
and an older, shorter one about the MongoDB server alone, published under
`/docs/rust/`. They overlapped on installation, running, recovery, security,
architecture and embedding, and the copies had drifted apart. The MongoDB
server's tree is now folded into the main one, so each fact is written once,
and every old `/docs/rust/` address redirects to the page that holds its
content.

#### Added

- `docs/running.md`: running `secantusd-mdb` as a background service
  (`service install`), the slow-operation log and the `--standalone` persona.
- `docs/embedded.md`: `secantus_mdb::Server` and its `Builder`, and the
  `RustServer` handle of a source build.
- `docs/conformance.md`, `docs/coverage.md` and `docs/releases.md`, moved
  from the old tree.
- `website/tasks.py`: the deploy writes a redirect page for each old
  `/docs/rust/<page>.html` address.

#### Changed

- `docs/installation.md` has the Windows walk-through and the release build
  from source; `docs/recovery.md` has the `secantusAdmin.*` command table,
  crash recovery and opening a data directory `mongod` wrote;
  `docs/authentication.md` has the authorization rules and the privileges
  the server's own commands need; `docs/configuration.md` and
  `docs/architecture.md` have the details only the old pages carried.
- `scripts/rust_mdb_coverage.py` writes `docs/coverage.md`.
- The site's links to the MongoDB server's documentation point at the main
  tree.

#### Removed

- The `docs-rust/` tree, the `docs-rust` invoke task and its step in the
  docs workflow.
- The "Rust server docs" project URL in `pyproject.toml`.
