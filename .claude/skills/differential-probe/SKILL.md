---
name: differential-probe
description: Find real bugs in SecantusDB by running operations against a live mongod (or PostgreSQL) and diffing the answers, instead of reading code or the backlog. Fires when the user asks to find bugs, check conformance/fidelity for a command or stage, work a backlog item, extend tests/test_mongod_differential.py, or asks "does X match mongod?". Holds the reference servers installed on this box (mongod builds by Cellar path, PostgreSQL 14/15), the probe recipe, the ways a probe lies (vacuous both-sides errors, normalising casts, state bleed, the probe's own SQL), the normalisation rules that stop false positives, the mongod-version hazards that only CI reveals, and the recurring bug shapes worth grepping for.
---

# Probe against the oracle; don't reason about the source

**Every bug found in the 2026-08 sweeps came from executing behaviour and
comparing against a real server.** None was accurately described in
the server's backlog file (`tasks/backlog-<server>.md`) beforehand; several entries described work as remaining that
was already done, or missing that already existed. Reading is for *fixing*, not
for *finding* and not for *sizing*.

Two oracles live on this box and both are cheap to start:

- `mongod` on `PATH` (Homebrew `mongodb-community`, reported **8.2.1** on
  2026-08-31 — this line said 6.0.16 until then, so check rather than trust it).
  **8.2.11 is installed separately** at
  `/opt/homebrew/opt/mongodb-community@8.2.11/bin/mongod`; put it first on
  `PATH` to probe against it. Change streams need a replica set — spawn with
  `--replSet rs0` and `replSetInitiate`.
- PostgreSQL 14 at `host=127.0.0.1 port=5432 dbname=postgres user=jdrumgoole`
  for anything SQL-side.

The standing gate is `tests/test_mongod_differential.py` (`pytest -m
differential`). A probe that finds something belongs there, or the next session
re-finds it.

**An area can look covered and never have been probed at all**, because the
harness cannot reach it. That gate spawns a **standalone** mongod, and mongod
refuses `$changeStream` on a standalone — so change streams sat outside every
differential run until a probe stood up a replica set, and then 14 of 41 cases
diverged on the first try. Before believing a surface is clean, check the
harness can actually exercise it: "no findings" from a run that skips the
surface is not evidence of anything.

## The reference servers on this box

`mongod` on `PATH` (Homebrew `mongodb-community@8.2`, linked as the default so
`tests/test_mongod_differential.py` runs instead of skipping), PostgreSQL 15.19
on port 5415 and a PostgreSQL 14 default cluster for the SQL side.

**On the Linux box** (Ubuntu 24.04 on WSL2, set up 2026-12-02; the main
checkout is `/home/jdrumgoole/projects/GIT/SecantusDB`) the oracles differ:

- **`mongod` 8.2.11 is not on `PATH`**: the official Ubuntu 24.04 tarball
  is unpacked at the main checkout's `.scratch/mongod-8.2.11/bin` (kept
  across sessions). Put it first on `PATH` for the PG backlog's storage
  hand-off tests (RP-1074), which need it.
