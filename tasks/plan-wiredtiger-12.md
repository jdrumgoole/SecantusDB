# Plan: move to WiredTiger 12.0, as mongod 8.2 ships it (RM-611)

**Status:** plan, sized from a probe on 2026-12-07. No code yet.

## Why

RM-611: a `$setWindowFields` spill past about 14 MB takes mongod 8.2's size on
disk there and this server's here, because the two run different
WiredTigers. mongod 8.2.11 vendors **WiredTiger 12.0.0** (tag
`mongodb-8.2.11` of `wiredtiger/wiredtiger`). Here `vendor/wiredtiger` is
**11.2.0** (tag `mongodb-7.0.34`; CLAUDE.md says 7.0.33, one patch behind
the submodule). On a 28 MB spill both force-evict pages over
`memory_page_max=10m`; 12.0 reconciles two of them to the file, and 11.2
splits its six in memory.

**Decided (Joe, 2026-12-07):** build the spill engine against WiredTiger
12.0, as mongod 8.2 does. Don't leave the divergence, and don't imitate
12.0's eviction on 11.2.

## Recommendation: move the whole server, not just the spill engine

**Decided (Joe, 2026-12-07):** move both Rust servers to WiredTiger 12.0.

The decision allowed either a second WiredTiger build for the spill engine
or the move to 12.0. This plan recommends the move, for both Rust servers:

- **mongod 8.2 runs 12.0 for its main engine too.** A spill-only 12.0 would
  leave the main store on the engine mongod does not ship. Every other
  WiredTiger-shaped answer (statistics, messages, eviction, compaction)
  would stay 11.2's.
- **A second build cannot sit in one binary as it stands.** Two static
  WiredTigers export the same symbols: `wiredtiger_open`, every `__wt_*`.
  Keeping both needs symbol renaming at the archive level. That means
  `objcopy --redefine-syms` on Linux, `llvm-objcopy` on macOS (not in the
  toolchain today) and something else again under MSVC, in every build that
  links them. The alternative is `dlopen` with private symbols, which the
  static release binaries do not do.
- **12.0 already has what three more open items ask for:**
  - RM-364, the cache wait split into interruptible and mandatory:
    `WT_STAT_SESSION_CACHE_TIME_INTERRUPTIBLE` and `_MANDATORY` exist in
    12.0's `wiredtiger.in`.
  - RM-316 and RM-317, 11.3's compaction estimation and background
    compaction.

  Also, the `txn_updates` statistic we patch in is native in 12.0.

The cost: both Rust servers link it through `secantus-storage`, so the
PostgreSQL server moves too. Its commit throughput rests on the dsync
group-commit patch (below), so its benchmarks are part of the gate.

## What the probe measured (2026-12-07, this Mac)

Probe: a worktree with `vendor/wiredtiger` replaced by `mongodb-8.2.11`. It
applied only the patches that still apply, refreshed
`crates/secantus-wiredtiger-sys/wiredtiger`, and ran the bundled build
(`secantus-wiredtiger-sys`'s CMake path, `CARGO_BUILD_JOBS=3`).

### Patches (`cmake/patch_wt_*.py`)

| patch | kind | on 12.0 |
| --- | --- | --- |
| strict, python, helpers, musl, pyapi | build fixes | apply unchanged |
| `txn_updates` (six files) | a statistic | **retire**: 12.0 has it natively, as key 4004 where the patch assigns 4008 |
| `dsync_group` (`log.c`, `log_slot.c`) | behaviour: group commit under `method=dsync` | **anchors gone**: port needed |
| `fsync_group` (`log.c`) | behaviour: one `fsync` credits every written commit | **anchors gone**: port needed |

The log code was renamed more than rewritten. `log.c` and `log_slot.c` are
2847 and 702 lines (2833 and 688 on 11.2). The internal functions the patches
anchor on moved from `__wt_` to `__wti_`: `log_release`, `log_slot_init`,
`log_force_write` and `log_slot_switch`. `log_sync_lock`, `log_sync_cond`,
`write_lsn`, `sync_lsn` and `WT_LOG_DSYNC` are all still there. So the port
is re-anchoring and re-reading the slot logic, then re-measuring the
throughput each patch was justified by:
- dsync: 30.9k to 37.3k commits/s at 8 clients, `secantusd-pg`, macOS;
- fsync: commits per `fdatasync` against PostgreSQL's, Linux droplet.

### Build

- One build fix: 12.0's top-level `CMakeLists.txt` adds
  `add_subdirectory(tools/checksum_bitflip)`. `scripts/wt_sys_refresh.py`
  strips `tools/`, so the crate build needs that line in `TRIMMED_SUBDIRS`.
  `_build_wiredtiger` and the wheel's CMake build use the whole source tree
  and should not need it (to confirm).
- WiredTiger 12.0 compiled with the crate's flags (`WT_STANDALONE_BUILD=OFF`,
  builtin snappy/zstd/zlib/lz4).
