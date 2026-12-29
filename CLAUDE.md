# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

SecantusDB is a **real single-node database** (Joe, 2026-11-17: "lose the 'for your tests' angle ... We are building a real database, not a toy"). It speaks real wire protocols on a real TCP socket over the same **WiredTiger** storage engine MongoDB ships, so any `pymongo` / `mongosh` / `psycopg` / `psql` client talks to it as it would to `mongod` or `postgres`. These are database servers, intentionally scoped to single-node operation. Do not describe them as a test double, a fake, a surrogate, an emulator or a tool for running your tests; tests are one legitimate use among many, not the pitch.

**Four servers, two wire protocols, one storage format.** The Rust pair is the
product. **The Python pair is FULLY DEPRECATED** (Joe, 2026-10-14: "We are
focussed on rust servers only"; 2026-10-20: stop publishing them to PyPI, and
take the Python servers out of CI and the release process; 2026-11-16: PyPI
carries the Rust servers instead).

**What fully deprecated means here:**
- **All new work goes to the Rust servers.** Do not add features, operators,
  SQL surface or performance work to the Python servers, and do not port a
  Rust fix back to Python to keep them level.
- **The Python servers are not the reference for anything.** The exemplar
  was always the real product (`mongod`, PostgreSQL; see "Design
  constraints"); the Python code remains readable prior art, nothing more.
- **Nothing publishes them, and CI does not test them** (2026-10-20); the
  PyPI wheel carries only the Rust servers. A
  Python-server test a change breaks is not your problem to fix. pytest stays
  the test runner, including for the Rust servers' Python test files.
- **Do not delete the `secantus` package.** Every Rust job builds WiredTiger
  through its CMake build, and several Rust tests import its `Storage` / SQL
  layer. Removing it is a later decision for Joe.
- **Compatibility with them, on-disk format included, is no longer a
  constraint** (2026-10-16). Do not shape a Rust design around them. A Rust
  test that only checks a Python hand-off and that breaks is retired with a
  written reason naming the decision, not worked around.
- Which CI jobs and tests these bullets refer to: the `python-servers` skill.
- `tasks/backlog-python-*.md` stay as a record; their items are not worked.

| server | binary / entry point | wire | role |
| --- | --- | --- | --- |
| **Rust MongoDB server** | `secantusd-mdb` (`crates/secantusdb`) | MongoDB | **the flagship.** Ships as the `secantus-mdb` crate (crates.io) and prebuilt binaries per platform |
| **Rust PostgreSQL server** | `secantusd-pg` (`crates/secantus-pg`) | PostgreSQL | **the newest.** Ships as the `secantus-pg` crate (on crates.io since `0.1.0-beta.3`, 2026-10-07) and standalone binaries on the `secantusd-pg-v*` releases (Linux x86_64, macOS arm64, and Windows x86_64 from the release after `0.1.0-beta.21`); builds from its own directory |
| Python MongoDB server | `SecantusDBServer` / `secantusd-py` | MongoDB | **fully deprecated** (2026-10-20): not tested in CI, not published |
| Python PostgreSQL server | `secantusd-py-pg` (`secantus.sql.pgserver`) | PostgreSQL | **fully deprecated** (2026-10-20): not tested in CI, not published |

**Reach for Rust.** The marketing site already leads with the two Rust servers;
do not "restore" a Python-first framing in docs or on the site.

**One on-disk format: mongod 8.2's own** (store format 16, from
`tasks/mongod-storage-model-plan.md`): `_mdb_catalog`, a WiredTiger table per
collection and per index (`collection-<UUID>`, `index-<UUID>`, KeyString
keys), `local.oplog.rs`, `sizeStorer`, `journal/` and `storage.bson`, with
`secantus.format` recording the version. Between the two RUST servers it is a
compatibility promise -- breaking it is silent data loss -- and a store in an
older layout is refused by name, with dump-and-restore advice (a layout change
moves the format number). Both directions with `mongod` are proven as a
hand-off, never at once: `mongod` 8.2 opens a store `secantusd-mdb` wrote, and
`secantusd-mdb` opens one `mongod` wrote, stopped cleanly or killed, refusing
by name what it cannot serve (time series, some index kinds). Cross-protocol
between the Rust servers is proven in ONE direction and never concurrently
(measured 2026-09-18, pinned in `tests/test_rust_pgserver_slice.py`):
  - SQL -> MongoDB **works**: a `secantusd-pg` table reads back through
    `secantusd-mdb` as a collection, with the `PRIMARY KEY` as `_id`.
  - MongoDB -> SQL **does not**: the Rust PG server resolves names through
    `__sql_catalog__`, which only `CREATE TABLE` writes. The Python SQL layer's
    sampling of uncatalogued collections does NOT carry across.
  - **Not at the same time.** WiredTiger's exclusive file lock makes the second
    server exit. "Point both at one directory" is a HAND-OFF, never concurrent
    serving -- do not write it on a page as though both can serve at once.