- **The PostgreSQL 15 reference on port 5415 is a private cluster**,
  15.20 (Ubuntu's PGDG `/usr/lib/postgresql/15/bin`, with ICU), `initdb`'d
  `--locale=en_US.UTF-8 -A trust -U postgres`, TCP only on 127.0.0.1, under the main
  checkout's `.scratch/pg15-ref` (kept across sessions, like a Homebrew
  install: do not clean it up). It is **15.20, not the Macs' 15.19**: 15.20
  has one more built-in function, so a catalog count can differ by that.
  Its bootstrap superuser must be `postgres`, as on the reference the
  catalog was recorded from: an `initdb -U jdrumgoole` cluster failed
  RP-015's `record-srf-field` regression on `role "postgres" does not
  exist` (2026-12-02). There is no `jdrumgoole` role, so `gate_pg.sh`,
  whose default DSN is `user=$USER`, needs
  `SECANTUS_PG_ORACLE_DSN_15="host=127.0.0.1 port=5415 dbname=postgres user=postgres"`;
  the tests' own default is already `user=postgres`.
  Start it after a reboot with
  `/usr/lib/postgresql/15/bin/pg_ctl -D .scratch/pg15-ref/data -o "-p 5415 -k '' -c listen_addresses=127.0.0.1" -l .scratch/pg15-ref/server.log start`.
- **The system clusters**: 15 on **5432**, 14 on **5433** (the Macs have 14
  on 5432). Each has a `jdrumgoole` superuser, reachable over the Unix
  socket only (`psql -p 5433 -d postgres`); TCP asks for a password.
- **`SECANTUS_PG15_BIN`** for the login comparison is
  `.scratch/pg15-openssl/pg15.20-openssl3.5.9/pg/bin`: PostgreSQL 15.20
  linked against OpenSSL 3.5.9, built from checksummed source as
  `.github/actions/pg15-current-openssl` builds it (the system 15 links
  OpenSSL 3.0.13, which the test refuses by name). Also kept across
  sessions.


**Check `mongod --version` before recording a measurement**: a *patch* bump has
changed an error message here before (the expected-type list ordering above), so
"8.x" is not specific enough to cite. Cite the version you measured, and prefer
a `Cellar` path over an `opt` symlink when you want a *specific* build — the
symlinks move under you, which is how the paragraph this replaced went stale.

**Three builds are installed, all via Homebrew** (measured 2026-08-31 by running
each binary's `--version`, not by reading the formula names):

| Build | Path |
| --- | --- |
| 6.0.16 | `/opt/homebrew/Cellar/mongodb-community@6.0/6.0.16/bin/mongod` |
| **8.2.11** (on `PATH`) | `/opt/homebrew/Cellar/mongodb-community@8.2/8.2.11/bin/mongod` |
| 8.3.4 | `/opt/homebrew/Cellar/mongodb-community/8.3.4/bin/mongod` |

Put a `Cellar` `bin` first on `PATH` to probe against a non-default build. So
the version-difference probing older entries describe **is** reproducible: both
the 6.0-versus-8.2 comparisons and the 8.3.4 `fullDocument`-position watch item
can be re-run here today.

Two naming traps in the `opt` symlinks, which is what an earlier version of this
paragraph got wrong: there is **no `@8.0`** at all, and both
`/opt/homebrew/opt/mongodb-community` (unversioned) and `@8.3` point at the same
**8.3.4** keg — which diverges from 8.2 per the note above, so neither is a safe
default to probe through. **8.2.1 is not installed**; entries citing it record a
build that is no longer on this box. The `mongodb/brew` tap is current and
supplies 8.2.11 as `@8.2`'s stable — earlier advice to fetch a tarball from
`https://fastdl.mongodb.org/osx/mongodb-macos-arm64-<version>.tgz` is only
needed for a build the tap does not carry.

The standing gate is
`tests/test_mongod_differential.py` (`pytest -m differential`) — a probe that
finds something belongs there, or the next session re-finds it.

## The recipe

1. **Pick a surface with many option combinations** — a command's arguments, a
   stage's spec, an error path. Divergence density is highest where options
   multiply, not where the happy path lives.
2. **Write a throwaway probe** in the worktree's git-ignored `.scratch/`
   (never outside the repository: CLAUDE.md): a list of
   `(name, seed, operation)` cases, run each against both servers, print only
   the ones that differ. Keep each case minimal so a failure names one
   behaviour.
3. **Compare the RAW command reply, not the driver wrapper.** Half of what
   diverged in the `findAndModify` sweep was reply *shape* —
   `lastErrorObject`'s keys, an upserted document's field order — which
   `find_one_and_*` hides. Use `db.command({...})`.
4. **Classify honestly before fixing.** A raw divergence count flatters the
   work. The query-planning sweep was "30 of 32 diverged", but most was
   `explain` output shape and one case was not a defect at all (we pick a
   different index than mongod for the same query — identical documents, just a
   different cost model). Six behavioural items were the real content. Say so.
5. **Promote what you fixed into the gate**, plus the neighbouring behaviour
   that was already right — so the fix cannot over-reach later.

## On the SQL side: drive BOTH servers through the same psycopg client