- The trimmed crate source is 13.3 MB on disk and 3.8 MB gzipped, under
  crates.io's 10 MB limit.

### API (`crates/secantus-wt`)

- 12.0 drops six methods: `rename`, `get_rollback_reason`, `join`,
  `upgrade`, `add_extractor` and `flush_tier`. Only `get_rollback_reason` is
  called here (`Session::rollback_reason`).
  - 12.0 replaces it with `get_last_error(session, &err, &sub_level_err,
    &err_msg)`.
  - `bindings.rs` regenerates cleanly (`./inv wt-bindings-refresh`): +1470,
    -1093 lines.
  - That was the only compile error.
- **The rollback classification must change with it.**
  `classify_rollback` reads the reason TEXT for "eviction" or "cache". 12.0's
  messages are "Cache capacity has overflown" and "Transaction has the oldest
  pinned transaction ID". The second matches neither word, so a
  cache-pressure rollback would come out as a retryable `WriteConflict`
  instead of `TransactionTooLargeForCache`. mongod classifies by the
  sub-level code (`WT_OLDEST_FOR_EVICTION`, `WT_CACHE_OVERFLOW`); do the
  same.

### Tests on 12.0

| crate | passed | failed | why |
| --- | --- | --- | --- |
| `secantus-wt` | 23 | 2 | `operation_stats`: `txn_updates` counts 5 and 3 where the patch's tests expect 2 and 1 (native counting differs from the patch) |
| `secantus-storage` | 547 | 7 | six `spill::tests` and one `compact` test |

- **The six spill tests:** `wiredtiger_open` refuses `verbose=[...evict:0...]`,
  because 12.0 names the category `eviction`. The string is
  `mongod_message_config()`, whose own comment already says 11.2's `evict`
  differs from mongod's string. On 12.0 it becomes mongod 8.2.11's exact
  string. The main engine uses the same string, so the server binary would
  have failed the same way.
- **The compact test:** `auto_compact_compacts_in_the_background_and_reports_itself`
  compares the background-compact statistic names, and 12.0 has more of
  them.
- **`txn_updates`:** the arbiter is mongod 8.2.11's `txnNumUpdates`, which is
  what 12.0 counts natively. The RM-364 regression tests in
  `tests/backlog/test_rm_355_364.py` compare against mongod, so they settle
  which count is right. Expect the patch's tests, not 12.0, to be wrong.

### Not yet measured

- The other four WiredTiger-linked crates:
  - `secantus-storage-adapter`;
  - `secantusdb` (`secantusd-mdb`);
  - `secantus-pg`;
  - `secantus-server-py`.
- The wheel's CMake build with the SWIG Python bindings. The deprecated
  `secantus` package still builds WiredTiger, and Rust tests import its
  `Storage`.
