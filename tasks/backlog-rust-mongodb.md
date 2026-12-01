# Backlog: the Rust MongoDB server

A living list of where this server does not yet behave like the real
product it stands in for: stubs, stopgaps, deferred work and known bugs.
Update it when you stub something, defer a slice, or find a limitation, and
delete an item's lines when you fix it -- finished work lives in git
history and `changelog.d/`, not here. Don't add work that already has a fix
in flight; that lives on its branch and PR.

The backlog is four files, one per server:

| file | server |
| --- | --- |
| `tasks/backlog-rust-mongodb.md` | the Rust MongoDB server, and the Rust storage both Rust servers use; also CI, build and release items no one server owns |
| `tasks/backlog-rust-postgres.md` | the Rust PostgreSQL server |
| `tasks/backlog-python-mongodb.md` | the Python MongoDB server (and the admin UI) |
| `tasks/backlog-python-postgres.md` | the Python PostgreSQL / SQL server |

An item about more than one server is in each file it concerns. Section
numbers (`7.077`, `3.1`, ...) are the ones the single `tasks/backlog.md`
used, kept so the code comments that cite them still resolve.

**`- [ ]` is open work, and every item here is open.** An open item's bold
headline must not read as finished: if completed context belongs in it,
lead with `**OPEN —` (`tests/test_backlog_markers.py`).

**Every item carries `Backlog-ID:` and `Verify:` lines.** `Verify:` names a
gap test under `tests/backlog/` that asserts the real product's answer and so
fails while the item is open, or says why none can (`none -- ...`).
`python tools/backlog.py verify` runs them all; the `backlog` skill
(`.claude/skills/backlog/SKILL.md`) is the protocol for filing, working and
closing an item.

**Reproduce an item before working it** -- a probe, the failing test, the
query -- and size it from that, not from the text. Entries here have
described work as missing that was done, and understated bugs by naming one
symptom of several. Correct a superseded entry rather than adding a newer
one beside it.

## Open from the 2026-08-26 triage

- **Scope decision — `$where` and `$function`** need a JavaScript engine.
  Neither server has one, and none is planned (WONTFIX).

## 2. Stopgaps (functional but with significant limitations)

These work end-to-end but cut corners.

- **Scope decision — `top` classifies `collMod` as a write.** mongod bumps
  `total` for `collMod` but neither `readLock` nor `writeLock`; this server
  counts it under `writeLock`. The shape matters to mongotop and this
  asymmetry does not, so it is not reproduced.
- [ ] **Index collation `numericOrdering`** falls back to COLLSCAN: index keys
  cannot encode it (it would need a length-prefixed digit-run encoding to stay
  byte-sortable; `secantus-core/src/sortkey.rs` says so). Strength 1/2/3 and
  `caseLevel` work across single-field and compound indexes. See
  `docs/indexes.md` "Per-index collation".
  Backlog-ID: RM-003
  Verify: none -- storage-internal COLLSCAN (performance); results, order and explain executionStats under numericOrdering already match mongod
- [ ] **`secantusd-mdb service install` has no Windows support.** On macOS
  it writes a launchd LaunchAgent and on Linux a systemd user unit; on
  Windows it refuses ("supports launchd (macOS) and systemd (Linux)"). A
  Windows service needs the Service Control Manager: the binary answering
  its start / stop control requests (the `windows-service` crate) or a
  wrapper, registered with `sc.exe create`.
  Backlog-ID: RM-730
  Verify: none -- needs the Windows Service Control Manager, and no backlog lane runs on Windows

## 3. Deferred work (skipped from a slice, ready to come back)

- [ ] **A PITR archive cannot prove that nothing was truncated between two
  segments.** The oplog's own mark of where it begins is mongod's, the
  `initiating set` entry (`oplog_reaches_genesis`); a segment's `prev` is 0
  for an oldest entry that is it, else the end of the newest segment in the
  archive, else `first - 1`. When the archive was off for a truncation (a
  restart without `--oplog-archive-dir`) and on again, the chain claims an
  abutment it cannot know, and a restore across the gap replays without the
  truncated entries. The marker that said so (`secantus_oplog_meta`'s
  `pruned` row) has no mongod equivalent and went with format 6. Options:
  (a) the archive records, in its own directory, the position its last
  segment ended at and each truncation made while it was off; (b) segments
  overlap by one entry, which proves abutment from the entries alone but
  keeps the newest archived entry in the oplog; (c) restore refuses a base
  older than the first segment unless the oplog reaches genesis. A decision
  for Joe.
  Verify: none -- a design decision about the PITR archive's chain; no mongod behaviour to compare
  Backlog-ID: RM-737
- [ ] **`--oplog-retention-seconds` (default 3600) truncates entries mongod
  would keep.** mongod holds its oplog to its size and a `minRetentionHours`
  floor; it has no age limit. This server also deletes entries older than the
  retention window whatever the size, so an idle store loses its oplog's
  history in an hour. Removing the default (or the knob) is a decision for
  Joe: `docs/recovery.md` and the change-stream pages describe it as the
  recovery window.
  Verify: none -- a design decision; the difference needs an hour of idle time to observe
  Backlog-ID: RM-738

- [ ] **OPEN — Rust MongoDB server on Linux under `--sync-on-commit`: not
      measured.** It runs the same patched WiredTiger as the Rust PostgreSQL
      server (`cmake/patch_wt_fsync_group.py`, one `fsync` credited with
      every commit already written under `method=fsync`), which was measured
      and hard-reboot-tested only through `secantusd-pg` on a DigitalOcean
      `c-16`. The PostgreSQL server's zero-filled log
      (`server::zero_filled_log`) is set by that server only. See the Rust
      PostgreSQL backlog's §3 Linux durable-writes entry for method.
      Backlog-ID: RM-004
      Verify: none -- Linux fsync durability measurement needing a hard reboot

- [ ] **Rust MongoDB server is 0.72x-0.76x mongod's throughput on
  incompressible data; p99.9 1.3x-1.8x (2026-10-08)**: the three-droplet
  comparison on DigitalOcean (`c-4` server, 2 x `c-2` clients, 16 workers
  each), **8 KiB incompressible documents**, 70/20/10 insert/find/update mix,
  4G WT cache both, three interleaved passes, against mongod 8.0.32: three
  runs gave 0.72x / 0.72x / 0.76x throughput, p50 1.23x-1.32x, p99
  1.39x-1.49x, p99.9 1.26x-1.77x. Both engines server-CPU-bound with clients
  idle. Published in `docs/benchmark.md` (the source of truth for the
  numbers); reproduce with `invoke do-bench --repeat 3 --payload random`.
  The 72x p99.9 of 2026-08-21 was zlib (`deflate` was 65% of server CPU)
  and is gone since the default block compressor became lz4. What remains is
  a throughput gap no longer dominated by any single cause; the p99.9 ratio
  swings droplet to droplet, so read only the throughput ratio as stable.
  Backlog-ID: RM-005
  Verify: none -- throughput benchmark on DigitalOcean droplets


### 3.1 Authentication

- **OUT OF SCOPE (recorded): LDAP / Kerberos / GSSAPI / MONGODB-AWS /
      MONGODB-OIDC.** Each is its own slice with its own external-system
      dependency, and none of them is something an ephemeral in-process test
      server can satisfy without that system present. SCRAM-SHA-256 and
      MONGODB-X509 -- the two the in-scope drivers exercise -- are shipped.
- **OUT OF SCOPE (recorded): internal cluster auth (keyfile / x509).**
      Only meaningful with replica sets / sharding, and `CLAUDE.md` scopes both
      out: there are no other members to authenticate to.

### 3.2 Change-stream limitations

Single-node change streams are implemented and conformant for typical pymongo `watch()` flows, but the following are deferred or intentionally diverge from real `mongod`:

- **DECIDED (single-node): read concern / write concern semantics.**
      Read concern is accepted and ignored. Write concern is NOT merely
      ignored: an unsatisfiable `w` (e.g. `w: 2` against the one-member set)
      is rejected as mongod rejects it, `{code: 100, codeName:
      "CannotSatisfyWriteConcern", errmsg: "Not enough data-bearing nodes"}`,
      on both servers. `j` and `w: "majority"` are honoured as mongod honours
      them: the Rust MongoDB server syncs the journal before acknowledging
      such a write (the implicit default included), and a journal flusher
      syncs every 100 ms for the rest (fixed 2026-10-20). `wtimeout` remains
      accept-and-ignore: one node has nothing to wait for.
- **INHERENT (recorded): the C-driver gauge tests a single-node
      surrogate cannot pass.** `/change_stream/live/read_prefs`,
      `/Client/command_secondary`, `/Collection/aggregate/secondary` and the
      four `/Client/select_server/*` tests need a real SECONDARY (skipped,
      with the rationale, in `c_validation/include_paths.py::SKIP_TESTS`);
      `/Client/ipv6/single` hardcodes `mongodb://[::1]/` on the default port
      and never reads `MONGOC_TEST_URI`, so no server-side change reaches it
      (it still shows as the gauge's failures). Multi-node is out of scope.

### 3.4 Multi-document transaction limitations

Known divergences, all deliberate:

- **OUT OF SCOPE (recorded): no `recoveryToken` / mongos pinning, no
      prepared transactions, no `maxCommitTimeMS`, no
      `serverStatus.transactions` metrics, no `afterClusterTime`
      enforcement.** Each is sharded- or multi-node-only machinery, which
      `CLAUDE.md` scopes out. (`$clusterTime` / `operationTime` ARE gossiped on
      every reply so drivers can send `afterClusterTime`; the value is
      accepted and ignored.)
- **EXPECTED-RED, not a defect: the three secondary-readPreference
      transaction tests** (`TestUnifiedRunCommand::test_run_command_fails_with_*secondary*`,
      `TestUnifiedReadPref::test_secondary_readPreference`). They fail with a
      client-side 30s `ServerSelectionTimeoutError`: the single-node replica
      set has no secondary to select, and the asserted server error can only
      come from a server that received the command. They fail on mongod
      configured the same way.
- **DECIDED (single-node): readConcern levels inside transactions are
      accept-and-ignore.** Every in-transaction read runs against the
      transaction's pinned WT snapshot regardless of level (`snapshot` is
      exactly that; `local` / `majority` / `linearizable` are
      indistinguishable on one node).

### 3.6 Test-cycle performance (deferred levers)

Full analysis + the measured scaling curve live in
`tasks/test-performance-plan.md`. **Won't-do:** I4 (xdist balancing) —
measured: the suite is I/O-bound with a ~177 s serial floor (fsync-bound) that
no rebalancing can touch.

**Constraint on CI disk headroom.** The `test.yml` durable-storage lane runs
the whole suite under `SECANTUS_FORCE_DURABLE=1`, and `tests/conftest.py` pins
`tmp_path_retention_policy="all"` (deleting a passed test's WT home
mid-session races WT's background threads → `WT_PANIC`). If the durable lane
keeps growing past the runner's disk, the next lever is a smaller
per-instance footprint — not a mid-session delete, which reintroduces the
panic.

Deferred, low value / risk — revisit only if inner-loop wall becomes a real
pain point again:

- **I2b — module-scoped server fixtures.** Convert the ~30 function-scoped
  `server(tmp_path)` fixtures to module scope (unique db/collection per test) to
  cut the *number* of WT open/close cycles. Modest upside (scaling curve shows
  the suite near its floor) and real risk: shared oplog / cluster-time across a
  module, so oplog / change-stream / reopen / capped / TTL-clock tests must stay
  function-scoped. Not worth it now.
- **V3 — `run-tests.php -j N` for the PHP-ext gauge.** Parallelise the ~712
  process-spawn `.phpt` runs. Blocked on flake risk: all `.phpt` hit one shared
  SecantusDB daemon — the contention CLAUDE.md flags at high concurrency. Needs
  a local PHP toolchain + a flake-diff-vs-serial run before adopting.
- **V2 — toolchain-daemon reuse in `validate-all`** (shared Gradle daemon across
  Java+Kotlin; dotnet incremental build; skip the gpg libmongocrypt re-verify
  when unchanged). Modest, and only affects the weekly CI wall.
- **Rewrite the test harness in Rust — INVESTIGATED, REJECTED (2026-08-29).**
  A clean full suite was 712 s wall but only 436 s CPU on 8 cores, so it is
  idle-bound, not CPU-bound; of the 281 ms per-test floor, 234 ms is inside
  WiredTiger's C library, ~37 ms is pymongo, and only ~10 ms is Python the
  harness owns. Optimistic ceiling for a total rewrite: ~2 % of wall. Full
  analysis: `tasks/rust-test-harness-investigation.md`.
- [ ] **L1 (WiredTiger-home clone) — remaining headroom.** `tests/wt_template.py`
  clones a pristine home per test for the files converted so far; the
  original count was ~48 more files that build a server by shapes other than
  `storage_path=str(tmp_path)` and still create a home per test. Compounds
  with making more of the 12 eager tables lazy (9.7 ms each, and it speeds
  both shipped servers' startup) and with I2b above. **Trap:** the
  `wt_template` import in `conftest.py` must stay *lazy* — see §11 of
  `tasks/rust-test-harness-investigation.md`.
  Backlog-ID: RM-007
  Verify: none -- test-harness speed lever (WT home clone)

## 4. Out of scope (intentional, with reasoning)

These are explicit non-goals. Don't add them without a reason.

- **Real replica sets / sharding** — depend on cluster topology and cross-node consistency. SecantusDB advertises `setName: "secantus"` to satisfy pymongo's change-stream topology check, but the topology is fictional — there are no other members, no elections, no cross-node oplog. Change streams are still in scope (single-node, oplog-backed); see `## 3. Deferred work / Change-stream limitations`.

    **Reading from a secondary is part of that non-goal** (decided 2026-09-27). There is no secondary to read from, so anything whose behaviour is defined by one is out of scope, not deferred. Three driver-gauge tests fail permanently on this and are accepted rather than tracked: `test_transactions_unified.py::TestUnifiedReadPref::test_secondary_readPreference` and the two `TestUnifiedRunCommand` read-preference cases (`test_run_command_fails_with_explicit_secondary_read_preference`, `test_run_command_fails_with_secondary_read_preference`). A permanently-red gauge test with a reason written down beats one quietly deselected — the pymongo pass rate carries the cost honestly.
- **`OP_COMPRESSED`** — no longer out of scope: the Rust server negotiates snappy, zstd and zlib since 2026-10-15; its `serverStatus` counters are RM-147.
- **Text search** (`$text`, `$meta: "textScore"`, text indexes) — would need a full-text index implementation.
- **Geo: exact mongod error-string matching** — chase work without a clear payoff unless a driver test pins exact wording.
- **`$where`** — runs JavaScript. We don't ship a JS runtime (confirmed by Joe 2026-10-16; MongoDB deprecated it in 8.0).
- **`$function`, `$accumulator`** (aggregation expressions) — same reason: both evaluate user-supplied JavaScript and need an embedded JS engine + sandbox + BSON↔JS shim layer. Would also require a `--javascriptEnabled` gate (mongod gates JS behind this; many prod deployments disable it). Adding the runtime would let us implement these three operators + `mapReduce` together for ~600–1000 LOC + a heavyweight binary dep (PythonMonkey / QuickJS / V8 — each with maintenance trade-offs). Most pipelines that reach for `$function` can be expressed in the existing aggregation expression library. **`lang: "python"` as a SecantusDB extension was considered and rejected (May 2026)**: would break the conformance contract (pipelines that work locally would explode in production with `Unrecognized lang value: 'python'`), and CPython's sandboxing story is worse than embedded JS engines. If a real user need ever surfaces, the right escape hatch is a server-side trusted-plugin registry — `{$secantusFunction: {name: "<pre-registered>", args: [...]}}` — not user code at query time.
- **`mapReduce`** — same JS-runtime dependency as `$where` / `$function` / `$accumulator`, and deprecated by MongoDB (removed from the Stable API in 5.0). **WILL NOT BUILD** (decided 2026-09-27). The canonical `emit(this.<field>, 1)` + `values.length` "count by field" pattern is translated to an equivalent `$group` aggregation; anything else, a named `out: "<coll>"` included, is refused as a `--noscripting` mongod 8.2.11 refuses it (31264, re-measured 2026-10-20). mongo-java-driver's `testMapReduceWithGenerics` writes to a NAMED output collection and so fails permanently; that failure is accepted rather than tracked.
- **Profiling: execution statistics in `system.profile` entries** — no longer out of scope: decided in scope 2026-10-16 (Joe), counted during execution; done in RM-023 (2026-10-27), and a profile entry's per-stage `execStats` in RM-359 (2026-11-07). A `$jsonSchema` profile filter still reads back as given, where mongod expands it.

## 5. Known bugs and edge cases to watch



- [ ] **OPEN — the Go gauge's two mongocryptd leaves: confirm how session
      support is advertised.** The gauge completes 659 of 659 and read 598 /
      12 / 49 = 98.0% on 2026-10-15 (`docs/validation-report-go-rust-server.md`).
      Its six failing leaves, as of 2026-10-20:

      | leaf | needs |
      | --- | --- |
      | `TestConnectionPoolBackpressure` | `$where` (the ingress rate limiter it sets is honoured since 2026-10-20) |
      | `TestSDAMErrorHandling/.../pool_not_cleared_on_timeout_network_error` | `$where` |
      | `TestSDAMErrorHandling/.../pool_not_cleared_on_context_cancellation` | `$where` |
      | `TestRetryableReadsProse/.../overload_errors_retried_on_a_different_replicaset_server` | a second replica-set member (non-goal) |
      | `TestSessionsMongocryptdProse/18.` | a `mongocryptd` binary on PATH |
      | `TestSessionsMongocryptdProse/19.` | a `mongocryptd` binary on PATH |

      The three `$where` leaves fail on a `mongod --noscripting` 8.2.11 the
      same way (measured 2026-10-20 for the backpressure test: 1 checkout
      failure of the 10 it wants) and are recorded as expected failures
      (`validation_summary/expected_failures.py`); no JavaScript engine is
      built (scope decision, Joe 2026-10-16). What is left: the two
      mongocryptd cases need a server that reports NO
      `logicalSessionTimeoutMinutes` (the mongocryptd shape). Likely out of
      scope with CSFLE, but how this server advertises session support is
      its own, so confirm it with a mongocryptd binary rather than assume.
      Reproduce: `cd vendor/mongo-go-driver && MONGODB_URI=mongodb://127.0.0.1:<port>
      go test ./internal/integration/ -run '<TestName>' -timeout 60s -count=1 -v`
      against a daemon WITHOUT `--standalone`.
      Backlog-ID: RM-008
      Verify: none -- needs a mongocryptd binary (MongoDB Enterprise) to compare with

- **Scope decision — no server-side JavaScript** (Joe, 2026-10-16,
  formerly RM-009). `$where`, `$function`, `$accumulator` and `mapReduce`
  are refused as `mongod --noscripting` 8.2.11 refuses them (6108304 in a
  query, 2 in an aggregation `$match`, 31264 for mapReduce, and 31264 for
  `$accumulator` once a document reaches it -- over no documents that mongod
  succeeds, and so does this server, measured 2026-10-22); MongoDB
  deprecated all four in 8.0. Pinned by
  `tests/test_mongod_differential.py::test_where_refusal_matches_a_scriptless_mongod`
  / `::test_where_in_aggregate_match_is_a_context_error`. The three Go
  leaves that need a `$where` to run (the two `TestSDAMErrorHandling` cases
  and `TestConnectionPoolBackpressure`, whose rate limiter is honoured since
  2026-10-20) are expected failures.

- **Not a defect: the C gauge's two `/Client/ipv6/single` failures.** The
      test hard-codes `[::1]:27017` (documented as inherent); they are the gauge's only failures (790 / 2 / 46 of 838 with both
      topologies merged, `tests/test_c_gauge_topologies.py`).

- [ ] **OPEN — the .NET gauge spends ~90% of its wall clock after its last log
      line (2026-09-28).** Observed: TRX and report both written at 14:53, the
      process exited at 15:12 with `rc=0` and nothing logged in between — 19 of
      21 minutes. The temp WiredTiger store was cleaned up and no process was
      left behind, so it is a teardown stall rather than lost data.

      Worth chasing because it makes `validate-all` look far slower than the
      work justifies, and because an unexplained multi-minute gap is exactly the
      kind of thing later mis-attributed to the server. Start by timing the
      daemon shutdown path — the gauge's own test phase was 86s.
      Backlog-ID: RM-011
      Verify: none -- .NET gauge teardown stall (tooling)


- [ ] **OPEN — `test_stop_ends_a_running_command` on Windows: the fix is not
      yet observed under the original race, and `test_opsboard.py`'s half was
      never touched.** Cause found 2026-10-08: a supervisor killed by `stop`
      could be killed while writing its child's exit code, leaving an empty
      exit file that made every later `status` raise. `scripts/detached_run.py`
      now writes files by rename, reads a damaged exit file as rc=-1, and has
      `stop` record the end itself. The Windows race is rare; if
      `tests/test_detached_run.py::test_stop_ends_a_running_command` fails
      again, its message now carries `status`'s stderr. The companion failure,
      `tests/test_opsboard.py::test_job_log_tail_captures_child_output`
      (seen together under `-n auto` on Windows, passes serially), has not
      recurred and was not diagnosed.
      Backlog-ID: RM-013
      Verify: none -- Windows-only test-harness race

- [ ] **OPEN — the published writer-scaling chart can only be measured on
      SHARED CPU, and a DigitalOcean tier ticket is in flight (2026-09-28).**
      `invoke do-perf` needs >= 8 vCPU (the sweep runs eight writer processes
      plus the server; on four vCPU it measures core starvation instead — mongod,
      the control, scales 4.96x on 8 vCPU against 1.78x on a `c-4`). Two separate
      limits block a dedicated plan:

      * **Account tier.** `c-8` is ABSENT from `GET /v2/sizes` for this
        account, along with the whole `g-` (General Purpose) and `m-`
        (Memory-Optimized) families. Visible CPU-Optimized stops at `c-4`.
        Asking for `c-8` returns
        `422 "This size is currently restricted, please open a ticket to increase
        your account tier."` Joe raised that ticket on 2026-09-28.
      * **Region.** Independently, in `lon1` EVERY plan at >= 8 vCPU is `Basic`
        (shared). The only 8-vCPU non-Basic plans visible are `s5-*`, described
        as "v5 Shared" — still shared — and only in atl1 / mem1 / mkc1 / ric1.
        So the tier alone may not be enough.

      When the ticket lands, re-run the check rather than assuming:

          # does a dedicated >=8 vCPU plan now exist, and where?
          curl -s -H "Authorization: Bearer $DO_TOKEN" \
            "https://api.digitalocean.com/v2/sizes?per_page=250" \
          | python3 -c 'import json,sys; [print(s["slug"], s["description"], sorted(s["regions"])) \
              for s in json.load(sys.stdin)["sizes"] \
              if s["vcpus"]>=8 and s["description"]!="Basic"]'

      `invoke do-perf --size <plan> --region <slug>` can then use it.
      **Re-measure mongod as the control before comparing across a region or
      plan change** — a different machine class moves every column at once,
      which is how one run of this sweep already had to be discarded.

      Why it matters: the concurrency chart's CLAIM is its shape ("monotonic,
      no cliff"), and a noisy neighbour is exactly what could fake a cliff or
      hide one.
      **Decided (Joe, 2026-11-16): run the concurrency benchmark on dedicated-CPU droplets, created for the run and destroyed after.**
      Backlog-ID: RM-015
      Verify: none -- cloud account tier for a benchmark

- **Driver unified-spec coverage audit (2026-09-25) — what is left.**
  - **Stale Go gauge skips.** `go_validation/include_packages.py` still skips
    `TestConvenientTransactions` (13/14 passed when measured; the skip comment
    says abort does not roll back, and it does), `TestBackpressureProse` (3/3
    passed; the comment says failpoints are not implemented) and
    `TestCausalConsistency_Supported` (29/29 passed). Re-include them.
  - Rust's `diagnostics::ok_transaction` ("no-op commit/abort") is dead code
    that nothing dispatches to.
- **Scope decision — the order of a wrong-type error's expected types**
  (this was RM-465, 2026-11-12). mongod's order is not one it keeps: in one
  8.2.11 build it differs per IDL file (`FindCommandRequest.*` and
  `getMore.*` "[decimal, double, long, int]", `create.*` "[int, double,
  decimal, long]", `count.*` "[int, decimal, double, long]",
  `cursor.batchSize` "[double, decimal, long, int]", `aggregate.maxTimeMS`
  "[double, int, long, decimal]"), and it moves between patch builds
  (8.2.1, 8.2.11 and 8.2.12 all differ; CI installs the latest 8.2). The
  SET matched mongod on every numeric slot probed, so the list is compared
  as a set (`tests/mongod_reference.py::sort_type_lists`), as
  `test_wrong_type_lists_mongods_set_of_types` now does.

- [ ] **A new connection waits for the listener's next poll: about 7 ms
  before its first reply, where mongod answers in 0.3 ms.** The accept loop
  (`crates/secantus-server/src/lib.rs::accept_loop`) polls non-blocking
  listeners and sleeps `ACCEPT_POLL` (5 ms; about 6.7 ms on macOS) whenever
  none had a connection, where mongod waits in its listener (ASIO's
  `async_accept`) and accepts the moment one arrives. Measured 2026-12-01 on
  this Mac, connect then `hello`, 30 connections each: release
  `secantusd-mdb` p50 7.4 ms, mongod 8.2.11 0.3 ms; with the connection
  already accepted the first `hello` takes 0.3 ms on both, so the time is
  the accept, not the command. A client that opens a connection per
  operation, or a pool growing under load, pays it on each. The fix is a
  blocking wait on the listeners (`poll` over their descriptors, waking for
  the housekeeping deadline and for `stop`), not a shorter sleep.
  Backlog-ID: RM-960
  Verify: none -- a latency of a few milliseconds, which a shared CI runner's scheduling noise exceeds; measured with a connect-then-hello loop against both servers

- [ ] **An aggregate whose `$group` is answered by a DISTINCT_SCAN runs
      no plan trial and caches no plan.** Over `a_1` and `a_1_b_1`,
      `[{$sort: {a: 1}}, {$group: {_id: "$a", f: {$first: "$b"}}}]` makes
      mongod 8.2.11 try the two DISTINCT_SCANs on each of the first two
      runs (`metrics.query.multiPlanner`: one trial, 2 plans, 202 works,
      both stopping at 101 groups) and run the cached plan on the third,
      its entry active at 101 works. This server's `explain` names the same
      winner and rejected plan, but the aggregate itself tries nothing and
      `$planCacheStats` lists no entry. Found 2026-12-01 building RM-856.
      Verify: tests/backlog/test_rm_found_2026_12_01_group_distinct_trial.py::test_a_group_answered_by_a_distinct_scan_tries_and_caches_its_plan
      Backlog-ID: RM-989

### 2026-09-01: two PLANNER differences, measured and dispositioned

- **AUTHORISED DIVERGENCE (Joe): Decimal128 transcendentals keep the
  correctly rounded last digit.** `$sin`, `$tan`, `$ln`, `$log10`, `$acosh`,
  `$cosh` and `$sinh` of a Decimal128 operand differ from mongod in the 34th
  digit (7 values in the 2026-10-07 `agg_expressions.py` run, at 2.5). Ours
  is the correctly rounded value; mongod's is 1-2 ulp low (Intel's decimal
  library). Do not "fix" it to match.
- **ACCEPTED, not fixable: `$graphLookup`'s result array order.** The SET
  matches mongod exactly; only the order inside the `as` array differs, and
  mongod's own order is not stable: the same graph queried twice in one
  mongod 8.2.11 process came back `[5, 4, 2, 3]` and `[3, 2, 4, 5]`
  (measured 2026-09-01). We return breadth-first, depth ascending, which is
  at least deterministic.
- **DECIDED, not a defect to fix: `getMore` on a namespace that isn't the
  cursor's answers 43, not mongod's 13.** `getMore` needs no privilege, so a
  distinguishable error would confirm or deny which cursor ids exist on other
  connections. Reverting it trades a hardening property for message fidelity
  nobody's driver reads.
- **DECIDED, not scheduled: a `find` on a MISSING collection orders the
  cursor reply's keys differently.** mongod answers `{id, ns, firstBatch}`
  there and `{firstBatch, id, ns}` for every other find. Ours is consistent,
  so it matches on the common path. A one-version observation about BSON key
  order is not enough to act on: two version splits on key order were found
  in the same campaign.
- **DECIDED, not scheduled: a `$`-prefixed unknown command field is accepted
  where mongod rejects it** (`Location40415`). `$`-keys are the wire envelope
  (`$db`, `$clusterTime`, `$readPreference`, `$audit`, ...) and an allowlist
  that missed one would break a driver over a message nobody reads. Revisit
  only with a driver-verified envelope list.

- [ ] **`invoke concurrency-refresh` needs a genuinely quiet box AND a spread
  audit before its output is trusted.** Two consecutive refresh runs
  (2026-08-02) were silently poisoned by a parallel session's gauge load —
  medians-of-3 didn't protect (whole interleaved passes degraded 10-30x,
  mongod itself read 10.5k vs its healthy 104k). A load<3 gate at START is
  insufficient; contention arriving mid-run wrecks all arms. Before accepting
  a refresh: check every `runs_docs_per_sec` cell for >2.5x intra-cell spread
  and re-run (or keep the previously committed clean numbers) when flagged.
  Worth upstreaming the audit into the task itself.
  Backlog-ID: RM-017
  Verify: none -- benchmark refresh needs a quiet box