The server under test is the Rust `secantusd-pg`; the reference is PostgreSQL
(15.19 on port 5415, or the 14 default cluster). The deprecated Python PG
server is never the reference and is not where SQL work goes.

The Mongo-side rule above ("compare the RAW reply, not the driver wrapper")
inverts here. The conformance surface is the **wire**, so probe `secantusd-pg`
over TCP with the same `psycopg` connection class you use for PostgreSQL --
one `run(cur, sql)` helper, two cursors. `tools/probes/pg_differential.py`
is that harness for a corpus file; it probes `secantusd-pg` by default
(`--python` selects the deprecated Python server, which it defaulted to until
2026-10-20 -- a hand-run corpus silently measured the wrong server).

```bash
uv run --no-sync python tools/probes/pg_differential.py \
    tools/probes/pg_corpora/windows.setup.sql tools/probes/pg_corpora/windows.sql \
    --types
```

For an ad-hoc probe, start the binary yourself (`secantusd-pg <store>
127.0.0.1:0 --trust-unknown-users` prints its address) and connect as
`postgres`.

Client-side type mapping is then identical on both sides, so any difference is
the server's. Capture `cur.description` too — a wrong **oid** under a right
value is invisible to a row comparison, and several real bugs here were exactly
that (`#>` and `LIKE ... ESCAPE` both sent booleans/jsonb under oid 25).

**Probing below the wire manufactures false positives.** The Python server's
`run_sql()` taught this, and it holds for any in-process entry point: the
embedded API returns the engine's internal values, which the wire layer
converts on the way out: a `numeric(p,s)` cast surfaces as a raw
`Decimal128(...)` and `'2020-01-01'::date` as a `str`. Probed directly, both
look like divergences; over the wire both are correct. In the 2026-09-03 sweep
that was 4 of the first 8 "findings" — chased before the harness was moved to
the wire.

**Check `SHOW lc_ctype` before calling a case-mapping difference a bug.** This
box's PostgreSQL runs the **C** locale, which treats a non-ASCII letter as a
word SEPARATOR: `initcap('ÉCOLE')` is `ÉCole` there and `École` on a UTF-8
PostgreSQL. Locale data, not engine behaviour. A corpus that measures case or character
classes declares `# reference-locale: C.UTF-8` and the harness runs it in a
reference database of that locale.

## Normalisation: what you must strip, or you get false positives

- **Cluster-time gossip.** SecantusDB advertises a replica set and attaches
  `$clusterTime` / `operationTime` to every reply; a standalone `mongod` does
  not.
- **Per-server identifiers.** Cursor ids, upsert-generated `ObjectId`s, resume
  tokens, collection UUIDs, wall clocks. Compare an id as
  `type + zero-or-open`, which is what drivers actually assert on; replace an
  id echoed inside an error message with a marker.
- **Known-missing wrappers.** mongod prefixes some errors
  (`PlanExecutor error during aggregation :: caused by ::`); strip it on both
  sides so the case asserts the code and message that matter.

## Compare field ORDER too — equality will not show it to you

`==` on a document ignores key order, so an ordering divergence is invisible to
every content comparison. It stayed invisible here for the entire 2026-08
campaign: when the change-stream probe added a second pass comparing
`list(doc)`, **28 of 34** CRUD events turned out to be in the wrong order —
`wallTime` misplaced, and `fullDocument` hoisted so that `_id` was not the
first field. Nine event-construction sites had drifted because nothing had ever
looked.

Report it as its own dimension, not mixed into the content diff:

    order = [(n, list(a), list(b)) for ... if list(a) != list(b)]

Field order is what a driver renders and what a wire-level test can assert, so
it is behaviour, not cosmetics. Note the tension with normalisation above:
strip volatile *values*, never the key sequence.

Fix it in **one** place — a canonical key list applied at the projection
boundary — rather than at each construction site. Nine sites is how it drifted;
one site is how it stays fixed.

## mongod versions differ, and only CI shows it

