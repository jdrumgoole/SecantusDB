# Plan: close out everything that is open

Written 2026-12-19 at `8e91ed162`, from the two Rust backlogs, the platform
plans (`plan-windows-mdb.md`, `plan-linux-postgres.md`, `plan-cloud-lanes.md`)
and the last four days of CI. **Status: Phase 0 in progress (2026-12-20).** Joe settled the eight
decisions of section 7 on 2026-12-20.

This plan replaces "work the backlog one item at a time" with a fixed
sequence that ends. Its one rule change is Joe's (2026-12-19): **an issue
found while executing this plan is resolved where it is found. No new backlog
items are filed.**

## 1. Where things stand (measured 2026-12-19)

### The backlogs

| | open | with a failing gap test | no gap test |
| --- | --- | --- | --- |
| Rust MongoDB (`RM-`) | 57 | 6 | 51 |
| Rust PostgreSQL (`RP-`) | 384 | 350 | 34 |

Open items by date (`Backlog-ID:` lines on `main`):

| date | RM | RP |
| --- | --- | --- |
| 2026-11-27 | 115 | 71 |
| 2026-12-01 | 150 | 306 |
| 2026-12-07 | 73 | 378 |
| 2026-12-13 | 59 | 379 |
| 2026-12-19 | 58 | 385 |

- **Working the PostgreSQL backlog made it longer.** From 2026-11-25 to
  12-06 the lanes closed 318 items and filed 623 (day-end snapshots of
  `main`, so an item filed and closed the same day is in neither count):
  about 29 closed and 57 filed per working day, and the open count went from
  76 to 377. The lanes then stopped (12 commits named an `RP-` item between
  12-07 and 12-18, while the work was MongoDB and Windows) and resumed on
  12-19. Of the 366 items open on 12-05, **353 are still open**.
- **The MongoDB backlog has converged onto what a gap test cannot show.**
  110 open on 12-05, 57 now; 65 closed, 12 filed. Of the 57, 51 have
  `Verify: none`: run-to-run variance, measurements, things that need an
  outside binary, and four structural projects.
- **About 60% of the PostgreSQL items are planner shapes**: a join EXPLAIN
  leaves unpriced, a plan drawn another way, a missing InitPlan, a missing
  `Output` list. 132 headlines match on planner keywords alone, and a read
  of the first 190 puts the share higher. Each fix of one shape files the
  neighbouring shapes, which is where two filed for each one closed comes
  from: the sections are titled "Found while working RP-nnnn".

### CI

- **`main` is red about one run in five.** `Tests` on push to `main`: 11
  failures in the last 60 runs (2026-12-16 to 12-19).

  | failures | job | test | error |
  | --- | --- | --- | --- |
  | 4 | `pg-oracle (backlog)` | `test_rp_named_parse_cancel.py::test_a_cancel_while_a_named_parse_records_its_statement_is_the_parses_57014` | cancel honoured 0.51 to 0.61 s after it was sent; bound 0.5 |
  | 2 | `pg-oracle (backlog)` | `test_rp_join_memory.py::test_a_subscript_of_array_agg_over_a_join_holds_only_its_values` | RSS rose 72 and 74 MB; bound 64 |
  | 1 | `pg-oracle (backlog)` | `test_rp_windows_build.py::test_a_finished_session_leaves_no_memory_behind` | grew 30,156 KB over 1,500 sessions; bound 10,240 |
  | 2 | `mdb-binary (live)` | `mongod_live/test_yield_iterations.py`, two parametrisations | one yield fewer than mongod (8 against 9; 325 against 326): RM-10081, RM-10082 |
  | 1 | `mdb-binary (backlog)` | `test_rm_305_initiate_lines`, `test_rm_found_2026_10_16` (query-stats metrics), `test_rm_690_unix_socket` | three tests in one run, not seen again |
  | 1 | nine jobs | none ran | `github.com:443` unreachable at checkout |
  | 1 | four `pg-oracle` jobs | none ran | Docker Hub refused the `postgres:14.13` pull ("authentication required") |

  No `WT_PANIC`, `Bad address` or panic in any of those logs.
- **The weekly driver validation has been red three weeks running**
  (2026-11-30, 12-07, 12-14), the same way each time: `c-rust-server` and
  `cxx-rust-server` fail to configure, before any test runs. `CMake Error:
  The warning category "error -DCMAKE_CXX_LINK_EXECUTABLE=..." is not known`,
  at mongo-c-driver's `src/libmongoc/CMakeLists.txt:453` (`TRY_COMPILE`).
  Read from the log, not reproduced: the runner's CMake no longer accepts
  what the driver's build passes. So the C and C++ gauges have reported
  nothing for three weeks.
- **The weekly three-platform run is green** (49227818105, 2026-12-14):
  `storage-engine` on `ubuntu-latest`, `macos-15` and `windows-latest`, and
  `store-portability` on all three. The Windows compile gate and the Windows
  psycopg gauge are green as of 2026-12-18/19.
- **Windows and macOS are checked weekly, Linux on every push.** The only
  Windows job on a PR is `cargo check`. No lane runs a crate's own tests on
  Windows (RM-10041) or on macOS.

### Releases