- Windows: the release cell and `psycopg-windows`.
- Fidelity against mongod: the backlog verifier, `tests/mongod_live/`, and
  the store hand-off tests both ways.
- Throughput, for both servers.

## Progress (branch `rm-611-wiredtiger-12`)

- **2026-12-07:**
  - Phase 1 is done:
    - `vendor/wiredtiger` is at `mongodb-8.2.11`;
    - the `txn_updates` patch is retired;
    - `tools/checksum_bitflip` is trimmed;
    - the bindings are regenerated.
  - Phase 2's two patches are ported and apply. Their throughput is not
    measured yet.
  - Phase 3's rollback classification and message string are done; the
    config audit is not.
  - Crate tests: `secantus-wt` 23 of 25, `secantus-storage` 553 of 554.
- **Found since the plan, and in scope:**
  - **`txn_updates` and `txn_bytes_dirty` are `no_clear` in 12.0**
    (`dist/stat_data.py`): a statistics reset leaves them. That is the
    probe's 5 against 2. The per-statement share (RM-385) must be taken as
    mongod 8.2 takes it, against the RM-364 and RM-385 regression tests on
    live mongod. Re-check `txnBytesDirty` the same way; it is `no_clear`
    too.
  - **12.0 has 11.3's compaction natively:** `compact`'s `background`,
    `dryrun` and `free_space_target`. `auto_compact.rs` (570 lines) and
    `compact.rs`'s `free_space_target` and `dryRun` model those on 11.2, and
    on 12.0 the background-compact statistics come out twice. The stand-ins
    go, and mongod's `compact` and `autoCompact` run 12.0's own (RM-316,
    RM-317, and the dry-run item). Add about a day to phase 5.
  - **mongod's `TransactionTooLargeForCache` also needs the threshold
    check:** `cacheIsInsufficientForTransaction`, the session's
    `txn_bytes_dirty` over the connection's `cache_bytes_dirty_leaf` against
    `transactionTooLargeForCacheThreshold` (0.75). Without it, mongod reports
    a `WriteConflict` (or `TemporarilyUnavailable` when enabled). Here a
    cache-pressure rollback is always `TransactionTooLargeForCache`. File
    it and fix it with the classification.
  - **mongod 8.2.11 opens with `prefetch=(available=true,default=false)`**,
    a 12.0 key. Include it in the phase 3 audit.
