# Plan: writes yield and release their locks, as mongod's do (RM-843)

**Status:** 2026-12-09: slice 0 done (source re-read, probes, gap tests);
slice 1 landed in part (`CollLock` with `IX` / `X`; see "Progress" at the end).

**Decided (Joe, 2026-12-09):** the faithful redesign. A write statement
yields and releases its locks as mongod's does, and re-checks each document
after a yield. Not a narrower fix (a per-document lock for same-document
writers only): the mechanism is mongod's own.

## What mongod does (r8.2; re-read against the r8.2.11 source on 2026-12-09, corrections in "Corrections")

The mongod source is not on this box. What follows is the model from r8.2.x
(`src/mongo/db/exec/`, `query/plan_executor_impl.cpp`,
`query/plan_yield_policy*.cpp`) and the probe in the item. Slice 0 re-reads
each file and corrects this section first.

- A write runs as a plan executor (`DeleteStage` / `BatchedDeleteStage` /
  `UpdateStage` over a `FETCH` / `IXSCAN` / `COLLSCAN` child). Its
  `PlanYieldPolicy` is `YIELD_AUTO` for a non-transaction write: before
  each `work()` call the executor checks `shouldYieldOrInterrupt` (the
  `internalQueryExecYieldIterations` count or `internalQueryExecYieldPeriodMS`,
  10 ms, whichever comes first), and yields.
- A yield is `saveState()` on the stage tree (the cursors detach, the stage
  remembers its place and any `WorkingSetMember` it holds as "needs fetch"),
  **abandon the storage snapshot, release every lock** the operation holds
  (`Locker::saveLockStateAndUnlock`, the ticket returned to the admission
  control: RM-355), run the yield hook (check for interrupt, optionally
  wait on the `setYieldAllLocksHang` failpoints), then take the locks and a
  ticket again (`restoreLockState`) and `restoreState()`.
- After the restore, a document the stage staged before the yield is
  **fetched again** (`WorkingSetCommon::fetch` /
  `WorkingSetMember::makeObjOwnedIfNeeded` and the `needsFetch` state: the
  `RecordId` is looked up in the new snapshot); a record that no longer
  exists is skipped (`DeleteStage`: "document is gone", the write moves on).
  `BatchedDeleteStage::_deleteBatch` and `DeleteStage::doWork` call
  `ensureStillMatches` (`write_stage_common.cpp`): if the member's
  snapshot id differs from the current one, the document is re-read and the
  query's `MatchExpression` is applied again; a document that no longer
  matches is **not deleted** (and does not count in `n`). `UpdateStage` does
  the same (`UpdateStage::transformAndUpdate`, "the document may have
  changed since we saw it": `ensureStillMatches`, then the update is
  applied to the fresh image).
- A concurrent write to the same record while the writer holds a storage
  snapshot is `WriteConflict` at `commit` / at the `remove` / `update`
  (WiredTiger `WT_ROLLBACK`): `writeConflictRetry` aborts the unit of work,
  yields (backoff, a yield of the locks), and runs it again from a fresh
  snapshot, which re-reads the record. That is the path for two writers on
  one document that are *both* in flight; `ensureStillMatches` is the path
  for a document that changed *between* the stage reading it and its
  deleting it across a yield.
- Writers hold the collection lock in `IX` (`w`), not `X`: two statements
  on one collection run together and the storage engine's document-level
  concurrency (WT snapshots, write conflicts) arbitrates. The probe in the
  item shows the consequence: the `update` at 0.7 s is admitted while the
  `deleteMany` is still scanning, returning `nModified` 1.

## What this server does now

- `crates/secantus-storage/src/lib.rs` `coll_lock(db, coll)` returns one
  `Arc<Mutex<()>>` per collection; every write takes it (`update_matching*`,
  `delete_matching*`, inserts, DDL: about 25 call sites) and holds it for the
  whole statement, including the scan: `delete_matching_single_txn`,
  `delete_matching_chunked`, `update_matching_single_txn`,
  `update_matching_chunked` take it before the scan and drop it at the end.