The import package is `secantus`; the public Python class is `SecantusDBServer`.

**Distribution: crates, tagged binaries, and the PyPI wheels of both Rust
servers.** The `secantus-mdb` crate (`secantusd-mdb`, `secantus_mdb::Server`)
plus `secantusdb-v*` binaries, and the `secantus-pg` crate plus `secantusd-pg-v*`
binaries. Since 2026-11-16 (Joe) the `SecantusDB` project on PyPI is back,
with different contents: `publish-pypi.yml` repackages the released
`secantusd-mdb`, the in-process extension `_secantus_server` built beside it,
and the newest released `secantusd-pg` into two wheels per platform (Linux
x86_64, macOS arm64, and from the first `secantusdb-v*` release after
2026-12-15 Windows x86_64 (`win_amd64`), which carries `secantusd-pg` only
once the bundled release has a Windows archive: `release-pg-binaries.yml`
builds one since 2026-12-25, and `0.1.0-beta.21` and older have none),
versioned as the MongoDB server
(`0.5.3-beta.196` -> `0.5.3b196`), with the `secantusdb` launcher
(`packaging/pypi/`). It runs after every `secantusdb-v*` release; nothing is
compiled in it. The wheel carries **no Python server**, and no other PyPI
project exists.
**`MongoServer()` runs the MongoDB server in-process by default** (Joe,
2026-11-19, `tasks/plan-python-embedded.md`): the `cp310-abi3` wheel installs
the extension as `secantusdb._secantus_server`; `MongoServer(embedded=False)`
runs the binary as a child process, and the `py3-none` fallback wheel (for
free-threaded CPython) raises a named error rather than silently falling
back. `PostgresServer` stays a child process. This retires the old rule that
the embedded handles were a source-build tool never to be documented as
something `pip install` provides: the in-process `MongoServer` is exactly
that. `RustServer` itself, and `PgServer`, are still documented only for
source builds.

**In scope:** the subset of the MongoDB wire protocol that `pymongo` actually emits — connection handshake, CRUD, cursors, aggregation, findAndModify, and **change streams** (single-node, oplog-backed; collection / db / cluster scope; resume tokens; `fullDocument: "updateLookup"`; `fullDocumentBeforeChange` pre-images; `awaitData` blocking; `$changeStreamSplitLargeEvent` — an event over the BSON limit is split into fragments; on the Rust server a smaller one carries no `splitEvent`, as on `mongod` 8.2.11, while the Python server stamps `{fragment: 1, of: 1}` on every event).

**In scope on the SQL side:** the subset of the PostgreSQL wire protocol real
clients emit — the extended query protocol (Parse / Bind / Describe / Execute),
prepared statements and portals, text *and* binary formats, transactions with
savepoints and two-phase commit, `COPY`, server-side cursors, `LISTEN` / `NOTIFY`,
and the catalog tables a client introspects. The scope is set by what psycopg's
own test suite reaches for, not by a feature list.