- **2026-12-08, phase 6 (throughput), first pass.** Base is `main` at
  `f71236d99` (WT 11.2, crates tree `51d0686`). The branch is `aa2b6fb6a`
  (WT 12.0, tree `0f73e16`). Every binary's `--version` tree was checked.
  Both arms are patched (dsync on macOS, fsync on Linux). Stock 12.0
  without the patches was not measured, so phase 2's "does 12.0 group
  commits itself" question is still open. Raw results are in the probe
  worktree's `.scratch/bench-mac/` and `.scratch/bench-linux/`.
  - **macOS** (12-core arm64, release builds without PGO, mongod 8.2.11;
    rounds alternate base and branch):
    - **`secantusd-pg` durable:**
      - Insert at 1, 4 and 8 clients: +1.6%, +3.1%, +0.8%.
      - Update at 1, 4, 8 and 16 clients: −0.5%, 0.0%, +0.5%, +0.3%.
      - Insert at 16 clients first read −7.6%. Rerun as five
        alternations: means 39,325 against 38,573, medians 42,273 against
        40,727, both arms noisy (base min 28,044). That is 16 clients
        plus the server on 12 cores. At 8 clients every round agreed
        within 1.6%.
    - **`secantusd-mdb` writer scaling** at 1, 2, 4 and 8 writers: +1.0%,
      −0.7%, +0.7%, −2.3%. The 8-writer branch runs spread from 25.5k to
      31.6k.
    - **Latency:** all nine workloads within ±1.7%.
    - **Clean.** The wheel's CMake build also builds 12.0 with the full
      patch list on macOS (a phase-7 item).
  - **Linux `secantusd-pg`** (`bench/do_pg_bench.py --server-ref`, new on
    this branch):
    - c-16 server, two c-8 client droplets, lon1, ext4 at about 17k
      fdatasync/s, PostgreSQL 16.16 the control.
    - Two rounds in opposite orders, because round 1 (base first) saw the
      control drift down.
    - Change in our ops/s, branch against base, round 1 / round 2, then
      relative to the control:

      | workload | clients | ours | against PG 16 |
      | --- | --- | --- | --- |
      | insert, one table each | 1 | −4.6% / −7.4% | −7.3% / −9.3% |
      | insert, one table each | 4 | −0.8% / +3.7% | +0.4% / +10.0% |
      | insert, one table each | 8 | −3.2% / +0.4% | −2.0% / +4.1% |
      | insert, shared table | 8 | −3.9% / +0.4% | −1.0% / +2.8% |
      | update by primary key | 1 | −4.2% / −4.0% | +6.5% / −5.5% |
      | update by primary key | 4 | −6.1% / −4.3% | −2.6% / −2.0% |
      | update by primary key | 8 | −9.1% / −7.7% | −0.4% / −3.3% |
      | select by primary key | 1 | −1.2% / −1.2% | +14.4% / −1.1% |
      | select by primary key | 4 | −3.0% / +1.0% | +5.7% / +3.7% |
      | select by primary key | 8 | −5.9% / +1.5% | −2.2% / +3.4% |

    - Group commit holds: insert at 8 clients is flat. The patch's own
      win was +10–18%.
    - **Not yet explained, so it blocks the PR:**
      - Update falls 4–9% in both orders.
      - Single-client insert falls 5–7%, and 7–9% against the control, in
        both orders.
    - The control's update rows also fell in both orders. `do_pg_bench`
      runs all PostgreSQL trials of a workload and then all of ours, so
      the control doesn't cancel what happens during our trials.
    - Ruled out by reading the source:
      - the sys crate's `build.rs` is unchanged;
      - the x86 CRC32 sources and their selection are unchanged.
    - 12.0 dropped Linux's `WT_BUFFER_ALIGNMENT_DEFAULT` 4096 (O_DIRECT
      only); not expected to matter.
    - **The follow-up A/B (2026-12-08) doesn't reproduce it.** Setup:
      - one c-16 droplet, clients on loopback;
      - three arms, six rounds, each arm in each position twice:
        - A: base;
        - A0: base with `SECANTUS_WT_CONFIG_EXTRA=buffer_alignment=0`;
        - B: branch;
      - per cell, the server's own CPU and the disk's writes, bytes,
        flushes and flush time.

      Results, median of six rounds against A:

      | cell | A ops/s | A0 | B |
      | --- | --- | --- | --- |
      | insert, 1 client | 3,081 | +1.9% | +1.8% |
      | update, 1 client | 1,540 | −2.5% | −3.7% |
      | update, 4 clients | 5,358 | −1.2% | +0.6% |
      | update, 8 clients | 8,482 | +0.3% | −0.6% |

      - CPU per statement, flushes per statement, flush time and KB
        written are the same in all three arms. The one exception is
        update at 1 client: flush time is 0.062 ms on A against 0.069 on
        both A0 and B, and CPU is +2.6% on B.
      - A `perf` profile of update at 8 clients is the same on A and B
        (same functions, same order, each within about 0.2 points).
    - **Explained:**
      - What's left is update at 1 client, −3.7%.
      - The 128-byte log alignment arm (A0) shows −2.5% of it.
      - WiredTiger 11.2 on Linux sets the log's allocation size to
        `max(buffer_alignment, 128)`, and `buffer_alignment` defaults to
        4096 there (`cmake/configs/x86/linux/config.cmake`).
      - 12.0 dropped O_DIRECT, and its log always uses `WTI_LOG_ALIGN`
        (128), so back-to-back commits rewrite the same 4 KB page.
      - macOS never had the 4096 default, which is why the Mac shows
        nothing.
      - mongod 8.2 on Linux runs 12.0 the same way. Restoring 4 KB
        padding would take a WiredTiger patch that departs from mongod's
        engine. Not proposed for a 2.5% single-client cost.
    - **Why the droplet rounds saw −4% to −9%:**
      - Each arm there was one 30-minute sweep, so a slow stretch moves
        every update row of a sweep together.
      - The alternated design, the stronger one, doesn't reproduce it.
      - The A/B used loopback clients, not the client droplets. A
        network-only effect would need a third run to rule out, and
        nothing in the profile or disk counters points to one.
    - **Phase 6 is passed on Linux for `secantusd-pg`.**
