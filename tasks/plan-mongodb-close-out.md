# Plan: close every open MongoDB issue

Written 2026-12-28 at `7592f5158`. This is the MongoDB half of
`plan-final.md`, brought up to date, plus a pile that plan does not cover:
the open GitHub issues. `plan-final.md`'s rules, platform split and decisions
D1-D8 still hold; where the two differ about MongoDB, this file is newer.

**Status, 2026-12-29 and 30.** Phase 1 is done: #4007, released as
`secantus-mdb` 0.5.3-beta.201, and its 53 issues are closed, each with its
own measurement on the released binary. Phase 2: #3849, #3850, #3813, #2078,
#1227 and #1786 are fixed (#4009); RM-843 and RM-004 are done;
RM-765 and RM-099 are open. The seven Python-server issues are closed: two
(#1226, #1747) affected the Rust server and were fixed in #4009.

**2026-12-30.** Phase 3: every cause is fixed (#4017); its exit, 50 clean
`main` runs in a row, is still being counted. Phase 4 is done: each of the 71
issues was run against this server and mongod 8.2.12, then fixed (#4020,
#4023, #4024, #4027, #4028, #4029, #4032, #4033, #4035 to #4041) or closed with the
measurement. Phases 5 and 6 have not started.

No new issue since 2026-12-19 is no evidence that there is none: from
2026-12-20 the nightly security review has run for two minutes with no
hunting agent and no validator, where it ran for 18 to 40 before. The workflow
pins no model, and the default changed that day from Sonnet 5 to Sonnet 5.5.
The model is pinned to Sonnet 5 again and the job now checks that the review
was done (Joe, 2026-12-30).

## 1. What was open (measured 2026-12-28, before Phase 1)

| pile | open | note |
| --- | --- | --- |
| Backlog items (`RM-`) | 51 | 57 on 2026-12-19; `OPEN_CEILING` still says 56 |
| GitHub issues, Rust MongoDB server and shared storage | 130 | of 261 open; 105 are PostgreSQL's, 24 are the Python servers' or CI, 2 are test runs |
| Red CI on `main` caused by MongoDB tests | 8 of 30 runs | the last 30 `Tests` runs, 2026-12-25 to 12-28; no other job failed |

The issue split is by title, body and the files named, not by reproduction.
The nightly review files issues and nothing closes them: 33 closed ever, the
last on 2026-11-06. Some look fixed already, from the source (`bulkWrite` and
`replSetStepDown` have their privilege checks: #1160, #1661; the
`$queryStats` store has its size cap: #2681).

### The server could be killed by one message, before authentication (fixed in 0.5.3-beta.201)

Probed with the released `0.5.3-beta.200` binary against mongod 8.2.11,
macOS arm64:

| request | this server | mongod 8.2.11 |
| --- | --- | --- |
| filter with 2,000 nested `$and` | **process aborts** | 15 `Overflow`, "BSONObj exceeds maximum nested object depth" |
| document nested 20,000 deep | **process aborts** | the same 15 |
| the same two, `--auth` on, no credentials | **process aborts** | not probed |
| 5,000 nested `$lookup` pipelines | **process aborts** | the same 15 |
| 50 nested `$lookup` pipelines | ok | 232 `MaxSubPipelineDepthExceeded`, limit 20 |
| `$lookup.as` or projection path of 300,000 parts | **process aborts** | 15 "FieldPath is too long" |
| projection, sort or `as` path of 250 parts | ok | the same 15 |
| `$group` and 1,100 `$project` | ok, 1.7 s | 7749501, limit 1000 stages |
| `$group` and 900 `$project` | ok, **1.3 s** | ok, under 0.05 s |
| `$group` and 100,000 `$project` | no answer in 15 s | 7749501 |
| `delete` of 100,001 statements | ok | 16 `InvalidLength`, limit 100000 |

It is a stack overflow, which `catch_unwind` cannot catch: every client is
disconnected. **53 of the 130 issues are this one bug**, filed once per
recursive function. mongod has no cap in each function; it refuses the input
at the door. This server has none of those limits, so each new walker is a
new issue. Porting the limits is the fix; a cap per function is not.

## 2. Order of work

Security and durability first, then CI, then fidelity, then measurements.
Each phase ends on its exit line.

### Phase 1 -- mongod's input limits (53 issues) -- done

One branch, one PR, then a release (decided, section 4).

1. **BSON depth**, checked iteratively on the raw bytes of every incoming
   message before anything decodes it, `OP_MSG` sections and the `OP_QUERY`
   handshake included. Probe the exact boundary (150 passes, 250 does not),
   the field name in the message, and `maxBSONDepth` as a startup parameter.
2. **`FieldPath` length**, in the one place each path is parsed: projection,
   sort, `$lookup`'s `as` / `localField` / `foreignField`, `$unwind`,
   expressions, index keys, update paths. Probe which of them mongod
   answers with which error.
3. **Sub-pipeline depth 20** (232) and **pipeline length 1000** (7749501,
   `internalPipelineLengthLimit`), nested pipelines included.
4. **What the server builds itself** can be deeper than its input: a
   pipeline-form update's result, `$setField` / `$mergeObjects` growth,
   `$graphLookup`, `applyOps` diffs, documents already on disk. mongod
   checks a document before storing it; probe and port that check.
5. **Prove the stack is enough.** A test sends every command and stage its
   deepest legal input (each limit at its maximum, nested in each other) to
   a debug and a release build, on Linux, macOS and Windows stack sizes. A
   walker that still overflows is made iterative.
6. The 900-stage pipeline's 1.3 s is a real slowness inside the limit
   (#3717's reorder loop is the first suspect): fixed here.

Closes, once each one's input is shown refused or answered: #1117 #1161
#1192 #1193 #1355 #1357 #1394 #1395 #1430 #1431 #1432 #1456 #1780 #1782
#1994 #2019 #2020 #2067 #2068 #2069 #2109 #2112 #2131 #2132 #2137 #2138
#2164 #2414 #2538 #2679 #2813 #2853 #2922 #2947 #3070 #3119 #3206 #3298
#3302 #3373 #3445 #3446 #3497 #3531 #3532 #3533 #3627 #3691 #3692 #3727
#3729 #3831 #3848. The PostgreSQL server's recursion issues are a separate
fix (its input is SQL) and go to that session.

Exit: the table above gives mongod's answers; step 5's test is in CI.

### Phase 2 -- data safety (6 issues, 4 items)

| what | work |
| --- | --- |
| #3849 | `secantusd-mdb restore` leaves a stale PostgreSQL tuple header: `replay()` has no `EntryScope`. Still so on `main`. One helper for all three replay loops |
| #3850 | a string value starting `__sys_` is taken for a header write in crash recovery. Match field names only; check what array element carries names in a diff first |
| #3813 | `main.rs` closes storage while a job thread may still use it. Port the holder check its two siblings have |
| #2078, #1227, #1786 | a failed journal or checkpoint thread join is dropped; a panicking maintenance thread dies silently. Reproduce through the storage test hook, then fix or close |
| RM-843 | the last part: the scan's end after a yield, and the single-document write's paged scan (`plan-rm843-write-yield.md`) |
| RM-004 | done 2026-12-29: nine hard resets under `--sync-on-commit` lost none of 1,146,956 acknowledged writes (`bench/results/hard-reset/`) |
| RM-765, RM-099 | `validate`'s `_id_` warning; the WiredTiger open panic. Integrity items: they close on a found cause only (D2a) |

Exit: each has a regression test that fails without the fix, or, for
RM-765 and RM-099, a found cause.

### Phase 3 -- stop MongoDB turning `main` red (5 items, #3625, #3994)

Five of the eight had a red `mdb-binary (live)`. In the four whose log shows
the numbers, mongod counts one or two yields **more** than this server, with
the interrupt checks equal; the fifth's log is cut short. The
yield period is already pinned, so it is not time. The lead is in RM-10082:
other tests' DDL moves mongod's catalog under the reader, which it counts as
a yield.

1. Give the count comparisons a mongod of their own with no concurrent DDL,
   and loop them on `ubuntu-latest` through `loop.yml`, with a control arm
   that hammers DDL. If the count holds still, that is the fix (RM-10081,
   RM-10082). If not, compare the interrupt checks exactly and the yields as
   mongod's mechanism bounds them (D3).
2. The `mdb-binary (backlog)` reds: RM-355's transaction commit (15 against
   17, twice), RM-688's `dbCheck` (62 against 61), RM-216's `getMore` row.
   Same method; the first repeats exactly, so suspect this server.
3. RM-1081 and RM-10035 are one cause, the `$group` hash order: log every
   Linux draw once, then compare what every draw agrees on.
4. RM-1095 (bucket expiry), and the `txn_budget` WriteConflict in
   `plan-final.md`'s hand-offs. Force them; do not loop and hope.
5. #3994: the admin-console browser timeouts under load. #3625: close if the
   weekly run is green, else fix what it names.

**Causes found and fixed, 2026-12-29** (`changelog.d/mongod-live-counts-hold-still.md`).
Not concurrent DDL itself but what follows it: mongod removes a dropped table
later (a replicated collection's after five minutes, `system.profile`'s at the
next checkpoint), and a reader that meets the catalog change counts a yield.
None of the reds was this server's. All five items are closed, with #3625 and
#3994; what is left is the exit.

Exit: 50 consecutive `main` runs with no MongoDB failure.

### Phase 4 -- the other security issues (71)

**First a triage pass**: run each issue's input against a `main` build and
mongod. Result is *fixed* (close, naming the commit), *real* (fix below) or
*mongod does the same* (close with the measurement). No issue is fixed from
its text alone. Then one PR per row, by mechanism:

| mechanism | issues | approach |
| --- | --- | --- |
| Access and disclosure (14) | #1160 #1228 #1661 #1749 #1998 #2165 #2202 #2683 #2698 #2948 #2960 #3452 #3636 #3794 | mongod's privilege and namespace checks, in one place per check. First: #3636, #3794 (other users' sessions), #2165 (credentials in the slow log), #2698 (`system.buckets` writes) |
| Connection and wire (6) | #995 #1743 #1746 #1781 #2076 #2077 | `net.maxIncomingConnections`, mongod's batch bound on every write command. #995 now costs only the connection that sent it |
| Panics, overflow, deadlock (10) | #1454 #1455 #1784 #1972 #1993 #2072 #2073 #2074 #2075 #2694 | each reproduced, then a named error as mongod's |
| Unbounded memory (24) | #1073 #2071 #2199 #2201 #2543 #2605 #2606 #2681 #2695 #2697 #2763 #2921 #2954 #2972 #2982 #3120 #3296 #3297 #3628 #3728 #3747 #3748 #3772 #3795 | three shared fixes: one compound-key cap for every key generator; one memory tracker (spill or refuse at mongod's limit) for every blocking stage; mongod's eviction for each cache |
| Quadratic or uninterruptible (17) | #2539 #2540 #2541 #2682 #2718 #2743 #2983 #2984 #3069 #3117 #3118 #3299 #3637 #3693 #3717 #3730 #3749 | re-measure after Phase 1, whose limits bound several; then hashed lookups and interrupt checks |

Also here: #2607 (claim `secantus-icu` on crates.io) needs Joe's account.

**Keep it closed:** `security-review.yml` checks a new finding against this
plan's mechanisms before filing, and files under an existing issue when the
mechanism is known. `plan-final.md`'s section 3 gains: no open `security`
issue on the MongoDB server.

Exit: 0 open of the 130.

### Phase 5 -- fidelity (22 items; RM-094 and RM-364 done 2026-12-30)

Mongod's mechanism, one project each, worked by the two `fix_many` lanes.

| group | items | what is left |
| --- | --- | --- |
| Failing gap tests | RM-305, RM-827, RM-170 | first. RM-170 waits on the counters below (Joe, 2026-12-09) |
| SBE plans | RM-071, RM-543, RM-827 | by probing a running mongod, shape by shape; never from its source (Joe, 2026-12-29). What probing cannot settle is recorded as a scope decision |
| Admission and interrupt counts | RM-355, RM-1101, RM-1104, RM-363, RM-688, RM-216 | list what is still declined, settle what probing a running mongod can (never its source: Joe, 2026-12-29), then RM-170 |
| Planner and router | RM-899, RM-056 | `AND_SORTED` under `internalQueryForceIntersectionPlans`; the trial's cost |
| mongod's own answer varies | RM-556, RM-721, RM-532, RM-1082, RM-087 | D3: compare the stable part, record the rest as a scope decision |
| Outside binaries | RM-008, RM-358 | D4: get mongocryptd and mongot once, measure, close |

Exit: `tools/backlog.py verify` reports no `OPEN` RM item.

### Phase 6 -- measurements, harness, Windows (20 items)

- **One droplet campaign (D8):** RM-005, RM-015, RM-022, RM-129, RM-130,
  RM-131, RM-132. Re-measure RM-005 first: its numbers predate store format
  15 and WiredTiger 12.0. Each ends in a fix, or a published number and the
  reason it stands.
- **Gauges:** RM-011 and RM-115 (.NET), RM-020 (C), RM-118 (Go runs a fifth
  of its tests in CI, so its rate is not trusted until this closes).
- **Harness:** RM-007, RM-018, RM-019, RM-116, RM-815, RM-137. RM-018 and
  RM-019 look like one cause.
- **Windows machine:** RM-10041 (crate tests in the weekly run), RM-10052
  (23 tests), RM-10042 (a real shutdown, on a VM).

Then the release and its installed-artifact smokes (`plan-final.md` Phase 4).

Exit: the MongoDB backlog file holds scope decisions only.

## 3. How it runs

- Phase 1 is one builder, in sequence: its limits touch every command.
- After it, two lanes at most on this Mac: Phase 2 and 3 side by side, then
  4 and 5. Phase 6's droplet and Windows work runs beside them, since it
  does not build here.
- No new backlog item (`plan-final.md` rule 1). Lower `OPEN_CEILING` to 51
  in the first PR and with every close.
- A change to `secantus-storage` says in its PR that the PostgreSQL server
  links it, and runs that server's tests.
- Every limit and error is asserted against live mongod in
  `tests/mongod_live/`.

## 4. Decisions (Joe, 2026-12-28)

1. **Release the MongoDB server as soon as Phase 1 lands**, on green CI.
2. **The 7 issues about the deprecated Python MongoDB server and admin UI**
   (#977 #1037 #1226 #1744 #1745 #1747 #1748): test each against the Rust
   server, then close as not planned. What the Rust server shares is fixed
   in Phase 4.
3. **The triage pass closes an issue itself** when a measurement shows it is
   fixed, or that mongod does the same. The closing comment gives the
   measurement, and the fixing commit where there is one.
4. **This plan is not pushed until the Phase 1 release is out**: the
   repository is public and section 1 spells out the crash.
