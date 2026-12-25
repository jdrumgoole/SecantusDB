# Plan: resolve the Rust PostgreSQL server's Linux-only issues

Written 2026-12-02, at `0fc38048a`. Scope: the open items in
`tasks/backlog-rust-postgres.md` that are seen on Linux only, or measured
only there. This is a plan for one PG-side session (CLAUDE.md: one server a
session). The backlog stays the record. When an item closes, its lines go and
its `changelog.d/` fragment names the test, as the `backlog` skill says.

## Why now

Every item below says some form of "Linux CI only, not reproduced on macOS".
Until now none of them could be reproduced on a developer box. The only Linux
evidence was CI runs, plus one-off diagnostic branches (`rp-1100-diag`, the
RP-1729 kill-loop branch). The new machine is Ubuntu 24.04 on WSL2: 16 cores,
11 GB, PostgreSQL 14 and 15.20 installed. It changes that. The first job of
every item is the same: **reproduce it on Linux, locally, by repetition**,
before reading code.

WSL2 is not `ubuntu-latest`. It is a VM on Windows, with ext4 inside a
`.vhdx` and different CPUs. **What closes an item** (decided, Joe
2026-12-02): the fix verified here **and** a `workflow_dispatch`
diagnostic run on CI's own runner passing (the `rp-1100-diag` pattern).
- a **reproduction here** is evidence;
- a **non-reproduction here** never closes an item. It only adds its
  counts to the backlog entry.

## Status (2026-12-02, end of the first pass)

Every phase has been run once on this machine. Nothing below closes an item
on its own: per decision 4, a non-reproduction here only adds counts.

| phase | outcome | landed in |
| --- | --- | --- |
| 0 | box provisioned: cargo on `PATH`, PostgreSQL 15.20 with a current OpenSSL, `perf`, `mongod` 8.2.11 under `.scratch` for RP-1074; the reference cluster re-`initdb`'d `-U postgres --locale=en_US.UTF-8`. CI's OpenSSL check fixed to test the library it loads | #3425 |
| 1 | **nothing reproduced**: RP-1729 1,640 kill cycles; RP-499 575 corpus runs (up to three at a time) plus a probe aimed at its lead; RP-848 / RP-1652 40 GIN rounds; RP-571 60 runs under load; RP-1081 2,000 checks at 3,200 tables. Nor on CI's own runner (decision 4's diagnostic run 46826059603: RP-1729 45 kill loops, RP-499 60 runs, each GIN test 40, each RP-571 test 40, RP-1081 10). No local fix, so each stays open as a watch item. Counts in each entry | linux-pg-p12, rp-1768-catalog-join-probe |
| 2 | RP-1100's pairs measure 1.00 to 1.04 here; RP-1078 folded into it. Found: **RP-1765** (a `CREATE TABLE` in a block grows with the schema: 41 to 142 ms at 400 tables, PostgreSQL 3 ms) and **RP-1768** (a `pg_attribute` / `pg_class` join by name reads every relation: 22 to 484 ms at 3,200, PostgreSQL 0.3 to 0.4 ms). Both have failing gap tests | linux-pg-p12 |
| 3 | psycopg's suite, release build, quiet box: every NOTIFY test, `test_leak` and `test_type_error_shadow` (13.2 s) pass in both transports, so step 3 applies: the CI lateness is the runner and its debug build. RP-006 did not recur. The plain Linux number is now gated (Joe, 2026-12-02): `check_run --gate-plain`, `test_type_error_shadow` left out by name | linux-pg-p12, linux-pg-rp014 |
| 4 | statement costs measured on Linux (the one-row read is the gap, not parse). The first item of the prepared-write list done: a template stores into `varchar(n)` / `smallint` under a per-execution check, prepared INSERT 160 to 133 us, UPDATE 325 to 264 us (PostgreSQL 80 / 87) | linux-pg-p4 |
| 5 | RP-1546 built (the host's libc collations, as `initdb` imports them) and RP-1763 fixed; RP-1546 stays open for the per-host oid renumbering. RP-312: no `cow-root` run found among 276 jobs; left open to wait for one (Joe, 2026-12-02) | #3432 |

RP-1768 fixed in #3460 (the join costs the same at 400 tables; twelve join
shapes match PostgreSQL 15.20). RP-1765 improved by #3462 and still open. In a block,
`CREATE TABLE` now reads what it did not write from the shared caches,
`secantus-storage` included. A debug build measured 32.8 ms with no other
table and 35.8 ms with 400, against 41 and 142 before. Linux CI still
measured 10.1 against 13.6 ms, over the gap test's limit. #3472 then set the
gap test's bound to one PostgreSQL meets (1.05 x + 0.5 ms), because the old
one flipped on CI.