- `crates/secantus-commands/src/lock_manager.rs` models mongod's *reported*
  hierarchy (Global / Database / Collection in `r` / `w` / `R` / `W`, with
  counting for `serverStatus.locks`) separately from this mutex. The
  second is what actually serialises writers; the first only counts. A
  yield here re-takes the reported locks without releasing them (RM-1101's
  text, the "yield keeps its ticket" bullet in RM-355).
- The batched delete already models the *test* half: rows staged before a
  yield are re-tested (`delete_batch`'s `batched && at != now`, RM-501),
  but nothing can change the document in the meantime, because no other
  writer is let in. The WT-level conflict machinery exists
  (`StorageError::WriteConflict`, `retry_write_conflicts`) and is what
  writers on different collections already rely on.

## Design

Two changes, in this order, each a separate PR-able slice:

1. **Writers take the collection lock as `w` (shared among writers), not as
   a mutex.** What the mutex protects besides write ordering has to be
   found first (slice 1): index/size counters (`sizes.adjust`), the
   `__sql_catalog__`, `note_row` / undo bookkeeping, the oplog's mint order,
   and DDL's exclusion (DDL still takes `W`, so the mutex's real job
   survives as the lock manager's `W`). Replace `coll_lock`'s mutex with the
   lock manager's real `IX` / `X` (the manager already waits with the
   deadline and counts), so a write holds `IX` for its statement and DDL's
   `X` excludes it.
2. **A write's scan yields: it releases `IX` and its ticket at each yield
   point and re-takes them** (`deadline::yield_point` is the existing hook
   and already counts yields), and the staged documents are re-fetched by
   `RecordId` in a fresh snapshot afterwards, re-tested
   (`write_matches`) and skipped when gone or no longer matching. For
   `update`, the update is applied to the fresh image.

The scan's storage snapshot is abandoned at the yield (the statement txn
`with_statement_txn` ends and a new one begins at restore), which is what
makes `WriteConflict` the arbiter for two writers on one document, as in
mongod. No per-document lock of our own: that would be the stand-in the
item's decision rules out.

## Slices (each with its own gap test, in `tests/backlog/`)

Each slice's gap test asserts mongod 8.2.11's answer and fails until the
slice lands; ids are filed with `python tools/backlog.py ids` when a slice is
opened (the plan does not reserve any).

0. **Re-read the source and probe.** Correct the "What mongod does"
   section against r8.2.x. Probe three more shapes on mongod 8.2.11 (macOS
   and `mongo:8.2.11`): an `update` of the same document vs an `update`
   (both succeed, last wins, `WriteConflict` retried internally); two
   `deleteMany`s of overlapping sets (each `n` sums to the document
   count); an `insert` to the collection during a slow `updateMany`
   (lands at once). Gap test per shape in
   `tests/backlog/test_rm_843_concurrent_write.py`, beside the existing one
   (`test_an_update_does_not_wait_for_a_running_delete_many`).
1. **Locks.** Inventory every `coll_lock` user (25 call sites,
   `secantus-storage/src/lib.rs`: use `graphify query` / grep) and what
   each relies on the mutex for. Move the write-ordering invariants
   (oplog mint order, size-store updates, TTL) onto what mongod uses
   (the oplog slot / `oplogSlot` ordering and WT's own atomicity) one
   invariant at a time, each with a test. Gap test: two statements on one
   collection are concurrently in flight (`$currentOp` shows both running;
   `serverStatus.locks` shows `Collection: {w}` held by both).
2. **Single-statement yield for `update` / `delete`.** The unbatched
   `delete_matching_single_txn` and `update_matching_single_txn` stop
   holding the lock across the scan: yield at `yield_point`, release,
   re-take. Gap test: RM-843's own test, for `update` vs `updateMany`.
3. **Batched / chunked paths.** `delete_matching_chunked`,
   `update_matching_chunked`: release between chunks and at yields; a staged
   row re-fetched by RecordId after a yield, skipped when gone, re-tested
   when its snapshot changed (extends the `at != now` re-test to a real
   re-read). Gap test: RM-843's `deleteMany` case (`n` 0, `nModified` 1 at
   0.71 s).
