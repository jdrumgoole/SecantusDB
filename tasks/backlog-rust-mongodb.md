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

## 3. Deferred work (skipped from a slice, ready to come back)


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


- [ ] **OPEN — a `mongod_live` interrupt-check case fails when none of
      mongod's 30 runs gives our `$group` order.**
      `tests/mongod_live/test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks[aggregate grouping after an $addFields, then a $limit and a $match, batches of 20]`
      measures mongod up to 30 times (`_DRAWS`) until one run's getMore
      interrupt checks equal ours: mongod's classic `$group` hands its groups
      on in a hash-table order that changes from run to run, while ours keeps
      first-seen order, so which getMore each dropped group lands in moves on
      mongod's side only. On 2026-12-02 (rm-batch lane 1 at 6c9641a52, mongod
      8.2.11 arm64, `tests/mongod_live` with `-n 4 --dist loadfile` at load
      4-5) none of the 30 matched: ours 14; 3, 4, 4, 3, 4, 2 against mongod's
      14; 4, 3, 4, 4, 3, 2 / 3, 4, 4, 3, 4, 3, 2 / 3, 4, 3, 4, 4, 3, 2 and
      others. Not reproduced since: the case alone passed 8 of 8, the whole
      file on one worker 2 of 2, and the gate's default `-n 4` split passed.
      So the fast gate's `mongod-live` step and CI can go red on a change that
      did not cause it. To find: how often mongod gives our order (it may
      depend on the process's age or load), then either reproduce mongod's
      group order (the faithful fix) or size the draws from that rate.
      Verify: none -- an intermittent miss in a mongod_live test's sampling of mongod; no deterministic gap test can show it
      Backlog-ID: RM-1081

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
      - where this server's ticket points differ from mongod's. A plan
        executor's yield returns the operation's locks, flow control ticket
        and execution ticket and takes them again, a second admission for
        each, and this server counts its executors' `work()` calls as
        mongod's `ElapsedTracker` does (`internalQueryExecYieldIterations`
        and the period, 2026-12-15, RM-355;
        `tests/mongod_live/test_yield_iterations.py`): a `find`, `update`,
        `delete`, `distinct` or `findAndModify` over a scan, an index scan
        or a sort, and a classic `$match`-only pipeline, yield and admit as
        mongod's do (a 1,000-document `update_many`, `delete_many` or `find`
        at 100 iterations: 10 yields, 12 execution admissions, locks and
        flow control tickets taken 11 times). A pipeline mongod runs in SBE
        pings as its stages do, not its executor
        (`PlanStage::checkForInterruptAndYield` at the top of a `ScanStage`'s,
        an index scan's, a sort's output and a `HashAggStage`'s `getNext`,
        read from mongod r8.2.11's `plan_executor_sbe.cpp` and the stages),
        and this server's `$group` (and `$count`, `$sortByCount`,
        `$bucket`) over a scan, an index scan and its fetches (one
        `limit 1` scan call each), a sort or a `$limit` pings the same
        (`stream::sbe_works`, `aggregate::settle_sbe_yields`;
        `test_a_slot_based_pipeline_pings_from_its_stages`, 1 iteration, where
        `numYields` is the pings). A shape it does not model prints no
        `numYields` on the line or the profile entry, never a wrong one
        (`deadline::yields_unmodelled`): an index scan of several
        intervals, a pushed `$lookup`, stages behind the groups
        when there are 32 or more of them and the iterations are more than one, and every command on a cursor the first batch
        did not drain, whose pings fall in its `getMore`s (a pipeline whose
        stages all ran in SBE has no cursor stage and pings once for each row
        a batch pulls, and the end; one with stages after it loads buffers
        of 32, then twice as many). An `_id` equality pings nothing, as
        mongod's express executor has no yield policy. A plan's yield
        inside a cursor stage's buffer load takes a second admission
        (`count_retake`;
        `test_a_yield_inside_the_cursor_stage_takes_a_second_admission`).
        Closed 2026-12-16 (`tests/mongod_live/test_yield_iterations.py`): the
        plan executor's tracker starts again at the end of each cursor-stage
        buffer load (`releaseAllAcquiredResources` detaches and reattaches the
        executor, and `reattachToOperationContext` calls `resetTimer`, r8.2.11:
        `[{$addFields}]` over 100 documents at 10 iterations is 9 yields, 3 + 6
        + 0), and a `findAndModify` yield returns and takes its plan's locks
        and ticket as an `update`'s does (one admission, not two; the
        retryable write's session rows are put back uncounted). A whole read
        behind a cursor stage that blocks (`[{$addFields}, {$sort}]`,
        `{$group}`, `{$count}`) is read at once here, so from 32 results at
        more than one iteration it prints no `numYields` (mongod 9 where one
        continuous tracker gives 10); its admissions stay one too many then.
        Closed 2026-12-16 (`tests/mongod_live/test_yield_iterations.py`): a
        retryable `findAndModify`'s image write, which counted one interrupt
        check fewer here than on mongod at one iteration (177 and 176 for 30
        documents; `new: true`, `sort`, delete and `_id` likewise): the image
        is kept by `writeToImageCollection`, an update plan of its own whose
        yield policy is `INTERRUPT_ONLY` and whose update stage answers EOF on
        its first `work()` (r8.2.11, `oplog.cpp`, `UpdateStage::doWork`): one
        ping of a fresh `ElapsedTracker`, which the iterations 0 and 1 hit and
        a check for interrupt answers (`deadline::interrupt_only_pings`;
        `test_a_retryable_find_and_modifys_image_write_pings_its_own_tracker`);
        and a slot-based pipeline's cursor left open over a `$group`,
        `$sortByCount` or `$bucket` (with a `$project` after it, a `$match`
        before it, a second `$group`, or an index scan): each `getMore`
        pings once for each group its batch holds and once for the end it
        finds, over a tracker that goes on from the batch before (ten groups
        in batches of two at three iterations yield 4, 1, 0, 1, 1, 0), a
        blocking last stage or stages behind the pushed ones that load the
        cursor stage's first buffer taking all of them in the command, with
        no more in the `getMore`s; the interrupt checks print with them, and
        no longer where the yields are not modelled
        (`test_a_cursor_left_open_over_a_slot_based_pipeline_pings_in_each_get_more`).
        Still open, measured 2026-12-15 and 2026-12-16 on mongod 8.2.11 (an
        `_id` upsert, which pings the executor's yield policy once where the
        express write has none, is closed 2026-12-16,
        `test_an_id_upsert_pings_the_yield_policy_the_express_path_has_not`):
        - a `$lookup` sub-pipeline's query left part-way between two
          batches (a `$limit` behind an absorbed `$unwind` stops pulling its
          executor) is closed 2026-12-17 and kept out of this item, with the
          sub-pipelines the line already counted: stopped short of its end
          by a `$limit` of its own, of more than 101 results (its trial ends
          at the 101st and the plan's later works are the executor's), of
          more than 31 (the cursor stage loads 32 results, then twice as
          many, a tracker for each load, `DocumentSourceCursor::
          pullDataFromExecutor`), with a `$skip`, and (since the same day)
          left open between batches or cut by a `$limit` part-way through
          a row's query. The "interrupt checks one or two over" of the
          earlier decline had a cause in this server's model, not in
          mongod's source: the rest of a query the cursor never asked for was
          read to learn the plan's works, and that read took the cursor
          stage's global lock for each load it made and ticked the
          sub-pipeline's checker for each result (`loadBatch` loads only
          when the buffer is spent), so a row of 100 results counted two
          loads' locks mongod never took and one of 134 a tick-checker
          check as well; that read is now uncounted, the pings of the loads
          the cursor asked for are kept. The trial runs when the executor is
          made (`MultiPlanStage::pickBestPlan` buffers up to 101 results),
          so a read ahead of the trial notes the works that reached the
          last, each load is pinged when the stage has been handed it, and
          the plan's end when the stage asks past the last result: a load
          that came back exactly full has not found it, so the stage loads
          once more, which takes the global lock again (a row of exactly 32
          results). 360 shapes at each of 1, 2, 3, 10 and 100 iterations
          (limits 1 to 1,000, batches 1 to 101, `$sort`, `$skip` and
          `$project` in the sub-pipeline, foreign sides of 3 to 500
          documents) match mongod 8.2.11 line for line, except one: at 3
          iterations, while a `cargo test` ran beside it (load above 12), a
          getMore of batches of 5 over 3 local rows of 300 foreign documents
          counted 110 yields here and 111 on mongod; not reproduced in 270
          reruns of that shape (80 of them with eight CPU burners), nor in
          the whole 3-iteration set rerun alone, and neither server varied
          run to run, so whichever side moved is unknown: a sighting, not a
          closed item, if it shows again
          (`test_a_sub_pipeline_left_part_way_by_a_limit_counts_only_the_loads_it_asked_for`,
          `test_a_cursor_left_open_over_a_sub_pipeline_pings_as_each_part_is_asked_for`,
          `test_a_cursor_left_open_by_a_limit_in_a_sub_pipeline_counts_the_loads_it_asked_for`);
        - a `$sort` behind more than one buffer of 32 groups is closed
          2026-12-17 (measured 8.2.11: `2g + 2` pings over one tracker at 1, 3,
          10 and 50 iterations, whatever the buffers), as are a `$lookup`
          joined through an index, by a nested loop or dynamically, under a
          `$group`, with a sub-pipeline or absorbing an `$unwind`
          (r8.2.11: the join stages that hold the yield policy are the scans,
          index scans and `HashAggStage`; the classic engine's `$lookup`
          runs a query for each local row whose multi-planner trial works,
          then the executor's replay of the buffered results and of the end,
          ping on trackers that restart when the plan is chosen). The
          "HashLookupUnwind" of the 45-against-24 measurement was
          not that stage: mongod 8.2.11 runs `$lookup` + `$unwind` in the
          classic engine under `trySbeRestricted`
          (`test_a_lookup_mongod_runs_in_the_classic_engine_pings_for_each_sub_pipeline_executor`,
          `test_an_indexed_loop_join_pings_the_yield_policy_as_its_stages_do`,
          `test_a_nested_loop_join_pings_the_yield_policy_as_its_stages_do`,
          `test_a_lookup_under_a_group_pings_for_the_join_and_the_groups`).
        - a `$sort` behind 32 or more groups prints its yields, and its
          interrupt checks still print none
          (`test_a_sort_behind_32_groups_pings_over_the_one_tracker`).
          (Closed 2026-12-16: a `$unwind`, `$match`, `$redact`, `$skip` or
          `$limit` behind the `$group` of more than one buffer of 32 groups,
          in a cursor left open or drained by its first batch: each buffer
          pings as the stages pull it (133, 0, 0, 64, ... yields for 100
          groups in batches of ten at one iteration), and a buffer a
          `$limit` never asks for pings nothing
          (`test_a_cursor_over_more_than_one_buffer_of_groups_and_a_reading_tail_counts_its_pings`).
          Closed 2026-12-17: a `batchSize: 0` command's own `numInterruptChecks`
          (the planner's 5) behind such a `$group` and its `getMore`, which
          takes no lock of its own and counted one check more than mongod's.)
          (Closed 2026-12-16: a `find` under a query setting's
          `queryFramework: "sbe"` with a `limit`, whose tracker goes on
          between batches and whose limit leaves the cursor open when a
          batch fills it exactly, `test_yield_find_sbe_limit.py`; and the
          plain tails behind more than 32 groups.)
        Since 2026-11-17 an `update` or `delete` statement takes its round
        as it runs and lets it go before its line reads its statistics, as
        mongod's does; a retryable one still holds every round to the end
        (its session's row);
      - a session's history read (`TransactionParticipant::
        refreshFromStorageIfNeeded`, ported 2026-12-10 from mongod r8.2.11):
        the first retryable write of a session the session catalog has not
        seen, a new client's, reads `config.transactions` and logs the
        `find` by `parentLsid`; this server takes that find's locks,
        ticket and admissions and counts its interrupt checks (insert,
        update, delete, `findAndModify`), keeps the `parent_lsid` index, and
        over a store holding the session's row (a restart) makes the
        second `find` of the children from the active transaction number on
        (`_refreshActiveTransactionParticipantsFromStorageIfNeeded`). A TRANSACTION's first statement reads the same history
        (ported 2026-12-11, `TransactionParticipant::refreshFromStorageIfNeeded`
        and `Lock::GlobalLock::GlobalLock`, which takes the
        `MultiDocumentTransactionsBarrier` and the transition lock beside the
        global lock whenever its operation is in a transaction): the nested
        `find` of `config.transactions` is logged before the statement's
        line with mongod's locks (barrier `w` 3, transition `w` 4, global
        `w` 3, database `w` 2, collection `w` 2, a read-only transaction's
        too), 2 ingress and 3 execution admissions
        (`test_a_transactions_first_statement_logs_its_history_read`), and
        the statement's own line counts the transition lock six times, the
        nested read having taken its operation's command-level one.
        Since 2026-12-11 a transaction's statements print
        `numInterruptChecks`, counted as mongod 8.2.11 counts them: every
        lock grant is a check (`Locker::_lockBegin`) and so is the command's
        dispatch. A first statement takes the barrier and three
        transition-lock grants beside its global, database and collection
        locks; on a new client's session the history read's nested `find`
        and its own line's statistics read come first (27 for an insert, 28
        for an update, a delete or a find); one carrying
        `readConcern.afterClusterTime` waits for the oplog's earlier writes
        to be visible first, under a `GlobalLock` in IS (barrier, transition
        and global grants and one check, 4 more, an execution admission and
        the barrier `r` 2 on its lines); a later statement takes the
        transition lock again for each of its two `GlobalLock`s, its other
        locks being its unit of work's own (`unlockPending`: no grant, no
        check) -- 4 for an insert or a `distinct`, 5 for the readers and
        writers that plan; a `findAndModify` that updates takes the
        database lock again inside its collection's (`performUpdate`'s
        `AutoGetDb`: barrier, transition, global and database grants), 9; a
        statement's line counts the one check its statistics read makes, no
        grant and no ticket; a transaction's nested read takes the barrier
        in IS beside the global lock (barrier `r` 1 on the statement lines);
        a store holding the session's row (a restart) reads it through the
        oplog and a second nested `find` (44 for an insert), as a retryable
        write does
        (`test_a_transactions_first_statement_counts_its_interrupt_checks`,
        `test_a_transactions_first_statement_over_a_stored_row_reads_it_twice`).
        Since 2026-12-11 a transaction's `commitTransaction` counts 16
        interrupt checks after writes and 17 after reads, and its locks,
        admissions, flow control tickets and write concern, as mongod 8.2.11
        does (`test_a_transactions_commit_counts_its_interrupt_checks`): the
        two guards of the command, the transaction's stashed locker and
        fresh ticket after its storage commit, `config.transactions` and
        its database written, the barrier in IS for the write-concern wait.
        A `find`, `distinct` or `aggregate` carrying `afterClusterTime`
        takes the oplog-visibility wait's `GlobalLock` (7 checks, 3
        admissions, transition `w` 1, global `r` 2).
        Since 2026-12-11 a classic `$group` or `$count` with no stage before
        it (over an `_id` point query, which mongod runs in its classic
        engine, so pymongo's `count_documents` is one) counts its cursor
        stage's buffer load as the pipelines with stages before it do,
        with or without `afterClusterTime`
        (`test_a_count_after_cluster_time_counts_its_interrupt_checks`,
        `test_a_classic_group_over_an_id_point_query_counts_its_cursor_stage`),
        and in a transaction, where the statement's held global lock makes
        the buffer load a recursive acquisition, no grant and no check; a
        transaction's `create` counts as its other statements do
        (`test_a_transactions_create_counts_its_interrupt_checks`); and a
        restart over a session row a committed TRANSACTION left reads it
        twice as a retryable write's row does
        (`test_a_transactions_first_statement_over_a_stored_row_reads_it_twice`).
        Since 2026-12-11 a transaction's `createIndexes` counts its checks as
        the statement it is (27 as a new client's first statement, whether
        it builds, finds its indexes there or is refused after the
        statement's locks, 4 after another, five more for a collection it
        makes itself, whose `createCollection` helper takes the barrier,
        transition, global, database and collection locks again), none of
        the command's non-transactional waits counted
        (`test_a_transactions_create_indexes_counts_its_interrupt_checks`);
        a transaction's `getMore` of a `find` or a pipeline counts as a
        later statement does, 6 for a batch and 5 for the last
        (`test_a_transactions_get_more_counts_its_interrupt_checks`);
        `$bucket`, `$bucketAuto`, `$sortByCount`, `$facet` (its pipelines
        holding blocking stages too) and a `$lookup` on either form behind
        an `_id` point query count theirs, in a transaction too, where the
        cursor stage's and sub-pipelines' global locks are recursive
        acquisitions (`test_a_classic_stage_behind_an_id_point_query_counts_its_interrupt_checks`,
        `test_a_facet_with_a_blocking_stage_counts_its_interrupt_checks`,
        `test_a_transactions_id_point_query_pipeline_counts_its_interrupt_checks`);
        and an `_id` point query sorted by an indexed field counts the
        express executor's one check, not the enumerator's second plan
        (`test_an_id_point_query_sorted_counts_the_express_executors_one_check`).
        Since 2026-12-11 a transaction's `$lookup` behind no `_id` point query
        counts the plain count and the statement's with one more grant for
        the foreign collection's lock, the first acquisition of it being the
        grant (29 for a `localField` lookup, 31 for the `pipeline` form over
        twelve documents), and the stages a transaction refuses (`$unionWith`,
        `$collStats`, `$indexStats`, `$out`, `$merge`) are refused after the
        statement's locks and count 27
        (`test_a_transactions_pipeline_stages_count_their_interrupt_checks`);
        a classic `$lookup`'s sub-pipeline is prepared under a global grant
        and ticket of its own and read under another, the plan cache's two
        trials making the planner's checks and the runs after them one check
        for each scan the cached plan reads
        (`test_a_pipeline_lookup_takes_two_global_grants_for_each_local_document`);
        `{_id: 1, x: 1}` sorted by `x` enumerates one plan, the unique
        index's equality clearing every other assignment
        (`test_an_id_equality_beside_an_indexed_predicate_enumerates_one_plan`);
        and an `_id` aggregate with `batchSize: 0` makes its express check
        in the `getMore`
        (`test_an_id_aggregate_with_batch_size_zero_makes_its_express_check_in_the_get_more`).
        - mongod's JournalFlusher thread takes lock grants during a majority
          commit wait, which show in `serverStatus.locks`; measured
          server-wide deltas on mongod include other background threads'
          grants (a global `r` of 17 in half a second of idleness), so the
          flusher's own cannot be told apart by a test that is not racy;
        Since 2026-12-10 a collectionless `aggregate`'s `$lookup`
        and `$unionWith` take an execution ticket for each global IS they
        take (the command's own is let go), so the line's admissions match
        (`test_a_collectionless_aggregate_takes_an_execution_ticket_for_each_read`);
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
      Verify: none -- what is left (the SBE cursors' `getMore` pings, the cursor stage's tracker restarts, the JournalFlusher's grants, the index build's two rows) needs a failpoint or a server-wide count that is racy; no deterministic gap test can show it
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
- [ ] **Some other lines have no `numInterruptChecks`.** Since 2026-11-08 this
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
      and an `insert` (since 2026-12-07 one whose batch fails and is
      inserted again a document at a time too), `update` or `delete` on a
      member of a replica set prints mongod's count (199 shapes in
      `tests/mongod_live/test_interrupt_checks.py`). Every other line
      prints none, where mongod prints one.
      **Split 2026-12-09 (Joe)** from RM-360 into per-mechanism items
      (RM-360's ID is retired; its regression test stays
      `test_a_line_counts_its_interrupt_checks`): the lines still printing
      none, each with its own gap test.
      Remaining lines that print none, where mongod prints one (no gap test
      yet: each is checked against a probe of its own when it is worked):
      - the other aggregates (since 2026-11-19 a `$sort` closing stages
        that pass one document on for each, `$addFields`, `$set`, `$unset`,
        `$project`, `$replaceRoot`, `$replaceWith`, over a classic read is
        counted, since 2026-11-27 with a `$limit` after the `$sort`, and
        since 2026-11-28 a classic `$group` or `$count` after such
        stages, followed by nothing, by such stages or by a `$sort`, and
        since 2026-11-29 by `$skip`s and `$limit`s too, side by side
        included, a `$match` after one of them, and a `$limit` a `$sort`
        before it takes in, and since 2026-11-30 by `$unwind`s and
        `$redact`s, before a `$sort` too, and by
        further `$group`s and `$count`s, and since the same day with
        `$match`es, `$redact`s and `$unwind`s among the stages before the
        first `$group`, `$count` or closing `$sort`, but not behind a
        leading `$skip` or `$limit`, with a `$match` mongod copies ahead of
        a `$redact`, or before a `$bucket` or `$sortByCount`): a
        `$group` or `$count` with other stages after it, an SBE `$group`
        with stages after it other than a `$sort` or (since 2026-12-10)
        stages that pass on one document for each, `$skip`s and `$limit`s
        (since 2026-12-14, its `getMore`s loading further buffers too) -- a
        `$group` on an indexed field still prints none --,
        a `$sort` with stages after it
        but a `$limit`, a `$lookup` (the shapes below), a `$sample`,
        `$unionWith` or `$facet` outside the shapes below, a `$geoNear` or
        `$out` / `$merge`, a `$group`
        run classic over the cursor stage (a `$bucket` of 400 buckets: 16
        and a `getMore` of 4 on mongod), one over a
        view or (blocking stages of) a time-series collection;
      - a write whose write concern waits in a way not modelled: `fsync`,
        a numbered `w` above 1, a tag, `w: 0`, or `majority` with `j:
        false` (mongod 8.2.11 counts 13 for it, as for `majority`, and
        takes the oplog's read locks, which its source's `NONE` sync mode
        does not explain);
      - a statement inside a transaction, a lock granted after a wait
        (mongod checks at each wake), and the commands not probed.
      A yield here counts the re-take of the statement's locks without
      releasing them, so a request waiting on them is not let in by the
      yield as mongod's is. `includeQueryStatsMetrics` needs the count too
      (RM-170). The decision recorded on RM-360 in e01df2d2 (2026-11-08) still
      governs: each command checked against a probe of its own.
      **`$sample`, `$facet` and `$unionWith` are ported from mongod's source
      (2026-12-10, r8.2.11; `test_a_sample_a_facet_and_a_union_count_their_
      interrupt_checks`, 25 shapes at 12 to 700 documents, and sweeps of
      about 100 more).** Every stage's `getNext` ticks its
      `ExpressionContext`'s checker (a check every 128th); the cursor stage
      takes the global lock for each buffer it loads (32 documents, then
      twice as many). `$sample` (`DocumentSourceSample`) pulls the cursor
      stage dry into a top-k sorter of its own and calls the sorter's
      `getNext` from each of its own, so a stage after the cursor stage ticks
      twice a document; when the collection holds more than 100 records and
      the sample is at most `internalQueryCutoffForSampleFromRandomCursor`
      (5%) of them (`PipelineD::createRandomCursorExecutor`) it is read
      through the record store's random cursor instead, which no planner
      builds a plan for (no planner check, one buffer of the cursor stage:
      4 at any size). `$facet`'s pipelines share the command's checker, and
      each begins with a consumer of a `TeeBuffer`, which calls its source
      once for every document, once more at the end, once more when every
      consumer has had them all, and, with two facets or more, once more for
      each in the second round `DocumentSourceFacet::doGetNext` makes (a
      consumer that has had them all while another has not is told to
      pause). `$unionWith`'s sub-pipeline has a checker of its own, locks the
      collection again when the cursor reaches it, plans, and reads through a
      cursor stage of its own.
      What is still unmodelled (prints none, as before): a `$unionWith` of
      a collection that is not there (mongod 7 over twelve documents: two
      checks for the sub-pipeline, whose source this does not explain), of
      a view, with a `pipeline` of its own (8 over twelve documents with a
      `$match`, 9 with an indexed one: its own plan's checks), or with a
      stage after it that mongod copies into the sub-pipeline
      (`duplicateAcrossUnion`); a `$facet` whose pipelines hold anything but
      a `$match` or a stage that passes one document on for each, or that has
      stages after it; a `$sample` read at random with a `$match` or `$sort`
      after it, one that `$addFields` precedes (mongod moves it ahead and
      reads it at random: 4), and a random cursor's duplicates, each a
      pull more, which no count can know; and every `getMore` of a `$facet`
      or `$sample`. **A `$lookup` on `localField` / `foreignField` that is the
      whole pipeline is ported (2026-12-11, r8.2.11;
      `test_an_aggregate_line_counts_its_interrupt_checks`, 13 shapes, and
      sweeps of about 400 more over scalar, array, mixed, dotted and missing
      keys, hash, nested-loop and indexed-loop joins, plain, multikey,
      hashed and compound indexes, a foreign collection that is empty or
      not there).** mongod runs it in the slot-based engine, so its main
      read is not the cursor stage's buffers: a stage built with a yield
      policy checks by time through it and counts none, and the count is
      the sum over the stages without one (`coscan`, from
      `makeLimitOneCoScanTree`s, and `unwind`, which checks with no yield
      policy of its own) of the calls each makes divided by 128
      (`CanInterrupt::checkForInterruptNoYield`, a countdown of 128 for each
      stage object, kept between the cursor's batches), a plan the
      executor pulls a row at a time for the batch. The calls are the ones
      the plan `explain` prints (`explain/sbe/`, which builds `gen_lookup.cpp`'s
      tree for each strategy and runs it) made when it was pulled for the
      rows handed over so far (`Plan::interrupt_calls`, run again for each
      batch; `agg_stream.rs`, `check_joined`): a hash join's foreign key
      stream makes two `coscan` calls for each foreign record, an indexed
      loop join's local key set an `unwind` call for each key and one more at
      its end and three `coscan` calls for each key, a join with no match one
      more, the nested loop one for each row with no match.
      **A `$lookup` with a find layer in front (`$match`, `$skip`, `$limit`)
      or classic stages behind it (the `COUNTED_STAGES`) is ported too
      (2026-12-11, `test_a_lookup_with_stages_around_it_counts_its_interrupt_
      checks`, 12 shapes, and sweeps of about 100 more).** The plan's
      calls are counted over the rows the find layer hands it (the stream
      keeps them), and behind a classic stage (`$cursor` then `$project`;
      mongod's `explain` lists it) the cursor stage pulls the plan in buffers
      of 32 documents, then twice as many, each a global lock grant, and the
      stages tick the pipeline's checker as for any classic read.
      **The classic `$lookup` is ported too (2026-12-11, r8.2.11
      `document_source_lookup.cpp`, `test_a_pipeline_lookup_counts_its_
      interrupt_checks`, 28 shapes, and sweeps of about 100 more): the
      `pipeline` form, with or without `let`, and the `$unwind` of its `as`
      it absorbs.** `doGetNext` builds the sub-pipeline for each local
      document and drains it. Each is planned and read through a cursor stage
      of its own (the buffers' global lock grants, the planner's checks) and
      its stages tick ONE checker, the `$lookup`'s `_fromExpCtx`, which lasts
      over every local document and every batch. The query runs with
      `setForcePlanCache(true)`, so a single plan is multi-planned and cached
      as well: the first two runs of a shape are trials, a check each
      (`plan_cache::forced_trial`), the rest run the cached plan. A
      sub-pipeline no `let` variable reaches sits behind a sequential
      document cache (`_cache`): the first document runs it, the cache stage
      ticking the checker for each result it keeps and the end, and every
      other document costs one tick of the checker for each kept result and
      the end. The `$unwind` it absorbs is the same stage: it ticks once for
      each output, not each input, and the pair is one stage at the end of
      the pipeline. 6 + 2 for each document with no foreign index (31 over
      twelve), 3 with one (43 over twelve) fell out of that, and are not
      constants here.
      A `$lookup` behind a blocking `$sort` counts since 2026-12-11
      (`test_a_lookup_behind_a_blocking_sort_counts_its_interrupt_checks`),
      and one behind an `$unwind` of another runs its sub-pipelines as a batch
      pulls each unwound document
      (`test_a_second_lookup_after_an_unwind_runs_only_for_the_documents_a_batch_returns`).
      Since 2026-12-12 the cursor stage's pulled buffers behind a slot-based
      `$lookup` are cut by what the results weigh, as mongod's are
      (`DocumentSourceCursor` adds up `Document::getApproximateSize()` and
      stops past 4 MB; `doc_size.rs` ports it, the Linux sizes, a joined
      document held as BSON), measured against mongod over joined arrays of
      20 to 1,500 documents
      (`test_a_lookup_whose_joined_arrays_fill_the_pulled_buffers_by_their_bytes`).
      Since 2026-12-12 a `$lookup` behind a `$project` the find layer takes
      counts too
      (`test_a_lookup_behind_a_find_layer_projection_counts_its_interrupt_checks`;
      the plan's projection ticks no checker, so the count is the plain
      `$lookup`'s over the same rows).
      Since 2026-12-12 a `$lookup` over a clustered foreign collection counts
      as over a plain one (5 and 4 over 150 documents; a join on `_id`, an
      index of its own or past 10,000 documents too,
      `test_a_lookup_over_a_clustered_foreign_collection_counts_its_interrupt_checks`).
      Since 2026-12-12 the classic `$lookup`'s sub-pipeline is built as
      `DocumentSourceLookUp::_resolvedPipeline` is: the pipelines of the
      views `from` names (resolved to the collection beneath), then the
      `$match` `localField` / `foreignField` make, then the lookup's own
      `pipeline` (a cache only where there is no `localField`), so a
      `$lookup` over a view (215 and 410 over 300 documents and 40) and one
      with a `pipeline` beside `localField` (215 and 410) count as mongod's
      do; and a `$lookup` or a plain `$unionWith` among a sub-pipeline's
      stages runs as the top level's does, over a cursor built classic (a
      sub-pipeline's query is planned with the plan cache forced on, so SBE
      takes no `$lookup` in it), with the checker of an expression context
      rebuilt for each document it is given (696 and 1,355 for a nested
      `$lookup`; `test_a_classic_lookup_over_a_view_or_with_nested_stages_
      counts_its_interrupt_checks`, 20 shapes, and sweeps of about 60 more).
      Since 2026-12-12 a `$lookup` over a time-series collection (planned
      afresh for each local document as over a view: 316 and 612 over 300
      documents and 40), a `$limit` that cuts a sub-pipeline short (the
      forced plan cache's trial and replan, `setForcePlanCache`), a view of
      a collection that is not there, and a nested `$lookup` as the first
      stage count mongod's checks. Since 2026-12-12 too: a contested join (a
      plan two indexes contest, in a sub-pipeline: the collection's plan
      cache serves it as any query, tried twice and then one check for its
      scan; 322 and 609 beside a `$match` on `_id`), a `$unionWith` in a
      sub-pipeline or at the top over a view (its pipeline ahead of the
      union's), with a pipeline of its own, or with stages after it (moved
      ahead of it with a copy at the end of its pipeline), a `$match` the
      optimizer moves ahead of a nested `$lookup`, a plain `$lookup` beside
      one over a view or a time-series collection (one secondary namespace
      that is a view keeps every `$lookup` out of the slot-based engine,
      `getForeignExecutionNamespaces`: 523 and 1,017 over 300 documents),
      and a view's `$lookup` sharing the plan cache entry of its base
      collection's (`test_a_lookup_or_union_through_the_plan_cache_counts_its_
      interrupt_checks`, 26 shapes, and
      `test_a_plain_lookup_ahead_of_a_time_series_lookup_counts_its_interrupt_checks`).
      Since 2026-12-12 too: a contested join through `let` and `$expr` (322
      and 609: the `find` planner's enumerator takes the twin predicate a
      contested `$expr` equality or range makes, `$_internalExprEq` and its
      siblings, as the predicate it bounds, so a contested `$expr` counts the
      checks of the equality and no longer none on its first two runs;
      `test_a_find_through_an_expr_twin_counts_its_planning_checks`, 16
      shapes), a `$match` on the unwound field of a `$lookup` that absorbed
      its `$unwind` (`DocumentSourceLookUp::doOptimizeAt`, `_additionalFilter`:
      the predicates, the `as` prefix off, are a `$match` at the end of the
      sub-pipeline, which the slot-based engine does not run, so it is no
      stage of the pipeline: 274 and 348, `test_a_match_on_an_unwound_lookup_
      field_counts_as_the_lookups_own`, 21 shapes over three sizes, and sweeps
      of about 150 more; the `$match`es in a row are one stage first, and a
      sub-pipeline's plan cache entry is keyed by its query's shape, constants
      out, so two lookups that differ in one share it), and a collection-less
      `$unionWith` (`$documents` is the four stages mongod desugars it into, a
      `$queue` of one empty document ahead of a `$project`, an `$unwind` and a
      `$replaceRoot`, with a checker of their own and no collection to lock
      or plan: 9 and 7, `test_a_union_of_documents_counts_its_interrupt_
      checks`, 35 shapes, and sweeps of about 150 more).
      Since 2026-12-12 too (`test_a_limit_behind_a_union_that_unwinds_one_
      document_counts_its_interrupt_checks`, `test_a_blocking_stage_in_a_
      documents_union_counts_its_interrupt_checks`, 88 shapes,
      `test_a_lookup_that_took_an_unwind_in_asks_its_sub_pipeline_a_result_
      at_a_time`, `test_a_blocking_stage_behind_a_lookup_that_took_an_unwind_
      in_counts_its_interrupt_checks`, 56 shapes): a `$limit` behind a
      `$unionWith` asks its source one document at a time, so the burst of an
      `$unwind` is not pulled past the limit; a `$sort`, `$group` or `$count`
      in a `$documents` union's pipeline (the stages ahead of it pulled for
      every document and the end by its first `getNext`, then
      [`blocking_ticks`]); a `$lookup` that took an `$unwind` in pulls its
      sub-pipeline a result at a time, the first and the one after it
      (`DocumentSourceLookUp::unwindResult`'s `_nextValue`), which moves the
      sub-pipeline's checks to the batch that returns its results (the
      batchSize 5 and 600-document foreign collection off-by-one); and a
      `$sort`, `$group` or `$count` behind such a `$lookup`. The calls a
      stage that drops documents owes after the last it passes on are its
      trailing ones, no longer the first document's.
      Since 2026-12-12 too (`test_a_stage_after_a_blocking_one_in_a_documents_
      union_counts_its_interrupt_checks`, `test_a_union_ends_the_stages_ahead_
      of_it_when_the_cursor_reaches_it`, `test_a_group_or_a_sort_behind_a_
      lookup_the_slot_based_engine_runs_counts_its_interrupt_checks`,
      `test_a_limit_behind_a_union_that_unwinds_one_document_in_batches_
      counts_its_interrupt_checks`): a `$match` or an `$unwind` after the
      blocking stage of a sub-pipeline (the stages from the last blocking one
      are pulled as `exec::agg::Stage::getNext` pulls them, a tick of the
      checker for each call: `pull_ticks` plays the cursor's pulls over the
      stages, so a `$match` pulls its source until a document passes, an
      `$unwind` until it has one to unwind, a `$skip` its count at the first
      pull and a `$limit` asks no more once it has its count; the stages
      ahead of the last blocking one are drained by the first); the call
      that opens a `$unionWith` asks the stages ahead of it down to the cursor
      stage, which answer with their ends, so their tick falls in the batch
      that reaches the union and not at the pipeline's end (the outer
      checker's 128th and 256th ticks fell a document late: batches of 5, 2
      and 10 over a 300-document union, which also fixes the `$limit` read in
      batches of 7); a `$group` on top of a `$lookup` the slot-based engine
      runs whole (the engine takes the group: the joins' checks alone, and a
      batch of groups that fills exactly leaves the cursor open), and a
      `$project` and a `$sort` after one (the cursor stage pulls the plan's
      rows, the sort all of them).
      Since 2026-12-13 an aggregate over a time-series collection counts as
      mongod's (r8.2.11, `test_an_aggregate_of_a_time_series_collection_counts_
      its_interrupt_checks`, 34 shapes, and sweeps of about 270 more over
      bucket and measurement counts, batch sizes and stage mixes), as does a
      `$unionWith` of one (`test_a_union_of_a_time_series_collection_counts_
      its_interrupt_checks`, 10 shapes, and sweeps of about 60 more) and a
      `pipeline` `$lookup` whose first correlated stage is not its first
      (`test_a_pipeline_lookup_behind_a_cached_prefix_counts_its_interrupt_
      checks`, 8 shapes, and sweeps of about 70 more).
      `runAggregate` takes the view's locks, finds a view, lets them go and
      runs the resolved pipeline over the buckets under locks of its own
      (`runAggregateOnView`): the global IS twice, a grant and a check each
      (`statement_rounds`), and the cursor stage takes it again for each
      buffer it loads. The pipeline is `$cursor` over the buckets,
      `$_internalUnpackBucket` and the stages after it as the optimizer
      leaves them (`hoist_runnable`): the unpacking stage's `getNext` is the
      call that pulls each measurement and the cursor stage's the call that
      fetches each bucket (`Buffered::sizes`, `AggStream::read_extra`), one
      more of each at the end, every call a tick of the pipeline's checker. The
      unpacking stage's `doOptimizeAt` takes the `$match`es that follow it in
      as its event filter, so they are no stage of their own (a document it
      drops makes no `getNext`, and the bucket fetches it owed go to the next
      document it passes on), or, with no event filter, the exclusion
      `$project` (`extractOrBuildProjectToInternalize` needs
      `!_eventFilter`, and a `$match` behind the absorbed projection stays a
      stage, `hasAlreadyAbsorbedProjectSpec`): one or the other. A `$limit`
      the unpacking pushes below it fills the cursor stage's buffer to the
      count. A `$unionWith` of a time-series collection builds the same
      sub-pipeline when the cursor reaches the union, planned afresh and
      locked again. The sequential document cache of a `$lookup`'s
      sub-pipeline (`DocumentSourceSequentialDocumentCache::doOptimizeAt`)
      stands behind the stages no `let` variable reaches: the first local
      document runs them (cursor stage, planner, locks, stages) and the cache
      keeps what they pass on, and each document, the first included, reads
      the cache as the cursor stage of the stages behind it, a tick of the
      checker for each kept document and the end, with no query, lock or
      plan of its own (`run_cached_suffix`).
      Since 2026-12-13 a time-series aggregate with a `$sort` (not on the time
      field alone), a `$count` or a `$group` that only counts (mongod's
      `rewriteGroupStage` over `control.count`), a `$count` behind a
      `$match`, a `$group` of the slot-based engine (block-processed or, by
      `buildGroupImplBlock`'s rule, row by row: a `$push`, an `$addToSet`, a
      dotted key) with the classic stages and the `$group` behind it, an
      inclusion or computed `$project` beside a `$match` (the engine's
      `block_to_row` ticks), a `$replaceRoot`, a collation, a hint of the
      default index, and a `$match` on the meta field or on an indexed field
      (one index scan: `planned_scans`) counts as mongod's does
      (`test_a_time_series_aggregate_with_a_blocking_stage_counts_its_interrupt_checks`,
      `test_a_time_series_match_and_project_the_slot_based_engine_runs_count_their_rows`,
      `test_a_time_series_read_through_one_index_scan_counts_its_planning_checks`,
      `test_a_time_series_group_the_slot_based_engine_runs_counts_its_block_to_row_ticks`),
      and so does a `pipeline` `$lookup` whose cached prefix holds a `$skip`,
      a `$limit` or an `$unwind`. A plan the trial runs several candidates
      for, and a blocking stage behind an index scan of the buckets, print no
      count (not modelled).
      Since 2026-12-13 too: a time-series `$sort` on the time field alone
      (`$_internalBoundedSort`, ported from `BoundedSorter`: one pull below
      the tightest `control.min` bound, a descending sort with its span
      `$match`; since 2026-12-15 behind a `$match` on measurements the
      optimizer moves ahead of it, the rows its `eventFilter` drops never
      reaching the sorter: 96 of 300 buckets, all 300 for a late match),
      a time-series statement inside a transaction (the buckets'
      collection lock is a grant and a check of its own the first time the
      transaction reads it), and a `$unionWith` of one with a `$match`
      behind a stage of its pipeline, the copies the optimizer left at the
      end of its pipeline kept apart from the stages the user wrote
      (`Ask::kept`).
      Since 2026-12-13 too (`test_a_time_series_group_of_a_top_counts_its_
      interrupt_checks`, 42 shapes, `test_a_union_whose_copies_are_reordered_
      counts_its_interrupt_checks`, 8 shapes, and sweeps of about 200 more,
      `test_an_sbe_group_then_project_in_a_transaction_counts_its_interrupt_
      checks`, 24 shapes): a time-series `$group` of `$top`, `$bottom`, `$topN`
      or `$bottomN` (`buildAccumBlockExprsTopBottomN` vectorizes each element
      of the output and the sort key, which for one undotted key is
      `getSortKeyAsc` / `getSortKeyDesc` of the field's slot; a dotted path
      is a `traverseP` and an object literal a `makeBsonObj`, neither of which
      the vectorizer has a block form of, so those groups run row by row); a
      `$unionWith` of a time-series collection whose copies are a `$match`
      behind another stage (the sub-pipeline's own optimization moves the
      `$match` ahead, as it does the user's: `[$unionWith, $addFields,
      $match]` counts as `[$unionWith, $match, $addFields]`); and a
      slot-based `$group` with stages after it that pass one document on for
      each, inside a transaction (no grant per buffer, the same ticks).
      Since 2026-12-13 too (`test_a_union_sub_pipeline_with_a_match_and_a_
      project_is_run_classic`, 34 shapes, and sweeps of about 190 more over
      predicates, stage mixes and sizes; `test_a_pipeline_lookup_whose_stages_
      block_around_its_cache_counts_its_interrupt_checks`, 13 shapes at three
      sizes): a `$unionWith` of a time-series collection whose pipeline holds a
      `$match` and a `$project` is classic stages. The union's sub-pipeline is
      parsed for the name `t`, thrown back by `preparePipelineForExecution` as
      the view's definition (`buildPipelineFromViewDefinition`) and built
      again from that and the serialized sub-pipeline: the view's
      `$_internalUnpackBucket` has lost `assumeNoMixedSchemaData` (the log of
      `$unionWith POST pipeline prep` and the top-level `explain` show it),
      so a comparison on a measurement keeps the mixed-schema guard in the
      buckets' predicate (`$or` of `$expr` over `$type` of `control.min` and
      `control.max`), an `$expr` the slot-based engine does not take, and the
      query is classic (`isQuerySbeCompatible`). The same pipeline over a
      collection with `timeseriesBucketsMayHaveMixedSchemaData` counts the
      same classic stages at the top level (`collMod: "t",
      timeseriesBucketsMayHaveMixedSchemaData: true`; 8 and 6, as
      `[$addFields, $match]` does), which is how it was proved. A
      `$lookup`'s cache stands behind the stages that come first and no
      `let` variable reaches (`DocumentSourceSequentialDocumentCache::
      doOptimizeAt`): a `$sort` among them (the query layer's when only
      `$match`es are ahead of it, else run by the first document and its
      output kept) and a `$sort`, `$group` or `$count` behind the first
      correlated stage (run over the kept documents for each local one) count
      as mongod's, and so does a `$limit` behind it that the source does not
      fill (the cache freezes at the end of its source).
      Since 2026-12-14 (`test_a_pipeline_lookup_whose_cache_never_freezes_counts_its_interrupt_checks`,
      16 shapes over 12 and 30 local documents): a `$lookup` whose `$limit` behind
      the first correlated stage has its count before the source runs dry. The
      limit answers end-of-input without asking its source again, so
      `DocumentSourceSequentialDocumentCache::doGetNext` never sees the end that
      freezes the cache, and each local document runs every stage again: the
      stages ahead of the cache ask the cursor stage for only as many
      documents as the limit takes (a refill, a lock grant and a check, for
      each buffer of 32, 64, ... past the first), and the cache and every stage
      behind it are asked for each of them, so a run is `(stages + 2) * limit
      + 1` calls of one checker, `+ 1` for each stage behind the limit
      (26 for two stages and a limit of 5: 101 over 30 local documents; the
      old model's one tick for the cache stage gave 100).
      Closed 2026-12-14 (the three shapes of `_STILL_OPEN`, traced in
      r8.2.11):
      - a `$unionWith` of a time-series collection whose `$match` has no
        mixed-schema guard (`$ne`, `$exists`, a time bound, `$nin`) beside a
        `$project`
        (`test_a_union_of_an_unguarded_match_and_a_project_uses_a_cursor_stage`,
        40 shapes). The buckets' predicate has no `$expr`, so the unpacking
        and the `$project` are pushed into the slot-based plan (explain shows
        `PROJECTION_DEFAULT` over `UNPACK_TS_BUCKET`), a plan with a
        `block_to_row` ticking its own countdown for each row. At the top
        level that executor is the cursor itself (6 then 9 over 700
        measurements); a sub-pipeline is a `Pipeline` over a `$cursor` stage
        always, so the same plan is read through the cursor stage's buffers
        (the global lock for each, a tick for each document in the
        sub-pipeline's own checker): 10 then 21. Not a classic `$project`:
        no mixture of the classic model's stages gave it, and the equation
        that found it was that the union's `[$match, $project, $addFields]`
        counts (11 then 25) less what an `$addFields` adds (1 then 4).
        Modelled for a `$match` and an inclusion `$project` alone; any other
        stage beside an unguarded `$match` still declines;
      - a time-series `$group` of a `$top` with a sort of two parts whose
        second is the time field (row by row: 6 over 200 measurements, 10
        over 700; every other pair and three or more parts are built for
        blocks, 5) (`test_a_time_series_group_of_a_top_counts_its_interrupt_checks`).
        `buildSortKeys` (`gen_helpers.cpp`) makes the parallel-arrays check
        `or(not(isArray(p0)), not(isArray(p1)))`; the time field's slot is
        typed as dates (`makeTsBucketToCellBlock`), so the optimizer folds
        its `isArray` away, `ExpressionConstEval` folds `true || rhs` to
        `true` but an `or(block, true)` it leaves (only `lhs || false`
        goes), and `Vectorizer::vectorizeLogicalOp` refuses a block beside a
        scalar: the whole `$group` is built a row at a time when the time
        field is second, and nothing is left to vectorize when it is first.
        Three parts or more are `lte(add(cmp3w(...)...), 1)`, an arithmetic
        node that takes a block beside a scalar;
      - a slot-based `$group` then `$project` in a transaction whose groups
        fill more than one batch (`test_a_grouped_transaction_that_needs_a_getmore_counts_its_interrupt_checks`,
        20 shapes). The first batch pulls each group through the cursor
        stage and the `$project` (two ticks of the pipeline's checker) and
        never meets the end (`getFirstBatch` stops at the batch size), and
        a cursor left open is checked back in (`CursorManager::
        checkInCursor`): one check more. Each `getMore` goes on from the
        ticks the last left; the one that returns the last group pulls once
        more, to find the end, and closes the cursor with no check-in. The
        buffers' checks the backlog had suspected are absent in a
        transaction: the 7s are the 128th ticks (`getMore`s of 10 groups
        count 6 and 7 where a tick check falls).
      Closed 2026-12-14 (`test_a_grouped_getmore_outside_a_transaction_counts_
      its_interrupt_checks`, 90 shapes over 101 to 700 groups and batches of
      7, 10, 50 and 150): the same `$group` and `$project` outside a
      transaction, whose first batch fills. The cursor stage's buffers are
      lock grants there (`DocumentSourceCursor::loadBatch`: 32 documents, then
      twice as many, `pullDataFromExecutor` doubling `_batchSizeCount` when
      one fills); a first batch loads only as many as it pulls and never meets
      the end, and the `getMore`s load on as the stages pull (`GroupLoads`).
      A buffer filled exactly (224 = 32 + 64 + 128) does not meet the end, so
      the pull that finds it loads one more, which is the `9 then 6` of 224
      groups against the `9 then 4` of 223. The backlog's "one more for the
      buffer that finds the end" was this, and the model's other counts (the
      ticks' checks and the cursor's check-in) were the transaction's.
      Closed 2026-12-14 (`test_a_union_match_that_mixes_guarded_and_unguarded_
      predicates_counts_its_checks`, 33 shapes): a time-series `$unionWith`
      whose `$match` holds both kinds of predicate. Whether the buckets'
      predicate keeps the mixed-schema guard is
      `createPredicatesOnBucketLevelField`'s (r8.2.11): an `$and` takes the
      predicates of its branches that have one (`$ne`, `$nin` and `$exists`
      have none) and keeps the guard when any does, so `x: {$lt: 9, $ne: 3}`
      is the classic stages of `x: {$lt: 9}`; an `$or` has a predicate only
      when every branch does, so `{$or: [{x: {$lt: 2}}, {x: {$ne: 3}}]}` has
      none and is the slot-based plan of an unguarded `$match` (10 then 21
      over 700 measurements). This server read each path whole, so
      `x: {$lt: 9, $ne: 3}` came out unguarded and counted 11 where mongod
      counts 8.
      Closed 2026-12-14 (`test_a_union_match_the_optimizer_splits_around_a_
      project_counts_its_checks`, 26 shapes): a time-series `$unionWith`
      whose `$match` stands behind an inclusion `$project` that keeps some
      of the fields it names. `DocumentSourceMatch::splitMatchByModifiedFields`
      treats the `$project` as modifying every path it does not keep
      (`kAllExcept`), and `splitMatchExpressionBy` moves ahead of it each
      conjunct whose dependencies are all kept paths (an `$and` by its
      branches; an `$or`, `$nor` or `$expr` whole), leaving the rest behind:
      `{x: {$ne: 3}, meta: "m1"}` behind `{x: 1, ts: 1}` is `[{x: {$ne: 3}},
      $project, {meta: "m1"}]`, which counts as written (22 over 700
      measurements, 58 over 3000 in 61 buckets). The part ahead decides the
      plan as a `$match` and a `$project` do; an unguarded one is the
      slot-based plan read through the cursor stage, with the part behind as
      a classic stage after it, a guarded one the classic stages whole. And
      the guarded comparison beside an `$exists` was no mechanism of its own:
      the sub-pipeline of a union has lost `assumeNoMixedSchemaData`, so an
      `$exists` has no bucket predicate (`createPredicatesOnBucketLevelField`)
      and prunes no bucket, where this server's read pruned by it (a field
      that no measurement has: 25 over 3000, every bucket unpacked, not 8).
      Still declined: a `$match` all of whose conjuncts depend on dropped
      fields behind a `$project` beside an `$or` that names `$exists`
      (`[$project, {$or: [{x: {$lt: 9}}, {s: {$exists: true}}]}]` counts
      11 and 11 over 700), a split with a stage besides the two, and a
      `$match` ahead of the `$project` too.
      Closed 2026-12-14 (`test_a_grouped_getmore_with_a_skip_or_a_limit_counts_
      its_interrupt_checks`, 24 shapes, and sweeps of about 240 more, in a
      transaction too): an SBE `$group` and `$project` followed by a `$skip`
      or a `$limit`, whose cursor stays open or not. mongod's optimizer moves
      the `$skip` or `$limit` ahead of the `$project` (explain:
      `[$cursor, $skip, $project]`); the stages are pulled as a `$sort`'s tail
      is (`TickTail`), over the groups the cursor stage holds (a `$skip`
      returns fewer), and the cursor stage's buffers load for each pull of it,
      a dropped group costing one tick and a grant at each buffer's end.
      Closed 2026-12-14 (`test_a_pipeline_lookup_whose_cache_has_stages_that_
      drop_or_stop_counts_its_checks`, 12 shapes, and sweeps of about 280
      more): a `pipeline` `$lookup` whose sequential document cache stands
      behind a `$skip`, a `$match` or a `$limit`, with a `$limit`, a `$skip`
      or a `$match` behind the correlated stage. The stages behind the cache
      are pulled as mongod's chain pulls them (`CacheChain`), asking the
      stages ahead of it for what the chain takes, so the cache freezes when
      they run dry and stays building when a `$limit` has its count first;
      a `$replaceWith` of `$$ROOT` that opens the pipeline stays ahead of
      the cache (28); a `$limit` a `$sort` takes ahead of a `$project` lets
      the `$skip` behind it move ahead too (the hoist goes on until nothing
      moves; it counted 9 where mongod counts 8).
      Closed 2026-12-15 (`test_a_pipeline_lookup_whose_skip_takes_what_a_limit_
      passes_counts_its_checks`, 4 shapes, and sweeps of about 90 more over
      3, 12 and 40 foreign documents): a `$skip` that takes every document a
      `$limit` ahead of it passes (`[$addFields, {$limit: 5}, {$skip: 5}]`
      counts 14 over 3 local documents, 41 over 12). mongod's optimizer turns
      the pair into a plan that is a `LIMIT` of 0 over a `SKIP`, which
      answers end-of-input without reading. This server folded the pair into
      its query with a limit of 0, which it reads as no limit, and so
      returned the documents behind the skip (`[{$limit: 5}, {$skip: 7}]`
      gave 33 of 40 documents where mongod gives none:
      `tests/mongod_live/test_limit_then_skip_results.py`); the counts of the
      `$lookup` were that wrong answer's. The query now skips every document
      in that case. The rest of the `$lookup` shapes above counts.
      A
      foreign collection with a sparse, partial, hashed, compound or
      wildcard index, or a join under a collation, counts as mongod's
      already; and the wider `$unionWith`, `$facet` and `$sample` shapes
      above.
      Since 2026-12-11 a sub-pipeline holding a `$sort` (the query layer takes
      it with the `$match` before it) or a `$match` ahead of the correlated
      one counts, and a transaction's `$lookup` too
      (`test_a_lookup_whose_sub_pipeline_sorts_counts_its_interrupt_checks`).
      Since 2026-12-11 too: a sub-pipeline holding a `$group`, a `$count` or a
      `$sort` behind a classic stage (with the stages that follow it; the
      optimizer's moves of a `$limit` and a `$skip`), two `localField`
      lookups in one plan, a `localField` lookup behind or ahead of an
      `$unwind`, a `$lookup` ahead of a classic one, and each `$lookup`'s own
      checker, with the plan cache's entry shared by queries of one shape
      (`test_a_lookup_whose_sub_pipeline_blocks_counts_its_interrupt_checks`,
      `test_a_lookup_followed_by_a_lookup_or_an_unwind_counts_its_interrupt_checks`).
      Verify: none -- what is left is the shapes the paragraphs above name as declined (time-series reads that print no count: a plan the trial runs several candidates for, a blocking stage behind an index scan of the buckets, a union's unguarded stage beside a `$match`, a `$match` of dropped fields beside an `$or` that names `$exists`); each is a probe away from a gap test, which this item gets when one is filed
      Backlog-ID: RM-1101
- [ ] **A `createIndexes` that fails, and the other DDL, print no
      `numInterruptChecks`.** mongod 8.2.11 counts `create` 13 and `drop` 17
      (measured 2026-11-07, 2026-11-12). Decided by Joe (2026-12-10): model
      mongod's index-build thread locker by the lock grants it makes, in
      place of the per-phase constants (13 + 6 + 1 + 5 + 8 + 15 + 1) the first
      slice charged. Done: `crates/secantus-commands/src/index_build_locker.rs`
      takes the thread's `AutoGetCollection` rounds as `_runIndexBuildInner`
      does (setup, the scan, a yield every 1,000 documents, the first drain,
      the vote, the second drain, the commit) and derives the build line's
      `locks`, `flowControl` (a global `IX` outermost), `queues.execution`
      admissions (an outermost global lock), `numYields` and
      `numInterruptChecks` (each grant not left waiting, bar the ones under an
      `UninterruptibleLockGuard`) from them, as `locker.cpp`'s `_lockBegin`
      does (r8.2.11); the build's locks no longer land on the connection's
      line, whose own `locks`, `flowControl`, admissions and
      `numInterruptChecks` (24 over an empty collection, 18 over none, 13 for
      an index already there, 26 beside a build) match mongod's. The compound
      index flake (ours 73, mongod 71, CI 2026-12-10) is the build's wait for
      its last optime before the interceptors to be majority committed
      (`_awaitLastOpTimeBeforeInterceptorsMajorityCommitted`, 2 checks),
      which mongod does not make when its journal flusher (the one-member
      majority point, every 100 ms) has covered the optime first: this server
      now makes the same test against its own flusher
      (`Storage::oplog_majority_reached`), and the tests hold both flushers
      (`pauseJournalFlusherBeforeFlush`) so both wait.
      Still open, where this server's count is not mongod's: the
      command thread's checks that are not lock grants, charged as measured
      constants per shape (an index already there 2, a collection created 5,
      an empty collection built in the command 6, a build on the build thread
      8) and not made where mongod makes them; which grant of the second
      drain and of the commit makes no check (3 of 4, 7 of 8) is not told
      apart by the counts, and the vote's 7 checks are not its own
      (`voteCommitIndexBuild` run in process); a build that fails at any
      other point than a duplicate key at the commit or a failure in a
      replica-set member's scan (any document the scan cannot make keys of:
      parallel arrays, a hashed index over an array, a 2dsphere or 2d index
      over coordinates out of bounds; 23 + k over k good documents first
      and the command's 20 under `w: 1`, as this server's do since
      2026-12-16, measured for each); a standalone's scan failure
      (mongod 8.2.11, 2026-12-16: a build line of 12 + k checks over RSTL,
      global and database `w` 2 and collection `w` 1 and `W` 1, with the
      command's 18, where this server writes no build line and the command
      none; the decomposition is the replica set's (set up 5, scan start
      4, one for the failing document) and two checks more, where the
      replica set's leave three, one of them not the standalone's: with no
      source for either, a count that adds them would be fitted, so none is
      written); the drains' failure and an abort asked for (`dropIndexes`,
      `drop`, 2026-12-16: mongod's build line for a build hung at
      `hangAfterStartingIndexBuild` counts the time it spun, 770,770,291
      and 761,267,053 in two runs, and its command's 20, 127 for the
      `dropIndexes` and `drop`; a count not worth comparing, and this
      server's aborts the hung build, which mongod's `pauseWhileSet` does
      not) print no build line here; a standalone's duplicate key at the
      commit counts 18 on the command, 52 on the build thread, as its
      successes do, 17 and 52, where this server's are 16 and 54); a build this
      server runs outside `run_index_build` (a collection created by the same
      command, a transaction, a time-series collection); the build line's
      own journal-flush grants. The coarse `deadline::check_now` polls of the
      index build are this server's own, uncounted; `bulkWrite` too.
      Split from RM-360 (2026-12-09, Joe).
      Read from r8.2.11 and measured 2026-12-13 for the parallel-arrays
      failure (two-phase, the journal flusher held so the scan waits): the
      build line's locks, flow control (2) and admissions (3) are exactly
      `BuildLocker::set_up` and `scan_start` plus the line's own ticket
      (16 grants: RSTL 4, global and database `w` 3 and `r` 1, collection `w`
      2 and `W` 1, oplog `r` 1), and its failure is not a lock grant: the
      abort runs on an alternate client (`runOnAlternateContext`), so its
      locks are not this line's. The checks are 13 (set up) + 2 (the wait) +
      4 (the scan's grants) + 1 for each document the scan loop reaches
      (`_doCollectionScan`'s `checkForInterrupt`: 23, 24, 26, 28 for the
      failing document first, second, fourth, sixth; the keys of the
      documents before it add none, they are checked in
      `dumpInsertsFromBulk`, which a failed scan never reaches) = 20 for the
      first, and 23 are counted. `currentOp` at `hangIndexBuildBeforeAbortCleanUp`
      reads 21: one check between the scan loop's and the abort that
      `_doCollectionScan`, `insertAllDocumentsInCollection` and the
      coordinator's catch do not make in the source read, and two more
      after it (one the line's own, as a build that succeeds has). The same
      23 for a hashed index met with an array, so the cause is the failure
      path, not parallel arrays. Not built: a build line with those three
      checks fitted would be a constant, not the mechanism.
      Verify: none -- what is left is the constants above and the other failure points; the parallel-arrays gap test is a regression test now
      Backlog-ID: RM-1104
- [ ] **Operations this server runs another way than mongod's plan say
      less.** Since RM-023 a read or a write's read that a stream runs as
      mongod's plan counts its keys and documents examined, and since
      RM-359 its profile entry carries its stages (`execStats`); these do
      neither:
      - contested geo and hinted writes, still declined and not compared;
      - a time-series `$group` mongod reads another way
        (`agg_stream::group_beside` and `time_series_distinct` decline
        them): after a
        `$match` after the `$group`; one with no accumulator after a `$project` that drops the meta field
        (a COLLSCAN of the 300 buckets) or a `$sort` on the time field
        (300 documents and a SORT); and one after a `$sort`, or a distinct
        one, beside indexes of the collection's own. (The other shapes
        `test_a_time_series_group_*` compare count as mongod's do; closed
        2026-12-13: a `$sort` on the time field and a `$limit` ahead of a
        `$group` or `$count`, a `$sort` on the meta field or an inclusion
        `$project` that keeps it ahead of a `$group` on it, a `$match` on a
        field a `$set` renamed from the meta field.)
      - a time-series `$match` on measurements and a `$limit` ahead of a
        `$group` is read as mongod's slot-based plan reads it (the cursor
        stage's buffers of 32, 64, ... rows, a bucket at a time; since
        2026-12-14, `BucketScan::count_rows`, beside a `$match` on the meta
        field, a `$set` after the `$limit`, a `$group` with no accumulator,
        merged `$limit`s and `$match`es, and a `$sort` after the `$limit`,
        with a `$group` or none; since 2026-12-14 too a `$sort` on `m`
        ahead of the `$match`, read through the default index, a `$sort` on
        `m` or `v` between the `$match` and the `$limit`, a `$skip` beside
        the `$limit` (the optimizer swaps `[$skip s, $limit n]` into
        `[$limit s+n, $skip s]`), a `$sort` on `t` behind the `$limit`
        ahead of a `$group`, and a `$match` behind the `$limit` that reads
        a field a `$set` wrote; since 2026-12-16 a `$sort` on `m`, either
        way, ahead of a `$match` with no `$group` (the classic cursor
        stage's buffers of 32, 64, 128 buckets: 32 of 300 under a `$limit`
        of 7, 96 for 100, the whole result 300) and ahead of a `$group` with
        no `$limit` (300)). Still not read as mongod reads it
        (measured 2026-12-16), and printing NO count, never a wrong one
        (`test_a_time_series_read_it_does_not_model_prints_no_count_rather_
        than_a_wrong_one`), among them a `$group` behind a `$skip` and a
        `$limit` that stand behind a `$set` beside a `$match` on
        measurements, which mongod swaps into a `$limit` of the sum behind
        the `$set` and runs in the slot-based engine (16 of 300; gap test
        `test_a_time_series_group_behind_a_skip_and_a_limit_after_a_set_
        counts_the_slot_based_rows`). (Closed 2026-12-16: a `$group` or
        `$count` behind a `$limit` that stands behind a `$set` or `$unset`,
        ahead of it or not, over the default index's rows or none, either
        direction: the classic buffers of 32, 64, ... buckets the `$limit`
        ends, 32 of 300 for a `$limit` of 7, 96 for 100, and 7 was counted
        where no `$match` stood ahead of the `$set`
        (`test_a_time_series_group_behind_a_limit_after_a_set_counts_the_
        classic_buffers`).)
        (Closed 2026-12-16: a `$set` or `$unset` or `$addFields` ahead of a
        `$limit` beside a `$match` on measurements, behind a `$sort` on `m`
        either way, with an inclusion or exclusion `$project` behind it or
        ahead of the `$limit`: mongod reads the classic buffers of 32, 64, ...
        buckets (32 of 300 for a `$limit` of 7, 96 for 100, every bucket when
        the limit is never reached), as with no `$project`; two `$match`es
        ahead of the `$set` likewise
        (`test_a_time_series_set_ahead_of_a_limit_counts_the_classic_buffers`).)
        (Closed 2026-12-16: a scan of the default index within the bounds a
        filter on `m` gives it, behind a descending `$sort` on `m`, is read
        from the end of its bounds, as mongod's is: two `$match`es and a
        `$set` behind a descending sort read 32 of 300 buckets for a
        `$limit` of 1, where this server read from the start and counted 96
        (`test_a_time_series_read_behind_a_descending_meta_sort_within_
        bounds_counts_from_their_end`).)
        (Closed 2026-12-16: a `$match` that is an `$or` of the meta field and
        measurements behind a `$sort` on `m`, either direction, which reads
        the default index from its end for `-1`, and a `$set` ahead of the
        `$limit` with an inclusion `$project` after it, `classic` as mongod
        runs it; and a `$sort` on
        `m` ahead of a `$match` on measurements, a `$limit` and an inclusion
        `$project`, read by the slot-based engine's buffers of 32, 64, ... rows
        (16 of 300 buckets for a `$limit` of 7, 48 for 70, 112 for a first batch
        of 101), and an exclusion `$project` in the classic buffers of 32
        buckets, with no `hasSortStage` and mongod's `planSummary`
        (`..._reads_its_rows_in_buffers`).) (Closed 2026-12-16: a `$sort` on `m` ahead of an inclusion
        `$project` (96 then 204 as a bare sort, 51 then 249 beside a `$match`
        on measurements, which the optimizer moves ahead of the `$project`)
        and ahead of a `$match` that names the meta field too (the default
        index within the bounds on `m`: 50 keys for `m < 50`, 32 under a
        `$limit` of 7).) (Closed 2026-12-16: a second
        `$sort` after the `$match`, which reads the index whole, 300 keys and
        300 documents -- the leading `$sort` on the meta field is no longer
        erased as a plain collection's is, and no bounded sort is read
        behind it -- and a bare `$sort {m}`, in buffers of 32 and 64 buckets,
        96 for a first batch of 101, with a `$set`, `$unset` or `$skip` behind
        it.) Which buckets the first rows come from is
        mongod's insert order, a hash table's: the buckets of `v` 0 and 1
        are among the first 11 or not, so `{v: {$gte: 2}}` reads 11
        buckets on most runs and 12 on some, and a `$match` that drops rows
        of the first buckets reads 16 or 17. This server reads its own
        insert order, so its count for such a filter is one mongod can
        print, not the one it usually does.
      (A `$text` read is out of scope with text search, §4.)
      Measured 2026-11-30.
      Backlog-ID: RM-363
      Verify: none -- the skip and limit shape is closed (2026-12-16); what is left is a `$text` read, out of scope with text search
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
  bind option is given. Since 2026-12-01 it writes `Listening on` (23015)
  on `listener` for each address, the Unix socket first. mongod writes
  about fifty more there that this server does not: the spill engine's
  shutdown
  lines (10158003, 10158006, 10158007), and FTDC lines (the oplog
  visibility thread's 12035900 on a new set is written since 2026-12-16,
  as a restart's is since 2026-12-07); nor the
  other lines mongod writes on `ReplCoord-0` as a new set is initiated: since
  2026-12-09 it writes 6015317 (`ConfigInitiating` before the FCV lines,
  `ConfigSteady` after), 21357 and 21251, and since 2026-12-16 the config in
  use (21392), 21393, the state transitions (21358) through `SECONDARY` and
  the election to `PRIMARY` (`diagnostics::initiate_election_lines`, on
  `ReplCoord-0`; mongod's `ReplCoord-N` are the workers of a thread pool
  (r8.2.11 `makeThreadPool`), so which one runs a step is a race, `-1` in
  some runs, and the tests accept any), and since 2026-12-16 the oplog's creation, its visibility thread and
  markers (12035900, 10621000, 7393203, 22382, 10621110),
  `local.system.replset`'s, `admin.system.version`'s and
  `local.replset.initialSyncId`'s creation (20320, 20345), the first
  stable checkpoint (5872101, 5872100, 22310) and the lines after it
  (9036000, 7080100, 6608200, 10296101), the kill thread's start and stop
  (21343, 21344) and what `OplogApplier-0` writes after the election (the
  term-raising reconfig, the step up's collections and their oplog entries
  and 21331). Not written: the kill thread's `State transition ops
  metrics` (21340): its `totalOpsRunning` counts the operations running on
  every client when the step up stops it, 4 in each of five initiations
  of a mongod 8.2.11 set (3 at a restart: the initiating command and three
  threads of mongod's own), and this server keeps no operation for those
  threads; `Skip closing connection` (22991, one for each open connection
  in the order mongod's session manager holds them: 3, 1, 2 for
  connections 1, 2 and 3), and the engine's own `WiredTiger message`s
  (22430) between those lines (gap test
  `test_a_new_sets_kill_op_thread_counts_the_operations_running`; re-measured
  2026-12-16: an idle 8.2.11 set lists 46 clients in `currentOp` `$all`, about
  ten of which hold an operation context, and 4 is the number of them live at
  the step up, a count that follows the start order of mongod's threads, so a
  constant would be a stand-in: declined);
  a restart's step up writes none of these (the one measured, 2026-12-16,
  counted 3 operations running and raised the config's term to 3)
  (measured 2026-10-24,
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
  Verify: tests/backlog/test_rm_305_initiate_lines.py::test_a_new_sets_kill_op_thread_counts_the_operations_running
  (The restart's 12035900 is pinned by tests/backlog/test_rm_001_028.py::test_a_restart_says_the_oplog_visibility_thread_starts, and 6015317, 21357 and 21251 by test_initiating_a_set_writes_mongods_repl_coord_lines, both fixed; the gap test above covers 21392, 21393 and 21358; the shutdown lines have none yet; the step up's, the markers' and checkpoint's and the kill thread's start and stop are pinned by the other tests of that file, fixed.)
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


### 7.086 The Rust MongoDB server, audited -- 2026-10-20

An audit of the command, expression and wire layers, each finding reproduced
against mongod 8.2.11 (standalone, or a one-member replica set where it
needs sessions) with a `secantusd-mdb` built from tree `af2629ec`. The gap
tests are in `tests/backlog/test_rm_found_2026_10_20b.py` and ask mongod
live. Not filed here: `$rankFusion` / `$score` / `$scoreFusion` (RM-198),
`j: true` durability (RM-186).

- **Scope decision — a snapshot read at a past time needs a store whose
  data tables are not logged** (Joe, 2026-10-25). WiredTiger keeps no
  history for a logged table, so a store created with `--data-logged`, or by
  the PostgreSQL server, refuses `atClusterTime` before the newest time with
  246 SnapshotUnavailable, by name, rather than answer as of now; without
  `atClusterTime` it reads the latest data, which is correct. `secantusd-mdb`
  creates its stores the other way, mongod's (RM-210).
- [ ] **An upsert's field order: the extra seed draw mongod makes now and
      then, and the commands whose draws are unmeasured.** Since 2026-12-10
      (Joe's decision, 2026-12-09: model mongod's mechanism) the server
      draws absl's per-table seeds as mongod's connection thread does
      (`secantus_commands::seed_model`, `secantus_core::absl_hash`
      `begin_command` / `end_command`). Measured on mongod 8.2.11 (macOS
      arm64) with a dylib re-signed copy (`get-task-allow`) whose helper,
      called from an lldb breakpoint on `recvmsg` / `sendmsg`, read the
      `NextSeed` TLS counter on the connection thread: draws per command
      are `update` that inserts 4 (equality table the 4th; replaying the
      port over 383 upserts reproduces mongod's orders 383 of 383), `update`
      without an insert 2, `delete` 2, `aggregate` 3, `findAndModify` 4,
      `find` one per filter field plus 2 with a projection or 1 with a limit,
      `ping` / `hello` / `count` / `distinct` 0. Left open: (1) mongod draws
      one more during an `update` about 1 in 25 times on a warm connection,
      far more in its first operations; not slow-op logging (it persists
      with `slowms` 100000), cause unidentified; (2) the draws of every
      command not listed (`insert`, `createIndexes`, `drop`, `create`,
      `listCollections`, a `getMore` ...) are counted as none, and `insert`
      and `create` measured 0-1 and 1-5 depending on state; (3) Linux mongod
      is the exemplar build and was not measured: its draws and group width
      (16, modelled) may differ, and a stripped Linux binary has no symbol to
      read the counter from, so a CI-side probe needs a debug-symbol build.
      Verify: none -- the extra draw is random on mongod, and the other counts are measurements to extend, not a failing assertion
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
- [ ] **An `$in` list under a collation is not sorted and de-duplicated by
      the collator.** mongod 8.2.11 sorts the list of a query under a
      collation by the collator and keeps the first of the members it calls
      equal: `{s: {$in: ["x", "X"]}}` at strength 2 is `{s: {$eq: "x"}}` in
      the `parsedQuery` and the plan's filter, `["b", "a", "A"]` is `["a",
      "b"]`, and a list of documents or arrays holding strings is ordered
      by the collator too. This server keeps the command's order and every
      member, so a `find`'s `parsedQuery`, its query hashes and its
      `$lookup` plan text differ; a `$lookup` under a collation behind such
      a list is left classic (`filter.rs`'s `collatable`) rather than
      built from a list mongod does not hold. Found 2026-12-17 working
      RM-1087.
      Verify: tests/backlog/test_rm_1087_collated_lookup.py::test_a_collated_in_list_is_sorted_and_deduplicated_by_the_collator, tests/backlog/test_rm_1087_collated_lookup.py::test_a_lookup_behind_a_collated_in_list_of_strings_is_explained_as_sbe
      Backlog-ID: RM-10070
- [ ] **A collated index's bounds for `$lt: ""` and `$lte: ""`.** mongod
      8.2.11 scans `{s: {$lt: ""}}` over a collated index from the string
      bracket's start, the empty collation key
      (`[CollationKey(0x), CollationKey(0x01))`), and `$lte: ""` to the
      key of the empty string, `0x01`; `$gte: ""` starts at `0x01`. This
      server bounds `$lt: ""` by nothing and prints `$lte: ""` as the one
      point, because a bound of the empty string does not say whether it is
      the bracket's start or a value. Found 2026-12-17 working RM-1087.
      Verify: tests/backlog/test_rm_1087_collated_lookup.py::test_a_collated_index_bounds_the_empty_string_as_the_empty_collation_key
      Backlog-ID: RM-10071
- [ ] **A `$lookup` behind an `$expr`, a merged `$or` or a quoted string is
      explained as a classic stage.** mongod 8.2.11 runs a `$lookup` in
      SBE behind a `$match` of an `$expr` (`{$eq: ["$s", "X1"]}`,
      `{$gt: ["$a", 1]}`), of an `$or` its optimizer merges into one
      field's `$in`, or of a string holding a quote or a backslash, which
      the plan prints as written; this server's filter builder takes none of
      them, with or without a collation. Found 2026-12-17 working RM-1087.
      Verify: tests/backlog/test_rm_1087_collated_lookup.py::test_a_lookup_behind_an_expr_or_merged_or_quoted_match_is_explained_as_sbe
      Backlog-ID: RM-10072
- [ ] **A `$lookup` behind an index seek and a `$sort` is explained as a
      classic stage.** mongod 8.2.11 runs a `$lookup` in SBE behind a query
      an index serves and a sort on another key, on a dotted key, or on a
      collated index's key when the query has no collation (and, under the
      command's collation, a sort the collated index does not serve); this
      server builds the sort over a collection scan and over an index scan
      that serves it, and leaves these classic (`find.rs`'s `sorted_for`
      declines a seek that does not carry the sort's fields). Found
      2026-12-17 working RM-1087.
      Verify: tests/backlog/test_rm_1087_collated_lookup.py::test_a_lookup_behind_an_index_seek_and_a_sort_is_explained_as_sbe
      Backlog-ID: RM-10073
- [ ] **A `$lookup` beside some other pushed stages is explained as a classic
      stage.** mongod 8.2.11 runs a `$lookup` in SBE beside stages this
      server still explains as a classic `$cursor` and `$lookup`. Built since
      2026-12-17 (`tests/mongod_live/test_lookup_beside_pushed_stages.py`):
      a classic `$sort` behind the join on the `as` field or a path in it
      (the first stage after the join, behind a query that sorts nothing;
      the `$skip`, `$match`, `$addFields`, `$unset` and `$group` after it,
      or a final `$project`, keep the join in SBE, its scan projected to the
      fields they read), whose `totalDataSizeSortedBytesEstimate` counts the
      join's documents as SBE built them (`docstore::sbe_built_over`, the
      storage a `$lookup` hands on); a `$replaceRoot` or `$replaceWith`
      after the join (the scan projected to the local field); a `$group`
      then a `$sort` on the groups; an `ixscan_generic` of any length (its
      bounds string cut to 160 characters and `"...`, `print.rs`'s
      `shown_bounds`); a `PROJECTION_COVERED` in front
      (`find::covered_under`), with no skip, limit or key filter; a blocking
      `SORT` over a `FETCH` in front (descending, with a limit, a left-over
      filter, several or dotted keys, a projection, an `$in`); a `$group` of `$$ROOT` in front of the join.
      Built since 2026-12-13:
      a `$group` in front of the one `$lookup` (the join reads the groups,
      `newObj`s), a `$group` on the `as` field of one join (the projection
      under the join is asked for the field it does not keep, so the plan's
      Nothing slot is taken before the projection's own), a `$group` then a
      `$limit`, and a `$skip` or `$limit` before a `$count`. Built since
      2026-12-14: a `$group` on the `as` field of two joins, and on a
      dotted `as` (the `as` field reads `nothing` unless a sort sits
      between; each join binds its own `as` field's read).
      Built since 2026-12-09: a `$group` on any top-level fields (the scan
      reads them, sorted; each join's object has them read by `getField`
      in one project; not behind a sort). Built since 2026-12-07: a `$group` on the local field (or a constant)
      or a `$count` as the last stage pushed (`group.rs`'s `after`: a
      `getField` of the joined object at the join's node, no sort, seek or
      collation). Built since 2026-11-30: a
      `$project` in front that keeps or computes fields (`find.rs`'s
      projections; not under a collation), an exclusion in front (taken
      into the query, and so in SBE, only when the stages after it read the
      whole document: `deps.rs`'s `takes_exclusion`; a stage it does not
      model keeps the `$lookup` classic), a dotted `as`, a `$project` after it (since 2026-12-07: a projection of
      the fields it reads, plus the local field, under the join, the
      `$project` classic; behind a sort and a `$limit` in front it stays
      classic here), and a query a plain index on top-level fields serves
      (single-field, compound or multikey, its sort too, forward or
      backward). Measured 2026-11-30,
      for the rest: an exclusion before a `$group` that reads `$$ROOT` is
      taken too, a `GROUP` over its projection; a
      `$group` in front hands on a `newObj` (not `newBsonObj`); a `$group`
      after puts `newBsonObj` of the fields it reads, from scan field
      slots, under the join and reads its keys with `getField` over the
      joined object. Found 2026-11-26 working RM-683.
      Still classic here, each measured against mongod 8.2.11 on
      2026-12-17 (the join's plan text for them is built; what is missing
      is named):
      - a `$sort` on the `as` field under a `$limit`: mongod's top-k sorter
        counts its bytes after comparing the keys, which grows the cache of
        each key document it keeps (128 bytes each, descending; an
        ascending sort kept the empty arrays, which has none), so
        `totalDataSizeSortedBytesEstimate` is not the sum at insertion;
      - a `$sort` behind an `$addFields` or `$set`, or behind a `$sort` in
        front, or a second `$sort`: the streaming stage between splits the
        run, so the carried storage of the join's documents
        (`run_segmented`) is lost and the sort's bytes come out of a plain
        document (270 bytes against 958 for forty documents); a `$sort`
        behind a `$sort` in front is 85 bytes a document short for a reason
        not found;
      - a blocking `SORT` over a `FETCH` in front paged with both a skip
        and a limit: mongod's slot order and one line's spacing differ
        from this server's on arm64 and on Linux alike;
      - a `$project` of a path behind a `$sort` (a `PROJECTION_DEFAULT` over
        the `SORT` in mongod; `shape.rs` leaves it to the pipeline);
      - a covered projection in front with a skip, a limit or a stage
        after the join (`$limit`, `$group`), and a `$group` after a blocking
        sort over a `FETCH`, a `$group` of expressions in front of the join
        (`{$sum: {$add: ...}}`), and a `$group` after a `$sort` after the
        join: not built;
      - the executionStats of a classic `$lookup` stage behind a stage that
        is not pushed (`$unwind` absorbed into it, `$addFields` or `$sample`
        before it): mongod reports `collectionScans`, `indexesUsed`,
        `totalDocsExamined` (outer documents times foreign ones) and
        `totalKeysExamined`, which this server's stage leaves out.
      Verify: none -- the shapes left are listed above with what each
      lacks: a gap test for one needs the model of mongod's sort memory
      (the cache a key comparison grows) or of a storage carried across a
      streaming stage first
      Backlog-ID: RM-827
- [ ] **`currentOp` lists no internal threads, a transaction's `snapshot` read timestamp, or a running `find`'s yields.** Since
      2026-10-20 a registry of running operations stands behind
      `currentOp`, `$currentOp` (with `idleCursors`) and `killOp`, and since
      2026-12-06 its rows carry mongod 8.2.11's `currentOpTime`, `lsid`,
      `planSummary`, `queryFramework`, `numYields`, `locks`,
      `waitingForLock` and `lockStats`, and an idle cursor's its dates,
      counts and `originatingCommand`. Since 2026-12-07 a session idle in an
      open transaction is an `idleSession` row with all of mongod's fields
      (its last connection, and a `transaction` block with its active and
      inactive times and its `readConcern`). Since 2026-12-09 a command's
      row has `numInterruptChecks` (live, the count its slow-query line
      prints; mongod's own count of a slow `$expr` filter ran ~20x higher)
      and `queryShapeHash`; since 2026-12-13 a running `getMore`'s `cursor`
      block has the cursor's dates, counts and `originatingCommand`; since
      2026-12-15 a row has `effectiveUsers` (the users its client
      authenticated, after `currentOpTime`) and `$currentOp` without
      `allUsers`, and `currentOp` with `$ownOps`, list the caller's
      operations only, as mongod's `isCoauthorizedWith` decides
      (`test_current_op_lists_the_operations_of_the_callers_users`). Since
      2026-12-15 too, with `--auth` on, an idle cursor is listed to the
      user who opened it and an idle session to the user its `uid` digests
      (`CursorManager::getIdleCursors`, `makeSessionFilterForAuthenticatedUsers`;
      `test_idle_cursors_and_sessions_are_listed_to_their_own_users`); a
      running row's `numYields` is the yields made so far and it has
      `delinquencyInfo` once an execution ticket was held past
      `delinquentAcquisitionIntervalMillis`, right after `numYields`, as
      `CurOp::reportState` prints it
      (`test_a_running_writes_row_counts_its_yields_and_delinquency`); and a
      `majority` transaction's `readTimestamp` is `Timestamp(0, 0)` as
      `local`'s (`_setReadSnapshot` reads both at `kNoTimestamp`;
      `test_a_majority_transactions_read_timestamp_is_zero`). Open:
      - a running `find` over a slow filter counts its yields after the
        filter work, not as it goes: measured 2026-12-15 with
        `internalQueryExecYieldIterations: 1` and five 0.4 s documents, mongod's
        row went `numYields` 1, 2, 3, 4, 4, 5 with `delinquencyInfo` from
        the second sample (`totalDelinquentAcquisitions` 1 to 4), this
        server's stayed `numYields: 0` with no `delinquencyInfo` until the
        command ended (an `update` of the same documents counts live, one
        yield behind mongod's: its first yield is before the first
        document there);
      - a running `update`'s row has `planSummary` on mongod 8.2.11 and no
        `numInterruptChecks` (measured 2026-12-15, a four-document
        collection scan); this server's has the count and no plan;
      - `currentOp` lists no mongod internal threads. DECLINED, measured
        2026-12-15 on a one-member set (macOS arm64): `$currentOp: {}` lists
        four besides the connections, `NoopWriter`, `OplogApplier-0`,
        `Checkpointer` and `JournalFlusher`, each with a full row whose
        counters are the thread's own live work (the flusher's
        `numInterruptChecks` 1992 and 332 execution admissions on a
        near-idle set); with `allUsers`, `idleConnections`, `idleSessions`
        and `idleCursors` it lists 46 rows, 36 of them bare four-field rows
        named for mongod's threads (`ReplCoord-1`, `SyncSourceFeedback`,
        `QueryAnalysisWriter-1`, `OCSPManagerHTTP-0`, `ftdc`, `TTLMonitor`,
        ...). This server's threads are not those, and their counters would
        be a stand-in, so none is listed;
      - an `idleSession` row's `readTimestamp` of a `snapshot` transaction
        is absent. DECLINED: mongod lists the all-durable timestamp it
        opened the snapshot at (`kAllDurableSnapshot`, measured
        `Timestamp(1797371021, 3)`, the oplog's last entry in `hello.lastWrite`), or the
        `atClusterTime` it was given; this server begins a transaction's
        WiredTiger snapshot at its first statement with no read timestamp,
        and a clock read beside it would not name the snapshot's contents
        exactly (a write committing between the two).
      Backlog-ID: RM-216
      Verify: none -- what is left is a running `find`'s yields, which no row-shape test separates from the executor's yield model, a running `update`'s `planSummary`, two measured declines (the internal threads' rows, a `snapshot` transaction's read timestamp)
- [ ] **A queued `dbCheck` run counts no interrupt check; `applyOps` does not import a collection.**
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
        mongod's batch by batch (RM-216 has the other operations' rows),
        and so since 2026-12-07 is a batch's `numInterruptChecks` under each
        write concern, and since 2026-12-09 a queued run's. mongod's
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
      Verify: none -- each part left was seen once, waits on a decision, or has no mongod answer to assert
      Backlog-ID: RM-688
- **Scope decision — FTDC has no `tcmalloc` section, which Linux mongod's
  has** (Joe, 2026-12-01: keep mimalloc; this was RM-690). The section is
  the counters of the allocator mongod links (`allocator:
  "tcmalloc-google"`, 8.2.11, Linux arm64). This server runs mimalloc, as
  its `buildInfo` says, so it has none of them to report, and filling the
  section from mimalloc's numbers would be a stand-in. Linking Google's
  tcmalloc was measured first, at `d15d85668` with `tcmalloc-better`
  0.1.19: 9 counted trials of each allocator, 100,000 documents, on a WSL2
  laptop. The median of each trial's ratio to mimalloc in server CPU was
  1.29 for an index build, 1.24 for `$group`, 1.23 for filtered scans, 1.22
  for updates, 1.10 for plain scans and 1.09 for bulk inserts. Eight
  clients' reads and writes showed no clear difference, and peak memory was
  1.05. Not covered: a PGO build, a dedicated Linux server, mongod's own
  tcmalloc version and settings, and tcmalloc's background memory release,
  so its higher memory after the work (2.8 times) says nothing.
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
      field, a constant or an `$add` of fields and numbers (since
      2026-12-07 a `$multiply` too), since
      2026-11-30 beside fields and paths it keeps, and since 2026-11-30 a
      projection the index covers (`PROJECTION_COVERED` over the `IXSCAN`,
      no `seek`), with a skip, a limit or a sort the index gives, and
      since 2026-12-07 one computing fields from key fields
      (`PROJECTION_DEFAULT`, `newBsonObj` of the key's slots), and since
      2026-12-09 one with a `$mod` the `IXSCAN` checks on its keys (a
      `filter` over the `ixseek` on the key field's slot, no `traverseF`)
      (`explain/sbe/find.rs`). Also not
      built: any other key filter over a covered `IXSCAN`, or one on a key
      field the projection does not read (unmeasured); an `ixscan_generic`
      over the bounds of two or more fields, covering or fetching, is built
      since 2026-12-14 (`explain/sbe/bounds_checker.rs` ports mongod's
      `IndexBoundsChecker::checkKey` and the generic scan's seek and skip
      counting; forward or backward, with a skip, a limit, a sort the index
      gives and a key filter); a blocking sort over a covered projection is
      built since 2026-12-14 (`SORT` over `PROJECTION_COVERED` when the
      projection keeps the keys and there is no limit, its keys
      `getSortKeyAsc` of the key fields' slots, carrying the object; with a
      limit or a dropped key the projection over the `SORT` of
      `buildSortCovered`, each key's slot `?: null`; plain fields only, and
      not a skip with a limit, whose two slots mongod numbers by platform).
      A sort over the points of an `$in` under a projection is built since
      2026-12-14 (an `smerge` of an `ixseek` per point); a hinted find is
      built since 2026-12-14, a `$natural: -1` hint or sort (the `scan`
      read backward, its first flag `false`) since 2026-12-18; an index on
      a path, alone or in a compound key, is fetched through since
      2026-12-18 (`find_fetch_seek`: the keys of `d.e` are read as a
      top-level field's); an `ixscan_generic` prints a plain index's string
      bound as `CollationKey(0x<hex>)` since 2026-12-18. Still not built
      (each filed with its own gap test where measured 2026-12-18 against
      mongod 8.2.11 on macOS arm64): a sort of index keys below the fetch
      (RM-10074), two sort keys under one root field (RM-10075), a covered
      projection of a path (RM-10076), a computed field under a sort that
      orders by it (RM-10077), a key filter on an unread key field
      (RM-10078), a regex with no prefix or with options over an
      `ixscan_generic` (RM-10079), a bound string written escaped and uncut (RM-10080); the skip-with-limit slot order mongod
      numbers by platform stays declined (Linux x86-64 is the exemplar and
      is not measurable here). For an `aggregate` (RM-542) the `$addFields`
      after its query are built when they set new top-level fields to
      constants or one field path; an `aggregate` whose query is sorted or
      `$project`ed, or whose `$addFields` compute, is explained classic
      (its `queryHash` and `planCacheKey` are mongod's). Found 2026-11-10
      (RM-418).
      Verify: none -- what is left is the platform-numbered skip-with-limit slot order and the items above; each shape is built and compared one at a time against Linux mongod in CI; the shapes this item named are fixed and pinned by `test_rm_found_2026_11_10_rm418.py`
      Backlog-ID: RM-543
- [ ] **A `find` sorted on the keys of an index below its fetch is explained
      in the classic shape.** Under `queryFramework: "sbe"` mongod 8.2.11
      runs `find({x: {$gt: 1}}).sort({y: 1})` over an `x_1_y_1` index
      whose projection it does not cover as an `nlj` whose outer is a
      `sort` (`SORT` of type `default`) over an `ixseek` reading the sort
      key's slot (`project [s7 = (s2 ?: null)]`, the sort carrying the
      record id, the key slot and the scan's other slots), and whose inner
      is the fetch's `limit 1` / `seek`; a limit adds the sort's limit
      slot. This server builds the covered sort (`buildSortCovered`) and
      the fetched `find`, not the two together.
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_sort_of_keys_below_a_fetch
      Backlog-ID: RM-10074
- [ ] **A `find` sorted on two keys under one root field is explained in
      the classic shape.** `sort({"d.e": 1, "d.f": 1})` is, in mongod
      8.2.11's SBE plan, one `project [s3 = generateSortKey(SortSpec({"d.e"
      : 1, "d.f" : 1}), s1)]` under the `sort` (no parallel-arrays check:
      the function does it), the scan reading only the filter's fields; with
      a limit it is `generateCheapSortKey` and a `sortKeyComponentVectorGetElement`
      per key, the sort over those slots with the limit's slot after them;
      a skip is a `limitskip none` over the sort and a projection a
      `makeBsonObj` over it. Three keys, two of them under one root, are the
      same form. This server declines two keys under one root.
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_two_sort_keys_under_one_root
      Backlog-ID: RM-10075
- [ ] **A covered projection of a path, or a sorted projection of paths, is
      explained in the classic shape.** An `{_id: 0, "d.e": 1}` projection
      an index on `d.e` covers is a `PROJECTION_DEFAULT` over an `ixseek`
      whose `makeBsonObj(MakeObjSpec([d = MakeObj([e = Add(0)], Closed)],
      Closed, NewObj, 0), null, s2)` builds the nested object; a blocking
      sort with a projection of paths keeping a sort key or one field is
      likewise built by mongod 8.2.11. This server's covered and sorted
      builders decline a nested projection.
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_covered_and_sorted_projections_of_paths
      Backlog-ID: RM-10076
- [ ] **A computed field under a sort that orders by it is explained in
      the classic shape.** `find({x: {$gt: 1}}, {w: {$add: ["$x", 1]}}).sort({w:
      1})` runs in SBE on mongod 8.2.11 (the sort key is the projection's
      computed field); this server builds the projection over a sort, not
      one under a sort that reads its result.
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_a_sort_on_a_computed_field
      Backlog-ID: RM-10077
- [ ] **A key filter on a key field the covering projection does not read
      is explained in the classic shape.** `find({x: {$gt: 1}, y: {$mod:
      [2, 0]}}, {_id: 0, x: 1})` over `x_1_y_1` is an `IXSCAN` mongod 8.2.11
      runs in SBE with a `filter` over the `ixseek` on `y`'s slot, though
      the projection reads `x` only; this server builds a key filter only
      on the fields it keeps.
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_a_key_filter_on_an_unread_field
      Backlog-ID: RM-10078
- [ ] **A regex with no literal prefix, or with options, over an index is
      explained in the classic shape.** `{y: {$regex: "b$"}}`, `"^"` and
      `{$regex: "^1", $options: "i"}` on the second field of an `x_1_y_1`
      index are `ixscan_generic`s mongod 8.2.11 prints as `[CollationKey(0x),
      {}), [/b$/, /b$/]` (an empty-prefix string bracket and the regex's
      own interval, `/^1/i` for an option); this server declines them.
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_a_regex_without_a_prefix_over_an_index
      Backlog-ID: RM-10079
- [ ] **A bound's string is written escaped, and is never cut short, in
      `explain`'s `indexBounds`.** mongod 8.2.11 writes it as
      `BSONElement::toString(false)` does (`Interval::toString`): the bytes
      between two quotes as they are, so `y: 'a"b'` is `["a"b", "a"b"]`, and
      one of 160 bytes or more is its first 150 followed by `...`; this
      server escapes `"`, `\` and the control characters
      (`bounds.rs::render_string`) and never cuts it. The same text is in
      the classic `IXSCAN` and under an `ixscan_generic`'s non-string
      bounds (a string inside an array or document).
      Verify: tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py::test_a_bounds_string_is_written_as_bson_element_to_string_writes_it
      Backlog-ID: RM-10080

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
  collection in. `freeSpaceTargetMB` and `dryRun` are WiredTiger 12's own,
  asked as mongod 8.2 asks them (`crates/secantus-storage/src/compact.rs`).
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
- [ ] **`top` does not list the namespaces the server reads itself.**
      mongod's `top` lists every namespace it has a record of, its own
      reads and writes included: on a fresh 8.2.11 replica set
      `local.oplog.rs`, `local.system.replset`, `config.system.sessions`,
      `config.transactions`, `admin.system.keys` and more (2026-12-05).
      Since RM-962 this server lists only what it has counted, and its
      internal accesses (the oplog, sessions, the replica-set config) are
      not counted, so none of them is listed. Nor are `<db>.$cmd.aggregate`
      or a time-series collection's buckets, which mongod counts as they are
      created. It needs each of these accesses counted where mongod counts
      it. Measured on a fresh 8.2.11 single-node replica set (2026-12-06):
      the oplog has 2 reads and 1 write at once and a read every second or
      so after (`readLock` alone); `config.transactions` the same, and one
      read (`queries`) more for each retryable write; `admin.system.keys`,
      `local.system.replset`, `local.replset.election`, `config.settings`,
      `config.image_collection`, `config.external_validation_keys` and five
      more from startup. A change stream's read of the oplog is counted
      since this item was trimmed (`tests/mongod_live/test_top_change_stream.py`),
      and so are the FTDC collector's reads of `local.oplog.rs`,
      `config.transactions` and `config.image_collection` -- the "read every
      second", two per sample (`tests/mongod_live/test_top_ftdc_reads.py`).
      So are the writes of `local.system.replset` as the server starts
      (`writeLock` alone: two at the initiation, one at each later start;
      `tests/backlog/test_rm_040_split.py::test_top_counts_the_replset_configs_startup_write`).
      So are `admin.system.keys` (the key manager, ported from r8.2.11:
      two keys inserted at an initiation, three reads at a restart; a fresh
      store counts the two inserts and the two reads every measured run
      made, as the reads of `config.external_validation_keys` there (five
      or six on mongod) depend on how long the initiation took; the
      restart's three are counted;
      `tests/mongod_live/test_signing_keys.py`), the writes of
      `local.replset.election`, the member's vote (two at the initiation,
      one at each start), and `config.system.sessions`: the logical session
      cache's two jobs, which run once as the process starts, and each
      `refreshLogicalSessionCacheNow`, `reapLogicalSessionCacheNow` and
      periodic run (a `listIndexes`, a `createIndexes` while the collection
      is missing, an update per session used and a remove per session
      ended, a query for open cursors' sessions, the reaper's read of
      `config.transactions`; `tests/backlog/test_rm_040_split.py::test_top_counts_the_session_caches_jobs`,
      `tests/mongod_live/test_top_sessions_startup.py`). A cursor's session
      is no longer refreshed with the sessions its commands used, as
      mongod's is not. So are the `config` collections a set's replication
      machinery reads as a member steps up (`config.settings` twice,
      `config.queryAnalyzers` and `config.user_writes_critical_sections`
      once, each a `queries`; a NEW set's sampler adds one `commands` each to
      `config.sampledQueries`, `config.sampledQueriesDiff` and
      `config.analyzeShardKeySplitPoints`, and `config.system.preimages` is
      listed with `total` alone; a restart counts the first three only, a
      standalone none; measured 2026-12-16, mongod 8.2.11 on macOS arm64,
      three new sets, two restarts;
      `tests/backlog/test_rm_040_split.py::test_top_lists_the_other_startup_namespaces`).
      Left: the startup reads of `config.transactions` (one `queries` on a
      new set, two at a restart, beside the reaper's) and of the oplog
      beyond the FTDC reads, whose counts move with the FTDC collector's
      timing (a test of them is a timing test: this server's differed by
      one or two from mongod's in one run); the session cache at a member's RESTART, where about
      half of mongod's starts load the set's configuration before the jobs
      run and count a second `listIndexes`, an update of a session record
      and the reaper's read (a race this server counts the invariant of: one
      `listIndexes`), and a standalone's first start, which also counts an
      update in some runs; a `collMod` of a sessions TTL index of another
      timeout, and the reaper's deletes of expired rows (30 minutes old),
      uncounted; plus `$cmd.aggregate` and the buckets. (Left from RM-962.)
      Verify: none -- the remainder is timing-dependent counts (FTDC reads, the session cache's restart race), which no deterministic test can pin
      Backlog-ID: RM-1082
- **Scope decision — `hostInfo`'s `mountInfo` leaves out mongod's
  uninitialised entry** (Joe, 2026-11-30; was part of RM-926). When a
  `/proc/self/mountinfo` line does not match mongod's pattern (a private
  mount, with no optional field, or an option with a space), mongod adds
  its record anyway, the numbers never set. Measured on 8.2.11, Ubuntu
  24.04 x86_64: one entry with every string empty, `major` 5, `minor` 0 and
  a `mountId` that differed on every start (721225776, -457801888,
  -1567626192). There is no value to match. Every other entry is mongod's
  (`tests/backlog/test_rm_926_host_info_linux.py::test_extra_is_mongods`).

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
- **Not a divergence: which half of a range pushed into an `$or`'s
  branches bounds a multikey field** (was RM-908, withdrawn 2026-11-30).
  With arrays in `c`, for `{$or: [{a: 3}, {b: 5}], c: {$gt: 1, $lt: 5}}`
  over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1`, mongod 8.2.11 itself gives
  two answers on the same data: in 32 runs it cached `c` over `(1, inf]`
  23 times and over `[-inf, 5)` (with `a_1`) 9 times. This server always
  gives the second. Repeat such a comparison before filing it.
- [ ] **An `AND_SORTED` `$or` branch is placed and sized unlike mongod's.**
      The lockstep order of branch combinations was fixed on 2026-12-07
      (`plan::or_lockstep_order`). What remains, from the 2026-11-29
      measurements: mongod puts an `AND_SORTED` branch elsewhere among the
      `OR`'s inputs, and gave `OR(b_1, c_1)` where this server has
      `OR(b_1, b_1, c_1)` (the query was not recorded). Once such a plan
      can win, its entry needs a size: `or_tags` takes only a branch read
      by one index scan (mongod, with intersections forced: 9862 for
      `{$or: [{a: 3, b: 5}, {c: 5}], d: null}` over `a_1`, `b_1` and `c_1`,
      macOS arm64). mongod caches an `AND_SORTED` at the root only under
      `internalQueryForceIntersectionPlans` (5174 for `{a: 3, b: 5}`), a
      parameter this server does not have: in 60 random collections none
      won at the root, and with the lockstep order `{$or: [{a: 3, b: 5},
      {b: 2, c: 1}], e: null}` picks mongod's winner and size (24947).
      Verify: none -- every remaining case needs
      `internalQueryForceIntersectionPlans` to make an `AND_SORTED` win,
      and the `OR(b_1, b_1, c_1)` query was not recorded; a session that
      finds one naturally winning writes its gap test.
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
      WiredTiger's per-session statistics; not `numInterruptChecks` (RM-1101, RM-1103, RM-1104)
      or the three delinquency counters (mongod's execution admission
      control, RM-355), which since 2026-11-09 each operation's execution
      admission context counts (`AdmissionContext::delinquent_acquisitions`
      and the two delinquency totals).
      **Decided 2026-10-16 (Joe):** leave it open; no stand-in values. Build
      it when those mechanisms exist.
      **Reaffirmed (Joe, 2026-12-09): keep that decision.** No `metrics`
      document until RM-355 and the interrupt checks (RM-1101 to RM-1104,
      RM-360 split) count faithfully.
      Blocked (checked 2026-12-10): waits on RM-355 (execution admission
      control) and the interrupt-check items RM-1101 to RM-1104 (RM-360 split,
      2026-12-09), per the decision above; all are still open in part.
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
      is, or the `$group` a `$sortByCount` expands into (since
      2026-12-09), over a forward collection scan with no sort, projection, hint or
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
      classic `$cursor` / `stages` shape: any other filter (an `$elemMatch`
      other than the value form over comparisons on one field, which is
      built since 2026-12-07: on a dotted path, measured 2026-12-07,
      `traverseF(s3, lambda(l4.0) { ... in ((isArray(l5.0) &&
      traverseF(l5.0, lambda(l6.0) { ... }, false)) ?: false) ...`; the
      value form over `$in` or `$eq: null`; the object form's lambda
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
      that reads top-level fields is built since 2026-12-14, over a single
      field or index bounds of several; since 2026-12-14 also a group over
      an index that holds every field it reads, the dependency projection a
      `PROJECTION_COVERED` over the `IXSCAN` whose `ixseek` reads those key
      fields (a compound index after a range on its first field, a
      `$bucket` over its own indexed field), and under a `FETCH` a dotted
      key (`traverseP` over the field's slot) and a `$$ROOT` key (the
      group is no `COUNT_SCAN`); a group with no accumulator after an `$in` or
      on a descending index is planned as mongod plans it since 2026-12-14
      (a `DISTINCT_SCAN` only when every index field before the key is a
      point); the single-interval `FETCH` under one that reads
      none is built since 2026-11-27, RM-695; the `COUNT_SCAN` of a single-field
      index under a group that reads no field is built since 2026-11-14,
      RM-072), a skip or limit with a group that reads a dotted path (its
      projection is a `PROJECTION_DEFAULT`, a `makeBsonObj` stage) or
      `_id`,
      a `$bucket` over an expression other than an `$add` or a `$multiply`
      of fields and numbers (those are built since 2026-12-14,
      `group.rs`'s `compile_add` and `compile_mul`:
      `ExpressionAdd`'s fast path, a null or type check per field operand
      balanced as `makeBalancedTree` does, in `_id` of a `$group` too; one over a
      field or a path, with its `default` and `output`, is built since
      2026-12-13, its `$group` on a `$switch` compiled by `group.rs`'s
      `compile`, as is a `$switch` or `$cond` key whose cases compare a field
      with number or string constants, and a `$sortByCount` since
      2026-12-09; the `$sort` after either reports its memory since
      2026-12-13), any other
      accumulator or expression (the expression compiler of
      `gen_expression.cpp`), a group in front over an index or a
      projection (`$match` on an indexed field then a `$bucket` over it:
      `PROJECTION_COVERED` under the group), a collation (its env slot), and two or more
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
      The `$push: "$$ROOT"` group then `$sort` count (28,102 against 14,329
      sorted bytes) is fixed since 2026-12-14: a record read from storage is
      sized as classic `Value`s over its bytes (`docstore.rs`'s `Backed`).
      Backlog-ID: RM-071
      Verify: none -- the expression compiler (`sbe/gen_expression.rs`, 2026-12-14) lowers `$add`, `$multiply`, `$subtract`, `$abs`, comparisons and `$cond` as mongod's visitor does (`test_explain_of_a_bucket_over_another_expression_in_sbe`, fixed); the operators it does not lower are the open remainder and unprobed one by one
- [ ] **Most window functions over a sliding window count another function's
      memory.** A window that drops documents runs a removable function of its
      own size; this server has those of `$sum`, `$avg`, `$push`, `$min` /
      `$max`, `$stdDev*`, `$integral` and the covariances, and sizes the rest
      as a `$sum`. `maxFunctionMemoryUsageBytes` over `documents: [-1, 1]`
      and twelve documents, mongod 8.2.11 for Linux (Windows) against this
      server on Linux: `$addToSet` 256 (264) / 360, `$setUnion` 480 (488) /
      872, `$concatArrays` 744 (736) / 872, `$firstN` and `$lastN` 240 (272)
      / 1440, `$minN` and `$maxN` 264 (272) / 1440, `$top`, `$bottom` and
      their N forms 2436 (2420) / 1552 or 1608, `$median` 208 (240) / 1576,
      `$percentile` 240 (272) / 1728. The budget reads the same figure, so a
      low `internalDocumentSourceSetWindowFieldsMaxMemoryBytes` refuses other
      windows than mongod's. Also open: a `$stdDevPop` over one document is
      136 (168), not 488 (584), and a `$median` up to the current document
      440 (472), not 384 (392).
      Found 2026-12-17 working RM-10036.
      Verify: tests/backlog/test_rm_windows_memory_figures.py::test_a_sliding_window_counts_the_function_it_runs
      Backlog-ID: RM-10050
- [ ] **Some window stages cache other documents than mongod.**
      `maxTotalMemoryUsageBytes` over twelve `{_id, k, n, x}` documents,
      mongod 8.2.11 (Linux and Windows alike unless given): a `$linearFill`
      573, here 2292 (it keeps the whole partition); a `$first` or `$last`
      over `["unbounded", "current"]` 2292, here 382 (mongod keeps them all);
      a `$documentNumber` 1292 (1276 on Windows), here 1372 (1356), 40 bytes
      a document for the sort key.
      Found 2026-12-17 working RM-10036.
      Verify: tests/backlog/test_rm_windows_memory_figures.py::test_a_window_stage_counts_the_documents_it_caches
      Backlog-ID: RM-10051
- [ ] **A `$group`'s `$firstN` or `$lastN` with `n: 1` takes a literal array
      mongod refuses.** mongod 8.2.11 rewrites the accumulator to `$first` /
      `$last` as it optimizes the pipeline, and the rewritten one reads a
      literal array as an argument list: `{$group: {_id: null, r: {$firstN:
      {n: 1, input: [3, 1]}}}}` is 40237, "Failed to optimize pipeline ::
      caused by :: The $first accumulator is a unary operator". This server
      answers `[[3, 1]]`, and likewise for an array of paths, `["$x"]`. `n: 2` and
      `{$literal: [3, 1]}` answer on both.
      Found 2026-12-17 working RM-10047.
      Verify: tests/backlog/test_rm_tie_order_by_build.py::test_first_n_of_one_refuses_a_literal_array_in_a_group
      Backlog-ID: RM-10048

### 7.074 Change streams, command by command -- 2026-10-11

`tools/probes/change_stream_commands.py`, mongod 8.2.11 as a replica-set
member: 115 scenarios over a raw connection (what `$changeStream` accepts,
every event's shape, `getMore`, the invalidating operations, resuming by
`resumeAfter` / `startAfter` / `startAtOperationTime`, the three scopes,
pre-images, transactions), each on a database of its own. The Rust server
differs on none (re-measured 2026-11-09 after RM-454; 1 earlier that day, 2 on 2026-10-16, 5 before). The harness salts database names per run, because
mongod keeps the oplog of earlier runs and a stream started in the past
would see them. What is left:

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
Rust server differs on 1 (2026-11-11): `collStats`' index sizes, 0 while the indexes are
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
- **Scope decision — `mongod` 8.2.11 itself crashes on `{collMod: <a view>,
  cappedSize: 100}`** (the connection closes and the server is gone; this was
  RM-109). Not a gap in this server, which answers 72 `Collection must be
  capped.` Do not put that command in a probe that needs mongod to survive it.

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
  Checked 2026-12-16 (RM-115): `~/.gnupg/public-keys.d/.#lk0x000000092e408040.Joes-MacBook-Pro-2.local.17273` (1 Oct) is still there; it is Joe's
  home directory, not the repo's, so it was left alone.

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
  Checked 2026-12-16 (RM-116): the file passed 5 of 5 serially at 2-3 s each on the 12-core Mac; the hang needs the loaded `-n auto` run and is still unseen.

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

Since 2026-12-09 the MongoDB server's store has no dirty budget
(`StorageOptions::txn_dirty_budget`, Joe): WiredTiger's own rollback of the
oldest transaction under a stuck cache ends an oversized transaction, as on
mongod, and `txn_budget.rs` exercises it on demand with the budget off. The
PostgreSQL server's store keeps the budget.

### 7.1 Rust server performance and security review (2026-06-16)

**Deferred / not yet ported:**
- [ ] **Go gauge: CI runs ~1/5 of the local set** — CI weekly artifacts have
  always reported ~450 tests (e.g. 401/453 on 2026-06-08, 447/900 on
  2026-06-12) while local `invoke validate-go` runs ~4700 (the numbers the
  pre-2026-06-12 committed report carried). Suspects: the 30-minute
  `go test -timeout`, cold caches on runners (GitHub cache service 400s), or
  package discovery under `./internal/integration/...` differing on CI.
  Diagnose before trusting week-over-week go comparisons.
  Backlog-ID: RM-118
  Verify: none -- Go gauge CI test-count discrepancy
  Checked 2026-12-16 (RM-118): the weekly run of 2026-12-14 (49226875344, `go-rust-server`) reports 659 tests (`internal/integration` 617,
  `unified` 42) and finished cleanly, with no timeout or panic in its log: the gap to the local ~4,700 is in what `go test -json` reports on the runner, not a hang. Still undiagnosed; needs the runner's package list beside a local one.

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

## The WAL compressor: snappy is mongod's default and ours; zlib is faster on a slow disk with a compressible log (2026-08-21, measured 2026-12-17)

`secantusd-mdb` has journalled with `compressor=snappy`, mongod's default,
since the store moved to mongod's own layout (storage-model phase 1,
2026-11-19), and `--wiredTigerJournalCompressor none|snappy|zlib|zstd` picks
another (RM-10014). The 2026-08 text of this item (an uncompressed WAL, a
`zlib` figure taken under the zlib block compressor) is no longer true.

Measured 2026-12-17 (Joe's decision, 2026-11-16: benchmark first), 36 trials
on a `c-16` droplet with two `c-2` load clients, `secantusd-mdb` 0.5.3-beta.199
built from source at `8c5635d02` (tree `64b8a032`, fat LTO, no PGO), medians of
three passes, details and every trial in
`bench/results/mdb-droplet/2026-12-17-wal-compressor/`:

| workload (acknowledged after the journal sync) | none | snappy | zlib |
| --- | ---: | ---: | ---: |
| 8 KiB inserts, random payload, 8 writers, ops/s | 654 | 657 | 658 |
| 8 KiB inserts, random payload, 16 writers, ops/s | 778 | 793 | 770 |
| 8 KiB inserts, repeated payload, 16 writers, ops/s | 775 | 2,732 | 3,466 |
| 1 KiB insert/update, random payload, 16 writers, ops/s | 2,708 | 2,709 | 2,785 |

The default stays snappy: it is mongod's, and the run found no workload where
snappy loses to `none` or where zlib's lead holds on every payload. The run is
a slow-sync result, not a CPU one: that droplet completed 1,835 `fdatasync`
calls a second (the harness asks for 5,000 before it compares anything with
mongod) and the server's 16 vCPUs were idle, so what it shows is the bytes each
sync writes, not what a compressor costs in CPU.

- [ ] **Re-measure the log compressor on a droplet whose disk completes 5,000 or
  more `fdatasync` calls a second** (same driver, `bench/wal_compressor.py`;
  droplets of one size differ, so probe first and re-create until one passes),
  to learn whether zlib's 27% lead over snappy on a compressible log survives
  a fast sync, and what zlib's CPU costs there. A default other than snappy
  needs that result and Joe's decision, since mongod's is snappy.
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
  **Decided (Joe, 2026-12-15): the Windows lane stays weekly** (it took 36
  min on 2026-12-14). `windows-compile.yml` checks the MongoDB server's
  crates on Windows per PR instead (`tasks/plan-windows-mdb.md`, Decisions
  5 and 6). What is open here is the build cost alone.
  Backlog-ID: RM-137
  Verify: none -- CI/local WiredTiger build cost

## Windows coverage left open by `tasks/plan-windows-mdb.md` (2026-12-16)

- [ ] **No CI lane runs a Rust crate's own tests on Windows.** `cargo test`
  runs only in `test.yml`'s `rust` and `rust-storage` jobs, both
  `ubuntu-latest`. On Windows, `windows-compile.yml` runs `cargo check
  --all-targets` (the tests compile, nothing runs) and the weekly
  `storage-engine` cell runs the pytest suites against the binary and the
  wheel. So a crate test that fails on Windows is found by hand on a Windows
  machine or not at all: the plan found four `secantus-server` service unit
  tests failing there on main (paths joined with `\`, fixed on
  `win-service`), and `secantus-storage`'s kill tests did not even compile
  there (fixed on `win-portable-store`). What would close it: a `cargo test`
  step for the WiredTiger-linked crates (`secantus-storage`, the adapter,
  `secantusdb`, `secantus-server`) in the weekly Windows cell, which already
  builds WiredTiger and needs no new runner. Not in the per-PR gate without
  asking Joe: it would undo Decision 5's cost (the gate checks; it does not
  link or run).
  Verify: none -- a CI coverage gap, not a wrong answer
  Backlog-ID: RM-10041

- [ ] **The Windows service's answer to PRESHUTDOWN is untested.** `service
  install` registers the service with mongod's `PreshutdownTimeout` (600000
  ms), and the handler answers STOP and PRESHUTDOWN alike (STOP_PENDING, a
  30 s wait hint renewed every 15 s, then the server's own close), as
  mongod r8.2.11's `ntservice.cpp` does. CI's elevated cycle
  (`test_windows_service_serves_and_stops_cleanly`) sends STOP only; nothing
  delivers PRESHUTDOWN, which the SCM sends only when the machine shuts
  down. A shutdown that cut the close short would leave `mongod.lock` held
  and a store recovering from its journal at boot -- the path a database
  must get right. Checking it means shutting a Windows host down with the
  service running and reading the log and `mongod.lock` after the boot.
  Verify: none -- needs a real shutdown of a Windows host
  Backlog-ID: RM-10042

- [ ] **23 MongoDB regression tests cannot pass on Windows.** Of the
  `backlog_fixed` tests run there on 2026-12-17 against mongod 8.2.11 these
  are left, each traced to its cause. Two are the server's, both in
  `test_rm_219_diag_query_settings.py`: `getDiagnosticData` names its process
  `mongod` where mongod for Windows gives the path it was started by, and
  `diagnosticDataCollectionDirectoryPath` is `<dbpath>\diagnostic.data`
  where mongod's is `<dbpath>/diagnostic.data`. The others are the tests':
  - `Popen.terminate()` is a hard kill on Windows, so a test that means a
    clean stop gets exit code 1, a recovery line before the banner, a cache
    recovery has filled, or an oplog truncation recovery undoes
    (`test_rm_192_compact.py` 2, `test_rm_219_write_block.py`,
    `test_rm_029_056.py`, `test_rm_355_364.py`, `test_rm_737_archive_gap.py`).
    Stopped with the `shutdown` command, the last two answer as they should:
    `bytesRead` is there, and a restore across a gap is refused;
  - `SIGSTOP`, `SIGCONT` and `SIGKILL` do not exist (5 tests), nor `SIGABRT`
    as an exit status (`test_rm_1078_query_settings_abort.py`);
  - `0.0.0.0` is not an address to connect to (5, `test_rm_001_028.py`);
  - a shell script stands in for mongod (2,
    `test_rm_837_reference_never_ready.py`);
  - `mongod.lock` cannot be read while the server holds it
    (`test_rm_001_028.py`), and WiredTiger's message has its time and thread
    in another form than the test strips (`test_rm_found_rm732.py`).
  What would close it: one helper that stops a server cleanly on each
  platform, an `only_on` with its reason for the signal tests, and the two
  strings.
  Verify: none -- the tests named are `backlog_fixed` and pass on Linux; run them on Windows
  Backlog-ID: RM-10052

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

- [ ] **RM-711's regression test failed once on Linux CI (2026-12-07).**
  `tests/backlog/test_rm_bucket_catalog.py::test_idle_buckets_expire_past_the_memory_threshold`
  answered `expired: False` and `fewer_buckets_than_opened: False` where
  mongod expires idle buckets past the memory threshold, in the
  `mdb-binary (backlog)` job of gate run 47758767208 (RM-701's gate, a
  change to the time-series aggregate read path only; the test does no
  reads). The rerun of the next commit passed, and it passed 3 of 3 on
  macOS. Find what makes the expiry depend on timing or the platform (the
  memory accounting the threshold is checked against, or when the check
  runs) before calling it environmental.
  Verify: none -- one failure on a Linux runner, not reproduced; rerun the test in a loop on Linux
  Backlog-ID: RM-1095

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


## Found making mongod open our stores (storage-model phase 7, 2026-11-21)

Each was measured by starting mongod 8.2.11 on a store `secantusd-mdb`
wrote and stopped (the forward direction of RM-723).


## Found working RM-734 (index spec fidelity, 2026-11-24)


## Found working RM-746 (storage-model phase 7b, 2026-11-22)

Each was measured by running the same writes on mongod 8.2.11 and on
`secantusd-mdb`, one-member sets, and reading what each logged.


## Found while working the storage model (2026-11-19)

- [ ] **A write statement does not read on at a new snapshot after a
      yield, and a single-document write holds its lock and snapshot
      through its scan.** mongod 8.2.11 lets a second writer update a
      document while a `deleteMany` is still testing it, admits a `drop`,
      `collMod` or `dropIndexes` during a running `updateMany` /
      `deleteMany` (a `drop` ends the write with 175 "collection dropped.
      UUID ...", `n` 0), and its collection scan, after a yield, reads on
      at a new snapshot and reaches a document inserted meanwhile
      (`updateMany` of one slow document with an insert 0.7 s in:
      `nModified` 2). **Decided (Joe, 2026-12-09): the faithful redesign
      with per-document atomicity as mongod's**: a yield ends the
      statement's WiredTiger transaction and releases its locks, the scan
      resumes by RecordId at a fresh snapshot with `ensureStillMatches`
      semantics (refetch and re-test only when the snapshot changed; skip on
      false, except `findAndModify` / `updateOne` with a sort, which throw
      WriteConflict and retry), a write conflict retried per document.
      Plan and the r8.2.11 source facts: `tasks/plan-rm843-write-yield.md`.
      **Done (2026-12-09, PRs of RM-843):** the collection lock has `IX`
      (shared by writers) and `X`; update, delete, replace / delete by
      `_id` and inserts into an existing non-capped, non-time-series
      collection hold `IX`. The chunked multi-document writes (`updateMany`,
      `deleteMany`, outside a transaction) were already per-chunk
      transactions that re-fetch each row and re-test it when its bytes
      changed; they now hold `IX` only while a pull's rows are written and
      let it go while the next are read, an `update` yields where a
      `delete` does (the executor's work boundaries), a yield of an
      `update` or `delete` releases the statement's reported locks and its
      execution ticket and takes them again (a request waiting on them is
      let in), and a collection dropped meanwhile ends the write with 175.
      The slice-4 audit: every other `coll_lock` site is DDL, an index
      build, repair, a rename or a user-transaction path, which mongod
      also holds exclusively or keeps to commit; none is converted.
      **Done (2026-12-10):** the scan's end: `CollScan` (`stream.rs`) records
      the statement's yield count at a short read and reads on once more
      when it changed, so a document inserted during a yield is reached
      (`test_an_update_many_reaches_a_document_inserted_during_its_yield`).
      **Open:** (1) a single-document write (`multi: false`, `limit: 1`, in a
      transaction, `findAndModify`) still tests its candidates inside ONE
      statement transaction under `IX`, and is retried whole on a write
      conflict, which gives mongod's answers but holds the lock and the
      snapshot across the scan: it needs the paged scan and per-document
      transaction the multi-document writes have, which changes what its
      `docsExamined` / `explain` count. Measured 2026-12-10: an insert
      beside a slow `updateOne`, and an `$inc` of its document, answer as
      mongod's (`test_an_update_one_does_not_hold_the_collection_against_an_insert`),
      so no probe has found the held snapshot visible yet; (2) a write
      inside a transaction keeps `X` (mongod: `IX` held to commit, no
      yield: confirmed `INTERRUPT_ONLY`).
      Found 2026-11-28 (RM-803). The PG server links `secantus-storage`;
      say so in each PR.
      Verify: none -- the open parts are structure (a lock and snapshot held across a single-document write's scan) no measured shape shows as different yet; a probe that does is its gap test
      Backlog-ID: RM-843

## Found with RM-1101 (2026-12-15)

- [ ] **`test_interrupt_checks.py::test_a_pipeline_line_counts_mongods_interrupt_checks`
      for `$addFields`, `$group`, `$limit`, `$match` (batches of 20) fails
      intermittently because mongod's `$group` hash order moves.** CI run
      49586848366, job 152693043630 (PR #3780, a change that does not reach
      this pipeline: it has no query front): ours was `getMore` checks 3, 4,
      4, 3, 4, 2 and none of mongod's 30 draws matched it. The draws
      disagree with each other, including in how many `getMore`s they log
      (six or seven) and which batch each drop of the later `$match` lands
      in, so the answer depends on the order mongod's hash table hands the
      groups on. The test draws mongod up to 30 times and wants ours to be
      one of them; a pipeline whose order moves needs a fixed order to
      compare, or a comparison that holds for every order mongod can give.
      The same pipeline drew the second order in snapshot PR #3246.
      Verify: none -- a test-harness sensitivity to mongod's own run-to-run `$group` order; no gap test can pin one answer, and the fix is to the comparison in the test
      Checked 2026-12-16 (RM-10035): not fixable by a comparison alone -- ours is one fixed order and mongod's hash order moves, so a comparison that
      held for every order mongod gives would need mongod's hash seed; a fixed-order pipeline would stop testing the `$group`-then-`$match` batching. Left open.
      Rechecked 2026-12-17 (RM-10035): 120 draws of mongod 8.2.11 on macOS
      arm64 gave this server's six getMores (3, 4, 4, 3, 4, 2) 92 times,
      4, 3, 4, 3, 4, 2 twenty times, and eight times seven getMores
      (3, 4, 4, 3, 4, 3, 2); the `aggregate` line is 14 checks and the same
      locks in all 120, and the checks over every line total 34 (112 runs)
      or 37 (the eight seven-getMore ones). So on macOS ours is the modal
      answer and the test passes at once; the CI failure was a Linux
      mongod (8.2.12), whose hash order puts it among none of 30 draws, and
      there is no Linux mongod on this machine to draw. What mongod's own
      answer fixes (the `aggregate` line, the lock, the total over the
      lines for a given number of getMores) is not what the test is for, and
      a comparison of only that would pass a wrong batch boundary. Left
      open until a Linux draw of the pipeline (a CI run that logs every
      draw, then a decision whether ours may differ in the
      order of the dropped groups) says what the exemplar's answers are.
      Backlog-ID: RM-10035