Status at the session's close (2026-12-02): RP-1768 fixed (#3460), and
RP-1765 improved and still open (#3462, #3472). RP-1546's oid renumbering
is built on `rp-1546-initdb-oid-shift`, with no PR yet: an independent review
found a non-atomic store creation, discarded insert errors and an ICU
library search that stops early. Those fixes are being made on the branch,
and three scope points (`SECANTUS_PG_REFERENCE_INITDB`, older stores, one
numbering per process) await Joe. RP-312 waits by Joe's decision, and the
rest of RP-007's list (Phase 4) has not been started.

What is left: RP-1765's remaining growth, the rest of RP-007's list and RP-1546's renumbering. The renumbering is built on branch `rp-1546-initdb-oid-shift`, with no PR yet: it is being fixed after a review, and three scope points await Joe. The
renumbering's size, from an inventory (2026-12-02): every `initdb` oid from
12341 up sits in about 15 separately parsed data files (`pg15_catalog_rows`,
`_indexes`, `_statistics`, `pg_type_identity`, `pg_class_system`,
`pg_ts_catalog`, `pg_icu_collations`, the `pg_proc` tables, ...) and about
20 literals (`13679` information_schema, `14032`-`14035` plpgsql, `13622`,
`13636`, the information_schema domains), with no one place a shift could
be applied; a batch of its own. Decision 4's diagnostic run is done (Phase 1, above), RP-014's
gate landed in #3456 (Joe: gate it, shadow by name), and RP-312 waits for a
`cow-root` run (Joe: leave open, wait).

## Phase 0 — provision the box (blocks everything)

Measured at session start: `cargo` is installed (1.100.1) but not on `PATH`,
there is no `mongod` (not needed on this side) and no `perf`, and OpenSSL is
3.0.13.

1. Put `~/.cargo/bin` on `PATH`. Run `./inv sync`, then build `secantusd-pg`
   debug (`./inv rust-pgserver-build`) and release
   (`scripts/build_pg_release.sh`).
2. **The reference server.** PostgreSQL 15.20 listens on **5432** here (14
   on 5433), not on 5415 as `differential-probe` says. Set
   `SECANTUS_PG15_BIN=/usr/lib/postgresql/15/bin` and record the ports in
   the skill.
3. **The login comparison cannot use Ubuntu's PostgreSQL 15.** It links
   OpenSSL 3.0.13, and `tests/test_rust_pg_login_differential.py` refuses
   that by name (RP-013's 2026-11-25 scope decision). Build a PostgreSQL 15
   against a fixed OpenSSL the way CI does
   (`.github/actions/pg15-current-openssl`, 3.5.9), under `.scratch/`
   (decided, Joe 2026-12-02: build it here). Until that is done, the
   `pg-oracle` login suite is not covered on this box. Say so in any gate
   report.
4. **`perf`.** WSL kernels have no `linux-tools` package. Build `perf` from
   the WSL kernel's source tree, or use the distro's
   `linux-tools-generic` binary if it runs against this kernel. RP-007 and
   RP-1100 need it.
5. **The budget for this machine** (decided, Joe 2026-12-02, now in
   CLAUDE.md's table): two building agents with `CARGO_BUILD_JOBS=4`,
   and `SECANTUS_LOAD_CEILING=12`. The limit is the 11 GB of memory
   (fat-LTO links), not the cores.
6. Run `gate_pg.sh --fast` once on clean `origin/main`, as the Linux
   baseline. Any failure there is itself a Linux finding: file it before
   starting Phase 1.

## Phase 1 — correctness and durability (first: this is a database)

| item | symptom | first step on Linux |
| --- | --- | --- |
| **RP-1729** | INSERT after a SIGKILL restart failed `WT_DUPLICATE_KEY` on the collection table (RecordId reused) | Loop `tests/test_rust_crash_kill_loop.py::test_pg_kill_loop` with CI's seed `907841292`, then random seeds, for hundreds of kill cycles. Use the diagnostic branch's logging (table, RecordId, counter, largest committed key). Test both leads: an open transaction holding a higher RecordId at restart, and an oplog replay after `largest_record_id` read the table. Also try the WT log on `fsync`-slow storage (WSL's vhdx is). |
| **RP-499** | `obj_description`-style check answered NULL with no error, twice on Linux CI | Loop the failing corpus check thousands of times, serially and 4-wide. Test the open lead: the autovacuum launcher builds a full `PgHandler` every second, and its catalog view may reach a connection's caches. A wrong answer with no error outranks every timing item. |
| **RP-848** | SSI: false 40001 "pivot" in the GIN isolation spec (Linux CI and macOS) | Loop `tests/backlog/test_rp_isolation.py::test_ssi_index_access_methods[predicate-gin]` under load. On a hit, record `pg_locks` for s1 before `c1` and how many rows the scan read. |
| **RP-1652** | GIN scan of a never-analyzed `inet[]` table fell back to a relation lock | Not tried yet (backlog): an autovacuum worker still RUNNING while a round's scan is planned, and CI's test order on the shared module server. Run with `autovacuum_naptime = 1` and a slowed box (`stress-ng` beside it). |

RP-848 and RP-1652 are both false SSI conflicts on GIN predicate locks, and
may share a cause. Work them together.

## Phase 2 — the latency tests that fail on Linux CI

These are all in `tests/backlog/test_rp_catalog_latency.py` and
`test_rp_triage.py`. Each is either a real growth or a measurement inside
the runner's noise. The rule (RP-1078): **if it is noise, fix the
measurement, not the bound**.

- **RP-1100**: the first catalog query after DDL still grows with schema
  size on x86_64. Since RP-1370's fix, CI's ratio is unmeasured. Measure it
  here at 0, 800, 1,600 and 3,200 tables, then `perf` the remaining growth
  the backlog lists: `CatalogRows::filtered` over every row,
  `publish_user_types` / `set_relation_keys`, and
  `object_comments_builder`. Fix whichever measures. PostgreSQL's model is
  index reads plus invalidating only the entries a commit names (the
  faithful direction). RP-715's first-against-warm pair stays open: a
  separate comparison.
- **RP-1078**: RP-911's 800-table pair failed twice on `main`. As the item
  says: 20 runs at `cce0bb9cd` and 20 at current `main`, on Linux. It may
  fold into RP-1100.
- **RP-1530**: the late `CREATE TABLE`s in one block cost 2x. Time longer
  blocks (16, 32, 64 statements) here before touching the limit.
- **RP-571**: a cancel during the parse is honoured late. Loop both RP-002
  tests with `SECANTUS_PG_CANCEL_TRACE`, under load. What is left is CPU
  that abandoned libpg_query parse threads hold until they finish. If the
  trace confirms it, the fix is to limit or reuse those threads, not to
  widen the budget.

Order: RP-1100 first. It is the only item here with a measured cause, and
RP-1078 likely shares it.

## Phase 3 — psycopg's suite on Linux

- **RP-014**: the NOTIFY timing tests are 55 to 80 ms late in every Linux
  run; `test_leak` and `test_type_error_shadow` sometimes fail too. The
  backlog's own next step: measure on a quiet Linux box **with a release
  build**. Steps:
  1. `./inv validate-psycopg-rust` here, release `secantusd-pg`, in the
     clear and with `--tls`. Run gauges in a sub-agent (CLAUDE.md).
  2. If NOTIFY is late here too, time the second connection's accept and
     the NOTIFY's path server-side. That is a server bug to fix.
  3. If it is on time here, the cause is the runner. Then the
     `SHARED_RUNNER_NOISE` carve-out stays, and its written reason cites
     this measurement.
  Done when the plain Linux number has a gate (today nothing gates it), or
  Joe decides it doesn't need one.
- **RP-006** (client side; it never touches the server): if it recurs in a
  run here, capture the exception text and errno before theorising, as the
  item says.

## Phase 4 — Linux performance (RP-007)

Single-statement CPU is about 3x PostgreSQL's on Linux. Durable writes are
1.2 to 1.4x slower at 8 clients. With `perf` local, the profiling that
needed a droplet can now run here:
1. Re-measure the unprepared-statement costs, which were measured on the Mac
   only (`bench/pg_statement_cost.py`, `select_row_var`) and never on Linux.
2. Work the backlog's ordered list on the prepared write path. First:
   templating stored values into non-text column types by running the
   column's check at substitution time.
3. Numbers for the site still come only from `invoke do-pg-bench` on the
   droplets (`measuring` skill). Local numbers are for A/B within one run,
   and are never published.

This phase is open-ended. Time-box it after Phases 1 to 3.

## Phase 5 — closing what needs only a look

- **RP-312** (CI disk): its close condition is a `cow-root` (72 GB)
  `storage-engine` job passing with `tmp_path_retention_count = 1`. Search
  recent runs' logs (`gh run view --log`) for `cow-root` with a green
  result, and close it if one exists.
- **RP-1546** (decided, Joe 2026-12-02: **the host's locales, as
  `initdb` imports them**, persisted in the catalog): first run
  `pg_import_system_collations` on this box's PostgreSQL 15 and on a Mac,
  to pin what each platform yields. Then build the import at store
  creation, and rewrite the gap test, which names a recorded set, to
  compare against the host's. This is a real feature, not a quick close:
  it may move to Phase 1's batch.

## Not in this plan

- RP-013's OpenSSL notes: a scope decision (Joe, 2026-11-25), not work.
- RP-268: Windows (closed 2026-12-25, `tasks/plan-final.md` W6).
- RP-1081 (a `CREATE TABLE` not visible to the next statement): seen on
  macOS, so not Linux-specific. Loop it here anyway while Phase 1's
  harnesses run: it is a visibility bug.

## How the work lands

- Reproduce first. For an item with `Verify: none`, a Linux reproduction
  becomes a gap test under `tests/backlog/` (or a stress harness, if it
  only shows by repetition). The fix turns that into the regression test.
- An item that does not reproduce in N runs here, and does not reproduce on
  a CI diagnostic run, stays a watch item. Its backlog entry gains the
  Linux counts ("not reproduced: 500 runs WSL2, 4 x 40 on CI").
- Batch the phases: one branch and PR per phase, never one per item
  (CLAUDE.md). Changelog fragments, no version bumps.
- **Decisions taken (Joe, 2026-12-02):**
  1. budget: two building agents x `CARGO_BUILD_JOBS=4`,
     `SECANTUS_LOAD_CEILING=12` (in CLAUDE.md);
  2. build a fixed-OpenSSL PostgreSQL 15 here for the login suite;
  3. RP-1546: the host's locales, as `initdb` imports them;
  4. an item closes on a local fix plus a passing CI diagnostic run; a
     local non-reproduction alone never closes one.