4. **`findAndModify`, `bulkWrite`, multi-statement `update` / `delete`
   batches** (statement by statement, each yielding), and a write inside a
   transaction (keeps its locks to commit, as mongod: no change; a test
   pins that).
5. **Yield and admission.** A yield returns the execution ticket and takes a
   second (RM-355's "yield keeps its ticket" bullet), so a request waiting
   on one is let in. Closes that part of RM-355 and the yield bullet of
   RM-1101.
6. **Close.** Delete RM-843 and its leftovers, regression tests re-marked,
   changelog fragment naming each.

## Risks and what the PG server shares

- `secantus-storage` is linked by the PostgreSQL server (`secantus-pg`) as
  well as by the MongoDB crates (`secantusdb`, `secantus-server`,
  `secantus-server-py`, `secantus-storage-py`, `secantus-storage-adapter`).
  `coll_lock` is the MongoDB write path's; check what `secantus-pg` calls of
  it (it uses its own transaction layer, so likely nothing, but slice 1
  proves it) and say in each PR that the other server links the crate. A
  session works on one server only: this plan is the MongoDB side's.
- Durability and ordering: the mutex also orders the oplog and the size
  store. Weakening it without moving those invariants first is silent data
  loss; slice 1 is a gate, not a formality. The stress harness
  (`invoke rust-stress`) runs concurrent writers against it after every
  slice.
- Per CLAUDE.md, a `WriteConflict` or panic under that stress is a bug to
  diagnose, never to retry past.
- Index builds, TTL deletes and `renameCollection` take the collection's
  `X`; each must still exclude writers (RM-084's cases).

## Corrections from the r8.2.11 source (slice 0, 2026-12-09)

Read from `src/mongo/db/exec/{write_stage_common,delete_stage,batched_delete_stage,update_stage}.cpp`
and `query/plan_yield_policy.cpp` at tag `r8.2.11`:

- `ensureStillMatches` (`write_stage_common.cpp`) refetches the document and
  re-applies the query's `MatchExpression` **only when the member's
  snapshot id differs from the recovery unit's current one** (that is, after
  a yield or a write conflict retry abandoned the snapshot). It returns
  false when the document is gone or no longer matches.
- On false, `DeleteStage` / `UpdateStage` **skip the document** (return
  `NEED_TIME`) -- except `shouldRestartDeleteIfNoLongerMatches` (a
  `findAndModify` remove with a sort: `returnDeleted && !sort.isEmpty()`) and
  `shouldRestartUpdateIfNoLongerMatches` (an update with a sort: `findAndModify`
  or `updateOne`), which **throw a WriteConflict** so the command's own
  `writeConflictRetry` runs the whole search again. The plan had only the
  skip.
- A write conflict inside `deleteDocument` / `updateDocument` is caught by
  `handlePlanStageYield` (stage-level), which yields and **retries that one
  document** (`_idRetrying`), not the statement. This server retries the
  whole statement (`retry_write_conflicts`), which re-reads every document
  and arrives at the same answer for the probes, but costs a rescan.
- `PlanYieldPolicy::performYieldWithAcquisitions` (the path for writes, which
  hold `CollectionAcquisition`s): remove the stale `CollectionPtr`s, **abandon
  the snapshot**, `checkForInterrupt` (yield points ARE the interrupt
  points, before locks are released), run `afterSnapshotAbandonFn`, yield the
  transaction resources (locks and ticket), run `whileYieldingFn`, restore.
  `getPolicyOverrideForOperation` makes a write inside a multi-document
  transaction `INTERRUPT_ONLY`: no yield, locks kept to commit (slice 4's
  "no change" is confirmed).
- **Probed (macOS arm64 mongod 8.2.11): the scan of a yielded `updateMany`
  reads at the new snapshot and reaches a document inserted meanwhile**
  (`nModified` 2 over one slow document and an insert 0.7 s in). The plan's
  slice 0 guessed the opposite for its "insert during updateMany" shape.
  This is the part of the redesign still open: this server reads all
  candidates at one snapshot.
- Probed: two `update`s of one document (one a slow `updateMany`) both
  modify, `$inc`s accumulate (11 = 1 + 10); two overlapping slow
  `deleteMany`s delete each document once (the `n` sum to the count).

## Progress

- Slice 0: done. Gap tests in `tests/backlog/test_rm_843_concurrent_write.py`.
- Slice 1 (locks): `Storage::coll_lock` now returns a `CollLock` with mongod's
  `IX` (any number of holders) and `X` (excludes everything; a waiting `X`
  holds back new `IX`). The invariants the mutex gave a statement that writes
  documents were checked: sizes are a locked slot (`sizes.rs`), `_id` index
  entries raise write conflicts for racing writers (`note_id_index_conflict`),
  unique-index claims are `overwrite=false` index inserts, the oplog mints
  under its own mutex and already runs across collections in parallel.
  Converted to `IX`: `update_matching_core`, `update_matching_chunked`,
  `delete_matching_single_txn`, `delete_matching_chunked`, `replace_by_id`,
  `delete_by_id`, and `insert_chunk` for an existing collection that is not
  capped or a time series (re-checked under the lock; an implicit create,
  `system.profile` and every write inside a user transaction keep `X`).
  Left on `X`: the other ~20 call sites (DDL, index builds, TTL, `collMod`,
  `findAndModify`'s by-`_id` paths, `lock_matching`, moves, repair, check).
- Slices 2-3 (yield releases `IX`, re-fetch by RecordId at a new snapshot):
  not started. They need the scan restructured so the candidate read is
  incremental and the statement can end its WiredTiger transaction at a
  yield, which changes the statement's atomicity (mongod's is per
  document, here per statement or chunk): a decision to take with the
  design in front of Joe.
- Slices 4-5, 6: not started.

### Progress, second PR (2026-12-09, Joe: per-document atomicity, as mongod)

- Slices 2-3 for the multi-document writes: they were already per-chunk
  transactions re-fetching each row (`update_chunk_txn`, `delete_chunk_txn`:
  the bytes compared where mongod compares the snapshot id). Now `IX` is held
  only while a pull's rows are written, and a yield of an `update` / `delete`
  releases the statement's reported locks and ticket
  (`LockManager::yield_locks`) unless a storage lock is held (a deadlock the
  other way round: `deadline::storage_lock_held`). An `update` now yields at
  its executor's work boundaries, as a `delete` did. A collection dropped
  during the scan ends the write with 175 (`check_not_dropped`).
- Probed on 8.2.11: `drop`, `collMod`, `dropIndexes` are admitted during a
  running multi write; `createIndexes` is too but its answer order is the
  build's timing (flaky on mongod itself).
- Slice 4: audited, nothing more to convert (see the backlog entry).
- Still open: the scan's end after a yield (`explain/stream.rs`, the planner
  session's) and the single-document write's paged scan.

### Progress, last PR (2026-12-29): single-document writes; the plan is done

- A write's read (`Stream`, `explain/stream.rs`) offers a yield before each
  work, for one document as for many. The store writes only the row that read
  chose, on a transaction of its own; it no longer scans again under the lock.
  A row that no longer matches: an unsorted write reads on, a sorted one
  selects again (`write_selected`, `explain/order.rs`).
- A read holding documents its write has yet to take stops before it yields
  (`Cx::holding`): mongod's update stage writes each before the work that
  finds the next. A batched delete does not, since mongod stages those.
- After a yield the plan is checked: its collection dropped or renamed, or an
  index it reads dropped, ends it with 175 and mongod's message.
- `findAndModify` returns the document as it was when written, not as read.
- A write in a user transaction holds `IX` too, for its statement.