- [ ] **Intermittent failure of the two `crash_watchdog_nested` tests under the
  full parallel suite (2026-08-29, `5372fdfa`).**
  The culprits are `tests/test_crash_stall_watchdog.py::
  test_faulthandler_dir_captures_a_worker_crash@crash_watchdog_nested` and
  `::test_faulthandler_dir_arms_a_file_per_worker@crash_watchdog_nested`. They
  fail only in the full parallel suite (~1 run in 3: three full-suite runs at
  one commit gave 5032 passed / 2 failed / 5032 passed) and pass 5/5
  standalone. Pre-existing: the file uses no WiredTiger storage, and the
  2-failure run was on an unmodified tree. Isolation passing does not
  exonerate a parallel-only flake. **To chase:** loop
  `uv run python -m pytest -q -rf` with full output retained (no filtering
  `grep`) until it reproduces, then diagnose the shared state / timing issue.
  Backlog-ID: RM-018
  Verify: none -- parallel-suite test flake

- [ ] **UNVERIFIED: a rare nested-pytest wedge BEFORE the summary line.**
  One captured nested run of `tests/test_crash_stall_watchdog.py` ended
  stdout at `[100%]` with no summary, i.e. a teardown wedge before xdist's
  `teardown_nodes` released the summary (distinct from the shared-temp-root
  `atexit` wedge fixed 2026-08-17). `_run_tolerating_teardown_wedge`
  tolerates the shape; the cause is unexplained. May be related to the
  `crash_watchdog_nested` item above.
  Backlog-ID: RM-019
  Verify: none -- nested-pytest teardown wedge

- **DECIDED, not a bug: `$group` bucket order.** `$group` output order is
  unspecified in MongoDB; mongod's is an artifact of its internal hash table
  (on `z, a, m, a, z` it returned `['m', 'z', 'a']`). We emit first-seen
  order, which is deterministic. Do not "fix" ours to chase mongod's.
- **TRIAGED, not server divergences: the Java gauge's 5 remaining
  failures** (`ClientMetadataTest` metadata append, `VersionedApiTest` find
  and getMore API version, `CommandMonitoringTest` deleteMany and find with a
  getMore, `ConnectionPoolLoggingTest`). Driving the same operations via
  pymongo produced the spec-expected wire replies, and the pymongo gauge
  passes the identical upstream spec files. Recorded in
  `validation_summary/expected_failures.py` (`JAVA`). Triaged 2026-06-30
  against the Python server.
- **NOT SERVER-FIXABLE, mitigated at the runner: the Go gauge's
  `TestIndexView/drop_one` + `drop_all` server-selection timeouts.**
  Cross-gauge CPU/socket contention under `validate-all`; a clean 12-thread
  DDL+CRUD stress ruled out a server fault. `go_validation/runner.py` sets
  `serverSelectionTimeoutMS=60000`.
- **ACCEPTED, proven not server-fixable: the Go gauge's
  `TestChangeStream_ReplicaSet/try_next/one_getMore_sent` flake.** A property
  of the shared-daemon mongo-go-driver mtest harness: `dbName` is one shared
  `TestDB` and long collection names are truncated to a colliding suffix
  (`mongotest.go` `sanitizeCollectionName`), so a concurrent test's write can
  legitimately wake the stream. A collection-scoped stream saw 0 foreign
  events across 400 polls under 2074 concurrent writes. Fixing it means
  editing the vendored tests, which is forbidden.
- **STRUCTURALLY UNREACHABLE, accepted: the Ruby gauge's
  `Index::View#create_one ... with session` test.** The driver's
  `Options::Mapper.transform` strips `invalid: true` before the command is
  built, so the server-side guard it wants to exercise cannot fire. Real
  mongod has the same problem.
- **EXPECTED-RED under a single-node topology: the Ruby gauge's `w: 2`
  create test** (`spec/mongo/collection_ddl_spec.rb:211`). Rejecting an
  unsatisfiable write concern (`CannotSatisfyWriteConcern`, 100) is the
  correct emulation of a one-member set and gains seven other tests; this one
  would pass only if the advertised roster grew.

- [ ] **C gauge: `/BulkOperation/OP_MSG/max_msg_size` ("2 == 1") fails only
  inside the full ~800-test run, on both servers.** It passes standalone and
  beside its `/BulkOperation/OP_MSG/*` siblings; all three advertised limits
  are byte-identical to mongod, and the driver decides the split itself. That
  profile is test interference or accumulated state, not a wire-limit
  divergence. Pinning it down means bisecting a ~10-minute full-gauge run.
  Backlog-ID: RM-020
  Verify: none -- C gauge failure only inside full gauge run

## 7. Python → Rust rewrite (in progress)

### 7.07 Open, unexplained, from the 0.7 gauge and benchmark refresh -- 2026-10-09

- [ ] **RUST MongoDB server: one writer made no progress for over 10 s in the
      droplet concurrency sweep.** `invoke do-perf`, 2026-10-09, run 3 of 3,
      server `rust`, 1 writer: the writer process did not stop within 10 s of
      SIGTERM, which means one `insert_many` of 100 x 8 KiB documents had not
      returned, and the harness refused the row (`writer 0 produced no
      summary`). Runs 1 and 2 of the same sweep were normal. Repeating that
      row 12 times on the same droplet afterwards gave 12 normal runs, at
      4,193 to 7,657 docs/s -- low and uneven beside the ~10,000 of earlier
      droplets. The droplet was an unusually bad one: `mongod` itself took 8x
      longer than its median in one latency pass, steal time was 2.8% of all
      CPU since boot, and `vmstat` showed 17-27% I/O wait with 46 MB/s of
      writeback on an otherwise idle machine. No OOM kill, no server log
      survived (the harness removes its temp stores). The evidence points at
      the machine, and does not exclude a stall in the server. Two later
      sweeps the same day, on other droplets, completed all rows.

      Followed up 2026-10-09 on a Mac (`mongod` 8.2.11, 256M cache, six
      processes writing and `F_FULLFSYNC`ing 512 MiB files beside the store,
      one client inserting 100 x 8 KiB): BOTH servers stall single inserts
      for seconds. Two 60 s runs each: `mongod` max 1.5 s and 4.1 s, the Rust
      server 1.3 s and 3.3 s; without the disk load neither exceeds 0.5 s.
      `mongod`'s `Slow query` line puts its 4.1 s in
      `storage.timeWaitingMicros.cacheMicros` with 4 MB written by the
      operation's own thread, i.e. application-thread eviction blocked on the
      disk. So seconds-long stalls under disk contention are shared with
      `mongod`; a TEN-second one was not reproduced and stays unexplained.
      The server now logs `Slow query` lines and the harness keeps a failed
      row's server log and store, so a recurrence says whether the server
      held the insert.
      Backlog-ID: RM-022
      Verify: none -- unreproduced 10 s stall on a bad droplet
- [ ] **Execution admission control's ticket points and reports are not
      all mongod's.** mongod 8.2.11 admits every operation through its
      ingress and execution admission control. This server has mongod's
      ingress admission control since 2026-11-08
      (`secantus-commands` `admission/ingress.rs`;
      `tests/mongod_live/test_ingress_admission.py`) and its execution
      control's ticket pools since 2026-11-09 (`admission/execution.rs`, a
      port of `TicketHolderManager` and `ThroughputProbing`;
      `tests/mongod_live/test_execution_admission.py`): the read and write
      pools of the gradual resize policy, sized by throughput probing (twice
      the logical cores, split 0.5) or fixed by a concurrency given at
      startup, the sixteen parameters, `serverStatus.queues.execution` with
      its `monitor`, `globalLock.currentQueue` counting the operations
      queued in them, and a ticket taken with each owner's global lock
      (`lock_manager`, mongod's `Locker::_acquireTicket`), returned between
      a transaction's statements and taken again with mongod's
      `reacquireTicket` conflict check. Since 2026-11-09 the `Slow query`
      line prints `queues.execution` and `delinquencyInfo`, and the line
      and profile entry `storage.timeWaitingMicros.storageExecutionMicros`
      (the global IS the line reads its statistics under takes the
      admission mongod's does; compared operation by operation in
      `tests/mongod_live/test_slow_query_lines.py`). Since 2026-11-12
      `serverStatus.queues.ingressSessionEstablishment` and `connections`'
      `queuedForEstablishment` and `establishmentRateLimit` report the
      connection establishment rate limiter (`admission/rate_limiter.rs`, a
      port of mongod's `RateLimiter`), and a `$currentOp` row its
      operation's `queues` and `currentQueue`
      (`tests/mongod_live/test_ingress_admission.py`). Open:
      - where this server's ticket points differ from mongod's: a yield here
        keeps its locks, so it keeps its ticket and takes no second
        admission (mongod returns both and takes them again, RM-360).
        Since 2026-11-17 an `update` or `delete` statement takes its round
        as it runs and lets it go before its line reads its statistics, as
        mongod's does; a retryable one still holds every round to the end
        (RM-357's session row);
      - mongod's first retryable write after startup takes a second,
        exempt, ingress admission (not traced), measured 8.2.11
        2026-11-08;
      - an index build: mongod 8.2.11 (one-member replica set, measured
        2026-11-18 under `hangAfterStartingIndexBuild`) shows TWO rows, the
        `IndexBuildsCoordinatorMongod-0` thread's (`queues.ingress`
        admissions 0, not holding; `queues.execution` holding a ticket,
        admissions counting its yields, 139 for 1,000 documents; locks
        `w` on transition, global, database and collection) and the
        client's `createIndexes` (`ingress` 1, holding; `execution` 4, not
        holding; `locks: {}`). This server builds in the command and has no
        `configureFailPoint`, so neither row can be caught yet; a gap test
        needs that failpoint (or a build slow enough to observe) first.
      **Decided (Joe, 2026-11-08): build mongod's execution admission control in full, the faithful option: the ingress controller, then the read and write ticket pools with `throughputProbing` (replacing `admission.rs`'s opt-in write tickets), then the per-command admission counts, so the concurrency cap is on by default as on mongod. Several PRs, in that order.** The ingress controller landed 2026-11-08, the ticket pools 2026-11-09, and the per-command admission counts on the line 2026-11-09; what is left is above.
      Backlog-ID: RM-355
      Verify: none -- the yield's second admission is RM-360's; the second exempt ingress admission and an index build's `queues` have no gap test yet