**Explicitly out of scope:** real replica sets, sharding, multi-node consistency —
and their SQL equivalents (streaming replication, hot standby). SecantusDB advertises itself as a single-node `secantus` replica-set primary in the `hello` reply (so `pymongo`'s topology machinery accepts change streams), but the topology is fictional — there are no other members, no elections, no cross-node oplog. If a feature only makes sense in a multi-node deployment, SecantusDB does not implement it.

The audience is anyone who wants a single-node MongoDB or PostgreSQL
database that is one self-contained binary — for an application, in a
container, embedded in a program, or in a test — behaving as the real
product does within that scope. Positioning stays modest about maturity
(it is a beta; no production-proven or SLA claims) but never frames it as
a toy.

**Performance work belongs to the Rust servers.** A benchmark that shows a
Python server slow is reporting the design, not a regression. Route latency /
throughput / concurrency work to `crates/`.

## Design constraints

- **mongod 8.x is the only version we target.** Not just the error surface —
  every behaviour. When 8.x and 6.0 disagree, **8.x is right by definition**
  and matching 6.0 is a bug. Probed against 8.2.1 and 8.2.11. Do not add
  6.0-compatibility branches, and do not "fix" a difference that only appears
  on 6.0.

  Evidence for the Rust MongoDB server is what CI runs against a live mongod
  8.2: the backlog gap / `backlog_fixed` tests and `tests/mongod_live/`
  (`tests/test_mongod_differential.py` targets the Python server).

  "Stable within a major" is a default, not a guarantee (measured
  counterexamples, and stale "probed 6.0.16" comments: `differential-probe`).
- **No reading mongod's source** (Joe, 2026-12-29). It is under the SSPL, and
  code taken from it carries that licence into SecantusDB. No session or
  subagent opens, fetches, searches or quotes it -- its `.cpp`, `.h` and
  `.idl` files or its own tests, online or in a local copy. mongod's behaviour
  comes from its public documentation and from probing a running `mongod`.
  Files here that say they were ported or transcribed from it are to be
  replaced; do not extend them or copy from them. "Most faithful" and "model
  the mechanism", below, are limited by this rule for the MongoDB server;
  PostgreSQL's source is not part of it.
- **`pymongo` is the conformance target.** Behaviour is "correct" when a `pymongo` client cannot tell SecantusDB apart from a real `mongod` for the operations it supports. When in doubt, write a test that runs the same code against `pymongo` → SecantusDB and `pymongo` → real MongoDB and assert the responses match.
- **Every server's exemplar is the REAL product it imitates, never another
  SecantusDB server**: the MongoDB servers' exemplar is **`mongod`**, the PG
  servers' is **PostgreSQL** -- never the Python server or `secantus.expressions`.

  **Comparing two SecantusDB servers to each other is a DRIFT detector, not a
  correctness check.** It tells you the two moved apart; it never tells you
  which one is right, and it is silent when both are wrong together. When they
  disagree, probe the real product and move whichever side that says is wrong —
  do not reason about which looks more correct.

  (The 2026-09-08 `$asinh` incident that set this rule: `differential-probe`.)

  A deliberate divergence from the exemplar is Joe's call, and stays as narrow
  as what he actually authorised — a decision about last-digit rounding does not
  license returning a different answer.
- **When the real product answers from state a server does not keep, model
  the real product's mechanism -- never a stand-in of our own** (Joe,
  2026-10-14: "We always choose the Postgres model"). Build that state the
  way PostgreSQL (or `mongod`) keeps it: what it persists, what survives a
  restart, what moves it. A value that is merely consistent with itself is
  not the model. (The `age(xid)` case that set the rule: `rust-pg-server`.) When
  the real mechanism is out of reach, refuse by name (0A000) and put it in
  the backlog; a plausible stand-in is a decision for Joe, never the
  default.
- **Always the most faithful PostgreSQL implementation** (Joe,
  2026-10-25). When there is more than one way to close a gap, build the one
  closest to what PostgreSQL itself does -- its algorithm, its data
  structures, its order of checks and its messages -- even when a cheaper
  approximation would pass today's test. Size and cost are reasons to
  sequence the work, never to settle for less. When a decision goes to Joe,
  put the most faithful option first and recommend it; his answer has been
  the faithful one every time (SSI ported from `predicate.c`, the B-tree and
  hash page models, `nodeToString` for `pg_rewrite` rather than baked
  trees).
- **Wire-protocol fidelity over feature completeness.** Prefer returning a faithful "command not supported" error over a half-implemented feature that silently diverges from real server behaviour.
- **Ease of use for the beginning programmer:** starting a server (from a program, a script or a test) should be one or two lines, with no external processes to manage.

## Never ignore or discount an error — this is a database

SecantusDB stores data. In a database, an error is a **correctness and durability signal**, never noise to step over. Every error, panic, warning, or failed assertion — especially from the storage engine (WiredTiger) — is treated as a real bug until proven otherwise by a root-cause diagnosis.