The gate runs against whatever `mongod` is on `PATH`. **The dev box and CI do
not agree**, and two cases were caught that way — neither reproducible locally,
neither a flake. (Both were found when the `windows-latest` image happened to
ship its own server. The Linux lanes now install `mongodb-org-server` from the
8.2 apt repo deliberately, pinned to 8.2 because that is the series every
expectation was measured against; before that the gate skipped in CI and lived
only on whichever dev box ran it.)

- **`codeName` for high numeric codes is not stable.** 40415 is
  `Location40415` on 6.0.16 (mongod's fallback for a code with no symbolic
  name) and `IDLUnknownField` on newer servers. Same code, same message. The
  *named* codes (2, 9, 14, 28, 40, 66) are stable. Assert the name only below
  code 10000.
- **An upserted document's query-seeded field order changed.** 6.0.16 sorts
  them; newer keeps the query's own order. `_id` leading is stable on both.
- **A change event's `fullDocument` moved at a PATCH level.** 6.0.16 and 8.2.1
  put it after `wallTime`; **8.3.4 puts it last**. A major series is not one
  behaviour: probing 8.3 to learn about 8.2 gave the wrong answer and produced a
  backlog entry claiming a retarget gap that did not exist. One field, three
  positions over time — the original code appended it last (8.3's form, by
  accident), a later change "fixed" it to sit after `operationType` (matching no
  released server), and a probe moved it to the 6.0/8.2 form.

**Installing a specific build. Do not use Homebrew for this.** The
`mongodb/brew` tap was 3 months stale as of 2026-08-31: its `@8.2` formula pins
**8.2.10**, its unversioned `mongodb-community` points at **8.3.3** (which
diverges — see the `fullDocument` note above), and the tap is marked untrusted,
so nothing loads from it without `brew trust`. Its version-suffixed kegs are
also not what they look like: `mongodb-community@8.0` and `@8.2` were both
symlinks to the *same* 8.2.1 keg.

Fetch the exact build from the official download host instead — the same place
Homebrew gets it — and give it its own prefix:

    V=8.2.11
    curl -fL -o m.tgz https://fastdl.mongodb.org/osx/mongodb-macos-arm64-$V.tgz
    sudo mkdir -p /opt/homebrew/opt/mongodb-community@$V
    sudo tar xzf m.tgz -C /opt/homebrew/opt/mongodb-community@$V --strip-components=1
    /opt/homebrew/opt/mongodb-community@$V/bin/mongod --version

That leaves Homebrew's symlinks and any running brew service untouched; put the
prefix first on `PATH` for the probe. `PROBED_MONGOD_MAJOR` is 8, so on a box
whose `mongod` is 6.0 the whole of `tests/test_mongod_differential.py`
**silently skips** — a green local run of that file means it did not run.

**As of 2026-08-31 no 6.0 or 8.3 build is installed**, so the cross-version
probing older entries here describe cannot be reproduced without fetching one
by the recipe above.

**Patch releases differ, so do not pin a rendering that is really a set.**
8.2.1 and 8.2.11 disagree on the ORDER of a wrong-type error's expected-type
list (`[long, int, double, bool, decimal]` versus
`[int, decimal, long, bool, double]`) — stable per build, checked across
processes, but different between patches. Three gate cases failed on that alone.
The fix was to compare the list as the set it is (`_sort_type_lists`), not to
pin a build: an assertion that breaks on a patch bump is asserting mongod's
implementation detail, not its contract. Type NAMES are still compared exactly.

8.x also **dropped `--fork` on macOS** — background it with `nohup … &`.

Before asserting anything version-shaped — a `codeName` above 10000, BSON field
order, whether an option exists at all (`distinct.hint` was added after 6.0) —
either probe an always-stable variant instead, or don't assert that part.

**Ship the probed version's form — which is now 8.2.1, not 6.0.** #1106
retargeted the error surface and `PROBED_MONGOD_VERSION` with it. Source
comments across ~11 files still cite 6.0.16 and were explicitly not
re-verified, so a citation is evidence of when it was measured, not of what the
server does now. If you introduce a version-dependent difference, record every
version you measured in the server's backlog file (`tasks/backlog-<server>.md`) rather than silently picking one.