- **2026-12-08, phase 2's open question: stock 12.0 doesn't group commits
  enough, so the fsync patch stays.**
  - Setup: one c-16 droplet; the branch built twice, as shipped (B) and
    with the two group-commit patchers left out of the sys-crate refresh
    (S, `log.c` checked unpatched); loopback clients; six alternated
    rounds; insert at 1/4/8/16 clients, update at 8.

    | cell | B ops/s | S | B flushes/op | S flushes/op |
    | --- | --- | --- | --- | --- |
    | insert, 1 client | 3,146 | −0.3% | 1.00 | 1.00 |
    | insert, 4 clients | 9,814 | +0.4% | 0.79 | 0.98 |
    | insert, 8 clients | 14,536 | −7.7% | 0.54 | 0.70 |
    | insert, 16 clients | 17,848 | −11.5% | 0.30 | 0.39 |
    | update, 8 clients | 8,190 | −1.3% | 0.77 | 0.91 |

  - At 8 and 16 clients every stock round is below every patched round.
  - 12.0 groups some commits by itself (flushes per commit below 1), but
    the patch saves a further fifth to a quarter of the flushes. That's
    the patch's original +10–18%, now +8% and +13%.
- **2026-12-08, phases 3–5 (MongoDB side):**
  - `transactionTooLargeForCacheThreshold` and mongod's threshold check:
    RM-1097, fixed.
  - An oversized transaction's `InternalError` debug dump: RM-1096, found
    while working it and fixed.
  - Per-statement `txn*` statistics on 12.0: the RM-364 and RM-385
    regression tests pass.
  - `compact` / `autoCompact` are 12.0's own: RM-316 and RM-317 retired,
    44 comparisons with mongod pass.
  - Config audit: no key 12.0 removed is used anywhere; `prefetch` added
    to the MongoDB server's open string.
  - The dirty-budget guard stays: with it off, our server stalled at 13%
    dirty where mongod's WiredTiger rolls the transaction back (its
    cache-stuck test never fires for us). It now answers as mongod
    answers that rollback. Why it never fires is not yet diagnosed.
- **2026-12-09, the stall diagnosed; the guard retired on the MongoDB
  server (Joe):**
  - The cache-stuck test did fire (aggressive score 100, our transaction
    the only one pinned). But a statement's catalog checks ran ahead of
    the transaction's scope, on a pooled session with no updates, which
    WiredTiger never rolls back: the check waited in eviction until the
    60 s lifetime reaper ended the transaction (then `InternalError:
    transaction already closed`). The checks now read on the
    transaction's session (`with_user_transaction_checks`), as mongod
    reads everything on the transaction's recovery unit.
  - A rollback's reason is kept at the failing call
    (`secantus_wt::take_last_rollback`): a cursor closing on the way out
    reset the session's own, and a cache-pressure rollback read as 112.
  - 256 MB cache, 1 MB documents, guard off: rolled back at 50 MB in
    1.2 s, answered 388 `writeError` (mongod 8.2.11: 90 MB, 1.1 s).
  - The guard is `StorageOptions::txn_dirty_budget`, off for every
    MongoDB-server store and kept for the PostgreSQL server's.