- **Never dismiss, deselect, suppress, or "retry past" an error to make output green.** A `WT_PANIC`, a checkpoint failure, a `WT_ROLLBACK`, a "the system must restart", a corrupted-read, a swallowed exception in a write path — each means data may be wrong or lost. Reproduce it (a focused harness like `invoke rust-stress`), find the actual cause, and fix that cause.
- **"Flaky", "environmental", "only under load", "only in parallel" are descriptions of a bug, not excuses to ignore one.** A storage engine that panics under stress is broken even if a single-threaded test passes — stress is exactly when databases must hold. Diagnose the race / resource / lifecycle issue and fix it.
- **A test failing is the system telling you something true.** Before reaching for a skip/xfail/deselect, prove the failure is a test artifact unrelated to data integrity — and even then prefer fixing the test over hiding it. Deselecting a storage test to get a clean run is how silent data loss ships.
- **Surface errors faithfully.** Don't downgrade a storage error to a generic message, don't `let _ =` away a `Result` on a write/commit/close path, and don't report "done" while an error was logged. If a write, checkpoint, or connection close errored, that is the headline, not a footnote.
- **A test that does not COMPLETE is a failure, not a skip — and never a pass.**
  A hang, a timeout kill, a crashed runner, a suite that stops part-way: each
  means the thing it was checking went unchecked, and the result is unknown, not
  good. Never let a run that did not account for every test it started be
  reported as a rate, a pass, or a green tick.

  Compare tests STARTED against tests that REPORTED, and fix the hang, not
  the timeout (the Go gauge's false 100.0%: `measuring`).
- **Never skip or hide a failure to get a clean run.** No `-k`, `--deselect`,
  `-skip`, `xfail`, try/except-pass, or quietly narrowed include list to make a
  red thing green. If something genuinely does not belong in a gauge's scope, it
  is **excluded in the curated include list with a written reason naming what is
  lost** — which is a scope decision anyone can read and argue with, not a
  disappearance. A skip whose comment says "flaky" or "fails in CI" is the
  smell; a skip whose comment says what it measured and why that is out of scope
  is a decision.

## Architecture

The layer map, the WiredTiger table layout the servers share, the index
planner (equality / range / compound / multikey / partial / sparse / TTL /
geo), the oplog and change streams were first built in the Python server and
are described in the **`python-servers` skill**. Read it before changing the
storage layout or index planning on either side: the Rust storage ported those
helpers, and the parity suites do not cover them. The Rust crates mirror the
layers (see "Engines" below).

**The Rust MongoDB server reproduces mongod's `explain`, plan cache and document order** -- read the `rust-mongodb-explain` skill before changing the router or the planner, and run its sweeps (`tools/probes/explain_commands.py`, `tools/probes/find_order.py`).

### Type-mapping strategy (the critical decision)

Documents are stored as **opaque BSON blobs**. All filtering, projection, sorting and updates happen in the engines (`secantus-core` on the Rust servers) after decoding. The storage layer never inspects document content. This is deliberate: SecantusDB's whole point is that `pymongo` cannot tell us apart from `mongod`, and any lossy intermediate representation (JSON, native column types, etc.) would break that for ObjectId / Decimal128 / int32-vs-int64 / Date-with-tz / Binary / Regex.

Secondary indexes are WT indexes over typed sort-key columns derived from BSON values -- not JSON, not coerced numerics (`rust-mongodb-explain`).

### Engines: four separate servers

A user runs **one** server -- never a per-operator / per-`Storage` selection
inside one request path. The Rust MongoDB server is self-contained Rust; its
Python handle is only a launcher, never an operator. The Rust PG server parses
SQL with `libpg_query`, plans it in `secantus-pgplan` and executes it in
`secantus-pg`: expressions, joins, aggregates and functions are its own. It
borrows only `secantus-core`'s filter matcher (`query::matches`, for the
filters its scans evaluate) and BSON ordering; what the two servers really
share is `secantus-storage`. It builds from **its own directory**
(`./inv rust-pgserver-build`). **Before any work on it, read the
`rust-pg-server` skill.**

#### Versioning: three independent version lines

The three lines (Python package, Rust MongoDB lockstep crates, Rust PG crates) are described in the `secantusdb-release` skill.

Bump a Rust line with `./inv rust-version-bump --to <version> [--line pg]`,
never a blanket substitution across `crates/`, which would fold the PG crates
into the MongoDB line. Release mechanics: the `secantusdb-release` skill.

**No version bumps in feature PRs.** The Rust versions are assigned at release
time, so a feature PR touches no `version` line (concurrent PRs collided on
it); describe the change in a `changelog.d/` fragment instead.

**The authoritative plan is `tasks/rust-server-plan.md`**; read it before Rust-side work.