**A finding that appears only on the newer server is a normalisation bug until
proven otherwise.** Probing change streams against 8.3.4 produced three extra
divergences that were one stale regex: 8.x's resume token is long enough that
mongod truncates the message with an ellipsis *inside* the quotes, so a
`"[0-9A-Fa-f]{30,}"` pattern stopped matching and the raw token leaked into the
comparison. Re-run the same probe against the old server; a difference in the
*count* between versions is worth suspecting before it is worth reporting.

## The Python INTERPRETER version is a variable too

This is about CPython, not the Python servers. **The Python servers are
deprecated and are never the reference** for what a server should answer:
that is `mongod` or PostgreSQL. But Python still runs the probes, the gauges,
the test harness and the deprecated servers' own tests, which must stay green,
and the stdlib changes between versions.

The supported matrix is 3.10-3.13 and a local run is one of them, so a stdlib
behaviour that changed between versions is invisible until CI runs it -- **and
a PR barely runs it.** `test.yml`'s `python-version` matrix is the full
`["3.10","3.11","3.12","3.13"]` only for `schedule` and `workflow_dispatch`; a
push or pull_request gets `["3.10"]`, plus macOS on 3.12 through an `include`.
So a defect that needs 3.11 or 3.13 cannot fail a PR, and surfaces in the
weekly cron that notifies nobody. Measured 2026-09-28, when a `cbrt`
assertion hardcoded to a Windows/macOS float sat red in the cron while every
PR went green; it was found only because a `workflow_dispatch` silently
upgraded a run to the full sweep. **To check a version-sensitive change
before merging, dispatch `test.yml` on your branch** rather than trusting the
PR's green.

The hazard is real: `datetime.fromisoformat` accepted only 3 or 6 fractional
digits before 3.11, so `TIMESTAMP '2020-01-15 10:30:45.5'` -- an ordinary
PostgreSQL literal -- parsed on 3.12 and raised on 3.10 in the (now
deprecated) Python SQL server (found 2026-09-03 on the 3.10 shards).

**Two rules, both learned there:**

- **When CI fails on one Python only, get that interpreter and RUN it** --
  `uv venv --python 3.10 .scratch/py310` takes seconds. If the module is
  WT-linked, load the pure file directly and skip the package `__init__`:

  ```python
  for name in ("secantus", "secantus.sql"):
      m = types.ModuleType(name); m.__path__ = []; sys.modules[name] = m
  spec = importlib.util.spec_from_file_location(
      "secantus.sql.datetimes", "src/secantus/sql/datetimes.py")
  ```

- **Fix the DIVERGENCE, not the failure.** Making 3.10 stop raising would have
  left the versions quietly disagreeing: from 3.11 `fromisoformat` accepts any
  width but TRUNCATES past six digits, where Postgres ROUNDS. The failing test
  cannot see that half -- you only find it by asking what the *other* version
  answers, and then asking the reference server which of them is right.
  (On the deprecated servers today, keep the test green -- fix or retire it
  with a written reason -- rather than extending them; CLAUDE.md, "Project".)

## Size the work from a probe, never from the source

**Estimates from reading code have been wrong six times, and in EITHER
direction:** the first four overstated the work, the last two show it cuts both ways.

- `_pg_expandarray(...).x` was called a planner slice and advised against — the
  inference already existed, and a wider bug sat one level above it.
- Two campaigns planned off backlog text were already substantially done when
  measured (42 of 45 Rust constructs; 2 of 8 SQL claims).
- `$graphLookup` was written up as "does not recurse at all" and scoped as a
  possible feature build. **It recurses.** The fixture happened to put a null
  link on the first hop. The fix was a one-line guard.
- The missing-vs-null fix was sized as "a sentinel in `expressions.py`, which
  touches every operator". The sentinel already existed; only the comparison
  operators failed to use it.

- **`sum()` over an empty GROUP was filed as a 16-site refactor** — a companion
  counter to be wired at every accumulator registration. The count was made by
  reading the call sites, and written into the backlog as "counted, not
  estimated". The companion mechanism ALREADY EXISTED and was already wired at
  six sites; the defect was ONE LINE inside it (a bare `$ne: [x, null]` that is
  true for a MISSING field), plus two HAVING paths the entry had explicitly
  dismissed as not needing it. Fixed 2026-09-05.