- **2026-12-08, phase 4 (crate tests), green:**
  - `fmt` and `clippy -D warnings`: all seven WT-linked crates, plus the
    workspace's commands and server crates.
  - Tests:
    - `secantus-wt` 25/25 (23 before);
    - `secantus-storage` 556/556;
    - `secantus-storage-adapter` 471/471;
    - `secantusdb` 31/31;
    - `secantus-pg` 519/519;
    - `secantus-commands` 778/778.
- **2026-12-08, phase 5 (fidelity).** Debug builds of both servers at one
  crates tree, mongod 8.2.11, PostgreSQL 15.20 on 5415.
  - `tests/mongod_live`: 3,577/3,577.
  - **MongoDB verifier:** 18 open, the rest passing, except the items
    below.
    - **WiredTiger 12 regressions found and fixed:**
      - **RM-723 ×2, RM-756:** 12.0 refuses an unforced oldest or stable
        timestamp behind the current one, which 11.2 ignored, so the
        server would not open a killed mongod's store. Timestamps now only
        move forward.
      - **RM-1096 under load:** 12.0 itself rolled an oversized
        transaction back mid-insert. That is now the reached document's
        `writeError`, as on mongod.
      - **RM-305:** the test pinned 11.2's four startup messages. On 12.0
        the server writes mongod's fourteen exactly, and the test asserts
        those.
    - **Not RM-611:**
      - RM-690: the reference mongod's own socket mode on macOS is
        `0o5777`, so the test's literal is Linux's.
      - RM-688: dbCheck throttle batches move under the verifier's
        parallel load; 45/45 alone, twice.
  - **PostgreSQL verifier:** 344 open. Nothing from RM-611:
    - RP-1765: a latency ratio under load; passes alone.
    - RP-1763: the shared reference cluster has `citext` and `pg_trgm`
      installed.
    - RP-1546 `FIXED?`: expected on the macOS reference, per its
      docstring.
- **2026-12-08, phase 7:**
  - CLAUDE.md, the README, the build-and-test skill and the current-state
    comments name 12.0.
  - Cache keys include the WT gitlink, so they invalidate themselves.
  - `wt-sys.yml` dispatched with Windows: Linux, macOS and Windows green.
  - `psycopg-windows` dispatched: WiredTiger 12 built and linked
    (226/226). The run then failed in `secantus-pgplan`, which has not
    compiled on Windows since 2026-12-02. `main`'s weekly run fails the
    same way. Filed as RP-2116.
  - **Linux `secantusd-mdb`** (`invoke do-perf`'s `perf`; one s-8vcpu-16gb
    droplet; base then branch; mongod 8.0.38 the control):
    - The droplet is noisy (shared vCPU). mongod's own latency moved −6%
      to −19% between the runs, and single scaling runs spread 20–30%.
    - Against mongod, seven of nine latency workloads are within ±5%.
      Insert (+10%) and aggregate_multistage (+14%) moved because mongod
      sped up more than ours did; our raw times fell 8% and 7%.
    - Our writer medians rose at every count: +6%, +10%, +17%, +1%.
    - No regression this droplet can see, but it can't resolve one below
      about 10%.

## Phases

Each phase ends green before the next starts. Work in one worktree on one
branch and land it as ONE PR, since the vendor bump and the patch ports
cannot land apart (an unpatched 12.0 loses group commit). The PR says the
PostgreSQL server links it.

1. **Vendor.**
   - Point `vendor/wiredtiger` at `mongodb-8.2.11`.
   - Add the `tools/checksum_bitflip` trim to `wt_sys_refresh.py`.
   - Drop the `txn_updates` patch from both patch lists
     (`cmake/apply_wt_patches.cmake`, and `scripts/wt_sys_refresh.py`'s
     `PATCHES`, which `rust_tasks.py` reads), and delete the script.
   - Refresh the crate source and the bindings.
   - *Half a day.*