The Rust side is a Cargo workspace under `crates/`: `secantus-core` (pure-Rust
engines + geo + aggregation, **no PyO3**), `secantus-storage` (the full WT-backed
`Storage`, pure-Rust), `secantus-wt` (the WT FFI), plus thin PyO3 binding crates
(`secantus-core-py` → the `_secantus_core` abi3 extension). The PyO3-free split is
exactly what lets the Rust server / standalone `secantusd-mdb` binary reuse the
engines.

- **The parity suites (`tests/test_rust_*_parity.py`) no longer run in CI**
  (2026-10-20); a local parity failure is not a bug report (`python-servers`).

## Tooling

- **Ad-hoc reproducers and cross-driver smokes use `127.0.0.1:27018`** (clear of a real `mongod` on 27017; gauges use ephemeral ports).
- Python 3.12 pinned via `.python-version`. Managed with `uv`. Always invoke Python via `uv run python -m ...` so `pyenv` doesn't intercept.
- Build/admin tasks: `tasks.py` (`invoke`). `invoke test`, `invoke lint`, `invoke fmt`, `invoke docs`, `invoke serve`.
- **Use the graphify code graph to save tokens, and refresh it at every
  session start** (Joe, 2026-11-11). `graphify update .` in the main checkout
  re-extracts changed code with no LLM, in under a minute (`start-session`
  step 1a). Before reading files broadly to answer a structural question --
  what calls X, how A reaches B, what a symbol does -- ask the graph first:
  `graphify query "..." --budget 1500`, `graphify explain "<symbol>"`,
  `graphify path "A" "B"` (from a worktree, add `--graph
  "$(dirname "$(git rev-parse --path-format=absolute
  --git-common-dir)")/graphify-out/graph.json"`, the main checkout's graph
  on either machine). Install with `uv tool install graphifyy`; a machine
  with no graph yet builds it with the same `graphify update .`. For a literal
  string -- an error message, a SQLSTATE, a function name -- grep is cheaper
  and exact: a query for the GROUP BY constant check returned MongoDB nodes.
  A graph you could not refresh is not current; say so and use grep.
- **Admin-UI screenshots are generated, never hand-captured** (`invoke
  admin-screenshots`), and regenerated on every release. Details: the
  `secantusdb-release` skill.
- `pytest` with `pytest-xdist` parallel by default (`addopts = "-n auto"`).
  Tests must use `port=0` and a unique `storage_path` per test (`tmp_path`).
  Python-`Storage` test modes (fast / durable): `python-servers`.
- **Never use a mock storage** -- always real WiredTiger (`python-servers`).
- **Driver-conformance gauges** -- thirteen MongoDB-driver gauges and seven SQL
  ones run **unmodified** upstream test suites against SecantusDB (invocation,
  toolchains and quirks: `/conformance-gauges`). The weekly `validate.yml`
  runs every gauge against a Rust server, as a `*-rust-server` lane: the
  MongoDB drivers against `secantusd-mdb`, the SQL gauges (`--server rust`)
  against `secantusd-pg`. **Keep `invoke validate-all
  --jobs` at 4 or fewer** (1 for a committable number): beyond that CPU
  contention flakes timing-sensitive tests. The C++ gauge binds port 27017.
- **Run full gauges in a sub-agent**, not the main session, and use `invoke
  validate-one <nodeid> --server <python|rust>` to iterate on one test. Always
  pass `--server`; see the `measuring` skill.
- **Long runs go through `scripts/detached_run.py`**, not a bare background
  shell, which a supervisor reaping its process group kills mid-run
  (`build-and-test` has the commands).
- **The Rust servers are built with PGO** on top of LTO. The wheel extension's
  profile is committed at `crates/pgo/_secantus_server.profdata.tar.gz` (do
  not delete it; refresh with `invoke rust-pgo-refresh`); the release binaries
  collect theirs at release time. Details: `build-and-test`.
- WiredTiger is **vendored** at `vendor/wiredtiger` (mongodb-8.2.11, WiredTiger 12.0, as mongod 8.2 ships it). Fix
  WiredTiger-side problems by extending a `cmake/patch_wt_*.py` patcher, never by
  editing the submodule; two patchers change behaviour (group commit under
  `dsync` / `fsync`), and three builds must apply the same list. Details, and
  the wheel matrix: the `build-and-test` skill.
- **Sync with `./inv sync`, never a bare `uv sync`**: `uv sync` does not
  rebuild the `secantus-core` path dependency, and a sync without the `rust`
  extra uncollects ~1,700 parity tests while still exiting 0 (`batch-worktree`).