- **`LATERAL <srf>` was sized as a source rewrite** — wrap the bare call in the
  `SELECT` it is shorthand for. That was tried, twice. It clears the first
  error and lands on the next; the real blocker is that NO planner can derive
  the output shape of a FROM-less set-returning projection, and the element
  type has to come from the outer column's declared array type. Still open, now
  with a real map in `tasks/backlog-python-postgres.md`.

**A "counted, not estimated" note in the backlog is still a reading, not a
measurement.** Both entries above carried confident sizing written by a
previous session. Re-derive from a probe anyway; the cost of re-measuring is
minutes, and the cost of trusting the number was, in one case, an item left
untouched for two days because it looked too expensive to start.

An unlucky fixture in one dimension turns a narrow bug into what looks like a
week of work. **Vary the fixture before believing a big diagnosis.**

## Bug shapes worth grepping for

Each has produced multiple real defects:

- **A user-supplied path used as a dict key** (3 instances: the upsert seed,
  `$lookup`'s `as`, `$graphLookup`'s `as`). Produces a document with a literal
  dot in a key — one mongod cannot make, which then fails to match the query
  that created it. Anything user-supplied reaching a key needs `set_path`.
- **A comment justifying behaviour by something other than the oracle**
  (6 instances). Greps: `"which the pure code"`, `"matching the pure
  evaluator"`, `"Python .* raises"` near an `Err(Fallback)`, and any comment
  asserting a mongod rule. The benign form cites mongod *and* is right; the
  malignant form cites the other engine, or states a mongod rule a probe
  contradicts. One such comment was trusted enough to write a test from, and
  the test failed against the real server. **A test can pin an unverified claim
  just as easily as a comment can**, and it then reads as proof: two tests
  asserted that `fullDocument` sits immediately after `operationType` and had
  passed for months. Nothing in that file could ever have checked it — it drives
  our own server, the only one it can reach. mongod puts the field at index 4.
  Both were written as *relative* assertions (`index("fullDocument") ==
  index("operationType") + 1`), which is what let the wrong claim survive: pin
  the measured key sequence instead, so the assertion breaks when reality
  differs rather than staying true about the wrong thing.
- **One exception class serving two different conditions** — that is where a
  wrong code hides. `ChangeStreamFatalError` covered both "the pipeline stripped
  the resume token" and "a required pre-/post-image was unavailable"; mongod
  answers the first with 280 and the second with **47 `NoMatchingDocument` and
  no error labels**. Because one class carried one code, the second condition
  was wrong and nothing could see it — a backlog entry even recorded the code as
  matching. When one error type covers more than one situation, assume the
  oracle distinguishes them until measured. Fix it as a **subclass**: every
  existing `except`/catch site and reply-shaping path keeps working while the
  code, `codeName` and error labels come from the instance.
- **Python's `==` or `hash()` standing in for a BSON semantic** (5 instances,
  all found 2026-09-05 from one question). They disagree in exactly three
  places: **NaN**, **signed zero**, and **bool-vs-int**. The codebase already
  guarded the third — `ordering.bson_equal` exists because `True == 1` swallowed
  an oplog entry — and the first two were unguarded, which cost:
  a partial index that returned NOTHING for `find({b: NaN})`; `$min`/`$max`
  ranking NaN by IEEE instead of sort order; a `$set` of `-0.0` over `0.0`
  silently NOT STORED (`if new != doc`); a change-stream `updateDescription`
  blind to signed zero and to a numeric type change; and `$group` giving every
  NaN its own bucket (`hash(nan)` is 0 but `nan != nan`, so a dict keys it by
  identity).

  Two of those were silent data loss. Grep for `!= doc`, `== post`, `hash(`,
  and any dict/set keyed on a document value. **Note that equality and CHANGE
  DETECTION are different questions** and mongod answers them differently:
  `{$eq: [0.0, -0.0]}` is true and `find({a: -0.0})` matches a stored `0.0`,
  while the same pair counts as a change — so one predicate cannot serve both
  (`ordering.bson_same_stored_value` is the change-detection twin).