2. **Port the two group-commit patches.**
   - Re-anchor to the `__wti_` names and re-read the slot and sync logic
     against 12.0. Don't port blind: the patch docstrings state the
     invariants.
   - Run `tests/test_wt_dsync_group_patch.py` and
     `tests/test_wt_fsync_group_patch.py`.
   - Re-measure the dsync numbers on macOS (8 clients, `secantusd-pg`) and
     the fsync ratio on the Linux droplet, with stock 12.0 as the baseline.
   - If 12.0's stock code already groups commits, measure that and retire
     the patch rather than port it.
   - *One to two days; the riskiest phase.*
3. **API and configuration.**
   - `rollback_reason` becomes `get_last_error`, classified by
     `sub_level_err` as mongod does.
   - `mongod_message_config()` becomes mongod 8.2.11's exact string
     (re-measure it from mongod's `Opening WiredTiger` line).
   - Audit every `wiredtiger_open`, `create` and `alter` config both servers
     build for keys 12.0 refuses. The probe hit one, in a string shared by
     every open; the server binaries' strings were not exercised.
   - *Half a day.*
4. **Crate tests.**
   - `cargo fmt` / `clippy -D warnings` / `test` in each of the six
     WiredTiger-linked crates, each from its own directory.
   - Fix the three expectations above against mongod, not against 12.0's
     answer alone.
   - *Half a day.*
5. **Fidelity against mongod.**
   - Build both server binaries and run `python tools/backlog.py verify`
     (both files), `tests/mongod_live/`, and the store hand-off tests both
     ways.
   - The RM-611 gap test should go `FIXED?`: close it. Check RM-364, RM-316
     and RM-317 for `FIXED?` too, and re-scope each to what 12.0 still
     leaves.
   - A newly failing regression test is a 12.0 behaviour change: diagnose
     it, never deselect it.
   - *One day.*
6. **Throughput gate.**
   - Run the MongoDB latency and concurrency benchmarks and the PostgreSQL
     commit benchmarks, before and after, on this Mac and the Linux droplet.
   - A regression blocks the PR until explained. Don't publish website
     numbers from this branch; regenerate them at the next release, as
     usual.
   - *Half a day.*
7. **Builds and CI.**
   - The wheel's CMake build (SWIG), `wt-sys.yml`, `crates-package.yml`, the
     release workflows' Windows cell, `psycopg-windows`, and the CI caches
     keyed on the WiredTiger source.
   - Update CLAUDE.md's vendored-version line and the `build-and-test`
     skill.
   - *Half a day plus CI time.*

**Size: about five to seven session-days.** Phase 2 carries most of the
uncertainty. The probe got a 12.0 build to compile and pass 570 of 579 crate
tests in about an hour, so the vendoring itself is not the cost; the
measurement is.

## Store format

12.0 writes the files mongod 8.2 writes. Store format 14 (mongod 8.2's
layout) does not change, so no `secantus.format` bump. A store written by a
12.0 build will not open in a pre-move build. There are no users to warn
(2026-11-20), but say it in the changelog fragment.

## Not in scope

- Anything that only makes sense in a multi-node deployment.
- New 12.0 features mongod 8.2 does not use.
- The `disaggregated` / page-log methods 12.0 adds (`add_page_log`,
  `get_page_log`).

## RM-611 closed (2026-12-08)

The engine move left the 28 MB window spill at 4096 bytes against mongod's
73728, with both servers on the same WiredTiger 12.0 spill engine. The rest
was how the stage used its table:

- mongod truncates the table at each new partition
  (`PartitionIterator::resetCache` → `SpillableDeque::clear` →
  `truncateSpillTable`) and restarts its record ids.
- mongod measures the table once more when the stage ends
  (`SpillableDeque::finalize`), keeping the larger size.

This server now does both, and the gap test passes (73728 on three runs out
of three). It is now a `backlog_fixed` regression test.