- **Nothing has been released since 2026-11-20** (`secantusdb-v0.5.3-beta.199`,
  `secantusd-pg-v0.1.0-beta.21`). `main` is 2,281 commits ahead: the store
  format went from 10 to 15, WiredTiger from 11.2 to 12.0, and the whole
  Windows port landed.
- **The Windows release has never been built by Actions.** The PGO Windows
  binary and the `win_amd64` wheels were built and smoked by hand on the
  Windows machine. `secantusd-pg` has no Windows release target at all
  (`release-pg-binaries.yml` lists it as a follow-on), which is why the PG
  half of the weekly Windows lane skips.

### Leftovers

- Nine `Refresh validation reports` PRs are open, the oldest from
  2026-10-19, and a dependabot Actions bump from 2026-11-23.
- 18 one-off workflows are registered that `main` does not have
  (`rp1100-diag`, `rp1765-prof`, `rp-conflict-diag`, ...), and ten
  `rp-*-diag*` branches are on the remote.
- The main checkout on the 12-core Mac is detached at `20ab47c18`
  (2026-12-10), 160 merges behind, with a moved `vendor/wiredtiger`
  pointer and two untracked logs from 2026-11-27.

## 2. The rules of this plan

1. **No new backlog items.** What you find while working is fixed in the
   branch that found it, before that branch lands. An item is not done while
   something it uncovered is open.
2. **The id ranges are frozen at RM-10085 and RP-2145** (RP-2137..2145 were
   filed between the plan and the test; open counts 57 RM, 391 RP on
   2026-12-20), and a test enforces it: `tests/test_backlog_markers.py` fails on a higher id, and on an open
   count above the last recorded one. The `backlog` and `fix-one` skills and
   the `fix_many.sh` prompt change to say so. Without the test the rule is a
   wish; with it, a PR that files an item is red.
3. **The only place a finding may be written down instead of fixed is a
   hand-off line in section 6**, and only when the fix has to happen on
   another platform or on the other server (one server a session still
   holds). A hand-off names the platform, the reproduction and the session
   that found it. It is worked next on that platform, ahead of that
   platform's own queue. The hand-off list is expected to be empty at the
   end of every phase.
4. **Work by mechanism, not by shape.** A batch is one function or file of
   the real product, ported whole (section 5), and it closes every item that
   function decides. This is what makes rule 1 affordable: the neighbouring
   shapes are fixed by construction, not found one PR later.
5. **Correctness and durability go first, on every platform.** A wrong
   answer, a lost write, a WiredTiger panic or a privilege hole is worked
   before any plan-shape or timing item.
6. Everything in CLAUDE.md still holds: the real product is the exemplar,
   the most faithful implementation, no skipped or hidden failure, one
   server a session, branch and PR, the machine budgets.

## 3. What "done" means

- Both backlog files hold only `Scope decision` lines: no `Backlog-ID:`.
- `Tests` on `main` green for 50 consecutive pushes, with no test left out
  to get there.
- The weekly runs green on all three platforms for two consecutive weeks,
  with every started test accounted for, and every gauge reporting a number.
- A release of both servers, built by Actions, installed and smoked on
  Linux x86_64, macOS arm64 and Windows x86_64 from the published artifacts.
- No open PR older than a week, no diagnostic workflow or branch left.

## 4. Phases

Each phase runs on all platforms at once; section 6 says what each platform
does in it. A phase ends on its exit line, not on a date.

### Phase 0 -- stop the growth, make `main` trustworthy