- **A serde BSON decode in a Rust server** (found 2026-10-12, one root cause,
  every code path). `bson::Document::from_reader` and `bson::from_slice` read
  a sub-document that looks like extended JSON as the value it would stand
  for: `{a: {$numberLong: "1"}}` comes back as `{a: Int64(1)}`, and `$oid`,
  `$date`, `$numberInt` and the rest likewise. The Rust MongoDB server
  decoded stored documents that way, so an update of ANY field of such a
  document rewrote the sub-document. Decode with
  `secantus_core::bsondoc::from_bytes`; `tests/test_rust_literal_bson_decode.py`
  fails if a serde decode reappears in the MongoDB server crates. The
  PostgreSQL crates' decodes were replaced too (#1955); the parity binding
  `secantus-core-py` still has serde decodes (`tasks/backlog-rust-mongodb.md`
  7.077).

- **Missing conflated with null** (3 instances). `get_path` returns `None` for
  both; `has_path` distinguishes them. mongod's rule **differs by language**:
  the *query* language treats them alike (`{a: null}` matches a missing field),
  the *expression* language does not (`$eq: ["$absent", null]` is false, and a
  missing field ranks below every value including MinKey).

## Probes lie in specific, repeatable ways

Every finding here comes from a differential probe, so a probe that is quietly
broken is worse than no probe: it produces a number that looks like evidence.
Four distinct failures in one 2026-09 campaign, each of which produced a
confident and WRONG conclusion before it was caught:

- **A client-side error looks like agreement.** psycopg's COPY API is on the
  CURSOR, so `conn.copy(...)` raised `AttributeError` — identically on both
  servers, which the differential read as a match. Twenty of thirty-four
  scenarios were vacuous and the run reported 33/34 passing, hiding five real
  divergences. **Report the exception TYPE alongside the SQLSTATE, and count a
  both-sides-non-database-error as VACUOUS.**
- **A normalising cast puts one code path in front of every assertion.** A
  full-text corpus wrote `to_tsvector(...)::text` on every line to make the
  output comparable — and that cast was itself one of the bugs, so all 27 lines
  inherited it. Reported 23 divergences; the real count was 13, with the
  opposite diagnosis (`to_tsvector` looked broken and was fine). **Compare
  values directly wherever the client can render them.**
- **State bleeds between scenarios.** A notification queued by an earlier
  LISTEN/NOTIFY scenario is still deliverable, and a `stop_after=1` drain
  returns it — reading as the current scenario delivering something it never
  sent. That produced a convincing false "delivers twice". **Reset to empty
  between scenarios, not just between runs.**
- **The probe's own SQL can be the bug.** `pg_advisory_xact_lock` reported zero
  locks held, which was filed as a lead and chased in a later batch. The call
  had run in autocommit, so the implicit transaction committed and released the
  lock immediately — correct behaviour, wrong probe.

The cheap defence for all four: **give every probe a SELF-CHECK scenario that
must pass on the reference server, and abort the run if it does not.** That is
what caught `max_prepared_transactions = 0` before a whole 2PC sweep was
written up as divergences.

## Probing one command finds bugs in its siblings

Both silent-wrong-data bugs in the `findAndModify` sweep lived in the shared
update path and were only *found* through `findAndModify`. The hint bug was the
same from the other direction: `find` / `count` / `aggregate` already validated
hints, so only the two *write* commands were left. **When a probe finds
something, re-run its shapes through the neighbouring commands before calling
it fixed.**

## Parity is not correctness

The Rust parity suites pin the two engines to each other, so they are equally
satisfied by **both being wrong** — which has happened (`$bucket` empty
buckets, `$densify` on null, `$stdDev*` on non-numeric). Parity catches drift
within seconds of a change; only the reference server says which side to move.
Use both: after changing an engine, run the reference probe *and*
`pytest -k parity`.

**Each server's exemplar is the real product, never the other SecantusDB
server**: `mongod` for both MongoDB servers, PostgreSQL for both PG servers. So
when you are establishing what a server SHOULD answer, leave the sibling
implementation out of the comparison entirely.