- To run a single test serially: `uv run python -m pytest -n0 tests/path::test_name`. The `-p no:xdist` form fails because `addopts` still injects `-n auto`.
- Sphinx docs in `docs/` (Markdown via `myst-parser`, furo theme). Built with `-W` (warnings-as-errors). `invoke docs` to build, `invoke docs-serve` to preview.
- Never run `uv publish` / `twine upload` or push a `vX.Y.Z` tag: the PyPI
  wheel publishes only from `publish-pypi.yml` (see Distribution, above).
- The on-disk repo path is `/Users/jdrumgoole/GIT/SecantusDB`. The **import package** is `secantus` (`src/secantus/`, `import secantus`); the distribution name in `pyproject.toml` is `SecantusDB`.

## Releases and website

Both are skills, `secantusdb-release` and `secantusdb-website`, under
`~/.claude/skills/` (edit them there, not here). Without loading them:

- **A Rust server release ends at the live site, not at the GitHub Release.**
- **Website content lives on `main`**: edit `website/` on a short branch, PR,
  then `invoke deploy` from `main`. Its performance numbers and driver panels
  are generated -- never hand-edit them.

## Backlog of stubs and stopgaps

The backlog is the canonical list of commands that are stubbed, features with simplified implementations, and work explicitly deferred from a slice. It is **four files, one per server** (split from the single `tasks/backlog.md` on 2026-10-14, which is now their index):

| file | server |
| --- | --- |
| `tasks/backlog-rust-mongodb.md` | the Rust MongoDB server, and the Rust storage both Rust servers use; also CI / build / release items no one server owns |
| `tasks/backlog-rust-postgres.md` | the Rust PostgreSQL server |
| `tasks/backlog-python-*.md` | the deprecated Python servers and admin UI -- **a record, not worked** |

**The backlog is frozen** (Joe, 2026-12-19; `tasks/plan-final.md` rules
1-2): no new item is filed. What you find is fixed in the branch that found
it; `tests/test_backlog_markers.py` fails on an ID above RM-10085 / RP-2145
or on a growing open count. The only written-down finding is a hand-off
line in the plan's section 6, for a fix on another platform or server.

**When you fix an item, delete its lines** — the files hold open work only, and git history and `changelog.d/` hold what is finished (`tests/test_backlog_markers.py` fails on a ticked `- [x]` item). Future sessions should treat these files as load-bearing — they are the only honest record of where SecantusDB's behaviour diverges from the real products. A section number (`7.077`, `§3.1`) means the same section it did in the single file.