- [ ] **mongod's `validate` sometimes warns on `config.image_collection`'s
      `_id_` after this server served a mongod-written store.** In
      `test_secantus_serves_the_phase_0b_store_mongod_wrote` (RM-723's
      regression test) mongod 8.2.11 reopens the store `secantusd-mdb`
      wrote to and `validate({full: true})` on `config.image_collection`
      answered `valid: true` with warnings `["Found warnings in _id_"]`
      once in the RM-650 lane gate (2026-11-23, load ~6 on 12 cores); the
      gate before it and two isolated reruns passed. A warning on an index
      this server maintains (retryable `findAndModify` images) is a storage
      signal: capture the full `validate` reply (its `keysPerIndex`,
      `indexDetails` and the mongod log's index-entry lines) on a failing
      run and find which key is missing or extra. Found 2026-11-23 working
      RM-650, whose change does not reach storage.
      Measured 2026-11-23 (RM-765 lane, mongod 8.2.11, debug `secantusd-mdb`):
      NOT reproduced in 192 further runs of that test (12 serial; 40 and 60
      in 4 and 6 parallel loops at load ~12; 80 in 8 loops beside 4 CPU
      burners), nor in 40 restarts of a store only mongod wrote with
      `validate({full: true})` of `config.image_collection`,
      `config.transactions` and `app.c` three times after each step-up, nor
      in ~130 validates of them beside a loop of `fsync` (checkpoints). What
      is known: the scenario writes no retryable `findAndModify`, so
      `config.image_collection` has `nrecords: 0`, `keysPerIndex: {_id_:
      0}` in every run measured, and this server writes a record there only
      for a retryable `findAndModify` or a replay of one
      (`replay_session_state`), so no key of ours can be missing or extra in
      an empty table. The same warning, with "transient issue", is what
      mongod gives a table it is using as validate runs
      (`_BUSY_WHILE_MONGOD_RUNS`). The test now returns the whole `validate`
      reply with a failing finding, so the next failure shows its
      `warnings`, `keysPerIndex`, `nrecords` and `indexDetails`.
      Until 2026-11-30 a local run lost that: outside CI pytest cut the
      reply off inside `indexDetails`, before its warning. The findings are
      now in the assertion's message, which it prints whole.
      Measured 2026-11-30 (mongod 8.2.11, stores only mongod wrote):
      - the same summary is reproduced on an empty
        `config.image_collection`: with two clients reading by `_id`, 6 of
        60 `validate({full: true})` answered `valid: true`, no errors and
        `["Found warnings in _id_"]` alone, and 17 of 60 with two clients
        walking `_id_` by hint. The sampled reply of each kept the reason
        in `indexDetails._id_.warnings`: "Could not complete validation of
        table:index-... This is a transient issue as the collection was
        actively in use by other operations." The index check did not run;
      - that is a possible cause, not the original run's: its
        `indexDetails` was not kept, and the test has no such reader as it
        validates. No trigger was found. Clean: 300 validates over 12
        restarts; 1,500 with `logicalSessionRefreshMillis=20`; 1,500 with
        that and the record lifetime and session timeout at 0 and 1 minute
        (no entry was reaped, so a reaper's delete is untested); 1,500
        with `--syncdelay 1`. Beside loops of `fsync`, `$indexStats` or a
        collection scan, 60 each were clean too;
      - no `Found warnings in` line is in the 96 failed job logs of the 82
        failed `Tests` runs listed since 2026-11-23 (green runs, and
        failed attempts of runs rerun to green, were not searched).

      Seen again 2026-11-30, with the whole reply, in the same test
      (`mdb-binary (backlog)` of run 46496494156, the gate of an RM-071
      change to `explain` that touches no storage crate; the same job was
      green on that change before its rebase onto RM-543). This time the
      record store's table was the busy one, not the index: the reply's own
      `warnings` were "Could not complete validation of
      table:collection-... This is a transient issue as the collection was
      actively in use by other operations.", with `valid: true`, no errors,
      `nrecords: 0`, `keysPerIndex: {_id_: 0}` and `indexDetails._id_`
      `valid: true` with no warning. So that check did not run.

      The trigger of that collection-table warning was found 2026-11-30:
      mongod's diagnostic data collection, which samples
      `config.image_collection`'s statistics every second. Measured on
      mongod 8.2.11, stores only mongod wrote, `validate({full: true})` of
      the empty collection in a loop:
      - sampled every 100 ms, 10 of 169,128 gave that warning alone; with
        `diagnosticDataCollectionEnabled=false`, 0 of 58,714 and, in a
        run as long as the sampled one, 0 of 169,808;
      - with it off and one client looping `$collStats` (`storageStats`)
        on the collection, 4 of 84,678 gave it, and 40,389 of the client's
        reads failed in turn: "unable to open cursor at URI
        statistics:table:collection-... Resource busy".
      `_mongod_on` now starts mongod with the collection off, except to
      write `_mongod_store_at`'s stores, which keep their
      `diagnostic.data`. No warning is ignored for it.

      Left: the first sighting, `Found warnings in _id_` alone. None of the
      runs above gave it, so the sampler is not shown to be its cause (its
      reason was not kept, see above). It stays open until a failure
      shows the reason.

      Read `indexDetails._id_.warnings` on the next failure, not
      `nrecords` and the summary: those do not say why the index check
      warned. "Could not complete validation" there means busy: find what
      held the index. Anything else is a storage finding to diagnose. Do
      not add the collection to `_BUSY_WHILE_MONGOD_RUNS`: that drops the
      summary without reading the detail, and would hide a real warning.
      Verify: none -- the `_id_` warning was seen once and not reproduced
      from the test, so no gap test fails reliably; RM-723's regression
      test, named above, reports it with its reason if it comes back
      Backlog-ID: RM-765
- [ ] **Some writes' `locks` are not mongod's.** Since 2026-11-07 a write
      counts mongod's flow control tickets (one per global IX taken apart)
      and a retryable write's session checkout and session row, and a
      journal wait (`j`, `w: "majority"`) its transition lock and global
      IS, so an insert, `drop` or `create` reads as mongod 8.2.11's; since
      2026-11-12 a command that took the global lock in IX and logged
      nothing (`create` of a collection there, `drop` or `dropIndexes` of
      one not there) reads the latest optime for its last op as mongod's
      entry point does (`lastop::entry_point_fixes`); since 2026-11-16 a
      `collMod` of a collection there takes mongod's global IS and its
      collection X twice; since 2026-11-17 a `findAndModify` that removes
      takes one round, and a retryable one writes its image under the
      transition, global and image collection IX; since 2026-11-18 a
      profiled update or delete statement's entry counts mongod's
      `Metadata: {W: 1}` and global, database and collection IX in its
      command's locks; since 2026-11-18 a retryable `update` or `delete`
      statement takes its own round as it runs and keeps its session's row
      under it; since 2026-11-18 an `$out` on a replica set's primary takes
      its four global IS under the transition lock, and the transition lock
      alone once for each X round after the first; since 2026-11-18 a
      collectionless `aggregate`'s `$lookup` and `$unionWith` take the
      global IS twice for each read of their collection, under no lock of
      the command's; since 2026-11-27 a failed batch's one-at-a-time
      rounds match, and since 2026-11-28 an `insert` of more than 50
      documents takes mongod's read round for the index count that tunes
      its batch size, and a `collMod` of a collection not there takes the
      same rounds as one of a collection there; since 2026-11-28 a
      transaction takes its reads' locks in IX and its statements' profile
      entries count what the transaction took for each, and a collectionless
      `aggregate`'s entry is compared with mongod's. Still different,
      measured against a one-member replica set:
      - an `insert` whose batch fails counts an interrupt check for each
        lock on mongod; this server's line prints no `numInterruptChecks`
        (RM-360);
      - a profiled `update` or `delete` statement's entry's locks are taken
        without interrupt checks here (the command's `numInterruptChecks`
        is mongod's without them);
      - each global lock taken apart takes an execution ticket, so where
        these locks differ the line's `queues.execution` admissions differ
        too (RM-355);
      - a collectionless `aggregate` whose `$lookup` or `$unionWith` reads
        a collection: its line's execution admissions are not compared yet
        (RM-355).
      Backlog-ID: RM-357
      Verify: none -- the interrupt checks are RM-360's and the execution admissions RM-355's
- [ ] **Some queries have no `queryShapeHash`.** Since 2026-11-07 a
      `find`'s, `distinct`'s and `aggregate`'s line, profile entry and
      `explain` carry mongod's `queryShapeHash` (`secantus-commands`
      `query_shape.rs`, `tests/mongod_live/test_query_shape_hash.py`,
      against mongod 8.2.11), `$jsonSchema` among them since 2026-11-16,
      and a `$lookup` from `local` / `config`, `$out` to a time-series
      collection and every change stream flag since 2026-11-17. A query
      with a `$rankFusion` or `$scoreFusion` input of `$search` or
      `$vectorSearch` prints none, where mongod prints one; those stages
      need mongot, so mongod's serializer for them is unmeasured here.
      Backlog-ID: RM-358
      Verify: none -- the mongot inputs need a mongot
- [ ] **A spilled SORT of index keys compresses to a different size.**
      Each member mongod 8.2.11 spills carries the id of the storage
      snapshot it was read in, drawn from a process-wide counter every
      storage transaction advances; this server writes 0
      (`sorter::SNAPSHOT_ID`), and its `explain` writes each document's
      place in the collection as its RecordId (`exec.rs`'s `key_members`). The uncompressed bytes agree, but
      `spilledDataStorageSize` does not: 29061 against 31229 for 2000 int
      members over `{y: 1, x: 1}` under a 100000-byte budget, and mongod's
      own answer moves between runs of the same data (31229, 31231, 31240
      measured 2026-11-12). A SORT over a covered projection's OWNED_OBJ
      members is the same: 34936 against mongod's 36220 for 2000 `{x}`
      documents (42497 for `{x, y}`; RM-473). Found 2026-11-12 (RM-475).
      **Decided (Joe, 2026-11-13): model the counter.** Keep mongod's
      process-wide snapshot id, advanced by every WiredTiger snapshot this
      server opens since start, and write each spilled member's own
      snapshot's id where `sorter::SNAPSHOT_ID` writes 0. It cannot equal
      a given mongod's, whose background threads advance it too, so the
      gap test asserts what the mechanism gives: members spilled after more
      snapshots carry larger, non-zero ids, and `spilledDataStorageSize`
      falls within mongod's own run-to-run spread of its answer.
      Verify: none -- mongod's own answer varies between runs; no test can pin it
      Backlog-ID: RM-556
- [ ] **Some lines have no `numInterruptChecks`.** Since 2026-11-08 this
      server checks for interrupt where mongod 8.2 does, and counts it
      (`secantus_core::deadline::check_for_interrupt`): at dispatch, at
      each lock it is granted (a re-take by its holder included, as
      mongod's `Locker::_lockBegin` counts one), once per index scan of its
      one plan and once when planning is done, in the express executor
      (none for IDHACK, which mongod builds without its planner), in a
      `getMore` once it has its cursor, as a cursor left open is checked
      back in, at the lock it takes to read the line's storage statistics,
      and at each yield (two: the yield's, and the locks it takes again),
      the per-document polls having become mongod's yield every
      `internalQueryExecYieldPeriodMS` (10 ms, a parameter here too). Since
      2026-11-09 a write checks as mongod's does as it finishes: a
      retryable write's session check-out, the reads of the system's
      latest optime for the client's last op that a write which logged
      nothing makes (`lastop.rs`), and its write concern's waits (the
      oplog's holes, the journal flush, the commit point). Since
      2026-11-12 an `aggregate` mongod's query layer runs whole checks as
      a `find` does, and one through its cursor stage checks for each
      buffer the stage fills (the global IS it takes for it, so a `getMore`
      of such a cursor takes no lock of its own) and ticks the pipeline's
      interrupt checker once per stage `getNext`, the checker going on
      with the cursor from batch to batch. Since 2026-11-16 a `$map`,
      `$filter` or `$reduce` checks after every tenth element of each
      evaluation, as mongod 8.2.11's does, and leaves the pipeline's checker
      alone. Since 2026-11-17 a `$sort` alone after a `$group` SBE runs
      counts the cursor stage's buffers (each a global IS) and its own and
      the cursor stage's `getNext`s, and its `getMore`s go on counting
      with no lock of their own; so, since the same day, do a `$count`,
      `$sortByCount` and `$bucket` SBE runs (the `$group` mongod expands
      each into, with the `$project` or `$sort` after it left to the
      pipeline), and a `$switch` of 50 branches or more (a `$bucket` of 50
      buckets or more) keeps its `$group` classic, as on mongod. The line of a `find`, `count`
      or `distinct` of a collection with one candidate plan, a `getMore` of
      a `find`, an `aggregate` of a collection mongod's query layer runs
      whole, a `$sort` after an SBE `$group`, or (since 2026-11-18 asked for a first batch of none too, the `$sort` after a `$group` included) whose stages after its cursor stage are `$project`,
      `$unset`, `$addFields`, `$set`, `$replaceRoot`, `$replaceWith`,
      `$unwind`, `$skip`, (since 2026-11-28) `$match` and `$redact`, and (since 2026-11-18, with a cursor stage over a
      plan with a limit filling one buffer to it) `$limit`, and the `getMore`s of its cursor,
      `listIndexes`, `listCollections`, `collStats`, `ping`, `buildInfo`,
      and an `insert`, `update` or `delete` on a member of a replica set
      prints mongod's count (189 shapes in
      `tests/mongod_live/test_interrupt_checks.py`). Every other line
      prints none, where mongod prints one:
      - a read with more than one candidate plan, a plan from the plan
        cache, or a subplanned `$or`: mongod checks once per index scan of
        every plan its `PlanEnumerator` builds (with indexes on `x` and
        `y`, `{x: {$gt: 1}, y: 1}` checks 8 times on mongod: four leaves,
        its index intersections' included; three indexes 13) and not at
        all for a cached plan, and this planner's candidates are not its
        enumeration;
      - the other aggregates (since 2026-11-19 a `$sort` closing stages
        that pass one document on for each, `$addFields`, `$set`, `$unset`,
        `$project`, `$replaceRoot`, `$replaceWith`, over a classic read is
        counted, since 2026-11-27 with a `$limit` after the `$sort`, and
        since 2026-11-28 a classic `$group` or `$count` after such
        stages, followed by nothing, by such stages or by a `$sort`, and
        since 2026-11-29 by `$skip`s and `$limit`s too, side by side
        included, a `$match` after one of them, and a `$limit` a `$sort`
        before it takes in, and since 2026-11-30 by `$unwind`s and
        `$redact`s, before a `$sort` too unless mongod moves the `$sort`
        ahead of the `$unwind` and this server does not, RM-912, and by
        further `$group`s and `$count`s, and since the same day with
        `$match`es, `$redact`s and `$unwind`s among the stages before the
        first `$group`, `$count` or closing `$sort`, but not behind a
        leading `$skip` or `$limit`, with a `$match` mongod copies ahead of
        a `$redact`, or before a `$bucket` or `$sortByCount`): a
        `$group` or `$count` with other stages after it, an SBE `$group`
        with any after it but a `$sort`, a `$sort` with stages after it
        but a `$limit`, a `$sample`
        (4), a `$lookup`,
        `$unionWith`, `$facet`, `$geoNear` or `$out` / `$merge`, a `$group`
        run classic over the cursor stage (a `$bucket` of 400 buckets: 16
        and a `getMore` of 4 on mongod), one over a
        view or a time-series collection;
      - `findAndModify`: counted as the other writes are, it matches mongod
        8.2.11 but where its locks do not (RM-357: a retryable one's image,
        19 to this server's 16; one that removes, 7 to 10), and an IDHACK
        upsert counts 10 to mongod's 9; it prints none until all do;
      - an `insert` of several documents one of which fails (RM-357's
        rounds: an unordered pair with a duplicate key first, 27 to 19);
      - a write whose write concern waits in a way not modelled: `fsync`,
        a numbered `w` above 1, a tag, `w: 0`, or `majority` with `j:
        false` (mongod 8.2.11 counts 13 for it, as for `majority`, and
        takes the oplog's read locks, which its source's `NONE` sync mode
        does not explain);
      - DDL (`create` 13, `drop` 17, `createIndexes` 73, measured
        2026-11-07): their write units and index build phases check where
        this server has not been made to; the coarse `deadline::check_now`
        polls of the pipeline, the index build and `findAndModify` are this
        server's own, uncounted; `bulkWrite`;
      - a statement inside a transaction, a lock granted after a wait
        (mongod checks at each wake), and the commands not probed.
      A yield here counts the re-take of the statement's locks without
      releasing them, so a request waiting on them is not let in by the
      yield as mongod's is. `includeQueryStatsMetrics` needs the count too
      (RM-170). The remainder follows the decision recorded on this item in
      e01df2d2 (2026-11-08), each command checked against a probe of its own.
      Backlog-ID: RM-360
      Verify: tests/backlog/test_rm_355_364.py::test_every_line_counts_its_interrupt_checks
- [ ] **A `$sort` behind a `$redact` is not moved ahead of an `$unwind`.**
      mongod 8.2.11 runs `[{$addFields}, {$group}, {$redact}, {$unwind:
      "$a"}, {$sort: {_id: 1}}]` with the `$sort` ahead of the `$unwind`
      (by `explain`, measured 2026-11-30). This server makes that move only
      when no `$redact` is ahead: `explain/hoist.rs` `hoist` stops at the
      first stage its `leading` does not take. `sort_passes_unwind` tells
      which pairs swap. The `Slow query` line of such a pipeline prints no
      `numInterruptChecks` until it is moved (mongod 18 and a `getMore` of
      5 over 300 groups, RM-360).
      Verify: tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_sort_goes_ahead_of_an_unwind_behind_a_redact
      Backlog-ID: RM-912
- [ ] **`explain` joins `$match`es side by side in two places mongod 8.2.11
      does otherwise.** Behind an `$addFields`, `[{$match: a}, {$match: b},
      {$redact: "$$KEEP"}, {$match: a}, {$match: b}]` lists one `$match` of
      `$and: [a, b, a, a, b]` before the copy ahead of the `$redact` (as if
      it copied the first `$match` behind the `$redact`, then the joined
      one; not checked in its source). This server's `copy_matches_ahead_of_redacts` (`explain/hoist.rs`)
      copies once, `[a, b, a]`. And a `$facet`'s own pipelines list each
      `$match` apart, where mongod joins them there too. Measured
      2026-11-30 working RM-360.
      Verify: tests/backlog/test_rm_found_2026_11_30_rm360.py::test_matches_behind_a_redact_are_copied_as_mongod_copies_them, tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_facets_matches_side_by_side_are_one
      Backlog-ID: RM-933
- [ ] **Operations this server runs another way than mongod's plan say
      less.** Since RM-023 a read or a write's read that a stream runs as
      mongod's plan counts its keys and documents examined, and since
      RM-359 its profile entry carries its stages (`execStats`); these do
      neither:
      - contested geo and hinted writes, still declined and not compared;
      - a time-series `$group` mongod reads another way
        (`agg_stream::group_beside` and `time_series_distinct` decline
        them): after a `$sort` on the meta field alone (its default index),
        a `$sort` on the time field with a `$limit` after it (a bounded
        sort, 96 of 300 buckets), or a `$match` on measurements and a
        `$limit` (the slot-based engine stops at the bucket that fills it,
        11 of 300); after a `$match` on a renamed meta field, or with a
        `$match` after the `$group`; one with no accumulator after a
        `$sort` or `$project` of the meta field (a DISTINCT_SCAN), or on a
        path in it; and one after a `$sort`, or a distinct one, beside
        indexes of the collection's own. (The other shapes
        `test_a_time_series_group_*` compare count as mongod's do.)
      (A `$text` read is out of scope with text search, §4.)
      Measured 2026-11-30.
      Backlog-ID: RM-363
      Verify: tests/backlog/test_rm_355_364.py::test_a_time_series_group_read_another_way_counts_what_it_examined
- [ ] **An upsert with an `$expr` updates a document that matches.** mongod
      8.2.11 refuses `{a: 1, $expr: ...}` in an upsert (224, `$expr is not
      allowed in the query predicate for an upsert`) before it reads; this
      server refuses it only when nothing matches, as it seeds the new
      document (`collect_upsert_seed`), and otherwise updates the match, or
      fails as its `$expr` does. Found 2026-12-01 (RM-937).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm937.py::test_an_upsert_with_an_expr_is_refused_whatever_matches
      Backlog-ID: RM-1030
- [ ] **A rooted `$or` whose branches share a predicate and an index is an OR.**
      For `{$or: [{a: 1, b: {$gt: 2}, $expr}, {b: 3, a: 1}]}` over `a_1`
      alone, mongod 8.2.11 reads one scan of `a_1` under a FETCH that tests
      the `$or` of what is left (still under a SUBPLAN); this server plans
      an OR of two scans. Where the `$expr` fails on a document, they run it
      on different ones: a `find` with a `batchSize` of 2 answers here and
      fails there, and a delete of many deletes 400 where mongod deletes
      none. Found 2026-12-01 (RM-937).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_rooted_or_of_one_index_with_an_expr_is_one_scan
      Backlog-ID: RM-1031
- [ ] **A time-series read beside an index of its own names that index.** For
      `{v: {$gt: 3}}` beside `v_1`, mongod 8.2.11's line and profile entry
      say `COLLSCAN` (its planner sees the bucket-level filter), and
      `CLUSTERED_IXSCAN` for a bound on the time field beside `t_1`. This
      server's name an IXSCAN of the index: `summary::planned` plans the
      measurement filter, not the buckets' (`explain::bucket_access`, which
      the read itself uses). Measured 2026-12-01 (RM-938).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm938.py::test_a_time_series_filter_beside_an_index_names_the_buckets_plan
      Backlog-ID: RM-985
- [ ] **A failed `aggregate`'s profile entry names no plan.** mongod 8.2.11's
      entry for one that fails as it runs (`$mergeObjects` of a number)
      names its `planSummary` and `queryFramework`; this server adds them
      only when the command succeeds. Measured 2026-12-01 (RM-938).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm938.py::test_a_failed_aggregates_entry_names_its_plan
      Backlog-ID: RM-986
- [ ] **A sorted `find` of an `$or` with an `$expr` can read the wrong index.** For
      `{$or: [{a: 2, b: {$lt: 5}, $expr: {$gt: ["$b", 0]}}, {a: 1, b: 5}]}`
      sorted by an unindexed `c`, over `a_1` and `b_1`, mongod 8.2.11 reads
      both branches through `b_1` (500 keys); this server reads the first
      through `a_1` (600), so documents the sort ties can come back in
      another order. Without the sort, or without the `$expr`, they agree.
      Cause not found. Found 2026-12-01 (RM-939).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_sorted_or_with_an_expr_reads_the_index_mongod_does
      Backlog-ID: RM-971
- [ ] **An `$or` beside an unindexed clause examines half mongod's
      documents.** For `{$or: [{b: 3, a: 1}, {a: 2, b: 4}], z: null}` over
      `a_1` and `b_1`, both read `b_1` for each branch, but mongod 8.2.11
      counts two documents for each key (`docsExamined` 202 for 101 keys
      in the first batch, 400 for 200 in all) and this server one. An
      `$expr` in place of `z` does the same. Likely a FETCH in each branch
      and one above the `OR` (not checked). Found 2026-12-01 (RM-939).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_contained_or_counts_the_fetch_in_each_branch
      Backlog-ID: RM-972
- [ ] **An `$or` whose branches an `$expr` beside it empties names two
      scans.** For `{$or: [{b: 3, a: 1}, {a: 2, b: 4}], $expr: {$gt: ["$b",
      4]}}` over `a_1` and `b_1`, mongod 8.2.11 says `IXSCAN { b: 1 }`; this
      server says it twice. Both examine no key, in a `find` or a write.
      Found 2026-12-01 (RM-939).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_contained_or_branch_an_expr_empties_names_one_scan
      Backlog-ID: RM-973
- [ ] **A `distinct` does not try an `$or` beside an indexed predicate.** For
      `distinct("b", {$or: [{b: 3, a: 1}, {a: 2, b: 4}], $expr: {$gt: ["$b",
      0]}})` over `a_1` and `b_1`, mongod 8.2.11 reads the `$or`'s branches
      (200 keys); this server reads the `$expr`'s range of `b_1` (900).
      `plan::distinct_plan` tries only single indexes (`candidate_uses`),
      and `plan::candidates` offers nothing for a query with `wanted` set.
      Found 2026-12-01 (RM-939).
      So one whose `$expr` fails in mongod's trial fails here as it runs,
      under its executor's prefix (measured 2026-12-01, RM-937).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm939.py::test_a_distinct_tries_an_or_beside_an_expr, tests/backlog/test_rm_found_2026_12_01_rm937.py::test_a_distinct_beside_a_contained_or_fails_in_its_trial
      Backlog-ID: RM-974
- [ ] **A time-series read sorted on its meta field sorts measurements, not
      buckets.** mongod 8.2.11 sorts the buckets on `meta` below
      `$_internalUnpackBucket`, so each series' measurements stay in their
      bucket's order (`0, 5, 10, ...` under `sort: {m: 1}`), under a
      `$natural` hint of either direction too. This server sorts the
      unpacked measurements (`ts_store::find`, and the aggregate's `$sort`)
      and leaves equal ones in its sorter's order. Found 2026-12-01 (RM-918).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_meta_sort_of_a_time_series_collection_sorts_its_buckets
      Backlog-ID: RM-1043
- [ ] **A time bound on a time-series read does not bound the buckets it
      counts as examined.** mongod 8.2.11 starts and stops its
      `CLUSTERED_IXSCAN` at the bucket `_id`s the bound gives: 3 of 5
      buckets for `t < base + 4h` over one bucket every two hours. A
      `$natural: -1` hint examines 2 there, and 4 for `t > base + 4h`; the
      slot-based engine's reads (an inclusion `$project`, a `$group`) count
      one less at a bound in some shapes. `BucketScan::next_buffer` reads
      every bucket and counts all 5. Found 2026-12-01 (RM-918).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_time_bound_on_a_time_series_collection_bounds_what_is_examined
      Backlog-ID: RM-1044
- [ ] **A `$geoNear` with no `key` on a time-series collection answers 27.**
      mongod 8.2.11 refuses it with 5892921 (`Failed to optimize pipeline ::
      caused by :: Must specify 'key' option for $geoNear on a time-series
      collection`). This server says it found no geo index. Found 2026-12-01
      (RM-918).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm918.py::test_a_geo_near_of_a_time_series_collection_needs_its_key
      Backlog-ID: RM-1045
- [ ] **An `$in` branch of a rooted `$or` is not exploded for the sort.**
      mongod 8.2.11 explodes each branch's scan that needs it and merges
      them all in one `SORT_MERGE`: `{$or: [{a: {$in: [1, 2]}}, {c: 1}]}`
      sorted on `b` over `a_1_b_1` and `c_1_b_1`. This server plans an `OR`
      under a blocking `SORT`: `plan::merge_branches` gives up on a branch
      whose scan does not give the sort itself, and `plan::explode` is asked
      of a single scan only. Open to measure when building it: the cap of
      200 scans across branches, a branch's FETCH filter over each of its
      scans, and the order the scans are merged in. Found 2026-12-01
      (RM-913).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm913.py::test_an_in_branch_of_an_or_is_exploded_for_the_sort
      Backlog-ID: RM-1059
- [ ] **A write's `Slow query` lines say how its plan was chosen in the
      wrong place.** mongod 8.2.11 puts `fromMultiPlanner` /
      `fromPlanCache` on the WRITE line of a contested update or delete and
      not on its COMMAND line, and gives neither for a rooted `$or`, whose
      branches are planned one by one. This server puts them on the COMMAND
      line, and says `fromMultiPlanner` for an `$or` too (a
      `findAndModify`'s included, on its one line):
      `order::tried_by_cache` notes it on the command
      (`opdebug::note_planned`) whatever the plan. Reproduce: `update_one({a: 1, b: {$gt: 2}})`
      over single-field indexes on `a` and `b`, every operation logged.
      Measured 2026-11-30.
      Backlog-ID: RM-901
      Verify: tests/backlog/test_rm_355_364.py::test_a_write_line_says_how_its_plan_was_chosen
- [ ] **WiredTiger 11's interruptible cache wait is not on the line.**
      mongod 8.2.11's WiredTiger splits a cache wait into the share spent
      in interruptible eviction (`timeWaitingMicros.cacheInterruptibleMicros`)
      and the mandatory rest; the one vendored here (mongodb-7.0.33) has no
      interruptible eviction, and this engine counts the whole wait in
      `cacheMicros`. Porting it means WiredTiger 11's `interruptible` path
      through application eviction (`__wt_evict_app_assist_worker`,
      `__evict_check_user_ok_with_eviction`) and mongod's interrupt
      callback, not a counter. Measured 2026-10-27 (eviction under a 256 MB
      cache). (Its other half, `txnNumUpdates`, closed 2026-11-07.)
      Backlog-ID: RM-364
      Verify: none -- no test drives mongod's eviction into an interruptible wait on demand
- [ ] **mongod's startup lines this server does not write.** Since RM-302
  the log is mongod's structured log, and since 2026-11-13 this server
  starts it as mongod 8.2.11 does on `initandlisten`: `MongoDB starting`,
  `Build Info` (23403), `Operating System` (51765), `Options set by command
  line` (21951), the
  lock file's `Detected unclean shutdown` (22271), `Opening WiredTiger`
  (22315), WiredTiger's own messages under it (22430, since 2026-11-16:
  the store opens with mongod's `json_output` / `verbose` configuration),
  `WiredTiger opened` (4795906), `WiredTiger recoveryTimestamp` (23987,
  since 2026-11-17), `WiredTiger session cache max value has been set`
  (9086700, since 2026-11-18), the spill engine's `Opening spill
  WiredTiger` (10158000), its own 22430 messages and `Spill WiredTiger
  opened` (10158001, since 2026-11-18: the engine opens at startup), the
  durable catalog's `Initializing durable catalog` (9529901), `Retrieving
  all idents from storage engine` (9529902) and `Initializing all
  collections in durable catalog` (9529903, since 2026-11-18), the spill
  engine's `Dropping spill idents` (10682200, since 2026-11-28), `Flow
  Control is enabled on this deployment` (20536, since 2026-11-28),
  `Starting the TopologyVersionObserver` (40440) and `Started
  TopologyVersionObserver` (40445, since 2026-11-28), the
  targeted-mirroring line `Defering computation of targeted mirroring host
  list` (10735900, since 2026-11-28), FTDC's `Initializing full-time
  diagnostic data capture` (20625, since 2026-11-29), FCV's `current
  featureCompatibilityVersion value` (5853300, `"unset"` on a new store,
  the stored version on a restart, since 2026-11-29; `"8.2"` on a new
  standalone), before it on a restart `Updated wire specification`
  (4915702, since 2026-11-30: mongod writes it there only when the store
  holds an FCV), `Clearing temp
  directory` (5071100, emptying `<dbpath>/_tmp` but its `spilldb`, since
  2026-11-29) and, last, `mongod
  startup complete` (8423403). Since 2026-11-30 it also writes the three lines of a
  new store's first FCV (20459, the `setFCV` 5853300 and 4915702), on
  `ReplCoord-0` after 8423403 for a set and on `initandlisten` for a
  standalone, and the startup warnings 22120 (no access control) after
  9529903 when authorization is off and 22140 (bound to localhost) when no
  bind option is given. mongod writes about fifty more there that
  this server does not: the network lines (`Listening on`, 23015, on
  `listener`, first), the spill engine's shutdown
  lines (10158003, 10158006, 10158007), and between 9529903 and 10682200
  the oplog visibility thread's 12035900 (on a restart; on a new set it
  comes on `ReplCoord-0`) and FTDC lines; nor the
  other lines mongod writes on `ReplCoord-0` as a new set is initiated
  (6015317, 21357, 21251 and on to its election) (measured 2026-10-24,
  2026-11-07, 2026-11-10, 2026-11-13, 2026-11-16 and 2026-11-30). Two limits on the
  22430 lines: they are held by the connection and written together once
  the open returns, not as WiredTiger writes them, and a message written
  after the open (a checkpoint's or compaction's progress, the shutdown's
  recovery lines) is held (up to 4096) but never logged, where mongod logs
  each. The vendored WiredTiger 7.0 writes four on a new store where
  mongod's newer engine writes fourteen. The cluster server parameters
  line (6608200) is a standalone's: mongod 8.2.11 with `--replSet`, as
  this server reports itself, does not write it (measured 2026-11-29).
  Found with RM-302.
  Backlog-ID: RM-305
  Verify: tests/backlog/test_rm_001_028.py::test_startup_says_what_it_listens_on
- [ ] **A server bound to every address advertises 0.0.0.0.** With
  `--bind_ip_all`, `--bind_ip '*'` or `--host 0.0.0.0`, `hello`'s `me`,
  `hosts` and `primary` and the member in `local.system.replset` are
  `0.0.0.0:<port>`, so a remote client that follows the set's member list
  connects to itself. mongod 8.2.11 with `--replSet`, initiated without a
  configuration, names the machine's host name (`Mac.lan:62487`). It names
  `localhost` with no bind option and `127.0.0.1` with `--bind_ip
  127.0.0.1`. The address comes from `bind`'s `listeners[0].local_addr()`:
  `record_replset_config`, the connections' `server_address` and the
  binary's `set_member_host` each use it. The fix changes what clients of
  an existing wildcard-bound server (a container with a published port,
  say) are told to connect to. Measured 2026-11-30, found with RM-305.
  Backlog-ID: RM-940
  Verify: tests/backlog/test_rm_001_028.py::test_a_wildcard_bind_advertises_the_host_name
### 7.091 mongod's slot-based engine (SBE) -- 2026-10-23

mongod 8.2 runs the front of a pipeline in its slot-based engine when it can
push a `$group` or `$lookup` down, and SBE answers its own way. The Rust
server follows it (RM-280, closed 2026-10-23): `secantus-core/src/sbe.rs`
ports the pushdown rule of `sbe_pushdown.cpp` under `trySbeRestricted` and
the stage builder's build-time checks, `expressions/sbe_ops.rs` gives each
operator SBE compiles SBE's checks, codes, messages and values
(`gen_expression.cpp` and the VM builtins), and `group.rs` keeps the
N-accumulators as SBE and the classic engine each keep them (`stl.rs` is
libstdc++'s heap and sort). Probes: `tools/probes/expression_shapes.py --sbe`
(3,360 shapes) and its `expression_shapes_sbe.py` corpus (3,614 more); both
leave only differences listed here or in other items. Regression tests:
`tests/backlog/test_rm_sbe.py`.

- **Scope decision — the order of SBE's set expressions.** `$setUnion`,
  `$setIntersection` and `$setDifference` in SBE return their elements in
  the order of an `absl` hash set, which mongod seeds per process: the same
  expression over the same document gave `[3, 'x', 2, 5, 4, 1]` and
  `['x', 2, 4, 1, 3, 5]` on one mongod 8.2.11 (2026-10-23). No fixed order
  can match it; this server keeps the classic engine's sorted order, which
  is one SBE can give. The same holds for the accumulators (section 7.090).
- **Scope decision — ties in SBE's heaps are libstdc++'s.** SBE keeps
  `$topN`, `$bottomN`, `$maxN` and `$minN` in a `std::push_heap` /
  `std::pop_heap` heap and sorts it with `std::sort`, so which of several
  equal values survive, and their order, is the C++ library's. The Linux
  build (libstdc++) is the exemplar and is what this server follows; the
  macOS build (libc++) breaks those ties its own way, so
  `test_n_accumulator_ties_follow_the_heap` compares with mongod on Linux and
  with a model of libstdc++'s heap elsewhere. A libc++ model reproduced the
  macOS mongod 8.2.11 on 1,500 of 1,500 cases.
- **Scope decision — a `$dateFromString` message that is not UTF-8.** On a
  string with multi-byte characters mongod's "Error parsing date string"
  message splits them byte by byte and sends bytes that are not UTF-8, which
  pymongo cannot decode; this server sends the same text as valid UTF-8.


### 7.090 `$group` code no test had executed, against mongod -- 2026-10-22

The 2026-10-21 coverage run left 455 lines of `secantus-core/src/group.rs`
unexecuted: the accumulators' corners, `$median` / `$percentile`,
`$mergeObjects`, the N-accumulators' arguments, `$bucket` and `$bucketAuto`.
`tools/probes/group_shapes.py` was written against them. On `main`, 43 of
its first 245 cases differed from mongod 8.2.11. The batch that wrote it fixed
five causes (RM-275 to RM-279, regression tests in
`tests/backlog/test_rm_group_shapes.py`), the next closed RM-281, and the one
after that RM-280 (section 7.091). Of the probe's 282 cases, one differs:
`$accumulator`, which a mongod with scripting runs and this server refuses by
design (Scope decision, above).

Not a divergence: the ORDER of `$addToSet` / `$setUnion` elements, and of
equal counts after `$sortByCount`. mongod takes them from a hash table and
does not fix it: the same pipeline on the same mongod gave each of two
orders, 9 and 11 times in 20 runs (8.2.11, 2026-10-23). The order this
server returns is one mongod gives, and the probe compares them as sets.


### 7.088 Expression code no test had executed, against mongod -- 2026-10-21

A line-coverage run (`docs-rust/coverage.md`, `./inv rust-mdb-coverage`)
found ~2,000 lines of `crates/secantus-core/src/expressions.rs` that no test
suite executed; the generic `tools/probes/agg_expressions.py` sweep reached
about half of them, and none of what it reached diverged beyond the
authorised Decimal128 last digit. The rest sits behind STRUCTURED arguments
the generic sweep cannot build (`op_switch` had never run at all), so the
cases in `tools/probes/expression_shapes.py` were written against those
lines and run against mongod 8.2.11 on macOS arm64. Each item below is one
root cause; its gap test in `tests/backlog/test_rm_found_2026_10_21b.py`
holds every shape measured for it and asks mongod live. Four more were
fixed in the same batch, all in the comparison code every query shares:
BinData order (RM-232) and JavaScript-with-scope as its own type (RM-233),
which moved the index-entry format to 5, and MinKey / MaxKey equality
(RM-234) and field order in document equality (RM-235). On 2026-10-22 a
second batch took the "not supported" refusals out of the expression engine
(in the harness, 207 refusals became 3) and closed RM-238, RM-240,
RM-241, RM-242, RM-247 and RM-250, and parts of RM-246 and RM-252. A third
batch the same day closed the silent wrong values RM-236, RM-237, RM-239,
RM-243, RM-244 and RM-248 (in the harness, 98 wrong values became 34).
RM-249 followed: the server now answers time-zone questions from mongod's
own timezonedb (`crates/secantus-core/tzdata/`), and `tools/probes/time_zones.py`
finds no difference on any of 601 names.
A fourth batch closed RM-246 and RM-252 and part of RM-251, and filed and
fixed RM-255 to RM-257 (in the harness, 63 wrong codes became 13); RM-258
was filed open.
RM-251 closed after it: constant sub-expressions are folded bottom-up in
every stage, as mongod folds them.
RM-245 closed after that: the Decimal128 transcendentals now differ from
mongod only in the authorised last digit.
RM-253 closed after that: `$bucket` parses, places and orders as mongod's.
RM-258 closed last: a no-colon `HHMM` time is ten seconds early on mongod,
whose timelib leaves the microseconds unset, and here too.


### 7.087 Window functions and the operator tail against mongod -- 2026-10-21

The first comparison of `$setWindowFields` / `$fill` and of a tail of
operators no CI test had covered with mongod 8.2.11
(`tests/mongod_live/`), change streams among them. It found six
divergences; two were fixed in the
same batch: `$shift` answering null for a MISSING output instead of its
default (RM-227), and a lowercase `collmod` alias mongod does not have
(it answers 59). Each left is a
`Fallback::Defer` in `crates/secantus-core/src/windowfields.rs`: with no
Python behind the Rust server, a deferral answers 2 "aggregation pipeline
uses a stage or operator not supported by the Rust server". The file has
about forty such points; these are the ones measured.

- [ ] **A write of many through some index reads of a clustered
      collection reads every candidate before it writes one.** mongod
      writes each document as its plan returns it, whatever the plan, so an
      updateMany or deleteMany out of `maxTimeMS` part-way has written some
      (mongod 8.2.11, 100,000 documents, `maxTimeMS: 30`). A plan this
      server's write cannot stream -- a clustered or time-series
      collection, a geo plan -- leaves the write to the store, which reads
      a collection scan (since 2026-11-10), a one-field bounded index read
      (since 2026-11-17), and a filter of operator clauses no index covers
      whole through one field's bounded read, a compound index's included
      (since 2026-11-18), and one field's `$in` / `$eq` of plain scalars
      (since 2026-11-18), a page at a time, writing each page first. The
      router's other index reads (`try_index_id_keys`: an equality prefix
      of a compound index, a plain equality `{a: 5}`, an `$in` holding a
      null, document, array or regex, `$and`, `$or`, `$elemMatch`, geo)
      are still read whole before the first page, and a budget spent
      there writes nothing. The work is to stream a clustered collection's
      plan as an ordinary one's (its natural order is `_id`'s, which the
      stream does not yet read), or to page each of those reads into the
      write as `bounded_span_pages` does; none of those shapes is probed
      against mongod yet.
      A `backlog_fixed` RM-390 test regressed once in an RM gate at high
      load (2026-11-23), unrecorded as to which. Not reproduced: 44 loops
      of all nine tests (four in parallel, load up to 54, debug build, mongod
      8.2.11), none failing; mongod alone wrote 5,210-9,064 of 100,000
      (30 ms, 25 repeats, load ~27) and stopped within 68 ms; this server
      always wrote 1,000 (one page, 153-185 ms, deadline checked per
      page), so the one-index shapes cannot write nothing. The suspect is
      the contested pair (a plan trial of about 30 ms before the first
      write, against 150 / 400 ms), already widened twice for CI load. The
      tests now put the plan, budget, written count, elapsed time and
      load average in their assertion message; read that on the next
      failure before changing a budget.
      Backlog-ID: RM-390
      Verify: none -- the compound residual and `$in` reads this item's
      gap tests measured are paged
      (tests/backlog/test_rm_found_2026_11_10_rm390.py, now backlog_fixed); the remaining shapes have no gap test until one
      is probed against mongod 8.2.

### 7.086 The Rust MongoDB server, audited -- 2026-10-20

An audit of the command, expression and wire layers, each finding reproduced
against mongod 8.2.11 (standalone, or a one-member replica set where it
needs sessions) with a `secantusd-mdb` built from tree `af2629ec`. The gap
tests are in `tests/backlog/test_rm_found_2026_10_20b.py` and ask mongod
live. Not filed here: `$rankFusion` / `$score` / `$scoreFusion` (RM-198),
`j: true` durability (RM-186), `storageSize` (RM-922).

- **Scope decision — a snapshot read at a past time needs a store whose
  data tables are not logged** (Joe, 2026-10-25). WiredTiger keeps no
  history for a logged table, so a store created with `--data-logged`, or by
  the PostgreSQL server, refuses `atClusterTime` before the newest time with
  246 SnapshotUnavailable, by name, rather than answer as of now; without
  `atClusterTime` it reads the latest data, which is correct. `secantusd-mdb`
  creates its stores the other way, mongod's (RM-210).
- [ ] **A spill the spill engine writes out takes this server's size on
      disk, not mongod's.** A `$setWindowFields` spills to a table of a
      second WiredTiger instance at `<dbpath>/_tmp/spilldb`, as mongod 8.2's
      does (RM-325's fix), and while the table stays in that engine's cache
      both report the 4096 bytes WiredTiger creates its file with. Past
      about 14 MB mongod writes pages out, the same every run: 73728 bytes
      for 28 MB, 204800 for 60 MB (mongod 8.2.11, 2026-11-13). The tables
      are zstd at level -7 on both sides since 2026-11-27 (the open config
      is mongod's logged one), and this server now stays at 4096 every run.
      The rest is WiredTiger's eviction: on the 28 MB spill both engines
      force-evict pages over `memory_page_max=10m`, but mongod's WiredTiger
      12.0 reconciles 2 of them to the file (`bytes written from cache`
      1885779, `maximum page size seen at eviction` 10493783), while the
      vendored 7.0.33 splits its 6 in memory (12180 bytes written, max page
      size 0). Closing it means 12.0's eviction for the spill engine, a
      vendoring decision for Joe. Found 2026-11-13 working RM-325.
      Verify: tests/backlog/test_rm_found_2026_11_13_rm325.py::test_a_window_spill_the_engine_writes_out_is_mongods_size
      Backlog-ID: RM-611
- [ ] **Decision needed: an upsert's field order alternates strictly on
      this server, where mongod's repeats in runs.** RM-059's regression
      test (`tests/backlog/test_rm_057_084.py::test_upsert_field_order_from_several_equalities`)
      failed about 1 run in 30 at 12 samples (2026-11-18); it now samples 40
      (fc107cda5) and passed 15 of 15 reruns on 2026-11-29. Measured
      2026-11-29, 600 upserts of `{a: 1, b: 2, c: 3, d: 4}` on one
      connection: mongod 8.2.11 (macOS arm64) gave both orders in 125 runs,
      the longest 42, ten of them 12 or longer -- so mongod's own `NextSeed`
      gives twelve-long (and forty-long) runs, and the test's
      `len(seen) == 2` over 40 samples can fail against mongod itself. This
      server gave 599 runs of 600, every one length 1 or 2 (twice): each
      upsert draws exactly one per-table seed on its thread, so the seed's
      low bit flips every time, while mongod's thread allocates a varying
      number of other absl tables per operation between draws. Closing it
      faithfully means drawing the seeds mongod's other per-operation absl
      tables draw on that thread (not modelled anywhere); the test should
      also stop asking for both orders from a sample mongod can fail. Both
      are Joe's call. Found 2026-11-18 (RM-625).
      Verify: none -- statistical: compare run-length distributions of the two servers over hundreds of upserts (probe in this item's text)
      Backlog-ID: RM-721
- **Scope decision — SBE's `$concatArrays` refusal names a count mongod
  never set.** Over its budget mongod 8.2.11 says "Concatentating array of
  2 elements and N bytes with array of 87684434848907256 elements and M
  bytes": the operand's element count is read from memory it never wrote.
  This server gives the code and the byte counts as mongod computes them,
  and the operand's length for that count.
- `$convert` to binData subtype 2 (the deprecated "old binary") is
  written with the old format's inner length, as the bson crate writes
  every subtype-2 value. mongod 8.2.11 writes the bytes alone, which is not
  a valid subtype-2 value: pymongo refuses to decode the reply. Out of
  scope; nothing reads the old subtype as mongod emits it.
- [ ] **`$queryStats`' remainder: entry sizes, `otherNss` order, unmeasured
      key components.** Since 2026-11-14 the store is mongod's partitioned
      LRU cache, sized by `internalQueryStatsCacheSize` and sampled by
      `internalQueryStatsSampleRate`, records an `aggregate` that explains,
      and lists keys under `transformIdentifiers`
      (`tests/mongod_live/test_query_stats.py`,
      `tests/mongod_live/test_query_stats_store.py`). What is left: an
      entry is charged its key's representative BSON plus a per-command
      constant measured from mongod 8.2.11's
      `queryStatsStoreSizeEstimateBytes`, not mongod's `sizeof` of its
      parsed structures, so the point a partition starts evicting differs
      by a few bytes an entry; `otherNss` past one namespace is in the
      order the pipeline names them, where mongod's is a hash set's; and,
      unmeasured, the key's `writeConcern` and `$readPreference` (copied as
      the command gave them) and `fromMultiPlanner` for a rooted `$or` the
      subplanner plans (counted false here). Found 2026-11-10 working
      RM-215; trimmed 2026-11-14.
      Verify: none -- the sizes are C++ object sizes this server does not
      have, mongod's `otherNss` order is its hash set's, and the rest is
      unmeasured: a probe must find a difference before a test can assert it
      Backlog-ID: RM-532
- [ ] **`dbCheck`'s `extraIndexKeysCheck` hashes a decimal key mongod's
      batch skips.** For a `Decimal128` between 2**53 and 2**55 with a
      fraction (`9007199254740993.5`, in `maxDocsPerBatch: 1` batches among
      other decimals), mongod 8.2.11 records the batch's
      bounds as the lossy decoding of its key (`9007199254740992.5`, as this
      server does) and hashes no key in it (the MD5 of nothing); this server
      hashes the document's key. Whether mongod's decoder or its re-seek
      from the decoded bound drops the key was not measured. Found
      2026-11-29 working RM-838.
      Verify: tests/backlog/test_rm_db_check_decimal_batch.py::test_a_fraction_past_two_to_the_53_hashes_as_mongod
      Backlog-ID: RM-892
- [ ] **A `$lookup` behind a query under a collation is explained as a
      classic stage.** mongod 8.2.11 explains a `$lookup` under the
      command's collation as SBE with a `$match`, `$limit`, `$skip` or
      `$sort` in front of it too; this server's builder (`lookup.rs`'s
      `build`) declines a filter, an index seek, paging, a sort or a
      projection under a collation, whichever join follows, and explains a
      classic `$cursor` and `$lookup`. Measured: the engine and strategy
      (`HashJoin`) only. The text and slots of each front under the
      collator are still to measure. Found 2026-12-01 working RM-859.
      Verify: tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_behind_a_query_under_a_collation_is_explained_as_sbe
      Backlog-ID: RM-1062
- [ ] **A `$lookup` beside other pushed stages is explained as a classic
      stage.** mongod 8.2.11 runs a `$lookup` in SBE after a `$group`
      in front, and with an inclusion `$project`, `$group` or `$count`
      after it (a `$project` after it puts a projection of the fields it
      reads, plus the local field, under it; a `$sort` that reads the
      `as`, or stands behind an `$addFields`, stays classic behind a
      `$cursor` holding the `$lookup`'s SBE plan); this server explains
      each as a classic `$cursor` and `$lookup`. Built since 2026-11-30: a
      `$project` in front that keeps or computes fields (`find.rs`'s
      projections; not under a collation), an exclusion in front (taken
      into the query, and so in SBE, only when the stages after it read the
      whole document: `deps.rs`'s `takes_exclusion`; a stage it does not
      model keeps the `$lookup` classic), a dotted `as`, and a query a plain index on top-level fields serves
      (single-field, compound or multikey, its sort too, forward or
      backward). Bounds past 1,000 point intervals, or with a range
      before another bounded field, are an `ixscan_generic` in mongod and
      stay classic here, as do a `PROJECTION_COVERED` in front (`$match` on
      an indexed `a`, then `{a: 1, _id: 0}`: an `ixseek` with `[s2 = 0]`
      under `makeBsonObj(MakeObjSpec([a = Add(0)], Closed, NewObj, 0),
      null, s2)`), a `$project` of a path behind a `$sort` (a
      `PROJECTION_DEFAULT` over the `SORT` in mongod; `shape.rs` leaves it
      to the pipeline) and a blocking sort over a `FETCH`. Measured 2026-11-30,
      for the rest: an exclusion before a `$group` that reads `$$ROOT` is
      taken too, a `GROUP` over its projection; a
      `$group` in front hands on a `newObj` (not `newBsonObj`); a `$group`
      after puts `newBsonObj` of the fields it reads, from scan field
      slots, under the join and reads its keys with `getField` over the
      joined object. Found 2026-11-26 working RM-683.
      Verify: tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_among_other_pushed_stages_is_explained_as_sbe
      Backlog-ID: RM-827
- [ ] **A `$facet`'s own pipelines are not reordered in `explain`.**
      mongod 8.2.11 moves a `$match` or a `$skip` ahead of a `$project` in
      a `$facet`'s pipeline too (and then merges the exclusions on each
      side of it); this server's `optimized_sub_pipeline`
      (`explain/hoist.rs`) leaves them where they were written. Found
      2026-12-01 working RM-941.
      Verify: tests/backlog/test_rm_exclusion_listing.py::test_a_facets_stages_are_reordered
      Backlog-ID: RM-1005
- [ ] **The fields read through a `$lookup` with a `pipeline` are not
      worked out.** For `[{$lookup: {from, as, pipeline}}, {$group: {_id:
      "$a"}}]` mongod 8.2.11's query projects `{a: 1, _id: 0}`; this
      server's reads the whole document, as `explain/deps.rs` models only
      a `$lookup` on join fields. Found 2026-12-01 working RM-941.
      Verify: tests/backlog/test_rm_exclusion_listing.py::test_a_group_behind_a_pipeline_lookup_projects_its_fields
      Backlog-ID: RM-1006
- [ ] **A `$set` behind a `$unionWith` is not moved into both its sides.**
      mongod 8.2.11 lists `[{$unionWith: {coll, pipeline}}, {$set: {q:
      1}}]` with the `$set` ahead of the `$unionWith` and again at the end
      of its pipeline; this server lists it behind the `$unionWith`. Other
      stages that may move were not measured. Found 2026-12-01 working
      RM-941.
      Verify: tests/backlog/test_rm_exclusion_listing.py::test_a_set_moves_into_both_sides_of_a_union
      Backlog-ID: RM-1007
- [ ] **A computed `$project` behind a `$skip` or `$limit` is taken into
      the query.** For `[{$limit: 2}, {$project: {k: "$a"}}]` (a rename, a
      constant or an `$add`, the `$skip` or `$limit` before or after it)
      mongod 8.2.11 explains a `$cursor` of the fields read and a
      `$project`, and keeps a `$lookup` after them classic; this server
      explains one `PROJECTION_DEFAULT` (`shape.rs`), and its push-down rule
      (`secantus-core`'s `sbe.rs`) counts the `$project` as taken. A
      `$project` of a path is taken behind paging on both. Found 2026-11-30
      working RM-827.
      Verify: tests/backlog/test_rm_computed_project_paging.py::test_a_computed_project_behind_paging_stays_in_the_pipeline
      Backlog-ID: RM-920
- [ ] **A null match on an array position matches an array without it.**
      `find({"w.0": null})` returns `{w: []}` here and not on mongod 8.2.11,
      nor does `{"w.0.y": null}` return `{w: []}`, `{w: [5]}`, `{w: [null]}`
      or `{w: [1, 2]}`, or `{"w.y.0": null}` a `{w: {y: []}}`, there; `$eq`,
      a `$in` with a null and (inverted) `$ne` likewise. So a `$lookup`
      on such a `foreignField` joins them to a null too. A position that
      is absent, or holds no document, gives `resolve_path` (`query.rs`)
      a missing candidate, which null matches; its raw twin needs the same
      rule. Found 2026-12-01 working RM-904.
      Verify: tests/backlog/test_rm_lookup_local_array.py::test_a_null_match_on_an_array_position
      Backlog-ID: RM-1049
- [ ] **The operation rows `currentOp` lists lack mongod's detail.** Since
      2026-10-20 a registry of running operations stands behind
      `currentOp`, `$currentOp` (with `idleCursors`) and `killOp`, which
      ends the operation it names with 11601 wherever it next checks: a
      waiting getMore, or any scan's deadline poll. Open:
      - a row has no `currentOpTime`, `lsid`, `planSummary`,
        `queryFramework`, `numYields`, `locks` or `waitingForLock` (`queues`
        and `currentQueue` since RM-355, 2026-11-12);
        a getMore's `cursor` block has only its id; an idle cursor's has no
        `createdDate`, `lastAccessDate`, `nDocsReturned`, `nBatchesReturned`
        or `originatingCommand` (the cursor registry does not keep them; its
        clock is monotonic);
      - `$currentOp`'s `allUsers`, `idleConnections` and `idleSessions`
        options are not applied.
      Backlog-ID: RM-216
      Verify: tests/backlog/test_rm_216_current_op_fields.py::test_a_running_operations_row_has_mongods_fields, tests/backlog/test_rm_216_current_op_fields.py::test_an_idle_cursors_row_has_mongods_fields
- [ ] **A `dbCheck` run counts fewer interrupt checks than mongod; `applyOps` does not import a collection.**
      Since 2026-11-30 `dbCheck` parses its options, bounds its batches,
      queues its background runs, throttles its checks, reads an
      index's own keys for an `extraIndexKeysCheck` (and records the extra
      ones), writes its health log, lists each run in `currentOp` (inactive, so under
      `idleConnections` or `$all`) and ends one on `killOp` as mongod
      8.2.11 does. (`maxBytesPerBatch` and `maxCountPerSecond`
      are no options of 8.2.11's, and a database's collections are checked
      in an order that changes from run to run there.) Open:
      - a run's row has all of mongod's fields since 2026-11-30, and its
        locks, execution tickets and flow control tickets are its own and
        mongod's batch by batch (RM-216 has the other operations' rows).
        `numInterruptChecks` counts each lock granted and each document or
        key read, which is fewer than mongod 8.2.11 makes: a batch of 53
        documents that waits for a majority has 65 there (58 under `w: 1`)
        and 59 here (57 expected under `w: 1`, from its two locks fewer),
        and a queued run 1 there and 0 here. The points of the rest,
        most of them in the wait for a majority, were not traced. mongod's
        row of a run just killed had `msg` and no `progress` (seen once);
        here it keeps both;
      - a record of an `extraIndexKeysCheck` abandoned in a batch has only
        the first value of a compound key in its context's `lastKey` and
        (from the second batch on) `firstKey`: mongod is taken to name every
        field `""` (measured for one field only), and this server's
        `Document` holds one field of a name;
      - where mongod's check of an entry throws (a path made an array under
        an index that is not multikey ends the run with "dbCheck failed with
        an uncaught exception", `Location7246301`), this server records the
        key as extra and goes on;
      - a batch's `readTimestamp` can be later than the last oplog entry:
        this server's clock counts the times it mints between writes
        (`Storage::all_committed_ts`);
      - a run that fails inside (a storage error, an `_id` this server
        cannot encode) is a health-log error record in this server's own
        words;
      - `batchWriteConcern` is only checked to be an object;
      - a deliberate difference for Joe to confirm: runs with the same
        parameters take turns here. 8.2.11 starts them all at once and its
        queue can then stop until a restart (`sample` shows its
        `DbCheckJob` threads waiting in `run()` for a turn). A `killOp` of
        a queued run stops its queue as well (it keeps its place, measured
        2026-11-30); here the place is given up;
      - a well-formed `importCollection` entry is refused (115; mongod
        imports the WiredTiger files it names -- with an empty
        `catalogEntry` 8.2.11 exits, so its answer is unmeasured).
      Carried over from RM-416, 2026-11-14.
      Verify: tests/backlog/test_rm_688_db_check.py::test_a_db_check_makes_mongods_interrupt_checks
      Backlog-ID: RM-688
- [ ] **FTDC leaves out what only Linux mongod, or its Unix socket, adds.**
      Since 2026-11-14 samples go to `diagnostic.data` in mongod's format
      (RM-417), and since 2026-11-30 its periodic metadata is mongod
      8.2.11's: whole at each file's first capture, then only what changed,
      every `diagnosticDataCollectionMetadataCaptureFrequency` samples.
      Since 2026-11-30 Linux also discards and counts the connections
      whose client left before they were accepted, under
      `pessimisticConnectivityCheckForAcceptedConnections`, and measures
      the TCP listener's backlog depth as each accept starts. Open, probed
      2026-11-30 on Linux arm64 mongod 8.2.11 (the `mongo:8.2.11` image):
      - Linux mongod's FTDC `serverStatus` has a `tcmalloc` section, its
        own allocator's counters, and this server's has none, on any
        platform. With `diagnosticDataCollectionVerboseTCMalloc` on it
        gains a per-CPU `tcmalloc.cpuCache`, as `serverStatus` with
        `tcmalloc: 2` gives (`3` adds `formattedString`). This server does
        not link tcmalloc, so it has no such counters to report.
      - In `transportLayerStats` mongod lists its Unix domain socket
        (`/tmp/mongodb-<port>.sock`) first, on Linux and macOS; this server
        does not listen on one. mongod opens it by default, so building it
        changes what every server start, the embedded ones included, puts
        in `/tmp`: the decision below.
      **Decision needed (2026-11-30):** both open parts, not yet
      asked; ask them one at a time, the socket first. Nothing else of this item is left.
      (1) *The Unix socket.* Measured on mongod 8.2.11: macOS and Linux
      both make it mode 0700; on macOS it is logged before the TCP address
      (`Listening on`, 23015), a clean stop removes it, a SIGKILL leaves
      it and the next start on the port binds over the leftover. A client
      over it is `anonymous unix socket:27017` to `whatsmyuri` (server on
      29417). A prefix too long for a socket address stops startup (exit
      100, 20558 "File name too long"). Each server killed on a fresh port
      leaves a file: this Mac's `/tmp` held over 60 `mongodb-*.sock` files
      (some may be live; their owners were not checked).
      `--nounixsocket`, `--unixSocketPrefix` and `--filePermissions`
      control it; none of their names appears in the MongoDB server's Rust
      code. Size, from reading `crates/secantus-server/src/lib.rs`: the
      request loop (`serve`) is already generic, but the listeners, the
      accept loop, the kill registry, the disconnect check, and the peer
      address and loopback checks use TCP types, so each needs a Unix
      case, beside the options, the file's lifecycle and the FTDC entry.
      Not prototyped; how mongod treats TLS, the localhost exception and
      the connection limits on the socket is still to be probed. Options:
      (a) listen by default as mongod does, with its three options, the
      embedded servers included (the faithful one, recommended); (b) the
      same for the binary, the embedded servers without one; (c) only when
      asked for; (d) none, as a scope decision.
      (2) *`tcmalloc`.* Linux arm64 mongod 8.2.11 says `allocator:
      "tcmalloc-google"` and fills the section from that allocator; this
      server's `buildInfo` says `mimalloc`. A probe of that image with
      `serverStatus` `tcmalloc: 2` gave no `cpuCache`, unlike the bullet
      above (`usingPerCPUCaches: true`, `maxPerCPUCacheSizeBytes: 0` in
      its default reply); why is not established, so re-probe before
      building it. Options: (a) link Google's tcmalloc on Linux and report
      its counters (the faithful one; its build, speed and size cost is
      unmeasured, so measure that before choosing it); (b) keep mimalloc
      and leave the section out, as a scope decision (recommended until
      (a) is measured: the section describes an allocator this server does
      not run). Filling it from mimalloc's numbers would be a stand-in.
      Verify: none -- both open parts, the Unix socket and tcmalloc, are decisions for Joe
      Backlog-ID: RM-690
- [ ] **`secantusd-mdb` does not build on Linux arm64 with GCC's default
      flags.** On Ubuntu 24.04 arm64 (GCC 13), `cargo build --bin
      secantusd-mdb` fails compiling the vendored snappy in
      `secantus-compressors`: `arm_acle.h: inlining failed in call to
      'always_inline' '__crc32cw': target specific option mismatch`. With
      `CFLAGS` and `CXXFLAGS` set to `-march=armv8.2-a` it builds. Not
      checked: which of `build_linux_aarch64`'s settings asks for the CRC
      instructions, and the smallest flag that satisfies it. Neither
      released platform (Linux x86_64, macOS arm64) is affected.
      Found while working RM-690, 2026-11-30.
      Verify: none -- a build failure on Linux arm64, which neither CI nor this Mac builds on
      Backlog-ID: RM-921
- [ ] **Query settings miss two of mongod's mechanisms.** Since 2026-11-08
      `setQuerySettings` / `removeQuerySettings` / `$querySettings` keep
      mongod's settings, a read of their shape is refused (411) or planned
      over its `indexHints` (RM-219), since 2026-11-10 its
      `queryFramework` chooses the engine, and since 2026-11-14
      `showDebugQueryShape` gives each `debugQueryShape` (RM-418), and
      since 2026-11-16 a `$jsonSchema` query's setting is kept (RM-358).
      Open: a write made to `config.clusterParameters` directly is read
      only at the next start (mongod's op observer reloads it).
      Verify: tests/backlog/test_rm_418_direct_cluster_parameter_write.py::test_a_direct_delete_of_the_query_settings_lifts_them
      Backlog-ID: RM-418
- [ ] **An `executionStats` explain of a `find` whose projection fails
      reports success.** mongod 8.2.11 answers `executionSuccess: false`
      with the error (`errorCode`, `errorMessage`), and the stages' counts
      up to the document that failed (classic's also say `failed: true`,
      SBE's have `closes: 0`, `isEOF: 0`); this server answers
      `executionSuccess: true` and runs the plan over every document, in
      both the classic and the SBE shape. To reproduce: `{z: {$add: ["$x",
      1]}}` over `x` of 1, "s", 3 (code 14 classic, 7157723 SBE, each
      `nReturned: 1`, `totalDocsExamined: 2`); the `find` itself fails
      alike on both servers. Found 2026-11-29 working RM-543.
      Verify: tests/backlog/test_rm_found_2026_11_10_rm418.py::test_explain_reports_a_projection_that_fails
      Backlog-ID: RM-898
- [ ] **A `find` under `queryFramework: "sbe"` that projects some computed
      fields, or sorts or filters what an index covers, is explained in
      the classic shape.** mongod 8.2.11 runs it in SBE and explains it so;
      this server builds the slot program for a forward collection scan,
      and since 2026-11-29 for an index-served `find`
      (`nlj` of an `ixseek` and a `limit 1` `seek`, under a `filter` of
      what the index left; a single-field index, one interval or several
      points), since 2026-11-30 with the projections and sorts below, its
      `seek` reading their fields (or a sort the index gives, which builds
      no `sort`), since 2026-11-29 with a skip, a limit or both (a skip with
      no filter over it planned under the `FETCH`, a `limitskip none` over
      the index scan; a skip and a limit over a filtered `FETCH` of several
      intervals not built, unmeasured), its filter (comparisons
      and `$in`s), skip, limit, a simple projection of top-level fields,
      since 2026-11-26 a sort on one top-level field with or without a
      limit, and since 2026-11-28 on several, with mongod's parallel-arrays
      check, or with a skip, alone or with a limit, and with a simple
      projection under or over it, and since 2026-11-28 an unsorted simple
      projection under both a skip and a limit, and a projection of paths
      (`PROJECTION_DEFAULT`, nested `MakeObj` specs), over the sort when
      sorted, and since 2026-11-29 a sort on a path (`traverseP` of each
      level, `getNonLeafSortKeyAsc` over an array; a path of three levels
      or more only as the one key), and since 2026-11-29 an unsorted
      projection that computes fields, each a top-level
      field, a constant or an `$add` of fields and numbers, since
      2026-11-30 beside fields and paths it keeps, and since 2026-11-30 a
      projection the index covers (`PROJECTION_COVERED` over the `IXSCAN`,
      no `seek`), with a skip, a limit or a sort the index gives
      (`explain/sbe/find.rs`). Also not
      built, measured 2026-11-30 on 8.2.11: a filter over a covered
      `IXSCAN` (`{x: {$mod: [2, 1]}}`: a `filter` over the `ixseek` on the
      key field's slot, with no `traverseF`); a computed projection over
      an `IXSCAN` (`{_id: 0, z: "$x"}`: `newBsonObj("z", s2)` of the key
      field's slot, a `PROJECTION_DEFAULT`); a blocking sort over a
      covered projection (`SORT` over `PROJECTION_COVERED`, its keys
      `getSortKeyAsc` of the key fields' slots, carrying the object). Also
      not built: a sort of index keys below the fetch (a `SORT` of type
      `default`); an index on a path, alone or in a compound key; two
      sort keys under one root field (mongod's
      `generateSortKey(SortSpec(...))`); a computed field under or
      over a sort (unmeasured), of a path's name (unmeasured), or of another
      operator or a path, an `$add` with a null, a nested operator (a `let`
      per operand, its frame 3) or constants alone (folded); a sorted projection of paths that keeps a sort key or
      keeps one field (unmeasured). For an `aggregate` (RM-542) the `$addFields`
      after its query are built when they set new top-level fields to
      constants or one field path; an `aggregate` whose query is sorted or
      `$project`ed, or whose `$addFields` compute, is explained classic
      (its `queryHash` and `planCacheKey` are mongod's). Found 2026-11-10
      (RM-418).
      Verify: tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_find_shapes_are_explained_as_sbe
      Backlog-ID: RM-543

### 7.085 The shared Rust storage, audited -- 2026-10-20

A read-only audit of `secantus-storage` / `secantus-wt`, the layer both
Rust servers use. The two items with gap tests were reproduced against
mongod 8.2.11 with a `secantusd-mdb` built from tree `af2629ec`; the rest
were confirmed by reading the code path and need a fault no quick test can
inject (a panic, a power loss, a failing checkpoint).

- **Scope decision — `compact` compacts the files a collection shares**
  (2026-10-26, RM-192). mongod compacts a collection's own table and its
  indexes'; here a collection's documents are rows in one of sixteen
  document shards and its indexes rows in shared tables, so `compact`
  compacts those files, gives back the free space in them whoever freed it
  (a dropped neighbour's pages included), and answers `bytesFreed` as how
  much they shrank -- mongod's measure, over the files this store keeps the
  collection in. `freeSpaceTargetMB` is WiredTiger 11.3's check, made from
  the block manager's free-bytes statistic before the vendored 11.2 is
  asked (`crates/secantus-storage/src/compact.rs`).
- [ ] **`compact`'s dry run does not estimate.** `{compact, dryRun: true}`
      answers `estimatedBytesFreed: 0` and compacts nothing. mongod 8.2.11
      runs WiredTiger 11.3's estimation phase and reports the statistic it
      leaves; the vendored WiredTiger (11.2) has no estimation phase. mongod
      answered 0 on every shape measured (2026-10-26: five collections of
      6,000 to 200,000 documents, files of 13 to 155 MB with 12 to 103 MB
      free, the default target and 1 MB), so no answer is known to differ.
      Backlog-ID: RM-316
      Verify: none -- no shape was found where mongod 8.2.11 estimates more than 0
- [ ] **`autoCompact` cannot stop a file part-way, and judges files by the
      bytes given back.** WiredTiger 11.3's background compaction server is
      rebuilt over 11.2 (`crates/secantus-storage/src/auto_compact.rs`).
      11.2 cannot interrupt a compaction, so disabling it lets the file in
      hand finish (11.3 interrupts it and counts `background compact
      interrupted`, never counted here), and closing the store waits for
      that file. 11.2 does not count the bytes a compaction rewrote, so the
      moving average that decides which files to skip for an hour -- and
      `background compact moving average of bytes rewritten` -- is of the
      bytes each pass gave back.
      Backlog-ID: RM-317
      Verify: none -- an interrupt is a timing inside WiredTiger, and the rewritten-bytes count is internal to it
- [ ] **`--repair` leaves a resurrected duplicate where mongod moves it
      aside.** When a salvage brings back a deleted document beside the
      document that replaced it (same `_id`, another RecordId), the repair
      keeps the earlier one in the `_id` index and says how many it left
      out; mongod moves the other into `local.lost_and_found.<uuid>`, which
      this server does not have, so the extra document stays in its
      collection, readable by a scan and not by `_id`.
      Backlog-ID: RM-318
      Verify: none -- needs a salvage that brings back a deleted document beside its replacement, which no quick test can stage

### 7.084 What an authenticated user may run -- 2026-10-14

`tools/probes/auth_enforcement.py` starts mongod 8.2.11 and the Rust server
with `--auth` on empty stores, gives 66 users one role each (every built-in
role, and stored roles naming one collection, one database, a collection
name on every database, the cluster, another role, any resource), and has
each run about 180 commands. It compares whether the command ran and, if
not, the code. Pinned by
`crates/secantus-storage-adapter/tests/auth_enforcement_wt.rs`.

What is open:

Re-measured 2026-10-14 (`tools/probes/admin_commands.py`, 279 of 281
replies match mongod): **61 of 12,053 differ**, none of them about who
may run a command.

- **`tools/probes/auth_enforcement.py` runs mongod as a one-member
  replica set** with `--noscripting` (this was RM-024, 2026-10-20), as the
  Rust server reports itself and as the JavaScript scope decision has it:
  a standalone answered `$changeStream`, `replSetGetStatus` and the default
  read/write concern commands differently whoever ran them. Against it the
  Rust server differs on none of 12,053 checks (66 users).
- **Scope decision — `mapReduce` with a named `out`** (Joe, 2026-10-16,
  formerly RM-027). Refused as a `--noscripting` mongod 8.2.11 refuses it
  (31264, since 2026-10-20; it answered 9 before), like every map/reduce
  but the one inline count shape. A JavaScript engine is not being built.
  The Java and Kotlin gauges' "MapReduce omits default write concern" is
  recorded in `validation_summary/expected_failures.py`. `compact` and
  `setParameter notablescan` match mongod; `reIndex` refuses as mongod does
  on a replica-set primary, which this server reports itself as. Pinned by
  `tests/backlog/test_rm_001_028.py::test_commands_mongod_runs`.
- **Scope decision — the privileges of this server's own commands**
  (Joe, 2026-10-16, formerly RM-028). `secantusAdmin.backupArchive` and
  `archiveBaseSnapshot` need cluster `readBackupFile` (the `backup` role),
  `restoreArchive` cluster `applyOps` (`restore`), `pruneOplog` cluster
  `replSetResizeOplog`, and `pruneTtl` cluster `compact`: each the action
  that guards mongod's nearest real operation (`secantus-commands/src/authz.rs`).

### 7.083 User and role commands -- 2026-10-14

`tools/probes/user_role_commands.py`, mongod 8.2.11: 16 scenarios, 399
replies over a raw connection, covering the sixteen user and role
management commands and the two that list them. The Rust server differs on
7. `tools/probes/scram_auth.py` is at none of 26.
Pinned by `crates/secantus-storage-adapter/tests/user_role_commands_wt.rs`
and the unit tests of `auth.rs` and `roles.rs`. The built-in roles and the
170 action names are a table generated from mongod
(`tools/probes/gen_builtin_roles.py` writes `builtin_roles.rs`).

What is open:

- **Scope decision — the order of a set of roles** (this was RM-030,
  2026-10-20). A user's `roles` after `grantRolesToUser`, a role's `roles`
  after `grantRolesToRole`, and the built-in roles under
  `showBuiltinRoles`: mongod keeps each in a hash set, and gave three
  different orders for one grant in one process, so no fixed order is
  mongod's. This server keeps the order they were given in, as with the
  order of `distinct` on a view.

### 7.082 Handshake, diagnostic and session commands -- 2026-10-13

`tools/probes/diagnostic_commands.py`, mongod 8.2.11 (a replica-set member):
57 scenarios, 1,148 replies over a raw connection. The commands about the
server and the connection: `hello` and its older names, `ping`, `buildInfo`,
`connectionStatus`, `getParameter`, `serverStatus`, the statistics commands,
the session commands, the fields every command takes, and the commands this
version no longer has. Most replies hold values that differ from one machine
to the next, so a step is compared whole with the volatile keys reduced to
their BSON type, or by its keys and types to a given depth. mongod answered
the same on three runs against itself. The Rust server differs on 156
replies. Pinned by
`crates/secantus-storage-adapter/tests/diagnostic_commands_wt.rs` and the
unit tests of `generic.rs`, `serverinfo.rs` and `handshake.rs`.

Still different:

- **Not measured — `validate` with `background: true`** (RM-033's
      remainder, 2026-10-16). It reads WiredTiger's last checkpoint now, so
      a collection no checkpoint holds is 26, as on mongod
      (`test_background_validate_of_an_uncheckpointed_collection`). Still
      read live, and not yet compared with mongod: a time-series
      collection's `nrecords` (its buckets), and `system.views`. A store held
      in memory answers 115 with this server's own text, because mongod's
      in-memory engine is Enterprise-only and its message could not be
      measured.
- **Scope decision — `replSetReconfig` takes one member, this server**
  (2026-10-20, under "Explicitly out of scope: real replica sets"). mongod
  8.2.11 accepts a configuration that adds a member it cannot reach and
  goes on to replicate to it; this single-node set refuses any
  configuration of more than one member (103). Every other check and
  setting is mongod's (17 scenarios, no difference), and the configuration
  is kept in `local.system.replset` across restarts.
- **Scope decision — the order of `planCacheListFilters`.** mongod lists
  index filters, and the indexes of each, in its hash set's order (setting
  `["a_1", "zz"]` lists `["zz", "a_1"]`); no fixed order can match it, so
  they are listed in the order they were set (since 2026-10-20, when index
  filters landed; formerly part of RM-143).
- **Scope decision — `buildInfo.secantusVersion` and `serverStatus.secantus`
  stay** (Joe, 2026-10-15). Each names this build beside mongod's own
  fields. They are additive, documented (`CLAUDE.md`, `docs/compatibility.md`,
  `docs/servers.md`), and how the admin UI tells this server from mongod;
  no driver compares a whole `buildInfo` reply.
- **Not a divergence a server could close — `dbHash` on `admin`.**
  `admin.system.keys` holds random signing keys, a digest no server could
  match (formerly part of RM-040).
- [ ] **`storageSize` and the index sizes are not the tables' bytes on disk.**
      `collStats`, `$collStats` and `dbStats` answer `dataSize` as
      `storageSize`, an estimate of the entries as each index's size, and 0
      free bytes. mongod reads each table's file size (and, for the free
      sizes, the block manager's bytes available for reuse) from its
      WiredTiger statistics. Measured on 2,000 documents after `fsync`: mongod
      73728 and `_id_` 65536, here 488000 and 28000. Since storage-model phase
      5 each collection and index has its own table, and
      `Storage::table_statistics` reads its statistics (RM-040). With
      `statistics=(none)` in the engine's configuration mongod's whole
      `collStats` fails with 43 CursorNotFound as it reads the size (`unable
      to open cursor at URI statistics:table:<ident> for statistic: 2018.
      reason: Invalid argument`); here only the `wiredTiger` sections carry
      the error. (Split from RM-040.)
      Verify: tests/backlog/test_rm_040_split.py::test_sizes_are_the_tables_bytes_on_disk
      Backlog-ID: RM-922
- [ ] **`latencyStats` and `top` do not count a `$graphLookup`'s searches.**
      mongod counts an access of the stage's collection for each search it
      makes, which its cache of what earlier searches found decides (10 for
      10 documents, 2026-12-01). Here the stage reads its collection once
      and nothing is counted: it needs mongod's searches and cache.
      (Found with RM-924.)
      Verify: tests/backlog/test_rm_040_split.py::test_latency_stats_count_a_graph_lookups_searches
      Backlog-ID: RM-961
- [ ] **`top` lists the collections there are, not the ones it has counted.**
      mongod lists each namespace it has a record of: one read that never
      existed, `<db>.$cmd.aggregate`, a time-series collection's buckets
      (counted as they are created, which is not counted here) and what the
      server itself read; not a collection unused since its record ended
      (`convertToCapped`). Listing only this server's records would drop the
      internal collections mongod lists, whose own accesses are not counted
      here yet. (Found with RM-924.)
      Verify: tests/backlog/test_rm_040_split.py::test_top_lists_the_namespaces_it_has_counted
      Backlog-ID: RM-962
- [ ] **Under `--auth`, some commands need a login or not where mongod
      differs.** Before any login, mongod 8.2.11 refuses `buildInfo` and
      `whatsmyuri` (13, `Command buildInfo requires authentication`), and
      this server answers them; mongod answers `listCommands`, and this
      server refuses it. mongod's `buildInfo` follows its `buildInfoAuthMode`
      parameter (`requiresAuth` by default), which this server does not have:
      build that with it. mongod's `listCommands` gives `requiresAuth: false`
      to `_isSelf`, `authenticate`, `connectionStatus`, `hello`, `isMaster`,
      `listCommands`, `ping`, `saslContinue` and `saslStart` alone, so
      measure `endSessions`, which this server also answers, too. (Found with
      RM-925.)
      Verify: tests/backlog/test_rm_040_split.py::test_commands_open_before_login
      Backlog-ID: RM-965
- **Scope decision — `hostInfo`'s `mountInfo` leaves out mongod's
  uninitialised entry** (Joe, 2026-11-30; was part of RM-926). When a
  `/proc/self/mountinfo` line does not match mongod's pattern (a private
  mount, with no optional field, or an option with a space), mongod adds
  its record anyway, the numbers never set. Measured on 8.2.11, Ubuntu
  24.04 x86_64: one entry with every string empty, `major` 5, `minor` 0 and
  a `mountId` that differed on every start (721225776, -457801888,
  -1567626192). There is no value to match. Every other entry is mongod's
  (`tests/backlog/test_rm_926_host_info_linux.py::test_extra_is_mongods`).
- [ ] **`$indexStats` does not count a `$lookup`'s or a `$unionWith`'s
      reads.** mongod 8.2.11 counts the index each sub-pipeline read uses
      and caches its plan where one was contested. For three joined
      documents over `a_1`: 1 for an uncorrelated `pipeline` (its result is
      kept), 3 for a correlated one, 1 for `localField`/`foreignField` in
      SBE and 3 in the classic engine; 1 for a `$unionWith`. Here all are
      0. It needs each engine's executors counted, not each read this
      server makes. (Found with RM-927, 2026-12-01.)
      Verify: tests/backlog/test_rm_040_split.py::test_index_stats_count_a_sub_pipelines_reads
      Backlog-ID: RM-966
- [ ] **A contested `distinct` does not use the plan cache.** mongod 8.2.11
      caches it with `createdFromQuery.distinct` and runs the active entry's
      plan. Here `distinct_plan` ranks its candidates with `plan::pick`,
      past the cache: it needs the lookup, the replanning and the store
      `plan::tried` has, over plans that may be DISTINCT_SCANs. (Found with
      RM-927, 2026-12-01.)
      Verify: tests/backlog/test_rm_040_split.py::test_a_contested_distinct_is_cached
      Backlog-ID: RM-967
- [ ] **A write's `operationTime` can be later than the write, so a change
      stream started there misses it.** `attach_cluster_time_gossip` answers
      the server's clock (`peek_cluster_time`), which any other client's or
      background write moves on between the commit and the reply. With four
      clients writing, 291 to 295 of 300 inserts were told a time that was
      not their entry's, and 0 on mongod 8.2.11, whose reply has the
      client's own last op (`attach_write_op_time`'s `opTime` takes the
      same value). It needs each client's last op kept as mongod keeps it,
      through retries and transactions; `pin_operation_time` covers only the
      command's own later writes. It also fails
      `tests/mongod_live/test_change_streams.py::test_start_at_operation_time_matches_mongod`
      now and then, when a background write lands in between (CI run
      46579348152, found with RM-927, 2026-12-01).
      Verify: tests/backlog/test_rm_040_split.py::test_a_writes_operation_time_is_its_own
      Backlog-ID: RM-969
- [ ] **`$listCatalog` differs in its multikey fields, idents and order.** It
      has no `multikeyPaths`; a geo index's `multikey` is read from the
      documents now, where mongod's stays true; its idents begin with
      WiredTiger's `table:`, and `local.oplog.rs` has none (written when the
      oplog spanned several tables; check that first); it lists by database
      and then name, not in creation order. That it names this store's own
      tables is decided (2026-10-15). (Split from RM-040.)
      Verify: tests/backlog/test_rm_040_split.py::test_list_catalog_multikey, tests/backlog/test_rm_040_split.py::test_list_catalog_idents, tests/backlog/test_rm_040_split.py::test_list_catalog_order
      Backlog-ID: RM-928

### 7.081 Geo queries -- 2026-10-13

`tools/probes/geo_queries.py`, mongod 8.2.11: 105 scenarios, 1,278 replies
over a raw connection (`$geoWithin`, `$geoIntersects`, `$near`,
`$nearSphere`, the `$geoNear` stage, and what a `2d` or `2dsphere` index
holds and refuses). A read is compared by its whole reply, a double to nine
digits; an index build or a write by its reply and by what the collection
and its indexes hold afterwards. mongod answered the same on three runs
against itself. The Rust server differed on 137 replies; since 2026-10-15
it differs on none. Pinned by
`crates/secantus-storage-adapter/tests/geo_queries_wt.rs`, `geo_edges_wt.rs`
and `geo_order_wt.rs`.

mongod tests `$geometry` on the sphere (an edge is the great-circle arc
between its ends), and a flat shape (`$box`, `$polygon`, `$center`) holds
points only. Where the code is now: `secantus_core::geoshape` (shapes, the
sphere, `$near`, what an index holds), `secantus-commands/src/near.rs`
(where `$near` may stand, its index, nearest first),
`aggregate::apply_geo_near`. The ORDER is mongod's own index scan, replayed:
`secantus_core::s2legacy` (mongod's S2 library, transcribed),
`secantus_core::geohash2d` (the `2d` hash and its coverer),
`secantus_core::geoorder` (what an index keys a document by, a query's
intervals, the `$near` stage's rings), `secantus_core::heap` (libc++'s
priority queue) and `secantus-commands/src/explain/geo.rs`.

What the probe does not reach, each found beside it:

- **Not measured — geo order past the replayed shapes** (RM-151's
  remainder; the `$or` branches and a range on a compound `2dsphere`
  index's trailing field replay mongod's scans since 2026-10-20): a `$near`
  replay past 2,000 documents (nearest first), `2dsphere` index versions 1
  and 2, and a Linux x86-64 mongod (the geo order is the macOS arm64
  reference's: libc++ heap, FMA).
- **Line against line and line against polygon are S2's own** (RM-148,
  closed 2026-10-20): `S2Polyline::Intersects` and mongod's
  `polygonLineIntersection` (`S2Polygon::IntersectWithPolyline`), with S2's
  exact predicates. Line within polygon and polygon within polygon are
  still vertex and crossing tests with a 1.5e-9 tolerance, not S2's
  clipping; they agreed with mongod on everything probed
  (`geo_queries.py`, 1,278 replies, none differ).

### 7.080 The order `find` returns documents in -- 2026-10-13

`tools/probes/find_order.py`, mongod 8.2.11: 47 scenarios, 6,531 replies
over a raw connection. A read is compared by the `_id`s it returns, in
order; a write of one document (`delete` with `limit: 1`, `update` without
`multi`, `findAndModify`) by its reply and by what the collection holds
afterwards. mongod answered the same on three runs against itself. The
Rust server differs on 77 replies (97 before Phase 4, 2026-10-15). Pinned by
`crates/secantus-storage-adapter/tests/find_order_wt.rs`.

The store says only WHICH documents match (`Storage::matching_rows`, in
insertion order) and the order is the plan mongod runs, walked over those
documents (`crates/secantus-commands/src/explain/order.rs`, on the planner
`explain` already had). `find`, the front of `aggregate`, `distinct`,
`findAndModify` and the two write commands read through it. Collections that
read in an order of their own are left as they were: time-series, clustered,
the oplog view.

What the order follows, each measured:

- An index scan returns its entries by key and then by insertion; a
  backward scan returns equal keys last first.
- `$ne`, `$nin`, `$exists`, `$type`, `$not`, `$mod` and a regex read the
  index in mongod, and come back in its order. The router reads the index
  for them too (`secantus-storage/src/scan_bounds.rs`).
- A hinted `_id` index reads in `_id` order.
- `$or` branches that are one predicate on an index's leading field share
  one scan of it; the scans come index by index, not in the order written.
- A sort on a field that holds arrays is read from the index only when the
  bounds leave no key out. Otherwise it is a sort of the scan.
- A sort the predicate's index does not return: mongod also tries a walk
  of an index that does and keeps the plan that finishes first. That is
  counted here, in mongod's own steps, for a collection of up to 2,000
  documents (`plan::walk_finishes_first`). Past that the predicate's index
  is kept.
- Where several plans could serve a query, mongod's trial is reproduced
  (`explain/trial.rs`): works counted round-robin, its plan ranker's
  scores and tie-breaking bonuses, AND_SORTED intersections (a multikey
  index's point scan included), and one plan per predicate on an index's
  array field. That trial also picks the read order.
- mongod's plan cache (since 2026-10-27, `explain/plan_cache.rs`, RM-154):
  the trial runs once per query shape and its winner is cached under
  mongod's own key and hashes (`explain/cache_key.rs`); a repeated shape
  runs the cached plan, and so reads in its order, until the plan does
  worse than ten times its works and is replanned. `explain` reports the
  hashes and `isCached`, `$planCacheStats` the entries, `planCacheClear`
  clears them. Pinned by `tests/backlog/test_rm_154_plan_cache.py`.
- Scans a sort merges (an `$in` under a sort) come out through libc++'s
  priority queue (`secantus_core::heap`), as in mongod.
- A `$match` after `$addFields` or `$unwind` that reads no field the stage
  writes moves ahead of it (`explain/hoist.rs`).
- An index of another collation does not return a sort, and a regex is
  still bounded by an index of plain strings under a query collation.
- An empty array is indexed as `undefined`, between MinKey and null, and an
  array element without the rest of the path as null.

Still different, all 77:

- **Scope decision — ties under a sort with a limit keep their arrival
  order** (this was RM-049; decided by Joe 2026-10-16, measured
  2026-10-20). mongod keeps the first `skip + limit` documents of a
  blocking sort in a heap (`TopKSorter`: `make_heap`, then `pop_heap` /
  `push_heap` per better document, `sort_heap` at the end), and the order
  equal documents come out in is the C++ library's. The decision was to
  reproduce libc++'s heap if a Linux (libstdc++) mongod agreed with the
  macOS one, and otherwise to accept the divergence. It does not: over 540
  cases of 3 to 40 documents with ties (`find` and `aggregate`, limits 2 to
  11, skips 0 to 2), mongod 8.2.12 on Ubuntu 24.04 and mongod 8.2.11 on
  macOS returned different orders in 309. No order is mongod's, so this
  server's (equal documents in the order the plan reads them) stands. The
  two gap tests were retired with the item: they asserted the macOS
  answer, which a Linux mongod would fail too.
- **An unknown hint's wording is mongod's since 2026-10-20** (it was an
  accepted difference, Joe 2026-10-16, formerly RM-051). The planner's text,
  `error processing query: ns=<ns>Tree: <query tree>\nSort: ...`, is
  rendered by `explain::debug_string` from the parsed query, and what each
  command adds to it (paging, projection, collation) was measured per
  command. Pinned by `tests/backlog/test_rm_029_056.py::test_unknown_hint_on_aggregate`
  and `tests/backlog/test_rm_planner_text.py`. `$jsonSchema` prints as the
  predicates it parses into (since 2026-10-20); `$near` is refused in
  words of its own before any plan.
- [ ] **The cost of the plan trial.** Release builds against 43463aa6
      (2026-10-15): a query two indexes could serve costs about 5 times as
      much on 2,000 documents (`{a: 5, b: 3}` over `a_1` and `b_1`), 2
      times for a range; the trial reads and decodes the collection and
      encodes its keys. `update_one` by an indexed value is 0.9 times the
      build before and 1.2 times an update by `_id`
      (`order::store_order_is_the_plans`); `{a: {$ne: 5}}` over `a_1` 0.7
      times, a regex prefix 0.01 times, now that the router reads the index.
      The plan cache landed 2026-10-27 (RM-154): a shape's trial runs until
      its entry is active, then only the cached plan is worked, within ten
      times its works. That bought little. Release builds, 2,000
      documents, median of 300 finds, two runs each, against 3b47b41a:
      `{a: 5, b: 3}` over `a_1` and `b_1` 2.0 -> 1.63 ms, a range on both
      2.66 -> 2.28 ms, where one index is 0.49 ms and `_id` 0.10 ms. The
      cost is reading and decoding the collection and keying its index,
      which checking the cached plan's works needs as the trial did. The
      lever left: keep a collection's trial documents and index keys
      between reads, or count the cached plan's works over the index
      itself.
      Backlog-ID: RM-056
      Verify: none -- performance budget (timings against an earlier build)
- [ ] **A clause pushed into an `$or`'s branches with inexact bounds is
      rechecked above the `OR`.** mongod 8.2.11 rechecks it in a FETCH in
      each branch, with none above: `{$or: [{a: 3}, {b: 5}], c:
      {$elemMatch: {$lt: 3}}}` over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1`.
      The same for `$ne`, `$not` and a one-clause `$nor` when the pushed
      field is multikey (`$not` on `d.e` too). With `c: {$exists: true}`
      the winners agree but mongod's entry is 645 bytes larger. With a
      `$nor` of two clauses mongod has FETCHes both in the branches and
      above. (Which of its two clauses bounds the scans varies from run to
      run on mongod; the size and the stages do not.) `plan::or_access_as` (`rechecked`) always lifts the clause.
      Found 2026-11-30 working RM-694.
      Verify: tests/backlog/test_rm_found_2026_11_29_rm694.py::test_a_pushed_inexact_clause_is_rechecked_in_its_branch
      Backlog-ID: RM-907
- **Not a divergence: which half of a range pushed into an `$or`'s
  branches bounds a multikey field** (was RM-908, withdrawn 2026-11-30).
  With arrays in `c`, for `{$or: [{a: 3}, {b: 5}], c: {$gt: 1, $lt: 5}}`
  over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1`, mongod 8.2.11 itself gives
  two answers on the same data: in 32 runs it cached `c` over `(1, inf]`
  23 times and over `[-inf, 5)` (with `a_1`) 9 times. This server always
  gives the second. Repeat such a comparison before filing it.
- [ ] **A single-field sparse index's `$exists: true` is rechecked when the
      index is multikey.** mongod 8.2.11 takes the bounds as exact: no FETCH
      filter, and a
      `COUNT_SCAN` for a count. Do not change the tightness alone: over a
      sparse multikey `a.b_1` this server's scan examines 18 keys of 16
      documents where mongod's examines 6 of 5, and only the recheck keeps
      the count at 5. Those extra keys come first (whether they are stored
      or only derived was not traced). `plan::use_index` and
      `bounds::leaf_bounds` (`$exists`) decide it. Found 2026-12-01 working
      RM-909.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm909.py::test_exists_over_a_multikey_sparse_index_is_exact, tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_sparse_dotted_multikey_index_holds_mongods_keys
      Backlog-ID: RM-993
- [ ] **A count over empty bounds reports one key examined.** For a count of
      `{a: {$gte: 99, $lt: 5}}` over `a_1_b_1`, mongod 8.2.11
      reports `totalKeysExamined: 0` and this server 1, both over an
      IXSCAN with `a: []`. Found 2026-12-01 working RM-909.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_count_over_empty_bounds_examines_no_key
      Backlog-ID: RM-995
- [ ] **A count over a descending, then a range-bounded field examines one key
      more than mongod's.** For a count of `{a: {$gte: 3}, b: {$lt: 5}}` over
      `{a: -1, b: 1}`,
      mongod 8.2.11 examines 107 keys and this server 108, over the same
      IXSCAN bounds; over `a_1_b_1` both examine 107. Not traced. Found
      2026-12-01 working RM-909.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm909.py::test_a_descending_scan_examines_mongods_keys
      Backlog-ID: RM-996
- [ ] **An object-form `$elemMatch` in an `$or` branch gets fewer plans than
      mongod's.** For `{$or: [{d: {$elemMatch: {e: {$lt: 3}}}}, {b: 5}], z:
      null}` over `a_1`, `b_1`, `d.e_1`, `a_1_d.e_1` and `b_1_d.e_1`, mongod
      8.2.11 caches a plan that reads `d.e_1` (two candidates, 6769 bytes on
      macOS arm64; 7415 with `{e: 1, f: null}`); this server caches none.
      With `a: 3` in that branch mongod tries six plans and this server
      four. Likely `or_access_as`'s `named`, which holds `d` and not `d.e`
      (read, not tested). Once cached, the entry needs a size:
      `plan::or_tags` finds a branch by its top-level paths, and gives none
      when several predicates of one pushed clause are on the index. Found
      2026-11-30 working RM-694.
      Verify: tests/backlog/test_rm_found_2026_11_29_rm694.py::test_an_object_elem_match_or_branch_is_cached
      Backlog-ID: RM-910
- [ ] **A contained `$or`'s branch combinations are not tried in mongod's
      lockstep order.** mongod 8.2.11's
      `internalQueryEnumerationPreferLockstepOrEnumeration` is true
      (`getParameter`): it advances every branch together before the other
      combinations, up to ten. `plan::or_variants` advances the first branch
      fastest, so for `{$or: [{a: 0, b: 2}, {c: 2, d: 2}, {b: 2, t: 1}], e:
      null}` over five single-field indexes the ten plans differ: mongod
      tries the one of three `AND_SORTED`s, this server never does, and the
      winners differ. Measured 2026-12-01 (RM-851) over 2x2, 3x2, 2x3, 4x2,
      2x4, 2x2x2 and 2x3x1 candidates a branch: every branch advances
      together until a branch runs out; that step wraps (each position
      modulo its count) and starts an odometer, the first branch fastest,
      which skips the combinations of equal positions and ends back where
      it started (2x3: 00, 11, 02, 12, 10, 01). The cap can leave out the best plan of single scans,
      which is how an `AND_SORTED` branch can win in mongod. mongod also puts
      an `AND_SORTED` branch elsewhere among the `OR`'s inputs, and gave
      `OR(b_1, c_1)` where this server has `OR(b_1, b_1, c_1)`. Once such a
      plan can win, its entry needs a size: `or_tags` takes only a branch
      read by one index scan (mongod, with intersections forced: 9862 for
      `{$or: [{a: 3, b: 5}, {c: 5}], d: null}` over `a_1`, `b_1` and `c_1`,
      macOS arm64). `{$or: [{a: 3, b: 5}, {b: 2, c: 1}], e: null}` over
      `a_1`, `b_1`, `c_1`, `a_1_b_1` and `b_1_c_1` also tries ten plans on
      both servers and picks another winner, likely by this order. mongod
      caches an `AND_SORTED` at the root only under
      `internalQueryForceIntersectionPlans` (5174 for `{a: 3, b: 5}`), a
      parameter this server does not have: in 60 random collections none
      won at the root. Found 2026-11-29 working RM-694.
      Verify: tests/backlog/test_rm_found_2026_11_29_rm694.py::test_or_branch_combinations_are_tried_in_lockstep
      Backlog-ID: RM-899

### 7.079 `$out` and `$merge` -- 2026-10-13

`tools/probes/out_and_merge.py`, mongod 8.2.11: 16 scenarios, 376 replies
over a raw connection. Each case compares the reply AND what the source
and the target hold afterwards: documents in order, indexes, options. The
Rust server differs on 4 of 376. Pinned by
`crates/secantus-storage-adapter/tests/out_and_merge_wt.rs`.

`$merge` is written with the `update` command, one statement a document,
as mongod writes it (`aggregate::apply_merge`): `merge` is `{$set: doc}`,
`replace` a replacement, `keepExisting` `{$setOnInsert: doc}`, a pipeline a
pipeline update with `c: {new: doc}`, `fail` an insert.

Still different, all 4:

- `cursor: {batchSize: 0}` (2): mongod does not run the stage until the
  first `getMore`. Decided 2026-10-16 (Joe): cursors stream as mongod's
  do, a suspended plan pulled a batch at a time.
- A `$merge` whose first write fails to parse its query (1): mongod has
  already created the target.
- The collation key in a duplicate-key message under a collation (1):
  ICU's bytes.

A fifth comes and goes: with two `on` fields, one of them missing from
the source document, mongod inserts `{_id, a: null, k}` on one run and
`{_id, k, a: null}` on another. This server always stores them sorted.
It is the upsert seed order of 7.077.

Not measured: `$merge` into another database; `$out` and `$merge` in a
transaction.

### 7.078 `insert`, `delete`, `count` and `distinct` -- 2026-10-12

`tools/probes/insert_delete_count_distinct.py`, mongod 8.2.11: 38
scenarios, 905 replies over a raw connection. Each case runs against a
collection of its own and compares the reply AND the documents left
behind, in the order the collection holds them. The Rust server differs on
32. Pinned by
`crates/secantus-storage-adapter/tests/insert_delete_count_distinct_wt.rs`.

A document `_id` is compared by value: the `_id_` index is keyed by the
KeyString of `_id` (store format 4), where `{a: 1}` and `{a: 1.0}` are one
key, so there is no claim beside it.

Still different, of those 32 (the other four are the items below):

- **The message for a hint that names no index** (20, with 7.077's 7):
  mongod's since 2026-10-20 (see 7.080); the probe was not re-run then.
- `$where` in a query (3): not run here.
- `$near` with no geo index (2): mongod answers 291; this server finds
  nothing.
- Which unique index a duplicate of two is reported for (1): mongod
  checks them in the order they were built, which the catalog does not
  record (the same gap as `listIndexes` order).
- The collation key printed in a duplicate-key message under a collation
  (1): ICU's bytes.
- `$expr` that fails when folded (1): mongod adds `Failed to optimize
  expression :: caused by ::`.

A `readConcern` with an `atClusterTime` older than the oldest timestamp is
`239 SnapshotTooOld` on `find`, `aggregate` and `distinct`, as on mongod
(measured 2026-10-16).

- [ ] **RUST MongoDB server: `includeQueryStatsMetrics` adds nothing.**
      mongod 8.2.11 answers `includeQueryStatsMetrics: true` on `find`,
      `aggregate` and `distinct` with a `metrics` document: `keysExamined`,
      `docsExamined`, `hasSortStage`, `usedDisk`, `fromMultiPlanner`,
      `fromPlanCache` (which the explain module's plan and executionStats
      could supply), and work and time counters (`cpuNanos: -1`,
      `numInterruptChecks`, `workingTimeMillis`, ...) that no plan derives.
      Measured 2026-10-16: mongod's `metrics` has 14 fields (keysExamined,
      docsExamined, bytesRead, readingTimeMicros, workingTimeMillis,
      hasSortStage, usedDisk, fromMultiPlanner, fromPlanCache, cpuNanos,
      three delinquency counters, numInterruptChecks), per batch, on find,
      aggregate, distinct, count and getMore. This server could compute the
      key and document counts, `hasSortStage`, the working time and
      `cpuNanos`, and since the plan cache landed (2026-10-27, RM-154)
      `fromPlanCache` and `fromMultiPlanner` too (`explain/order.rs`'s
      `consult` knows whether a read ran a cached plan or a trial), and
      since RM-023 (2026-10-27) `bytesRead` / `readingTimeMicros` from
      WiredTiger's per-session statistics; not `numInterruptChecks` (RM-360)
      or the three delinquency counters (mongod's execution admission
      control, RM-355), which since 2026-11-09 each operation's execution
      admission context counts (`AdmissionContext::delinquent_acquisitions`
      and the two delinquency totals).
      **Decided 2026-10-16 (Joe):** leave it open; no stand-in values. Build
      it when those mechanisms exist.
      Blocked (checked 2026-11-14): waits on RM-355 (execution admission
      control) and RM-360 (interrupt checks), per the decision above; both are
      still open in part.
      Backlog-ID: RM-170
      Verify: tests/backlog/test_rm_found_2026_10_16.py::test_include_query_stats_metrics_adds_a_metrics_document

### 7.077 `update` and `findAndModify` -- 2026-10-12

`tools/probes/update_commands.py`, mongod 8.2.11: 30 scenarios, 1,295
replies over a raw connection. Each case runs against a collection of its
own and compares the reply AND the documents left behind. The Rust server
differs on 17 of 1,295. Pinned by
`crates/secantus-storage-adapter/tests/update_commands_wt.rs`.

What is left, on the RUST MongoDB server:

- **`$where` in an update's query** is refused as a `--noscripting`
  mongod refuses it (the no-server-side-JavaScript scope decision, formerly
  RM-060): the statement's `writeErrors` entry, 6108304. Pinned by
  `tests/backlog/test_rm_057_084.py::test_where_in_an_update_query`.

### 7.076 DDL and admin commands -- 2026-10-12

`tools/probes/ddl_admin_commands.py`, mongod 8.2.11: 37 scenarios, 809
replies over a raw connection (`create` and every option it takes,
`listCollections`, `collMod`, `renameCollection`, `drop`, `dropDatabase`,
`dbStats`, `collStats`, `dataSize`, `listDatabases`, and invalid database
names across thirteen commands). Byte counts are compared by type only. The
Rust server differed on 2 of 809, `listDatabases` without `config` and
`dbStats` without the filesystem's sizes; both were fixed on 2026-10-16
(the probe was not re-run then). Pinned by
`crates/secantus-storage-adapter/tests/ddl_admin_commands_wt.rs`.

### 7.075 `explain`, command by command -- 2026-10-12

`tools/probes/explain_commands.py`, mongod 8.2.11: 51 scenarios, 791
`explain` replies over a raw connection (`find`, `count`, `distinct`,
`aggregate`, `update`, `delete`, `findAndModify`; index bounds, sort,
paging, projection, `$or`, hints, collation, views, execution counts, what
the command refuses). Nearly every scenario offers the planner ONE usable
index or none, so the plan is a rule and not the outcome of mongod's trial
runs; the scenarios named `choice:` offer two. The Rust server differs on
35 of 791 (72 before Phase 4, 2026-10-15). `explain` (`crates/secantus-commands/src/explain/`) derives the
plan from mongod's planning rules, and `executionStats` from walking that
plan over the collection's documents. Pinned by
`crates/secantus-storage-adapter/tests/explain_commands_wt.rs`.

What is left, all on the RUST MongoDB server:

- [ ] **`aggregate` stages mongod runs in its slot-based engine, beyond a
      plain `$group`.** mongod 8.2.11 pushes a `$group` not served by a
      DISTINCT_SCAN, and `$count`, `$sortByCount`, `$bucket` and `$lookup`,
      into SBE and explains them with `explainVersion: "2"`, a
      `winningPlan` of `{queryPlan, slotBasedPlan}` and executionStats made
      of SBE stages. Since 2026-11-08 (`explain/sbe/`) this server builds,
      prints and RUNS that plan for a `$group`, or the `$group` a `$count`
      is, over a forward collection scan with no sort, projection, hint or
      collation, whose filter is `$eq` / `$lt` / `$lte` / `$gt` / `$gte` of
      a number, string or boolean on a path of named fields, `$eq: null`
      (on a dotted path too, since 2026-11-28), an `$in` of such values (holding null too, on one
      field since 2026-11-27, on a dotted path since 2026-11-28), the `$not: {$in}` a `$nin` is
      (not a dotted one holding null; since 2026-11-28), the `$not: {$eq}` a `$ne` is
      (since 2026-11-14), the `$not` of any of those comparisons, and the
      `$and`s, `$or`s (since 2026-11-29) and `$nor`s (with the `$not`s,
      since 2026-11-30) of those, nested to any depth (`explain/sbe/filter.rs`), with a skip and a limit where the
      group reads no field (RM-072), and under a group that reads top-level
      fields with its dependency projection between the skip and the limit
      (since 2026-11-28); whose `_id` is a field path, `$$ROOT`,
      a scalar constant or an object of those, whose arguments are field
      paths or `$$ROOT` (numeric constants for `$sum`), with `$sum`,
      `$count`, `$avg`, `$first`, `$last`, `$min`, `$max`, `$push` and
      `$addToSet`, and at most one distinct dotted path; and the `limit 0`
      / `coscan` plan over a collection that does not exist, and an
      `$exists` (`exists(s)` on one field, a `traverseF` of
      `exists(getField(...))` on a dotted path, since 2026-11-28), and a
      `$type`, a `$size`, a `$mod` and a `$regex` (and the `$not` of each, since 2026-11-30). Still the
      classic `$cursor` / `stages` shape: any other filter (an `$elemMatch`,
      measured 2026-11-30: `((isArray(s3) && traverseF(s3, lambda(l3.0) {
      <tests of l3.0> }, false)) ?: false)`, the object form's lambda
      `(typeMatch(l4.0, 24) && <filter over getField(l4.0, "b")>)`, its
      lambdas numbered from one id more than a plain leaf's for the value
      form (`l3` for `$gt`) and from `l4` for one field (`l5` for two or
      for `b.c`); an `$in` holding a regex beside another value, or two regexes
      (an `$or` of regexes on one path too), measured 2026-11-30: `(isMember(l2.0, s4) ||
      ((isMember(l2.0, [/ab/]) ?: false) || (regexMatch([PcreRegex(/ab/)],
      l2.0) ?: false)))` with the other values in the `InList`, and no
      first `isMember` (but an empty `InList()` in the environment) when
      all are regexes; a constant of another type; mongod keeps the `$bits*` tests
      classic too), the `$in` an `$or` of equalities on one path becomes, ...), a sorted,
      projected or index-served front (`IXSCAN` / `FETCH` under a group
      that reads a field; the single-interval `FETCH` under one that reads
      none is built since 2026-11-27, RM-695; the `COUNT_SCAN` of a single-field
      index under a group that reads no field is built since 2026-11-14,
      RM-072), a skip or limit with a group that reads a dotted path (its
      projection is a `PROJECTION_DEFAULT`, a `makeBsonObj` stage) or
      `_id`, `$lookup`,
      `$sortByCount` / `$bucket` (not desugared before
      `secantus_core::sbe::pushdown`, which the executor shares), any other
      accumulator or expression (the expression compiler of
      `gen_expression.cpp`), a collation (its env slot), and two or more
      distinct dotted paths (mongod orders their slots by an
      `absl::flat_hash_map` salted per process, so its own order varies
      from run to run). The SBE stages never spill here (`usedDisk` is
      always false), and the `$cursor` batches are capped by count only,
      not by `internalDocumentSourceCursorBatchSizeBytes`.
      `explain_commands.py` replies (0-based steps, measured 2026-11-08):
      `aggregate: stages after the cursor` 7, 8, 11; `aggregate: $group
      and $lookup` 2, 5, 6, 7; `executionStats: aggregate` 6. Also open in listings: mongod
      constant-folds (`{$abs: -1}` is `{$const: 1}`) and orders the fields
      of object-form operators its own way (`$dateToString`).
      **Decided 2026-10-16 (Joe):** reproduce SBE faithfully: transcribe
      mongod 8.2.11's SBE stage builders for these shapes and EXECUTE the
      slot programs, so `queryPlan`, `slotBasedPlan` and the SBE execution
      stats all come from running the plan. Not a printed stand-in.
      Backlog-ID: RM-071
      Verify: tests/backlog/test_rm_057_084.py::test_explain_of_a_group_pushed_into_the_query
- [ ] **A misplaced `$near` is not always refused with 5626500.** mongod
      8.2.11 answers 5626500 (`$geoNear, $near, and $nearSphere are not
      allowed in this context ...`) for a `$near` in a `$match` of a
      `$facet`, `$lookup` or `$unionWith` pipeline, over an empty collection
      too; this server runs the pipeline. So also the explain of a view's
      `find` (291 here), and `{a: {$near: [0, 0], $foo: 1}}` in a
      `$geoNear`'s `query` (34413 here). A malformed one in a `$match` is
      RM-1036, though `{a: {$near: "x"}}` is `near must be first` on mongod
      there too. Found 2026-12-01 working RM-911.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm911.py::test_a_near_in_a_sub_pipeline_is_refused
      Backlog-ID: RM-1053
- [ ] **An undefined variable in some pipeline filters is not refused
      (17276).** mongod 8.2.11 gives `Use of undefined variable: NOPE` for
      `{$expr: "$$NOPE"}` in a `$match` of a `$unionWith` pipeline (2
      `query uses a construct the Rust server does not support` here; the
      command's `let` is not in scope there) and in a `$geoNear`'s `query`
      (accepted here, as is a constant `{$divide: [1, 0]}`, which mongod
      refuses as it optimizes). In any `$match` it is also named ahead of a
      bad argument after it (`{$or: [{$expr: "$$NOPE"}, {a: {$size: -1}}]}`),
      where this server, which checks variables after the whole pipeline has
      parsed, names the argument. Found 2026-12-01 working RM-911.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm911.py::test_an_undefined_variable_in_a_pipeline_filter_is_refused
      Backlog-ID: RM-1054
- [ ] **An `update` or `delete` does not fold its `let` into its filter.**
      mongod 8.2.11 refuses `{$expr: {$divide: [1, "$$v"]}}` with `let: {v:
      0}` as 2 `Failed to optimize expression :: caused by :: can't $divide
      by zero`, over an empty collection and in an explain too. This server
      answers `can't $divide by zero` when it meets a document, else `ok`.
      A 2026-10-24 measurement (`expression_problem_in_filter_with`) has the
      two answering `n: 0` on an empty collection: find what differed before
      fixing it. Found 2026-12-01 working RM-911.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm911.py::test_a_write_folds_its_let_into_its_filter
      Backlog-ID: RM-1055
- [ ] **An SBE plan's `InList` is always printed in the command's order.**
      mongod 8.2.11 sorts some lists in place while it canonicalises the
      filter, and `slotBasedPlan` shows it: `{$and: [{a: {$in: [2, 1]}},
      {a: {$in: [4, 3]}}]}` before a `$count` prints `InList(1 2)` and
      `InList(3 4)`, and `{$or: [{a: {$in: [2, 1]}}, {a: {$gt: 9}}]}`
      `InList(1 2)`; this server prints `2 1` and `4 3`. The program
      tests the same values either way. "Two lists on one path" is not the
      rule. Sorted too: an `$in` beside a `$nin` on the path, two lists
      of one path in different branches of an `$or`, and with them a list on
      another path (`{$or: [{b: $in, a: $in}, {b: $in, s: "1"}]}` sorts all
      three). Not sorted: a lone `$in`, with a `$gt` or `$ne` beside it on
      the path in an `$and`; a list on a path of its own beside
      two sorted ones in an `$and`; and two lists of mixed types (`["b", 2,
      null]`, `[4, "a", 3]`) on one path. Read what sorts `InListData`
      (the match expression comparison and the `$or` rewrites) before
      fixing it. Found 2026-11-30 working RM-071.
      Verify: tests/backlog/test_rm_found_2026_11_30_rm071.py::test_an_in_list_is_printed_in_the_order_canonicalising_left_it
      Backlog-ID: RM-900
- [ ] **Two regexes with the same options in another order compare equal.**
      mongod 8.2.11 compares a regex's options as the text they are:
      `{s: {$regex: "ab", $options: "mi"}}` (or `"iim"`) does not match a
      stored `/ab/im`, nor `"ii"` a stored `/ab/i`, in a `find`, a `count`
      or an aggregate. This server sorts and dedups them first and returns
      the document (`regexutil::regex_eq`, the matcher's and `$addToSet`'s
      equality, and `regex_sort_key`, the BSON order's; `sortkey.rs` writes
      the normalised options into index keys, so read what an index needs
      before changing it). The 2026-09-01 probe that set this sent its
      regexes through pymongo, whose `Regex` always sends its options
      sorted, so it never compared two orders. Found 2026-11-30 working
      RM-071.
      Verify: tests/backlog/test_rm_found_2026_11_30_rm071_regex.py::test_a_regex_equals_only_one_with_its_options_as_written
      Backlog-ID: RM-929
- [ ] **`explain` prints the `$not` of a negation as a nested `$not`.**
      mongod 8.2.11 prints `{c: {$not: {$ne: 3}}}` as `{$nor: [{c: {$not:
      {$eq: 3}}}]}`, and so the `$not` of a `$nin`, a `$not` or a falsy
      `$exists`, a `$nor` of one such clause, and any of them in an `$and`
      or `$or`. This server prints `{c: {$not: {$ne: 3}}}` or `{c: {$not:
      {$not: ...}}}`. `not_of` and `negate` (`secantus-core`'s
      `explain.rs`) and `field_clauses`' `$not` build them; inside a value
      `$elemMatch` mongod does nest the `$not`s. The rows match.
      Found 2026-12-01 working RM-845.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm845.py::test_not_of_a_negation_prints_a_nor
      Backlog-ID: RM-1022
- [ ] **`explain` echoes `$ne` and `$nin` in a value `$elemMatch`.**
      mongod 8.2.11 prints `{$elemMatch: {$ne: 3}}` as `{$elemMatch: {$not:
      {$eq: 3}}}`, and a `$nin` as the `$not` of its `$in`. Two negations in
      one `$elemMatch` (`{$exists: false, $ne: 3}`) print two `$not` keys,
      which pymongo shows as one and a `bson::Document` cannot hold, so
      do not let one replace the other in a tree that is matched with. The
      rows match.
      Found 2026-12-01 working RM-845.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm845.py::test_a_value_elem_match_prints_ne_as_its_not
      Backlog-ID: RM-1023
- [ ] **A negated `$exists` in a value `$elemMatch` is read from a sparse
      index.** mongod 8.2.11 scans the collection for `{c: {$elemMatch:
      {$exists: false, $gt: 0}}}` with a sparse `c_1` (multikey); this
      server scans the index and fetches. Only this filter was measured, and
      no rows matched it on either server.
      Found 2026-12-01 working RM-845.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm845.py::test_a_negated_exists_in_an_elem_match_skips_a_sparse_index
      Backlog-ID: RM-1024
- [ ] **A `FETCH` over an index scan of intervals that are not all
      points is not run in SBE under a group that reads no field.**
      mongod 8.2.11 runs `count` on a view `{$match: {a: {$gt: 1}}}` with
      `query: {b: {$ne: 1}}` (or `$nin`) over `b_-1` as an SBE plan whose
      outer side is an `ixscan_generic IndexBounds("field #0['b']: [MaxKey,
      1), (1, MinKey]")` (`totalKeysExamined` one more than the keys it
      returns); this server keeps the classic cursor. Several POINT
      intervals are built since 2026-11-29 (RM-831: an `unwind` of the
      environment's array of seek keys into the `ixseek`). Found
      2026-11-29 working RM-831.
      **Decided 2026-10-16 (Joe):** as RM-071, transcribe and execute.
      Verify: tests/backlog/test_rm_found_2026_11_29_rm831.py::test_count_on_a_view_over_range_intervals_runs_ixscan_generic
      Backlog-ID: RM-861
- [ ] **A `$count` over a compound, multikey or dotted index is explained
      in the classic shape.** mongod 8.2.11 explains a group that reads no
      field over each as SBE: a `GROUP` over a `COUNT_SCAN` (one interval)
      or a bare `IXSCAN` (several); this server prints the classic `FETCH`
      over `IXSCAN`. `seekable` (`explain/mod.rs`) takes single-field,
      undotted indexes that are not multikey. `count` on a view is the
      same. The counts match. Found 2026-12-01 working RM-862.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm862.py::test_count_stage_over_other_indexes_runs_in_sbe
      Backlog-ID: RM-1018
- [ ] **A `$count` over several points of an index reads its documents.**
      mongod 8.2.11 runs `{$match: {b: {$in: [1, 2]}}}, {$count: "n"}`
      over `b_-1` from the keys: the profiler's `docsExamined` is 0 and
      `keysExamined` 13; this server fetches each document (13, and 14
      keys). Its explain has been mongod's since RM-862;
      `order::count_scanned` runs only a `COUNT_SCAN`, of one interval.
      Found 2026-12-01 working RM-862.
      Verify: tests/backlog/test_rm_found_2026_12_01_rm862.py::test_count_stage_over_several_points_reads_no_document
      Backlog-ID: RM-1019
- [ ] **An `executionStats` explain of `count` on a view writes the plan
      cache.** mongod 8.2.11 leaves `$planCacheStats` empty after it (a
      real `count` caches its plan on both servers); this server stores
      the plan its trial chose, active, so a later explain of the same
      shape reports a rejected plan as `isCached: true`. An `aggregate`
      explain of `{$match: {b: {$in: [0, "x", 2]}, a: {$gt: 30}}}, {$count:
      "n"}` run twice shows it too. Found 2026-11-29 working RM-831 (why
      `tests/mongod_live/test_sbe_fetch_explain.py` has no mixed-type
      `$in` case).
      Verify: tests/backlog/test_rm_found_2026_11_29_rm831.py::test_explain_of_count_on_a_view_writes_no_plan_cache_entry
      Backlog-ID: RM-863
- [ ] **A fusion's window and group stages report no memory figures.**
      At `executionStats`, mongod 8.2.11 gives each `$_internalSetWindowFields`
      a `$rankFusion` runs (top level and in its input's `$unionWith`) its
      `maxFunctionMemoryUsageBytes` per rank field (`a_rank: 344`) and
      `maxTotalMemoryUsageBytes`, the top-level `$group` its
      `maxAccumulatorMemoryUsageBytes` (`docs`, `a_score`, `b_score`) and
      `totalOutputDataSizeBytes`, and the `$sort` its
      `totalDataSizeSortedBytesEstimate`; this server reports them empty or
      zero. The counts match since 2026-11-29. Found 2026-11-26 working
      RM-696. Cause (measured 2026-11-29): the fusion does not run the
      stages it lists. `hybrid::prepare` desugars it into
      `$_secantusFusePrep` (per input) and `$_secantusFuse`
      (`secantus-core/src/hybrid.rs`), which rank, group and sort in code
      of their own and never call `memlimit::record_window` /
      `record_group` / `record_sort`, so `count_fusion_stages`
      (`explain/union.rs`) and the top-level listing get an empty
      `SpillReport`. The faithful fix is to execute mongod's desugaring,
      the stages the explain lists (`$replaceRoot {docs: "$$ROOT"}`,
      `$_internalSetWindowFields` `$rank`, `$addFields`, the `$group` of
      `$first` / `$max`, `$setMetadata`, the `$sort` on score and `_id`),
      so the window, group and sort engines record themselves; the move
      has to carry `$scoreFusion`'s normalisation and `scoreDetails`.
      Those stages run as a plain pipeline on this server already give
      mongod's keys (`a_rank: 344`; the group's `a_score` / `b_score`
      720), but not its byte totals until RM-893 is fixed; the top-level
      `$sort` also counts the score metadata (mongod 8208, 5046 without
      `$setMetadata`).
      Verify: tests/backlog/test_rm_found_2026_11_15_rm426.py::test_a_fusions_stages_report_their_memory_as_mongod_does
      Backlog-ID: RM-830
- [ ] **A document `$replaceRoot` builds around `$$ROOT` is sized at about
      half what mongod gives it.** mongod 8.2.11, six `{_id, x}`
      documents: after `{$replaceRoot: {newRoot: {docs: "$$ROOT"}}}` a
      `$sort` reports `totalDataSizeSortedBytesEstimate` 2220 (this server
      864), and a `$_internalSetWindowFields` after a `$sort` and the wrap
      `maxTotalMemoryUsageBytes` 2152 (1158; that `$sort` 5472 against
      2490). Without the wrap the two agree (1136; 1566 after an
      `$addFields`). Probably mongod counting the wrapped document's own
      storage as well as the `$$ROOT` it holds; read the sizing from
      `Document::getApproximateSize` before fixing it. It moves every
      fusion's figures (RM-830). Found 2026-11-29 working RM-830.
      Verify: tests/backlog/test_rm_found_2026_11_29_rm830.py::test_a_wrapped_root_is_sized_as_mongod_sizes_it
      Backlog-ID: RM-893

### 7.074 Change streams, command by command -- 2026-10-11

`tools/probes/change_stream_commands.py`, mongod 8.2.11 as a replica-set
member: 115 scenarios over a raw connection (what `$changeStream` accepts,
every event's shape, `getMore`, the invalidating operations, resuming by
`resumeAfter` / `startAfter` / `startAtOperationTime`, the three scopes,
pre-images, transactions), each on a database of its own. The Rust server
differs on none (re-measured 2026-11-09 after RM-454; 1 earlier that day, 2 on 2026-10-16, 5 before). The harness salts database names per run, because
mongod keeps the oplog of earlier runs and a stream started in the past
would see them. What is left:

- [ ] **A shared scan of an `$or` beside other clauses rechecks in one
      FETCH, not two.** When branches share one scan whose bounds do not
      decide them, mongod 8.2.11 rechecks the `$or` in a FETCH of its own
      under the one of the other clauses: `{$or: [{a: null}, {a: {$gt:
      95}}], c: {$lt: 5}, b: {$gt: 1}}` over `a_1` and `c_1` reads
      `FETCH(b, c) <- FETCH($or) <- IXSCAN a_1` (entry 4565 bytes on macOS
      arm64). This server has one FETCH of all three (4376). Nesting them
      in `index_plans` / `access` needs the stream and the executors
      checked over a FETCH of a FETCH, and `plan::or_tags` finds the `$or`
      read among several by what the FETCHes recheck. Found 2026-12-01
      (RM-851).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm851.py::test_a_shared_inexact_or_scan_has_a_fetch_of_its_own
      Backlog-ID: RM-987
- [ ] **An `AND_SORTED`'s FETCH rechecks in the canonical order.** mongod
      8.2.11 puts the clauses the scans were assigned first: `{$or: [{a: 1},
      {b: 2}], e: 3, f: 4}` over the four fields' indexes lists `e`, `f`,
      then the `$or` above `AND_SORTED(e_1, f_1)`; this server lists the
      `$or` first (`index_plans` takes `assemble(parts)`). Found 2026-12-01
      (RM-851).
      Verify: tests/backlog/test_rm_found_2026_12_01_rm851.py::test_an_intersection_rechecks_its_own_clauses_first
      Backlog-ID: RM-988
- [ ] **An `$or` with a compound branch beside a clause is enumerated as the
      product of its branches' indexes; mongod's list is shorter.** mongod
      8.2.11 lists eight plans for `{$or: [{a: 3, b: 1}, {b: 5}], c: {$lt:
      3}}` over `a_1`, `b_1`, `a_1_c_1`, `b_1_c_1` and `c_1_a_1` (an `OR`
      of `FETCH` over `b_1` and `b_1_c_1` wins; no plan reads one index for
      both branches but through the `b_1` / `b_1_c_1` pair, nor `a_1_c_1`
      with `b_1_c_1`); `or_variants` (RM-826) offers the full product up to
      ten, eleven plans. Which pairs the enumerator drops is not modelled.
      Found 2026-11-28 (RM-826).
      Verify: tests/backlog/test_rm_found_2026_11_28_rm826.py::test_an_or_of_a_compound_branch_enumerates_mongods_combinations
      Backlog-ID: RM-852
- [ ] **RUST MongoDB server: a change stream's `docsExamined` leaves out
      mongod's own oplog entries.** mongod 8.2.11's `executionStats` of a
      change stream counts every oplog entry its scan reads from the start
      time, its periodic no-ops among them; this server's oplog keeps no
      no-op entries, so its `docsExamined` counts only the writes (the
      counts of the entries the stream keeps match since RM-453, 2026-11-15).
      Verify: none -- mongod writes its no-ops on a timer, so no test can pin how many a scan reads
      Backlog-ID: RM-700

### 7.073 The cursor commands -- 2026-10-11

`tools/probes/cursor_commands.py`, mongod 8.2.11: 85 scenarios (`find`'s
cursor options, `getMore`, `killCursors`, the cursors of `aggregate` and the
listing commands, tailable cursors, `count`, `distinct`). The Rust server
differs on 5 scenarios. What is left:

- [ ] **RUST MongoDB server: a time-series read beside a TTL or 2dsphere
      index, a partial index of `$type` / `$in`, a `$where` / `$text`
      filter, or an `$expr` it cannot push down, still reads the collection
      at the command.** Since 2026-11-26
      an index of its own (an ascending / descending key, with or without a
      collation, and with or without a partial filter of comparisons or
      `$exists: true`) is kept over the buckets as mongod keeps it
      (`{control.min.v: 1, control.max.v: 1}`, the partial filter as
      `index_bucket_filter` writes it, `ts_store::sync_bucket_indexes` after
      `createIndexes` / `dropIndexes` / `collMod`) and a read plans over it
      with this server's planner (`explain::bucket_access`, the bucket
      filter's `$_internalExpr*` comparisons read as the plain ones when it
      tests a partial filter; an `$or` is planned under a SUBPLAN: one scan
      of the buckets when a branch has no bounds, the index when every
      branch has): measured 8.2.11, `v < 100` and `v = 5` are an IXSCAN
      (`control.min.v` leads), `v >= n` / `v > n` alone a COLLSCAN of the
      buckets in order (only the second key field is bounded), `v < 3000, v
      > 5` beside `partialFilterExpression: {v: {$gt: 5}}` an IXSCAN of the
      partial index, `v < 100` beside `{v: {$exists: true}}` a COLLSCAN (a
      `$_internalExprLt` does not prove `$exists`), a collated index
      served only to a read under the same collation, a hint to any index
      over the buckets its scan (collated or not, under a collation or not,
      with a meta filter or not), and an `$or` of branches an index each
      answers (one index per branch, a bounded scan of each) is the `OR` of
      their scans, read one after the other and each bucket once, under a
      SUBPLAN (`BucketAccess::Union`, each scan's bounds tested on the
      entry's key; measured 8.2.11, 2026-11-28: `v < 100 or w < 100` beside
      `{v: 1}` and `{w: 1}`, `rejectedPlans: []`, 112 after the delete, 3 of
      3 runs). An `$expr` comparison of a field with a
      constant derives the bucket predicates mongod derives (`$eq`; `$gt` /
      `$gte` with the field first, `$lt` / `$lte` with it second; `$lt` of
      the field none), and one that derives none reads the buckets in
      order. What is left: a string filter under a collation (the bucket
      bounds and the index over the buckets compare without the collation:
      this server reads whole, 99 where mongod leaves 53); a TTL or
      2dsphere index
      (`{data.loc: "2dsphere_bucket"}`); a partial index whose filter is
      `$type`, `$in`, ...; `$where` and `$text` filters with an index of its
      own, and an `$expr` that is not a single comparison (`$and`, `$or`,
      computed operands: mongod derived only the first clause of one `$and`
      measured, `$gte` of `v` alone); a read two indexes could answer is mongod's trial between the
      plans, which `explain::bucket_access` runs over the buckets as a
      read of the collection does (the candidates' scans, the clustered
      scan of the bucket `_id`s among them, raced and ranked by
      `explain::trial`, the plan cache consulted and written; RM-810 and
      the `$or` trials, 2026-11-28: with the meta filter beside the `$or`
      of two indexes the default index's scan wins the trial, 144 after the
      delete, and a branch two indexes answer is a trial of its own,
      112). The winner's trial results (up to 101 buckets) are the cursor
      stage's whole first buffer, then it reaches 224 buckets in all, as
      the buffers of 32, 64 and 128 do with no trial. Where
      mongod filters the buckets it buffers (a collection scan under a
      measurement-level filter) its count after the delete varies between
      runs (2,294 to 2,298 for `v > 10`, 1,915 to 1,917 for `v < 3000, v >
      3` beside the partial index, 1,021 to 1,028 for `$expr: {$gte: ["$v",
      "$w"]}`, 62 to 63 for `v > 3900` under a collation) and this server's
      is one number (2,292, 1,915, 1,017), so no test pins those. Found
      while working RM-457, 2026-11-15.
      Measured 2026-11-28 (mongod 8.2.11, the count after a delete): a TTL
      index (mongod needs its partial filter on the meta field), a
      2dsphere index and a `$text` / `$where` filter read as mongod does
      (`$where` and `$text` are refused alike), so they are not left; the
      string filters under a collation and the `$expr` that is no single
      comparison are the tests of `test_rm_701_time_series_remainder.py`.
      Verify: tests/backlog/test_rm_701_time_series_remainder.py::test_a_time_series_string_filter_under_a_collation_buffers_as_mongod, tests/backlog/test_rm_701_time_series_remainder.py::test_a_time_series_expr_that_is_no_single_comparison_buffers_as_mongod
      Backlog-ID: RM-701
- **Not probed (RM-083's remainder, 2026-10-17)** -- `oplogReplay`,
  `$meta: "textScore"` sorts, an `explain: true` aggregate. Every
  `{$meta}` shape measured on 8.2.11 matches since 2026-10-17, except a
  `$project` of `sortKey` with no `$sort` before it: both refuse it with 2,
  in different words (mongod's names its planner). The record-id counter is
  NOT stored: mongod rebuilds it from the largest record id when it reopens
  a collection, and so does this server. A store written before 2026-10-16
  keeps its store-wide record ids on existing documents. Not measured: a
  collection dropped while a transaction still holds uncommitted inserts in
  it (RM-084's situation) could reuse a record id when recreated.

### 7.072 Sessions, transactions and retryable writes -- 2026-10-11

`tools/probes/transactions.py`, mongod 8.2.11 as a replica-set member: 267
scenarios, each a script of commands over raw connections with the session
fields written out (the transaction state rules, what a transaction refuses,
conflicts, collections made in a transaction, cursors, the session commands,
retryable writes). The Rust server differs on 4 (2026-11-09): two `$where`
scenarios (no server-side JavaScript, a scope decision), the collation key
of a duplicate-key message (7.078) and the `createIndexes` below. The probe
masks only the write-conflict cause. What is left:

- [ ] **RUST MongoDB server: smaller differences.** The session errors
      are worded for a session with no user (not measured with one). A `createIndexes` that
      waits on a transaction past `maxTimeMS` (the probe's "an index built
      under a transaction"): mongod 8.2.11 adds a `writeConcernError` (50)
      to its 50 in 2 runs of 2 on 2026-11-09, where this server answers a
      plain 50; 12 runs of 12 had answered a plain 50 before. (The request
      and oplog-entry dumps of the statement-id and `findAndModify` retry
      errors are mongod's since 2026-11-09.)
      Backlog-ID: RM-087
      Verify: none -- the wording is unmeasured with a user, and mongod's writeConcernError on the createIndexes timeout varies between runs (2 of 2 then, 0 of 12 before), so no test can pin one answer

### 7.071 Time-series collections -- 2026-10-11

`tools/probes/time_series.py`, mongod 8.2.11: 191 scenarios on a fresh
database each (what `create` accepts, inserts, reads, where measurements are
placed, the restricted writes, indexes, `collMod`, rename and the rest). The
Rust server differs on 1 (2026-11-11): `collStats`' sizes -- its storage size,
as on every collection (RM-922), and its index sizes, 0 while the indexes are
not built over the buckets (RM-457); a second, `listCollections` order, differs in the runs where
mongod's own order comes out the other way.
Since 2026-11-11 this server keeps a time-series collection as mongod does:
bucket documents in `system.buckets.<name>`, each data field mongod's
compressed column, placed by mongod's bucket catalog
(`crates/secantus-commands/src/bucket_catalog.rs`). What is left:

- **Scope decision — `listCollections` order around time-series buckets.**
  This server puts each bucket namespace after its collection and
  `system.views` last; mongod's order is not stable between two runs of the
  same commands, so there is none to match.

### 7.070 Collation -- 2026-10-10

`tools/probes/collation.py`, mongod 8.2.11: 764 scenarios (reads under 29
collations, 39 malformed specs on every command, the expression and query
operators, and a fresh database per scenario for defaults, indexes, views and
writes). The Rust server differs on 1 (2026-11-09): text indexes, which it does not
build (hashed indexes are built since RM-732). It
compares through the ICU
57.1 mongod links, built from mongo's own copy (`crates/secantus-icu`,
`vendor/icu4c-57.1`), so locales, per-locale defaults, order and sort-key
bytes are ICU's. What is left, there and beside it:

- [ ] **RUST MongoDB server: a query never uses a collated index.** An index
      with a collation now holds collation sort keys (catalog marker
      `collationKeys`), which is what makes its `unique` right, and the
      planner passes it over: a query with a collation scans. Correct, slow
      on a large collection. A hint naming such an index is accepted and
      scans.
      **Decided 2026-10-16 (Joe):** `explain` reports mongod's plan, as it
      does; where the router reads differently, as here, the router is
      brought to the plan. Each such place is a performance bug.
      (This was RM-119, from the removed "Collation server-wide" record.) Any
      command `collation` forces a COLLSCAN plus an in-memory collation-aware
      match / sort: `crates/secantus-storage/src/lib.rs` `find_matching_with`
      sets `force_collscan = coll_opt.is_some()` ("Per-index-collation IXSCAN
      is a later optimisation"), even when an index was built with the same
      collation. Results are correct; the cost is a full scan. The Python
      server already uses a collated index whose collation matches exactly
      (`docs/indexes.md` "Per-index collation"; `numericOrdering` still
      COLLSCANs there). Reproduce: create `{name: 1}` with `collation:
      {locale: "en", strength: 2}`, then `find({name: "x"}).collation({locale:
      "en", strength: 2})` and look at how the storage router reads it.
      Backlog-ID: RM-094
      Verify: none -- explain already reports IXSCAN (derived from mongod's rules); the gap is the router scanning, a cost no reply shows


### 7.069 A WiredTiger panic opening a store, in CI on macOS -- 2026-10-10

- [ ] **OPEN — `wiredtiger_open` panicked once in the `test-durable
      (macos-14, 3.12, 3)` lane: a log write failed with `Bad address`.**
      Run [38040336462](https://github.com/jdrumgoole/SecantusDB/actions/runs/38040336462/job/114179135784),
      on PR #1860, whose whole diff is version strings. The PYTHON server's
      storage, in the fixture of
      `tests/test_sql_ddl_name_resolution.py::TestSequenceAsARelation::test_tracks_the_value_actually_handed_out`
      (2,900 passed, 1 error):

      ```
      __posix_file_write, 629: .../popen-gw1/test_tracks_the_value_actually0/./WiredTigerTmplog.0000000001:
          handle-write: pwrite: failed to write 128 bytes at offset 0: Bad address
      __log_fs_write, 218: ./WiredTigerTmplog.0000000001: fatal log failure: Bad address
      __log_fs_write, 218: the process must exit and restart: WT_PANIC: WiredTiger library panic
      ```

      So `pwrite` returned EFAULT for the first 128 bytes of a brand-new log
      file, while the connection was still opening. Nothing had been written
      to that store yet, so no data was at risk in this instance. EFAULT
      means the kernel could not read the buffer it was handed.

      **Looked at again 2026-10-11. The cause is still not known, and it has
      not been reproduced.** What was established:

      - **WiredTiger did not hand `pwrite` a bad pointer.** The write is the
        log file header, from `__log_file_header` (`src/log/log.c`): it
        takes a scratch buffer, zeroes all 128 bytes, fills in the
        descriptor, checksums the 128 bytes, and passes that same pointer
        and length to `__wt_log_fill`, which calls `pwrite`. A bad pointer
        would have faulted in the `memset` or the checksum, in this
        process, before the system call. So the pages were readable in user
        space and unreadable to the kernel a few instructions later.
      - **Neither log patch is on that path.** `patch_wt_dsync_group.py` and
        `patch_wt_fsync_group.py` change `__log_write_internal` and
        `__wt_log_release`; neither touches the header write or its buffer.
      - **It is rare, and so far macOS only.** Every failed job of the last
        400 `Tests` runs (2026-09-28 to 2026-10-11: 56 runs not green, 42
        failed jobs, 11 of them macOS) was read for `Bad address`,
        `WT_PANIC` and `fatal log failure`. This run is the only hit.
      - **A local stress did not produce it.** 10 processes each opening,
        writing and closing 400 durable stores (4,000 opens, macOS arm64,
        load 18), with a thread per process spawning subprocesses and the
        allocator churned: no failure
        (`wtopen_stress.py`, not kept in the repository).

      What is left is a page that became unreadable between two adjacent
      uses: either the runner could not page it back in, or another thread
      in the same process unmapped it (which would be a heap bug in some
      extension loaded into the test worker, not necessarily WiredTiger).
      Nothing here tells those apart. If it happens again, record whether
      it is again the header write at open, which lane, and what else the
      worker had loaded.
      Backlog-ID: RM-099
      Verify: none -- one-off WT panic in CI on macOS, not reproducible by a test

### 7.068 The `bulkWrite` command and TTL indexes -- 2026-10-10

`tools/probes/bulk_write_command.py` and `tools/probes/ttl_indexes.py`, mongod
8.2.11. The Rust server differs on 2 `bulkWrite` results (both the hint
wording filed under 7.067) and 2 TTL results
(`tasks/rust-mongod-remaining-plan.md`, 2026-10-14). What is left:


### 7.067 Index management -- 2026-10-10

`tools/probes/index_admin.py`, mongod 8.2.11: the Rust server differed on 5
of 90 (2026-10-10): `text` (out of scope) is not built and so cannot be
dropped, `hashed` was not built either (it is, since RM-732), and
`listIndexes` lists by name.

`listIndexes` order is RM-081 (RM-107 was the same item, folded in 2026-10-16).

### 7.066 Views and `$count` -- 2026-10-09

`tools/probes/views.py`, mongod 8.2.11: the Rust server is at 0 of 70
(`tasks/rust-mongod-remaining-plan.md`, 2026-10-14). What is left beside it:

- **Scope decision — `distinct` on a view may answer in any order.**
  mongod 8.2.11 answers it in a hash table's order that changes from call
  to call: 18 calls over six identical databases gave 13 orders
  (2026-10-16). No order is mongod's, so the sorted one this server gives is
  as faithful as any. (This was RM-108, which said the order was stable per
  build; it is not.)
- [ ] **`mongod` 8.2.11 itself crashes on `{collMod: <a view>, cappedSize:
      100}`** (the connection closes and the server is gone). Not ours; the
      Rust server answers 72 `Collection must be capped.` Do not put that
      command in a probe that needs mongod to survive it.
      Backlog-ID: RM-109
      Verify: none -- mongod's own crash, not a Rust server gap

### 7.065 Capped collections -- 2026-10-09


### 7.05 MongoDB-server backlog close-out -- 2026-10-07

**Left open on purpose, each with its reason** (the entry itself has the detail):

- **Unknown-index `hint` plan dump**: reproduced by the Rust server since
  2026-10-20; the Python server still names the hint.
- **`$where` / server-side JavaScript**: a scope decision; it also accounts for
  three of the Go gauge's remaining failures.
- **A `w` tag set with more than one key**: accepted divergence (mongod's
  hash-map order).
- **The multikey `$sort` plan artifact**: accepted -- mongod contradicting its
  own `_id` tie-break.
- **Decimal128 transcendental last digit**: authorised (correctly rounded).
- **Make Rust the recommended default**: decided 2026-10-16 (Joe): Rust first everywhere — README (the PyPI page) and docs lead with the Rust servers, the Python servers move to a marked-deprecated section, and the `secantusdb` alias names `secantusd-mdb`. Removing the Python servers stays a separate decision.
- **PyPI trusted publisher for `secantus-core` / lockstep publishing**: needs
  Joe's PyPI account.
- **CI Python matrix (3.10 only on push)** and **vendored WiredTiger rebuilt per
  CI job**: cost decisions.
- **.NET gauge on this box**: a stale `gpg` lock -- environment, not code.
- **Performance items** (droplet comparison, write amplification,
  cache defaulting, `log_file_max`, the writer-scaling
  chart, `concurrency-refresh` on a quiet box): need droplet runs and
  durability decisions, not code.
- **`test_tmp_retention_guard` timeout**: not reproduced; a watch item.
- **Go smoke tests fetch modules at test time**: needs a vendoring decision.
- **Out of scope**: macOS x86_64 wheels, and the in-process engine-selection
  notes in the porting history.

### 7.03 Rust packages (crates.io) -- open items, 2026-10-01


### 7.01 Rust MongoDB server driver-gauge sweep — 2026-09-30

- [ ] **ENVIRONMENT, not code -- left for Joe. The .NET gauge could not run on this box:** its build step `gpg
  --batch --import` blocks on a stale `~/.gnupg/public-keys.d/pubring.db.lock`
  left by a dead process under an old hostname. An environment problem, not a
  repo one; clear the lock and re-run `invoke validate-dotnet --server rust`.
  (The Ruby gauge hit a similar local problem -- Homebrew's read-only
  `rdoc_plugin.rb` -- and passed with `BUNDLE_PATH` pointed elsewhere.)
  Backlog-ID: RM-115
  Verify: none -- local gpg lock, environment

- [ ] **NOT REPRODUCED -- left open as a watch item. `test_tmp_retention_guard.py::test_default_tmp_retention_policy_is_allowed`
  timed out ONCE (2026-09-30).** It passed in every full-suite run of the
  2026-10-07 batch (14,500+ tests under `-n auto`). Its nested collect-only pytest hit the 300s
  `subprocess.run` timeout in an `-n auto` run of eight files alongside the
  PG-binary tests; it takes ~3s, and passed 3 of 3 alone straight after. A
  300s wall on a 3s job is a hang, not slowness -- the docstring already
  names one such hang (the atexit `pytest-of-<user>` cleanup), which
  `--basetemp` was meant to remove. Not reproduced yet; run the file under
  `-n auto` next to a heavy suite and sample the nested process if it sticks.
  Backlog-ID: RM-116
  Verify: none -- unreproduced test-suite timeout watch item

### 7.00 Rust MongoDB server batch — 2026-09-30, measured against mongod 8.2.11


- **The six message-only bad-hint divergences in
  `tools/probes/arg_types_messages.py`** are gone from the Rust server
  (2026-10-20: it renders mongod's planner diagnostic); the Python server,
  deprecated, still names the hint.

- **Scope decision (Joe, 2026-10-06): keep CORRECT ROUNDING for the Decimal128
  transcendentals.** The last digit of a Decimal128 transcendental (`$ln`,
  `$log10`, `$exp`, `$asinh`, the trig and hyperbolic family) is the correctly
  rounded value, and where mongod's own last digit differs (7 of 6,628 cases in
  `agg_expressions.py`, 1-2 units in the 34th digit; mongod carries Intel RDFP's
  last-digit error) that is an AUTHORISED divergence -- this narrow one only:
  the last digit of a finite decimal transcendental. Do not "fix" it toward
  mongod. Matching mongod exactly would need RDFP linked; that option is
  unchosen.

- **Scope decision: mongod's per-position timelib DIAGNOSTIC for a `$toDate` of
  an unparseable string is not reproduced, on either server.** Measured across
  25 strings, there is no small rule -- `'a1'` errors at position 1 but `'1a'`
  at position 0; `'123'` emits one error PER position; `'junk here'` emits two
  including "Double timezone specification"; and `'2020-01-01X'` PARSES because
  `X` is the military timezone UTC+11. It needs timelib's lexer, its timezone
  abbreviation tables and its per-position error accumulation; inventing a
  position would look authoritative and be wrong. The parse SUCCESS path ships.

- **Scope decision: a mongod BUG, deliberately not reproduced.**
  `{$round: [-2147483648, -1]}` answers **positive** `2147483646` on mongod --
  an exact int32 wrap of the correct `-2147483650`. mongod handles the same
  overflow three ways (widened for a positive int32, wrapped for a negative
  one, detected at int64 width with `51080`); `$trunc` on the same input is
  correct. Both our servers answer `-2147483650`.

- **Scope decision: the upsert seeded field ORDER is mongod's HASH-TABLE order
  and is deliberately NOT reproduced.** Twelve key sets measured: `{a, b}` ->
  `b, a`; `{aa, ab}` -> `aa, ab`; `{z, a}` -> `a, z`; `{one, two, three}` ->
  `three, one, two`; `{b, a, d, c}` -> `c, a, b, d`. It ignores the query's own
  order and is neither sorted nor reversed, so it is an implementation detail,
  not a contract. Both servers keep the sorted order and the tests compare
  field/value pairs. Reproducing it would mean reimplementing mongod's string
  hash and table growth.

### 7.0 Cache-pressure rollback — CI exercises it now

`WT_ROLLBACK` is two conditions wearing one code: a write-write conflict
(retryable → `WriteConflict`) and WiredTiger abandoning a transaction whose own
dirty content it cannot evict (NOT retryable → `TransactionTooLargeForCache`).
`Session::rollback_reason()` separates them at all three sites that mint the
error (#981), and the condition can surface at EITHER level (outer `Err` from
the post-statement guard, or the INNER one from an engine-side rollback);
`txn_budget.rs` accepts both.

The branch is exercised, but not deterministically: it fires on a loaded CI
runner and could not be reproduced on a fast machine. A `StorageOptions`
override for the dirty budget would let a test force the engine to lose the
race on demand, which is worth having if this area changes again.

### 7.1 Rust server performance and security review (2026-06-16)

**Deferred / not yet ported:**
- [~] **R7 tail — Windows lane added; PGO on MSVC still open**
  The `x86_64-pc-windows-msvc` lane in the `secantusdb-v*` release-binaries
  matrix builds `no_pgo`. PGO on MSVC needs an instrumented MSVC build plus an
  `llvm-profdata` merge. Two Windows-specific details worth remembering:
    * `+crt-static` — WT's `wiredtiger.lib` uses the static CRT while Rust's
      MSVC target defaults to the dynamic one. That mismatch is what
      `LNK4098: defaultlib 'LIBCMT' conflicts` was reporting, and it means two C
      runtimes with two heaps in one process — a real corruption risk for a
      database, not a cosmetic warning.
    * The binary smoke test can't use SIGTERM on Windows (`send_signal` maps it
      to `TerminateProcess`: immediate kill, exit 1, no handler). It sends
      `CTRL_BREAK_EVENT` to a `CREATE_NEW_PROCESS_GROUP` child instead, which
      the `ctrlc` crate's console handler turns into the same graceful path
      SIGTERM takes on Unix.
- [ ] **Go gauge: CI runs ~1/5 of the local set** — CI weekly artifacts have
  always reported ~450 tests (e.g. 401/453 on 2026-06-08, 447/900 on
  2026-06-12) while local `invoke validate-go` runs ~4700 (the numbers the
  pre-2026-06-12 committed report carried). Suspects: the 30-minute
  `go test -timeout`, cold caches on runners (GitHub cache service 400s), or
  package discovery under `./internal/integration/...` differing on CI.
  Diagnose before trusting week-over-week go comparisons.
  Backlog-ID: RM-118
  Verify: none -- Go gauge CI test-count discrepancy

### 7.4 Verified rust-only gauge tail (2026-06-25)

Rust-only driver-gauge failures that are deliberately not chased:

- **Out of scope (session plumbing, do not chase):** ruby "behaves like a failed
  operation using a session raises an error" (×3, `Collection#create` / `#indexes` /
  `Index::View#create_one`) and php-lib `WatchFunctionalTest::testSessionFreed` (×1,
  `resumeCallable` unset on invalidate via reflection). Same class as the deferred
  change-stream session items — driver-internal session lifecycle, not a wire divergence.
- **go `TestChangeStream_ReplicaSet/try_next/one getMore sent` (3 entries, 1 test) — NOT a server bug; §5 harness race (verdict 2026-06-26).**
  Accepted, same as the Python-server verdict in §5. The Rust change-stream
  behaviour was verified correct directly (a pymongo repro against the standalone
  binary: correct start position, no scope leak; the go test run in isolation
  passes 10/10). The full-suite failure is the shared-daemon gauge's lack of
  per-test namespace isolation: other `t.Parallel()` tests write the shared
  `TestDB` namespace during the `try_next` await window, and that genuinely
  same-namespace write correctly wakes the stream. Runner-side isolation was tried
  twice (2026-06-26) and still flaked, so it is not suppressible at the runner.

### 7.5 Remaining Rust-server feature gaps (defer audit, 2026-06-26)

- **Scope decision — `$densify` with explicit bounds fills each
  partition's tail in first-seen order.** mongod 8.2.11 fills the tails at
  the end in its hash table's order, which varied between runs (2026-10-16),
  so there is no order to match; everything before the tails follows
  mongod's `$_internalDensify` (RM-157).
- **Scope decision — the `$bitAnd` / `$bitOr` / `$bitXor` `$group`
  accumulators** are refused, as mongod 8.2.11 refuses them (`15952 unknown
  group operator`, measured 2026-10-16). (`$toHashedIndexKey`, the rest of
  what was RM-124, now hashes as mongod does.)
- **Out of scope — `$group` accumulator error RE-CODING is not reproduced.**
  mongod substitutes its own code for an error raised inside a `$group`
  accumulator (`4848401` for a division by zero, `7157706` for `$ln`), where
  `$match` / `$sort` keep the original 2 / 28766. There is no rule derivable
  short of probing every accumulator. The other 11 of 12 aggregation
  runtime-error wrapper shapes match mongod 8.2.11.
- **Scope decision — `$meta` inside an AGGREGATION stage follows where
  mongod's query layer hands the document over, not an operator table.**
  Since 2026-10-16 `recordId` and `indexKey` are given there
  (`secantus-commands/src/agg_meta.rs`, measured 8.2.11): the record id
  only in a `$project` the query layer takes, the index key through the
  stages that keep a document's metadata; since 2026-10-17 also `sortKey`
  and the `$geoNear` distance and point, from the stage that sets them
  (`agg_meta::rewrite_sort_metadata`). (Find-projection `$meta` is done.)
- **Decided 2026-10-16 (Joe) — record ids are numbered per collection
  from 1**, as on mongod, so `$meta: "recordId"` and `showRecordId` give
  mongod's numbers. This replaced the earlier deliberate divergence (one
  store-wide counter). The counter is rebuilt from the collection's
  largest record id, not stored: mongod does the same.

### 7.7 Rust storage: no close-time checkpoint / no `durable` mode

- **Intentional WT-config divergences from the Python server** (perf tunings,
  not risks): `file_max` 10MB vs 128MB (#575), Rust-only `eviction` threads
  (#575), Rust-only `block_compressor=zlib` (#578).

### 7.8 RecordId keying (step 1): pre-PR sharded stores are refused at open (no migration)

- **Decision — no in-place migration.** A store whose doc shards are in the
  pre-RecordId `SSu` format is refused at open
  (`reject_pre_recordid_doc_format`; test
  `open_rejects_pre_recordid_doc_shard`), because the Rust servers are pre-1.0
  beta with no upgrading users. If RecordId ever ships to users who must
  upgrade in place, THEN add a shard-generation migration (read each old `SSu`
  shard, mint RecordIds, write framed `SSq` rows into a fresh shard-table
  generation + the `_id` index, swap).

## The tail is CPU-bound, and 65% of the CPU is zlib (2026-08-22)

lz4 is the default block compressor for the document and oplog tables, and
the daemon takes `--block-compressor lz4|zlib|none` / `[storage]
block_compressor`. zlib must stay linked: `block_compressor` is recorded per
table at create time, so older stores have zlib tables
(`zlib_must_remain_available_for_legacy_tables`).

- [ ] **Per-table block-compressor default.** The documents and oplog tables
  have different read/write mixes, but the 2026-08-22 sweep measured them
  together and one setting applies to both. Measure them separately (the
  `SECANTUS_DATA_TABLE_EXTRA` / `SECANTUS_OPLOG_TABLE_EXTRA` hooks make each
  sweepable) and decide whether each wants its own default.
  Backlog-ID: RM-129
  Verify: none -- compressor performance measurement

## WiredTiger write volume against mongod: no like-for-like measurement yet (2026-08-21)

A comparison of WiredTiger's `bytes dirty in the cache cumulative` counter
between SecantusDB and mongod (enable with
`statistics=(fast),statistics_log=(wait=1,json=true)` via
`SECANTUS_WT_CONFIG_EXTRA` here, `--wiredTigerEngineConfigString` on mongod)
was void: that counter does not cover every table's writes (the documents
table wrote ~1x logical data while its cumulative-dirty counter read ~zero),
so it measured counter coverage rather than work. What survives:
`cache: bytes written from cache` shows the oplog and the documents table each
writing ~1x logical, ~2x total, agreeing with the WAL measurement. The
mechanism behind mongod's better tail at the same cache size is still
unexplained.

- [ ] **Re-do the comparison with a counter that covers both engines.**
  `cache: bytes written from cache` per table is symmetric and trustworthy on
  the SecantusDB side; the same counter on mongod's collection and oplog tables
  would give a like-for-like write-volume comparison. That is the measurement
  the 42x claim should have been built on.
  (This was RM-134.) Also measure write amplification: bytes on disk per
  insert, SecantusDB versus mongod at a fixed document size. The leading
  hypothesis, and untested.
  Backlog-ID: RM-130
  Verify: none -- write-volume measurement campaign

## The WAL is uncompressed: 2x logical data, and 22% of the tail (2026-08-21)

The Rust server's WiredTiger connection config sets
`log=(enabled=true,file_max=...,prealloc=false)` and names no compressor, so
the WAL is uncompressed (byte-identical WAL volume for random and repeated
payloads, 2.04x logical data), while mongod defaults to
`--wiredTigerJournalCompressor snappy`. Measured with `do-client --payload
random`, 8 writers, 1G cache, 8 KiB docs, medians of two passes:

| WAL | ops/s | p50 ms | p99.9 ms |
| --- | ---: | ---: | ---: |
| uncompressed (today) | 36,285 | 0.19 | 8.45 |
| `compressor=zlib` | 34,365 | 0.20 | **6.62** |

**-22% p99.9 for -5% throughput**, (it composed with `--oplog-async` then; that option is gone)
since they attacked different parts of the write path. Those numbers were taken under
the zlib block compressor; re-measure under the current lz4 default.

- [ ] **Configure a WAL compressor.** `zlib` is already linked into the
  vendored WiredTiger (`HAVE_BUILTIN_EXTENSION_ZLIB`) and is what the data
  tables use, so this is a connection-string change, not a build change.
  mongod uses snappy; zlib measured well here.
  **Decided (Joe, 2026-11-16): benchmark first -- write latency and throughput with the log uncompressed, zlib, and snappy (mongod's choice; add it to the WiredTiger build if needed) -- then choose on the numbers.**
  Backlog-ID: RM-131
  Verify: none -- WAL compressor config/perf decision

## The 2GB WAL default costs 19x the disk — for up to 19% of throughput (2026-08-21, corrected 08-22)

`log_file_max` is 128MB by default since 2026-10-13 (it was 2GB); the
re-measurement on Linux (`bench/results/mdb-droplet/2026-10-13-log-file-max/`)
found no throughput difference between 2GB / 512MB / 128MB / 32MB.

- [ ] **64 writers got less than 16 from `secantusd-mdb`** in that run
  (about 16,100 operations a second against 22,400, half inserts and half
  updates of 1 KiB documents), with the clients' CPUs under 5% busy. Not
  looked into.
  Backlog-ID: RM-132
  Verify: none -- writer-scaling throughput on droplets
- [ ] Re-check whether the full-document oplog entry can be trimmed, now that
  the WAL cost of it is visible (2x logical data).
  Backlog-ID: RM-133
  Verify: none -- oplog entry size design re-check

**Methodology note**: a bytes-on-disk measurement is only meaningful with
`--payload random`. `do-client`'s default payload is a repeated character,
which both engines compress to nearly nothing — a bytes-on-disk comparison on
it measures the compressor, not the engine.

## p99.9 write-tail: WiredTiger cache pressure, unthrottled (2026-08-21)

Investigated with `do-client --slow-ms`, which records every operation over a
threshold with its timestamp. Reproduces locally (macOS over loopback), so
every experiment is a free local run. There is no read tail; the write tail is
concurrency-driven (it jumps 7x between 2 and 4 writers while the median barely
moves, and large stalls hit all workers within the same few milliseconds), and
it is governed by cache headroom versus the rate dirty data fills the cache
(cache sweep: p99.9 9.28ms at 512M → 1.29ms at 8G with flat throughput; 256B
docs instead of 8 KiB: -96%). The 2026-08-22 profiling then found 65% of
server CPU in zlib `deflate`; the lz4 default (shipped) is what moved the
published tail.

### Ruled out by experiment

Each a 45-60s local run against an 8.26ms baseline (zlib era):

| suspect | test | p99.9 |
| --- | --- | --- |
| Checkpoints | `--checkpoint-seconds 3600` | no change |
| WT log preallocation | `log=(...,prealloc=true)` | no change |
| WT log file size | `file_max=1GB` vs 128MB | no change |
| **WT logging entirely** | `--data-nonlogged --oplog-nonlogged` | **no change** |
| Eviction thread count | 4 → 8 threads | +2% (none) |
| Eviction dirty thresholds | `dirty_target=5,trigger=10` | **+19% (worse)** |
| Eviction dirty thresholds | `dirty_target=1,trigger=5` | **+16% (worse)**, -19% throughput |
| Eviction updates thresholds | `updates_target=2,trigger=5` | **+16% (worse)** |
| Oplog pruning | effectively disabled | unchanged, but worst stall 126ms → 26ms |

### Admission control: prototyped, measured, and NOT the answer

`--write-tickets N` (`secantus-storage/src/admission.rs`, default 0 = off)
bounded how many writes were inside the storage engine at once. Measured: -22%
throughput to buy -12% p99.9. It relocates the queue rather than removing it.
Since 2026-11-09 it is gone: mongod's execution admission control replaced it
(RM-355, Joe's decision of 2026-11-08), with read and write pools that
throughput probing sizes by default, and `--write-tickets N` now fixes the
write pool (`storageEngineConcurrentWriteTransactions=N`). The measurement
above was of a fixed limit; the tail under probing is not yet measured.

### Where to go next

- [ ] **Cache defaulting** — the daemon caps at 4G; the sweep shows the tail is
  governed by cache headroom versus write rate, so the default deserves
  revisiting (and documenting) rather than being a fixed number.
  **Decided (Joe, 2026-11-16): adopt mongod's rule -- the larger of 50% of (RAM - 1 GB) and 256 MB -- and document it.**
  Backlog-ID: RM-136
  Verify: none -- cache-size default decision

Reproduce any of this with `do-client --slow-ms 5` (see `bench/DO_CLUSTER.md`
"Diagnosing a tail"). Relates to `tasks/wt-concurrency-plan.md`.

## Concurrent-writer contention (found by bench.concurrency, 2026-07-16)

- **Residual (Rust DDL statement transactions):** a DDL issued *inside* a user
  (multi-document) transaction bumps the DDL generation at statement end, not
  at the user-txn commit where its rows become visible — irrelevant today
  because the command layer never routes drop/rename through a user
  transaction (mongod prohibits them in transactions too).

## CI build cost

- [ ] **Vendored WiredTiger rebuild in CI and local builds — what remains.**
  The build-dir cache (`test.yml` "Restore the WiredTiger build", keyed on
  runner OS + image version + WT rev + config + interpreter, no
  `restore-keys`) and the `SKBUILD_CMAKE_DEFINE=Python3_EXECUTABLE=$(uv python
  find <ver>)` pin are live. Still open: Windows is unstabilised (venv pythons
  are copies, so the `REALPATH` stamp fix is a no-op), and the workflow's
  critical path is `storage-engine (windows-latest)`, which is excluded from
  the WT cache because `uv build --wheel` leaves no reusable build dir on
  Windows. LOCAL builds do not get the interpreter pin (it lives in the
  workflow), so a developer on a non-pinned Python pays the full ~38s WT
  rebuild per `uv sync`; the workaround is to export the same variable.
  Backlog-ID: RM-137
  Verify: none -- CI/local WiredTiger build cost

## Warning-class RUSTSEC advisories (surfaced by cargo-audit, not gated) (2026-07-20)

The `cargo-audit` CI gate (`.github/workflows/cargo-audit.yml`) fails only on
*vulnerability*-class advisories. These warning-class ones (unmaintained /
unsound) are printed in the gate log every run but do not block. None is a
reachable exploit; clear them opportunistically when the owning dep is next
touched:

- **RUSTSEC-2025-0134** — `rustls-pemfile` 2.2.0 unmaintained. Its API folded
  into `rustls-pki-types`. Still a direct dependency of `secantus-server`
  (`src/lib.rs`'s cert / key loading and `tests/tls.rs`). The PostgreSQL
  crates no longer use it (`secantus-pgwire`'s examples moved to
  `rustls_pki_types::pem::PemObject`, 2026-10-19).
- **RUSTSEC-2026-0196 / -0197** — `cgmath` 0.18.0 unmaintained + `swap_columns`
  UB. Pulled in transitively via the geo/spatial stack (`s2`). No fixed release;
  revisit if the geo dependency is ever swapped.

## Weekly validate.yml failures (2026-08-03 triage)


## The backlog verifier's pytest stalled once in CI (2026-10-21)

- [ ] **A local RM gate's `storage-engine` step failed once on
  `OSError: [Errno 55] No buffer space available` (2026-11-26).**
  `tests/test_getmore_batching.py::test_default_getmore_respects_16mb_byte_budget[rust]`
  failed in the client's `sendall` while it was inserting forty 1 MB
  documents, during the RM-701 subagent's first `gate_rm.py` run on this
  Mac (M2 Pro, 12 cores). Other gates and batch lanes were loading the
  machine at the time, with load averages from 11 to 24 that afternoon.
  It passed 3 of 3 on its own, and the step passed on the full re-run.
  ENOBUFS from a blocking `sendall` on macOS means the kernel's network
  buffer pool was exhausted, rather than the peer being slow to read. Find
  what held the buffers: count the sockets the gate's servers and the
  probe mongods left open (`netstat -m`, `lsof -i -P` during a gate),
  since stopped gates leaked mongods until RM-804 (2026-11-29). Fix a leak, or
  show that the test's own 40 MB send is what needs it, before calling it
  environmental.
  **Not reproduced (2026-11-30, at 3840a1cf), cause still unknown.** Beside
  the other lane's pytest run, sampling `netstat -m` and the TCP queues
  about every 0.1 s: the test alone 10 of 10, the step's 39 files under
  `-n 4` (1295 passed), and four copies at once, 32 of 32. "Requests for
  memory denied" stayed at 8269 in every sample. It counts since boot (42
  days), so it neither dates nor attributes the original failure. The pool
  peaked at 27 MB in the first two runs and 40 MB with four copies; sampled
  send + receive queues peaked at 1.4 MB and 10.0 MB, so one test's
  40 MB was not seen queued at once. Nothing open after the runs held
  buffers: the two mongods left from 2026-11-28 (before RM-804, after the
  failure) each had only a listening socket. These runs do not rule out
  the original leak or load: the load average stayed at 6.6 or below,
  against 11 to 24 then, and sockets leaked that day are gone. Next: take
  the denied count before and after a run at that load, with `netstat -m`
  and `lsof -nP -iTCP` as soon as it rises.
  Verify: none -- seen once under load; reproduce by running the gate's storage-engine step beside another gate while sampling `netstat -m`
  Backlog-ID: RM-815

## The macOS `test` lane wedges for its whole 30-minute cap, rarely (2026-09-18)

`test (macos-14, 3.12, 4)` on PR #1468 ran 35 minutes and was killed by the
job's `timeout-minutes` cap, having normally taken **3-5 minutes** on the six
preceding `main` runs. A re-run of that job on the **identical commit** passed
in 4 minutes, and `test-durable (macos-14, 3.12, 4)` -- the same shard, same
OS, same test selection -- passed first time on the same commit. So it is not
caused by the code under test; it is an intermittent wedge in that lane.

Nothing was diagnosable after the fact: GitHub keeps **no log for a cancelled
job** (`/logs` answers `BlobNotFound`), and the job's own "Upload faulthandler
crash dumps" step never runs because the cap kills the job before it. That is
the actual gap -- the wedge is invisible by construction, so the next
occurrence will be just as opaque.

The shape matches the one `test.yml` already names as the reason for the cap: a
daemon or thread not reaped (historically a rust-server `stop()` or a
change-stream tail), which `tests/conftest.py`'s faulthandler watchdog exists to
dump. Worth checking whether that watchdog's timeout actually fires INSIDE the
30-minute job cap on macOS; if it fires later than the cap, it can never
produce the dump it exists for.

## The storage model is not mongod's (tasks/mongod-storage-model-plan.md, 2026-11-19)

- [ ] **`explain` of a `$near` absorbs predicates its search does not
      apply.** Found closing RM-857 (2026-12-01, mongod 8.2.11; the rows a
      find returns, and their order, are mongod's). `geo_near_access` in
      `explain/plan.rs` absorbs a predicate `leaf_bounds` decides, but the
      search's bounds come from `trailing_intervals` in `explain/geo.rs`,
      which declines some of them (`$eq` beside `$gt`, `$ne`, `$not`, two
      clauses of an `$and`, an equality to a document, a regex); the search
      is then not replayed, its rings are not listed and the predicate is
      dropped, so `nReturned` is every document (60 for 30). Also:
      `{$mod: [2, 0]}` is bounded but not filtered, so reports 60 for 30; a
      multikey `{$gte: 2, $lte: 2}` reports 60 for 45; an equality to an
      array and `$type` list no rings; and an `$or` on `z` over `{t: 1,
      pts: "2dsphere", z: -1}` bounds `z` to `["[2, 2]", "[1, 1]"]` on
      mongod, `[MaxKey, MinKey]` here. The search should take the bounds
      the planner built.
      Verify: tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_nears_explain_applies_every_predicate_it_absorbs
      Backlog-ID: RM-1056
- [ ] **A `2dsphere` `$near`'s rings examine a key or so more or fewer
      than mongod's.** Found closing RM-857 (2026-12-01, mongod 8.2.11).
      For `{pts: {$near: ...}, t: 2}` over `{t: 1, pts: "2dsphere"}` the
      rings examine 20, 23, 5, 2, 0 keys on mongod and 21, 23, 5, 2, 1
      here (the first ring also seeks 9 times there, 10 here). The last
      ring has one interval; its seek finds no key to examine on mongod. A
      descending `t` differs more (`{$gt: 1}`: 114 keys, 108 here): the
      scan's keys ignore the field's direction (`geoorder/scan.rs`).
      Verify: tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_near_after_an_equality_examines_mongods_keys
      Backlog-ID: RM-1057
- [ ] **A near query on a bare GeoJSON point has no `queryShapeHash`.**
      Found closing RM-847 (2026-12-01, mongod 8.2.11). mongod's explain
      hashes `{p: {$near: {type: "Point", coordinates: [5, 5]}}}` (one hash
      whichever of `type` and `coordinates` is first; `crs`, an extra
      member and a missing `type` each change it); `secantusd-mdb` gives
      none (`near` in `query_shape.rs`). Two shapes were tried and hash
      wrongly: the `$geometry` representative with `type` first, and with
      `coordinates` first. Every `$geoNear` operator, `$uniqueDocs`, a
      legacy point's third number and a `$geometry` with no `type` have
      none either.
      Verify: tests/backlog/test_rm_geo_wildcard_plans.py::test_a_bare_geojson_near_has_mongods_query_shape_hash
      Backlog-ID: RM-1035
- [ ] **A malformed near query is refused for the wrong reason in a
      `$match`, and with its distance first.** Found closing RM-847
      (2026-12-01, mongod 8.2.11). In an aggregation's `$match` mongod
      refuses a near operator (5626500) before reading its operand, so
      `{$near: {type: "Point"}}` is 5626500; `secantusd-mdb` reads the
      operand first and answers 2. In a find, `{$maxDistance: 1, $near:
      <point>}` is 2, "unknown operator: $maxDistance", where
      `secantusd-mdb` says "near must be first in: ...".
      Verify: tests/backlog/test_rm_geo_wildcard_plans.py::test_a_malformed_near_is_refused_in_mongods_order
      Backlog-ID: RM-1036

## Found making mongod open our stores (storage-model phase 7, 2026-11-21)

Each was measured by starting mongod 8.2.11 on a store `secantusd-mdb`
wrote and stopped (the forward direction of RM-723).


## Found working RM-734 (index spec fidelity, 2026-11-24)

- [ ] **A clustered index spec on a clustered collection is refused as
      unknown.** Found closing RM-795 (2026-11-29, mongod 8.2.11). On a
      collection created with `clusteredIndex: {key: {_id: 1}, unique:
      true}`, mongod answers `createIndexes` with `{key: {_id: 1}, name:
      <any>, clustered: true, unique: true}` as a no-op (`numIndexesBefore:
      0, numIndexesAfter: 0, note: "all indexes already exist"`), with `v: 1`
      as 6100908 ("Cannot create an index with the same key pattern as the
      collection's clusteredIndex but a different 'v' field"), and with
      `key: {a: 1}, name: "_id_"` as 2 (the reserved name). `secantusd-mdb`
      answers 197 ("not valid for an index specification") on a clustered
      collection; elsewhere it reads the spec as mongod does. The branch is
      `clustered_build_problem` in `crates/secantus-commands/src/admin.rs`.
      Verify: tests/backlog/test_rm_index_spec_fidelity.py::test_a_matching_clustered_spec_on_a_clustered_collection_is_a_no_op
      Backlog-ID: RM-858

- [ ] **Decision needed: a collection's `configString` cannot set
      `value_format`.** The rest of the string is applied as mongod 8.2.11
      applies it (RM-802's first slice, 2026-11-29): the defaults, the
      string, then `exclusive=true,key_format=q,
      app_metadata=(formatVersion=1)` and the logging mode (with
      `value_format=u` after `key_format` when the string names
      `value_format`). mongod leaves
      `value_format` to the string, so `value_format=S` makes a string-valued
      table; mongod then stores a BSON document there as a C string and
      reads `{a: 1}` back as `{}` (measured 2026-11-29). `secantusd-mdb`
      writes raw items, and a `value_format=S` table made it drop the
      inserting connection, so `value_format=u` follows such a string. Joe's
      call: copy mongod's mechanism (the table made as asked, documents
      written as WiredTiger strings, losing what follows a NUL), or refuse
      the option by name, or keep the table `u` as now.
      Verify: tests/backlog/test_rm_collection_config_string.py::test_a_collection_config_string_sets_its_value_format
      Backlog-ID: RM-802

## Found working RM-746 (storage-model phase 7b, 2026-11-22)

Each was measured by running the same writes on mongod 8.2.11 and on
`secantusd-mdb`, one-member sets, and reading what each logged.


## Found while working the storage model (2026-11-19)

- [ ] **RUST MongoDB server: `serverStatus` has no
      `metrics.queryExecutor`.** mongod 8.2.11 counts the work every read
      and write does there: `scanned` (index keys examined), `scannedObjects`
      (documents examined), `collectionScans` `{nonTailable, total}`, and
      `profiler.collectionScans` `{nonTailable, tailable, total}`. A `find`
      of `{a: {$gt: 10}}` over 50 documents without an index moves it by 0
      keys, 50 documents and one collection scan; a contested `find` with a
      limit of 101 over `{a: {$gte: 0}, b: {$gte: 0}}` (indexes on `a` and
      `b`) by 101 and 101, at 10,000 documents and at 100,000. This server's
      `metrics` has no `queryExecutor` key. Found 2026-11-28.
      Verify: tests/backlog/test_rm_found_2026_11_28_query_executor.py::test_a_find_moves_the_query_executor_counters_as_mongod
      Backlog-ID: RM-846

- [ ] **A single-document `update` or `delete` that matches nothing tests its
      filter a second time.** A filter that draws `$rand` answers differently
      each time it runs, so the share of statements that match counts the
      runs. Over 1,500 statements `{$and: [{k: i}, {$expr: {$lt: [{$rand: {}},
      0.5]}}]}` (an unindexed `k`), mongod 8.2.11 matched 720 of `update`
      and 715 of `delete` with `limit: 1`, half, as it tests each document
      once; this server matched 1,133 and 1,125, three quarters: a statement
      the first test turns away is tried again. `multi: true`, `limit: 0`
      and `findAndModify` match half on both. A write that matches nothing
      reads the collection twice. Found 2026-11-28 converting RM-391's test
      to a count (RM-814).
      Verify: tests/backlog/test_rm_found_2026_11_28_single_write_retest.py::test_a_single_update_or_delete_tests_a_miss_once
      Backlog-ID: RM-855

- [ ] **A write to a collection waits for a running write's whole statement.**
      mongod 8.2.11 lets a second writer update a document while a
      `deleteMany` is still testing it: a `deleteMany` of one slow document
      (about 2 s to test) with an `update` of that document sent 0.7 s in
      returns the update at 0.71 s (`nModified` 1), tests the document again
      after its yield, finds it changed and deletes nothing (`n` 0, on macOS
      arm64 and on `mongo:8.2.11` Linux alike). This server answers the
      update at 4.14 s, after the delete, with `nModified` 0, and the delete
      deletes the document (`n` 1): each statement of a write holds the
      collection's `coll_lock` throughout (`secantus-storage`'s
      `delete_matching_single_txn` and the chunked paths). The update is a
      different statement; only a writer to the same document should wait,
      by write conflict. Found 2026-11-28 (RM-803); the regression test of
      RM-501 compares `serverStatus.batchedDeletes` instead, for want of it.
      Verify: tests/backlog/test_rm_843_concurrent_write.py::test_an_update_does_not_wait_for_a_running_delete_many
      Backlog-ID: RM-843

- [ ] **A partial index of a time-series collection is accepted whatever its
      filter, where mongod refuses one it cannot translate to the buckets
      (2026-11-28).** mongod 8.2.11 refuses `partialFilterExpression` of
      `$type` (by name or number), `$exists: false`, `$ne`, `$regex` and
      `$eq: null` on a time-series collection with code 5916301 ("Error
      translating non-metadata time-series predicate to operate on buckets:
      can't handle this predicate: { v: { $type: [ "number" ] } }", the
      `$eq: null` one "can't handle comparison to null"); `$in` and `$or` of
      comparisons are accepted. This server accepts `$type` and `$eq: null`
      and answers code 67 to `$exists: false`, `$ne` and `$regex`. Found
      probing RM-701.
      Verify: tests/backlog/test_rm_701_time_series_remainder.py::test_a_time_series_partial_index_must_translate_to_the_buckets
      Backlog-ID: RM-854

- [ ] **A change stream shows a time-series collection's buckets, and
      describes its `create` by the wrong options.** With
      `showExpandedEvents`, creating `ts`, inserting a measurement and
      dropping it shows on mongod 8.2.11 one `create` of `ts` described by
      its view document (`viewOn: "system.buckets.ts"`, the
      `$_internalUnpackBucket` pipeline; `nsType: "timeseries"`) and one
      `drop` of `ts`. This server, logging mongod's entries since RM-740,
      shows the right `modify` and `drop` of `ts` from its `system.views`
      writes, but also every event of `system.buckets.ts` (its `create`,
      `createIndexes`, inserts, each `collMod` as a `modify`, its `drop`),
      and tags the `create` of `ts` `nsType: "view"` (measured 2026-11-30).
      Without `showExpandedEvents` mongod shows nothing for this DDL, and
      this server a `drop` of `system.buckets.ts`.
      The projector must hide the buckets' events and tag a view document
      on `system.buckets.*` as `timeseries`.
      Verify: tests/backlog/test_rm_740_timeseries_ddl_log.py::test_a_time_series_collections_ddl_shows_mongods_change_events
      Backlog-ID: RM-891

## Found working RM-740, time-series DDL (2026-11-29)

- [ ] **`collMod` does not check the types of its index's `name` and
      `hidden`.** mongod 8.2.11 refuses a wrong type (14) as it parses the
      command, so before it looks for the collection; this server goes on
      to answer 26 for a missing one. `expireAfterSeconds` is checked
      there since RM-905. `keyPattern`, `unique`, `prepareUnique` and
      `forceNonUnique` were not measured (2026-12-01).
      Verify: tests/backlog/test_rm_found_rm905.py::test_collmod_checks_the_types_of_its_index_fields
      Backlog-ID: RM-997

- [ ] **`collMod` checks some options in another order than mongod.** On a
      time-series collection mongod 8.2.11 looks the index up, and refuses
      its `prepareUnique`, before it refuses `validator` or a bad
      `expireAfterSeconds`; this server does the reverse. On a view it
      refuses `expireAfterSeconds` with "option not supported on a view:
      expireAfterSeconds", where this server says it is only supported on
      clustered collections (both 72; measured 2026-12-01).
      Verify: tests/backlog/test_rm_found_rm905.py::test_collmod_checks_its_options_in_mongods_order
      Backlog-ID: RM-998

- [ ] **A write's pre-images take no locks of their own.** Each pre-image
      mongod 8.2.11 stores takes the global, replication state transition,
      database and collection locks once more, which a profile entry's
      `locks` counts: a deleteMany or updateMany of 5 documents from a
      collection that records pre-images takes each in `w` 6 times. This
      server takes each once, pre-images or not. A delete of one takes 3,
      3, 2 and 3 there, 2 each without pre-images. The same with mongod's
      time-based yields off. Found working RM-914 (2026-12-01).
      Verify: tests/backlog/test_rm_found_rm914.py::test_each_pre_image_takes_its_locks
      Backlog-ID: RM-976

- [ ] **A profiled write counts a global `r` lock mongod does not take.**
      The profile entry of a deleteMany, a delete of one or an updateMany
      counts `Global: {r: 1}` beside its `w`; mongod 8.2.11's counts no
      `r`. A findAndModify counts 2 against mongod's 1. Measured with
      profiling level 2, pre-images on and off, mongod's time-based yields
      on and off. Found working RM-914 (2026-12-01).
      Verify: tests/backlog/test_rm_found_rm914.py::test_a_profiled_write_takes_no_global_is
      Backlog-ID: RM-977

## Found working RM-732, hashed indexes (2026-11-23)

Each was measured against mongod 8.2.11 beside a hashed-index probe
(`tests/backlog/test_rm_found_rm732.py`).

- [ ] **A sort with a limit leaves documents that compare equal in
      arrival order, where mongod's top-k sorter's heap reorders them.**
      Over the hinted hashed-index sort of RM-770 with `limit(10)`, the
      documents reach the SORT in the same order on both servers (the scan
      matches), and mongod 8.2.11 answers the null (24) before the missing
      field (1000) but the NaN Decimal128 (11) before the NaN double (6);
      this server's `TopK` (`secantus-core/src/sorter.rs`) breaks ties by
      arrival and answers 6, 11. The faithful fix models `TopKSorter`'s heap
      (`make_heap` / `pop_heap` / `push_heap` and the final sort) as
      libstdc++ runs them -- Linux mongod is the exemplar, and libc++'s heap
      algorithms differ -- which moves every limited sort's tie order, so
      it is measured across plain indexes and collection scans too.
      Verify: tests/backlog/test_rm_found_rm732.py::test_a_limited_sort_leaves_ties_as_mongods_top_k_heap_does
      Backlog-ID: RM-860



## Found reading this Mac's crash reports (2026-11-29)

- [ ] **A test's `secantusd-mdb` outlives the test process that started it,
      and panics when its store is removed.** This Mac holds 20
      `secantusd-mdb` crash reports from 2026-11-24 to 2026-11-29
      (`~/Library/Logs/DiagnosticReports/secantusd-mdb-*.ips`), all SIGABRT
      through `secantus_wt::handle_error`: WiredTiger panics in
      `__log_server` (6), `__wt_block_checkpoint_resolve` under
      `__wt_meta_track_off` (7), `__wt_log_slot_switch` (2),
      `__wt_block_read_off` (1) and `__wt_reconcile` under a checkpoint's
      `__wt_sync_file` (1), and 3 Rust panics. In 14 of the 20 the
      report's `parentProc` is `launchd` (pid 1): the server had been
      reparented, and it died 20 s to 27 min after it started. The fixtures
      that start one (`tests/backlog/conftest.py::rust_mongo_server`, and
      the others like it) stop it only in a `finally`, which a SIGKILLed or
      abandoned test process never runs, and they put its store under
      pytest's base temp directory, which a later pytest run deletes. So
      the orphan keeps serving a store that is then removed under it, and
      WiredTiger panics on the missing files: RP-1344 reproduces the
      `__log_server` shape by removing a live store's `journal/`, and has
      the same panics from `secantusd-pg`. The fix is the harness's, as
      RM-804's watchdog is for the reference mongods: mongod itself does
      not exit when its parent dies either. No user data is at risk (these
      are test stores), but each panic is a server killed mid-run, and the
      orphans hold ports and stores until they die.
      **In part since 2026-11-29:** `rust_mongo_server`, which `tests/backlog`
      and `tests/mongod_live` take their servers from, starts the RM-804
      watchdog (`test_a_killed_owner_takes_its_rust_server_with_it`). What
      is left: the test files that run `subprocess.Popen` on the binary
      themselves (the gap test lists them; the PG server's files and
      `tests/server_pipes.py` watch theirs through `watch_server` since
      RP-1344). The sweep that removes the store (`_sweep_stale_pytest_tmp`
      reaping a dead run's tree under its orphaned server) is RP-1344's, on
      pg-batch.
      Verify: tests/backlog/test_rm_found_2026_11_29_orphaned_server.py::test_every_test_that_starts_a_rust_server_watches_its_owner
      Backlog-ID: RM-897
- [ ] **A `$sort` behind a `$groupByDistinctScan` counts its groups too
      small.** mongod 8.2.11 adds 245 bytes a group to
      `metrics.query.sort.totalBytesSorted` for `[{$group: {_id: "$_id", k:
      {$first: "$k"}}}, {$sort: {_id: 1}}]`, 213 without the `k`; this
      server 133 and 126, the group's BSON and 96, as if it were a document
      read from the collection. With a 40-byte string `s` as the one
      `$first` it is 309 to 174, and with `k` and `s` 341 to 181. A `$limit`
      makes no difference, but under a small budget the sort also spills
      at other points. Only a `$group` mongod runs as a distinct scan does
      it: one SBE runs agrees (`docstore::sbe_built`, RM-435). `mongod`'s
      storage for these groups has to be modelled. Found 2026-12-01 fixing
      RM-902.
      Verify: tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_sort_of_distinct_scan_groups_counts_mongods_bytes
      Backlog-ID: RM-1002
- [ ] **A `$sort` does not take in a `$limit` after an `$unwind` that keeps
      every document.** mongod 8.2.11 copies a `$limit` ahead of an
      `$unwind` with `preserveNullAndEmptyArrays: true`, and a `$sort`
      before it takes the copy in (`explain`: `[{$sort}, {$unwind},
      {$limit: 50}]` after a `$group` lists the `$sort` with `limit: 50`).
      `limit_for_pushdown` (`secantus-core/src/aggregate.rs`) stops at the
      `$unwind`, so the sort is a whole one: 123,900 bytes sorted to
      mongod's 20,650. The interrupt checks already count the copy
      (`fold_skips_and_limits`). Found 2026-11-30 working RM-360.
      Verify: tests/backlog/test_rm_found_2026_11_30_rm360.py::test_a_sort_takes_a_limit_through_an_unwind_that_keeps_all
      Backlog-ID: RM-903
- [ ] **A clustered read rechecks an `_id` comparison its bounds decided,
      where mongod does not.** mongod 8.2.11 drops the comparison from a
      `CLUSTERED_IXSCAN`'s filter, so NaN is ordered, not incomparable:
      `{_id: {$gt: NaN}}` returns every number above NaN, `{_id: {$gte:
      NaN}}` those and NaN, and `{_id: {$lt: 3}}` a stored NaN too. This
      server plans and explains the same scan (`nReturned` agrees), but the
      read matches the command's whole filter (`stage_of` gives a ranged
      `CollScan` the command's filter, `explain/stream.rs`; reads that do
      not stream use the store's matcher) and leaves those rows out. The
      answer depends on the plan that wins. `find` alone was probed;
      measure `count`, `aggregate` and the writes before changing them, as
      a write's match decides what it deletes. Measured 2026-12-01 over
      string `_id`s with no collation: the string range ends at `{}`
      included, so `{_id: {$gt: "a"}}` takes an `_id` of `{}` too, in
      `count`, `distinct`, `aggregate`, `update` and `delete` alike (mongod
      deletes that document, this server keeps it). `nReturned` differs
      there as well, as this server's range leaves that end out.
      Found fixing RM-822.
      Verify: tests/backlog/test_rm_clustered_explain.py::test_a_read_returns_what_its_id_bounds_decide
      Backlog-ID: RM-948
- [ ] **A comparison of a clustered `_id` to MinKey or MaxKey is bounded by
      the whole table, where mongod bounds it by that one value.** mongod
      8.2.11 explains `$gt` / `$gte` / `$lt` / `$lte` of MinKey as
      `minRecord` and `maxRecord` both MinKey (both MaxKey for MaxKey), so
      over the `_id`s 1..5 `{_id: {$gt: MinKey}}` returns nothing; this
      server returns all five. `RidRange` uses MinKey / MaxKey for an open
      end and does not print it, so a given one is not printed either
      (`$expr` comparisons and `$eq` included); an open end needs a
      representation of its own. Beside it, mongod prints the bracket's
      double for an `$eq` of Decimal128 NaN (`minRecord`) under a
      collation. Found fixing RM-822.
      Verify: tests/backlog/test_rm_clustered_explain.py::test_an_id_against_min_key_or_max_key_is_bounded_by_it
      Backlog-ID: RM-949

## Found working RM-915, collated clustered scans (2026-12-01)

- [ ] **A clustered scan under the collection's own collation is not bounded
      by collation keys.** On a collection created with `{locale: "en",
      strength: 2}`, mongod 8.2.11 explains `{_id: {$gt: "a"}}` with the
      key as `minRecord` (`")\x01\x05"`), a string inside a document
      (`{a: "W\x01\x05"}`) the same. This server prints the string itself
      and replays the scan in binary order, so `nReturned` and
      `totalDocsExamined` are wrong too (1 for 3). `find` returns the
      right strings; mongod's returns an `_id` of `{}` as well (RM-948).
      Verify: tests/backlog/test_rm_found_rm915.py::test_a_matching_collation_bounds_the_scan_by_its_keys
      Backlog-ID: RM-1037

- [ ] **A comparison of a clustered `_id` to a binary, a timestamp or code is
      a `COLLSCAN`.** mongod 8.2.11 bounds each by its type, whatever the
      collation: binary from empty binary to the zero ObjectId, timestamps
      from (0, 0) to (4294967295, 4294967295), code from `Code("")` to
      `Code("", {})`, code with scope from that to MaxKey. `rid_bracket`
      has no bracket for them. The code-with-scope end needs RM-949's open
      end. mongod also returns the next type's first value (RM-948).
      Verify: tests/backlog/test_rm_found_rm915.py::test_a_comparison_of_any_type_bounds_the_scan
      Backlog-ID: RM-1038

- [ ] **A descending sort on a clustered `_id` under another collation.**
      mongod 8.2.11 reads FORWARD and does not sort where the `_id` bounds
      hold no string: over the `_id`s 1..3, `{_id: {$gt: 1}}` sorted
      `{_id: -1}` with `collation: {locale: "en"}` returns `[2, 3]`,
      the wrong order (`limit: 2` takes the wrong end). This server scans
      backward and returns `[3, 2]`. It did before RM-915.
      **Decision needed (2026-12-01):** reproduce mongod's order (faithful;
      one condition on `backward` in `clustered_scan`, for the read and its
      `explain`), or record the sorted answer as a scope decision.
      Verify: tests/backlog/test_rm_found_rm915.py::test_a_collated_descending_sort_reads_as_mongod
      Backlog-ID: RM-1039

- [ ] **A `$natural` hint on a clustered collection adds a SORT for a sort on
      `_id` that the scan returns.** mongod 8.2.11 explains `{_id: {$gt:
      1}}` sorted `{_id: 1}` with `hint: {$natural: 1}` as the
      `CLUSTERED_IXSCAN` alone, with or without a collation; this server puts
      a `SORT` over it (`clustered_scan` reports no sort where a direction
      is given).
      Verify: tests/backlog/test_rm_found_rm915.py::test_a_natural_hint_on_a_bounded_scan_keeps_its_sort
      Backlog-ID: RM-1040

- [ ] **`explain` miscounts a collated comparison to a document holding a
      string.** Under `{locale: "en", strength: 2}`, `{v: {$gte: {a:
      "x"}}}` over `{a: "X"}`, `{a: "x"}` and `{b: 1}` returns 2
      documents here and on mongod 8.2.11, but this server's
      `executionStats.nReturned` is 1. Any collection, clustered or not;
      `Env::evaluate` in `explain/exec.rs` is where explain matches.
      Verify: tests/backlog/test_rm_found_rm915.py::test_explain_collates_a_string_inside_a_document
      Backlog-ID: RM-1041

- [ ] **A collated `find` sort with a limit leaves equal strings in another
      order than mongod.** Under `{locale: "en", strength: 2}`, `"B"`, `"a"`
      and `"b"` inserted in that order, matched by `$in: ["a", "b"]`, sorted
      descending with `limit: 2` are `["b", "B"]` on mongod 8.2.11 (macOS
      arm64 and the `mongo:8.2.11` Linux aarch64 image alike), and
      `["B", "b"]` here, on a clustered collection's `_id` and an ordinary
      field alike. x86_64 was not measured. The cause was not looked into;
      `TopK` in `secantus-core`'s `sorter.rs` is the model of mongod's
      sorter. Not the SBE accumulators' heap ties, which are a scope
      decision.
      Verify: tests/backlog/test_rm_found_rm915.py::test_a_collated_top_k_sort_leaves_ties_as_mongod
      Backlog-ID: RM-1042

## Found working RM-951, `$text` refusals (2026-12-01)

- [ ] **A `$text` is not parsed, and not refused in its place in the
      filter.** mongod 8.2.11 refuses `{$text: {}}` with 4 "Missing expected
      field "$search"" and `{$text: 1}` with 2 "$text expects an object",
      where this server answers 27 (or counts 0). mongod answers 27 as it
      meets the `$text`, so a fault after it in the filter (an unknown
      operator, an undefined variable) is not reached; this server reports
      the fault. Its 27 also comes before "index hint not allowed with
      $natural sort order", which this server reports first, and a `count`
      with a hint of a view, a time-series collection or none is mongod's 2
      "text and hint not allowed in same query" (measured 2026-12-01). It
      needs the filter parsed in order.
      Verify: tests/backlog/test_rm_found_rm951.py::test_a_text_expression_is_parsed_in_its_place
      Backlog-ID: RM-1016

- [ ] **Explain of an update of a time-series collection is not refused.**
      mongod 8.2.11 refuses it as it refuses the update: 72 "Cannot perform a
      non-multi update on a time-series collection", or with `multi` and no
      `metaField` "Cannot perform an update on a time-series collection that
      does not have a metaField". This server explains it, or with a `$text`
      filter answers 2 (measured with a `$text` filter, 2026-12-01; the test
      asks without one).
      Verify: tests/backlog/test_rm_found_rm951.py::test_explain_of_a_time_series_update_is_refused
      Backlog-ID: RM-1017

## Found working RM-950, a tailable find's plan (2026-12-01)

- [ ] **A tailable find ignores `returnKey` and `showRecordId`.** Of a
      capped collection, mongod 8.2.11 answers `{returnKey: true}` with an
      empty document for each match (its plan is a COLLSCAN, which has no
      key) and `{showRecordId: true}` with each document's `$recordId`;
      this server returns the documents alone. Its tailable reply is built
      before either option is read (`find_body`), and the cursor's
      producer (`TailableFindProducer`), which answers each `getMore`, has
      neither (measured 2026-12-01 in the first batch).
      Verify: tests/backlog/test_rm_found_rm950.py::test_a_tailable_find_heeds_return_key_and_show_record_id
      Backlog-ID: RM-1008

- [ ] **A tailable find's profile entry has no `keysExamined` or
      `docsExamined`.** mongod 8.2.11 writes 0 and 5 for one that scans
      five documents; this server leaves both out, as its count of what a
      find examined is skipped for a tailable one (measured 2026-12-01).
      Not established: what each `getMore` should count.
      Verify: tests/backlog/test_rm_found_rm950.py::test_a_tailable_find_is_profiled_with_what_it_examined
      Backlog-ID: RM-1009

## Found working RM-917, the works of a command's stages (2026-12-01)

- [ ] **A `findAndModify` of one `_id` with a projection is explained as an
      express write.** mongod 8.2.11 plans
      `{findAndModify: "c", query: {_id: 5}, update: ..., fields: {x: 1}}`
      as PROJECTION_DEFAULT <- UPDATE <- IDHACK (a DELETE for `remove`),
      with or without a sort; this server explains EXPRESS_UPDATE or
      EXPRESS_DELETE. `plan::write_plan` already does this for a clustered
      collection only (`projects`). The profiler reads the same plan
      (measured 2026-12-01).
      Verify: tests/backlog/test_rm_found_rm917.py::test_an_id_find_and_modify_with_a_projection_is_an_idhack
      Backlog-ID: RM-981

- [ ] **Which index an `$or`'s branch reads differs when the `$or` is
      sorted.** With indexes of `x` and `y`, `{$or: [{x: 1}, {x: 8, y: 1}]}`
      sorted by `{y: -1}` with a limit of 1 reads `y_1` for the second
      branch on mongod 8.2.11 (IXSCANs of 6 and 4 keys) and `x_1` here (4
      and 4); without the sort the two agree. A find, an update and a
      delete alike, so it is the subplanner's choice, not the command's
      (measured 2026-12-01).
      Verify: tests/backlog/test_rm_found_rm917.py::test_a_sorted_ors_branch_reads_mongods_index
      Backlog-ID: RM-982

- [ ] **A plan rejected for a blocking one that returned nothing is shown
      saved.** Over indexes of `x` and `y`, `{x: 99}` (no match) sorted by
      `{y: -1}` picks the SORT, and mongod 8.2.11's `allPlansExecution`
      gives the rejected plan's stages `saveState` 0, where a SORT that
      returned documents in its trial leaves them 1. This server always
      gives 1 (`set_aside`). Finds and writes alike (measured 2026-12-01).
      Not established: mongod's rule, probably the backup plan it keeps
      beside a blocking winner.
      Verify: tests/backlog/test_rm_found_rm917.py::test_a_plan_kept_beside_an_empty_sort_is_not_saved
      Backlog-ID: RM-983

- [ ] **`explain` of a write whose query is a `$near` gives its stage no
      `works`.** An update with `{l: {$near: [0, 0]}}` over a `2d` index
      reports `works` 4 on its UPDATE on mongod 8.2.11, and `saveState` and
      `restoreState` 1 on every stage below; this server reports no work
      counts on the UPDATE and 0 below. `trial::Stage` does not step a
      GEO_NEAR, so `trial::commanded` declines the plan (measured
      2026-12-01).
      Verify: tests/backlog/test_rm_found_rm917.py::test_a_near_update_reports_its_works
      Backlog-ID: RM-984