A hand-written engine-vs-engine sweep is the same trap as the parity suite, with
nothing to warn you. On 2026-09-08 a Rust-vs-Python sweep of the decimal
transcendentals reported **"0 divergent of 384"** and that was reported as
evidence the Rust server was right. It was not: the sweep had been used to
*choose* the Rust server's behaviour, so agreement was circular — and three
shapes where both engines differed from `mongod` were invisible to it. A
`mongod`-only sweep found them at once. **Quote divergence counts against the
real product; a count against the sibling server is not evidence.**

## Before you trust a green suite

- **Compare the count to the last known-good run.** A worktree venv missing
  `_secantus_core` silently uncollects ~1700 parity tests and still exits 0.
  Provision it (`uvx maturin build --release --manifest-path
  crates/secantus-core-py/Cargo.toml`, then `uv pip install --reinstall`) and
  check the number.
- **A chained shell command reports the LAST command's exit, not the gate's.**
  `./inv rust-gate > log 2>&1; echo "exit=$?"; tail -25 log` finishes with
  `tail`, so the runner reports success whatever the gate did — a gate run with
  **2 real failures** was reported as "exit code 0" and would have been merged
  on that basis. Read the summary line (`N failed, M passed`), or check `$?` on
  its own before anything else runs. Same family as piping into `tail`/`grep`,
  which also swallows the status.
- **Run the FULL suite, not the targeted files you reasoned about.** The
  missing-vs-null change broke six SQL outer-join tests three subsystems away —
  `COUNT(col)` must skip SQL NULLs, and an unmatched outer-join row represents
  that NULL as an *absent* field. Every targeted run was green.

## Record it honestly

- Fix the entry, don't add a newer one beside it. An entry that outlives its
  bug advertises finished work as remaining.
- Keep a wrong estimate in the record with the correction; the error is more
  reusable than the fix.
- Divergences you decline to fix (deliberate hardening, version-dependent
  behaviour, cosmetic ordering) go in the server's backlog file (`tasks/backlog-<server>.md`) **with the reason**,
  so the next session reads a decision rather than an oversight.

## History behind the CLAUDE.md rule

This was learned the expensive way on 2026-09-08. A Rust-vs-Python comparison
  of `$asinh` showed a disagreement, the Python answer looked mathematically
  right, and the RUST side was changed to match it — moving the Rust server
  *away* from `mongod`, which underflows to a bare `0` below `1E-4966`. The
  engine-vs-engine sweep then reported "0 divergent of 384" and was cited as
  evidence of correctness; a Rust-vs-`mongod`-only sweep of 1,298 cases found
  the three shapes it had been blind to. **Report divergence counts against the
  real product, never against the other SecantusDB server.**

**"Stable within a major" is a good default and not a guarantee** — two
  measured counterexamples, so probe rather than assume when a difference looks
  version-shaped:
  - `fullDocument`'s position in a change event is the same on 6.0.16 and
    8.2.1, and **moves to the end in 8.3.4** (a minor bump).
  - A wrong-type error's expected-type list is rendered in a different ORDER by
    8.2.1 and 8.2.11 (a *patch* bump). Stable per build, so it pinned a build
    rather than a behaviour; the gate now compares that list as the set it is.

  Comments saying "probed 6.0.16" without naming 8.x predate the retarget and
  were not re-verified — they record when something was measured, not what the
  server does now. Re-probe before relying on one.

  `tests/test_mongod_differential.py` runs every supported operation against a
  real `mongod` and asserts an *exact* match, and gates on the **major**
  (`PROBED_MONGOD_MAJOR`). **It targets the PYTHON server** (its
  `secantus_uri` fixture starts `SecantusDBServer`), so since 2026-10-20 it
  does not run in CI and is no evidence about the Rust server. For the Rust
  MongoDB server the evidence is what CI runs against a live mongod 8.2 on
  every PR (since 2026-10-21, the storage-engine job): the backlog's gap and
  `backlog_fixed` regression tests (`tools/backlog.py verify --file
  backlog-rust-mongodb.md --regressions`) and `tests/mongod_live/`; plus
  probes (the `differential-probe` skill) and the sweeps under
  `tools/probes/`, which no workflow runs.