1. Land rule 2's test and the skill and script changes. One PR.
2. **Fix the five recurring CI failures** (table above). Each is treated as
   a bug until measured otherwise:
   - the named-parse cancel: time the cancel's path on `ubuntu-latest` by a
     dispatch with `SECANTUS_PG_CANCEL_TRACE`. PostgreSQL honours a cancel
     at its next `CHECK_FOR_INTERRUPTS`; if this server is holding CPU in an
     abandoned parse thread (RP-571's lead), that is the fix. The bound moves
     only if the trace shows the server answered on time;
   - the two memory tests: measure RSS growth per round on Linux at 1x, 4x
     and 16x the rounds. Growth that scales is a leak and is fixed; growth
     that does not is allocator retention, and the test is rewritten to
     measure the slope;
   - the yield counts (RM-10081, RM-10082): section 6, Linux L2;
   - the Docker Hub pull: authenticate it, or mirror `postgres:14.13` and
     `15.x` to `ghcr.io`, so four jobs do not depend on an anonymous pull;
   - the C and C++ gauges: pin the CMake the gauge runs, or pass the driver's
     build what the new CMake needs. The submodule stays unmodified.
3. Clear the leftovers: close the nine validation-report PRs (the reports
   are regenerated at release), settle the dependabot bump, delete the
   diagnostic workflows and branches whose items are closed, and move the
   Mac's main checkout to `origin/main`.
4. Record the baseline: `python tools/backlog.py verify` on each platform
   that can run it, so a later "it passes on macOS, fails on Linux" is
   visible from the start.

Exit: rule 2 enforced; 20 consecutive green `Tests` runs on `main`; the
weekly validation green on a dispatch.

**Progress (2026-12-20, the 12-core Mac's PostgreSQL session).**

1. Done: #3865. Frozen at RM-10085 / RP-2145, 57 and 391 open; the open
   counts only go down (`OPEN_CEILING` is lowered with each close).
2. The five failures, measured on `ubuntu-latest` by the `loop.yml`
   dispatch workflow (#3868; a push to `loop/**` runs it):
   - named-parse cancel: 40 of 40 (run 50559186628), on the fix of #3852.
     The test now prints the cancel's trace window when the bound is
     missed, so a red run says where the time went;
   - the two memory tests: 6 of 6 each (run 50559357470), on RP-2133's fix
     (#3856). Retention, not a leak (run 50565065405, three rounds): the
     server's growth over its start was 1.6-3.1 MB at 1,500 sessions and
     4.6-5.8 MB at 24,000, flat from 4,500 on (16x the sessions, about 2x
     the memory); `array_agg` rose 37-41 on the first rounds, then 0-2 a
     round;
   - the yield counts: the four sighted parametrisations 30 of 30 each
     (run 50559421065) and the whole file 8 of 8 under xdist (run
     50559424351), mongod 8.2.12. Not reproduced in 152 rounds; the MongoDB
     session decides it under L2 / D3;
   - Docker Hub: `postgres:14.13` mirrored to ghcr, pg-oracle pulls it from
     there (#3866);
   - C and C++ gauges: CMake pinned to 3.31.6 (#3866; CMake 4.2 read
     mongo-c-driver 1.30.8's `TRY_COMPILE` flags as `-W<category>`).
     Dispatch 50558949157: C 790 of 841, C++ 892 of 901, every test
     reported. Two C failures are new since the 2026-10-16 report: see the
     hand-offs.
3. Leftovers: done. No validation-report PRs were open by 2026-12-20; the
   dependabot bump is merged; the Mac's main checkout is at `origin/main`.
   The diagnostic branches left (`rp-1100-diag2`, `rp-1100-diag3`,
   `rp-1652-diag`, `rp-1876-diag`, `rp-2001-diag`) belong to items still
   open, so they stay.
4. Baseline, Linux (`main`'s CI verify at `79879c4ab`): RM 6 OPEN, 51
   UNCHECKED; RP 354 OPEN, 34 UNCHECKED, 1 ELSEWHERE. macOS (the
   12-core Mac, `verify --file backlog-rust-postgres.md --regressions`
   in `gate_pg.sh`, on RP-1579's branch over `dd87c2ce0`): RP 354 OPEN,
   34 UNCHECKED, 1 ELSEWHERE, 1 FIXED?, 4 REGRESSED. Where it differs from
   Linux:
   - RP-1546 passes here and is open on Linux: its oids are the macOS
     reference's, so it is Linux's to close;
   - RP-2123's memory test failed here, debug and release alike: a real
     leak of about 10 KB per finished session, macOS only. Fixed by #3874;
   - RP-2125 needs a `secantusd-mdb` build, which a PostgreSQL gate
     worktree does not make;
   - RP-1763 fails against the shared PG15 on 5415, whose `postgres`
     database has `citext` and `pg_trgm` installed. It passes on a clean
     cluster;
   - RP-1765 missed its 10% bound under the gate's load, and passed 3 of
     3 alone.

   The MongoDB server's macOS baseline is the MongoDB session's. Windows
   is not reachable from the Mac.

### Phase 1 -- correctness, durability, security

The items where data or access may be wrong. Platform in brackets.

| item | what | approach |
| --- | --- | --- |
| RP-1655 | any role may drop or alter a table it does not own | port the ownership checks of `aclchk.c` / `tablecmds.c` (`ATSimplePermissions`, `RangeVarCallbackOwnsRelation`) for every statement kind at once [macOS] |
| RP-1729 | `WT_DUPLICATE_KEY` on an INSERT after a SIGKILL restart | force both leads through `secantus_storage::set_test_hook`, not by more kill loops (1,640 cycles found nothing) [Linux] |
| RP-1344, RM-099 | WiredTiger panics, once each (a live gate; `wiredtiger_open` in macOS CI) | [macOS] M2 |
| RP-499 | a catalog function answered NULL with no error, twice | force the autovacuum launcher's catalog view against a connection's caches [Linux] |
| RP-848, RP-1652 | false SSI conflicts on GIN predicate locks | one cause is likely; `autovacuum_naptime = 1` under `stress-ng` [Linux] |
| RP-1081, RP-1775, RP-2001, RP-495 | visibility: a new table not there for the next statement; a REPEATABLE READ write missing from a later index; the move's write window | forced interleavings, any platform; Linux first, where two of them were seen |
| RP-1579 | a failed ALTER TABLE leaves its rows rewritten | [macOS] |
| RM-843 | a write does not yield and re-read as mongod's does | finish `plan-rm843-write-yield.md` from slice 1 [macOS, M1] |
| RM-318 | `--repair` leaves a resurrected duplicate | [macOS, M1] |
| RM-004 | `--sync-on-commit` on Linux never hard-reboot tested through `secantusd-mdb` | droplet [Linux] L4 |
| RM-10042 | the Windows service's answer to PRESHUTDOWN | a Windows VM that can be shut down and powered off on demand [Windows] W3 |

Exit: each item fixed with its regression test, or (the not-reproduced
ones) disposed of under decision D2.

### Phase 2 -- the deterministic stock, by mechanism

The 356 items with a failing gap test, and the structural projects. Section
5 has the families. Two PostgreSQL lanes on the 12-core Mac and two MongoDB
lanes on the M1 work families, not items (about 29 items a day was the
PostgreSQL lanes' measured rate when nothing else was in the way; the rate
that matters now is the open count's, which rule 2 holds downward). Linux
and Windows run the
platform-bound work of section 6 beside them and take hand-offs.

Exit: no item with a gap test is open.

### Phase 3 -- measurements and budgets

One Linux droplet campaign covers the items that are numbers, not answers:
RM-005, RM-015, RM-022, RM-129 to RM-132 and RP-007 (throughput, writer
scaling, compressors, write volume), with RM-056, RP-2124, RP-336, RP-1020,
RP-1529, RP-131, RP-1756, RP-1876 and RP-1100 (latency budgets) measured
locally on Linux with `perf`. Each ends in a fix, or in a number on the
performance page with a written reason it stands. RP-2124, RP-336 and
RP-1100 share one fix, the keyed catalog caches of section 5 family 7, and
are done there.

Exit: no measurement item is open; the site's numbers are regenerated.

### Phase 4 -- release on three platforms

1. Add `x86_64-pc-windows-msvc` to `release-pg-binaries.yml`, once RP-2116
   is closed (D5).
2. A dry-run dispatch of both release workflows and `publish-pypi.yml`
   before any tag: the Windows wheel path has never run on Actions.
3. Release both servers. Install from the published artifacts on each
   platform (binary, crate, wheel; in-process `MongoServer` and the child
   process) and run the smoke there.
4. Site, blog post, generated numbers and screenshots (`secantusdb-release`).

Releasing is Joe's go-ahead each time. **There is a release at the end of
Phase 0 as well** (D6), by steps 2 to 4, so the pipeline is proven before
Phase 4 depends on it. That one has no Windows `secantusd-pg` (D5).

Exit: section 3.

## 5. The families (Phase 2)

Counts are from a headline classification and are approximate; the first
job of each family is to list its items exactly and reproduce them.

### PostgreSQL

| # | family | about | port, whole, from PostgreSQL 15 |
| --- | --- | --- | --- |
| 1 | join paths, join order, pricing ("unpriced", Hash / Nested Loop / Merge choice, three-table order, LIMIT over a join) | 90 | `joinpath.c`, `joinrels.c`, `costsize.c` (`final_cost_*`), `pathkeys.c`, `equivclass.c` |
| 2 | outer-join reduction and sublinks (a LEFT JOIN that should be an anti join, InitPlan, SubPlan, semi joins, CTE Scans) | 45 | `prepjointree.c` (`reduce_outer_joins`, `pull_up_sublinks`), `subselect.c`, `initsplan.c` |
| 3 | what EXPLAIN prints (VERBOSE `Output`, ANALYZE counts, `Sort Key` names, constants) | 35 | `explain.c`, `setrefs.c`, `ruleutils.c` |
| 4 | the upper planner (GROUP BY, DISTINCT, set operations, Limit, ProjectSet, LockRows) | 30 | `planner.c` (`grouping_planner`), `prepunion.c` |
| 5 | index paths (expression indexes, collations, hash, DESC, `= ANY`) | 25 | `indxpath.c`, `selfuncs.c`, `plancat.c` |
| 6 | names, DDL errors and privileges (which relation an error names, where it points, IF EXISTS notices, ownership) | 45 | `namespace.c`, `parse_relation.c`, `tablecmds.c`, `aclchk.c` |
| 7 | the catalog model (RP-1075 a relation per catalog, RP-2124 keyed caches, RP-290, RP-291, RP-1546, oids) | 20 | `catcache.c`, `relcache.c`, `inval.c`; `plan-rp1075-catalog-relations.md` |
| 8 | keys and constraints (unique over arrays and intervals, `bpchar` keys, 23505's fields, cascades) | 20 | `nbtcompare.c`, `ri_triggers.c`, `execIndexing.c` |
| 9 | types (domains, arrays, collations, jsonpath, text search, regex) | 30 | the type's own file |
| 10 | locks and sequences (ALTER TABLE lock levels, FOR UPDATE cursors, sequence CACHE, temp sequences) | 20 | `AlterTableGetLockLevel`, `sequence.c` |
| 11 | the rest (RP-287 GIN / GiST page models, RP-049 `PgHandler` state, RP-013's outside services) | 24 | per item |

Families 1 to 5 are one planner. RP-028 already says the plan choices that
decide row order are only partly PostgreSQL's. The MongoDB side met the same
wall and ported mongod's `PlanEnumerator` as one project
(`plan-plan-enumerator-port.md`). The same decision is asked here as D1:
`secantus-pgplan` builds paths the way `allpaths.c` does (`add_path`, cost
comparison, pathkeys), and EXPLAIN prints the plan that was chosen, in place
of per-shape recognisers. Family 1 is first because 2, 4 and 5 hang their
paths on it.

Order: 6 (it holds RP-1655) and 1 start together, one per lane; then 2 and
7; then 3, 4, 5; then 8, 9, 10, 11.

Under D1, families 1 to 5 are one project with its own plan,
`plan-pg-planner-port.md` (2026-12-20), worked in this session rather than
by `fix_one` lanes. The lanes take families 6 to 11. The first batch,
family 6's 36 items, started on `pg-batch` on 2026-12-20.

### MongoDB

| group | items | approach |
| --- | --- | --- |
| failing gap tests | RM-305, RM-827, RM-10084, RM-10085, RM-170, RM-10048 | first; ordinary fixes |
| structural | RM-843 (write yield), RM-071 (SBE stages), RM-355 (admission ticket points), RM-216 (`currentOp`), RM-1101, RM-1104, RM-363 (interrupt-check lines), RM-899, RM-094, RM-003 | one project each, mongod's mechanism from the r8.2.11 source |
| mongod's own answer varies | RM-556, RM-700, RM-721, RM-087, RM-532, RM-10035, RM-1082 | decision D3 |
| needs an outside binary | RM-008 (mongocryptd), RM-358 (mongot) | decision D4 |
| measurements | section 4, Phase 3 | |
| platform-bound | section 6 | |

## 6. Platform subplans

One session works one server (CLAUDE.md). The budgets are the machines':

| platform | machines | budget | first server |
| --- | --- | --- | --- |
| macOS | the 12-core Mac; the M1 | Mac: 10 cores, two sessions x two lanes x `CARGO_BUILD_JOBS=3`, `SECANTUS_LOAD_CEILING=7`. M1: six cores, two lanes | Mac: PostgreSQL. M1: MongoDB |
| Linux | Ubuntu 24.04 on WSL2; `ubuntu-latest` by dispatch; droplets for Phase 3 and RM-004 | two builders x `CARGO_BUILD_JOBS=4`, `SECANTUS_LOAD_CEILING=12` | PostgreSQL, then MongoDB |
| Windows | the Windows 11 machine; `windows-latest` by dispatch; one VM for W3 | the same 16 cores as the WSL2 box (D7). Both running: one Windows builder x `CARGO_BUILD_JOBS=6` beside one WSL2 builder x `CARGO_BUILD_JOBS=4`. One side idle: the other takes two builders | MongoDB, then PostgreSQL |

A platform's CI runner is used to confirm, by `workflow_dispatch`, what the
local machine shows; a local non-reproduction alone closes nothing
(`plan-linux-postgres.md`, decision 4).

### macOS

The development platform: the bulk of Phase 2 runs here. What has to happen
on a Mac specifically:

- **M1. The deterministic stock.** Section 5, PostgreSQL families on the
  12-core Mac against PostgreSQL 15.20 on port 5415, MongoDB groups on the
  M1 against mongod 8.2.11. Where macOS arm64 and Linux mongod differ, Linux
  is right, and the PR's `mdb-binary` lanes are the check.
- **M2. The WiredTiger panics seen on macOS** (RM-099 in `test-durable`,
  RP-1344 in a live gate): stage each with `invoke rust-stress` and the
  storage test hook at the open and at the close of a store under two
  concurrent gates. A panic is a data-integrity item: it closes only on a
  found cause (D2).
- **M3. The Mac's own harness faults:** RM-815 (mbuf exhaustion with two
  gates, `netstat -m`), RM-018 and RM-019 (nested pytest), RM-116, RP-1334
  and RP-1136 (a server start past 30 s under load), RP-1132, and the
  `test` lane's 30-minute wedge. Each is reproduced under the two-lane load
  that showed it, and the cause is fixed: these are what make a lane's gate
  lie.
- **M4. The gauges this Mac cannot run cleanly:** RM-115 (.NET, a local gpg
  lock), RM-011 (.NET teardown), RM-020 (C gauge, one test inside the full
  run), RM-118 (Go gauge runs a fifth of its set in CI).
- **M5. A macOS lane that is not weekly.** `storage-engine (macos-15)` is
  the only macOS job and it runs on the cron. Add the crates' own
  `cargo test` to it, as RM-10041 does for Windows.
- **M6. Release check:** the arm64 binaries, the `macosx` wheels and the
  launchd service (`secantusd-mdb service install`), from the published
  artifacts.

### Linux

What CI runs on, and where every "Linux only, not reproduced on macOS" item
lives.

- **L1. Phase 0's CI failures**, all of which are Linux runs: the cancel
  bound, the two memory tests, the Docker Hub pull, the C and C++ gauges.
- **L2. MongoDB's Linux-only variances:** RM-10081 and RM-10082 (a yield
  count one off, two red `main` runs this week), RM-1081, RM-1095, RM-10035,
  and RM-543's platform-numbered slot order. Run each file in a loop on WSL2
  beside a load, with the line that moved the count printed (already in
  RM-10082's test). If mongod's own count moves between runs, the comparison
  is wrong and is rewritten to compare what is stable (D3); if ours moves,
  it is a yield-model bug.
- **L3. PostgreSQL's Linux-only items** from `plan-linux-postgres.md`:
  RP-1729, RP-499, RP-848, RP-1652, RP-571, RP-1530, RP-1081 (Phase 1,
  forced, not looped); RP-014 and RP-006 (psycopg timing); RP-1546's oid
  renumbering on `rp-1546-initdb-oid-shift`, which needs the three scope
  answers that branch is waiting for; RP-312 (CI disk) and RP-380.
  Also `tests/backlog/test_rp_catalog_latency.py` in CI's
  `pg-oracle (backlog-long)` lane, which missed a bound twice in the 40
  runs to 2026-12-24 (hand-off from Windows, not reproduced there): RP-1765's
  block of CREATE TABLEs at 400 tables, 6.7 ms against 5.8 ms where the
  bound was 6.6 (run 51626825786, PR #3950), and on `main` the 16 in one
  block, whose later statements took 12 to 54 ms against the first's 5
  (job 157624939786). Loop the file on WSL2 with the server's own timing
  of each statement logged, to tell a stall in the server from the runner.
  And `test_rp_windows_build.py::test_a_finished_session_leaves_no_memory_behind`
  in `pg-oracle (backlog)`, which Phase 0 closed as retention (6 of 6,
  flat from 4,500 sessions): it missed its 10,240 KB bound twice on
  2026-12-25 (hand-off from Windows, where it passed both dispatches of
  `psycopg-windows.yml` that day): 10,632 KB on a dependabot PR (job
  160079264270) and 27,524 KB on PR #3971 (job 160253001373), whose diff
  adds nothing a session allocates. 18 KB a session is near what RP-2123's
  leak was on Windows, so measure the slope again on WSL2 at 1x, 4x and
  16x the sessions on current `main` before calling it retention.
- **L4. Durability on Linux under `--sync-on-commit` through
  `secantusd-mdb`** (RM-004): a droplet that can be hard-reset, as the
  PostgreSQL server's test did. WSL2 cannot stand in for a power cut.
- **L5. The Phase 3 campaign:** droplets for the published numbers, `perf`
  on WSL2 for the budgets.
- **L6. Release check:** the x86_64 binaries (glibc 2.35), the `manylinux`
  wheels, the crates, a systemd service install, on a clean Ubuntu.

### Windows

The newest platform. The MongoDB port is done and green weekly; this is what
it left, and the PostgreSQL server's turn.

- **W1. RM-10052: 23 regression tests cannot pass on Windows.** Two are the
  server's (`getDiagnosticData`'s process name, the `diagnostic.data` path
  separator) and are fixed against mongod for Windows. The rest are the
  tests': one helper that stops a server cleanly on each platform, and an
  `only_on` with a written reason for the signal tests.
- **W2. RM-10041:** `cargo test` for the WiredTiger-linked crates in the
  weekly Windows cell. Whatever fails there is fixed in the same PR.
- **W3. RM-10042, and power loss.** A Windows VM (Hyper-V on the machine, or
  a cloud one) with the service installed, scripted to shut down and to be
  powered off while writing. It checks PRESHUTDOWN (`mongod.lock` released,
  no journal recovery at boot) and, since the VM exists, that an
  acknowledged `j: true` write survives a power-off: crash durability on
  Windows has so far been `TerminateProcess` only.
- **W4. `secantusd-pg` on Windows as a shipped binary**, after W5 (D5): the
  release target, then the weekly lane's PG half stops skipping, the wheel carries it,
  and the PostgreSQL backlog's regression tests run there (#3835 started
  this). What fails is fixed as it is met.
  Progress (2026-12-25, the Windows session): the release target is in
  `release-pg-binaries.yml` with `dry_run` / `source_ref` inputs, and
  `scripts/build_pg_release.sh` builds the three stages on Windows
  (measured on the Windows machine: instrumented build 16 min, the final
  fat-LTO build 33 min at two cargo jobs; 73 MB, no VC++ runtime DLL, smoke
  5 of 5). The wheel builder already takes the archive when a release has
  it. The kill loop's PG half and the binary's smoke test run weekly in
  `psycopg-windows.yml`, where a `secantusd-pg.exe` is built. So do the
  backlog's tests, against PostgreSQL 15.20's Windows build
  (`.github/actions/pg15-windows`): on run 51790408240 (2026-12-25) 10,008
  regression tests passed in 40 min, the latency file's 13 alone, and
  `verify` read 185 OPEN, 34 UNCHECKED; the gauge started and reported
  5,060; the whole job took 100 min.
  Released (2026-12-26): `secantusd-pg-v0.1.0-beta.22` carries the Windows
  `.zip` and `.tar.gz` built by Actions (run 51942706583). The published
  `.zip` matched its `.sha256` on the Windows machine, the binary reports
  the release commit's `crates/` tree, and it served psycopg a smoke
  (priced EXPLAIN, COPY, a temporary view). Left: its crates, which wait
  on the MongoDB line's (Hand-offs), then the site's tag and post
  (branch `website-pg-0.1.0-beta.22`), and the wheel (W8).
- **W5. RP-2116:** done (2026-12-24). Ordering under a libc collation was
  refused on Windows (Joe, 2026-12-11: refuse now, build the comparator
  later). PostgreSQL compares with `_wcscoll_l`, which is
  `CompareStringEx(SORT_STRINGSORT)` tie-broken by the bytes, and no Windows
  sort key matches it, so these collations have a comparator path beside
  the byte keys: #3944, then the grouped ORDER BY, `WITHIN GROUP`, `IN` over
  arrays and partition bounds. W4 and D5 no longer wait on it.
- **W6. RP-268:** closed under D2 (b) (2026-12-25). A COPY between two
  connections failed 40001 once on a Windows runner and never again. Its
  interleavings are forced through the storage's test hook
  (`crates/secantus-pg/tests/embedded.rs`,
  `a_copy_between_two_open_transactions_*`, which carries the history): each
  row write of each statement held while the other connection runs each of
  its own, and each block's move to a new snapshot held between its rollback
  and its replay. None fails, and the two transactions write no row in
  common. The Windows lane runs them, and the gauge's server now logs the
  row and cause of any 40001 (`SECANTUS_PG_CONFLICT_LOG`). Found on the way
  and fixed: a COPY FROM STDIN sent in the extended protocol never answered
  its Sync.
- **W7. RM-137:** the WiredTiger build cache does not cover Windows, which
  keeps the full lane weekly. Cache the built WiredTiger by its submodule
  sha and patch list. If the lane then fits a PR, Decision 6 of the Windows
  plan can be asked again.
- **W8. Release check:** the first Actions build of the PGO binary and the
  `win_amd64` wheels (dry run first), `pip install`, the in-process
  `MongoServer`, `service install` as an SCM service, on a clean Windows.

### Hand-offs

A line here is a finding one platform or server session cannot fix itself
(rule 3): platform, reproduction, who found it.

- MongoDB line, crates.io (found by the Windows PostgreSQL session,
  2026-12-26): the `secantusdb-v0.5.3-beta.200` crate publish (run
  50892278815) stopped at `secantus-admin`, a new crate: "Trusted
  Publishing tokens do not support creating new crates. Publish the crate
  manually, first". The crates after it in the order never went up:
  crates.io has `secantus-storage` and `secantus-mdb` at beta.199. So
  `secantusd-pg-v0.1.0-beta.22`'s publish (run 51942706594) refused:
  "the pg line depends on crates not on crates.io yet: secantus-storage
  0.5.3-beta.200". An owner publishes `secantus-admin` once by hand;
  then re-run 50892278815, then 51942706594 (the script skips what is
  already published).

- MongoDB, Linux, C gauge (validate dispatch 50558949157, 2026-12-20; found
  by the Mac's PostgreSQL session): `/command_monitoring/legacy/find`, a
  `find` with `sort`, `skip: 2`, `hint` and `max` on `_id`, returned
  `_id` 3, 4 and 5 where the driver's expectation is 4 and 5 (the skip is
  not applied); `/bulkwrite/many_namespaces` ran to the 600 s test timeout
  (`Condition 'bwr.res' failed`). Neither failed in the 2026-10-16 report.
- MongoDB-server store mode, Linux CI (`rust-storage
  (storage-nonlogged)`, run 50568239810 job 156033877742, 2026-12-20, on
  PR #3868, which changes no Rust; found by the Mac's PostgreSQL session):
  `secantus-storage/tests/txn_budget.rs::without_the_budget_wiredtiger_rolls_the_transaction_back`
  "ended in the insert after 23 MB with WriteConflict" where it asserts
  `TransactionTooLargeForCache`. The lane passed on `main` at 400969417.
  `cache_pressure_error_for` answers WriteConflict when the transaction's
  `txn_bytes_dirty` is at most 0.75 of `cache_bytes_dirty_leaf`, so dirty
  bytes the transaction does not own (a non-logged oplog written on another
  session is the first suspect) can decide it. Again in the logged lane
  (`rust-storage (storage)`, run 51654537455 job 159668537763,
  2026-12-24, on PR #3954, which changes only the PostgreSQL server):
  "ended in the insert after 17 MB with WriteConflict".
- MongoDB server, Linux CI (`mdb-binary (backlog)`, run 50587056796 job
  156092552547, 2026-12-20, on PR #3872, which changes only the PostgreSQL
  server; found by the Mac's PostgreSQL session): RM-711's regression test
  `tests/backlog/test_rm_bucket_catalog.py::test_idle_buckets_expire_past_the_memory_threshold`
  answered `fewer_buckets_than_opened: False` -- the catalog still held all
  21 buckets past the memory threshold. The rerun (job 156102257466) passed,
  so an expiry that depends on timing or on when the memory accounting
  (RM-710) is read.
- MongoDB server, Linux CI (`mdb-binary (live)`, found by the Mac's
  PostgreSQL session on PRs that change only the PostgreSQL server): the
  yield and interrupt-check counts `tests/mongod_live/` compares with
  mongod 8.2 differ by one or two now and then, a different test each
  time. Run 51599120774 job 159483200870 (2026-12-24, PR #3949):
  `test_yield_iterations.py::test_a_cursor_over_more_than_one_buffer_of_groups_and_a_reading_tail_counts_its_pings[match_some-1000-1]`
  counted 104 where mongod counted 106. Job 157399702751 (2026-12-22,
  `pg-batch-ci`):
  `test_an_id_upsert_pings_the_yield_policy_the_express_path_has_not[fam_in_one-3]`
  25 against 23. Job 157624608433 (2026-12-22, `main`): an admission
  count 0 against 1. Job 159520155450 (2026-12-24, PR #3951,
  `mdb-binary (backlog)`): RM-355's
  `test_rm_355_364.py::test_a_transactions_commit_counts_its_interrupt_checks[True]`
  REGRESSED, 15 interrupt checks where mongod counted 17. Run 51895202340
  job 160445647417 (2026-12-26, PR #3977):
  `test_yield_iterations.py::test_a_retryable_find_and_modifys_image_write_pings_its_own_tracker[update_sorted-1]`
  counted 187 interrupt checks where mongod counted 185. A rerun passes, so a count that depends on timing,
  ours or mongod's. Run 51915417937 job 160510071555 (2026-12-26, PR #3979):
  `test_yield_iterations.py::test_a_cursor_left_open_over_a_sub_pipeline_pings_as_each_part_is_asked_for`
  counted 46 interrupt checks on the first command where mongod counted 47.
- MongoDB server, Linux CI (`mdb-binary (live)`, 2026-12-24; found by
  the Mac's PostgreSQL session): `tests/mongod_live/test_yield_iterations.py`
  counted one fewer yield or tracker ping than mongod, a different test
  each run -- on `main` at 5b4852dad (run 51610016334,
  `test_a_hash_join_pings_the_yield_policy_as_its_stages_do`, 28 against
  29) and twice on PR #3951, which changes only the PostgreSQL server
  (run 51620827773: `test_a_sub_pipeline_past_its_trial_or_first_load_pings_a_tracker_for_each`
  365 against 366, then
  `test_groups_read_through_a_cursor_stage_load_in_buffers` and one more,
  12 against 13 and 157 against 158). Its third run passed. A count that
  depends on timing, at the boundary of a yield interval.
- MongoDB server, Linux CI (`mdb-binary (backlog)`, run 51768153782 job
  160038926011, 2026-12-25, on PR #3961, which changes only the PostgreSQL
  server; found by the Mac's PostgreSQL session): RM-216's regression test
  `tests/backlog/test_rm_216_current_op_fields.py::test_a_running_writes_row_counts_its_yields_and_delinquency`
  REGRESSED, `'delinquencyInfo' is not in list` -- a running update's
  currentOp row with `numYields` but no `delinquencyInfo`, against
  mongod 8.2.12; the traceback does not say whose row. Another PR's run of
  the same job at the same time (51767977081) passed it, and the rerun
  passed: a ticket held past the 50 ms delinquency interval or not, so a
  shape that depends on timing.

## 7. Decisions (Joe, 2026-12-20)

Each was put with the most faithful option first; these are the answers.

- **D1. The PostgreSQL planner is one port** (families 1 to 5).
  `secantus-pgplan` builds paths and costs as PostgreSQL 15's `allpaths.c`,
  `joinpath.c`, `joinrels.c`, `costsize.c`, `pathkeys.c` and `equivclass.c`
  do, and EXPLAIN prints the plan that was chosen. Not file by file beside
  the old recognisers, and not more per-shape fixes (2026-11-25 to 12-06
  measured those: 318 closed, 623 filed).
- **D2. What closes an item nobody can reproduce** (about 25). Split by
  severity. (a) A data-integrity item (a panic, a duplicate key, a wrong
  answer with no error: RP-1729, RP-499, RP-1344, RM-099, ...) closes only
  on a found and fixed cause. (b) Any other closes when every interleaving
  its entry suspects has been forced through the storage test hook without
  a failure, its test prints full diagnostics on a miss, and it has run
  clean on its platform's CI runner by dispatch. Its history then moves to
  a comment on that test. This replaces decision 4 of
  `plan-linux-postgres.md` for class (b) only.
- **D3. Comparisons where mongod's own answer changes between runs**
  (RM-556, RM-700, RM-721, RM-087, RM-532, RM-10035, RM-1082's remainder,
  and the yield counts if L2 shows mongod's is the one moving). Measure on
  Linux which part of mongod's answer is stable, compare exactly that, fix
  what of ours differs in it, and record the rest as a `Scope decision`
  line with the measurement.
- **D4. Items that need a binary we do not have.** Obtain mongocryptd and
  mongot once, compare, and close RM-008 and RM-358. RP-013's login methods
  that need an outside service (peer, ident, GSS, SSPI, LDAP, RADIUS, PAM,
  BSD) become a `Scope decision` by name; they stay refused by name.
- **D5. `secantusd-pg` ships for Windows, after RP-2116.** The libc
  collation comparator (W5) first; then the release target, the PG server
  in the `win_amd64` wheel, and the PG half of the weekly Windows lane.
- **D6. Two releases:** one at the end of Phase 0, after a dry-run dispatch
  of the release and PyPI workflows, smoked from the published artifacts on
  all three platforms; and the one that ends the plan.
- **D7. The Windows machine and the WSL2 box are the same hardware.** When
  both work: one native Windows builder at `CARGO_BUILD_JOBS=6` beside one
  WSL2 builder at `CARGO_BUILD_JOBS=4`. Either takes two builders while
  the other is idle. Harnesses that loop or force without building are
  cheap on both sides.
- **D8. Droplets for both RM-004's hard-reset test and the Phase 3
  campaign, on the current account tier**, each created for its run and
  destroyed after it. RM-015's writer-scaling chart is measured at the
  largest size that tier allows, and the page says so; no tier upgrade.