**Working items unattended: `scripts/fix_one.sh -p postgres [RP-nnn]`** runs one
`/fix-one` in a fresh headless session; `scripts/fix_many.sh -j 2 -i pg-batch
postgres <n>` runs n of them in two lanes (three when this is the 12-core
Mac's only session; never three on the M1), each lane in its own reused worktree and each fix landing on
the `pg-batch` integration branch after the local `gate_pg.sh --fast`, then
`scripts/land_batch.sh pg-batch <batch pid>` lands that branch on `main` in
snapshot PRs, each after green CI
(start it through `scripts/detached_run.py`; the `fix-one` skill has the
detail). MongoDB: `fix_many.sh -i rm-batch -l <ids> mongodb <n>`, gated by
`scripts/gate_rm.py`.

**Every Rust item is a failing test with prose attached.** Each carries a permanent `Backlog-ID:` (`RM-nnn` / `RP-nnn`) and a `Verify:` line naming a gap test under `tests/backlog/` -- asserting the real product's answer, so it fails while the item is open -- and `python tools/backlog.py verify` runs them all (OPEN / FIXED? / BROKEN / UNCHECKED). A fix turns its gap test into the regression test and the `changelog.d/` fragment names both (`Fixes RM-142 (tests/...::test_x)`), so every fix stays traceable to the test that proves it. **The `backlog` skill is the protocol: read it before filing, working or closing an item.**

## Finding bugs: run it against the reference server, don't reason about the source

Every bug found in the 2026-08 sweeps came from **executing behaviour and
comparing against a real server**, not from reading code or the backlog, and
estimates from reading code have been wrong in BOTH directions (a one-line fix
filed as a 16-site refactor; a "planner slice" that already existed).
**Reproduce an item before working it, and size it from a probe.**

**Read the `differential-probe` skill before probing.** It has the reference
servers on this box (mongod 8.2.11 on `PATH`, 6.0.16 and 8.3.4 by Cellar path;
PostgreSQL 15.20 on port 5415 and 14), the probe recipe, the four ways a probe
lies, and the bug shapes worth grepping for (user paths as dict keys, comments
citing the other engine, Python `==`/`hash()` for a BSON semantic, serde BSON
decodes in the Rust servers, missing conflated with null). Cite the exact
`mongod --version` you measured: a patch bump has changed an error message.

A probe that finds something belongs in a test, or the next session re-finds
it. For the Rust servers that is a regression test beside their own tests
(for the MongoDB server, a
comparison no backlog item asked for goes in `tests/mongod_live/`, which CI
runs against mongod), not `tests/test_mongod_differential.py`, which targets
the deprecated Python server.

**Parity is not correctness** (`$bucket`, `$densify`, `$stdDev*` were wrong in
both engines): leave the other SecantusDB server out of any correctness check.

**Before quoting any number** -- a gauge rate, a suite count, a benchmark, a
corpus divergence count -- read the `measuring` skill.

## CI is load-bearing — failures are serious bugs, not flakes

After every push (to a feature branch via PR — the default — or to `main`), check the corresponding GitHub Actions run and **resolve any failures before moving on**. CI is the source of truth. Procedure, the docs-only `paths-ignore` exception and the failure-pattern catalog live in `/ci-check` (add new patterns there). **Watch the PR's run, not `main`'s**; a `cancelled` run means you superseded it with a newer push.

## Parallel sessions and subagents: a machine-wide budget

Joe works on **three machines**, and every configuration below is current.
Read which one you are on before sizing any work (`sysctl -n hw.ncpu
hw.memsize` on the Macs, `nproc; free -g` on Linux); the limit is the machine, not the session, so it is shared by
every session on it:

| machine | cores | memory | build/test budget |
| --- | --- | --- | --- |
| the 12-core Mac | 12 | 32 GB | 4 agents x `CARGO_BUILD_JOBS=3` = 12, across two sessions |
| the Apple M1 | 8 (4 performance + 4 efficiency) | 16 GB | **six cores** (Joe, 2026-11-25: "Keep it to six cores"): two `fix_many` lanes x `CARGO_BUILD_JOBS=3`, `SECANTUS_LOAD_CEILING=6` |
| the Linux box (Ubuntu 24.04 on WSL2) | 16 | 11 GB | **two building agents x `CARGO_BUILD_JOBS=4`**, `SECANTUS_LOAD_CEILING=12` (Joe, 2026-12-02); memory, not cores, is the limit: two fat-LTO links at once is the ceiling |

- **At most 2 agents that build or test per session** (4 across two
  sessions on the 12-core Mac). Each compiles its own worktree (a
  WiredTiger-linked `cargo build` is several minutes and about 1.3 GB of
  `target/` for the server binary alone, more as the other crates build).
- **Every one of them sets `CARGO_BUILD_JOBS=3`** (and `cargo test --
  --test-threads=4`). Cargo's default is one job per core, so each agent
  alone would take the whole machine: on the 12-core Mac 4 agents x 3 jobs
  = 12, one job per core.
- **On the M1, two building lanes are the whole budget**: no third lane and
  no gate or build of your own beside two running lanes -- run your own in
  the gap between batches, or in place of a lane. Three lanes held its load
  average at 9-11 (2026-11-25); two held it at 3-7, no swap.
- **Agents that only read, search or probe a running server** (no cargo, no
  pytest) are cheap: one or two more per session on top of the builders.
- Count what is ALREADY running before spawning: another session's agents
  are invisible to you, so ask, or read `uptime`. A load average well above
  the machine's core count (12, or 6 on the M1) means the budget is spent.
- `SECANTUS_LOAD_CEILING` and `CARGO_BUILD_JOBS` are read when a batch
  starts: set them at launch, since a running batch cannot be throttled.

(Measured 2026-10-15: eight agents at cargo's default jobs held the load
average at 66 on 12 cores.)

The same arithmetic is why `invoke validate-all --jobs` stays at 4 or fewer
(Tooling, above): do not run a gauge sweep beside building agents at all.

## Conventions for changes here

- **Never commit build output or any other generated binary.** No cargo
  `target*/` directory, no `.so` / `.dylib` / `.a` / `.rlib` / `.o`, no
  executable, no wheel or sdist, no `.profraw`, no core dump, no database
  store. Source and small hand-made fixtures only.
  **Read `git status --short` before every `git add -A`**; the guard test
  and the PGO-profile exception: `batch-worktree`.
- **Never create a file outside the repository directories** (Joe,
  2026-10-29): not in `/Users/jdrumgoole/GIT` beside the worktrees, not in
  `~`, not in `/tmp` or a scratchpad. Command logs, ad-hoc scripts, probe
  stores and copied binaries go in the worktree's own `.scratch/`
  (git-ignored), so they go when the worktree does. Keeping a log out of git
  by redirecting it to `../x.log` (or `../../../x.log` from a crate) is how
  80 logs, 167 MB, piled up in `/Users/jdrumgoole/GIT` from sessions and
  their subagents by 2026-10-29, where nothing removed them. Brief a
  subagent with the `.scratch/` path. In the shared main checkout, delete
  what you put in its `.scratch/` before the session ends;
  `session-cleanup` checks both.
- **One session works on ONE Rust server: the PostgreSQL server or the
  MongoDB server, never both** (Joe, 2026-10-14). The two share
  `secantus-storage` and the WiredTiger build, and parallel sessions on each
  side kept colliding in that shared code and in each other's branches. Pick
  the side at the start of a session (`tasks/backlog-rust-postgres.md` or
  `tasks/backlog-rust-mongodb.md`) and stay on it; an item on the other side
  goes to a session working that side. A change the item needs in the shared
  storage crates is fine -- say in its PR that the other server links it.
- **Claim a backlog item before working it — the claim is a PUSHED branch.**
  The same item has been built twice by parallel sessions. Check
  `git ls-remote --heads origin` and `gh pr list --state open` first,
  **reproduce the item** (the backlog lags reality in both directions), then
  create the branch and push it before the first commit. Never delete or
  force-push another session's claim branch. Details: `batch-worktree`.
- **Batch several slices into ONE branch and PR — do not run the full suite per
  small feature.** The suite is ~6,000 tests and 12–13 minutes; running it after
  every one-file change makes the ceremony cost dwarf the work. Instead:
  - while iterating, run only the **targeted** tests (`uv run python -m pytest
    -n0 tests/test_x.py`) plus whatever proves the slice;
  - run the **full suite once** at the end, before the batch's commit;
  - one PR, one CI watch, one merge, one teardown per batch. An incidental
    discovery is folded into the batch or written down, never its own cycle.
- **Major features and non-trivial updates go in a git worktree on a feature branch — never directly on `main`.** New CRUD operators, aggregation stages, storage-layer changes, wire-protocol additions, indexing work, and similar multi-file changes all qualify. Trivial one-file tweaks (typo fixes, single-line config edits) skip the worktree but still land on a short branch and PR. Create a worktree alongside the repo: `git worktree add ../SecantusDB-<branch> -b <branch>`. Develop and run the full test suite (and `./inv rust-gate` for Rust-server work) there.
- **Pin a detached worktree to a commit for any timing measurement** (`measuring`).
- **Land via branch push + PR, not `git push HEAD:main`.** Push the feature branch (`git push -u origin <branch>`) and open a PR (`gh pr create --base main`); let CI run on the PR, then merge when green. **Never push straight to `main`**: CI concurrency is per-ref, so sessions sharing `main` cancel each other's runs.
- **Cleaning up is part of finishing the work.** Tear down the branch and
  worktree in the SAME session that merges (worktree before branch; `-D` only
  after `gh pr view <N> --json state` says `MERGED`), and never remove a
  worktree, branch or stash you did not create in this conversation. The
  sequence and its traps: `batch-worktree`. Everything else a session leaves
  running: `session-cleanup`; closing a whole session: `close-session`;
  opening one: `start-session`.
- **Record the changelog with a fragment, not by editing `docs/changelog.md`.** A feature PR adds one file `changelog.d/<short-slug>.md` holding a single entry (a `###` headline + prose lede + `#### Added` / `#### Fixed` / … sections, no version number or `##` header) — see `changelog.d/README.md`. **Never edit `docs/changelog.md` or bump a version in a feature PR**; `invoke changelog-collate` folds fragments in at release.
- Layer boundaries to defend: the wire layer never knows about commands; the command layer never knows about SQL; pure operator engines (`query`, `update`, `expressions`, `aggregate`, `projection`) take only docs in and out, no I/O.
