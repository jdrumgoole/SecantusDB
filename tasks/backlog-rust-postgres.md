# Backlog: the Rust PostgreSQL server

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

- **Scope decision — psycopg's `test_generators.py::test_cancel` and the
  `proxy`-marked `test_cancel_safe_error` / `test_cancel_safe_timeout` fail on
  macOS in the CLIENT.** macOS libpq sends the cancel on a not-yet-connected
  non-blocking socket and waits forever; native PostgreSQL 15 fails the same
  call sequence (7 of 10 rounds), and `pproxy` cannot start under this
  venv's uvloop on Python 3.12. `psycopg_validation/include_paths.py` keeps
  them out of the macOS gauge. Nothing to do server-side.
- **Scope decision — a `LANGUAGE internal` wrapper over a C function with no
  SQL form** (an I/O function such as `int4out`, an aggregate transition
  function) is a catalog row that answers 42883 when called. PostgreSQL calls
  the C symbol with whatever the declaration says, so a wrapper over the
  wrong signature returns garbage or crashes the backend: there is no defined
  behaviour to imitate. Wrappers over C functions that have a SQL form work.
- **Scope decision — dotted / `$`-named columns.** Their answers match
  PostgreSQL, but a predicate over such a column runs per row and a plain
  CREATE INDEX on one builds a path index no query uses. The shared storage
  reads a dot as a path separator and a leading `$` as an operator in every
  filter and index key spec (MQL semantics the Rust MongoDB server depends
  on), so an index-backed read needs a literal-key index path in
  `secantus-storage` or a stored-name escape, the second an on-disk format
  change both PG servers share. Not justified by a name SQLAlchemy's suite
  uses only to prove quoting works.
- **Scope decision — pgjdbc `BlobTransactionTest`** needs `CREATE FUNCTION
  lo_manage() ... LANGUAGE C` (the `lo` contrib trigger). `LANGUAGE C` loads
  a shared library into the server process, which a server written in Rust
  has no ABI to host; the `lo` contrib module is not shipped.
- **Scope decision — direct writes to a catalog** (an UPDATE that changes a
  catalog row, a DELETE that matches one, an INSERT into a catalog) are
  0A000: the catalogs are computed from the store, so there is no row to
  change. An UPDATE leaving rows as they are reports them, as pgjdbc's
  updatable-result-set write-back needs.
- **Scope decision — a subscription never reaches its publisher.**
  Logical replication between servers is multi-node, which `CLAUDE.md`
  puts out of scope. `CREATE / ALTER / DROP SUBSCRIPTION` run as
  PostgreSQL 15.19 runs them up to the point where it would connect, so
  every check before that answers as PostgreSQL does. What would connect is
  0A000, named: `CREATE SUBSCRIPTION` with `connect = true` (its default),
  `REFRESH PUBLICATION` and a refreshing `SET / ADD / DROP PUBLICATION` on
  an enabled subscription, `ENABLE`, and `DROP` of a subscription that
  names a slot (outside a block; inside one PostgreSQL's 25001 comes
  first). PostgreSQL answers 08006 when its publisher cannot be reached.
- **Not the server — pgjdbc `ConnectionTest::pGStreamSettings`** asserts the
  CLIENT socket's receive buffer and flickers on its own.
- **Scope decision — the sqllogictest gauge on the Rust server**
  (`SECANTUS_GAUGE_SERVER=rust`, report `slt-raw-rust-server.json`): the lines
  it still reports are SQLite expectations PostgreSQL 15 also fails (`IN ()`
  is a syntax error; DELETE through a simple view succeeds;
  `col / CAST(32 AS REAL)` is a real; `415.0000000000000000` for numeric; an
  ungrouped column under COALESCE is 42803). The Python lane marks the same
  ones as expected divergences.
- **Scope decision withdrawn — EXPLAIN costs** (Joe, 2026-11-02, deciding
  RP-314). EXPLAIN printed PostgreSQL's plan shape with zero costs, on the
  ground that this server had no cost model; it now has one (`costsize.rs`)
  and the catalogs' `pg_statistic` rows, so every node prints PostgreSQL's
  estimate. A single relation's Seq Scan does since RP-314; each other node
  kind is its own item (RP-317 to RP-333), and which side of a hash join is
  built goes with RP-330.
- **Scope decision — a PARTIAL expression index** is not used for a WHERE
  comparing the expression with a constant (its field is absent outside the
  predicate) -- a plan choice; the WHERE still runs, as a scan.
- **Scope decision — planning-time constant-folding errors.** PostgreSQL
  raises `select 1/0 from (values (1)) v(a) where false` and `select f(0)
  from t where false` because `eval_const_expressions` folds every immutable
  subexpression over constants while planning, whether or not a row reaches
  it; here each answers zero rows. PostgreSQL's manual (4.2.14) calls this a
  quirk applications must not rely on, and folding anything PostgreSQL does
  not would raise errors it does not -- worse than zero rows. No answer a
  query returns differs. A cursor shows it too: since RP-744 its select
  list is computed as it is fetched, and since RP-897 its WHERE runs at the
  first FETCH, so `declare c cursor for select 1/0 from (values (1)) s(k)`
  (or `... where 1/(k - 1) > 0`) raises at the first FETCH where
  PostgreSQL 15.19, which pulls the one-row VALUES up and folds, raises at
  the DECLARE.
- **Known residual — PL/pgSQL `SQL expression` CONTEXT frame**
  (`tools/probes/plpgsql_expr_context.py`, 58 of 60 shapes match PostgreSQL
  15.19): `(array[1,2])[1]/0` (libpg_query deparses the subexpression without
  its parentheses, so it cannot be run alone) and `immutable_sql_fn()/0`
  (PostgreSQL inlines an IMMUTABLE SQL function before folding; a user
  function is not folded here).
- **Scope decision — foreign data**: no FDW handler exists, so a foreign
  table refuses reads and writes with PostgreSQL's own `55000` for a
  handler-less wrapper; `postgres_fdw` / `file_fdw` are contrib modules this
  server does not ship.
- **Scope decision — libc collations (Joe, 2026-12-02)**: a new store
  imports the host's locales as `initdb` does
  (`pg_import_system_collations`), once, and orders them through the
  host's `strxfrm_l`. (It superseded an earlier decision that only `C` /
  `POSIX` exist here.) What still diverges is RP-1546, and on Windows,
  where PostgreSQL 15 imports none, RP-2116.
- **Scope decision — the comparison functions whose magnitude is the
  platform's answer the SIGN only** (Joe, 2026-10-16): `bttextcmp`,
  `bpcharcmp` and `jsonb_cmp` compare under the database collation through
  `strcoll` (`bttextcmp('b', 'a')` is 14 on the macOS reference), and
  `tsvector_cmp` / `tsquery_cmp` by their storage layouts; each answers
  -1 / 0 / 1 in PostgreSQL's order, which is all PostgreSQL promises.
- **Scope decision — pgcrypto Blowfish and CAST5** PGP messages are verified
  against GnuPG, because both reference servers' OpenSSL 3 builds refuse
  those ciphers. Do not "fix" them to agree with a PG error.
- **Scope decision — constraint `oid`s** are this server's own numbers. An
  oid is an allocation counter (PostgreSQL's differ between two clusters
  given the same DDL); only consistency across the catalogs matters, which
  the corpora check through `conrelid` / `conindid` joins.
- **Scope decision — jsonb equality and UNIQUE do not use an index.** jsonb
  compares by value (`json::jsonb_value_key`), so an equality on a jsonb
  column no longer uses a btree index on it, and a jsonb UNIQUE constraint
  reads the table per write statement. A lookup over the stored text cannot
  be made sound (one value has unboundedly many spellings: `1`, `1.0`,
  `1e0`), and a value-keyed index is an on-disk format change for both PG
  servers. The costs stay as they are, correct.
- **Scope decision — a transaction is limited by WiredTiger's cache** (Joe,
  2026-10-25, RP-256). A transaction's uncommitted writes stay in the cache
  until it commits, where PostgreSQL's heap and WAL take any size to disk.
  The PG server raises the eviction triggers to 50%, so one transaction
  holds about 1,000,000 small rows at the 4G cache (2,000,000 fail). Past
  that it fails XX000 "Transaction is too large and will not fit in the
  storage engine cache". `ALTER TABLE ... ADD PRIMARY KEY` re-keys every
  stored row, so it counts each row again. Removing the limit means
  spilling a transaction's writes outside WiredTiger, a large project in
  the shared storage.
- **Scope decision — REPEATABLE READ answers 40001 after a wait when ANY
  transaction committed since its snapshot**, where PostgreSQL goes on unless
  the ROW changed. WiredTiger cannot continue a transaction after a conflict,
  so going on means a new snapshot, which under REPEATABLE READ is invisible
  only when nothing it could read later committed -- unknowable for the rest
  of the transaction. Narrowing to the conflicting table would let a later
  read see rows committed after the snapshot: a wrong answer, worse than a
  40001 every client must retry anyway. Two things are not counted as
  commits (batch 76): the checkpointer's saves of the page models, which no
  snapshot reads, and a duplicate key. A key another transaction committed
  is PostgreSQL's 23505 whatever the snapshot, and that error ends the
  block, so the moved snapshot is never read.

## 3. Deferred work (skipped from a slice, ready to come back)

- **CLOSED (scope record, batch 68, 2026-10-07) — RUST pgserver:
      reading ONE ROW BY PRIMARY KEY, the per-statement gap to PostgreSQL.**
      Release build against PostgreSQL 15.19, libpq `PQexecPrepared`: PK read
      ~41-43 us against PostgreSQL's 25.4; extended `select 1` 32.0-33.1
      against 21.4-22.1; simple `select 1` 27.9-28.8 against 22.7-23.0. The
      gap is CPU on the connection's thread, spread over many pieces none
      above ~1.4 us (the two socket syscalls PostgreSQL also makes, the
      storage read, Describe, the extended group's open / commit,
      `install_user_types`, malloc / free). No single lever is left; closing
      the gap would mean restructuring the statement path (PostgreSQL runs a
      cached plan in a process-per-connection backend with no hand-offs),
      not fixing a hot spot. Two things already tried and rejected, so they
      are not re-tried: skipping the per-statement transaction group for
      statements that touch no storage (moves `select 1` by ~3 us, leaves
      every real query where it was, and risks statement-level snapshot
      consistency), and a per-session WiredTiger cursor cache (cursor opens
      3 -> 2 per row read, no measurable change).

- [ ] **OPEN — `test_connect_error_multi_hosts_each_message_preserved` failed
      twice in a full psycopg-gauge run; cause UNKNOWN, and socket exhaustion
      is now RULED OUT (measured 2026-09-19).** The test connects to two RFC
      5737 reserved addresses and requires both attempts to fail with
      `connection timeout expired`. It never touches this server. It runs in
      the gauge (re-enabled by PR #1484; standalone it connects 6/6 in 4.04s
      with the expected error). The unexplained part is that two runs failed
      it in **0.04s** — an immediate `connect()` error rather than a timeout.

      Ruled out by measurement during a full gauge run: ephemeral-port
      exhaustion (peak 1,155 of 16,384, sawtoothing, no leak) and descriptor
      exhaustion (`ulimit -n` 1,048,576; weaker evidence, the fd sample
      followed the runner rather than its pytest child).
      **If it recurs, capture the exception text and errno before theorising** —
      that names the failure and distinguishes the remaining possibilities.
      Not seen on Linux (2026-12-02, Ubuntu 24.04 on WSL2, RP-014's run):
      it passed in both transports, 4.02 s sync and 4.02 s async.
      Backlog-ID: RP-006
      Verify: none -- client-side psycopg test flake connecting to reserved addresses; never touches the server

- [ ] **OPEN — Rust PostgreSQL server on LINUX: durable writes are
      1.2-1.4x slower than PostgreSQL at eight clients and reads ~1.1x
      (0.1.0-beta.15, 2026-10-13); one client's statement costs ~3x
      PostgreSQL's CPU.** Different from the macOS entry below: on Linux the
      cost of one statement is the problem, not concurrency.

      **Current state** (DigitalOcean `c-16`, Xeon 8280, ~12,200 `fdatasync`
      a second, PostgreSQL 16 defaults, neither server over TLS, seven
      trials, eight clients, PostgreSQL / 0.1.0-beta.15): insert 20,106 /
      15,866 (1.27x); insert into a shared table 20,753 / 16,703 (1.24x);
      update 22,843 / 16,655 (1.37x); select 54,395 / 48,849 (1.11x). A rate
      is comparable only within one run. The site publishes the 8-client
      rows only (Joe's call, 2026-10-12); with clients on separate droplets
      the 1- and 4-client rows are steady (2% to 9% spread on this server)
      and publishing them is Joe's call.

      **How to measure.** `invoke do-pg-bench` (clients on the two client
      droplets over the private network by default; `sslmode=disable` in
      every DSN, checked against `pg_stat_ssl`). A `c-16` is not one
      machine: each run records the processor and `pg_test_fsync`'s rate in
      `facts.txt`; compare two runs only when those agree. `do-pg-bench`
      refuses a server disk under 5,000 `fdatasync` calls a second, and
      `invoke do-pg-up` replaces droplets until one passes. Over loopback,
      1- and 4-client rows move with CPU placement (this server loses 15% to
      25% unpinned, PostgreSQL 2% to 6%) and with the disk's own sync-rate
      spread (~13%); `pg_concurrency.py` has no pinning option.

      **The single-connection cost** (2026-10-13, data in
      `bench/results/pg-droplet/2026-10-13-single-connection-cost/`): no
      thread hand-off (one server thread wakes once a statement); it is CPU
      on that thread, 61 us a statement against PostgreSQL's 22 — ~97,000
      user-mode instructions to 35,000, at 0.54 IPC to 0.91, with 684 branch
      mispredictions to 89 and 2.4x the instruction-cache misses. The
      symbolised profile is flat (nothing above 3%, the allocator first).
      The release build already has fat LTO, one codegen unit and a profile
      (`scripts/build_pg_release.sh`); the placement sensitivity follows from
      the longer run per statement.

      **Three slow update trials, never seen again, cause unknown.** In the
      0.1.0-beta.13 run of 2026-10-13, eight clients updating by primary key
      gave 12,418 and 12,209 a second and then 8,019, 8,156 and 9,000, one
      server process throughout. Fifty-four further trials on three droplets
      had none (`bench/results/pg-droplet/2026-10-13-slow-update-trials/`).
      The benchmark now records the disk's flush time and the server's CPU a
      statement for every trial and prints an unsteady row trial by trial,
      so the next one says which it was.

      **What is left on the prepared write path, in order of what the
      profile offers:**
      - a stored value into a column the planner converts (`numeric`,
        `timestamptz`, `bool`, `char(n)`, a domain...) is still planned per
        Execute. Since 2026-12-02 a `varchar(n)` (a string of at most n
        characters), an unbounded `varchar` and a `smallint` (an int32 in
        range) are templated, each execution running that check on its
        own value (`plan_cache::StoreCheck`); a conversion that changes the
        value would need the planner's conversion run at substitution;
      - a parameter of a kind with no stand-in (bool, date, numeric, bytes,
        NULL) is never templated at all;
      - once any table in the database has row-level security, nothing is
        templated;
      - `execute_statement` outside `update_matching` (~20% of an UPDATE);
      - an int bound for a `float8` or `numeric` column is still planned
        per Execute (only int32 -> `bigint` is carried).

      **What is left on the unprepared statement** (measured on the
      development Mac only, NOT re-measured on Linux; `bench/
      pg_statement_cost.py`'s `select_row_var` stage):
      - a statement whose shape is not templated still pays one parse,
        and 70% of a parse is libpg_query packing its tree to protobuf
        (`protobuf_c_message_pack` walks all ~270 alternatives of the
        `Node` oneof for every node, twice). Not ours to change, and
        `pg_query` 6.2 has no parse that skips it;
      - a decimal or exponent literal, a negative number written against
        its operator (`k =-5`), a string with a backslash or an `E''`
        prefix: not taken out by `plan_cache::literal_family`, planned
        every time;
      - the plan cache is per connection and holds 256 entries, cleared
        whole when full.
      **Measured on Linux x86_64, 2026-12-02** (Ubuntu 24.04 on WSL2, 16
      cores, load under 2; release builds without PGO; PostgreSQL 15.20 on
      a throwaway private cluster; local A/B numbers, never for the site):
      - `bench/pg_statement_cost.py`, microseconds a statement, ours /
        PostgreSQL: `ping` 47.4 / 46.4, `select_const` 81.1 / 63.3,
        `select_row` 131.1 / 68.6, `select_row_var` 167.4 / 90.1,
        `select_row_p` 132.5 / 70.7, `update_row_p` 1,719 / 1,516 (a
        synced commit each). What each step adds: parse and plan of
        `select 1` +33.7 / +16.9, the catalog and storage read of one row
        +50.0 / +5.3, a new literal each time +36.3 / +21.5. So on Linux the
        gap is the one-row read (ten times PostgreSQL's), more than parse;
      - a prepared INSERT into `(int, varchar(40), smallint, text)` and a
        prepared `UPDATE ... SET name = $1 WHERE k = $2`, inside one block,
        5,000 each: before the `StoreCheck` change (`8db35e7a8`) 160 / 325
        us, after it 133 / 264 us (four alternated rounds each, no
        overlap), PostgreSQL 80 / 87 us.
      Backlog-ID: RP-007
      Verify: none -- Linux throughput/CPU-per-statement benchmark campaign

- **ACCEPTED AS A LIMIT 2026-10-07 (Joe), and may be revisited — Rust
      PostgreSQL server on macOS: a READ statement costs ~1.45-1.6x
      PostgreSQL's, and durable writes reach ~3x scaling at 8 clients against
      PostgreSQL's ~4x (batch 72).** Not being worked: no lever above ~1us is
      known for reads, and the write gap is the hand-off between one group's
      log write and the next (the disk is ~55% busy at N=8). Joe kept the
      option to reopen it; a session that does should re-measure batch 72's
      numbers first (`bench/pg_concurrency.py`, `bench/pg_statement_cost.py`
      against a release `secantusd-pg`, `SECANTUSD_PG` set from a worktree,
      no other suite running). Constraints that shape any reopening:
      - **Group commit that acknowledges before the flush was tried and
        DROPPED** (Joe: match PostgreSQL visibility) — it made a row visible
        to other sessions before its flush. WiredTiger prepared transactions
        are refused on logged tables, so they are no way round it.
        `test_concurrent_acknowledged_commits_survive_a_kill_in_durable_mode`
        is the guard.
      - **Do NOT "lift the global lock" as a concurrency fix** — it guards
        DDL and admin paths, not row writes, and protects the oplog's
        strictly-monotonic `seq` / event order and the durable-close /
        checkpoint path.

### 3.1 Authentication

- [ ] **RUST PG server: what the login rules leave.** TLS, SCRAM channel
  binding, client certificates, `--tls-require`, `pg_stat_ssl`,
  refusing unknown users (the default; `--trust-unknown-users` opts out),
  `--hba-file`, revocation lists, user name maps,
  `--tls-client-name DN` and reload are in (`crates/secantus-pg/src/tls.rs`,
  `scram_binding.rs`, `hba.rs`, `crl.rs`, `ident.rs`, `live.rs`). The three
  login comparisons against PostgreSQL 15 (`tools/probes/pg_login_options.py`,
  `pg_login_tls_files.py`, `pg_login_hba.py`) run in
  `tests/test_rust_pg_login_differential.py` (CI's `pg-oracle` lane; locally
  only with `SECANTUS_PG15_BIN` set). Open:
  - **Without a `pg_hba.conf` a role with no password is trusted** (with
    one, a `scram-sha-256` line refuses it). A user there is no role for is
    refused, as on PostgreSQL, unless `--trust-unknown-users` is given.
  - **With `--hba-file`:**
    - **Refused at startup, by line number**: the methods that need an
      outside service (`peer`, `ident`, `gss`, `sspi`, `ldap`, `radius`,
      `pam`, `bsd`) and `include` directives (PostgreSQL 16's).
    - **A `map=` on a method other than `cert` is refused**; PostgreSQL
      takes it for `ident`, `peer`, `gss` and `sspi` too, none of which is
      read here.
  - **TLS files:**
    - **A revocation list's issuing distribution point named relative to
      its issuer is refused at startup** (`crl.rs`); one with a full name,
      and a reasons-only or indirect list, answer as PostgreSQL 15.19 does.
    - **Scope decision (Joe, 2026-11-25, RP-747): where PostgreSQL's answer
      is its OpenSSL's, the CURRENT OpenSSL's is kept.** A delta list is
      never a certificate's list (no `X509_V_FLAG_USE_DELTAS`; OpenSSL
      3.0.22, 3.5.9, 3.6.5 and 4.1.0 pass it over, so an issuer with only a
      delta answers "unknown ca"). Every OpenSSL line has answered so since
      its 2026-08-25 release (3.0.22, 3.4.7, 3.5.8, 3.6.4, 4.0.2), which
      fixed `get_crl_score` reaching its delta check only with extended CRL
      support on; before it (Ubuntu's 3.0.13, Homebrew's 3.6.3) a delta was
      read as a full list. The login comparisons' references link a fixed
      OpenSSL to match, and `tests/test_rust_pg_login_differential.py`
      refuses one that is not by name: CI builds one
      (`.github/actions/pg15-current-openssl`, 3.5.9), and a developer box
      uses Homebrew's `postgresql@15` (OpenSSL 4) or one built against a
      fixed `openssl@3`.
    - **A self-signed root is never checked against the revocation lists**,
      as OpenSSL 3.6 has it (`check_cert_crl` skips it). PostgreSQL linked
      against an older OpenSSL (3.0.13 on Ubuntu 24.04) checks the root as
      well, so a list scoped to user certificates or to a distribution point,
      issued by the root, refuses every chain there and none here. The login
      probe issues its scoped lists from an intermediate, where the two
      versions agree.
    - **A user name map's patterns are read as the SQL `~` operator reads
      them** (the `regex` crate, through `pg_regex_source`'s POSIX-class
      translation, 2026-10-15), so they share that engine's distance from
      PostgreSQL's advanced regular expressions.
  - **The libpq scenarios (`attempt`) in the login probes do not retry**
    when the answer is the close; `raw_first` does (up to four times), after
    `pg_login_tls_files.py` once failed 479 of 480 in CI when the client
    read PostgreSQL's close before its `unknown ca` alert. None of the libpq
    scenarios has shown the race.
  - **The TLS gauge run sets `PGSSLMODE` for libpq, so a test that names
    its own `sslmode` is not moved onto TLS by it**; and a test that fails
    in BOTH the plain and TLS runs is printed and does not fail the
    `psycopg-tls.yml` lane, which is the plain gauge's number and has no
    Linux lane that gates it.
  Backlog-ID: RP-013
  Verify: none -- what is left needs an outside service (peer, ident, gss, sspi, ldap, radius, pam, bsd), or is the regex engine, a relative-name distribution point, or probe tooling; the login comparison (tests/test_rust_pg_login_differential.py) pins the rest

## 5. Known bugs and edge cases to watch

- [ ] **NOT REPRODUCED -- left open as a watch item. SERIALIZABLE
  raised a false 40001 once in the GIN isolation spec (2026-11-10).**
  `tests/backlog/test_rp_isolation.py::test_ssi_index_access_methods[predicate-gin]`
  (RP-254's regression test) failed in a local `gate_pg.sh --fast` backlog
  step, under a load average of about 14 on 12 cores. In permutation
  `ra1 ro2 wo1 c1 wb2 c2`, `wb2` (`insert into gin_tbl values (array[2])`)
  was 40001 `could not serialize access due to read/write dependencies
  among transactions`, `Canceled on identification as a pivot, during
  write`. PostgreSQL 15.19 inserts and commits there: `ra1`'s `p @>
  array[1] limit 1` holds SIREAD locks only on key 1's GIN pages, so `wb2`
  makes no conflict. Here `ra1`'s read overlapped `wb2`'s write, which
  points at the read locking more GIN pages than PostgreSQL does, perhaps
  rows read past the LIMIT. That was not measured. The batch's change at
  the time, RP-843 (select-list literal typing), is not on any path this
  spec runs, and the gate before the rebase passed it. On the same commit
  it then passed 4 of 4 runs alone and 24 of 24 runs six at a time. On a
  recurrence, record which GIN pages `ra1` locked (`pg_locks` of s1 before
  `c1`) and how many rows its scan read. It reproduced on Linux CI on
  2026-11-23 (PR #2958, run 45090485822, job 137418770491), in permutation
  `rc1 ro2 wo1 c1 wa2 c2`, where `wa2` got the same 40001 "Canceled on
  identification as a pivot, during write" and PostgreSQL inserts and commits.
  Again locally on 2026-11-28, in RP-1094's `gate_pg.sh --fast` backlog
  step after a rebase (load average about 3-4, the other lane running;
  the change was only `pg_get_viewdef`'s printer): in permutation `rc1
  ro2 wa2 wo1 c1 c2` every step matched until `c2`, which was 40001
  "Canceled on identification as a pivot, during commit attempt", where
  PostgreSQL commits. So the false pivot is found at commit too, not only
  during a write.
  **Not reproduced on Linux x86_64 (2026-12-02, Ubuntu 24.04 on WSL2,
  debug build of `0fc38048a`):** the `predicate-gin` case 40 times,
  alone and then beside the other Phase 1 loops (load 7 to 13), each
  run also taking RP-1652's `inet-analyze` case; none raised 40001.
  CI's own runner did not reproduce it either (run 46826059603 on `linux-pg-
  diag`, 2026-12-02): `[predicate-gin]`, `[inet-analyze]` and the `[bit]`
  GIN test 40 of 40 each.
  Verify: none -- intermittent, not reproduced; RP-254's isolation test is the check
  Backlog-ID: RP-848
- [ ] **NOT REPRODUCED -- left open as a watch item. `CREATE TABLE`s late in
  a transaction block cost over twice the first ones, once, on Linux CI
  (2026-11-30).** RP-1112's regression test
  (`tests/backlog/test_rp_catalog_latency.py::test_ten_create_tables_in_one_block_cost_what_they_do_one_at_a_time`)
  failed in `pg-oracle (backlog-long)` of run 46490841533 (the gate of an
  RM-071 change to the MongoDB server's `explain`, which touches no PG or
  storage crate): the first four 9.7 ms each, the last four 21.5 ms against
  a limit of 21.4 (all: 8, 10, 10, 10, 10, 10, 10, 10, 13, 14, 14, 24, 22,
  26, 21, 19 ms, each the faster of two blocks). On arm64 macOS the same
  day, a debug build of that tree passed 6 of 6, and six blocks of 16
  were flat at about 35 to 59 ms a statement. The cause is not known:
  runner load over the end of both blocks, or a cost that grows there. On
  another sighting, time longer blocks on Linux before touching the limit.
  **Timed on Linux (2026-12-02, Ubuntu 24.04 on WSL2, debug build of
  `8db35e7a8`):** within one block the cost barely grows, the last
  quarter against the first 34.6 to 34.3 ms at 16 statements, 46.0 to
  43.2 at 32, 69.4 to 62.1 at 64. But each larger block ran on a schema
  the smaller ones had grown (0, 48, then 144 tables), and its
  statements cost more with every table: that was RP-1765 (fixed in PR #3494), a block's
  DDL growing with the SCHEMA, which a module-scoped server holding
  hundreds of tables would show as late statements costing twice.
  Verify: none -- one failure on a Linux runner, not reproduced; the regression test stays in CI
  Backlog-ID: RP-1530
- [ ] **NOT REPRODUCED -- left open as a watch item. A cancel during the
  parse was honoured late on Linux CI twice, in both of RP-002's
  regression tests (2026-11-08, 2026-11-10).** `tests/backlog/test_rp_triage.py::test_cancel_during_parse_is_honoured_with_user_code_present`
  (RP-002's regression test) failed in CI's `pg-oracle (backlog)` lane on
  snapshot PR #2480 (`e8272d38`): `cancel honoured 0.65 s after it was
  sent`, budget 0.25 s. RP-002's own record puts the unfixed bug at about
  0.6 s on CI, where the lock pass swallowed the cut-short parse and later
  passes parsed the statement again. So this looks like an intermittent
  return of that path, not slowness. A rerun of the same commit passed,
  and the test passed in each of the 30 previous runs of that lane (main,
  pg-batch-ci, rm-batch-ci). The snapshot carried RM-320, which changed
  the shared storage crate (a transaction older than an index refuses to
  write past it). Found by the MongoDB batch; not worked from that side.
  On a recurrence, capture which passes parsed the statement and when each
  checked the cancel flag.
  **Second recurrence (2026-11-10), in the other test:**
  `test_cancel_during_parse_is_honoured_at_once` failed in the same lane on
  snapshot PR #2591 (`2d70153d`, job 129547189731): `cancel honoured 0.53 s
  after it was sent`, budget 0.5 s, the 57014 at 1.03 s where PostgreSQL
  15.19 answers at 0.515 s. The snapshot's one change was RP-741 (NULLIF's
  operand typing), which no parse or cancel path reaches. It was not
  reproduced on macOS (130 runs, up to 4 at once at load ~14, all within
  0.09 s). The same day RP-748 (RP-202's test, late under load) was traced
  to a loop in `optype::check_aexpr` with no cancellation point, over every
  item of the `IN` list (RP-530's row check), about 70 ms in a debug build
  and half a second under load. This statement's `1 in (...)` goes through
  that loop too, so it is the likely cause here as well, but neither
  RP-002 failure was traced, so this stays a watch item. Both RP-002 tests
  now print the server's cancel trace (`SECANTUS_PG_CANCEL_TRACE`) when
  they miss their budget: on a recurrence, read which stretch the trace
  shows without a check. A third the same morning: the user-code test
  at 0.33 s against 0.25 s on RM snapshot PR #2601 (job 129641495115),
  whose change (RM-385, MongoDB statement statistics) reaches no PG path.
  **Fourth, traced (2026-11-10):** the user-code test at 0.37 s on PG
  snapshot PR #2655 (`cd41d329`, job 130097550779). The trace shows no
  stretch without a check on the statement's own thread. Instead the
  statement's first parse ran 0.5 s (about 70 ms elsewhere) beside two
  parse threads earlier statements had abandoned, and after the cancel
  (+0.507) a privilege pre-pass that swallowed the cut-short parse
  started a SECOND parse thread (+0.526, which took 100 ms to start);
  the 57014 left at +0.866. Each abandoned thread parses to the end and
  then frees its 200,000-item tree (113 to 144 ms here). Fixed in part:
  `cancel::interruptible` now answers a pending cancel before starting
  any work, as PostgreSQL's next CHECK_FOR_INTERRUPTS would, so no parse
  starts after the cancel (unit test `cancel::tests::a_pending_cancel_starts_no_work`).
  What remains is the CPU the parse threads abandoned BEFORE the cancel
  take until they finish, since libpg_query cannot be stopped mid-parse.
  Left open as a watch item until the lane stays green.
  **Not reproduced on Linux x86_64 (2026-12-02, Ubuntu 24.04 on WSL2,
  debug build of `8db35e7a8`, `SECANTUS_PG_CANCEL_TRACE=1`):** both
  tests 60 times at load 7 to 13 (the other Phase 1 loops beside them),
  none late.
  CI's own runner did not reproduce it either (run 46826059603 on `linux-pg-
  diag`, 2026-12-02): both tests 40 of 40 each, with
  `SECANTUS_PG_CANCEL_TRACE` set.
  Backlog-ID: RP-571
  **Fifth, in RP-303's test (2026-12-17):** `tests/backlog/test_rp_named_parse_cancel.py::test_a_cancel_while_a_named_parse_records_its_statement_is_the_parses_57014`
  failed in `pg-oracle (backlog)` on main run 50041784412 (job 154265743954,
  `ae35e9f6`, a merge of two MongoDB-only PRs, #3815 and #3816, which reach
  no PG path): the Parse answered 57014 (the cancel met it) but
  `cancel honoured 0.50s after it was sent`, against a 0.5 s budget where
  PostgreSQL 15.19 answers in about 0.015 s. The lane's xdist workers were
  running 20 to 37 s tests beside it. It is the same family: a late 57014
  on a loaded Linux runner, the abandoned-parse-thread CPU the entry above
  describes. This test does not print the cancel trace on a miss, so none
  was captured: on a recurrence, give it RP-002's trace-on-miss.
  Verify: none -- intermittent, Linux CI only, not reproduced on macOS; RP-002's two regression tests are the check, and print the cancel trace on a miss
- [ ] **RUST pgserver: the planner's choices that decide row order are only
  partly modelled.** **Decided (Joe, 2026-10-16): build a cost model** --
  enough of PostgreSQL's planner to make its choices, since the order rows
  come out in (and ties under ORDER BY) is the order of the plan it picks.
  Built so far (`secantus-pgplan/src/hashagg.rs`, 2026-10-16): a GROUP BY
  of bare columns over one table, with no WHERE and no grouping sets, comes
  out in PostgreSQL's HashAggregate order -- its estimate of the groups over
  a table with no statistics (`estimate_rel_size`'s 10-page minimum,
  `estimate_num_groups`' defaults), its tuple hash, and simplehash's
  placement and iteration -- and an ORDER BY over it sorts with
  PostgreSQL's quicksort. So does a `SELECT DISTINCT` of bare columns
  (a HashAggregate over the select list), and both under a WHERE, whose
  rows and groups are estimated with the planner's default selectivities
  (`filter_selectivity`: equality, `<>`, ranges, `IN`, AND, OR). And the
  choice between that HashAggregate and a Sort + Group (or a Unique) is
  PostgreSQL's (`secantus-pgplan/src/costsize.rs`, 2026-10-16): the
  cheapest scan priced as a sequential, bitmap heap or index scan (the
  heap's real pages, `btcostestimate`, Mackert-Lohman), `cost_sort`,
  `cost_group`, `cost_agg`, and `add_path`'s 1% fuzz, under which the
  sorted path's order wins a tie; a GROUP BY holding the whole primary key
  groups by it alone; an ORDER BY over the group keys moves them first;
  an aggregate with DISTINCT or its own ORDER BY is never hashed; and
  under a LIMIT with no ORDER BY a Group over an index scan in the keys'
  order is weighed too, by the cost of the first rows the LIMIT takes.
  186 of 186 shapes match 15.19 at 40, 300 and 3,000 rows. A table
  ANALYZE measured is modelled too (2026-10-16): ANALYZE records each
  column's `pg_statistic` row as `compute_scalar_stats` computes it from a
  sample of the whole table (`stanullfrac`, `stadistinct`, `stawidth`;
  `hashagg::analyze_column`) and `relpages` / `reltuples`, as a snapshot,
  and the group estimate reads them (`get_variable_numdistinct`); the
  hash table's growth is simplehash's (an integer threshold, checked on
  every row's lookup). 212 of 212 shapes over analysed int, text, bool,
  float8, char(n), varchar and NULL-bearing columns match 15.19 at 20 to
  10,000 rows, and again with half as many rows, and four times as many,
  inserted after the ANALYZE. A WHERE over an analysed table is
  estimated too (2026-10-16, `secantus-pgplan/src/colstats.rs`): ANALYZE
  keeps each column's most common values, histogram and correlation as
  `compute_scalar_stats` builds them, and a WHERE of comparisons with
  constants (`=`, `<>`, `<`, `<=`, `>`, `>=`, AND) gets `var_eq_const`'s
  and `scalarineqsel`'s selectivities (the MCV and histogram split, the
  histogram's ends read from an index as `get_actual_variable_range`
  does, `clauselist_selectivity`'s range pairs); an index scan's cost
  reads the column's correlation (`cost_index`), a Group over an index
  scan in the keys' order is weighed with or without a LIMIT, and the
  groups reach the hash table in the heap's order. 120 of 120 such shapes
  match 15.19 at 20 to 10,000 rows, 168 of 168 and 84 of 84 with rows
  inserted after the ANALYZE. So do `IN` lists (`scalararraysel`), `OR`s
  (`clauselist_selectivity_or`, with a BitmapOr path priced where each
  arm's index quals are on one column leading one index:
  `cost_bitmap_or_node`), `IS [NOT] NULL` (`nulltestsel`) and a measured
  WHERE under a LIMIT, and a non-unique integer index whose duplicates
  deduplication merges onto one leaf is sized so (`_bt_dedup_pass`):
  144 of 144 such shapes, 72 of 72 with rows inserted after the ANALYZE,
  and 28 of 28 deduplicated-index shapes at 300 to 3,000 rows. Batch 15
  (2026-10-16) added `NOT IN` (`<> ALL`), `IN` lists of nine or more (a
  hashed ScalarArrayOpExpr: a startup of a hash a value, a hash and a
  comparison a row) or with a repeated value, `OR`s as `canonicalize_qual`
  leaves them (`pull_ors`, `process_duplicate_ors`), null tests as index
  quals, one bitmap heap scan over `choose_bitmap_and`'s pick of every
  bitmap path (BitmapAnds inside a BitmapOr arm and beside one), a plain
  index scan's rows in its index's order, and VACUUM: `relpages`,
  `reltuples` and `relallvisible`, the visibility map's count stored by a
  later ANALYZE or CREATE INDEX (a row inserted since clears its page),
  and index-only scans priced with the all-visible fraction when the index
  holds every column read. 88 of 88 such shapes; 258 of 300 VACUUM shapes
  at 20 to 3,000 rows against a private 15.19 cluster (VACUUM cannot run
  in a transaction block), the other 42 each the deduplicated-index
  decline below (checked shape by shape), keeping the order they had
  before. Not yet:
  - An `OR` in the WHERE (a BitmapOr path), which keeps the HashAggregate
    unpriced (and is declined under a LIMIT); a DISTINCT with an ORDER BY,
    whose sort is not weighed; an ORDER BY with a LIMIT.
  - A WHERE with a pattern, `IS NULL` or an expression (declined).
  - GROUP BY an expression, over a join or a subquery, and past about
    50,000 estimated groups, where the HashAggregate's spilling is priced.
  - A table whose rows are not text, bytea or fixed width (numeric, arrays,
    json): its heap pages are taken at the estimated density.
  - DISTINCT ON, and a citext DISTINCT, which PostgreSQL sorts.
  - The size
    CREATE INDEX and an ALTER TABLE that builds an index record and what
    ANALYZE stores are modelled (`__sql_relstats__`), but not REINDEX's
    or CLUSTER's, nor across RENAME.
    Declined over an analysed table, keeping the old order: a range over
    a column that is not an integer (a text histogram is in the
    reference's locale: `select g from t3 where t > 'x2' group by g`), or
    equality on a text column whose repeated values overflow the MCV
    list; a hashed list inside an `OR`; an arm holding an `OR` of its own
    in a BitmapOr, or one whose index quals the WHERE's other clauses
    would join (`build_paths_for_OR`); a qual on a column that only a
    later column of an index holds; two bitmap paths tied in cost and
    selectivity; a statement whose columns read are not known (an
    expression, a HAVING, an aggregate's FILTER) over a vacuumed table; an
    index-only scan of an all-visible heap through a deduplicated index
    past one leaf, whose size is not modelled (`select distinct g from ti
    limit 3` at 1,500 rows); a
    join on its columns (`eqjoinsel` over its most common
    values); a key of a type whose statistics are not modelled (dates,
    numeric, arrays); extended statistics (`CREATE STATISTICS`); a table
    of more rows than ANALYZE samples (30,000), whose sample is random.
    A deduplicated non-unique index past one leaf keeps
    `btree_size`'s undeduplicated estimate, as without statistics, where
    the heap's pages dominate. VACUUM FULL is declined, and so is a
    vacuumed table that now holds fewer rows; an UPDATE or DELETE after a
    VACUUM clears visibility-map bits this model does not see. A NULL in
    an `IN` list is dropped by the lowering, where PostgreSQL still counts
    it in the list's length (its cost, and the nine for hashing). A
    ROLLBACK undoes ANALYZE's `relpages` / `reltuples` here, which
    PostgreSQL writes in place.
  - Joins: the join method (`secantus-pgplan/src/joincost.rs`: hash and
    merge joins priced as PostgreSQL does) decides whether a cursor over
    `a [LEFT] JOIN b ON a.x = b.y ORDER BY a.x` scrolls (at a cursor's
    tenth of the rows; 96 of 96 shapes match 15.19; this was RP-043), and
    the order a join of two tables on one equality emits its rows: a
    merge join's sides in key order, ties as each side's quicksort leaves
    them; a hash join's matches in its bucket's order (33 of 33). Under a
    WHERE each side is filtered by its own conjuncts before it is put in
    order, the plan is priced with them (either side outer, `add_path`'s
    startup costs, and under a LIMIT the fractional cost, where a nested
    loop over a materialised inner usually wins), and a WHERE no
    NULL-extended row passes makes a LEFT join inner (159 of 159 shapes
    at 20, 300 and 3,000 rows). A join on one expression equality
    (`on a.x = b.y + 3`, either side or both) is sorted or hashed by each
    side's value, priced with no statistics for the expression and its
    operators in the clause's cost; a LIMIT straight over a general join
    is priced for its rows (57 of 57). The ON's and WHERE's equalities
    form PostgreSQL's equivalence classes: one with a constant filters
    every member's side by it and leaves an inner join no join clause (a
    nested loop over every pair; a LEFT join's outer constant filters the
    inner side and its ON then selects every pair), one without filters
    each side by the equalities among its own members and joins on its
    first member each side (102 of 102). A chain of three stored tables
    on two column equalities, inner or LEFT, is planned by PostgreSQL's
    join order search (`secantus-pg/src/join_search.rs`): each pair a
    clause joins, then each with the third, in one `add_path` list, in the
    orders the outer joins allow; a LEFT join's hash right join returns
    the rows nothing matched in its hash table's order, two tables or
    three. An inner chain whose clauses share a key is one equivalence
    class over the three tables: every pair joins on its derived clause,
    and a merge join reads a pair already merged on the class unsorted,
    materialised (integer keys only). 83 of 86 shapes at 20, 300 and
    3,000 rows; the three left are a merge right join. A chain of four
    stored tables joined INNER, each on one column equality to a table
    before it with no column in two clauses, runs the same search over
    four relations (`secantus-pg/src/join_order.rs`), bushy pairs
    included, INNER or LEFT: a LEFT join's `SpecialJoinInfo` limits the
    orders as `join_is_legal` does, an inner join above makes the LEFT
    joins below it whose nullable table its clause reads inner, and a
    LEFT join's right join (hash or merge) runs with its preserved side
    hashed or merged in (71 of 71 four-table shapes at 20, 300 and 3,000
    rows). A merge right join returns the rows nothing matched in their
    key's place, three tables or four. An INNER chain of four whose
    clauses share a key is one equivalence class over three or four of
    them (2026-10-19): its members in `process_equivalence`'s order (each
    ON as written, `JoinNode::Join::equi_reversed`), any two relations
    holding members joined on its derived clause, and a merge join on it
    read unsorted by a merge join above on it, its paths kept apart from
    paths in another class's order (`JoinRel::add_paths_on`); 135 of 135
    shapes at 20, 300 and 3,000 rows, the 108 tree shapes unchanged. The
    same search runs chains of five to eight tables (2026-10-19; eight is
    `join_collapse_limit`, past which PostgreSQL does not flatten the
    JOINs and the search declines): 144 of 144 tree shapes of five, six
    and eight tables at 20 and 300 rows. A join's order counts only while
    something above can use it (`truncate_useless_pathkeys`, 2026-10-20):
    an edge's once its clause is inside the relation, the class's once
    every member is, so a path merged on an edge no longer stands beside
    an equally cheap one in the class's order and decides a tie; a class
    over a chain of five went from 12 to 21 of 27 shapes at 20, 300 and
    3,000 rows, every other shape unchanged. A hash join too big for
    `work_mem` x `hash_mem_multiplier` (4 MB x 2) is split into batches
    (`ExecChooseHashTableSize`, 2026-10-20): each join relation carries
    its row WIDTH, the columns still needed above it (the query's, a
    clause's key to a table outside it, the class's members while one is
    outside; `JoinRows::needed`), the batches' page I/O is priced
    (`initial_cost_hashjoin`, virtual buckets in `final_cost_hashjoin`),
    and the rows come out batch by batch, an outer row hashing to a later
    batch joined after every row of batch 0 (`ExecHashGetBucketAndBatch`);
    the class over five tables 27 of 27. A hash RIGHT join split into
    batches returns each batch's unmatched rows after its probes, which is
    not modelled: the search declines it. A RIGHT join is planned as the
    LEFT join of its sides swapped (`reduce_outer_joins` flips
    `JOIN_RIGHT`, 2026-10-20), and a WHERE that makes its LEFT side
    non-null makes it inner and is pushed to that side's scan; of 33
    RIGHT-join probes at 20 and 300 rows, 24 match (8 before). The search
    takes any tree of INNER and LEFT joins, not only a left-deep chain
    (2026-10-20): a LEFT join whose nullable side is an inner join of
    tables keeps that side whole (`make_outerjoininfo`'s
    `min_righthand`), and `reduce_outer_joins` runs top down over the tree
    (three tables when bushy, four to eight in any shape). Bushy trees of
    three to five tables: 21 of 24 probes at 20 and 300 rows (none
    before); RIGHT joins 27 of 33. A LEFT join whose nullable side holds
    another LEFT join is searched too (2026-10-25): `make_outerjoininfo`
    widens its `min_lefthand` / `min_righthand` by the lower outer join's
    when the clause reads its nullable side, and a LEFT join's ON makes
    the tables it reads non-null inside its nullable side
    (`reduce_outer_joins`): 18 of 20 nested shapes of three and four
    tables at 20 and 300 rows, the two left a class with a LEFT join
    (below). A FULL join of two stored tables on one column
    equality is planned too (2026-10-25): a Merge or Hash Full Join,
    either side outer (`add_paths_to_joinrel` with no nested loop), the
    hashed side's rows nothing matched last in its hash table's order, a
    merge's in their key's place (a NULL key's when its scan reaches it);
    a WHERE that cannot hold for a NULL-extended side makes it a LEFT,
    RIGHT or inner join (`reduce_outer_joins`), and an ALTER TABLE that
    builds an index records the table's size as CREATE INDEX does
    (`index_update_stats`). 56 of 56 shapes at 20 to 3,000 rows a side,
    with and without a primary key and NULL keys (none before). A join's
    ON reduces the outer joins below it as `reduce_outer_joins` does
    (2026-10-25): an inner join's strict ON passes the tables it reads to
    both its sides, a LEFT join's to its nullable side, so a FULL, LEFT or
    RIGHT join there whose nullable side holds one is made LEFT or inner
    before the search; 22 of 24 three- and four-table shapes (10 before),
    the two left a FULL join nothing reduces. A FULL join that stays FULL
    in a chain of three tables is searched too (2026-10-25): a FULL join's
    minimum sides are its whole ones, so its pair joins first, priced and
    run as two tables' FULL joins are; 48 of 48 shapes at 20 to 3,000
    rows, with and without NULL keys (6 before); so is one in four to
    eight tables, whose search carries a FULL join's `SpecialJoinInfo`
    and never commutes it (`join_is_legal`); 36 of 36 shapes of four and
    five tables (4 before). A WHERE that makes one side of a FULL join
    non-null is pushed to that side's scan, which `reduce_outer_joins`
    has made preserved; a FULL join whose ON holds more than its equality
    is a Hash Full Join only, as `select_mergejoin_clauses` allows no
    merge join a join filter (20 of 20 two-table variants: WHERE, LIMIT,
    ORDER BY, USING, ON filter). A FULL join over an analysed table is
    declined with the other joins over measured columns (below). A class
    beside outer joins is searched too (2026-10-25): only inner joins'
    equalities make the class (an outer join's clause is delayed,
    `distribute_qual_to_rels`), each inner ON the class stands in for is
    checked where its tables meet, below any outer join that could
    NULL-extend them, and an outer join's key that is a class member reads
    a side merged on the class unsorted, a LEFT join merged on its
    preserved member coming out in the class's order; 18 of 18 shapes of
    four and five tables (none before), nested LEFT joins 20 of 20 (18).
    A join of two tables on two to four column equalities is priced and
    run too (2026-10-25), INNER (two or more classes spanning both sides)
    or LEFT: each clause's selectivity multiplied, each `=` costed, the
    smallest hash bucket of the clauses, both sides sorted on every key,
    and a hashed side in its table's order by the keys' combined hash
    (`ExecHashGetHashValue`); 54 of 54 shapes at 20 to 3,000 rows, with a
    primary key and with NULL keys (14 before). Not yet: such a join in
    three or more tables, or FULL; an expression in a class; a LEFT join's class through the general path;
    a class of text or other non-integer keys (a WHERE equality over two tables is a join clause since 2026-10-26,
    the join graph a cycle where it closes one, two relations joined on
    every clause between them, a class's clause leading, and an inner
    join's further key pairs edges too: 14 of 14 cyclic shapes of three
    and four tables, none before; a WHERE conjunct that is no equality is
    searched since
    2026-10-25: the top join's join filter, or the filter of a pair joined
    first, priced with `clause_selectivity`'s defaults -- `DEFAULT_INEQ_SEL`,
    `neqjoinsel`, IS DISTINCT FROM's, `var_eq_const`'s, an OR's -- and an
    operator a row; 117 of 117 shapes, 9 before); four or more tables
    with a WHERE over two of them; more than eight tables; an expression key with a function
    call or a cast that costs; a join of more than 200,000 rows a side,
    which streams in scan order. Joins on several equivalence classes are
    searched since 2026-10-27 (`a JOIN b ON a.b = b.a JOIN c ON a.c = c.a
    JOIN d ON a.b = d.a JOIN e ON a.c = e.a`): every class of three or
    more members is kept in `eq_classes` order, two relations join on each
    class with members on both sides, and each class has its own merge
    order. A merge clause's key finds its class as
    `get_eclass_for_sort_expr` does (a big class, an inner equality's
    two-member class, or the one-member class the first outer join's
    clause on that column made), so an outer join's merge reads a side
    already in that order unsorted, and an open outer-join clause keeps
    that order useful (`pathkeys_useful_for_merging`). Two classes that
    both join one pair of relations are still declined.
  - A LIMIT over three to eight tables (and two whose WHERE holds a join
    filter) is planned for its first rows (2026-10-26): every relation
    keeps its whole pathlist with startup costs counting, base tables'
    paths include whole-index scans in a key's order and index and bitmap
    scans parameterized by a clause's other table (Memoize, inner-unique
    nested loops), and the plan is the cheapest under a Limit, or with an
    ORDER BY of one integer column the cheapest of the presorted paths and
    a bounded Sort. Join relations parameterized by an outer table
    (`param_source_rels`, an outer join's) are built and run per outer
    row; index sizes come from the B-tree model; a hash table that
    outgrows its buckets is rebuilt in chunk order
    (`ExecHashIncreaseNumBuckets`); the search keeps whole pathlists with
    no LIMIT too, falling back to the old search where it declines. 843 of
    843 LIMIT shapes of three to five tables at 20 to 3,000 rows (514, then
    812 before). Since 2026-10-27 an ORDER BY under a LIMIT is planned
    with outer joins in the search (a nullable key's order is its own, as
    `build_join_pathkeys` gives a right or full join none), and an
    ascending NULLS LAST ORDER BY under a LIMIT over an inner or LEFT join
    of two stored user tables leaves the narrow path for this search,
    which weighs presorted paths against a bounded Sort
    (`create_ordered_paths`). On the rebuilt matrix
    (`tools/probes/pg_join_order_matrix.py`, 1,665 shapes, private 15.19):
    1,140 of 1,140 LIMIT shapes of three to five tables (1,031 before), 285
    of 285 with no LIMIT (247), and 228 of 240 two-table ORDER BY + LIMIT
    shapes (168); the 12 left were LEFT joins of 3,000-row tables with an
    index on the nullable key, which PostgreSQL reads by an Index Only Scan
    under a Merge Right Join (closed 2026-11-02, below). Since 2026-11-01 a DESC NULLS FIRST ORDER BY
    is searched too, every merge on its class sorting both sides
    descending (`select_outer_pathkeys_for_merge`): on the matrix with
    every ORDER BY made DESC, 1,097 of 1,140 LIMIT shapes and 212 of 240
    two-table ones match (1,017 and 177 before). Since 2026-11-01 a DESC
    key on a LEFT join's nullable side is searched too: the merge with that
    side outer sorts both sides descending, and a side presorted ascending
    is sorted for it (1,130 of 1,140 and 212 of 240). Since 2026-11-01 an
    index scan in a DESC ORDER BY's class gives two paths, as
    `build_index_paths` does: the forward scan, ascending and of use for
    merging, and a backward one in the query's order; a merge reading a
    side presorted takes that side's direction (1,140 of 1,140 and 226 of
    240). Since 2026-11-02 a DESC ORDER BY of a key an outer join
    NULL-extends, or one no clause reads, keeps only the backward index
    scan: the forward scan's ascending pathkey is the wrong direction for
    merging under that ORDER BY (`right_merge_direction`) and of no use
    for ordering, so `truncate_useless_pathkeys` leaves it none; that
    key's class (`ORDER_CLASS`) is the one its merge clause finds, so a
    merge reads the backward scan presorted. And a SELECT of an ORDER BY
    of one column under a LIMIT over two tables the search plans is no
    longer streamed (`try_stream_join_select`): the streamed merge join
    was another plan's and left ties in another order, which had hidden the
    search's answer for the shapes with an index on the nullable key.
    On the matrix (`tools/probes/pg_join_order_matrix.py`, private 15.19):
    1,140 of 1,140 LIMIT shapes, 285 of 285 with no LIMIT and 240 of 240
    two-table ones, ascending and with every ORDER BY made DESC (228 and
    226 before). Since 2026-11-04 an ascending ORDER BY with its NULLs
    first is searched too: an index scan's forward order (NULLS LAST) is
    of use for merging only, and a merge on the ORDER BY's class sorts
    NULLS FIRST. Since 2026-11-05 a DESC NULLS LAST is searched the same
    way, its merge sorting both sides descending with NULLs last: on the
    matrix with every ORDER BY made DESC NULLS LAST (`--desc-nulls-last`),
    1,140 of 1,140 LIMIT shapes, 285 of 285 with no LIMIT and 238 of 240
    two-table ones. Since 2026-11-06 a LEFT join with an index on the
    nullable key merges on that index's backward scan, whose DESC NULLS
    FIRST is of use for merging (`right_merge_direction` weighs the
    direction only) but not for the ORDER BY (`BACK_KEYS`): 240 of 240.
    Since 2026-11-13 an ORDER BY of several plain columns under a LIMIT is
    searched too, its first column's class order the presorted key: each
    path in that order goes under an Incremental Sort beside the
    cheapest-total path's bounded Sort (`create_ordered_paths`), priced by
    `cost_incremental_sort` over the groups of the class's first member,
    and run as `nodeIncrementalSort.c` runs (`tuplesort::incremental_sort`:
    batches of 32 sorted by every key, a group past 64 rows moved to a sort
    by the later keys, each bounded by what the LIMIT still needs); a later
    key in the first key's class is a redundant pathkey. On the matrix with
    a second key (`--then m0.c`, `--then "m1.c desc"`, `--then m0.a`):
    810 of 810 shapes each (692, 676 and 778 before); with two more
    (`--then "m0.c, m1.b desc"`), 809 of 810 (711); the one left, not
    diagnosed, is two rows tying on all three keys in another order
    (`multi5/20/idx1/two_hubs2/lastleft/ordlastlim5`). Since 2026-11-17 a
    descending first key (its NULLs first) in an inner join's class is
    searched with keys after it too: the merges on its class sort
    ascending (`select_outer_pathkeys_for_merge` adopts the query's
    pathkeys only when every key is a merge clause's class), so only an
    index's backward scan, or a nested loop over one, is in its order
    (`Search::merge_asc`); `--desc --then m0.c` 1,665 of 1,665 (789 of 810
    before), `--desc --then "m1.c desc, m0.b"` 18 differences (33), the
    18 not diagnosed. Since 2026-11-17 an ASC NULLS FIRST first key with
    keys after it is searched too, under `Search::merge_asc`: no merge and
    no index scan is in its order, so the plan is the cheapest under a
    bounded Sort (`--nulls-first --then m1.c`, `--then m0.c`, `--then
    "m1.c desc, m0.b"`: 810 of 810 each, 10 differences before). Since
    2026-11-17 a DESC NULLS LAST first key in an inner join's class with a
    key after it is searched too, under `Search::merge_asc`: the index's
    forward scan is the wrong direction for merging and its backward scan
    (`back_keys`) of use for merging only, and a merge on it takes the
    scan's DESC NULLS FIRST (`generate_mergejoin_paths` follows the
    outer's pathkeys) -- `joincost` matched it against the class's
    `asc_keys` id and never weighed it (`--desc-nulls-last --then "m0.c
    desc"` 781 of 810, 776 before, none worse; `--then m1.c` 791 of 810).
    `--desc --then m0.c` measured 797 of 810 on 2026-11-17 with and
    without that change (13 differences, 10 two-table LEFT joins), not
    the 0 recorded above: not diagnosed. Since 2026-11-18 a descending
    first key a LEFT join NULL-extends or no clause reads (`ORDER_CLASS`),
    with a key after it, is searched too, under `Search::merge_asc`; no
    shape worse, and `--desc-nulls-last --then "m0.c desc"` 787 of 810
    (781 before), `--desc-nulls-last --then m1.c` 801 (791), `--desc
    --then m0.c` 801 (797), `--desc --then "m1.c desc, m0.b"` 12
    differences (18). Since 2026-11-18 an outer join's clause no longer
    puts the nullable side's index scan in the preserved key's order (its
    two one-member classes shared one id), so a DESC NULLS LAST ORDER BY of
    the preserved key keeps the forward scan and the Merge Right Join:
    `--desc-nulls-last --then m1.c` 803 of 810, `--then "m0.c desc"` 789,
    every two-table shape matching. Since 2026-11-18, under
    `Search::merge_asc`, a DESC (NULLS FIRST) first key's backward index
    scan, in the query's order, is weighed as a merge's outer (the merge
    runs descending and leaves the query's order, `match_unsorted_outer`),
    and a forward scan an outer join leaves out of the ORDER BY's order is
    in the merge's ascending one (a Merge Right Join reads it presorted):
    `--desc --then m0.c` 809 of 810 (801), `--desc --then "m1.c desc,
    m0.b"` 2 differences (12), every two-table shape matching, no other
    variant worse. Since 2026-11-25 a join's ascending order of the
    ORDER BY's class under a descending first key is of no use above it:
    the wrong direction for merging (`right_merge_direction`) and not the
    ORDER BY's, so `build_join_pathkeys` truncates it and a merge above
    sorts that side again (the search had read it presorted, a plan
    PostgreSQL never builds). On a private 15.20: `--desc` and
    `--desc-nulls-last` 1,665 of 1,665 each, `--desc --then m0.c` and
    `--then "m1.c desc, m0.b"` 810 of 810 (1 and 2 differences before),
    `--desc-nulls-last --then m1.c` 810 of 810 (7), `--then "m0.c desc"`
    793 (21), no shape worse. Since 2026-11-26 the same holds for a
    descending key AFTER the first (`right_merge_direction` reads every
    query pathkey): the search's later keys carry their direction
    (`Search::later_desc`), a join's ascending order of such a key's class
    is truncated, and an index scan in it is the backward one, of use for
    merging (`build_index_paths`). On a private 15.20: `--desc-nulls-last
    --then "m0.c desc"` 810 of 810 (793), `--then "m0.c, m1.b desc"` 810
    (809), `--desc --then "m0.c desc"` 810 (793), `--then "m0.c desc"`
    810 (794), and 810 of 810 each for `--desc --then m0.c`, `--desc
    --then "m1.c desc, m0.b"`, `--then "m1.c desc"`,
    `--desc-nulls-last --then m1.c` and
    `--nulls-first --then "m1.c desc, m0.b"`. Since 2026-11-30 a later
    key no join clause reads that the WHERE equates to an integer
    constant is a redundant pathkey (`ec_has_const`) and counts for none.
    The planner says which keys are (`JoinRows::where_const_keys`), by the
    operator as parsed: `IN (2)` and `NOT (b <> 2)` are the equality, `IS
    NOT DISTINCT FROM 2`, `= ANY ('{2}')` and `= 2.0` are not, and the
    scan's filter tells none of those apart. On a private 15.20, with the
    matrix's new `--where` (`--where "m1.b = 2" --then m1.b`): every
    shape whose WHERE column no clause reads and whose first key is
    another matches, 516 of 516 in each of five variants and 660 of 660
    with `m1.c` (316 shapes gained over the six, none worse). What
    differs there (22 to 89 of 810 a variant, and 126 of 1,665 with no
    `--then`) has one of two causes. A WHERE constant on a column a
    clause reads puts the constant in that clause's class, so each member
    is restricted in its scan and no clause joins them: the search
    declines (`four_table_chain`), with or without an ORDER BY (since
    2026-11-30, RP-1227's streamed join, such a join with NO ORDER BY
    leaves PostgreSQL's rows in its order: 32 shapes at 20 and 40 rows,
    interleaved duplicates in any of the four tables included, on a
    private 15.20; its EXPLAIN is still not PostgreSQL's plan). And an
    ORDER BY whose first key the WHERE fixes is sorted by the key after
    it, or by nothing, where the search takes it for a real key.
    Declined still, and wrong where ties decide: those two; a later key
    fixed in another way (an outer join's ON over its nullable side,
    whose class is `ec_below_outer_join` and so keeps its pathkey; one
    comparing a cast or not an integer; an OR of one equality twice,
    which PostgreSQL folds to it); a table with an index of several
    columns, whose scan is in the order of more than one key; and a
    two-table join with a subquery side.
  - Sorts that spill to disk runs are not PostgreSQL's merge.
  Backlog-ID: RP-028
  Verify: tests/backlog/test_rust_postgres_gaps.py::test_a_four_table_chain_order_by_two_keys_over_a_two_column_index, tests/backlog/test_rust_postgres_gaps.py::test_a_two_table_join_order_by_a_first_key_the_where_fixes

- [ ] **OPEN — RUST pgserver on LINUX: psycopg's timing tests fail in CI
      and pass on macOS (first measured 2026-10-12).** No Linux lane ran
      psycopg's suite against the Rust PostgreSQL server until
      `.github/workflows/psycopg-tls.yml`. Its first two runs, on
      `ubuntu-latest`, 5,788 tests each (80 skipped, 34 xfailed, 3
      xpassed, 1 deselected); the same tree on macOS has no failure:

      | run | in the clear | over TLS |
      | --- | --- | --- |
      | 1 | 6 fail, 1,689 s | cut off at 98% by the runner's 1,800 s backstop |
      | 2 | 31 fail, 2,492 s | 14 fail, 2,067 s |

      - **The NOTIFY timing tests fail in every run, in either
        transport**: `test_notify.py::test_notify` and
        `::test_notify_timeout`, their `test_notify_async.py` twins, and
        in run 2 the four `test_notify_query_notify` cases. Each sends a
        NOTIFY 0.25 s after it starts, from a second connection it opens
        then, and asserts when it arrives: 0.306 to 0.328 s measured,
        where 0.25 +/- 0.025 or 0.05 is allowed. So 55 to 80 ms late.
        Not diagnosed. The server wakes an idle listener by a
        `tokio::sync::Notify` and sets `TCP_NODELAY`, so nothing polls;
        what is left is the time a debug build takes to accept the second
        connection and run the NOTIFY on a shared runner. Measure that on
        a quiet Linux box, and with a release build, before calling it
        the runner.
      - `test_concurrency.py::test_notifies` is the same measurement and
        fails in some runs and not others.
      - **`test_cursor_async.py::test_leak` failed 22 of its 72 cases in
        run 2 in the clear, and none in run 1 or over TLS.** It counts
        Python objects in the client; it also failed twice on macOS on a
        loaded machine and passed three times alone.
      - `test_concurrency_async.py::test_type_error_shadow` hit the 20 s
        per-test timeout in all three completed runs.

      - Later runs each failed something else once: 3 and 5, then 10 and
        10 (PR #1905), where
        `test_concurrency_async.py::test_eintr[ITIMER_REAL-SIGALRM]` failed
        over TLS only. Its client script was killed by its own interval
        timer, which fires every 0.25 s and can land while the interpreter
        is shutting down; nothing the server answered.

      - **Measured 2026-10-19: both steady failures track the SIZE OF THE
        CATALOG, which the gauge grows as it runs.** The 2026-10-18
        scheduled run still failed the same eight (NOTIFY 0.36 to 0.38 s,
        so ~120 ms late, steady, not noise; `test_notify_query_notify`'s
        third notification missing, which is two connects in series
        running past the listener's window; `test_type_error_shadow` at
        20 s). On the development Mac, debug build: a new connection's
        first statement took 1.4 ms on an empty catalog and **620 ms with
        250 tables** (plus 63 each of types, functions and views), and an
        INSERT ran at 250 rows/s against 3,500 -- `test_type_error_shadow`'s
        script took 159 s against PostgreSQL's 8. Causes, each fixed:
        every reader of the table catalog decoding the whole of it on a
        new thread (`all_table_defs` now reads `committed_table_defs`'s
        shared copy outside a transaction block); `relation_oid` scanning
        the catalog per relation, a view's miss falling through to every
        view (quadratic); the function catalog re-normalised and copied
        per statement (`type_catalog_docs`, `may_call_user_function`);
        `views()` sorting a copy of every definition per statement for the
        privilege check; `any_temp_function`, `session_has_temp` and the
        user type / composite lookups scanning per call. After: first
        statement 45 ms at 250 objects and 90 ms at 500 (linear: the
        per-connection install of the planner's catalog tables, debug
        build), INSERT 3,131 rows/s at 500 objects against 3,331 empty,
        the shadow script 18 s against 16 s empty. **On Linux (run
        39321598460, PR #2030's tree) every NOTIFY test passed in the
        clear and over TLS**, where the 2026-10-18 run of main failed
        seven; only `test_type_error_shadow` still hit 20 s.
      - **Measured 2026-10-24: inserts slowed about 30% since
        2026-10-22**, and the test failed in both transports again on PR
        #2142's run. Three connections inserting 10,000 UUID-keyed rows
        each, debug builds on the development Mac: 1.70 s at `5a5634cd`
        (2026-10-22), 2.20 s at `d0b2135b` (batch 54), 2.27 s with the
        cumulative statistics (batch 55, about 3% of it). Not yet bisected
        within batches 26 to 54; a profile shows the server mostly waiting
        rather than computing.
      - **`test_type_error_shadow` is throughput**: 150,000 prepared
        UUID-keyed INSERTs from three connections (8 s on PostgreSQL here).
        Profiled 2026-10-19, debug build: every Describe and Execute
        parsed the statement again to ask whether it was a FETCH (a
        quarter of the time; now only once the catalog has moved), the
        plan cache refused a `uuid` parameter so every row was planned
        again (a third; `plan_cache` now templates one, since Bind has
        made it canonical), and the type lookups canonicalised the same
        names per value. The script went from 18.7 s to 11.6 s (PR
        #2032), and to about 9.5 s once each statement's subquery check
        and a uuid parameter's decode stopped repeating work (2026-10-20).
        **Measured on Linux after #2032 (run 39337247272): still over 20 s
        in both transports** -- that runner takes about 1.6 times as long
        as the development Mac over the whole gauge. **What bounds it now
        is storage's per-collection write lock** (`Storage::insert_chunk`'s
        `coll_lock`): every insert into one table holds it across its
        statement transaction, which re-reads the collection's index
        descriptors, options, timeseries flag and UUID from WiredTiger and
        writes the oplog entry, so the three connections insert one at a
        time (the lock's wait rose from 7% to 12% of a statement as the
        server's own work shrank), where PostgreSQL inserts them in
        parallel. **Decided (Joe, 2026-10-20): shorten that critical
        section by caching the collection's metadata in storage**, not by
        building the CI lane in release. Done the same day: a write reads
        its collection's registry row and index descriptors once per
        catalog generation (`index_descs_cached`, `coll_options_cached`,
        and `list_indexes`, which the PostgreSQL server asks on every row
        for expression indexes), under the rule the planner's cache already
        relies on -- a transaction uses an entry only while the generation
        its snapshot was taken under is still the settled one, and any
        catalog write in flight, its own included, settles nothing. The
        shadow script went from 9.8 s to 8.4 s (PostgreSQL 15.19: 8.0 s).
        Linux after that (PR #2040's psycopg-tls run): still over 20 s, in
        the clear and over TLS (the lane stays green: it fails only on a
        TLS-only failure). **Decided (Joe, 2026-10-20): keep optimising**,
        rather than build the lane in release or stop. Measured then: the
        collection lock was held about 88% of the run, so only work under
        it counts. Started, NOT landed: branch `rust-pg-batch24` (commit
        ac15e512, marked WIP) prepares each document's decode, minted
        `_id`, `_id` key and oplog `o2` before the lock and skips the
        per-entry `local` check an insert's namespace answers -- 8.2 s to
        7.6 s on the script; its storage gate was interrupted and nothing
        else has been run on it.

      - **Measured 2026-10-27, the top-ten batch: PostgreSQL itself does
        not fit `test_type_error_shadow`'s 20 s on that runner.** The
        script, timed on `ubuntu-latest` (4 vCPU, 16 GB; a throwaway
        workflow run, 40456257780) in the gauge's own environment (psycopg
        3.3.4, binary implementation): the runner's PostgreSQL 16.15
        (`synchronous_commit` on, `fdatasync`) 23.4, 24.6 and 24.0 s; this
        server's debug build 55.5, 51.5 and 54.7 s, about 2.8 cores of
        server CPU throughout. The batch cut the debug server's work on
        the script by 28% in instructions retired and 31% in CPU
        (`changelog.d/rust-pg-rp014-insert-cpu.md`: a shared cached
        `TableDef`, an insert's decode and `_id` work before the
        collection lock, an insert's heap reads only where PostgreSQL's
        B-tree insert reads, Bind's parameters reused at Execute, storage
        given the decoded rows, one B-tree descent fewer per unique
        insert), and the test still hit 20 s in both transports (run
        40446794397) -- as it must, when PostgreSQL takes 24 s there. So
        no server change can make this test pass on that runner; what is
        left is this server's 2.2x over PostgreSQL there (debug build
        against PostgreSQL's optimised one). **Decision for Joe**: deselect
        it on Linux by name with that reason, as Windows already does
        (PostgreSQL 30 s there), or keep it as a standing failure the
        lane does not gate on. **Joe (2026-10-27): keep optimising.**
      - **Second pass, 2026-10-27 (`changelog.d/rust-pg-rp014-insert-cpu-2.md`):**
        a further 18.6% of instructions retired (225.4G to 183.4G) and
        17.3% of CPU (28.8 s to 23.8 s) on the development Mac's debug
        build; the script there went from 9.8 s to 8.1 s, against
        PostgreSQL 15.19's 7.6 s on a private cluster (16.7 s at the start
        of the batch). **On `ubuntu-latest` it barely moved**: 49.9, 49.7
        and 53.9 s against the runner's PostgreSQL's 23.4 to 24.1 s (run
        40476352850). There the server's three connection threads are
        flat out, 128 to 170 s of CPU a run (about 0.9 ms an insert,
        against about 0.16 ms on the Mac); with commits not synced
        (`SECANTUS_TEST_FAST_STORAGE=1`, a diagnostic only) the CPU is the
        same, so it is not `fdatasync`. A `perf` profile there (AMD EPYC
        7763, 2 cores / 4 threads, shared with the client) is flat: 96% in
        the server's own code, no symbol above 0.6%, the allocator about
        5%, `format!` about 0.7%; the VM exposes no instruction counter.
        So that runner pays several times this Mac's cost per instruction
        of debug code, and only less work an insert will close it. What
        is left is spread thin (the second pass's spans, per connection
        of 50,000 statements: storage's insert about 1.95 s, the row's
        page models about 1.9 s, Bind 0.7 s, privileges + locks + plan
        0.7 s, the statement wrapper 0.57 s); batching a pipeline's
        Executes would change per-statement semantics (`cmin`,
        `statement_timestamp`, where an error lands).

      What the lane gates, given that: a run that stopped short, and a
      test that fails over TLS, passes in the clear, **and fails over TLS
      again when run again by itself**. `::test_notify*`,
      `::test_notifies` and `::test_leak` are left out of that by name
      (`SHARED_RUNNER_NOISE` in `psycopg_validation/check_run.py`, applied
      only with `--shared-runner`), because they fail in most runs in
      either transport. **So a change that delays NOTIFY over TLS only
      would not fail that lane**, and neither would a TLS fault that shows
      once in two tries; `./inv validate-psycopg-rust --tls` on a
      developer's machine holds every test to one run. (The plain number
      is gated since 2026-12-02: below.)

      - **Measured 2026-12-02 on a quiet Linux machine** (Ubuntu 24.04 on
        WSL2, 16 cores, load 0.7 to 1.5 throughout; a release build of
        `8db35e7a8`; `./inv validate-psycopg-rust --tls`): 5,788 started
        and 5,788 reported in each transport, 5,657 passed both ways.
        **Every NOTIFY test passed, in both transports**: `test_notify`
        0.509 / 0.511 s, `test_notify_timeout` 0.506 / 0.505 s, the async
        twins 0.502 to 0.513 s, all eight `test_notify_query_notify` cases,
        `test_notifies` 0.514 / 0.516 s. `test_leak` 72 of 72 in both
        files. **`test_type_error_shadow` passed in 13.2 s** (plain and
        TLS) against its 20 s. So the plan's step 3: on Linux itself the
        server is on time; what fails on `ubuntu-latest` is that runner
        and the lane's debug build, and `SHARED_RUNNER_NOISE` keeps its
        carve-out with this measurement in its reason. The latest CI run
        before it (2026-12-01, run 46555081992) failed only
        `test_type_error_shadow`, at the 20 s timeout, in both transports.
        The 13 other failures here were the gauge's own proxy, not the
        server: `pproxy` installs uvloop when it can import it, and
        uvloop 0.22 under Python 3.12 has no loop for its
        `get_event_loop()`, so it exits before listening (every
        `test_cancel_safe_*`, `test_remote_closed` and
        `test_wait_remote_closed` case). The `admin` extra brings uvloop
        (`uvicorn[standard]`); CI syncs `--extra dev` only and passes them.
        Run the gauge from a venv without `admin`, or expect those 13.
        **Decided (Joe, 2026-12-02): gate the plain number, with
        `test_type_error_shadow` left out by name.** The lane now runs
        `check_run --gate-plain`: a test that fails in the clear is run
        again in the clear, and one that fails twice fails the job, apart
        from `SHARED_RUNNER_NOISE` and `SHARED_RUNNER_SLOW` (that test,
        whose written reason is PostgreSQL's own 23 to 25 s there). What
        stays open here is that test's throughput on the runner: the
        server's 2.2x over PostgreSQL's time with a debug build.
      Backlog-ID: RP-014
      Verify: none -- CI-runner timing flakes in psycopg's own suite on Linux

- [ ] **OPEN — RUST pgserver on WINDOWS: a COPY between two connections
      once failed 40001 (2026-10-25).** In the Windows psycopg gauge of
      PR #2175 (run 40217508289, attempt 1), all three variants of
      `tests/test_copy_async.py::test_copy_table_across` failed at once
      with `SerializationFailure: could not serialize access due to
      concurrent update`. The test creates a table with a serial primary
      key and 20 random columns in each of two open transactions, then
      copies one into the other. PostgreSQL never fails it, since the two
      transactions write nothing in common. Every WiredTiger write conflict
      reaches the client as this 40001 (`storage_err`), including a
      transaction WiredTiger rolls back to relieve its cache. Batch 79's
      run passed the test, and so did attempt 2 of the same commit (4846
      passed). It did not reproduce locally on macOS: the test alone 90
      times, under 60 seeds, with autovacuum waking every second, the whole
      file under eight random orders, and a 4-thread stress of the same
      pattern. One way this server raised that 40001 where PostgreSQL does
      not was found and fixed in batch 82. A CREATE TABLE of a name another
      open transaction was creating failed at once. PostgreSQL waits for the
      other, then raises 23505 on `pg_type_typname_nsp_index` or goes on
      (`tests/backlog/test_rp_batch82.py`). The test's two connections
      create different names, though, so that does not explain this run.
      The next step is the server's log from a failing Windows run: since
      batch 81 the gauge keeps it
      (`.validation/psycopg-raw-rust.server.log`, in the job's artifact).
      It has not recurred since: the weekly Windows gauge passed on
      2026-11-29 and 2026-12-13, and its two red runs between failed
      building the wheel, before psycopg ran. Nor did it reproduce on
      Windows 11 (2026-12-18): psycopg's `test_copy.py` and
      `test_copy_async.py`, 224 tests a round, 25 rounds under 25
      random orders against one debug `secantusd-pg` (5,600 tests, none
      failed, no panic), and 500 rounds of the test's shape (two open
      transactions, 20 random columns, COPY across) on a fresh store.
      Backlog-ID: RP-268
      Verify: none -- not reproduced outside one Windows CI run; no test fails on demand

## Found running the PostgreSQL server on Windows (2026-12-18, batch 3)

- [ ] **A new session's first statement, and every session's first
      statement after any DDL, costs time in proportion to the tables and
      defaults in the database.** Measured 2026-12-18 (debug `secantusd-pg`,
      Windows 11), timing an INSERT into an unrelated one-row-key table:
      - a new session's first such INSERT: 4.8 ms with no other relations,
        32 ms with 600 `serial` tables; its second INSERT is 2.7 ms either
        way. With 400 plain `(a int)` tables it is 5.4 ms, and with 400
        composite types 4.1 ms;
      - in a long-lived session, the first statement after a DDL by anyone:
        4.9 ms with none, 41 ms with 600 `serial` tables, then 2 ms again;
      - a server running create/insert/drop cycles slowed from 7.7 s to
        12-18 s per 100 cycles, and psycopg's copy tests, looped on one
        server, from 102 s a round to 138 s. A fresh server on the same
        store is fast, because the cost is per session and per catalog
        version, not per store.
      The cause is `publish_user_types` (`secantus-pg/src/lib.rs`), which on
      each thread (one per connection), and again whenever
      `CATALOG_VERSION` moves (any DDL, any transaction-control
      statement), rebuilds every planner table from the whole catalog.
      Timed per statement (a scratch build timing each top-level statement
      of the publication, 15 fresh sessions, medians): at 400 `serial`
      tables the publication took 18.6 ms, 12.8 of them in the user
      relations block (`defer_user_relations` and the relation sources
      read before it) and 5.0 in `index_defs`. Two shares are gone
      (2026-12-18): every view's `pg_get_viewdef` text, printed three ways
      for each publication (162 of 178 ms at 400 views), is printed when
      `pg_get_viewdef` asks (210 ms to 21.5 ms for that session's first
      INSERT); and `pg_get_indexdef`'s table is derived when a statement
      first looks one up, through a weak reference to the connection's
      handler (a fresh session's first INSERT at 400 `serial` tables,
      46.5 ms to 32.0); and listing the sequences as relations read each
      one's catalog row again and its state relation twice, where their
      catalog rows alone name them (the same INSERT, 18.0 ms to 6.6, with
      3.6 for one table; a long-lived session's first INSERT after another
      session's DDL, 21.1 ms to 10.3, with 4.4 for one table); and the
      index relations, listed for every publication so that a relation
      name could be looked up among them, are listed at the first lookup
      that reaches them, which one naming a table never does (the same
      fresh-session INSERT at 400 `serial` tables, 6.5 ms to 5.1, with
      3.6 for one table; after another session's DDL, 10.5 to 9.8). What
      remains (2026-12-18, the same measures): a fresh session's first
      INSERT at 400 `serial` tables is 5.1 ms against 3.6 for one table,
      and a long-lived session's first INSERT after another session's DDL
      9.8 against 4.1; the rest of the user relations block, and the thread-local memos
      (`try_index_relations`, `views_shared`) that a new session starts
      empty, are what grow with them. PostgreSQL's catalog caches (`catcache`,
      `relcache`) are keyed and filled one entry at a time on first use,
      and a DDL invalidates only the entries it changed (`sinval`), so a
      statement's cost does not grow with the catalog. The faithful fix is
      that model: keyed, lazily filled entries behind targeted
      invalidation, in place of the per-version publication, next for the
      relations. (An earlier guess here, WiredTiger delete tombstones, was
      measured and is not it: with no DDL the same INSERT stays at
      4.7 ms.)
      Verify: none -- a performance budget, not a wrong answer
      Backlog-ID: RP-2124

## Found by a CI run (2026-11-01)

- [ ] **OPEN — CI: three jobs ran out of disk; the one that left a log had
      been given a 72 GB runner, not the usual 145 GB one.** PR #2249,
      run 41312019513, job `pg-oracle (server)`: the slice suite (872
      passed) and the login comparisons passed; ~70 `backlog_fixed` tests
      passed, then one failed and every later test errored with `could not
      create numbered dir with prefix rust-pg` (ENOSPC), and the runner
      could not write its own log, so the test that wrote the data is not
      named. The same base commit (`b9a9a5b7`) had passed this job on `main`
      15 minutes earlier. A run of the job on the next commit showed 86 GB
      free on `/` at the start, so this was not a thin margin: tens of GB
      were written in seconds, which looks like a runaway write (a WT log or
      file growing without bound, or a test materialising something huge).
      `test.yml` now prints `df` around each pg-oracle suite and, on
      failure, the largest directories under the temp and work trees.
      **If it recurs, read those lines first**: they name the directory,
      and so the test, before any theory.
      Checked 2026-11-02 (fix-one): no ENOSPC in any pg-oracle run since,
      across 4 red runs (each red for another reason) and ~50 green ones.
      Run 41397005963 shows the step's normal footprint: 798 `backlog_fixed`
      tests left 21 GB under `/tmp/pytest-of-runner`, spread evenly over the
      four workers (~26 MB a test) -- accumulation, not the runaway seen
      here. The `du -d 3` stopped at `popen-gw<k>`, which names a worker,
      not a test; the step now also lists the per-test directories.
      Seen again on 2026-11-03 in a DIFFERENT job: `storage-engine
      (ubuntu-latest)` on PR #2301 (run 41710470392, attempt 1, job
      126176901872). The disk filled so completely that the Actions runner
      itself died ("No space left on device" writing its `_diag` worker
      log), so the job left no log at all; the rerun passed. That job has
      no on-failure disk report, and the PR changed only login probes, so
      the writer is not specific to the pg-oracle shard.
      Since 2026-11-03 both jobs run `scripts/ci_disk_watch.sh` all job
      long (proved on each runner first by `ci_disk_watch_selftest.sh`):
      under 10 GB free it reports the largest files, the processes holding
      them and each one's pytest test, kills those processes so the runner
      survives, and its last step fails the job and prints the report.
      **The next occurrence names the writer: read the "Disk watchdog
      report (RP-312)" step first.**
      **Diagnosis (2026-11-03): probably no runaway write at all.** A scan
      of every failed Tests job since 2026-10-20 found a third occurrence
      with its log intact: `rust-storage`, run 41630467524, where `df`
      shows `/dev/mapper/cow-root 72G`, 13 GB free before `cargo test` and
      157 MB after, rustc and ld dying of ENOSPC with an 11 GB target dir.
      Every green job measured (6 runs x 3 jobs) ran on `/dev/root 145G`.
      So `ubuntu-latest` sometimes hands out a 72 GB disk on which the same
      image leaves ~13 GB, and the heavy jobs use 21 GB (`rust-storage`),
      31 GB (`pg-oracle`) and 33 GB (`storage-engine`). The 2026-11-01 and
      2026-11-03 storage-engine occurrences left no `df` line, so that they
      were the same small runner is inferred, not measured. Since
      2026-11-03 every heavy Linux job runs `.github/actions/free-disk`
      (removes unused toolchains, prints the disk device and size, warns
      under 40 GB free). Close this when a job on a `cow-root` runner is
      seen passing, or the watchdog names a real writer.
      **Measured 2026-11-07: no writer, the retained runs.** The watchdog
      fired in `storage-engine (ubuntu-latest)` on PR #2408 (run
      42333063884, job 128283737530), on a `cow-root 72G` runner, during
      that job's FOURTH pytest invocation (`backlog.py verify --file
      backlog-rust-mongodb.md --regressions`): 9.9 GB free, no file over
      1 GB, and 38 GB under `/tmp/pytest-of-runner` -- `pytest-1`, the
      first step's 1,262-test run, alone 27 GB (~260 MB a server-starting
      test: its 128 MB WiredTiger log file). pytest keeps three earlier
      runs' directories, and the session-start reap in `tests/conftest.py`
      cannot run in that job's slim env (`python_tasks` imports `invoke`),
      so every step's stores stayed. Since then pyproject sets
      `tmp_path_retention_count = 1`: each run's exit deletes the runs
      before it. Close this when a `cow-root` `storage-engine` job passes
      with that in place.
      **Scanned 2026-12-02: no 72 GB runner in three and a half weeks.**
      Every `storage-engine (ubuntu-latest)` job of `test.yml` from
      2026-11-08 to run 46784476264, 276 of them, passed. 235 printed
      their disk: 207 on `/dev/root 145G`, 28 on `/dev/mapper/cow-root
      145G`, none on the 72 GB `cow-root`. So `cow-root` is not the small
      disk by itself; the size is. The letter of the close condition is
      met by those 28, and its point -- the job passing on the 72 GB disk
      -- is not, because that runner was never handed out; whether to
      close on that is Joe's call.
      Backlog-ID: RP-312
      Verify: none -- seen once in CI, not reproduced; a gap test needs the writer named first (the job now reports it)

## Found by a CI run (2026-11-09)


## Found while working RP-911 (2026-11-15)

## Found while fixing the RP-911 latency test's noise (2026-11-19)

- [ ] **A table a `CREATE TABLE` has just made is sometimes not there for
      the next statement on the same connection.** Found while gating
      RM-756 (2026-11-25, debug `secantusd-pg`, arm64 macOS): in
      `tests/backlog/test_rp_catalog_latency.py::test_the_first_catalog_query_after_ddl_costs_the_same_at_3200_tables_within_a_tenth`,
      on the server grown to 3,200 tables, the collation query straight
      after `CREATE TABLE rp_g32_l_3_1 (v text COLLATE "C")` failed 42P01,
      `relation "rp_g32_l_3_1" does not exist` (once in the gate's backlog
      step under load, once more in the next solo run, as `rp_g32_l_7_1`);
      the next eight solo runs, four on `rm-batch` without RM-756 and four
      with it, all reached their timing assertion. PostgreSQL makes a
      committed `CREATE TABLE` visible to its own session's next statement
      every time.
      **Not reproduced on Linux x86_64 (2026-12-02, Ubuntu 24.04 on WSL2,
      debug build of `8db35e7a8`):** a server grown to 3,200 tables, then
      2,000 `CREATE TABLE`s each followed at once by the test's collation
      query on the same connection: every one found its table. The test
      itself passed 3 of 3 alone. (A first probe that joined `pg_class`
      by name instead found RP-1768.)
      CI's own runner did not reproduce it either (run 46826059603 on
      `linux-pg-diag`, 2026-12-02): the 3,200-table first-query test 10 of
      10.
      Verify: none -- intermittent (2 of 11 runs), not reproducible on demand; the test named above is where it shows
      Backlog-ID: RP-1081

- [ ] **OPEN — the first catalog query after DDL still grows with the
      schema on CI's x86_64 runner, and RP-715's first-against-warm pair
      was never explained (2026-11-25, narrowed 2026-11-27).**
      `tests/backlog/test_rp_catalog_latency.py`'s 3,200-table pair
      (RP-1073) failed six CI runs at ratio medians of 1.14 to 1.22 over its
      1.10 (PRs #2998, #3085, #3087, #3089 among them), and RP-911's
      800-table pair once (1.14, PR #2992), while arm64 macOS measured 1.02.
      Measured on CI's own runner (AMD EPYC 9V74, 4 vCPU, debug build,
      branch `rp-1100-diag`, 2026-11-27): 1.13 to 1.16 with the test ALONE
      on an idle runner, and the same beside three CPU hogs, so it was real
      growth, not contention: 18.8 ms with no other table, 20.1 with 800,
      21.9 with 1,600, 24.2 with 3,200. `perf` over the timed queries only
      found the keyed `pg_attribute` read walking every definition to
      compare its name with the oid's few (`Vec<u8>` equality, 1,087 more
      samples of 300 queries), and the parse memo adding up every key's
      length on each new text (`sql_relations` -> `parse_tree`). With both
      fixed the pair measured 1.06 to 1.07 on CI (three runs, 2026-11-27).
      What still grows, from the same profile (inclusive samples gained at
      3,200 tables over 300 queries, about 2,500 of 37,000 left): the
      statement's own catalog scan, `CatalogRows::filtered` running
      `query::matches` over every row of a table it built (+292, under
      `virtual_rows`); `publish_user_types` (+501), in which
      `set_relation_keys` drops the previous version's sorted names and
      definitions (+183) and `object_comments_builder` collects every
      comment (+109). `TableIds`' `Arc::make_mut` copies all of `sorted`'s
      strings each version, because `RelationKeys` shares it, but sharing
      each name as an `Arc<str>` gained nothing (arm64 macOS, 2026-12-01,
      60 interleaved rounds at 3,200 tables: -0.02 ms, quartiles -0.17 to
      0.10), so it was not kept; measure the others before building one.
      PostgreSQL reads each through an index and invalidates only the
      entries a commit names. RP-715's first-against-warm failure (83 ms
      against 3 x 21 ms + 20 ms, PR #2992 at `47b7dbed4`) is a different
      comparison and was not looked at again.
      It failed again on CI on 2026-12-01 (PR #3398, ratio medians of 1.14
      and 1.16), and that was a regression, now fixed: `eba474be7`
      (RP-1370) listed the composites' attribute comments in
      `object_comments_builder`'s own reads, a walk over every table's row
      type for each catalog version. An A/B of CI's backlog-long shard,
      two attempts each, passed at its parent `d1bd1c093` both times and
      failed at `eba474be7` both times, on this test alone, at 1.19. The
      listing now runs in the deferred derivation. On arm64 macOS the pair
      went from 1.09 to 1.12 (three runs) to 1.04 to 1.06, and the first
      query at 3,200 tables took 0.89 ms less (60 interleaved rounds).
      About 0.4 to 0.7 ms of 13 ms still grows there; what CI's runner
      measures with the fix is not known yet.
      **Measured on Linux x86_64 (2026-12-02, Ubuntu 24.04 on WSL2, a
      quiet box, debug build of `8db35e7a8`):** the 3,200-table pair at
      ratio medians of 1.04, 1.04 and 1.03 (18.2 to 18.4 ms with no other
      table, 18.7 to 19.1 with 3,200), and the 800-table pair at 1.04,
      1.02 and 1.00, then 20 runs more at 1.01 to 1.03, all passing.
      About 0.5 to 0.9 ms of 18 ms still grows at 3,200 tables here too.
      (This was RP-1078: RP-911's 800-table pair failed twice on `main`
      on 2026-11-23, at 42.3 against 53.7 ms and 31.6 against 37.3 ms, on
      MongoDB-only merges. Those failures came before this item's
      2026-11-27 fixes, which measured real growth on CI's runner, so
      the old tree, `cce0bb9cd`, was not rebuilt to time again: the 20
      Linux runs above are the current tree's answer.)
      Seen again on 2026-12-02 (PR #3466 at `79640034`, run 46893338354,
      backlog-long): a ratio median of 1.14 (30.3 ms with no other table,
      33.1 ms with 3,200, rounds 0.87 to 1.44), a median excess of 1.04 ms
      against the 1 ms bound. Not that snapshot's commit (`796400343`,
      RP-440, which changes only EXPLAIN's costing); the snapshots before it
      (#3459 to #3465) passed. So CI's runner still sits at the bound after
      `eba474be7`'s fix: the growth listed above (`publish_user_types`,
      `CatalogRows::filtered`) is what is left to remove.
      Profiled on CI's own runner (2026-12-03, branches `rp-1100-diag2`
      and `rp-1100-diag3`, `.github/diag/rp1100_profile.py`: perf with
      frame pointers, sampling only the timed statement). With RP-1140's
      TOAST tables (every `text` table has one) the 3,200-table check
      failed at a ratio of 1.22 on snapshot #3495: the keyed
      `pg_attribute` read walked every definition for a TOAST relation.
      Skipped when the key is a table's own oid (on `pg-batch`), the
      timed query measured 18.99 ms against 19.51 ms. What the query still
      gains (+1,600 of 47,500 samples): `publish_user_types` (+820),
      `derive_index_relations` walking every definition (+520), and the
      catalog versions' copies of whole lists (`patch_table_defs`' `to_vec`
      of the raw bytes and definitions, `patched_type_catalog`'s clone).
      Verify: none -- measured only on CI's x86_64 runner (the diagnostic workflow on `rp-1100-diag`); RP-715's, RP-911's and RP-1073's tests are the check
      Backlog-ID: RP-1100

## Found by a CI run (2026-12-01)

- [ ] **An INSERT after a SIGKILL restart failed `WT_DUPLICATE_KEY`
      inside WiredTiger, once, on Linux CI (2026-12-01).**
      `tests/test_rust_crash_kill_loop.py::test_pg_kill_loop` (PR #3398 at
      `7df34719`, run 46706965226, seed 907841292): a writer's
      transaction of three single-row INSERTs into a table with only a
      PRIMARY KEY (`('txn', [849, 853, 857])`) failed with `could not
      insert: WiredTiger error -31801: WT_DUPLICATE_KEY`, 0.34 s before
      the next kill, so the server was up. Every id the test writes is
      fresh, so no user key repeats.
      What has been ruled out from the code:
        - the tuple-header table, whose cursor opens with WiredTiger's
          default `overwrite=true`;
        - the `_id` index, which maps a duplicate to `DuplicateId`.
      That leaves the collection's own table, opened `overwrite=false` by
      `Storage::insert`'s batch path: a RecordId the counter
      (`mint_record_id`, which starts at the largest committed key plus
      one) handed out was already there. PostgreSQL never fails an INSERT
      of a new key this way.
      Not reproduced on arm64 macOS: 15 runs, 144 kill cycles, the CI
      seed among them. Not reproduced on Linux either: a diagnostic
      branch ran the loop for 4 x 40 kills on CI's runner (run
      46714455589) with every insert error naming its table, RecordId,
      counter and largest committed key, and none failed. Next leads:
        - a first insert after the restart racing another session's open
          transaction that holds a higher RecordId than any committed one;
        - a record replayed from the oplog after `largest_record_id` read
          the table.
      **Not reproduced on Linux x86_64 either (2026-12-02, Ubuntu 24.04 on
      WSL2, `0fc38048a`):** 12 runs of 40 kills with a debug build (CI's
      seed first, then 11 random seeds) and 8 runs of 100 kills with the
      PGO release build, 1,280 kill cycles, none failed and no
      `WT_DUPLICATE_KEY`. Read against both leads, the counter itself
      holds: every write to a collection's table takes its RecordId from
      `mint_record_id` (the replay's inserts too), the first mint reads
      `largest_record_id` under the counter's own lock, and only a drop
      or a rename resets a counter. So the duplicate needs a key in the
      table that no mint handed out, or a counter reset while another
      transaction held a higher RecordId; the kill loop runs neither DDL.
      CI's own runner did not reproduce it either (run 46826059603 on
      `linux-pg-diag`, 2026-12-02): `test_pg_kill_loop` with CI's seed
      907841292 5 of 5 and with random seeds 40 of 40, 8 kills a run.
      Verify: none -- one failure on a Linux runner, not reproduced; `test_pg_kill_loop` is where it shows
      Backlog-ID: RP-1729

- [ ] **NOT REPRODUCED -- left open as a watch item. A GIN scan of a
      never-measured `inet[]` table locked all of it, once, on Linux CI
      (2026-12-01).** RP-1514's regression test
      `tests/backlog/test_rp_1514.py::test_a_gin_scan_of_a_measured_table_locks_its_pages[inet-analyze]`
      failed in `pg-oracle (backlog)` of snapshot PR #3380 (run
      46607825468, `4ad78d163`, a change to view columns and array common
      types that never reaches a scan's predicate locks): `40001 40001
      40001 ok ok ok` against PostgreSQL's `ok ok 40001 ok ok ok`. The
      three rounds BEFORE the test's own ANALYZE each conflicted, which is
      the shape of the scan falling back to a relation lock (RP-1514's
      original symptom); the rounds after it were right. `rp287_c` (built by
      `test_rp_btree_gin_types._conflicts`) leaves autovacuum on. On arm64
      macOS with a debug build of that commit it did not recur: the test
      function 3 times (26 of 26 each), the `inet` case 12 times with
      `autovacuum_naptime = 1` and a pause of 0 to 1.2 s before each round
      (autovacuum's VACUUM and ANALYZE seen landing before round 1, between
      rounds 1 and 2, and between 2 and 3; every result PostgreSQL's), the
      module under `-n 2` twice, and the module with
      `test_rp_btree_gin_types.py` serially. Not yet tried: an autovacuum
      worker still RUNNING while a round's scan is planned (a slow Linux
      runner stretches it), and the CI worker's test order on the shared
      module-scoped server. On another sighting, start there.
      **Not reproduced on Linux x86_64 either (2026-12-02):** the
      `inet-analyze` case 40 times beside RP-848's (see there), every
      result PostgreSQL's. Still not tried: an autovacuum worker running
      while a round's scan is planned.
      **Second sighting (2026-12-02):** snapshot PR #3434 (run 46808613488,
      job 143212971869, `fe2ede83`, RP-1454's unready indexes; its new
      `ready` filter cannot drop this index, since `index_ready` is false
      only for a failed CONCURRENTLY build). The test was
      `test_rp_btree_gin_types.py::test_a_scan_of_an_array_of_each_type_locks_its_gin_pages[bit]`
      (RP-287), and ALL six rounds were 40001 against `ok 40001 40001 40001
      ok ok`. That test runs no ANALYZE, and in the first sighting the
      rounds after the test's ANALYZE came right. ANALYZE and VACUUM bump
      the catalog version (`put_comment_doc`), so the shape fits a stale
      `am_shapes` memo (am_ssi.rs: stamped with the version loaded BEFORE
      the index list is read) lacking the new GIN index until the next
      bump. One way in is the window the DDL path documents, where the
      version moves when the DDL runs, before its commit (the second bump
      is under `marks.end()`). Probed with a debug build of tree
      `006b78ec` (it has the memo): two connections planning `@>` scans
      of the table through every drop / create / GIN build / 3,000-row
      insert, 25 rounds, every one `ok`. So a concurrent planner alone
      does not trigger it. Next: an autovacuum worker mid-run during the
      CREATE INDEX (it reaches `am_built`/`am_shapes` from its own
      handler), and whether CREATE INDEX in autocommit takes the
      post-commit bump.
      CI's own runner did not reproduce it either (run 46826059603 on
      `linux-pg-diag`, 2026-12-02): `[predicate-gin]`, `[inet-analyze]` and
      the `[bit]` GIN test 40 of 40 each.
      **Third sighting (2026-12-03):** snapshot PR #3513 (run 47189969928,
      `6e17ff2c`), `test_rp_btree_gin_types.py::test_a_gin_scan_of_a_measured_table_locks_its_pages[bytea_long-vacuum]`
      (RP-1514): all six rounds 40001, the three before the VACUUM
      included, so the shape was missing from the round right after the
      table's CREATE INDEX and insert; the `analyze` case beside it
      passed. Ruled out: a stale `try_index_relations` memo across the
      CREATE INDEX's commit, since `planner_generation()` is `None` while
      an index-catalog write is uncommitted, so nothing is memoised then.
      An instrumented build (run 47195740339 on the never-merged
      `rp-1652-diag`, 2026-12-03) logged every `am_shapes` derivation that
      found a GIN index stored but no GIN shape, while
      `test_rp_btree_gin_types.py` and `test_rp_1514.py` ran 12 times on
      each of two runners beside two CPU spinners (`-n 4`): no 40001 in 24
      passes, and every one of the 48 logged derivations was RP-287's
      unmodelled enum index (`rp287_e`), not this.
      A lead from RP-1991 (2026-12-04): VACUUM and ANALYZE took no table
      lock, and `_conflicts` leaves autovacuum on while its 3000-row insert
      passes both autovacuum thresholds, so an autovacuum ANALYZE of
      `rp287_c` could run beside a round, and a DROP beside an autovacuum
      answered 40001 (PR #3525). Since RP-1991 they hold SHARE UPDATE
      EXCLUSIVE; a further sighting after it lands rules this out.
      Verify: none -- two failures on Linux runners, not reproduced; RP-287's and RP-1514's regression tests stay in CI
      Backlog-ID: RP-1652

## Found by a CI run (2026-12-08)

- [ ] **On Windows, ordering under a libc collation is refused (0A000)
      where PostgreSQL orders by `_wcscoll_l`.** The build failure this
      item was filed for is fixed: a libc collation opens with
      `_create_locale(LC_ALL, ...)` as `pg_locale.c` does on WIN32 (a name
      the host lacks is still `22023 could not create locale`), and a store
      made on Windows imports none, as PostgreSQL 15 imports none there.
      What remains: a store made on Linux or macOS keeps its imported
      collations, the Windows CRT opens their UTF-8 names (`en_US.utf8`),
      and PostgreSQL then compares with `_wcscoll_l` --
      `CompareStringEx(name, SORT_STRINGSORT)` -- tie-broken by the bytes.
      No Windows sort key matches that comparator: `LCMapStringEx` under
      the same flags disagrees on 73 BMP characters (a trailing `-` / `'`
      ranks below a case difference in the comparison, above it in the key;
      control characters, other dashes, some Arabic, Tibetan and kana
      marks), and `_wcsxfrm_l` drops `SORT_STRINGSORT` altogether
      (measured 2026-12-11, Windows 11). This server orders text by byte
      keys (`__coll_key`), so the real mechanism is a comparator path for
      these collations, not a key.
      **Decided (Joe, 2026-12-11):** refuse by name now (no stand-in key),
      and build the comparator later. The gap test runs on Windows only;
      CI's verify on Linux reports it ELSEWHERE.
      Backlog-ID: RP-2116
      Verify: tests/backlog/test_rp_2116_windows_libc_collation.py::test_a_moved_libc_collation_orders_as_wcscoll_l_on_windows

## Found by a CI run (2026-12-03)

- [ ] **A REPEATABLE READ write that waited out a holder's rollback can
      fail with 40001 when anything else committed meanwhile.** PostgreSQL
      15's `heap_update` waits for the row's holder and, when it aborts,
      goes on (TM_Ok): no other transaction's commit matters. This server
      moves the whole transaction onto a new snapshot (`move_snapshot`)
      and lets it go on only when `Storage::no_commit_since` says no write
      transaction committed in the process since its snapshot -- a count
      that includes background bookkeeping (autovacuum's statistics, the
      xid and oid reservations, statistics saves). Seen once:
      `tests/test_rust_pgserver_slice.py::test_batch50_repeatable_read_waits_and_goes_on_when_the_holder_rolls_back`
      answered 40001 on PR #3548's CI run 47362594512 (2026-12-04). Next:
      log which commit moved `COMMITS_STARTED` inside the wait, then narrow
      the check to commits a snapshot move could make visible to the
      transaction (`no_commit_touching_since`, as the READ COMMITTED path
      already does for the oid counter). An instrumented build (run
      47368235460 on the never-merged `rp-2001-diag`) logged every refused
      move while the REPEATABLE READ wait tests ran 720 times beside CPU
      load: none failed, and the 90 refusals were all a commit on the
      test's own table, where refusing is right. The one failure came
      inside the whole slice suite, so the commit it met is one these tests
      alone never make.
      Verify: none -- one intermittent CI failure; the slice test is the regression test once fixed
      Backlog-ID: RP-2001

- [ ] **A `CREATE TABLE` waits on the disk before it returns, even inside a
      transaction block.** Under disk load on CI's runner (two `dd ...
      oflag=dsync` loops beside two CPU hogs, diagnostic run 47102775135 on
      the never-merged `rp-1765-diag-fix`) each `CREATE TABLE` in a block
      took 20 to 30 ms, against 7 ms on a quiet runner, with no other table
      as with 400, and a 5 s pause after creating the 400 changed nothing:
      the wait is the statement's own, not left-over work. PostgreSQL's
      `heap_create` creates the relation's file (`smgrcreate`) without an
      fsync, which waits for the next checkpoint (`register_dirty_segment`),
      so its `CREATE TABLE` does not wait on the disk. Not yet traced on this
      server: the suspect is WiredTiger's `__wt_block_manager_create`
      syncing each new file and its directory as it creates the table's and
      its `_id` index's files (a store-wide behaviour, so the Rust MongoDB
      server's `createCollection` would wait the same way). The disk waits
      made the catalog latency tests' timings scatter by milliseconds when
      they ran beside other workers, which is why that file now runs alone
      (PR #3499).
      Traced with `strace -k` on CI's runner (2026-12-04, the never-merged
      `rp-1876-diag`): eight `CREATE TABLE`s in one block made 161 syncs,
      about 20 each. Four of each were the oid counter's own commits, gone
      since the counter is PostgreSQL's in-memory `nextOid` with an 8192
      prefetch (113 syncs left). What remains is WiredTiger's, for each of
      the statement's two tables (the table and its `_id` index):
      `__wt_metadata_insert`'s internal commits (three per table, each
      syncing the log because the PG server opens with `transaction_sync`
      on), `__wt_meta_track_off`'s forced log sync after every schema
      operation (WT_TXN_LOG_CKPT_SYNC, whatever `transaction_sync` says, so
      `mongod`'s `createCollection` pays it too), and
      `__wt_block_manager_create`'s sync of each new file and its directory.
      The file and directory syncs must stay: without them a crash can
      leave metadata naming a file that is not there. Dropping the log
      syncs of a CREATE's metadata would be a `cmake/patch_wt_*.py` change
      to the schema durability both Rust servers share (the user's COMMIT
      would sync them, the log being written in order; a crash before it
      would leave an orphan file, never a missing one). Drop and rename
      must keep theirs. That is a decision for Joe.
      RP-1765's block comparison still fails in CI's backlog-long lane, where
      it runs after the 16-minute parallel suite, with each position the
      fastest of fifteen rounds: 6.5 against 7.5 ms (PR #3598, run
      47577628404). The same test alone on the same runner held twenty runs
      within 0.23 ms (run 47434334157). After the suite, a store of 400
      tables pays about 1 ms more per CREATE TABLE than an empty one,
      systematically, and the syncs above are the suspect.
      Verify: none -- timing under disk load on CI's runner only; the remaining syncs are WiredTiger's
      Backlog-ID: RP-1876

## Found by a CI run (2026-11-28)

- [ ] **A failed catalog read while publishing the planner's tables
      is never raised.** `publish_user_types` (secantus-pg lib.rs) reads
      the views, checked views, roles, functions, triggers, constraint
      defs, table defs, relation oids, domains, user aggregates, routines,
      enums, composites, ranges, base types and matviews, and on an error
      publishes that table EMPTY for the statement: a view over a domain
      would print without its relabel, a domain cast would not resolve.
      This item began as `pg_get_viewdef` missing a domain relabel on CI
      (#3109, #3141); that was an ordering bug, not a failed read, and is
      fixed (`tests/test_rust_pgserver_viewdef_domains.py::
      test_pg_get_viewdef_relabels_a_domain_another_connection_made`).
      Since then such a publication is marked incomplete and never
      recorded as current, so only the one statement sees the empty table,
      but nothing names the storage error. PostgreSQL raises a failed
      syscache read in the statement that needed it. Fix: each read
      publishes its error where its table would be, as the comments read
      (`object_comments_builder`, `set_object_comments(Err(..))`) does, and
      a lookup in that table raises it. A deterministic test needs a way to
      make one of those reads fail.
      Verify: none -- no read here can be made to fail from a client;
      the fix's own test pins the error path
      Backlog-ID: RP-1231

## Found by the CI timing review (2026-11-28)

Measured on `secantusd-pg` (debug, tree 02293a75) and a private
PostgreSQL 15.20 cluster, each table `(a int, b text)` filled from
`generate_series` and analysed; RSS sampled with `ps` on a fresh server
per query.

- [ ] **A three-table join with a clause on an expression keeps its
      written order, unpriced.** With 2,000 rows in `e` and `g2` and 10 in
      `zs`, `select count(*) from e join g2 on e.b = g2.b join zs on zs.b =
      g2.b || 'x'` is in PostgreSQL 15.20 a Hash Join of `zs` and `g2` on
      `(zs.b = (g2.b || 'x'::text))` first (100 rows estimated), hashed
      under the join to `e`: the join search weighs the clause, which
      reads `g2` alone. This server keeps the written order, joining `e`
      and `g2` (400,000 rows) first: 9.3 s in a debug build. And `... join
      zs on zs.a = (e.a + g2.a) % 1000`, a Hash Join on the expression
      over the lower join as PostgreSQL draws it and this server runs it
      (14.9 s in a debug build for the lower join's 400,000 rows), prints
      every cost as zero where PostgreSQL prints `Aggregate
      (cost=7339.23..7339.24 rows=1 width=8)`. `three_table_plan` declines
      a chain with an expression clause. Found 2026-12-18 while measuring
      RP-1227.
      Verify: tests/backlog/test_rp_expression_join_keys.py::test_a_clause_on_an_expression_of_one_relation_reorders_the_chain, tests/backlog/test_rp_expression_join_keys.py::test_a_hash_join_on_an_expression_over_a_join_is_priced
      Backlog-ID: RP-2129
- [ ] **A join of two tables with no equality runs its loop in the
      written order, not the plan's.** EXPLAIN draws the Nested Loop the
      cost model picks: `select f.c, e.b from f join e on e.a > f.a`
      (`e` 3,000 rows, `f` 60, analysed) is `e` outer over a Materialize
      of `f`, and `e join f on e.a > f.a and f.c % 2 = 0` the filtered `f`
      (one row estimated) outer, both as PostgreSQL 15.20 plans them. The
      rows still come out of the written order's loop (`f` outer in the
      first, `e` in the second), so their sequence differs, and under a
      Sort (`... order by f.a desc`) so do the tied rows.
      `general_join_method`, which puts a two-table join's inputs in the
      plan's order at execution, declines a join with no equality key, and
      `plain_leaf_table` a side filtered by an expression comparison, whose
      quals only EXPLAIN carries (`join_expr_quals`). Found while working
      RP-1227; the plan EXPLAIN draws is fixed, and pinned by
      `test_a_filtered_side_is_the_nested_loops_outer`.
      Verify: tests/backlog/test_rp_sort_ties.py::test_a_join_of_no_equality_runs_in_the_plans_order
      Backlog-ID: RP-2128

- [ ] **A user aggregate has no schema.** `create aggregate s.agg(int)
      (sfunc = int4pl, stype = int, initcond = '0')` stores the aggregate
      by its bare name (`plan_create_aggregate` drops the schema
      `split_qualified_type_name` reads), so `'s.agg'::regproc` is 42883,
      `pg_aggregate.aggfnoid::text` prints a number, and `drop schema s
      cascade` leaves the aggregate behind: making it again is 42723
      `function "agg" already exists`. PostgreSQL 15.20 finds it, prints
      `s.agg`, and drops it with its schema. The same cascade drops an
      aggregate's state or final function in that schema and leaves the
      aggregate naming a function that is gone (`aggtransfn::text` then the
      stored text); PostgreSQL drops the aggregate with it. A dependency
      message names an aggregate, and a function off the path, bare
      (`function addsq(integer,integer)`) where PostgreSQL qualifies it
      (`q2.addsq(integer,integer)`, `getObjectDescription`). And a bare
      `sfunc = f` is found in any schema, on the path or not: PostgreSQL's
      `LookupFuncName` searches the path (42883 otherwise) and records the
      function's oid, so a later `search_path` does not move it; the
      faithful fix keys the aggregate, and its state and final functions,
      by schema as `pg_proc` does. Found working RP-1513 (2026-12-04).
      Verify: tests/backlog/test_rp_aggregate_states.py::test_a_user_aggregate_lives_in_its_schema
      Backlog-ID: RP-2002

## Found by a CI run (2026-11-07)

- [ ] **OPEN — CI: `obj_description` of a commented index answered NULL
      twice; not reproduced.** Commit `f96fc90d`, job 128491514608
      (`pg-oracle (differential)`),
      `tests/test_rust_pg_corpora.py::test_corpus_answers_as_postgresql_does[sqlalchemy_catalog]`.
      The setup ran `COMMENT ON INDEX sa35_s.sa35_d_ix IS 'ix comment'`, and
      `SELECT obj_description('sa35_s.sa35_d_ix'::regclass, 'pg_class')`
      then answered NULL where PostgreSQL answers `ix comment`. About 2,000
      local runs, including runs under load and runs with forced
      interleavings, never reproduced it. Two things that could each
      produce exactly this symptom were found and fixed.
      First, every storage read on the comment path answered a failure
      with "no comment", and the publication was then recorded as current
      for that catalog version. Those reads were the index comments, the
      catalog, each table's index list, and `COMMENT ON INDEX`'s own lookup.
      Second, the corpus test ignored a failed setup statement.
      Since 2026-11-07 those reads raise `XX000` naming the storage error.
      The publication is not recorded, and a failed corpus setup statement
      fails its test with its error (regression test:
      `crates/secantus-pg/tests/embedded.rs::a_failed_comment_read_is_an_error_not_a_null`).
      **If it recurs, the job log names the cause.** Read the failing
      statement's error, or the setup statement the test now reports. A
      NULL with no error would mean the comment was never written, or was
      published to a planner thread that missed it, and the transient
      storage read is ruled out.
      Some reads under `object_comments` still answer a failure as "none":
      the constraint, text-search, conversion, opclass, subscription and
      transform comment helpers, and `shobj_description`'s
      `shared_comments`. They were not on this corpus's path, and their
      first failure should be made to surface the same way.
      **It recurred on 2026-11-09, as the NULL with no error.** RM snapshot
      #2584, run 42717349016, job 129502313793, 23:17 UTC: the same check
      answered NULL, 1 of 52 differ, 1 failed and 1,183 passed. Every setup
      statement succeeded, because the test now fails a setup error first,
      and no statement raised. The rerun of the same job on the same commit
      passed (job 129513427390). The snapshot changed no code on this path.
      That rules out the transient storage read. What remains: the comment
      was written under a key the later read does not find, or the planner
      thread that ran the check held a publication of `OBJECT_COMMENTS`
      from before the write. Locally, 600 more runs did not reproduce it
      (macOS arm64, a binary of tree `72006e6c`): 200 serial, and 400 as
      four concurrent loops at load 13-25. Both occurrences are Linux CI.
      A lead not yet checked: the autovacuum launcher builds a full
      `PgHandler` (`autovacuum::setting`, `worker`) every second for the
      server's whole life, a second session reading the catalog beside
      every connection, so a fix should prove the catalog caches cannot
      take that session's view as the connection's.
      **Not reproduced on Linux x86_64 (2026-12-02, Ubuntu 24.04 on WSL2,
      debug build of `0fc38048a`, a private PostgreSQL 15.20 as the
      reference):** the corpus test 575 times, 200 serially, 75 two at a
      time and 300 three at a time at load 7 to 13, none wrong. A probe
      aimed at the lead (release build, four connections each running
      `COMMENT ON INDEX` then `obj_description` at once, two more running
      DDL to move the catalog version, `autovacuum_naptime = 1`) answered
      489 of 489 right in 60 s. Read against the lead: the planner
      thread's publication is keyed by store, database, catalog version,
      serial and `search_path`, and one assembled under a user
      transaction's own session is never recorded, so a launcher's view
      could only be reused by a statement of the same database at the
      same version, which both read committed; a stale view would need a
      catalog version visible before its write.
      CI's own runner did not reproduce it either (run 46826059603 on
      `linux-pg-diag`, 2026-12-02): `[sqlalchemy_catalog]` 60 of 60 alone.
      Backlog-ID: RP-499
      Verify: none -- seen twice in Linux CI (2026-11-07, 2026-11-09), 600 + ~2,000 local runs never reproduced it

## Found by the 2026-10-20 audit

A review of the PG crates, each finding reproduced against a `secantusd-pg`
built from tree `83e845e5`. The gap tests are in
`tests/backlog/test_rp_found_2026_10_20.py`. Their expected answers are
literals measured on a PRIVATE PostgreSQL 15.19 cluster (`initdb --locale=C
-E UTF8`), because most scenarios create databases, roles or committed
tables, which the shared reference must not be given. Each literal was
re-proved on a fresh cluster before filing.

Not filed:
- `vacuumdb` exits 0 now, although the audit named it.
- The EXPLAIN ANALYZE option and replication-login findings are scope
  questions.
- The slow 1M-row block cursor needs a release-build measurement first.


## Found by batch 30 (2026-10-22)

Found while building `REASSIGN OWNED` and `DROP OWNED` (RP-072). The gap
tests are scenarios in `tests/backlog/test_rp_batch30.py`, measured on a
private 15.19 cluster. RP-133 .. RP-136 and RP-138 .. RP-142 were found and
fixed in the same batch; their tests there are regression tests.

## Found by the isolation flake (2026-10-27)

Found while chasing `test_rp_isolation.py`'s CI flake ("another command is
already in progress", and a worker killed at the 600 s per-test deadline),
and fixed in the same batch; their tests in
`tests/backlog/test_rp_lock_release.py` are regression tests:
- RP-270: a lock waiter was still reported blocked
  (`pg_isolation_test_session_is_blocked`, `pg_blocking_pids`) after its
  holder's COMMIT had answered, 48 times of 50; PostgreSQL 15.19 never.
- RP-271: an autocommit statement took no table lock, so a DROP TABLE ran
  beside an autocommit UPDATE that had waited on a row, and the server
  wedged for good: every later BEGIN waited too.

## Found by the top-ten batch (2026-10-26)

Found while speeding up the `information_schema` views (RP-131), by
comparing `routines`, `parameters` and `element_types` with PostgreSQL 15.19
row for row. The tests are in `tests/backlog/test_rp_catalog_identity.py`,
measured with read-only queries on 15.19. Fixed in the same batch, their
tests regression tests:
- RP-300: 56 built-in `pg_type` rows differed from `initdb`'s: a
  fixed-length subscriptable type's `typelem` (`name`, `int2vector`,
  `oidvector`, `point`, `lseg`, `box`, `line`, `_record`), a range array's
  `typtype`, `_box`'s `typdelim`, ten types' `typcollation`, and NULL
  `typnotnull` / `typbasetype` / `typtypmod` on 26 pseudo-types. So
  `information_schema` called `int2vector` a plain type, not `ARRAY`.
- RP-301: `format_type(18, NULL)` was `character` (`"char"` is meant), and a
  modifier on a type with no `typmodout` was dropped (`format_type(25, 7)`
  is `text(7)`).
- RP-285 (found by RP-254's work): `pg_class.relam` was `btree` for every
  index, so a join to `pg_am` named a GIN, GiST or hash index's method
  wrong (`tests/backlog/test_rp_catalog_identity.py`).
- RP-286 (found by RP-202's): a `pg_sleep` in the select list of a streamed
  SELECT (`select a, pg_sleep(2) from t`) did not look for a cancel and
  slept to its end; a row streamed after the statement's hooks are gone
  is evaluated under a cancel hook now (`tests/backlog/test_rp202_cancel.py`).

## Found by batch 78 (2026-10-25)

Found while working RP-255, which planning folded a function call around,
and fixed in the same batch; their tests in `tests/backlog/test_rp_batch78.py`
are regression tests:
- RP-266: an EXPLAIN without ANALYZE, and a PREPARE, ran a volatile
  function's side effects: they folded the call while planning, which only
  the plan that executes may do.
- RP-267: EXPLAIN's TIMING and SUMMARY options were ignored (and TIMING
  without ANALYZE was not refused), and its JSON lacked the actual times
  and the `Triggers` group.

## Found by batch 77 (2026-10-25)

Found while modelling hash indexes for SERIALIZABLE (RP-254): a hash index's
fill factor is a storage parameter, which this server dropped. The tests are
scenarios in `tests/backlog/test_rp_batch77.py`, measured on a private 15.19
cluster. Fixed in the same batch, their tests regression tests:
- RP-261: an index's `WITH (...)` was ignored: not checked against its
  access method, not in `pg_class.reloptions`, not printed by
  `pg_get_indexdef`. `ALTER INDEX ... SET` / `RESET` were refused.
- RP-262: `ROLLBACK TO SAVEPOINT` did not undo an index's CREATE, DROP,
  RENAME or ALTER. Undoing a DROP TABLE lost the table's indexes, and the
  COMMIT kept them lost.
- RP-263: a table's storage parameter given bare (`WITH (fillfactor)`) was
  "specified more than once", and one given twice was accepted. An
  out-of-bounds or enum value's error had no DETAIL.
- RP-264: a missing relation in `ALTER TABLE`, `INDEX`, `VIEW`, `SEQUENCE`
  or `MATERIALIZED VIEW` was reported with a position.
- RP-265 (batch 78): a constraint's index (`PRIMARY KEY` / `UNIQUE ...
  WITH (...)`, `ADD PRIMARY KEY USING INDEX`) lost its storage parameters,
  and `ALTER INDEX` on one was refused.

## Found by batch 75 (2026-10-25)

Found while building serializable snapshot isolation (RP-061), a port of
PostgreSQL 15.19's `predicate.c` checked against its own isolation specs
(`tests/backlog/test_rp_isolation.py`, traces recorded on a private 15.19
cluster). The open items' specs are gap tests there. Fixed in the same
batch, their tests regression tests:
- RP-257: `INSERT ... ON CONFLICT DO UPDATE ... WHERE` left the
  conflicting row unlocked when the WHERE rejected it. PostgreSQL locks it
  first, so a concurrent UPDATE waits.
- RP-258: a void SQL function answered the empty string, where PostgreSQL
  answers NULL. Only a void PL/pgSQL function answers the empty string.
- RP-259: `RAISE SQLSTATE 'P1234' USING MESSAGE = 'x'` was 42601 in a DO
  block. A second ERRCODE, MESSAGE after a format string, or a repeated
  HINT or DETAIL was accepted in a function. `USING ERRCODE` alone gave an
  empty message (`tests/backlog/test_rp_batch75.py`).
- RP-260: a REPEATABLE READ transaction took its snapshot at a SET, SHOW
  or LOCK. PostgreSQL takes it at the first statement that needs one.

- [ ] **What the GIN and GiST page models do not cover yet.** Since the
      top-ten batch (2026-10-26) GIN (`gin_index.rs`) and GiST
      (`gist_index.rs`, `point_ops` and `box_ops`) indexes are modelled page
      by page, so SERIALIZABLE takes PostgreSQL 15.19's SIREAD page locks
      on them (`predicate-gin` 31 of 31, `predicate-gist` 40 of 40; was 19
      and 22, RP-254). Not yet, each falling back to a relation lock as
      before:
      - GIN `=` on arrays; a key or an array element of a type other than
        those below, whose indexes `pg_relation_size` reads as 0; an
        ANALYZEd array column holding an array of more than one dimension
        or over 1,024 bytes, whose statistics are not modelled (the others'
        MCELEM statistics price the scan since RP-1514);
      - `jsonb_ops` scans (`@>`, `?`, `?|`, `?&`): its pages and keys are
        modelled, its `extractQuery` and consistent functions are not;
      - `jsonb_path_ops` scans (`@>`, `@?`, `@@`): its pages and keys
        (`gin_extract_jsonb_path`) are modelled, its `extractQuery` and
        consistent functions are not;
      - `tsvector_ops` scans (`@@`): its pages and keys
        (`gin_extract_tsvector`) are modelled, its `extractQuery` and
        consistent functions are not;
      - point/box `~=`, polygon and circle containment;
      - a multi-column GIN index's scan (since 2026-11-06 its pages are
        modelled, each key tuple carrying its column's attnum);
        an expression GIN index's scan (since 2026-11-13 its pages are
        modelled, each key evaluated from its expression); multi-column
        GiST indexes, expression GiST indexes, and a partial GiST index; a
        partial GIN index's scan (`predicate_implied_by` is
        not modelled, so it never serves one), though since 2026-11-04 its
        pages are modelled, built and inserted into only for the rows its
        predicate holds for;
      - an UPDATE's or DELETE's scan (only a SELECT passes its residual);
      - VACUUM deleting emptied GIN posting-tree pages and GiST pages;
      - GiST's `gistchoose` breaks penalty ties with a per-backend random
        seed; the model uses a fixed one, so on overlapping `box_ops` data a
        tuple can land on another page than in a given backend (15.19 gave
        the same layout on three runs).
      The size functions read the modelled indexes' pages (since RP-287's
      first slice); an unmodelled one still reads 0 from
      `pg_relation_size`. Text keys under a column's ICU collation have
      been ordered as `varstr_cmp` orders them since 2026-11-17 (libc
      collations such as `en_US` do not exist here, a scope decision).
      A `btree_gin` index over a scalar `int2`/`int4`/`int8`/`float4`/
      `float8`/`bool`/`text` column has been modelled since 2026-11-17, and
      over `date`/`timestamp`/`timestamptz`, `numeric` and `interval` since
      2026-11-18, over `time` since 2026-11-25, over `timetz` since
      2026-11-28, and over its other types (`bytea`, `bpchar`, `name`,
      `"char"`, `bit`, `varbit`, `money`, `uuid`, `inet`, `cidr`, `macaddr`,
      `macaddr8`, arrays of each and their scans included) since 2026-11-30
      (one key per row, the value itself); its scans are not, nor enums. An
      enum's key is its label's OID, ordered by `gin_enum_cmp`, so it
      outlives `ADD VALUE ... BEFORE` and `RENAME VALUE`. This server gives
      a label no OID (`pg_enum` has none) and a rename rewrites the stored
      labels, so a model keyed by label would hold the old name, and one
      keyed by position would be wrong after an ADD VALUE. Label OIDs come
      first.
      Backlog-ID: RP-287
      Verify: tests/backlog/test_rp_btree_gin_types.py::test_a_btree_gin_enum_index_has_its_pages


## Found by batch 71 (2026-10-25)

Found while building REINDEX SCHEMA (RP-196), and fixed in the same batch;
its test in `tests/backlog/test_rp_batch71.py` is a regression test.
RP-249: a table outside `public` named its primary key after its
schema-qualified key (`rxs.t_pkey`, where PostgreSQL makes `t_pkey` in
schema `rxs`), so `pg_relation_size('rxs.t_pkey')` was 0. `REINDEX TABLE
rxs.t` was also 42P01, its relation never qualified.

## Found by batch 69 (2026-10-25)

Found while applying an UPDATE in its scan's order (RP-247), and fixed in
the same batch; its test in `tests/backlog/test_rp_batch69.py` is a
regression test. RP-248: an UPDATE's RETURNING listed each row's old
`ctid` (and `xmin`), where PostgreSQL 15.19 returns the new version's, and
listed the rows in storage order rather than the scan's.

## Found by batch 68 (2026-10-25)

Found while counting the heap buffers each write reads (RP-239). The gap
tests are scenarios in `tests/backlog/test_rp_batch68.py`, measured on a
private 15.19 cluster. RP-246 (`SELECT ... INTO t` answered its rows and
made no table, and an UNLOGGED CREATE TABLE AS made a logged one) was
found and fixed in the same batch; its test there is a regression test.


## Found by batch 66 (2026-10-24)

RP-245: a heap checkpoint ran at the end of a message cycle, before the
statement's answer was sent, so its durable writes held that answer back.
That included a cancelled statement's, which CI's cancel-latency
regression tests caught at 0.56 to 0.72 s against their 0.5 s budget. It
now runs on a thread of its own, as PostgreSQL's checkpointer is a process
of its own. It is found by those regression tests in
`tests/backlog/test_rp_triage.py` and `tests/backlog/test_rp_batch53.py`;
a latency budget has no gap test of its own.

## Found by batch 65 (2026-10-24)

Found while giving a COPY error its CONTEXT (RP-242), and fixed in the same
batch; its test in `tests/backlog/test_rp_batch64_copy.py` is a regression
test. RP-244: an integer in COPY's input past its type's range was 22P02
`invalid input syntax` where PostgreSQL answers 22003 `value "..." is out
of range for type integer`. A bigint literal past the range was 22P02 too,
and a float cast to bigint saturated instead of raising `bigint out of
range`.

## Found by batch 64 (2026-10-24)

Found while giving an MCV list over timestamps its datums (RP-099) and
while speeding up `pgbench -i`'s COPY. RP-240, RP-241 and RP-243 were fixed
in the same batch; their tests in `tests/backlog/test_rp_batch64.py` and
`tests/backlog/test_rp_batch64_copy.py` are regression tests.

- RP-240: under a session zone other than UTC, a `timestamptz` that an
  `INSERT ... SELECT` computed (`select timestamptz '...'`,
  `z + interval`), or copied as a `timestamptz[]`, was stored shifted by
  the zone's offset. So was each bound of `tstzrange(timestamptz, ...)`.
- RP-241: COPY FROM checked no NOT NULL, CHECK or foreign key constraint,
  and fired no trigger.
- RP-243: `new.d` in a statement-level trigger was 0A000, where PostgreSQL
  reads a NULL of the column's type.


## Found by batch 63 (2026-10-24)

Found while counting a sequential scan a LIMIT stops (RP-224). The gap
tests are scenarios in `tests/backlog/test_rp_batch63.py`, measured on a
private 15.19 cluster. RP-238 (a scan streamed in a transaction block,
`begin; select g from t`, was not counted in `pg_stat_user_tables` at all)
was found and fixed in the same batch; its test there is a regression
test.


## Found by batch 62 (2026-10-24)

Found while letting ON CONFLICT arbitrate on a unique index whose predicate
computes (RP-236), and fixed in the same batch; its test in
`tests/backlog/test_rp_batch62.py` is a regression test. RP-237: an
`ON CONFLICT DO UPDATE` whose proposed rows met one row twice (two rows of
one key, or a row and the one it had just inserted) updated it twice,
where PostgreSQL refuses with 21000.

## Found by batch 60 (2026-10-24)

Found while modelling the B-trees' pages (RP-196). RP-236 (a partial index
over a computed predicate) was closed by batches 61 and 62.

## Found by batch 59 (2026-10-24)

Found while drawing every oid from one counter (RP-137), and fixed in the
same batch; their tests in `tests/backlog/test_rp_batch59.py` are
regression tests. RP-234: a primary key could not be dropped (42704).
RP-235: a table made in an open block had no system columns (`ctid`,
`xmin` ... were 42703 until the block committed).

## Found by batch 58 (2026-10-24)

Found while building the heap's persistence (RP-193). RP-233 (two
databases' tables shared one heap model, their oids each database's own;
a dropped database's heaps outlived it) was found and fixed in the same
batch; its test in `tests/backlog/test_rp_batch58.py` is a regression test.

## Found by batch 57 (2026-10-24)

Found while building the extensions' members (RP-105), and fixed in the
same batch; their tests in `tests/backlog/test_rp_batch57.py` are
regression tests. RP-228: `pg_get_function_arguments`,
`pg_get_function_identity_arguments` and `pg_get_function_result` of a
built-in function were NULL. RP-229: `pg_get_functiondef` of a built-in
was NULL, and of an aggregate not PostgreSQL's 42809. RP-230: an operator
class or family hid one of its name in another access method, so
`pg_describe_object` qualified it. RP-231: a public function a built-in of
its name and arguments hides printed unqualified as a `regprocedure`.
RP-232: a reserved word as a `regprocedure`'s argument type (`count(any)`)
was 42883 where PostgreSQL's grammar answers 42601.

## Found by batch 55 (2026-10-24)

Found while building the cumulative statistics (RP-070). The gap tests are
in `tests/backlog/test_rp_batch55.py`, measured on a private 15.19 cluster.
RP-227 (`pg_stat_database` did not count a session whose client went away
without a Terminate, and counted a terminated one only once its client
closed the socket) was found and fixed in the same batch; its test there is
a regression test.

- [ ] **Some statements' catalog reads are not counted.** Since RP-225 a
      statement's catalog scans are walked as PostgreSQL 15.19's syscache,
      relcache and planner make them (`catalog_reads.rs`, over the
      per-session caches in `catcache.rs`), but not for: DDL's own reads
      (DROP, CREATE INDEX; CREATE TABLE checks names only; ALTER TABLE
      only for a superuser's ADD COLUMN without a default, constraint,
      collation, serial or domain type, and a DROP COLUMN no index,
      default, constraint or non-pinned type is tied to -- every other
      subcommand, a new TOAST table and the role caches a non-superuser's
      permission checks read stop its walk, and a view that depends on a
      dropped column is not seen: its pg_depend rows count as none), the
      planning and execution of a system view's query (`pg_stat_*`; its
      rules and their rewriting are walked), a user's rules other than a
      view's `_RETURN`, a composite-returning or user function's row type
      in a view's join, EXECUTE, a PREPARE of anything but a SELECT, a join
      of more than two relations or of a non-catalog, and a two-catalog
      join's plan where
      the walk cannot price it (a LIMIT, grouping, an ORDER BY a join key,
      a restriction the catalog estimator does not price, a full index
      scan in the join key's order, a Material inner's lazily read scan,
      and the early stop of any unique inner but `pg_namespace` below
      `pg_class`, whose heap order is known only while it holds `initdb`'s
      rows), a pattern whose fixed prefix
      is not all of it (`^(rpc.*)$`, `LIKE 'rpc_t'`: the range conditions
      and their estimates), ILIKE and
      `~*`, subqueries, CTEs, DISTINCT's and a set operation's sort and
      grouping operators, USING's equality, an untyped parameter's type
      (a FROM subquery, an EXISTS, a DISTINCT, a UNION, a JOIN USING and an
      untyped `$1`, each in a PREPARE, read less here than on a private
      15.20 cluster, 2026-11-30), windows, PL/pgSQL bodies, and texts over
      64 KiB. A pattern whose fixed prefix is all of it becoming the index's
      equality, `COLLATE`'s lookups and `pg_table_is_visible` on the rows a
      scan returns are walked since 2026-11-13 (regression tests
      `tests/backlog/test_rp_catalog_reads.py::test_gap[a pattern's exact
      match is an index condition]` and `::test_gap[psql's pattern on one
      relation]`). Since 2026-11-25 a merge-joinable join clause's
      `mergejoinscansel` is walked (its family's operators and their
      functions, each side's range from its statistics,
      `comparison_ops_are_compatible`, and `ineq_histogram_selectivity`'s
      probes of a catalog column's index for its actual ends; regression
      test `test_a_merge_join_clauses_scan_estimate`), ascending only: a
      descending merge pathkey's `BTGreaterStrategyNumber` call is not, and
      a table's own index is not probed (its ends stay the histogram's).
      Since 2026-11-26 a two-catalog join's method is PostgreSQL's
      costing's (`catalog_reads/catalog_join.rs`, over `joincost::JoinRel`
      with each side priced as `scan_estimate` prices a catalog scan), and
      the executor's reads follow it: the whole-row scans' column types, a
      nested loop's unique inner stopping at each match, and each join
      relation's index pathkeys (regression tests `test_gap[psql's
      describe query]` and `test_a_catalog_joins_method_decides_its_reads`).
      The side's rows multiply the equality's clamped estimate by
      `pg_table_is_visible`'s selectivity, where PostgreSQL clamps the
      product once. Since 2026-11-30 a view's rules are read and rewritten
      as PostgreSQL does (`catalog_reads/rewrite.rs`, over the stored
      `ev_action` trees): each `pg_rewrite` row, the `pg_toast_2618` fetch
      of an action moved out of line, `AcquireRewriteLocks`' check of every
      join column, row security and the nested views; and a PREPARE of a
      SELECT is walked through its rewriting (regression test
      `test_a_views_rules_are_read_and_rewritten`; a PREPARE of `select 1`
      from each of the 134 system views this server answers matched a
      private 15.20 cluster). The trees are built at a process's first use
      of a system view, if nothing built them before: about 150 ms in a
      release build on the M1, nearly all of it reading the catalog rows
      the analysis needs (51 ms after a CREATE VIEW, which shares them).
      What is left of the gap test's `select ... from pg_stat_user_tables`
      is its planning and execution, so of the second mark's 23 counters
      only 2 equal the literal. The plan there, the view's quals pushed
      down into it: a Subquery Scan over a GroupAggregate over a Sort over
      a Nested Loop. Its outer side is a Nested Loop Left Join of
      `pg_class` (Index Scan by relname) to `pg_index` (Index Only Scan of
      `pg_index_indrelid_index`), its inner a Seq Scan of `pg_namespace`.
      An EXPLAIN EXECUTE after the PREPARE reads the planning alone, which
      is how to take it a layer at a time. On a fresh cluster the
      first run of the scenario reads `pg_index_indrelid_index` as [7, 10,
      9], and every later one [7, 10, 10], the literal (two private 15.20
      clusters, each the same): probably the planner's endpoint probe of an
      all-visible page, not traced. The test runs on a fresh server, so
      settle which answer it should hold when that counter is modelled.
      Backlog-ID: RP-290
      Verify: tests/backlog/test_rp_catalog_reads.py::test_gap[a statistics view]
- [ ] **A catalog row DDL other than CREATE TABLE, VIEW or FUNCTION
      writes counts no heap block** in `pg_statio_sys_tables`, nor does
      any row DDL wrote after a restart. A catalog scan counts its index
      pages (`catalog_btree.rs`, from `pg15_catalog_indexes.txt`) and the
      heap blocks behind the rows it returns: `initdb`'s own
      (`pg15_catalog_heaps.txt`, `catalog_heap.rs`), and since 2026-11-25
      those CREATE TABLE and CREATE DATABASE write, placed in each
      database's copy of `initdb`'s heap pages and free space map as
      PostgreSQL places them (`catalog_places.rs`): the table's row type
      and array type, its `pg_class` row, its columns' and the system
      columns' `pg_attribute` rows, its TOAST table's and that table's
      index's rows (keyless: this server keeps no TOAST relation), the
      HOT update that sets `reltoastrelid`, each constraint index's
      `pg_class`, `pg_attribute` and `pg_index` rows, and `createdb`'s
      `pg_database` row in the cluster's one heap. Each write clears its
      page's visibility map bit, so an index-only scan fetches the
      `initdb` rows beside it; DROP TABLE and DROP DATABASE leave the rows
      dead at commit, as does a rolled-back CREATE (regression tests
      `test_catalog_blocks`, `test_a_page_ddl_wrote_to_is_not_all_visible`
      and `test_ddl_cycles_write_the_pages_postgresqls_do`, which holds the
      `pg_class` blocks four cycles of DDL write to PostgreSQL's). Since
      2026-11-26 CREATE VIEW's rows are placed too (its row type and array
      type, its `pg_class` row and columns, its `_RETURN` rule's
      `pg_rewrite` row with `ev_action` compressed by a port of pglz as
      `heap_toast_insert_or_update` compresses it, and the HOT update
      `relhasrules` makes), and CREATE FUNCTION's `pg_proc` row; a DROP
      (or a CASCADE) of either leaves them dead (regression tests
      `test_a_views_and_a_functions_rows_are_read_from_the_heap` and
      `test_the_tenth_cycles_rows_read_what_the_firsts_do`). Since
      2026-11-30 a dead row's space takes new rows: a DROP marks its rows
      with its xid, its transaction's end settles them, and a read of
      their page prunes it (`heap_page_prune_opt`, the user tables'
      `heap_page.rs` model) -- a counted catalog scan's, or one of the
      DDL's own reads that PostgreSQL 15.20's WAL order showed
      (regression tests `test_a_dead_rows_space_takes_new_rows` and
      `catalog_places.rs`'s crate tests, which hold `pg_type`'s last page
      to PostgreSQL's after each of 20 cycles).
      **Decided** (Joe, 2026-11-01): option A, the full model, landed as a
      sequence of PRs, this item open until the last. Remaining:
      - every other DDL's rows: GRANT's out-of-line `relacl` update (217
        bytes), CREATE INDEX, sequences and serial columns, ALTER TABLE,
        roles, CREATE OR REPLACE of a view or a function (an update of its
        rows), and the shapes of the placed DDL left unplaced: temporary,
        partitioned, inheriting and typed tables, identity and generated
        columns, foreign keys, whose triggers update the `pg_class` rows,
        exclusion constraints, CREATE DATABASE with a locale option; a
        temporary view, one with options or a CHECK OPTION; a function
        with parameter defaults, transforms, a SQL-standard body or an
        ACL; an aggregate. A view whose rule does not fit even compressed
        puts it in `pg_rewrite`'s TOAST table, which is not modelled. A
        query string that both creates and drops one view or function
        places nothing for it, as the two are compared before and after
        the whole string. And the catalogs none of it is placed in yet
        (`pg_depend`, `pg_constraint`, `pg_shdepend`, ...);
      - the index entries of the placed rows in the index trees, which hold
        only `initdb`'s tuples and are shared by every database (a scan's
        leaf pages are read over `initdb`'s tree), with a non-HOT update's
        new version and entries, and VACUUM's removal of dead ones;
      - the rest of pruning: the DDL reads the model leaves out prune
        nothing, so a page can be pruned later in a cycle than
        PostgreSQL prunes it. One is known from the WAL and not
        identified: a read of `pg_type` after CREATE VIEW's array type
        row and before its `pg_depend` row (cycle 10 of the module's DDL;
        the page is PostgreSQL's again by the cycle's end). A backtrace
        of `heap_page_prune` would name it, which needs a debugger (off
        on this Mac). Scans are walked only while `track_counts` is on,
        so with it off only DDL's own reads prune. VACUUM does not free
        a pruned row's line pointer. A counted scan that meets a dead
        row's entry counts no block for it and kills nothing (only the
        DDL's lookups do), where PostgreSQL's first scan reads its block
        before `_bt_killitems`; a ROLLBACK TO SAVEPOINT past a CREATE
        TABLE keeps its rows live. Which `pg_class` pages four or five
        cycles of DDL write is no test of any of this: PostgreSQL 15.20
        with autovacuum on gave two answers in two runs of each
        (2026-11-30), one of them this server's;
      - a restart: the places are kept in memory, so after one the rows
        read as unplaced again (a row returned beyond the placed ones is
        fetched as a block of its own by an index-only scan, and counts no
        block in a plain one;
        `test_a_placed_row_is_read_from_the_heap_after_a_restart`); and
        the template a CREATE DATABASE copies
        is always `initdb`'s.
      Also open: the shared buffer pool keys a page by relation oid and
      block, not database, so two databases' copies of one catalog share
      hits. Reading this server's catalog rows to find any of this is not
      the way: on a statement's path it cost a new session hundreds of
      milliseconds, inside a transaction that changed the catalogs it
      blinded the session to its own new objects, and off a statement's
      path it lost other sessions' new tables. PostgreSQL 15.20 (the
      box's reference since 2026-11-24) writes `pg_attribute` differently
      from 15.19: each table column's row carries `attoptions =
      {pg_attver=...}` (189 bytes, not 144), and its `initdb` heap is 65
      blocks, not 56; `pg_class`, `pg_type`, `pg_index` and `pg_database`
      are 15.19's page for page, which is what this slice was measured on.
      Backlog-ID: RP-291
      Verify: tests/backlog/test_rp_catalog_reads.py::test_a_placed_row_is_read_from_the_heap_after_a_restart
- [ ] **`pg_database_size` of another database answers the current one's
      size.** PostgreSQL 15.20 sums each database's own directory
      (`calculate_database_size`): on a fresh cluster `template0` is
      7,684,611 bytes and `postgres` 7,847,271, and a table written in
      `postgres` moves only `postgres`'s. Here `size_call_here` answers
      every existing database with 7 MiB plus the CURRENT database's
      tables' encoded bytes in 8 kB pages (`shared_table_defs`), so
      `template0`, `template1` and `postgres` all read the same, and none
      follows PostgreSQL's arithmetic (its heap and index pages, the
      free-space and visibility maps, `pg_internal.init`, `PG_VERSION`).
      A faithful size reads the named database's own namespace and sums
      its relations as `pg_relation_size` already pages them.
      Verify: tests/backlog/test_rp_database_size.py::test_another_database_has_its_own_size
      Backlog-ID: RP-2004
- [ ] **`pg_terminate_backend` and `pg_cancel_backend` work only as a bare
      select-list call.** PostgreSQL 15.19 (2026-12-04): the idiomatic
      `select pg_terminate_backend(pid) from pg_stat_activity where ...`
      signals each row's backend, and a call inside an expression
      (`select pg_terminate_backend(pid) is true`) answers too. Here both
      are 0A000 `function pg_terminate_backend(integer) is not supported
      yet`: the call is answered by the executor (`ConstCol::
      TerminateBackend` / `CancelBackend`), which only the FROM-less select
      list reaches. Found while working RP-1537.
      Verify: tests/backlog/test_rp_catalog_reads.py::test_a_signal_function_over_rows
      Backlog-ID: RP-2006
- [ ] **`pg_terminate_backend` ignores its `timeout` argument.** PostgreSQL
      15.20 (private cluster, 2026-11-30) refuses a negative one before
      it signals anything (22003 `"timeout" must not be negative`, the
      session lives on), and with a positive one waits until the process
      is gone; when the time passes first, its source answers false with
      a WARNING (`pg_wait_until_termination`; not measured). Here the
      planner reads only the first argument, so `pg_terminate_backend(pid, -1)` ends the session and a
      positive timeout returns at once. The fix carries the second
      argument (positional or named) to the executor and waits there,
      interruptibly, for a client backend's or a launcher's exit; found
      while working RP-1323.
      A fix (`476e0ef13`, 2026-12-04) was reverted from pg-batch: its
      snapshot PR #3555 failed the psycopg gauge (run 47416943624), with
      `test_concurrency_async.py::test_type_error_shadow` timing out at
      20 s in the clear and over TLS and `test_concurrent_close[asyncio]`
      over 2 s over TLS. Both passed on every earlier run of that job. The
      suspect is the pgwire hunk that drops the connection's handlers
      before `lingering_close`: `PgHandler`'s `Drop` (temp tables, locks,
      storage) then runs inside the connection's task while a statement of
      the session may still be running. Run `./inv validate-psycopg-rust
      --tls` (or `psycopg-tls.yml`) on any next attempt.
      Verify: tests/backlog/test_rp_catalog_reads.py::test_a_negative_terminate_timeout_is_refused
      Backlog-ID: RP-1537
- [ ] **The ICU collations, and every later `initdb` object, keep the
      reference cluster's oids whatever the host's locales.** A fresh
      server now imports the host's libc locales as `initdb` does
      (`pg_import_system_collations`, persisted in the store when it is
      created, never re-read), at oids 12341 up after `ucs_basic` 12340,
      with glibc's `collversion`. But `initdb` makes the ICU collations
      after those imports, and `information_schema`, the snowball
      dictionaries and `plpgsql` after the ICU ones, so on PostgreSQL
      every oid from 12341 up moves with the host's locale count:
      PostgreSQL 15.20 on Ubuntu 24.04 (4 locales, 2026-12-02) has
      `und-x-icu` 12344 and `information_schema` 13255; this server keeps
      the macOS reference's 12713 and 13679 everywhere, and places
      imports past the reference's 372 slots at 15000 up. Every recorded
      file keyed by those oids (`pg_icu_collations.tsv`, the catalog rows,
      heaps, indexes and statistics) would be renumbered per host, the
      heap model of `pg_collation` and `pg_description` rebuilt from the
      rows actually made (their `relpages` and ctids stay the
      reference's; `reltuples` is now counted), and the ICU list read
      from the ICU the server links rather than the reference's 907.
      libc collations order through `strxfrm_l` now; a user's `CREATE
      COLLATION ... (provider = libc)` still orders through ICU
      (`libc_to_icu`).
      Verify: tests/backlog/test_rp_catalog_reads.py::test_the_icu_collations_follow_the_hosts_libc_imports
      Backlog-ID: RP-1546
- [ ] **A database-wide ANALYZE measures only some catalog columns.** Since
      RP-311 each database holds `initdb`'s `pg_statistic` rows for the
      built-in catalogs. A plain `ANALYZE` (or `VACUUM ANALYZE`)
      re-measures the catalog columns of a type whose statistics are
      modelled (`oid`, the integers, `bool`, `float4` / `float8`, `text`,
      `name`, `"char"`, and since 2026-11-04 the one-dimensional arrays of
      those, with `compute_array_stats`' element slots), over the
      catalog's rows as they stand, and their rows replace `initdb`'s;
      since 2026-11-05 so do `aclitem[]` (`=` but no `<`:
      `compute_distinct_stats`) and the `reg*` types (under `oid`'s
      opclass), and since 2026-11-06 `int2vector` (an array to
      `type_is_array`: `array_ops`) and `oidvector` (its own
      `oidvector_ops`). The other columns keep `initdb`'s rows, where
      PostgreSQL 15.19 measures them too: `pg_node_tree`. Not modelled
      either: the measured
      catalogs' `relpages` / `reltuples` in `pg_class` (since RP-1097 a
      database-wide ANALYZE records its measure of each catalog's size, and
      invalidates the catalog whose size changed, but `pg_class` still
      shows `initdb`'s), and the row order
      of the replaced `pg_statistic` rows (an update moves PostgreSQL's)
      (found while working RP-311).
      Backlog-ID: RP-313
      Verify: none -- the `pg_node_tree` columns need `nodeToString`'s
      text of each stored tree; no gap test until a probe pins one
- [ ] **A new table's array type's oid sorts after its row type's.**
      PostgreSQL draws every new object's oid from one counter
      (`GetNewOidWithIndex`, from `FirstNormalObjectId`): `create table
      zzzz_rp313 (a int)` in a fresh 15.20 database (after `create
      database`, 16384) is 16385, its array type 16386
      (`AssignTypeArrayOid`, before `TypeCreate`) and its row type 16387.
      Here user oids count from 67,000 and a type's array is its element's
      oid plus 100,000 (`USER_TYPE_ARRAY_OID_OFFSET`, RP-137): 67000,
      67001 and 167001, so the array sorts after the row type. A visible
      answer moves with it: after a plain ANALYZE, `pg_type.oid`'s
      correlation over the heap's order is 0.9796509 on PostgreSQL, here
      0.979651 (found while working RP-358). Decided, and scheduled:
      RP-1075's plan (`tasks/plan-rp1075-catalog-relations.md`, section
      2.5, Joe 2026-12-02) mints `typarray` (`AssignTypeArrayOid`), stores
      it in `pg_type` and starts user oids at 16,384, in its phase 4
      (`pg_type`, format 18), which retires the offset at its ~38 sites.
      Not a standalone fix: minting the array alone means storing
      `typarray` beside today's derived one ahead of that phase's format
      move, then rebuilding it there (2026-12-04, a fix-one session
      stopped here). Work it as part of phase 4.
      Verify: tests/backlog/test_rp_catalog_reads.py::test_a_new_tables_array_type_oid_comes_before_its_row_types
      Backlog-ID: RP-1098
- [ ] **A chain of inequality joins under a LIMIT runs far past the rows
      it returns.** `select e.a, e3.a, zs.a, e4.a from e join e e3 on e.a <
      e3.a join zs on e3.a > zs.a join e e4 on e4.a < zs.a limit 7 offset
      3` (`e` 1,000 rows, `zs` 10) answers at once on PostgreSQL 15.19,
      whose bushy `(e join e3) x Materialize (e4 join zs)` stops after ten
      rows; here it runs in the same tree and takes 100-140 s on a debug
      build (the two `test_a_bushy_chain_*` tests in
      `tests/backlog/test_rp_explain_costs.py`), as though a loop's rows
      were produced whole before the Limit reads them. The cause is not
      established: count the rows each loop produces before naming one
      (found while working RP-919).
      Verify: none -- a performance budget; the two tests named above time it
      Backlog-ID: RP-1020
- [ ] **EXPLAIN VERBOSE prints no `Output` lists on most joins' nodes.**
      A plan over one relation prints as VERBOSE does: its scan (RP-925)
      and the Sorts and Limits above it, each with the scan's `Output` and
      its `Sort Key` qualified; and a hash join of two relations on column
      equalities with no WHERE prints every node's `Output` and its `Inner
      Unique`, and a nested loop of two relations whose inner side is a
      parameterised index scan prints both scans' physical `Output` and the
      `Index Cond` prefixed, and since 2026-11-17 such a hash join with a
      WHERE whose conjuncts each read one relation prints them as its
      scans' `Filter`, prefixed (RP-966, in part:
      `ruleutils::explain_verbose_join`, `explain::attach_verbose_join`,
      `explain::attach_verbose_nested_loop`). (Since 2026-11-25 a
      two-relation merge join on column equalities prints every node's
      `Output`, a sorted side only the columns the join needs, an
      index-ordered side its physical target list, an Index Only Scan of a
      one-column primary key that key: `explain::attach_verbose_merge_join`;
      and a two-relation join under an ORDER BY of columns, a LIMIT or
      both prints its Limit's and Sort's `Output` too, each ORDER BY column
      the select list lacks a resjunk entry every node down to the join
      returns: `VerboseJoin::sort_keys`, measured on PostgreSQL 15.20. A
      merge join under a LIMIT, on PostgreSQL 15.20 the plan of `... e
      join k on e.a = k.a order by k.a limit 10`, is priced in its plain
      form since 2026-12-02 (RP-1099); its VERBOSE form waits on the
      searched plan's renderer taking VERBOSE (RP-1099's (4)).) Every other join does not:
      PostgreSQL 15.19 prints a Memoize's `Output` likewise; here the
      plain plan. (Since 2026-11-17
      a nested loop over a scan and a Materialize of a scan, the ON its
      `Join Filter`, prints every node's `Output`:
      `explain::attach_verbose_materialized_loop`.) Nor does a WHERE conjunct reading both relations, an ON that is not column
      comparisons, or three or more
      relations (since 2026-11-17 a Sort on a computed key over one
      relation prints its resjunk entry, `Output: a, ((a + 1))` and `Sort
      Key: ((k.a + 1))` over a scan whose `Output: a, (a + 1)`, and a
      nested loop into a parameterised index scan with a WHERE whose
      conjuncts each read one relation prints them as its scans'
      `Filter`, prefixed). Where to build it: every node's targetlist
      deparsed (`show_plan_tlist`, prefixed when the range table holds more
      than one relation; a node under a Hash, Sort or Material returns only
      the columns needed above, `CP_SMALL_TLIST`), its quals and keys
      printed with `unqualified = false`.
      (Since 2026-11-17 an inner index scan's `Filter` reading both
      relations, an ON comparison, prints prefixed: `VerboseRel::join_quals`.)
      (Since 2026-11-17 a hash join with a WHERE conjunct comparing a
      column of each relation prints it as its `Join Filter`, its columns
      in the Hash's `Output`: `VerboseJoin::join_filter`.) (Since 2026-11-17 a nested loop does too:
      into a parameterised index scan the comparison is that scan's
      `Filter`, prefixed, and over a Materialize it joins the ON's
      conjuncts in the one `Join Filter`.) (Since 2026-11-17 a WHERE
      comparison of an expression with the other relation's column does
      too, as an inner `Index Cond` or a `Join Filter`, both already
      prefixed: `VerboseJoin::unprinted_filter`.) (Since 2026-11-18 such
      an expression evaluated as the parameterised inner index scan's
      `Filter` does too, printed over both relations' scopes with the
      scan's own columns bare, `Printer::bare_rel`.) (Since 2026-11-18 a
      left-deep chain of hash joins over three or more relations, inner
      joins on column equalities with no WHERE, prints every node's
      `Output`: each join its outer side's columns then its inner side's,
      kept while a relation of their equivalence class is still outside
      it, as `generate_base_implied_equalities` gives them that class's
      relids: `ruleutils::explain_verbose_chain`,
      `explain::attach_verbose_chain`.) (Since 2026-11-18 a two-relation
      hash join or Materialize loop whose ON compares expressions of one
      relation each, `e.a = k.a + 1`, prints every node's `Output`:
      `VerboseJoin::expr_on`; such an ON into a parameterised index scan
      or a Memoize still prints the plain plan.) (Since 2026-11-18 such a
      chain with a WHERE whose conjuncts each read one relation prints them
      as its scans' `Filter`, prefixed, their columns kept out of a hashed
      scan's `Output` unless needed above: `ChainRel::quals`.) (Since
      2026-11-18 a chain whose topmost join is a LEFT JOIN prints every
      node's `Output`, the outer ON's columns kept out of the inner
      equivalence classes: `VerboseChain::left_join`.) (Since 2026-11-18
      a LEFT JOIN at any level of such a chain does too, each hashing its
      nullable relation alone: `VerboseChain::nullable`.) (Since 2026-11-18
      a FULL JOIN topping such a chain with no WHERE does too:
      `VerboseChain::full`.) Since 2026-11-30 VERBOSE draws the plan the
      join order search picks, as EXPLAIN does (it drew the written
      chain, another plan), and one model prints every hash and merge
      join of such a chain, or of two relations, in any order and of any
      kind `reduce_outer_joins` leaves: RIGHT joins, FULL joins anywhere,
      and a WHERE or an ON that reduces one (`VerboseChain::outer` is
      `make_outerjoininfo`'s `min_lefthand` and `min_righthand`, whose
      union is the `ojscope` an outer ON's columns are needed for; it
      replaces `nullable` and `full`). Of 1,800 random chains of three
      over analysed tables against a private PostgreSQL 15.20 cluster
      (autovacuum off), 1,316 have PostgreSQL's plain plan; of those
      1,272 now print its VERBOSE, 44 the plain plan and none a wrong
      list (of the first 400: 297, of which 37, 215 and 45 before). Still
      the plain plan: a WHERE the outer join's NULLs may pass (`... e
      left join h on e.a = h.a where h.b is null`, the join's `Filter`,
      its column needed up to it), in a pair or a chain; a nested loop in
      a chain; a RIGHT join among four relations or more; a scan through
      a bitmap or an Index Only Scan of any index but a one-column
      primary key; and a WHERE conjunct
      reading two of its relations (`explain (verbose, costs off) select
      e.b, e2.b from e join k on e.a = k.a join e e2 on e2.a = e.a where
      e2.b <> k.b` on PostgreSQL 15.19 prints each node's `Output` and the
      `Join Filter` on the join below it; that query's plain plan also
      joins in another order here, RP-1059). Of these, the filter
      above an outer join has PostgreSQL's plain plan and waits on
      nothing; the plain plans of the others named below differ too, so each
      waits on the item named: a WHERE conjunct reading two relations of a
      chain (RP-1059, all three pairings), a nested loop in a chain (RP-1059
      for `where e.a < 5`). Work those first; the
      VERBOSE half then follows the chain's `Output` rules above. (Since
      2026-11-26 a join of two relations or a chain whose class a WHERE
      constant fixes, RP-1065's Nested Loops, prints every node's
      `Output` and its quals prefixed, each join keeping a column while
      an ON clause reading it reaches outside the join:
      `explain::attach_verbose_class_join`,
      `explain::attach_verbose_class_chain`. Its shapes whose plain plan
      differs wait on RP-1138. Since 2026-11-30 a LEFT JOIN on one column
      equality whose WHERE fixes its outer key prints them too, its scans'
      quals prefixed: `explain::attach_verbose_class_join`, RP-1149. Beside
      a test of its nullable side or an ON conjunct over that side alone it
      still prints the plain plan.) (Since 2026-11-27 an inner ON's
      conjunct over one relation, `e join k on e.a > 998 and k.a = e.a`,
      is that relation's scan `Filter`, prefixed, as a WHERE's is, and a
      nested loop's Index Only Scan of a one-column primary key prints
      that key; a relation LEFT or inner joined to a nested two-relation
      join on its right, `s left join (e join k on ...) on true` or on
      column equalities, prints every node's `Output`:
      `ruleutils::explain_verbose_nested_join`,
      `explain::attach_verbose_nested_join`, RP-1121. A LEFT JOIN's ON
      conjunct over one relation, `e left join k on e.a > 998 and k.a =
      e.a`, still prints the plain plan, PostgreSQL 15.20 printing it
      as the join's `Join Filter` on the preserved side and an `Index
      Cond` or `Filter` on the nullable side's scan.)
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a three-way join with a join filter], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a merge join under a limit], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a merge join over an index only scan], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of a descending merge join with a where], tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of an outer join with a filter above it]
      Backlog-ID: RP-966

- [ ] **A three-way join over analysed tables is drawn in its written
      order, not the join order search's.** Since 2026-11-25 EXPLAIN draws
      a chain of three tables in the plan the search picks
      (`join_search::reorder_three_table_chain` over `three_table_plan`)
      when that search runs and every join is an inner hash join with no
      join filter, under no LIMIT, ORDER BY or DISTINCT: each join's outer
      side first, its hashed side under the Hash, and its `Hash Cond` its
      ON or, over one equivalence class, the class's first member each
      side (1,039 of 1,039 such shapes in a randomised sweep against a
      private PostgreSQL 15.20 cluster, tables never analysed). Still
      drawn as written:
      (1) a chain over an ANALYZED table the search does not price.
      Since 2026-11-28 it prices one: each side a two-table hash join's
      (`PgHandler::analysed_join_side`: the scans' rows and costs from the
      statistics, each key's distinct count `get_variable_numdistinct`'s,
      its index correlated as ANALYZE measured), each clause's
      selectivity `eqjoinsel_inner` over the two keys' null fractions and
      MCV lists (`JoinRel::set_selectivity`), the hashed side's bucket
      scaled by its most common value (`estimate_hash_bucket_stats`), and
      each merge reading only its `mergejoinscansel` fractions
      (`JoinRel::set_merge_scansel`, as `initial_cost_mergejoin`). A sweep
      of 3,456 three-table chains over analysed tables of 20, 300 and
      3,000 rows (INNER, LEFT, FULL and RIGHT pairs, a WHERE on one table
      or none) against a private PostgreSQL 15.20 cluster went from 563
      to 796 plans matching with keys free of MCVs and NULLs and whole
      merges; with MCVs, NULLs and partial merges priced too, a sweep of
      1,000 chains over analysed, skewed, nullable and never-analysed
      tables (autovacuum off, the never-analysed table
      `autovacuum_enabled = false` on both servers) went from 46 to 761
      plans and 442 to 986 row orders matching, none lost, every plan
      still apart one with an index scan, a merge join or a nested loop
      ((2), (3)). A WHERE comparison of two tables' columns over inner
      joins is searched since 2026-12-01 (RP-1322), a `<>` by
      `neqjoinsel` over their statistics. Still declined, drawn as
      written: one beside an outer join, and a join filter in an ON,
      whose selectivities the search takes from the defaults of tables
      never analysed; a side whose WHERE fixes a unique index (`inner_unique`, not
      weighed); a key whose distinct count is the 200 default, or whose
      leading index is not one plain B-tree.
      (2) some nested loops. Since 2026-11-30 the search weighs, and
      EXPLAIN draws, a nested loop over a scan of one analysed table
      probed by another analysed one (`JoinRel::set_probes`,
      `AnalysedSide::probes`: the index, index-only and bitmap heap
      scans, under a Memoize or not, probed over one class by either of
      the pair's tables, the clause then a `Join Filter` where the index
      does not enforce it), and draws those over a whole inner.
      Randomised sweeps of 1,100 chains (500 over analysed tables, 300
      never analysed, 300 mixed) against a private PostgreSQL 15.20
      cluster, with (3)'s sequential scans, went from 829 to 894 plans
      and 1,018 to 1,025 row orders matching, none lost. Of the 71 plans
      still apart over analysed tables, 27 have a nested loop. Not
      weighed: a nested loop over an outer read in an index's order, most
      often the one the TOP join's key leads, kept for a merge join above
      to read unsorted (`select x.a, y.a from i3000 x join p20 y on y.a =
      x.b join s30 z on z.b = x.a`, the gap test): the pair's outer needs
      that index's whole scan as a path, whose order is not the pair's
      own key's, and the executor needs the outer rows in that order;
      a probe over a table never analysed; and any probe where an outer
      join's nullable side is a pair (`param_source_rels`: a RIGHT join
      atop the pair but RP-978's, `x left join y .. left join z` on
      `y`). Weighed but drawn as written: a probed scan whose own WHERE
      reads its index's columns (PostgreSQL prints `Index Cond: ((a =
      x.b) AND (a > 100))`).
      (3) the scan of a filtered table never analysed where the search
      prices an index path: `join_side` returns its cost and not which
      index, so it is drawn as the storage engine's `explain_plan` picks
      it. Where the search prices the sequential scan it is drawn since
      2026-11-30. PostgreSQL can also read such a table through a
      Bitmap Heap Scan, which this server does not draw (`p20 y` where
      `y.a < 20`). An analysed table's scan is the search's since
      2026-11-30, and so is a merge join at the top of the chain, over
      tables analysed or not (`explain::merge_chain_joins`): the pair
      under it sorted or read in its merge join's order, under a
      Materialize where it is the inner. Randomised sweeps of 2,200
      chains over tables of 20 to 3,000 rows (1,000 analysed and
      vacuumed or not, 800 likewise on fresh seeds, 400 never analysed)
      against that cluster went from 1,391 to 1,878 plans matching, none
      lost, the last 400 from 132 to 357. Of the 322 plans then
      apart, 189 had a nested loop ((2), before its probes were weighed),
      28 a LEFT pair below a RIGHT join ((4)) and 12 were joins of two
      relations, one removed (RP-1486 among them); the rest included a
      WHERE the search declines ((1)), RIGHT joins and this.
      (4) a FULL join the chain keeps FULL (a RIGHT join atop an inner
      pair is drawn since 2026-11-26, and a LEFT join below or above an
      inner one, or a FULL one reduced to it, since 2026-11-26; each over
      analysed tables since 2026-11-28), a LEFT pair below a RIGHT join, a
      WHERE conjunct over two tables beside a RIGHT join, an ON that is
      not plain column equalities, a join filter, and ANALYZE, whose counts
      follow the written chain.
      (5) costs: every node of a three-way chain prints `cost=0.00..0.00
      rows=0 width=0`; the search's estimates match PostgreSQL's
      (`83.58..123.68` for `select e.b, e2.b from e join k on e.a =
      k.a join e e2 on e2.a = k.a where e2.b <> 'x'` over tables never
      analysed) but
      its relations carry no width. So does a chain whose class a WHERE
      constant fixes (RP-1065, `PgHandler::chain_class_constant`), drawn
      as Nested Loops in its written order, which the search does not
      weigh at all (`three_table_plan` declines a class with a constant),
      so neither its order nor a Materialize is chosen: over `d (a int, b
      text)` of 200 rows, `g % 50` (4 rows each `a`), 15.20 puts a
      Materialize over `d2` and `d3` in `d join d d2 on d.a = d2.a join d
      d3 on d3.a = d2.a where d.a = 3`, and `k`'s one-row Index Scan outer
      in `d join k on d.a = k.a join d d3 on d3.a = k.a where d.a = 3`;
      this server draws neither, and EXPLAIN ANALYZE counts the chain as
      drawn (RP-1571, `count_class_chain`):
      `... join k k2 on k2.a = e.a where e.a = 3` is `0.55..34.10` on a
      private PostgreSQL 15.20 cluster, the lower join `0.28..25.80`.
      The gap test measures (2). Found while working RP-966.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges a nested loop in its outer order]
      Backlog-ID: RP-1059

- [ ] **EXPLAIN VERBOSE names a system catalog's schema `public`.**
      `explain (costs off, verbose) select relname from pg_class` prints
      `Seq Scan on public.pg_class`; a private PostgreSQL 15.20 cluster
      prints `Seq Scan on pg_catalog.pg_class` (`ExplainScanTarget`'s
      `get_namespace_name_or_temp`). A catalog's storage key is its bare
      name, and `schemas::split_key` gives a bare key the schema `public`
      (`explain::name_relations` takes its `Schema` from it; where the
      scan's name gets its `public.` was not traced). A bare key naming a
      catalog is the catalog, since `public` cannot hold one (RP-1657).
      Found while working RP-1541.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[verbose names a catalog's schema pg_catalog]
      Backlog-ID: RP-2007

- [ ] **EXPLAIN draws a DISTINCT over an expression WHERE as an
      unpriced Unique.** `explain select distinct b from s30 where
      length(c) > 1` (analysed, 30 rows, no index) is a `Unique
      (cost=0.00..0.00 rows=0 width=0)` straight over the unsorted Seq
      Scan; a private
      PostgreSQL 15.20 cluster prints `HashAggregate (cost=1.47..1.54
      rows=7 width=4)`, `Group Key: b`, over the Seq Scan with its Filter.
      RP-1542 settles a DISTINCT with no ORDER BY only where the select has
      no residual (lib.rs, beside RP-320's Unique over a Sort). Found while
      working RP-1542.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a distinct over an expression filter is a hashaggregate]
      Backlog-ID: RP-2008

- [ ] **EXPLAIN draws a DISTINCT of columns an index orders only in
      part as an unpriced Unique.** On `i3000` (3000 rows, `a` the primary
      key, an index on `b`, analysed), `explain select distinct a, b from
      i3000` and `explain select distinct b, c from i3000 where a < 100`
      print a `Unique (cost=0.00..0.00 rows=0 width=0)` over the unsorted
      Seq Scan; a private PostgreSQL 15.20 cluster prints `HashAggregate
      (cost=62.00..92.00 rows=3000 width=8)` over the Seq Scan and
      `HashAggregate (cost=10.51..11.37 rows=86 width=7)` over `Index Scan
      using i3000_pkey`. `user_upper_path` returns `None` for an order an
      index gives only in part (its doc: an Incremental Sort, not modelled),
      so RP-1542's block keeps the old node. Found while working RP-1542.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a distinct of two columns an index orders in part is a hashaggregate]
      Backlog-ID: RP-2009

- [ ] **A LEFT JOIN's ON conjunct over its preserved side alone leaves
      the join unpriced.** `explain select e2.b, e.b from e2 left join e
      on e.a = e2.a and length(e2.b) > 1` (two tables of 1000 rows, no
      index) prints a Hash Left Join of zero costs; a private PostgreSQL
      15.20 cluster prints `Hash Left Join (cost=27.50..61.25 rows=1000
      width=6)` with `Join Filter: (length(e2.b) > 1)`. With `where e2.a
      = 3` PostgreSQL makes it a `Nested Loop Left Join (cost=0.00..35.02
      rows=1 width=6)`, `Join Filter: ((e.a = e2.a) AND (length(e2.b) >
      1))`; here it stays the unpriced Hash Left Join. Such a conjunct is
      a join filter of one table, which `joined_sides_of`
      (scan_estimate.rs) prices only between two (`priced_kind`). Found
      while working RP-1549.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on expression over its preserved side is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside an on expression over its preserved side]
      Backlog-ID: RP-2010

- [ ] **A LEFT JOIN whose WHERE tests its nullable side IS NULL stays outer
      beside an ON operator expression strict in that column.** `explain
      select e2.b, e.b from e2 left join e on e.a = e2.a and (e.b || 'x')
      <> 'y' where e.b is null` is PostgreSQL 15.20's `Hash Anti Join
      (cost=32.44..51.23 rows=5 width=6)`: `textcat` is strict, so the ON
      is strict in `e.b` (`find_nonnullable_vars`). Here it is an unpriced
      Hash Left Join with `Filter: (e.b IS NULL)`. `on_strict_columns`
      (joins.rs) proves an expression operand strict through
      `nonnullable::strict_operand`, which reads a call's `proisstrict` but
      no operator's: it has no operand types to resolve `||` by. A call
      (`length(e.b) > 1`) is proved since RP-1549. Found while working
      RP-1549.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on operator expression strict in the column its where tests null]
      Backlog-ID: RP-2011

- [ ] **A LEFT JOIN's IS NULL filter beside a conjunct its nullable side's
      scan runs as an expression is unpriced.** `explain select e2.b, e.b
      from e2 left join e on e.a = e2.a and coalesce(e.b, 'x') <> 'y'
      where e.b is null` is PostgreSQL 15.20's `Hash Right Join
      (cost=27.50..58.68 rows=1 width=6)` with `Filter: (e.b IS NULL)`
      over `Seq Scan on e (rows=995)` filtered by the COALESCE (which
      proves nothing non-NULL, so the join stays outer). Here the Hash
      Left Join is unpriced: `left_null_filter` (scan_estimate.rs) refuses
      a nullable leaf with a residual, which an expression conjunct is.
      Found while working RP-1549.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's is null filter beside a coalesce on its nullable side is priced]
      Backlog-ID: RP-2012

- [ ] **An inner join's ON conjunct over one table prints after the
      WHERE's in that table's Filter.** `explain select e2.b, e.b from e2
      join e on e.a = e2.a and e.b <> 'x' where e.b < 'v5'` prints `Filter:
      ((b < 'v5'::text) AND (b <> 'x'::text))`; PostgreSQL 15.20 prints
      `((b <> 'x'::text) AND (b < 'v5'::text))` (costs agree).
      `deconstruct_recurse` distributes a JoinExpr's quals before its
      FromExpr's, and `order_qual_clauses` sorts stably by cost, so
      among quals of one cost the ON's come first; `hoist_inner_on_conjuncts`
      (joins.rs) appends the hoisted ones after the WHERE's. Found while
      working RP-1549.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an inner join's on conjunct over one table precedes the where's in its filter]
      Backlog-ID: RP-2013

- [ ] **A qual on a boolean column is priced as an equality.**
      PostgreSQL charges a bare boolean column and its `NOT` no operator
      (`cost_qual_eval` prices a `Var` and a `BoolExpr` at nothing), and
      estimates `NOT col` as `1 - ` the selectivity of `col`
      (`clause_selectivity` of a NOT clause over `boolvarsel`); `col =
      false` is folded to `NOT col` first (`simplify_boolean_equality`).
      This server lowers `col` / `NOT col` to `{col: true}` / `{col:
      false}` and prices each as an equality: one operator a row, and
      `NOT col` the share of FALSE rows, which leaves out the NULLs. With
      `d (a int, b text, t bool)` of 1000 rows analysed, `explain select b
      from d where t` prints `Seq Scan on d (cost=0.00..17.50 rows=500
      width=3)`, where a private PostgreSQL 15.20 cluster prints
      `cost=0.00..15.00`; with a quarter of `t` NULL, `explain select b
      from dn where not t` prints `rows=500` where it prints `rows=750`.
      Every scan, index scan Filter and join over such a qual is 0.0025 a
      row too dear. Found while working RP-1550.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a bare boolean column costs no operator], tests/backlog/test_rp_explain_costs.py::test_plan[a not of a boolean column with nulls is the complement of the column]
      Backlog-ID: RP-2016

- [ ] **`col = true` / `col = false` print as written, and `IS TRUE` /
      `IS NOT FALSE` over a boolean column are unpriced.** With `d (a int,
      b text, t bool)` of 1000 rows analysed, `explain select b from d
      where t = false` prints `Filter: (t = false)`, where a private
      PostgreSQL 15.20 cluster prints `Filter: (NOT t)`
      (`simplify_boolean_equality`), and `explain select b from d where t
      is true` prints an unpriced `Seq Scan on d (cost=0.00..0.00 rows=0
      width=0)` where it prints `(cost=0.00..15.00 rows=500 width=3)`
      over `Filter: (t IS TRUE)` (`booltestsel`). Found while working
      RP-1550.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a boolean column equal to false prints as its not], tests/backlog/test_rp_explain_costs.py::test_plan[an is true over a boolean column is priced]
      Backlog-ID: RP-2017

- [ ] **A parameterized join's inner index scan never marks the dead
      entries it meets.** After `update k set b = 'z' where a = 3`
      (committed), `select k.b from e join k on e.a = k.a where e.a in
      (3, 4)` is a Nested Loop over `Index Scan using k_pkey on k` with
      `Index Cond: (a = e.a)`; on a private PostgreSQL 15.20 cluster that
      scan marks the old version's entry (`kill_prior_tuple`,
      `_bt_killitems`), and `explain (analyze, costs off, timing off,
      summary off) select a from k where a = 3` after it prints `Heap
      Fetches: 1`. This server prints 2: its executor joins without
      reading any index, and only a class-constant join's scans mark
      (`class_join_scanned`, join_analyze.rs, RP-1572). Marking needs the
      loop's plan at execution -- which outer rows ran the inner scan,
      each with its own parameter -- as `class_join_scanned` takes the
      class-constant join's from the planner. Found while working RP-1572.
      Verify: tests/backlog/test_rp_explain_costs.py::test_a_parameterized_join_marks_the_dead_entries_it_meets
      Backlog-ID: RP-2020

- [ ] **A class-constant join's further equality beside a join filter
      stays a Hash Join on every equality.** With `e`, `k`, `e5`, `k5`
      analysed (`_ANALYSED`, `_CLASS_JOINS`), `explain select e5.b from e5
      join k5 on e5.a = k5.a and e5.c = k5.c where e5.a = 3 and e5.b <
      k5.b` prints an unpriced `Hash Join` on `((e5.a = k5.a) AND (e5.c =
      k5.c))`; a private PostgreSQL 15.20 cluster hashes on `(e5.c = k5.c)`
      alone, `Join Filter: (e5.b < k5.b)`, each scan `Filter: (a = 3)`,
      costed `18.62..37.45 rows=5`. Its Nested Loop form (`e`, `k` on `e.a
      = k.a and e.b = k.b where e.a = 3 and e.b < k.b`) prints `Join
      Filter: ((e.b < k.b) AND (e.b = k.b))`, the filter before the
      further equality. `joined_class_sides` (scan_estimate.rs) declines a
      join filter beside a further equality (RP-1573 took the one with
      none): the hash and merge paths over the further equalities need the
      filter's cost (`hash_join_of_with`'s `JoinFilterCost`), and the
      Nested Loop's text that order. Found while working RP-1573.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join's further equality beside a join filter], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant nested loop's further equality beside a join filter]
      Backlog-ID: RP-2021

- [ ] **A LEFT JOIN whose WHERE fixes its outer key is still unpriced
      where an index offers another path, or an ORDER BY reads a further
      join key.** Each prints a hash join with every cost zero here.
      Measured on a private PostgreSQL 15.20 cluster (`e`, `k` analysed,
      1000 rows; `k.a` the primary key): an index on a further clause's
      key (`e.a = k.a and e.b = k.b where e.b = 'v3'` over `k_pkey`) or,
      where the constant leaves more than one row, on the fixed one
      (`n_a`, 100 rows a key) makes merges and parameterized scans
      `fixed_outer_join_of` does not weigh, so it prices nothing
      (`no_further_index`, and its `key_indexed` guard); pricing them
      means `unique_key_other_paths`' parameterized and presorted paths
      for a join beside a redundant clause. And `order by e.b` over `e.a
      = k.a and e.b = k.b` is a Sort over the loop (25.82): the Merge
      Left Join on `e.b = k.b`, each side sorted, is the only other path
      in that order, and its lower bound ties the Sort to the last digit,
      so it needs the merge's own cost, `mergejoinscansel` over a text
      key, which `merge_column` does not read yet (`joined_sort_select`
      declines a join of more than one clause). Found while working
      RP-1495; two fixed clauses, an outer key joined to two inner
      columns and a `varchar` key joined to a `text` one were fixed while
      working RP-1595.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside an indexed equality], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside an equality over many indexed rows], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside a join filter over many indexed rows], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join's fixed outer key over many indexed rows], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside an equality under its order by]
      Backlog-ID: RP-1595

- [ ] **Two keys a WHERE sets equal to one constant print in the order
      they were written, not their merged class's.** `explain (costs off)
      select * from t join u on t.a = u.a and t.b = u.b where t.a = 3 and
      t.b = 3` (`t`, `u` of three `int` columns, 1000 rows, analysed)
      filters both scans by `((b = 3) AND (a = 3))` on a private
      PostgreSQL 15.20 cluster; here by `((a = 3) AND (b = 3))`. The ON
      gives each key a class of its own (`initialize_mergeclause_eclasses`),
      and `process_equivalence` finds the constant `3` already in `t.a`'s
      when it reads `t.b = 3`, so it merges that class into `t.b`'s, whose
      members come first: three keys print `((c = 3) AND (b = 3) AND (a =
      3))`. A LEFT join's preserved side is filtered in that order too,
      while its nullable side's equalities are derived one ON clause at a
      time, in the ON's order (`reconsider_outer_join_clauses`). Distinct
      constants keep separate classes, which `class_ranks` orders already.
      Found while working RP-1595.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[two keys equal to one constant print in their merged class's order], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's preserved keys equal to one constant print in their merged class's order]
      Backlog-ID: RP-2022

- [ ] **A class constant over a `varchar` key joined to a `text` one is an
      unpriced Hash Join.** `explain select * from vc join tx on vc.a =
      tx.a where vc.a = 'v3'` (`vc (a varchar, b text)`, `tx (a text, b
      text)`, 1000 rows each, analysed) is on a private PostgreSQL 15.20
      cluster a `Nested Loop (cost=0.00..35.01 rows=1 width=12)` of `Seq
      Scan on vc` (`Filter: ((a)::text = 'v3'::text)`) and `Seq Scan on tx`
      (`Filter: (a = 'v3'::text)`): `(vc.a)::text` and `tx.a` are one
      class of `text_ops`. Here it is a Hash Join, every cost zero, and
      `tx` unfiltered: `joined_class_sides` declines keys of two types. The
      LEFT join of the two is priced since RP-1595, whose class filter
      takes the cast as each key's own join clause prints it
      (`join_cond_cast`); an inner class join prints no join clause, so
      the cast must come from the key's type. Found while working RP-1595.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a class constant on a varchar key joined to a text one]
      Backlog-ID: RP-2023

- [ ] **An inner join nested on a LEFT join's nullable side does not
      carry its ON's constant through its column equality.** `explain
      (costs off) select * from e left join (k join k k2 on k.a = k2.a and
      k.a = 3) on e.a = k.a` is, on a private PostgreSQL 15.20 cluster, a
      Nested Loop of two `Index Scan using k_pkey` (`Index Cond: (a =
      3)` on `k` and on `k2`): the class `{k.a, k2.a, 3}` is below the
      outer join, and `generate_base_implied_equalities_const` restricts
      both tables by the constant and leaves no join clause. Here a Hash
      Join on `(k.a = k2.a)` over a Seq Scan of `k2`. With a second
      constant (`and k.a = 4`) the folded `false`'s relids are both
      tables, so the pair is dummy: PostgreSQL hashes a bare `Result` with
      `One-Time Filter: false`, and prints `Hash Cond: (e.a = a)`; here
      both constants filter `k`'s scan. Found while working RP-1596
      (`reduce_left_join_on_classes` declines a class a column equality
      joins).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a nested pair's column equality carries its on's constant], tests/backlog/test_rp_explain_costs.py::test_plan[a nested pair contradicted through its column equality is dummy]
      Backlog-ID: RP-2024

- [ ] **A join under a computed select list, over an analysed table,
      returns its rows as written, not in its plan's order, and EXPLAIN
      leaves it unpriced.** With `n` analysed (40 rows, `g % 10` keys),
      `select n.b || ':' || n2.b from n join n n2 on n.a = n2.a where n.a <
      2` is a `Hash Join` with `n2` outer and `n` hashed on a private
      PostgreSQL 15.20 cluster (`cost=1.60..3.78 rows=32 width=32`), so
      each `n2` row comes with its matches newest first (`v31:v1`, `v21:v1`,
      `v11:v1`, `v1:v1`, ...); here the rows of `n` lead, as written
      (`v1:v1`, `v1:v11`, ...), and EXPLAIN draws the hash join the other
      way round with every cost zero. Such a select is planned as joined
      rows, and `hash_join_estimate` declines a computed select-list
      entry, so `hashed_inner_of` has no pick to apply. Over the two
      columns themselves (a narrow join, through `narrow_analysed_join`),
      and for an aggregate over the join (through `hashed_inner_of`, the
      left side hashed too), the rows follow the plan. Found while working
      RP-1598.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[rows of an analysed narrow hash join follow its plan]
      Backlog-ID: RP-2027

- [ ] **A LEFT JOIN over an analysed table planned as a Hash Right Join
      returns its rows as written.** With `m` analysed (1000 rows, ten
      keys), `select array_agg(m.b || ':' || coalesce(m2.b, '-')) from m
      left join m m2 on m.a = m2.a and m.b < m2.b where m.a = 3 and m.b >
      'v97'` is `{v973:v983,v983:v993,v973:v993,v993:-}` on a private
      PostgreSQL 15.20 cluster: the three preserved rows are hashed, each
      `m2` row probes them newest first, and the unmatched one follows in
      the table's order. Here `{v973:v983,v973:v993,v983:v993,v993:-}`,
      the preserved side outer. RP-1598 applies EXPLAIN's pick
      (`hashed_inner_of`) only where it hashes the nullable side
      (`JoinPick::Hash { swap: false }`); the swapped pick, and an inner
      join's (`HashOuterB`), would take `hash_table_order_on` and
      `GeneralOrder::SwapRight` / `Swap` as `order_general_join_inputs`
      does for an unanalysed table. A two-table join planned as joined
      rows that is a `Merge Right Join` runs as written whether or not a
      table is analysed: `order_general_join_inputs` sorts nothing for it,
      and `plan_orders` streams it (RP-1617 put a narrow join's in its
      merge order, `merge_right_parts`). Found while working RP-1598.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[rows of an analysed hash right join follow its plan]
      Backlog-ID: RP-2028

- [ ] **EXPLAIN of a LEFT JOIN whose WHERE fixes its outer key draws a Hash
      Left Join under a computed select list where PostgreSQL hashes the
      preserved side.** `explain (costs off) select m.b || ':' || m2.b
      from m left join m m2 on m.a = m2.a and m.b < m2.b where m.a = 3 and
      m.b > 'v97'` (`m` analysed, 1000 rows, ten keys) is a `Hash Right
      Join` on a private PostgreSQL 15.20 cluster, `Seq Scan on m m2`
      (`Filter: (a = 3)`) probing a Hash of `m`; here a `Hash Left Join`
      with `m` outer and no filter on `m2`'s scan. With `select m.b, m2.b`
      the plan is PostgreSQL's. Found while working RP-1598.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a fixed outer key under a computed select list hashes the preserved side]
      Backlog-ID: RP-2029

- [ ] **`pg_get_expr` of an integer column's DEFAULT past `int4`'s range
      prints a bare number.** `create table ty (a int default 5000000000)`
      prints `'5000000000'::bigint` on PostgreSQL 15.20 (`make_const` types
      the literal `int8`, and the assignment coercion to `int4` is not
      printed) and `5000000000` here. The value does not fold into the
      column's type, so this server keeps it as an EXPRESSION default
      (`default_expr`), which `pg_attrdef` prints as stored; RP-1599's
      `const_default_sql` covers only defaults that folded. An INSERT
      taking it is `integer out of range` on both. Found while working
      RP-1599.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an integer column default past int4 prints as a bigint]
      Backlog-ID: RP-2031

- [ ] **A join that probes a primary key is unpriced beside a second
      equality, and through a Memoize.** RP-1317 draws the `Nested Loop
      Left Join` into `k_pkey` for one column equality, and since
      RP-1615's first part beside a join filter, an `IS NULL` test above
      it, on an expression key and under a LIMIT (an inner join's too).
      With `e`, `k` analysed (1000 rows) and `where e.a < 3`, a private
      PostgreSQL 15.20 cluster draws the same loop, `Index Cond: (a =
      e.a)`, for `on e.a = k.a and e.b = k.b` with `Filter: (e.b = b)`;
      here a LEFT join prints every cost zero and an inner join a priced
      `Hash Join` on both clauses (`cost=17.53..40.04`), where PostgreSQL
      draws the loop at `cost=0.28..34.11`. `m left join big on m.a =
      big.a` (1000 rows of ten keys, a 20,000-row primary key) is there
      the loop into a Memoize, `Cache Mode: logical`; an inner join's
      too, under a LIMIT as well. `hash_join_of_with` weighs
      `unique_key_other_paths` only on one clause (`unique_key` is
      false when `more` holds another, and a LEFT join with `more`
      returns at its first test); `unique_key_other_paths` answers no
      drawn loop for a memoized one (`param_loop`), since
      `price_param_nest_loop` would need the Memoize's costs and the
      scan's read columns (`MemoInfo::read`, which EXPLAIN ANALYZE
      sizes the cache from), and `move_param_conds` prints every Cache
      Mode `binary` (a hashable `=` alone is `logical`,
      `paraminfo_get_equal_hashops`). Found while working RP-1317. `r`
      (30 rows, keys `g % 9`, every sixth NULL) `left join k on r.a =
      k.a`, reading `k.b`, is there the loop into a `Memoize` of `k_pkey`,
      here a `Merge Right Join`, whose order its rows follow since RP-1617
      (`r`'s scan order there).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index beside a second equality], tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index through a memoize]
      Backlog-ID: RP-1615

- [ ] **EXPLAIN ANALYZE of a nested loop into a primary key prints no
      actuals below the loop beside a join filter, on an expression key,
      or for a RIGHT join.** With `e`, `k` analysed and `where e.a < 3`,
      `explain (analyze, costs off, timing off, summary off) select e.b,
      k.b from e left join k on e.a = k.a and k.b <> e.b where e.a < 3`
      is on a private PostgreSQL 15.20 cluster the loop with `Seq Scan
      on e (actual rows=2 loops=1)`, `Rows Removed by Filter: 998`, and
      `Index Scan using k_pkey on k (actual rows=0 loops=2)`, `Rows
      Removed by Filter: 1`; here only the loop's own line has actuals.
      So for `on e.a + 1 = k.a` (`Index Scan ... (actual rows=1
      loops=2)`) and for `k right join e on e.a = k.a`. The plain LEFT
      join's loop is counted. Found while working RP-1615.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a left join probing the nullable index beside a join filter], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a left join probing the nullable index by an expression], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a right join probing the nullable index]
      Backlog-ID: RP-2032

- [ ] **EXPLAIN VERBOSE of a nested loop into a primary key prints no
      Output lists on an expression key, and stays an unpriced hash join
      under a LIMIT.** `explain (verbose) select e.b, k.b from e left join
      k on e.a + 1 = k.a where e.a < 3` is the priced loop here, but
      without PostgreSQL 15.20's `Output: e.b, k.b`, `Output: e.a, e.b`,
      `Output: k.a, k.b`, schema-qualified relations and `Index Cond:
      (k.a = (e.a + 1))`. With `limit 1` VERBOSE prints an unpriced `Hash
      Left Join` under the Limit where PostgreSQL prints the loop at
      `cost=0.28..34.10` under `Limit (cost=0.28..17.19 ...)`; plain
      EXPLAIN draws that loop since RP-1615's first part. Found while
      working RP-1615.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a left join probing the nullable index by an expression], tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a left join probing the nullable index under a limit]
      Backlog-ID: RP-2033

- [ ] **EXPLAIN ANALYZE of a LEFT join's loop over a bitmap probe prints
      no actuals below the loop.** Over `ix (a int, b text)` of 1000 rows,
      `a` each of 0 to 99 ten times, `ix_a` on `a`, analysed, `explain
      (analyze, costs off, timing off, summary off) select e.b, ix.b from
      e left join ix on e.a = ix.a where e.a < 2` is on a private
      PostgreSQL 15.20 cluster `Seq Scan on e (actual rows=1 loops=1)`,
      `Rows Removed by Filter: 999`, `Bitmap Heap Scan on ix (actual
      rows=10 loops=1)` with `Heap Blocks: exact=5`, and `Bitmap Index Scan
      on ix_a (actual rows=10 loops=1)`; here only the loop's own line has
      actuals. `analyze_param_nest_loop` counts an inner Index Scan only:
      the bitmap's needs its heap pages over every loop. Found while
      working RP-1616.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a left join probing a repeated index by a bitmap]
      Backlog-ID: RP-2034

- [ ] **An inner join into a non-unique index is priced as a hash join
      where PostgreSQL probes the index by a bitmap.** With `ix` as in the
      item above, `explain select e.b, ix.b from e join ix on e.a = ix.a
      where e.b is null` prints a priced `Hash Join (cost=15.01..34.77
      ...)`; a private PostgreSQL 15.20 cluster prints `Nested Loop
      (cost=4.35..25.58 rows=1 width=7)` over `e` and a `Bitmap Heap Scan
      on ix`, `Recheck Cond: (a = e.a)` (the class's clause, inner member
      first, not the ON as written), its `Bitmap Index Scan on ix_a` with
      `Index Cond: (a = e.a)`. `hash_join_of_with` weighs the probes of an
      inner join only where a key is unique (`unique_key`); a LEFT join's
      nullable side is weighed since RP-1616. Found while working RP-1616.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an inner join probing a repeated index by a bitmap]
      Backlog-ID: RP-2035

- [ ] **A LEFT join of a few preserved rows into a non-unique index is a
      Merge Right Join through the index where PostgreSQL hashes them.**
      `r` holds 30 rows, keys `g % 9` with every sixth NULL, analysed;
      `ix` as in RP-2034. `explain select r.b from r left join ix on r.a =
      ix.a where r.a < 2` is on a private PostgreSQL 15.20 cluster a `Hash
      Right Join (cost=1.45..25.45 rows=50 width=3)` over `Seq Scan on ix`
      and a Hash of `r`; here a `Merge Right Join (cost=1.73..7.64 rows=50
      width=3)` over `Index Only Scan using ix_a on ix (cost=0.28..55.11
      ...)` and a Sort of `r`. It drew the Hash Right Join before RP-1616
      weighed `ix_a`'s paths for a LEFT join's nullable side, which prices
      this merge at under a third of the hash join; PostgreSQL keeps the
      hash join, so its merge path is not that cheap. The rows follow the
      drawn plan (RP-1617), so they come in the merge's order, not
      PostgreSQL's (each `ix` row probing `r`'s hashed rows newest first).
      `select r.b from r left join ix on r.a = ix.a` is there a `Nested
      Loop Left Join` into a `Memoize` of the `ix_a` index scan, here a
      Merge Right Join too. Found while working RP-1617.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join of few preserved rows into a repeated index hashes them], tests/backlog/test_rp_explain_costs.py::test_plan[rows of a hash right join probe the preserved side newest first]
      Backlog-ID: RP-2039

- [ ] **A chain whose class a WHERE constant fixes stays Hash Joins beside
      a further equality a hash join wins, or one its class shares.** Beside
      an equality of another class (`process_equivalence`) the plan is a
      costed choice. Where each filtered scan returns one row it is
      PostgreSQL's Nested Loops since 2026-12-01: no hash or merge join is
      cheaper and every loop order costs the same, so the first one tried,
      the written one, is kept (`chain_class_constant`,
      `ChainConstant::join_where`). Left, all on a private PostgreSQL 15.20
      cluster (`e`, `k` analysed, 1000 rows; `d` 500 rows a key, `d5` 10):
      (1) over more rows the join on the clause can win: `select d.b from
      d5 d, d5 d2, k where d.a = d2.a and k.a = d.a and d.a = 1 and d.b =
      lower(d2.b)` is a Hash Join on `(d.b = lower(d2.b))` under the Nested
      Loop to `k`; `from d, k, k k2 ... d.b = lower(k.b)` hashes too, but
      under a loop whose outer is `k2`; over `d, d d2, k` a Merge Join
      sorts both sides. This needs a search of the chain's join orders that
      prices hash and merge joins on the clause (RP-1059 (5)), and a
      drawing of the order it picks.
      (2) two equalities of one member are one class, which restricts a
      scan (`lower(e.b) = k.b and upper(e.b) = k.b`: `e`'s `Filter` gains
      `(lower(b) = upper(b))`) and picks its best pair of members for each
      join.
      (3) a constant in the other class, or in an expression of the fixed
      one (`e.a = k.a + 0`), restricts each member's scan and leaves no
      join clause (`e.b = lower(k.b) and e.b = 'v3'`).
      (4) the same equality in an ON (`join k on e.a = k.a and e.b =
      lower(k.b)`).
      Declined too, with no gap test: an operand an index could hold, whose
      parameterized scan is not weighed; `=` over two types other than the
      integers or the floats, or of a type not listed in
      `mergejoinable_pair`; a volatile operand (a clause as written, no
      class); and `= true` (`simplify_boolean_equality`).
      Found while working RP-1153.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain whose expression equality hashes], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain hashed below its first table], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain whose equalities share a member], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain whose equality's member is fixed], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain with an expression equality in its on]
      Backlog-ID: RP-1316

- [ ] **Some three-table comma joins are still drawn, and run, in the
      FROM list's order.** Since 2026-12-01 `listed_tables`
      (`join_search.rs`) gives the three-table search a FROM list's WHERE
      equalities beside the ONs', for inner joins each on one column
      equality. It declines, and EXPLAIN prints a Hash Join with its
      equality as a `Join Filter` and no `Hash Cond`, where a private
      PostgreSQL 15.20 cluster searches (setup in the gap tests):
      (1) beside an outer join (`e left join k on e.a = k.a, s where s.a =
      e.a`: PostgreSQL joins `e` and `s` first, under a Nested Loop Left
      Join), where `join_is_legal` limits the orders and a strict WHERE
      can reduce the join;
      (2) beside an ON that holds more than its equality (`on e.a = k.a
      and e.b <> k.b`), whose filter is not placed with the WHERE's;
      (3) with two clauses between two tables (`k2.a = e.a and k2.b =
      k.b` over `e join k on e.a = k.a`): a join takes one clause;
      (4) with a table no clause joins (`from e, s, f where e.a = s.a and
      f.a < 3 and s.c = 1`): no clauseless join is weighed, and the inner
      side's Materialize is not drawn. Over tables never analysed its rows
      come out in another order too.
      A filter beside a nested loop is searched and run, but drawn as
      written. (An OR arm comparing an analysed column with a constant is
      `var_eq_const` over its statistics since 2026-12-05.)
      Found while working RP-1322.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a comma item beside a left join is searched], tests/backlog/test_rp_explain_costs.py::test_plan[a comma item beside an on filter is searched], tests/backlog/test_rp_explain_costs.py::test_plan[a comma item joined on two columns is searched], tests/backlog/test_rp_explain_costs.py::test_plan[a comma item no clause joins is materialized]
      Backlog-ID: RP-1671

- [ ] **A three-table comma join with a WHERE conjunct over all three
      tables is planned, and run, in another order.** `three_table_plan`
      (`join_search.rs`) places a join filter on the pair that holds its
      tables, and one over all three on no pair (its cost and selectivity
      are not charged to the top join either), and the search then picks
      another pair than PostgreSQL. `select f.a, e.a, s.a from f, e, s
      where e.a = s.a and f.a = e.a and (f.c < s.c or e.b = 'v3')` over
      the gap test's analysed tables: a private PostgreSQL 15.20 cluster
      hashes `e` joined to `s` under a Hash Join of `f` on `(f.a = e.a)`;
      this server joins `f` and `s` first under `e`, and its rows come
      out in that order. Found while working RP-1671.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join's filter over all three tables is searched]
      Backlog-ID: RP-2038

- [ ] **A class-constant join is still unpriced under a small LIMIT, where
      an index holds a further ON equality's column, where two equalities
      share a member, and beside a third table.**
      Since 2026-12-01 each ON equality a WHERE constant fixes is a filter
      on both scans, wherever the ON writes it, and the others are the
      join's clauses: the Nested Loop, or the hash or merge join on them
      where that is cheaper, under an ORDER BY of a join key (with a LIMIT
      too), a plain Aggregate and VERBOSE (`PgHandler::class_join`,
      `class_join_order`, `explain::draw_class_join`). Still an unpriced
      `Hash Join` on every ON equality, where a private PostgreSQL 15.20
      cluster (the gap tests' tables, analysed) prints otherwise:
      (1) with no ORDER BY, a LIMIT smaller than the join's rows picks the
      path by its fraction (`get_cheapest_fractional_path`), over paths
      kept for their startup cost (`consider_startup`). `select d1.b from
      d1 join d2 on d1.a = d2.a and d1.b = d2.b where d1.a = 1 limit 5`
      keeps the Hash Join on `(d1.b = d2.b)`, and with the first equality
      alone it is a Nested Loop over a Materialize. The Limit's lift
      (`limit_lifted`) leaves such a plan as it was.
      (2) an index that holds a further equality's column gives a presorted
      merge input or a parameterized scan, which `class_join` does not
      weigh, so it declines (`no_further_index`): `pk join e5 on pk.a =
      e5.a and pk.b = e5.c where pk.a = 3`, the primary key `(a, b)`, is a
      Merge Join reading `pk_pkey` in order, and `e join k on e.a = k.a and
      e.b = k.b where e.b = 'v3'` is a Hash Join on `(e.a = k.a)`.
      (3) equalities that share a member are one class: `e5.a = k5.a and
      e5.c = k5.c and e5.c = k5.a where e5.a = 3` is a Nested Loop of two
      scans filtered `((c = 3) AND (a = 3))` (`joined_class_sides`
      declines a repeated column).
      (4) the pair beside a third table, `from e join k on e.a = k.a and
      e.b = k.b, d1 where e.a = 3 and d1.b = 5`: only a two-table join is
      drawn this way. Found while working RP-1138.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a class constant hash join under a small limit], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant nested loop under a small limit], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join merges through an index on its further key], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join hashes beside an index on its further key], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join whose equalities share a member], tests/backlog/test_rp_explain_costs.py::test_plan[a class constant join beside a third table]
      Backlog-ID: RP-1320

- [ ] **A join to a security barrier view is planned with its table in
      place only for some shapes.** Since RP-1326 and RP-1703's first part
      `barrier_join_of` (`barrier_view.rs`) takes an inner, LEFT, RIGHT or
      FULL join (`ON` or `USING` one column) of one table and the view on
      one equality of columns of one type, under an ORDER BY or not, its
      select list expressions of the two's columns, an ON qual of a view
      the join null-extends and an inner join's WHERE on the view each
      pushed into it where its operator is leakproof (`subquery_push_qual`;
      a comparison with a constant of the column's type). Any other query
      keeps the plan it had: mostly unpriced, over a Subquery Scan that
      PostgreSQL removes or a scan named `k kvs`. A private PostgreSQL
      15.20 cluster's plans are in the gap tests: (1) a third table; (2) a
      LIMIT or an aggregate above the join (`count(*)` over a LEFT join
      on `b` is a Merge Left Join over a Sort of the Subquery Scan); (3)
      an expression in the select list, accepted but only priced as RP-2041
      prices one; (4) a WHERE constant on a LEFT join's preserved key,
      which `reconsider_outer_join_clauses` gives the view as `Index Cond:
      (a = 3)` under a Nested Loop Left Join, accepted but only priced
      where `barrier_join_priced` prices a hash join; (5) VERBOSE's lists
      of an unread column (`k.a, NULL::text`) and of a Subquery Scan kept
      (`Output: sv.c, sv.a`), where the server draws the statement as
      written instead; (6) a FULL join to a view with a WHERE of its own,
      which the pull-up leaves as a scan filter. A `=` on the key in the
      view's own WHERE, a WHERE on the view where an outer join
      null-extends it and ANALYZE (which runs the statement as written)
      are left too. Found while working RP-1326.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over a join to a security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[a constant on the key joined to a security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[an expression over a joined security barrier view], tests/backlog/test_rp_explain_costs.py::test_plan[a security barrier view beside a third table], tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a security barrier view's unread column], tests/backlog/test_rp_explain_costs.py::test_plan[verbose of a security barrier view's kept subquery scan], tests/backlog/test_rp_explain_costs.py::test_plan[a full join to a filtered security barrier view]
      Backlog-ID: RP-1703

- [ ] **A join with an expression in its select list is unpriced.**
      `explain select e.b, k.a + 1 from e left join k on k.a = e.a` (both
      1000 analysed rows) prints `cost=0.00..0.00 rows=0 width=0` on
      every node; a private PostgreSQL 15.20 cluster prints `Hash Left
      Join  (cost=27.50..47.64 rows=1000 width=7)`, 2.50 above the same
      join selecting `k.a`: the `+` is charged `cpu_operator_cost` a row
      (`cost_qual_eval` of the target list) and its result is an `int4`
      of the output's width. `joined_sides_of` (`scan_estimate.rs`)
      prices a constant in the select list and leaves any other computed
      entry unpriced. RP-1703's expression over a joined security barrier
      view waits on it, as does the inner join an EXISTS over a unique
      inner side is drawn as (RP-1746): `explain select a, a + 1 from e
      where exists (select 1 from k where k.a = e.a)`. Found while
      working RP-1703.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join with an expression output is priced]
      Backlog-ID: RP-2041

- [ ] **A security barrier view read alone under a qual it does not
      push, or reading a column twice, is unpriced.** `explain select *
      from kvs where b like 'v1%'` (`kvs` the view `select * from k`
      marked `security_barrier`) and `explain select a, a from kvs` print
      an unpriced `Subquery Scan on kvs` over `Seq Scan on k`; a private
      PostgreSQL 15.20 cluster prints `Subquery Scan on kvs
      (cost=0.00..27.50 rows=5 width=7)` with `Filter: (kvs.b ~~
      'v1%'::text)` over `Seq Scan on k  (cost=0.00..15.00 rows=1000
      width=7)` -- `~~` is not leakproof, so `subquery_push_qual` leaves
      it above the subquery, priced without the table's statistics -- and
      `Subquery Scan on kvs  (cost=0.00..25.00 rows=1000 width=8)` over a
      scan 36 wide. `barrier_read_of` (RP-1704) declines both, as it does
      any other select-list expression, ORDER BY, aggregate or LIMIT over
      the view. Found while working RP-1704.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a qual not pushed into a security barrier view is its subquery scan's filter], tests/backlog/test_rp_explain_costs.py::test_plan[a security barrier view's column read twice]
      Backlog-ID: RP-2042

- [ ] **EXPLAIN prints a parallel plan only for a two-table inner join.**
      An inner join of two tables on one equality of their columns weighs
      its partial paths as PostgreSQL does (RP-1706's first part, 2026-12-05):
      each side's partial sequential scan, both join orders' partial merge,
      nested loop, Parallel Hash and per-participant hash joins
      (`add_partial_path`), and the Gather over the cheapest against the
      serial plan. The rest is not modelled. `explain select big.b, w.b
      from big left join w on w.a = big.a` (20,000 analysed rows each, 600
      and 900 bytes of text) prints an unpriced `Hash Left Join`; a private
      PostgreSQL 15.20 cluster prints `Gather  (cost=5109.71..12168.69
      rows=20000 width=1508)` over a `Parallel Hash Left Join`. Where a
      side has a partial path, an anti join, a side read through an index
      or unique on its key, a join filter, a winning partial merge or
      nested loop and a side whose own Gather is its cheapest path are
      left unpriced too, as is a computed select list where the Gather
      would win. Partial paths under an aggregate (`Finalize Aggregate`),
      a Sort, a LIMIT or a DISTINCT (`Gather Merge`), a single table's
      Gather, joins of more tables, and EXPLAIN ANALYZE (`Workers
      Launched`, each worker's loops) still print the serial plan. Found
      while working RP-1326.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join of two large tables is parallel]
      Backlog-ID: RP-1706

- [ ] **A join to a dummy relation is unpriced in EXPLAIN.** `explain
      select e.b, s.b from e left join (select * from k where false) s on
      s.a = e.a` prints zeros on every node; a private PostgreSQL 15.20
      cluster prints `Hash Left Join  (cost=0.00..17.64 rows=1000
      width=3)` over `Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)`
      and a Hash and a `Result` of `(cost=0.00..0.00 rows=0 width=0)`, and
      the same numbers for the FULL join to `(select a as x from k where
      false)`. The dummy relation's zero rows go through
      `initial_cost_hashjoin` and `final_cost_hashjoin` (an inner-unique
      join, its semijoin factors from the key's statistics), and its
      columns add nothing to the join's width: `set_dummy_rel_pathlist`
      never sizes them. RP-1730 made the side dummy; the two-table hash
      estimate refuses its `false` filter, and the path search
      (hash, merge, nested loop) over an inner side of no rows is not
      modelled. Found while working RP-1730.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a subquery of no rows is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a full join to a subquery of no rows is priced]
      Backlog-ID: RP-2048

- [ ] **EXPLAIN joins a table to a dummy join side's column.** `explain
      (costs off) select e.b, s.b, u.b from e left join (select * from k
      where false) s on s.a = e.a left join u on u.a = s.a` prints a Hash
      Left Join on `(a = u.a)` over the dummy side's join and a `Seq Scan
      on u`; a private PostgreSQL 15.20 cluster prints one Hash Left Join
      on `(e.a = a)` over `Seq Scan on e` and a Hash of a `Result` with
      `One-Time Filter: false`, and no scan of `u`: the second ON is strict
      in the dummy side, so the joins reassociate (`make_outerjoininfo`'s
      identity 3), `k` left join `u` has a dummy preserved side and is dummy
      (`populate_joinrel_with_paths`), and `e` joins that. The rows are
      right. Found while working RP-1730.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join over a left join to a subquery of no rows]
      Backlog-ID: RP-2049

- [ ] **A Sort over a CTE Scan keys an output computed from a column
      by the column.** `explain (costs off) with c as materialized
      (select a, b from k) select a::text from c order by a` prints `Sort
      Key: c.a`; PostgreSQL (15.20) prints `Sort Key: ((c.a)::text)`: the
      ORDER BY names the output column `a`, the cast, so the Sort is by
      that expression (the rows already come back in its text order, `1`,
      `10`, `100`). A table's scan prints `((a)::text)` already. The
      keys over a CTE Scan are qualified from the field the key reads
      (RP-1331, `qualify_keys_by_scan`), not from the output it sorts; the
      Sort and its scan are left unpriced (RP-1735 prices a Sort of plain
      columns). Found while working RP-1735.
      Verify: tests/backlog/test_rp_cte_scan.py::test_a_sort_over_a_cte_scan_keys_a_computed_output_by_its_expression
      Backlog-ID: RP-2051

- [ ] **An ORDER BY key a WHERE constant fixes still sorts a CTE Scan.**
      `explain with c as materialized (select a, b from k) select a from
      c where a = 1 order by a` prints a `Sort` over the `CTE Scan on c`;
      PostgreSQL (15.20) prints the scan alone, `CTE Scan on c
      (cost=15.00..37.50 rows=5 width=4)`: `a = 1` puts the constant in
      the key's equivalence class, so its pathkey is redundant
      (`pathkey_is_redundant`). With another key, `where b = 'x' order by
      b, a` prints `Sort Key: c.b, c.a` for PostgreSQL's `Sort Key: c.a`,
      and under a LIMIT the Limit is over a Sort PostgreSQL does not
      draw. A table's scan drops such keys already (RP-1348, the
      `order_keys_fixed` branch of the explain path, which also records
      them for VERBOSE's Sort Key); the CTE Scan's Sort is drawn as
      written, and priced over the keys as written (RP-1735). Found while
      working RP-1735.
      Verify: tests/backlog/test_rp_cte_scan.py::test_a_where_constant_fixing_a_cte_scans_order_by_key_drops_it
      Backlog-ID: RP-2050

- [ ] **A join of CTE Scans with no join clause is unpriced.** `explain
      with c as materialized (select a from k), d as materialized (select
      b from e) select * from c, d` prints zeros on the `Nested Loop` and
      both `CTE Scan`s; PostgreSQL (a private 15.20 cluster) prints `Nested
      Loop  (cost=30.00..20060.00 rows=1000000 width=36)` over `CTE Scan on
      c  (cost=0.00..20.00 rows=1000 width=4)` and `CTE Scan on d
      (cost=0.00..20.00 rows=1000 width=32)`: `initial_cost_nestloop` with
      the inner side rescanned at `cost_rescan`'s price for a CteScan (its
      tuplestore re-read, a `cpu_tuple_cost` a row). RP-1330's
      `cte_join_estimate` prices only a join on one column equality. Found
      while working RP-1736.
      Verify: tests/backlog/test_rp_cte_scan.py::test_a_cross_join_of_cte_scans_is_priced
      Backlog-ID: RP-2052

- [ ] **EXPLAIN draws no semi join over a sublink reading the query's
      own table or a CTE.** `explain (costs off) select * from e where a
      in (select a from e where a < 5)` prints `Seq Scan on e` with
      `Filter: (...)`; PostgreSQL (a private 15.20 cluster) prints `Hash
      Semi Join` on `(e.a = e_1.a)` over `Seq Scan on e` and a Hash of
      `Seq Scan on e e_1` filtered `(a < 5)`. `select * from k where a in
      (select a from k)` is PostgreSQL's `Hash Join` on `(k.a = k_1.a)`,
      and `with c as materialized (select a from k) select * from e where
      a in (select a from c)` its `Hash Join` on `(e.a = c.a)` over a
      `HashAggregate` of `CTE Scan on c` (`Group Key: c.a`). The same
      sublink over another table (`e` reading `k`) is drawn. Found while
      working RP-1737.
      Verify: tests/backlog/test_rp_found_rp1737.py::test_a_sublink_over_its_own_table_or_a_cte_is_a_semi_join
      Backlog-ID: RP-2053

- [ ] **A three-way join over two CTE Scans is unpriced, and joined in
      its written order.** `explain with c as materialized (select a, b
      from k), d as materialized (select a, b from k) select c.b, k.b, d.b
      from c join k on c.a = k.a join d on d.a = k.a` prints zeros on every
      node above the CTEs' plans and joins `(c join k) join d`, `d`
      hashed; PostgreSQL (a private 15.20 cluster) prints `Hash Join
      (cost=92.64..126.39 rows=5000 width=67)` on `(c.a = k.a)`, `CTE Scan
      on c` outer over a Hash of `d`'s `Hash Join` to `k` on `(d.a =
      k.a)`. Found while working RP-1737.
      Verify: tests/backlog/test_rp_cte_scan.py::test_a_three_way_join_over_cte_scans_is_priced
      Backlog-ID: RP-2054

- [ ] **EXPLAIN VERBOSE of a plan with a CTE prints no Output and no
      schema.** `explain (costs off, verbose) with c as materialized
      (select a, b from k) select * from c` prints `CTE Scan on c` over
      `Seq Scan on k`; PostgreSQL (a private 15.20 cluster) prints `Output:
      c.a, c.b` on the CTE Scan, `Seq Scan on public.k` with `Output: k.a,
      k.b` in `CTE c`. A join over a CTE Scan loses every node's Output
      likewise; without a CTE (`select e.b, k.b from e join k on e.a =
      k.a`) they are printed. Found while working RP-1737.
      Verify: tests/backlog/test_rp_cte_scan.py::test_verbose_with_a_cte_prints_its_outputs
      Backlog-ID: RP-2055

- [ ] **A join of a CTE Scan and an analysed table is unpriced, and runs
      in its written order.** `explain with c as materialized (select a,
      b from k order by b desc, a) select x.a, e.b from e join c x on e.a
      = x.a` (`e` and `k` analysed, 1,000 rows each) prints zeros on every
      node, the CTE's own plan too, and the `Seq Scan on e` outer; PostgreSQL
      (a private 15.20 cluster) prints `Hash Join  (cost=94.83..128.58
      rows=1000 width=7)` with the `CTE Scan on c x` outer and `e` hashed,
      and returns the rows in the CTE's order (9, 19, 29, ...), where this
      server returns `e`'s (1, 2, 3, ...). `cte_join_estimate` and
      `cte_join_select_estimate` price a table's side with `hash_side`,
      which declines an analysed table, so neither EXPLAIN nor the executor
      (`cte_general_join_method`, `cte_narrow_join_method`, RP-1738) has a
      pick. Found while working RP-1738. The same under an ORDER BY of the
      table's column: `with c as materialized (select * from k order by b)
      select * from k, c where k.a = c.a order by k.b` hashes the CTE Scan
      and prints zeros; PostgreSQL's is `Sort  (cost=167.29..169.79
      rows=1000 width=43)` over `Hash Join  (cost=27.50..50.14 rows=1000
      width=43)` on `(c.a = k.a)`, `CTE Scan on c` outer and `k` hashed
      (seen while working RP-1737).
      Verify: tests/backlog/test_rp_cte_scan.py::test_a_join_of_a_cte_scan_and_an_analysed_table_is_priced, tests/backlog/test_rp_cte_scan.py::test_a_join_of_a_cte_scan_and_an_analysed_table_returns_the_plans_rows
      Backlog-ID: RP-2056

- [ ] **A join with a filtered CTE Scan for a side is unpriced, and drawn
      as written.** `explain with c as materialized (select a, b from k
      order by b, a) select x.b, y.b from c x, c y where x.b = y.b and x.a
      < 3` prints zeros on the join and both scans, `c x` (with its `Filter:
      (a < 3)`) outer; PostgreSQL (a private 15.20 cluster) prints `Hash
      Join  (cost=93.99..174.39 rows=1665 width=64)`, `Hash Cond: (y.b =
      x.b)`, `CTE Scan on c y` outer and the filtered `c x` hashed (`rows=333`,
      `DEFAULT_INEQ_SEL` of a CTE's column). `cte_join_estimate` takes only a
      join whose WHERE is its one join clause, so a side's own conjunct
      leaves it unpriced, and the executor runs it as written. Found while
      working RP-1738.
      Verify: tests/backlog/test_rp_cte_scan.py::test_a_join_with_a_filtered_cte_scan_side_is_priced
      Backlog-ID: RP-2057

- [ ] **EXPLAIN ANALYZE draws no InitPlan for a qual's scalar subquery,
      and refuses the statement when a row reaches it.** `explain
      (analyze, costs off, timing off, summary off) select a from e where
      a = (select 1)` answers 0A000 `SubLink is not supported yet`, as
      does `select a, (select 1) as x from e where b = (select
      'v3'::text) and a < 30`; `... where a < 0 and a = (select 1)` prints
      `Filter: ((a < 0) AND (a = ( SELECT 1)))` and no InitPlan.
      PostgreSQL (a private 15.20 cluster) draws the plan EXPLAIN does
      without ANALYZE (RP-440) with its counts: `Filter: (a = $0)` and
      `InitPlan 1 (returns $0)` over `Result (actual rows=1 loops=1)`,
      `Result (never executed)` where the AND's first arm rejected every
      row before the parameter was read. `plan_explain` skips
      `initplan::init_plans_of` under ANALYZE; drawing it needs the
      statement run as written (`ExplainOptions::analyzed`, as RP-1742
      does for the select list's, which stays unset beside a qual's
      sublink) and when the qual first reads the parameter
      (`ExecSetParamPlan`), which an AND's earlier arm can prevent. Found
      while working RP-1742.
      Verify: tests/backlog/test_rp_target_initplans.py::test_analyze_draws_a_quals_initplan
      Backlog-ID: RP-2059

- [ ] **EXPLAIN ANALYZE of a function scan whose WHERE reads a subquery
      answers 0A000.** `explain (costs off, analyze, timing off, summary
      off) select * from generate_series(1,3) g where g = (select 2)`
      answers `SubLink is not supported yet`; PostgreSQL 15.20 draws the
      `Function Scan` with `Filter: (g = $0)`, `Rows Removed by Filter: 2`
      and `InitPlan 1 (returns $0)` over a `Result (actual rows=1
      loops=1)`. Without ANALYZE it is drawn (`initplan::lift_targets`);
      under ANALYZE when the InitPlan first runs -- at the scan's first
      row, never for an empty one -- is not modelled, so the lift is
      declined there. Found while working RP-303.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_function_scan_initplan_under_analyze
      Backlog-ID: RP-2131

- [ ] **EXPLAIN of a FROM function answered at plan time prints no
      Filter, priced at zeros.** `explain (costs off) select * from
      unnest(array[1,2]) u where u = 2` prints `Function Scan on unnest u`
      alone, and `jsonb_array_elements('[1,2]') j where j::text = '1'`
      likewise; PostgreSQL 15.20 prints `Filter: (u = 2)` and `Filter:
      ((value)::text = '1'::text)`. Even with no WHERE, `explain select *
      from unnest(array[1,2]) u` is `(cost=0.00..0.00 rows=0 width=0)`
      where PostgreSQL prints `(cost=0.00..0.02 rows=2 width=4)`: the
      function's rows are a VALUES list under a Subquery Scan renamed to
      the Function Scan (RP-475, `explain::attach_function_scan`), whose
      filter and estimate are not carried over. Found while working
      RP-2131.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_function_answered_at_plan_time_draws_its_filter
      Backlog-ID: RP-2137

- [ ] **EXPLAIN puts a WHERE that reads no column in the scan's Filter,
      not a gating Result.** `explain (costs off) select * from
      generate_series(1,3) g where now() is not null` prints `Filter:
      (now() IS NOT NULL)` on the Function Scan, and `where exists (select
      1)` `Filter: $0`; PostgreSQL 15.20 draws a `Result` with `One-Time
      Filter:` over the scan (`create_gating_plan` for a pseudo-constant
      qual), the InitPlan under the Result. The same holds over a table:
      `select * from n where now() is not null` is `Result` over `Seq Scan
      on n` there. With no FROM, `explain select 1 where now() is not null`
      prints the `Result` with no `One-Time Filter` at all, where
      PostgreSQL prints `One-Time Filter: (now() IS NOT NULL)`:
      `one_time_qual_cost` has no price for it, and an unpriced qual is
      dropped. Found while working RP-2131.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_qual_reading_no_column_gates_the_scan
      Backlog-ID: RP-2138

- [ ] **EXPLAIN sorts a function scan by a column its WHERE equates with a
      constant.** `explain (costs off) select * from generate_series(1,3) g
      where g = 2 order by g desc` prints a `Sort` over the scan, as does
      `g = (select 2)`; PostgreSQL 15.20 prints the scan alone: the
      constant (or the InitPlan's Param) is in `g`'s equivalence class, so
      the pathkey is redundant (`pathkey_is_redundant`). RP-1747 made a
      table's constant key redundant, and RP-2094 is a table's InitPlan.
      Found while working RP-2131.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_function_column_equated_with_a_constant_sorts_nothing
      Backlog-ID: RP-2139

- [ ] **EXPLAIN of a plain aggregate under an ORDER BY reads it through a
      Subquery Scan, unpriced.** `explain select count(*) order by 1` (or
      `from n order by 1`) draws the `Sort` over a `Subquery Scan on
      __agg`, every node zeros; PostgreSQL 15.20 prints `Sort
      (cost=0.03..0.04 rows=1 width=8)` with `Sort Key: (count(*))`
      straight over the `Aggregate`, `cost_sort` of its one row. The
      executor runs the ORDER BY over the aggregate as a FROM subquery; the
      `__agg` scan of a GROUP BY is RP-1992. A plain aggregate under a
      LIMIT or an OFFSET is priced since this item's first part. Found
      while working RP-2140.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_plain_aggregate_under_an_order_by_is_priced
      Backlog-ID: RP-2142

- [ ] **EXPLAIN VERBOSE of a `min` or `max` an index returns first is the
      plain Aggregate, unpriced.** `explain verbose select max(a) from k`
      (`k_pkey` on `a`) prints `Aggregate (cost=0.00..0.00 rows=0
      width=0)` with `Output: max(a)` over a zero `Seq Scan on public.k`;
      PostgreSQL 15.20 prints `preprocess_minmax_aggregates`' `Result
      (cost=0.32..0.33 rows=1 width=4)`, `Output: $0`, over `InitPlan 1
      (returns $0)`: a `Limit` with `Output: k.a` over `Index Only Scan
      Backward using k_pkey on public.k`, `Output: k.a`, `Index Cond: (k.a
      IS NOT NULL)`. Without VERBOSE the InitPlan form is drawn
      (RP-1494); under VERBOSE it is declined, since the drawing carries
      none of its nodes' `Output` lines or qualified names. A plain `min`,
      `max`, `sum` or `avg` over the cheapest scan is priced under VERBOSE
      since this item's first part. Found while working RP-2142.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a verbose max over an index is its initplan]
      Backlog-ID: RP-2145

- [ ] **EXPLAIN of an aggregate over a FROM function is unpriced in four
      shapes.** A plain aggregate over `generate_series` reads its Function
      Scan since this item's first part, where its WHERE is one
      `series_qual` prices. Left, against PostgreSQL 15.20:
      - `explain select count(*) from unnest(array[1,2])`: the Aggregate
        and `Function Scan on unnest` at zeros; there `(cost=0.03..0.04
        rows=1 width=8)` over `(cost=0.00..0.02 rows=2 width=0)`
        (RP-2137's VALUES list of a function answered at plan time);
      - grouped, `select g, count(*) from generate_series(1,3) g group by
        g`: a zero `HashAggregate` over `Subquery Scan on g` over
        `Function Scan on generate_series g_1`; there `HashAggregate
        (cost=0.05..0.08 rows=3 width=12)` over the Function Scan;
      - under VERBOSE, which `explain::series_aggregate` declines: there
        the scan is `Function Scan on pg_catalog.generate_series g` with
        `Output: g` and `Function Call: generate_series(1, 3)`;
      - a WHERE `series_qual` does not price (`g % 2 = 0`, `g::text =
        '3'`), read through two Subquery Scans; there `Aggregate
        (cost=0.15..0.17 ...)` over the filtered Function Scan.
      (`where false` there is a `Result` with `One-Time Filter: false`,
      RP-2138.) Found while working RP-2142.
      Verify: tests/backlog/test_rp_found_rp303.py::test_an_aggregate_over_a_function_reads_its_scan
      Backlog-ID: RP-2144

- [ ] **A GROUP BY of a table's primary key prints every other column
      the query names in its Group Key.** `explain (costs off) select a, b
      from k group by a` (`k_pkey` on `a`) prints `Group Key: a, b`, as
      does `select a, count(b) from k group by a`, where `b` is only an
      aggregate's argument; PostgreSQL 15.20 prints `Group Key: a` for
      both. RP-280 accepts a column functionally dependent on the grouped
      primary key by adding it to the GROUP BY
      (`secantus-pgplan/src/functional_grouping.rs`), which leaves the
      groups as they were but not the plan; PostgreSQL only checks the
      dependency (`check_functional_grouping`, recording the constraint in
      `query->constraintDeps`) and groups by the written key. The answers
      already match. Found while working RP-2146.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a primary key grouping keeps its written key under an aggregate], tests/backlog/test_rp_explain_costs.py::test_plan[a primary key grouping keeps its written key]
      Backlog-ID: RP-2147

- [ ] **EXPLAIN VERBOSE prints a select list's expression over an
      InitPlan's parameter as a folded NULL.** `explain (verbose, costs
      off) select 1 + (select 2)` prints `Output: NULL::integer`, and
      `select not (select true)` `Output: NULL::boolean`; PostgreSQL 15.20
      prints `Output: (1 + $0)` and `Output: (NOT $0)`. The lifted sublink
      is a typed NULL marking the parameter (`initplan::lift_targets`),
      which `ruleutils` prints as `$0` when it is the whole target, but a
      FROM-less select list is folded to its constant before VERBOSE prints
      it. Found while working RP-2131.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_select_list_initplan_is_drawn_verbose
      Backlog-ID: RP-2136

- [ ] **EXPLAIN draws a FROM-less subquery alone in FROM as a Subquery
      Scan unless it is a list of named, typed constants.** RP-2132 pulls
      up `(select 1 as a, 2 as b) s`, and a CTE read once that is one, as
      PostgreSQL's `pull_up_simple_subquery` does: a `Result`. Every other
      shape is a `Subquery Scan` over the subquery's plan, unpriced. On a
      private PostgreSQL 15.20 cluster, with costs off:
      - a LIMIT in it: `Limit` over `Result`;
      - `order by a`, a bare name of it: `Result`, the sort of one row
        dropped;
      - a set-returning function: `ProjectSet` over `Result`;
      - `(values (1,2)) s(a,b)`: `Result`;
      - the whole row, `select s`: `Result`;
      - `group by a`: `GroupAggregate`, `Group Key: 1`, over `Result`;
      - a CTE with column aliases, `with c(x) as (select 1)`: `Result`;
      - two of them, `(select 1 as a) s, (select 2 as b) t`: `Result`
        (here a `Nested Loop` of two Subquery Scans);
      - an untyped string literal, `(select 'x' as a) s`: `Result`.
      A WHERE of its own that folds to false makes the relation dummy:
      `Result (cost=0.00..0.00 rows=0 width=4)` with `One-Time Filter:
      false`, where a FROM-less query's own `where false` keeps `rows=1`;
      so RP-2132 leaves such a subquery as written. Beside
      `generate_series(1,2) g` PostgreSQL draws the same dummy `Result`;
      here `Function Scan` with `Filter: false`. A UNION ALL subquery is
      RP-2087's. The rows already match. Found while working RP-2132.
      Verify: tests/backlog/test_rp_found_rp303.py::test_a_from_less_subquery_of_another_shape_is_pulled_up
      Backlog-ID: RP-2134

- [ ] **EXPLAIN draws no InitPlan for a scalar subquery in a write, a
      VALUES list or a UNION's arm.** `explain (costs off) select (select
      1) union select 2`, `values ((select 1))`, `insert into e select 1,
      (select 'x'::text)` and `update e set b = (select 'x'::text)` each
      answer 0A000 `SubLink is not supported yet`, and `delete from e
      where a = (select 1)` prints `Filter: (a = ( SELECT 1))` with no
      InitPlan, unpriced. PostgreSQL (a private 15.20 cluster) draws each
      subquery's plan under `InitPlan 1 (returns $0)`: on the UNION arm's
      `Result`, not the top node (only a UNION ALL's arms are the
      statement's own, `flatten_simple_union_all`), its Sort Key `($0)`;
      on `Insert on e`, `Update on e` and `Delete on e`. A select list's
      InitPlan is drawn for any uncorrelated subquery (RP-1743 in part,
      `initplan::lift_targets`, its plan drawn by running its own EXPLAIN
      under `with_subplan_base`); these shapes need more. Each base shape
      is wrong on its own: `values (1)` draws `Values Scan on "*VALUES*"`
      where PostgreSQL draws a `Result`; `select 1 union select 2` an
      unpriced `Append` with no `Unique` and `Sort` over it; `insert into
      e select 1, 'x'::text` is unpriced (`modify_table_estimate` leaves
      `INSERT ... SELECT`). A DELETE's or UPDATE's filter and SET are BSON
      constants, so the parameter cannot stand in their plan as it does in
      a select list: the WHERE needs `init_plans_of` (RP-440) over a
      DELETE / UPDATE, and its scan priced as a comparison with an unknown
      value (`a > (select 5)` keeps a third of the rows, not the rows above
      5). Found while working RP-1332.
      Verify: tests/backlog/test_rp_target_initplans.py::test_an_initplan_of_another_shape_is_drawn
      Backlog-ID: RP-1743

- [ ] **EXPLAIN VERBOSE prints no Output on a UNION ALL's FROM-less
      arms.** `explain (verbose, costs off) select 1 union all select 2`
      prints `Append` over two bare `Result`s; PostgreSQL (15.20) prints
      `Output: 1` and `Output: 2` under them (`show_plan_tlist` skips only
      the Append's own list). The `Result`'s Output is filled where an
      EXPLAIN plans a FROM-less SELECT itself (RP-1744,
      `result_output` in `plan_explain_statement`); a set operation's arms
      are planned inside `plan_node` and get none. Found while working
      RP-1744.
      Verify: tests/backlog/test_rp_target_initplans.py::test_verbose_union_all_arms
      Backlog-ID: RP-2062

- [ ] **EXPLAIN draws no `Limit` over a FROM-less SELECT's `Result`.**
      `explain (costs off) select 1 limit 1` prints `Result` alone;
      PostgreSQL (15.20) prints `Limit` over it, and under VERBOSE
      `Output: 1` on both. The LIMIT is folded into the `SelectConstant`'s
      `where_true`, so the plan tree has no node for it. Found while
      working RP-1744.
      Verify: tests/backlog/test_rp_target_initplans.py::test_a_from_less_limit
      Backlog-ID: RP-2063

- [ ] **EXPLAIN VERBOSE of a FROM function names it bare, with no Output
      or Function Call.** `explain (verbose, costs off) select 1 from
      generate_series(1,2)` prints `Function Scan on generate_series`;
      PostgreSQL (15.20) prints `Function Scan on
      pg_catalog.generate_series` with `Output: 1` and `Function Call:
      generate_series(1, 2)`. Found while working RP-1744.
      Verify: tests/backlog/test_rp_target_initplans.py::test_verbose_function_scan
      Backlog-ID: RP-2064

- [ ] **EXPLAIN draws no SubPlan for a correlated scalar subquery in the
      select list.** `explain (costs off) select (select max(a) from k
      where k.a = e.a) from e` and `select a, (select b from k where k.a =
      e.a) from e` print the bare `Seq Scan on e`, unpriced. PostgreSQL (a
      private 15.20 cluster) draws `SubPlan 1` under the scan, the
      subquery's own plan with the outer column in its `Index Cond: (a =
      e.a)`; a `max()` is first an InitPlan of its own (`SubPlan 2` over a
      `Result` holding `InitPlan 1 (returns $1)`, a `Limit` over the index,
      `build_minmax_path`), and the scan's cost charges the SubPlan per
      row (`cost=0.00..8320.00`). `initplan::lifted` leaves a subquery
      that does not plan on its own, so the plan is drawn as the statement
      without it. Found while working RP-1743.
      Verify: tests/backlog/test_rp_target_initplans.py::test_a_correlated_select_list_subquery_is_a_subplan
      Backlog-ID: RP-2060

- [ ] **EXPLAIN of an ORDER BY a scalar subquery sorts by it.** `explain
      (costs off) select a from e order by (select 1)` prints `Sort` with
      `Sort Key: (( SELECT 1))` over the scan; PostgreSQL (a private 15.20
      cluster) makes the subquery an InitPlan and sorts nothing: the key is
      its output parameter, a pseudoconstant `make_pathkeys_for_sortclauses`
      drops, so it prints `Seq Scan on e` over `InitPlan 1 (returns $0)`.
      Only the select list's sublinks are lifted (`initplan::lift_targets`).
      Found while working RP-1743.
      Verify: tests/backlog/test_rp_target_initplans.py::test_an_order_by_a_scalar_subquery_is_an_initplan
      Backlog-ID: RP-2061

- [ ] **EXPLAIN keeps a Sort for a constant key under WITH TIES.**
      `explain (costs off) select a, 1 as x from e order by x fetch first 1
      rows with ties` prints `Limit` over `Sort` with `Sort Key: (1)`;
      PostgreSQL (a private 15.20 cluster) prints `Limit` over `Seq Scan
      on e`: the constant's pathkey is dropped (RP-1747) while the Limit
      still compares rows by the key for ties. The planner keeps the key
      under WITH TIES because the executor's tie test reads the ORDER BY;
      dropping it needs the tie test to read the sort clause on its own.
      The rows already match. Found while working RP-1747.
      Verify: tests/backlog/test_rp_found_rp1747.py::test_with_ties_over_a_constant_key_sorts_nothing
      Backlog-ID: RP-2071

- [ ] **EXPLAIN draws a DISTINCT ordered by a constant as Unique over a
      Sort.** `explain (costs off) select distinct a, 1 as x from e order
      by x` prints `Unique` over `Sort` with `Sort Key: (1), a`; PostgreSQL
      (a private 15.20 cluster) prints `HashAggregate` with `Group Key: 1,
      a` over `Seq Scan on e`: with the constant's pathkey dropped
      (RP-1747) no order is asked for, so the hashed path wins. The planner
      keeps the key under a DISTINCT. Found while working RP-1747.
      Verify: tests/backlog/test_rp_found_rp1747.py::test_a_distinct_ordered_by_a_constant_is_a_hashaggregate
      Backlog-ID: RP-2072

- [ ] **EXPLAIN numbers a select-list InitPlan's own min/max InitPlan
      twice.** `explain (costs off) select a, (select max(a) from k) as x
      from e` prints `InitPlan 1 (returns $0)` over a `Result` holding
      another `InitPlan 1 (returns $0)`; PostgreSQL (a private 15.20
      cluster) numbers the outer one `InitPlan 2 (returns $1)`: the
      `build_minmax_path` InitPlan inside is planned first. Found while
      working RP-1747.
      Verify: tests/backlog/test_rp_found_rp1747.py::test_a_select_list_minmax_initplan_is_numbered_after_its_own
      Backlog-ID: RP-2073

- [ ] **EXPLAIN sorts by a column a WHERE equates with an InitPlan's
      output.** `explain (costs off) select a from e where a = (select 1)
      order by a limit 2` prints a `Sort` by `e.a` under the Limit;
      PostgreSQL (a private 15.20 cluster) prints the scan alone: the
      InitPlan's Param is a pseudoconstant member of `e.a`'s equivalence
      class (`ec_has_const`), so the pathkey is redundant
      (`pathkey_is_redundant`), as RP-1747 made a constant key's. Found
      while working RP-1748.
      Verify: tests/backlog/test_rp_target_initplans.py::test_an_order_by_a_column_equated_with_an_initplan_sorts_nothing
      Backlog-ID: RP-2094

- [ ] **EXPLAIN of a locking select over a FROM subquery or a view draws
      its Subquery Scan, priced at zeros.** `explain select * from (select
      a from e) s for update` and `explain select a from kv for update`
      (`kv` a plain view over `k`) print `LockRows` over a `Subquery Scan`
      at `cost=0.00..0.00 rows=0 width=0`; PostgreSQL (a private 15.20
      cluster) pulls the subquery up, the LockRows straight over the
      table's priced scan, `ctid` in its width. A subquery that cannot be
      pulled up (one with a LIMIT) keeps its Subquery Scan, priced, with a
      LockRows of its own under its Limit: the locking clause is pushed
      down into it (`transformLockingClause`), so its query has row marks
      too. This server's planner keeps a locked FROM subquery
      (`pullup.rs`, `!s.locking_clause.is_empty()`) for its executor's
      `lock_targets`. Found while working RP-1748.
      Verify: tests/backlog/test_rp_lock_rows.py::test_a_locked_subquery_is_pulled_up
      Backlog-ID: RP-2089

- [ ] **EXPLAIN of a locking select whose join takes the general path is
      priced at zeros.** A semi join (`select a from e where a in (select a
      from k) for update`) prints `Seq Scan on e` with `Filter: (...)`; a
      join under ORDER BY and LIMIT prints a Sort over a Hash Join; a join
      to a function prints it second; each at `cost=0.00..0.00`.
      PostgreSQL (a private 15.20 cluster) prices each as the unlocked
      join, `ctid` in the widths: the semi join a Hash Join, the limited
      join the Nested Loop the Limit's fraction picks (a Sort under the
      LockRows cannot be bounded by it), the function scan outer under a
      Materialize. The narrow join path refuses a locking join
      (`plan_select`, "a locking join"). Found while working RP-1748.
      Verify: tests/backlog/test_rp_lock_rows.py::test_a_locked_join_is_priced
      Backlog-ID: RP-2090

- [ ] **EXPLAIN VERBOSE of a locking join prints no `ctid`s.** `explain
      (verbose, costs off) select e.a from e join k on e.a = k.a for
      update` prints each node's list without them and `e`'s scan its
      physical target list `e.a, e.b`; PostgreSQL (a private 15.20
      cluster) prints `e.a, e.ctid, k.ctid` on the LockRows and the join,
      `e.a, e.ctid` on `e`'s scan and `k.ctid, k.a` on `k`'s and its Hash:
      a system column refuses `use_physical_tlist`, and a relation's list
      takes the final target list's entries before its join clauses'.
      Only one relation's lists carry the `ctid` (RP-1748). Found while
      working RP-1748.
      Verify: tests/backlog/test_rp_lock_rows.py::test_a_locked_joins_lists_carry_each_ctid
      Backlog-ID: RP-2091

- [ ] **EXPLAIN of a locking join does not widen a CTE Scan by its whole
      row.** `explain with c as materialized (select a from e) select c.a
      from c join k on c.a = k.a for update of k` prints the CTE Scan at
      `width=4` and the join at `width=10`; PostgreSQL (a private 15.20
      cluster) prints 32 and 38: a relation that is no table is marked
      `ROW_MARK_COPY`, and its whole-row Var is in the target list (a
      function scan's too). Found while working RP-1748.
      Verify: tests/backlog/test_rp_lock_rows.py::test_a_locked_cte_scan_carries_its_whole_row
      Backlog-ID: RP-2092

- [ ] **EXPLAIN ANALYZE of a locking select's Sort counts nothing.**
      `explain (analyze, costs off, timing off, summary off) select a from
      e order by a limit 2 for update` prints no counts on the LockRows,
      the Sort or the scan; PostgreSQL (a private 15.20 cluster) counts
      each, the Sort a `quicksort` of every row (`Memory: 79kB`, the tuple
      holding its `ctid`): `ExecSetTupleBound` passes no bound through the
      LockRows, though the planner prices the Sort bounded.
      `count_plain_sort` leaves a locked select uncounted. Found while
      working RP-1748.
      Verify: tests/backlog/test_rp_lock_rows.py::test_a_locked_sort_is_counted
      Backlog-ID: RP-2093

- [ ] **EXPLAIN draws every set operation as a bare Append of its two
      sides.** `plan_tree`'s `Statement::SetOp` arm reads neither the
      kind, ALL, ORDER BY nor LIMIT. PostgreSQL (a private 15.20 cluster)
      draws a UNION as a `HashAggregate` (`Group Key: e.a`) over the
      Append; an INTERSECT or EXCEPT as `HashSetOp Intersect` / `Except`
      over an Append of `Subquery Scan on "*SELECT* 1"` and `"*SELECT*
      2"`; a LIMIT as a `Limit` and an ORDER BY as a `Sort` over the
      Append; a UNION ALL of three arms as one Append of three
      (`pull_up_simple_union_all` flattens it; here an Append in an
      Append); a UNION ALL in a FROM subquery pulled up, its WHERE in each
      arm's scan (here a `Subquery Scan on s`, the WHERE dropped); and,
      under VERBOSE, each arm's scan as `Seq Scan on public.e` with its
      `Output: e.a` (RP-2062 is the FROM-less arms'). Its scans are named
      as PostgreSQL names them since RP-1749. Found while working RP-1749.
      Verify: tests/backlog/test_rp_found_rp1749.py::test_a_set_operation_is_drawn_as_postgresql_draws_it
      Backlog-ID: RP-2087

- [ ] **A DISTINCT of a column and a constant is drawn as an unpriced Unique.**
      `explain select distinct a, 1 from e` prints `Unique` straight over
      `Seq Scan on e`, every node `cost=0.00..0.00 rows=0 width=0`: a plan
      PostgreSQL never makes. PostgreSQL (a private 15.20 cluster) prints
      `HashAggregate (cost=20.00..30.00 rows=1000 width=8)`, `Group Key: a,
      1`, over `Seq Scan on e (cost=0.00..15.00 rows=1000 width=8)`: the
      constant's pathkey is redundant (`pathkey_is_redundant`), so a Unique
      would sort by `a` alone, but the HashAggregate groups by every
      DISTINCT expression (`numGroupCols`, the constant among them) and
      draws the constant in its Group Key. The pricer for a DISTINCT over
      one table's scan (RP-1542) declines any computed select-list entry;
      one of constants alone is priced (RP-1751). Found while working
      RP-1751.
      Verify: tests/backlog/test_rp_target_initplans.py::test_a_distinct_of_a_column_and_a_constant_is_hashed
      Backlog-ID: RP-2098

- [ ] **A graceful stop after many CREATE / DROP DATABASE cycles takes
      seconds, and under load past the harness's 30 s.** In a 3-worker run
      of the `backlog_fixed` tests of 27 backlog files (2,735 tests,
      2026-12-02, the M1, load average 4-5), one module server of
      `tests/backlog/test_rp_explain_costs.py` did not exit within
      `_Server.__exit__`'s 30 s after SIGTERM: 1 teardown error beside
      2,734 passes, no crash report. Each of that file's tests drops and
      creates a database and builds its tables (`fresh_db`). Alone
      (`.scratch` probe, one server, the same cycle run n times, an idle
      machine) the stop takes 1.1 s after 5 cycles, 11.4 s after 100 and
      6.1 s after 300, exit code 0 each time. Where the close spends it is
      not known: time the shutdown's phases (the final checkpoint, the
      dropped databases' tables) on a store that has seen a few hundred
      cycles. Found while working RP-1332, whose change is to EXPLAIN's
      planning and touches no storage or shutdown path. Seen again
      2026-12-02 working RP-1312 (a change to EXPLAIN's printing only): a
      3-worker run of 20 files, load average 3-3.5, the same file's module
      server held past 30 s and then 10 s more after SIGTERM, 1 teardown
      error beside 3,662 passes; the test alone stops in 0.5 s. Seen
      again 2026-12-03 working RP-1364 (a change to EXPLAIN's costing
      only): `tools/backlog.py verify --regressions` over 11 files, 3
      workers, load average 4-5, the same file's module server held past
      30 s and 10 s more, 1 teardown error beside 2,561 passes. Seen
      again 2026-12-04 working RP-1431 (a change to the planner's non-NULL
      proof only): a `verify --regressions` over 10 files, 8 workers, load
      average 3-4 with the other lane at work, 1 teardown error the same
      way; then the file alone at 4 workers, twice, every module server's
      stop took 24-37 s. macOS `sample` of those servers while they
      stopped puts the time in `Teardown::run`'s drop of `Storage`, the
      close checkpoint: `__wt_txn_checkpoint`, eviction (`__wt_evict`),
      `__wt_block_checkpoint` / `__wt_sync_file` / `fsync` and
      `__wt_conn_dhandle_open`, and not in the drain or a query. Seen
      again 2026-12-05 working RP-1704 (EXPLAIN's planning and printing
      only): the fast gate's verify of this file, 4 workers, load average
      3-4, two module servers held past 30 s and 10 s more, 2 teardown
      errors beside 2,050 tests that reported.
      Verify: none -- a stop time under load; no test can hold a budget on a shared machine
      Backlog-ID: RP-1756

- [ ] **A server start under load can take past the harness's 30 s.**
      In a 3-worker run of 41 PG test files (4,138 tests, 2026-11-29, the
      M1, load average about 3),
      `tests/test_rust_pgserver_slice.py::test_a_cancel_that_lands_before_execution_still_cancels`
      failed with `secantusd-pg did not start: ''`: the debug binary printed
      nothing before `_Server`'s 30 s readline timeout. Alone the test
      passes (3 of 3; 31.9 s the first time, 5.5 s after), and a start
      takes 2.7 s (4.7 s on a freshly built binary's first launch), the
      same with and without RP-1158's change. Where a start spends 30 s is
      not known: time each startup phase (store open, catalog bootstrap)
      under a loaded run. Seen again in the full `gate_pg.sh` while working
      RP-1170 (2026-11-29, the M1, `pg-suites` at `-n 4`, load average 4-5):
      `tests/test_rust_pgserver_slice.py::test_binary_result_columns[select
      1::int2-1]` failed the same way, 1 of 2,122. Alone, all 19 of its cases
      pass, and a start takes 2.75 s (median of 5) with and without
      RP-1170's change. Seen a third time while working RP-1222
      (2026-11-30, the M1, 17 backlog files at `-n 3`, load average about
      3): the module's server of `test_rp_found_rp1085.py`, 6 errors beside
      655 passes, no crash report. With `test_rp_found_rp1222.py` at `-n 3`
      it then passed 3 of 3, and a start takes 2.95 s without RP-1222's
      change and 3.01 s with it (medians of 6, interleaved). Seen a fourth
      time while working RP-1227 (2026-11-30, the M1, 8,424 tests of the
      slice, differential and backlog files at `-n 3`, load average about
      3): `own_pg` of `test_rp_join_memory.py`'s ordered-set test, 1 error
      beside 8,420 passes. It passes alone, and 25 starts on empty stores
      took 2.72 s (median) and 3.35 s (the longest) with RP-1227's change.
      Seen a fifth time while working RP-1521 (2026-11-30, the M1, the
      corpora, slice and differential files at `-n 4` beside another lane's
      suites, load average 3-5): the server of
      `test_rust_pgserver_differential.py::test_timezone_query_matches_postgres[Europe/Rome-SELECT
      pg_typeof('12:00'::timetz)::text]`, 1 error beside 2,045 passes, and
      no crash report but the one
      `test_a_wiredtiger_panic_names_its_cause` makes. It passes alone.
      Starts under that load took 4.35 s with RP-1521's change and 3.93 s
      on the other lane's build (medians of 6, interleaved; 4.65 s and
      4.75 s the longest), which had RP-1074's change instead, so the two
      differ by more than RP-1521.
      Seen a sixth time while working RP-1319 (2026-11-30, the M1, 110
      slice, differential, corpora and backlog files at `-n 3`, load
      average 2-3.4): the server of
      `test_rust_pgserver_differential.py::test_parameterised_query_matches_postgres[SELECT
      %s::jsonb -> 'a'-...]`, 1 error beside 6,015 passes, and no crash
      report. All 69 of its cases pass alone. 150 starts on empty stores,
      three at a time, took 3.05 s (median) and 4.91 s (the longest) with
      RP-1319's change, 3.96 s and 4.94 s without it, run after it.
      Seen a seventh time while working RP-1369 (2026-12-01, the M1, 165
      backlog files at `-n 3`, load average 2.5-3): the server of
      `test_rp_found_rp825.py::test_a_like_copy_of_a_domain_column_is_one_of_the_domain`,
      1 error beside 5,503 passes. It passes alone, and three starts on
      empty stores took 3.0-3.6 s. The harness sampled this one at 30 s: it
      was still making progress, not stuck. Of 700 ms, 522 were in
      `ensure_catalog_collections` (creating the catalog's WiredTiger
      tables) and 177 in `install_session_state`. 345 of the 700 were in
      `fcntl` (`F_FULLFSYNC`), one per table file and one per log
      write in the stacks read. That is one sample of one start: where the
      first 29 s went is not shown.
      Seen an eighth time while working RP-1106 (2026-12-01, the M1, 21
      slice and backlog files at `-n 3`, load average 2.5-3.4): the server
      of `test_rust_pgserver_slice.py::test_uncorrelated_subqueries_match_postgres[SELECT
      id FROM sq_dept WHERE budget > ALL ...]`, 1 error beside 2,449
      passes. The process was still running, but `sample` timed out after
      60 s, so there is no stack. All 20 of its cases then pass, and 40
      starts alone on empty stores took 2.83 s (median) and 3.25 s (the
      longest).
      Seen a ninth time while working RP-1234 (2026-12-02, the M1, the
      slice and corpora files at `-n 3` beside the other lane, load
      average about 2.5-3): THREE servers, started together (pids 89413,
      89415, 89417), all printed nothing in 30 s, and `sample` timed out
      after 60 s on each, so there are no stacks:
      `test_typed_parameter_compares_equal_in_both_formats[select 'abc' =
      %s-abc-binary]`, `test_timestamp_sub_millisecond_invariant` and
      `test_binary_result_columns[select 'x'::varchar-x]`, 3 failures
      beside 1,190 passes. The three pass alone (9.4 s). RP-1234's change
      runs only inside CREATE FUNCTION. Three stuck at once suggests
      something they wait on together, not a slow start each.
      Seen a tenth time while working RP-1500 (2026-12-02, the M1, the
      differential, slice and catalog-joins files at `-n 3`, load average
      about 3): three servers (pids 40502, 40585, 55673) printed nothing in
      30 s and `sample` timed out after 60 s on each, so again no stacks:
      `test_result_format_matches_postgres[SELECT
      123456789012345678901234567890::numeric-binary]`,
      `test_query_matches_postgres[SELECT coalesce(null,1)]` and a
      `test_range_parameter_matches_postgres` case, 3 errors beside 1,734
      passes. The three pass alone (9.0 s), and 6 starts alone took 2.32 s
      (median). RP-1500's change is to planning and ANALYZE only.
      Seen an eleventh time while working RP-1534 (2026-12-04, the M1, the
      full `gate_pg.sh`'s `pg-suites` at `-n 4`, load average about 3):
      `test_rust_pgserver_slice.py::test_ctes_match_postgres[WITH c AS
      (SELECT id FROM sq_dept WHERE budget > 400) SELECT count(*) FROM
      c-expected3]`, 1 failure beside 2,132 passes. This time `sample` ran,
      at 30.2 s after launch, and the main thread was ALREADY in `main.rs`'s
      `rx.recv()`, past the readiness `println!`, in all 723 samples: the
      start had finished, by 30 s or within the sample's first
      millisecond, so the line was written (or about to be) and
      `_Server._readline` returned `''` without it. Its reader thread is a
      daemon left blocked in `readline()`, which takes a late line itself,
      so the failure cannot show whether it came at 30.1 s or was never
      read; recording what that thread got after the timeout would. The 9
      cases pass alone (64 s), and three starts on empty stores took
      4.6-4.9 s with and without RP-1534's change (load about 3).
      Seen a twelfth time while working RP-1553 (2026-12-05, the M1,
      `pg-suites` at `-n 4` beside the other lane, load average about 3):
      TWO servers launched at 01:33:12 on two workers
      (`test_bound_parameter_round_trips_in_both_formats[numeric--12345.6789-text]`
      and `test_an_open_blocks_uncommitted_type_is_invisible_to_other_connections`),
      2 failures beside 2,131 passes. Both samples, at 30 s, were still in
      `bind_with` -> `ensure_oid_counter` -> `create_collection`, every
      stack in the kernel inside `__wt_block_manager_create` / `__create_file`:
      `pwrite` (55 of 291), `fcntl` `F_FULLFSYNC` (42), `ftruncate` (21),
      `open` (14). So these two were not past the readiness line: the
      start was still creating its first tables, slowed in file I/O. Both
      pass alone. RP-1553's change is to planning only.
      Seen a thirteenth time while working RP-1599 (2026-12-05, the M1,
      `gate_pg.sh --fast`'s `touched-tests`, the slice file at `-n 4`
      beside the other lane's gate, load average about 3-3.5):
      `test_typed_parameter_compares_equal_in_both_formats[select
      array['2026-01-01'::date] =-...-binary]`, 1 failure beside 873
      passes. As in the eleventh, `sample` at 30.2 s after launch found the
      main thread in `main.rs`'s `rx.recv()` in every sample, past the
      readiness `println!`, and `_readline` had returned `''`. Its 20 cases
      pass alone (117 s). RP-1599's change is to DEFAULT rendering only.
      The same gate after a rebase, an hour later, failed TWO the same
      way, `test_a_user_table_may_be_called_columns` and
      `test_an_array_takes_its_type_from_its_elements[binary]`, launched
      3 s apart and each sampled 30.1 s after launch, both past the
      `println!` in every sample. `_Server` now records what its reader
      thread got after the timeout, and when (`the reader got '...' N s
      after launch`, or `still had no line`). The next gate failed two
      more, `test_order_by_a_computed_expression` and
      `test_array_literal_dimension_decoration`, launched together, and
      the readers got the readiness line 32.2 s and 31.7 s after launch;
      one sample at 30.1 s was still in `bind_with` (`main.rs:408`). So
      the starts really take past 30 s under this load (two lanes' gates,
      load average about 3), against 2.7 s alone: the line is not lost.
      Where the start spends the time is still the question. While working
      RP-1617 (2026-12-05, the M1, two lanes' `gate_pg.sh --fast` at once,
      load average 4-5) the backlog step of one fast gate failed 2,037
      server starts in 182 s, every module of `test_rp_explain_costs.py`'s
      run (`1813 REGRESSED, 123 BROKEN`): each reader got the readiness line
      just past 30 s (one at 30.5 s, sampled idle after it). Alone a start
      took 2.8 s minutes later, and the same step rerun alone passed
      (955 s), with no code change between.
      **First sighting on CI's Linux runner** (2026-12-15, a dispatch of
      `test.yml` on the MongoDB-only branch `win-service`, run 49425368439,
      `pg-oracle (differential)`, ubuntu x86_64): two servers of
      `test_rust_pgserver_differential.py`, one reader with the readiness
      line 31.3 s after launch and one with no line at 35.0 s (both pids
      still running), 2 errors beside 1,203 passes in 823 s. The branch
      changed nothing `secantusd-pg` links (its lockfile has no
      `secantus-server`), so it is this item, not that change: a slow start
      is not an M1-only effect.
      **Second CI sighting** (2026-12-15, PR #3767 on the MongoDB-only
      branch `win-portable-store`, run 49461075854, `pg-oracle (server)`,
      ubuntu x86_64, `-n auto`): three servers of
      `test_rust_pgserver_slice.py` (`test_identity_columns_follow_postgres_
      overriding_rules`, `test_bound_parameter_round_trips_in_both_formats
      [numeric--12345.6789-binary]`, `test_one_sided_range_and_groups_
      frames_match_postgres`): two readers with no line at 35.0 s and 35.8
      s, one with the readiness line 32.3 s after launch, all three pids
      still running; 3 failures beside 965 passes in 613 s. The branch
      changes the MongoDB `validate` command and storage TESTS only, nothing
      `secantusd-pg` links.
      Found while working RP-1158.
      Verify: none -- a start's duration under load; no gap test reproduces it on demand
      Backlog-ID: RP-1334

- [ ] **EXPLAIN of a LIMIT over a join on two or more equalities is
      unpriced.** `explain select x.c, z.c from u1 x join t5 z on z.b = x.a
      and z.a = x.b limit 3` (300 rows each, never analysed; setup in the
      gap test) is `Limit (cost=40.00..54.15 rows=3 width=64)` over the
      `Hash Join (cost=40.00..68.30 rows=6 width=64)` hashing `x` in
      PostgreSQL 15.20 (a private cluster); here every node is `cost=0.00..
      0.00 rows=0 width=0` and the Hash Join hashes `z`, as written. The
      LEFT join is the same (`Limit (cost=40.00..40.07 rows=3)` over the
      Hash Right Join). The same joins with no LIMIT are priced (RP-374,
      RP-1757), and a LIMIT over a join on ONE equality is (RP-1375): the
      LIMIT path (`limited_join_estimate`, the `limit_free` arm of the
      EXPLAIN in `lib.rs`) declines several clauses somewhere before or in
      `hash_join_of_with`'s `limit_choice_of`, not yet traced. Found while
      working RP-1757.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an inner join on two equalities under a limit is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join on two equalities under a limit is priced]
      Backlog-ID: RP-2099

- [ ] **EXPLAIN of a LIMIT over a FULL join of a table and a pair draws
      the written plan, unpriced.** `explain select x.c, y.c, z.c from t4
      y full join (u1 x join t5 z on x.a = z.b) on y.b = x.b limit 7`
      (never analysed, `_setup(60, 60, 100)` of
      `tests/backlog/test_rp_chain_order_large.py`) is 15.20's `Limit
      (cost=37.00..58.28 rows=7 width=96)` over a Hash Full Join hashing
      `y`, its outer the pair as a Nested Loop of `z` and a Materialize of
      `x` (a private cluster). Since RP-1761 the rows are that plan's (the
      LIMIT search, `join_order::plan_searched`, plans it), but EXPLAIN
      draws the written plan, a Hash Full Join hashing the Hash Join of
      `x` and `z`, at cost=0.00..0.00: the search's plan is drawn only for
      two tables with an ORDER BY (`explain_ordered_limit`), and its
      renderer declines a FULL join (RP-1099 (4)). A LIMIT with no ORDER
      BY over an inner or LEFT chain of three tables is drawn the same
      way. Found while working RP-1761.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a full join of a table and a pair]
      Backlog-ID: RP-2100

- [ ] **A FULL join of a table and a pair whose ON holds a filter comes
      out in another order when its hash table splits into batches.**
      `select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b =
      y.b) on z.b = x.a and z.a > 0` over `_setup(3000, 300, 1000)` (never
      analysed) is the Hash Full Join hashing the Merge Join of `x` and `y`
      that the smaller tables plan, its table split into batches in
      PostgreSQL 15.20 (a private cluster): 500,114 rows, `('u1', 'x2136',
      'zw1')` first, batch 0's unmatched pair rows from row 24,482. The
      three-table search plans it so since RP-1762, but `three_table_plan`'s
      `target_list` keeps no tuple layout where an ON holds a join filter,
      so the table never splits. The filter's columns join the hashed
      side's target list where a join above needs them, each table's in
      the order `distribute_qual_to_rels` adds them (the ONs' conjuncts as
      written, bottom-up), which the ON's `ColumnExpr::Row` fields do not
      keep. Found while working RP-1762.
      Verify: tests/backlog/test_rp_chain_order_large.py::test_a_batched_full_join_to_a_pair_with_an_on_filter_returns_rows_in_postgres_order
      Backlog-ID: RP-2101

- [ ] **A FULL join with a filter in its ON, under an inner join that
      reduces it to a LEFT one, returns its rows in another order.**
      `select x.c, y.c, z.c from (u1 x full join t4 y on x.b = y.b and y.a
      > 2) join t5 z on z.b = x.a` (never analysed, `_setup(60, 60, 100)`):
      the inner join, strict on `x`, makes the FULL join a LEFT one
      preserving `x` (`reduce_outer_joins`), whose filter on its nullable
      side goes down to `y`'s scan (`Seq Scan on t4 y`, rows=400), and
      PostgreSQL 15.20 (a private cluster) plans a Hash Left Join of the
      Hash Join of `z` and `x` over a Hash of `y`: 390 rows, `('u1', 'x57',
      'zw1')` first. `three_table_plan` declines a lower FULL join with a
      join filter (the pair's rows would take its selectivity, not
      estimated there) and does not reduce it; the general search returns
      `('u5', 'x42', 'zwwwwwww47')` first. Found while working RP-1762.
      Verify: tests/backlog/test_rp_chain_order_large.py::test_a_full_pair_with_an_on_filter_under_an_inner_join_returns_rows_in_postgres_order
      Backlog-ID: RP-2102

- [ ] **An inner join, or a LEFT join preserving a pair, whose ON reads all
      three tables returns its rows in another order.** Never analysed,
      `_setup(60, 60, 100)`, in PostgreSQL 15.20 (a private cluster):
      `select x.c, y.c, z.c from (u1 x join t4 y on x.b = y.b) left join
      t5 z on z.b = x.a and z.a < y.a` is a Hash Left Join of the pair's
      Merge Join over a Hash of `z` (1,186 rows), and the same with an
      inner join is a Merge Join of the Hash Join of `z` and `x` with `y`,
      `Join Filter: (z.a < y.a)` at the top (354 rows). `three_tables`
      takes a top ON that reads only its clause's two tables, except over
      a FULL or RIGHT join, which joins the pair whole (RP-1762); here the
      LEFT join's minimum left side is the pair (the ON reads `x` and
      `y`), and the inner join's filter is evaluable only at the top of
      any order, which the search does not place. Found while working
      RP-1762.
      Verify: tests/backlog/test_rp_chain_order_large.py::test_a_join_whose_on_reads_three_tables_returns_rows_in_postgres_order
      Backlog-ID: RP-2103

- [ ] **A LIMIT over a FULL join of a table and a pair with a filter in
      its ON returns other rows.** `select x.c, y.c, z.c from t5 z full
      join (u1 x join t4 y on x.b = y.b) on z.b = x.a and z.a > 0 limit 5`
      (never analysed, `_setup(60, 60, 100)`) is a Limit over a Hash Full
      Join hashing `z`, `Join Filter: (z.a > 0)`, its outer the pair as a
      Nested Loop of `x` and a Materialize of `y`, in PostgreSQL 15.20 (a
      private cluster): `('u1', 'x1', 'zwwwwwwwwww50')`, `('u1', 'x1',
      'zwww43')`, ... Here `('u1', 'x36', 'zw1')` comes first: the LIMIT
      search (`join_order.rs`, beside RP-1761's) declines a FULL join with
      a join filter, and `three_table_join` declines a LIMIT. The filter
      leaves the FULL join hash full joins only (`select_mergejoin_clauses`),
      as `three_table_plan` weighs it since RP-1762. Found while working
      RP-1762.
      Verify: tests/backlog/test_rp_chain_order_large.py::test_a_limit_over_a_full_join_to_a_pair_with_an_on_filter_returns_postgres_rows
      Backlog-ID: RP-2105

- [ ] **A join ordered by its key is unpriced where a path already in the
      key's order is the plan without being the join's cheapest, and in a
      descending order.** With `e`, `k`, `f` analysed (`f`: 500 rows, no
      index; `k.a` the primary key), PostgreSQL 15.20 plans `explain
      select k.b, f.b from k join f on k.a = f.a order by k.a` as the
      Merge Join (cost=30.69..60.94) over `k_pkey` and a Sort of `f`: the
      join's cheapest path is the Hash Join (27.50..36.81), but
      `create_ordered_paths` keeps the merge, already in the key's order,
      over the Sort of the hash join (59.23..60.48). Here the Sort is
      printed unpriced. Ordered by `k.a desc` the plan is that Sort
      (`Sort Key: k.a DESC`, cost=59.23..60.48), unpriced here too: the
      merges in a descending order read each input from its other end
      (`select_outer_pathkeys_for_merge` adopts the query's pathkeys; a
      backward index scan), which `hash_join_of_with` and
      `unique_key_other_paths` do not cost. Also unpriced: a LEFT join
      whose preserved side's keyed merge is that plan (`k left join k3 on
      k.a = k3.a order by k.a`, 15.20's Merge Left Join cost=5.60..52.60),
      a join on a second clause (`on e.a = k.a and e.b = k.b order by
      k.a`, its Sort cost=53.57..53.82), a key with an index that is not
      unique, and a nested loop whose outer is read through an index. Since
      RP-1119's second part, a join ordered by a key of its one clause --
      on the narrow path or over joined rows, inner or LEFT, an alias, an
      ordinal, a comma join, a column beside an expression key -- prices
      the Sort over the cheapest path where no path in the key's order
      (`KeyedPaths::keyed`) comes within the 1.01 fuzz, and prints the
      cheapest path alone where it is a merge in that order. The faithful
      fix draws the keyed path's plan where it wins (`key_order_of` returns
      `Unpriced` there): the merge `unique_key_other_paths`' `JoinRel`
      finds with `cheapest_keyed_on(CLASS)`, or the cheaper of
      `hash_join_of_with`'s merges. Found while working RP-1056.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an order by a join key keeps a dearer merge already in its order], tests/backlog/test_rp_explain_costs.py::test_plan[a descending order by a join key sorts beside a merge in its order]
      Backlog-ID: RP-1119

- [ ] **An ORDER BY under a LIMIT over a two-table join with a WHERE
      on an analysed table, or an inequality ON, is an unpriced Sort over
      the join method it would use without the LIMIT.** `explain select
      e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by k.a
      limit 10` (`e`, `k` analysed, 1000 rows, `k.a` the primary key) is
      15.20's `Limit` (cost=21.10..25.80 rows=10) over a `Merge Join` of
      `Index Scan using k_pkey on k` and a Sort of `e`'s filtered Seq Scan;
      here `Limit` over an unpriced Sort over a Hash Join. `... on e.a <
      k.a order by e.b limit 5` is PostgreSQL's bounded Sort over a Nested
      Loop into `Index Scan using k_pkey on k` (`Index Cond: (a > e.a)`);
      here a Nested Loop of two Seq Scans with a `Join Filter`.
      Since 2026-11-27 EXPLAIN prints the plan the LIMIT search
      (`join_order::plan_searched`) picks, priced, wherever that search
      plans two tables (`explain_ordered_limit`), and since 2026-12-02
      over analysed tables with no WHERE too (`Search::measured`: the
      join's `eqjoinsel` and `mergejoinscansel` from the keys' statistics,
      `stawidth` widths, the index's measured correlation): `order by k.a
      [desc] limit 10 [offset 2]`, a LEFT join, a self join, and an
      index-ordered side under a Materialize match 15.20 to the cost.
      What is left: (1) an analysed table with a WHERE is declined
      (`measure_search`, `limit_base_paths`: its selectivity over the
      statistics is not modelled there), and the search prices analysed
      tables only for two tables with an ORDER BY -- three under a LIMIT
      (`... join k k2 on k2.a = k.a order by k.a limit 10`, 15.20's two
      Merge Joins over an `Index Only Scan using k_pkey on k k2`) still
      decline, as does an ORDER BY with a later key (`order_key_groups`
      does not read measured distinct counts); (2) the search takes column
      equalities on integer keys only, so `e.b = k.b ... order by e.b
      limit 3` (never analysed) declines, as does an inequality ON
      (`four_table_chain` needs an `equi`); (3) an ORDER BY of a column no
      clause reads and no index serves (`order by e.b` over `e.a = k.a`,
      analysed or not: PostgreSQL's bounded Sort over a Hash Join,
      cost=66.75..66.77 analysed) is still unpriced; (4) the renderer
      declines a Memoize, a bitmap heap scan, a FULL join, an Incremental
      Sort, NULLS against the direction's default, a WHERE, and VERBOSE
      or ANALYZE (whose target lists and counts over the searched plan
      are not modelled: those print the plan without the search). A
      WHERE constant fixing the ORDER BY column leaves no pathkey at all
      (RP-1172): `... e join k on e.a = k.a where e.b = 'v1' order by e.b
      limit 5` is 15.20's `Limit` (cost=0.28..4.60 rows=5) over a Nested
      Loop into `k_pkey` (`Index Cond: (a = e.a)`), the fractional
      cheapest path, with no Sort; here `Limit` over an unpriced Sort
      over a Hash Join. The same for a join key the class fixes: `...
      where k.a = 5 order by k.a limit 3` (or `order by e.a`) is 15.20's
      `Limit` (cost=0.28..25.80 rows=1) over the Nested Loop of RP-363.
      Found while working RP-966.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an order by under a limit over an inequality join reads the index]
      Backlog-ID: RP-1099


- [ ] **EXPLAIN does not price a select list's ProjectSet over a FROM,
      nor count every row below one.** Since RP-1777 a select list's
      set-returning calls draw as PostgreSQL's ProjectSet, priced only
      with no FROM (`create_set_projection_path` over the one-row Result).
      `explain select generate_series(1,2) from e where a = 3` prints both
      nodes `(cost=0.00..0.00 rows=0 width=0)`; a private PostgreSQL 15.20
      cluster prints `ProjectSet  (cost=0.00..17.52 rows=2 width=4)` over
      `Seq Scan on e  (cost=0.00..17.50 rows=1 width=0)` -- the scan's
      own estimate, of no column the ProjectSet does not read, then each
      input row's `cpu_tuple_cost` and call cost and half a
      `cpu_tuple_cost` per row past the input's (the join pricing never
      sees the lifted LATERAL source). A Limit or Sort over the FROM-less
      ProjectSet is unpriced too: `select generate_series(1,3) limit 2` is
      15.20's `Limit  (cost=0.00..0.02 rows=2 width=4)`. Under ANALYZE
      the scan below one ProjectSet is counted with no Limit and a stable
      Filter; under a Limit (`... where a = 3 limit 1` is 15.20's `Seq
      Scan on e (actual rows=1 loops=1)`, `Rows Removed by Filter: 2`:
      `ExecProjectSet` stops pulling once the Limit has its row), with a
      volatile Filter (the run's own count, as RP-1778), and for a
      ProjectSet between two (`generate_series(1, generate_series(1,
      2))`, the inner `actual rows=2`) nothing is printed. Found while
      working RP-1777.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a project set over a scan is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a from-less project set is priced], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a project set under a limit]
      Backlog-ID: RP-2110

- [ ] **EXPLAIN of a select list's ProjectSet omits what PostgreSQL
      prints around it.** `explain (costs off) select generate_series(1,2)
      + 1 from e where a = 3` prints the ProjectSet alone; a private
      PostgreSQL 15.20 cluster prints a `Result` over it, which computes
      the expression over the call's output (`split_pathtarget_at_srfs`
      leaves a projection above the set-returning level; the same for
      `select generate_series(1,3)::text`, which prints the FROM-less
      ProjectSet over `Result` unpriced). An ORDER BY of the call's
      output (`select a, generate_series(1,2) g from e order by g`) prints
      an empty `Sort Key:`, and `order by 2, a` drops the call's key;
      15.20 prints `Sort Key: (generate_series(1, 2))`, the call's text.
      A FROM-less call with a WHERE (`select generate_series(1,3) where 1
      = 2`) still prints `Function Scan on generate_series`; 15.20 prints
      the ProjectSet over a `Result` with `One-Time Filter: false`. VERBOSE
      prints no `Output: a, generate_series(1, 2)` on the ProjectSet, and
      `select distinct generate_series(1,2) from e` is a bare `Unique`,
      where 15.20 prints `HashAggregate` with `Group Key: generate_series(1,
      2)`. Found while working RP-1777.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an expression of a set-returning call is a result over the project set], tests/backlog/test_rp_explain_costs.py::test_plan[a sort on a set-returning call names the call], tests/backlog/test_rp_explain_costs.py::test_plan[a from-less set-returning call with a where gates the result]
      Backlog-ID: RP-2111

- [ ] **EXPLAIN ANALYZE prints no counts below most other joins.** Since
      RP-386 a join's children print their actual rows and loops, a
      parameterized inner index-only scan its `Heap Fetches`, a Hash its
      `Buckets / Batches / Memory Usage` line and a Nested Loop its `Rows
      Removed by Join Filter`, since RP-389 a LEFT Nested Loop's too
      (since 2026-11-06 a filter of any shape, evaluated per pair:
      `s left join e on s.a + 1 < e.a` is `Rows Removed by Join Filter:
      495`), and since 2026-11-06 a plain Nested Loop's Seq Scans their
      `Rows Removed by Filter` (`select * from s join e on s.a < e.a where
      e.b = 'v1'`), as PostgreSQL 15.19 counts them, and since RP-403 a
      Hash Join's and a parameterized Nested Loop's outer Seq Scans theirs
      too, and since 2026-11-15 a LEFT join filter over a char(n)
      column and a chain of plain Nested Loops over Seq Scans (`z join z
      z2 on z.a < z2.a join z z3 on z2.a < z3.a`), and since 2026-11-15
      a chain whose top join's inner side is a Memoize over an index scan
      (`z join z z2 on z.a < z2.a join kz on z2.a < kz.a`). Still
      unannotated: a Nested Loop Anti Join over a Seq Scan (one probing an
      index is counted since RP-1295), a parameterized index scan whose
      outer operand is more than a column plus or minus a constant (`a =
      ((e.a * 2) + 1)`, `outer_operand`), a LEFT join with a WHERE (unpriced too, RP-379, but
      for one testing its nullable side `IS NULL`, priced since RP-1130,
      whose own `Rows Removed by Filter` is not printed either), a
      parameterized inner index scan with its own Filter, a Merge Join
      other than one of two Sorts over Seq Scans on one key (counted since
      2026-11-28, RP-1033: an inner side an Index Scan reads, a join
      filter, several keys), a hash table past `hash_mem` (several
      batches), a Hash Join with a join filter below another join or over
      the pair a LEFT join null-extends (one at the top of two scans is
      counted since 2026-12-06, the filter run on each pair the hash
      clauses match, a single-match join's bucket newest first; one whose
      join is unpriced, RP-2114, has no reads to count with), and a join
      with an inner-unique inner side. A chain whose
      lower join is a Hash Join (`z join kz on z.a = kz.a join z z2 on
      z2.a < kz.a`) is counted since 2026-11-15, but is not priced: the
      join search does not take its `<` clause, so the top join's inner
      Seq Scan prints without the Materialize PostgreSQL 15.19 puts over
      it (`Materialize (actual rows=20 loops=20)`).
      Measured on a private 15.19 cluster (found while working RP-386,
      the chain while working RP-354).
      Re-sized 2026-11-26 (private PostgreSQL 15.20 cluster): this is
      not one PR, and it waits on RP-1059's (2) and (5). Plain
      EXPLAIN of the query prints `cost=0.00..0.00` on every node here;
      PostgreSQL prints `Nested Loop (cost=1.68..10.19 rows=133
      width=18)` over `Hash Join (cost=1.68..2.94 rows=20 width=12)` and
      `Materialize (cost=0.00..1.30 rows=20 width=6)`. The Hash Join wins
      its level only narrowly: with `enable_hashjoin` off the plan is a
      Merge Join of two Sorts (11.32 at the top), with merge joins off too
      a Nested Loop over a Materialize of `kz` (18.40). So the search
      has to weigh hash, merge and nested-loop paths over the analysed
      statistics (`eqjoinsel` with MCVs), and `kz_pkey` parameterized by
      `z` (`a = z.a`) and by `z2` (`a > z2.a`). Neither search here
      does. `nest_loop_chain` (scan_estimate.rs) refuses any equality
      (`inner_join` refuses a non-empty `equi`) and any indexed table
      linked to two others. `three_table_plan` (join_search.rs) wants two
      equalities, weighs no parameterized inner (RP-1059 (2)) and gives
      its relations no width (RP-1059 (5)); it has run over analysed
      tables, MCVs included, since 2026-11-28. Order: those two parts of
      RP-1059 first, then
      admit an inequality clause between two of the three tables
      (nested-loop paths only for that pair), then draw the top loop's
      inner through `cost_material` and count the Materialize under
      ANALYZE (`join_analyze.rs`, as a two-table loop's is).
      Backlog-ID: RP-390
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a nested loop over a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[nested loop over a hash join]
- [ ] **A join nested in an outer join is priced only in its simplest
      shapes.** Since 2026-11-26 `t LEFT JOIN (x JOIN y ON ..) ON ..`, with
      no WHERE and an ON that is one column equality between `t` and a
      table of the pair (or nothing, `ON true`), is planned as PostgreSQL
      15 plans it (`nested_join.rs`): the pair priced as the two-table join
      it is, then the LEFT join over the pair's cheapest path, each method
      `add_paths_to_joinrel` weighs (a nested loop over the pair
      materialised or not, a hash join hashing either side -- the pair
      outer is a `Hash Right Join` -- a merge of either order), the pair
      standing as one side (`JoinedRel`: its path's cost, rows and width,
      its key's statistics its base table's). `ON true`'s loop under
      ANALYZE counts the pair once under its Materialize, and since
      2026-11-28 a `Hash Right Join` probing with the pair (a plain nested
      loop or a hash join) counts every node below it
      (`count_hash_over_pair`). Since 2026-11-30 a LEFT join keyed on a
      unique column a one-column B-tree of the pair's table leads with
      (`s left join (e join k on k.a = e.a) on s.a = k.a`) is searched as
      `standard_join_search` does (`nested_search`): the pair's whole
      pathlist, its key table read in the index's order or probed by `s.a`
      (`param_source_rels`), then `s` joined to each path of it. It is
      priced where the plan is a hash join over the pair's cheapest path,
      or a nested loop of `s` into the pair hash joined to its key table's
      parameterized index scan (one or two rows of `s`), which the
      executor runs in that order too; since 2026-12-02 ANALYZE counts
      below that loop, each loop rebuilding the Hash for its row's key
      and fetching a probe row first until one has been seen
      (`count_nest_into_param_hash`). Against a private PostgreSQL 15.20
      cluster, 1,092 plans over 156 sampled runs (1 to 300 rows of `s`;
      unique, repeated, NULL and skewed keys; `e` indexed or not) matched
      in 488 and were unpriced in 604, none priced otherwise. Still
      zeros, or uncounted:
      - the other plans that search finds, which are not drawn: a Merge
        Right Join over the pair in its key's order (a nested loop outer
        on `k_pkey`, or a merge join), a nested loop into a pair joined by
        two index scans, and a Materialize over the pair; a pair whose
        cheapest path is a merge sorting an indexed side (RP-1480); a pair
        with no equality (`e join k on k.a < e.a`, a Merge Right Join over
        a nested loop outer on `k_pkey` too); a pair with no join clause
        whose key table is indexed on its key and its ON restricts the
        other table or a non-key column (`e left join (k join k k2 on k2.a
        = 3) on e.a = k.a`, `... on k.b = 'v3'`; a Hash Right Join probing
        with the pair, whose parameterized paths `nested_pair_plan` does
        not weigh without an equality); a key that repeats, one of a
        wider index, or one whose clause's MCV lists move its selectivity.
        RP-1481 has the row order of those;
      - ANALYZE's counts below a `Hash Left Join` that hashes the pair
        (`count_hash_join` reads a scan under its Hash, not a join);
      - a WHERE, an ON conjunct over the preserved table, an ON of
        several equalities or one on an expression, a pair whose own
        join is not one `hash_join_estimate` / `nest_loop_estimate`
        prices, a FULL or RIGHT join, an aggregate over the join, and a
        pair on either side of an inner join (`(e join k) join s`) or
        deeper nesting.
      The order and method of these plans match PostgreSQL's where they
      are drawn (and the rows already come out in its order).
      Measured on a private 15.20 cluster (found while working RP-393 and RP-397).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a merge right join over a nested loop in its key's order], tests/backlog/test_rp_explain_costs.py::test_plan[a left join over a nested pair restricted on its other table]
      Backlog-ID: RP-978
- [ ] **EXPLAIN prints no estimate for a scan filtered by a comparison or
      arithmetic over a type other than an integer or a string.** Calls
      and casts of any built-in type are priced since 2026-12-02
      (`expr_side` in `secantus-pgplan/src/lib.rs` types its nodes, and a
      call costs its resolved overload's `procost`). Since 2026-12-02
      (RP-411) arithmetic with a float4, float8 or numeric operand, and a
      comparison of such an expression with an integer constant, are
      priced (`inexact_arithmetic`, `coerce_side`: the operator
      `funcsig::operator_inputs` resolves, an integer constant folded to
      the input type's): `(a + 1)::numeric > 5` is `cost=0.00..23.50
      rows=333`. Still zeros: a decimal literal, which `expr_side` does
      not read (`(a * 1.5) > 3`, PostgreSQL 15.20's `Seq Scan on w
      (cost=0.00..23.50 rows=333 width=10)` over `(((a)::numeric * 1.5) >
      '3'::numeric)`; read it as `numeric`, and a float8 one as its
      `float8out` text), and a comparison of any other type with a
      constant (`c::tsquery = 'a'::tsquery` is `cost=0.00..23.50 rows=5`;
      `expr_qual` compares only integers, strings, floats and numerics,
      where it needs `unknown_operand_type` and the operator's
      restriction estimator, `eqsel` / `scalarltsel` here).
      (The regex estimates this item was first about are done, for every
      regex PostgreSQL compiles: since RP-1305's space budget the NFA port
      has no size caps of its own.) Measured on a private 15.20 cluster.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[estimate of numeric arithmetic compared with a constant]
      Backlog-ID: RP-423
- [ ] **EXPLAIN prints a tsquery constant as written, not as its
      type's output.** `explain select * from w where
      numnode(ts_rewrite(c::tsquery, 'a'::tsquery, 'b'::tsquery)) = 1`
      prints `'a'::tsquery`; PostgreSQL 15.20 prints the constant's
      output, quoted, `'''a'''::tsquery` (`get_const_expr` over the folded
      Const). The estimate (`cost=0.00..28.50 rows=5`) matches since
      RP-423. Measured on a private 15.20 cluster.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a tsquery constant prints as its output]
      Backlog-ID: RP-1781
- [ ] **A call of `length` over a tsvector prints its argument cast to
      text.** `explain select * from w where length(c::tsvector) = 1`
      prints `Filter: (length(((c)::tsvector)::text) = 1)`, and EXPLAIN
      VERBOSE's `Output:` the same, though the call runs
      `length(tsvector)` (it answers 1 a row, as 15.20 does); PostgreSQL
      15.20 prints `length((c)::tsvector)`. The deparse
      (`secantus-pgplan/src/ruleutils.rs`) takes the text overload. The
      estimate matches since RP-423. Measured on a private 15.20 cluster.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a call over a tsvector prints no cast to text]
      Backlog-ID: RP-1782
- [ ] **Planning a cast to tsquery sends the empty-query NOTICE.**
      EXPLAIN or PREPARE of `select * from w where numnode(c::tsquery) =
      1`, and EXPLAIN of `select numnode(c::tsquery) from w`, send four
      `text-search query doesn't contain lexemes: ""` NOTICEs, though
      nothing runs; PostgreSQL 15.20 sends none. Something in planning
      evaluates the cast over an empty value (`fts::parse_query`'s
      notice) without discarding its NOTICEs (`fts::truncate_notices`).
      Measured on a private 15.20 cluster.
      Verify: tests/backlog/test_rp_found_rp423.py::test_planning_a_cast_to_tsquery_sends_no_notice
      Backlog-ID: RP-1783
- [ ] **A semi join cheaper unique-ified keeps the semi join's shape.**
      Since RP-411's first slice (2026-11-16) a WHERE that is one
      uncorrelated `col IN (select col from t)` / `= any`, or one `EXISTS`
      correlated by a single column equality, prints PostgreSQL 15.19's
      `Hash Semi Join` shape (`secantus-pgplan/src/sublink_join.rs`, drawn
      by `explain::semi_join_tree`); over an inner column a unique index
      fixes it is planned as the inner join `reduce_unique_semijoins` makes
      of it (`sublink_join::as_inner_join`, chosen in the server's EXPLAIN
      arm by `unique_index_fixed`), costs included. The semi join is priced
      (`PgHandler::semi_join_estimate`, `hash_semi_join_of`:
      `eqjoinsel_semi` with its MCV branch, `final_cost_hashjoin`'s
      JOIN_SEMI) where it beats the inner join of the unique-ified inner
      side, hashed either way, and lower bounds of the merge and
      nested-loop paths, and where the inner join of the unique-ified inner
      side hashed over its `HashAggregate` is cheaper (`create_unique_path`,
      its semi factors those of the base relation as
      `compute_semi_anti_join_factors` takes them) it is planned and printed
      as that `Hash Join`. Still open: (1) Merge and nested-loop semi
      joins, the unique-ified side as the outer one, and an outer side read
      through an index, are not priced. Since 2026-11-18 an IN subquery's
      own WHERE over its relation filters the inner scan
      (`SemiJoin::inner_filter`, `inner_quals`) and is priced, read through
      the index it bounds where that is cheaper (`select * from e where b
      in (select b from k where a > 990)` hashes a `HashAggregate` over
      `Index Scan using k_pkey`), the unique-ified side's groups scaled to
      its rows (`estimate_num_groups`) and its hash buckets one entry each
      (`final_cost_hashjoin`'s UniquePath rule,
      `joincost::hash_join_over_unique_path`). Since 2026-11-26 either side
      of an IN may be an expression over one column of its relation
      (`SemiJoin::outer_expr` / `inner_expr`, `sublink_join::key_expr`):
      hashed on the expressions with no statistics (200 distinct, the
      inner count clamped to the inner rows and so no default, as
      `eqjoinsel_semi` clamps it), the unique-ified side grouped by its
      expression into its column's groups (`estimate_num_groups` over the
      Vars), and an alias's qualifier in the subquery's WHERE read as its
      relation's (`e2.b`). Where such an IN is not cheapest hashed over
      the unique-ified inner side it prints an unpriced `Hash Semi Join`
      under (1): `a in (select a + 0 from k) and b = 'v1'` is 15.19's `Hash
      Join` with the `HashAggregate` as the outer side, and
      `a::bigint in (select a::bigint + 0 from k) and b = 'v1'` a priced
      `Hash Semi Join (cost=27.50..50.27 rows=50 width=7)` the merge bound
      declines. An outer expression against a unique inner column (`a + 1
      in (select a from k)`) is the inner join `as_inner_join` writes,
      priced since 2026-11-28 as the ON join its WHERE equality makes
      (`joins::sink_where_join_equalities`). Since 2026-11-29 the two
      sides may be of two integer types (`a::bigint in (select a from k)`,
      `e.a in (select a from g)` over a bigint `g.a`, and the EXISTS and
      NOT EXISTS forms): `=` is then the cross-type `int48eq` and kin,
      hashable members of the one `integer_ops` family, so the clause
      prints with no coercion (`sublink_join::hashed_equality`) and is
      priced as a same-type one is. Since 2026-11-30 a side the clause's
      `=` coerces is the cast over it (`sublink_join::coerced`, as
      `make_fn_arguments` puts it there), in the IN, EXISTS and NOT EXISTS
      forms: an expression key where the cast has a function (`(e.a)::
      double precision = f.a`), the column itself where it is a RelabelType
      (`(s.b)::text`); a cast of a column to any built-in type is a key,
      and a float4 hashes against a float8. Where the hash paths lose, the
      unpriced `Hash Semi Join` is still drawn: `select * from f where a in
      (select a from e) and b = 'v1'` is 15.20's `Hash Join
      (cost=37.25..53.25 rows=50 width=11)` with the `HashAggregate` outer.
      Since 2026-12-02 arithmetic with a float4,
      float8 or numeric operand is a key expression
      (`inexact_arithmetic`), each operand coerced to the input of the
      operator `oper_select_candidate` resolves: `a in (select a + 1 from
      f)` is 15.20's `Hash Join (cost=41.00..65.56 rows=500 width=7)` on
      `((e.a)::double precision = (f.a + '1'::double precision))`, and a
      real stays bare under the cross-type `float48pl` (`r.a + '1'::double
      precision`). A decimal constant (`a + 1.5`) is not read yet. (2)
      Wider shapes still print the scan: a pair only a merge join takes (`t in (select a from dz)`
      over a timestamp and a timestamptz is a `Merge Semi Join`), a name
      against a text, an expression over two columns, an EXISTS whose correlation compares an
      expression (`not exists (select 1 from e e2 where e2.a + 0 = e.a)`,
      15.20's `Hash Anti Join (cost=27.50..133.88 rows=500 width=7)`), and
      an outer conjunct other than a comparison of an
      expression with a constant that the scan's filter does not hold
      whole. Outer conjuncts are pulled up with the sublink and filter that
      scan (`sublink_join::split_where`); one that does not lower is priced
      as an `ExprQual` (`SemiJoin::outer_exprs`).
      Backlog-ID: RP-411
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery hashing its outer side under its aggregate]
- [ ] **Some plans above an InitPlan's scan are still unpriced.** An
      uncorrelated FROM-less scalar subquery a column is
      compared with is an InitPlan (`secantus-pgplan/src/initplan.rs`), and
      its parameter a clause like any other since 2026-11-30
      (`WhereClause::Param` in `analyzed_where_with`): an index qual where
      the column is bare, one bound of a range, a Filter with no statistics
      where PostgreSQL coerces the column (`initplan::Coercion`). The scan
      is the path PostgreSQL keeps (`init_plan_scan_path`), analysed or not,
      on its own and under a Sort, a Limit, a DISTINCT (hashed, or a Unique
      over a Sort or an index scan in its order), a plain aggregate and a
      grouping (hashed, or a GroupAggregate over a Sort or an index scan in
      its order), over an indexed table too; a key an InitPlan's equality
      or a WHERE constant fixes is no pathkey (`grouping_choice` picks the
      path `add_path` keeps). Still open:
      (1) A grouping or DISTINCT over an indexed table where a key the
      WHERE's constants name is not fixed by them, or only some keys are
      fixed; a key the primary key determines, which
      `remove_useless_groupby_columns` drops (`group by a, b` over `k`
      prints `Group Key: k.a`); and a DISTINCT of several columns over an
      indexed table, whose index scans in order are floors
      (`PathWant::floor`), so the HashAggregate PostgreSQL keeps is not
      drawn. Each prints zeros.
      (2) A subquery with a FROM, a correlated one, or a sublink beside any
      other non-constant qual is still printed inline (`select * from e
      where b = (select b from k limit 1)`).
      (3) Unpriced: a join's ON InitPlan, a computed sort key, a sorted
      grouping by an expression, an argument
      with a function call (`sum(length(b))`, which `column_expr_cost`
      refuses), an Incremental Sort, a parameter cast by a call on an
      indexed column (`n = (select 5)` over a numeric `n`:
      `genericcostestimate`'s `qual_arg_cost`), pairs of types
      `initplan::coercion` does not know, and a text column's index, whose
      correlation is not modelled (a Sort is still priced where the index
      loses even at a correlation of 1, `PathWant::floor`).
      Measured on private 15.19 and 15.20 clusters.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a distinct of two columns above an initplan's scan is a hashaggregate], tests/backlog/test_rp_explain_costs.py::test_plan[a group by of a key the primary key determines above an initplan's scan], tests/backlog/test_rp_explain_costs.py::test_plan[an initplan with a from is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a sum of a function call above an initplan's scan is priced]
      Backlog-ID: RP-440
- [ ] **An index scan's Index Cond lists its column's quals in cost order.**
      `explain select * from k where a in (1, 2, 3) and a < 10` prints
      `Index Cond: ((a < 10) AND (a = ANY (...)))`; PostgreSQL 15.20 keeps
      the WHERE's order, `((a = ANY ('{1,2,3}'::integer[])) AND (a <
      10))`, and so `((a < 10) AND (a IS NOT NULL))` for `a < 10 and a is
      not null`. `explain_scan_quals` sorts the conjuncts as a Filter's
      (`order_qual_clauses` by cost, `order_scan_quals`), and
      `quals_on_scan` takes the index's from that list; an index's quals
      are `match_clauses_to_index`'s, the relation's `baserestrictinfo` in
      the WHERE's order (equivalence-class constants put back after). The
      Index Cond needs the conjuncts' written positions beside the sorted
      list. Measured on a private 15.20 cluster.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an index cond keeps the where's order]
      Backlog-ID: RP-1787
- [ ] **An index declared DESC is read in the wrong direction.** Over
      `create index dd_x on dd (x desc)`, `explain select x from dd order by
      x limit 1` prints `Index Only Scan using dd_x`; PostgreSQL 15.20 reads
      it `Backward`, and `explain select x from dd order by x desc limit 1`
      forwards. The presorted paths (`user_paths`' `presorted`, the ORDER BY
      block's `Scan Backward` rename, `join_order`'s) take every index as
      ascending (`IndexRelation` holds no `indoption`); the stored index's
      `key` has `-1` for a DESC column (`catalog_fill`'s `indoption`).
      `min(x)` over it is left an unpriced Aggregate
      (`index_leads_ascending` declines it), where PostgreSQL reads the
      index backwards for its InitPlan. Measured on a private 15.20 cluster.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a desc index read for an ascending order is read backward], tests/backlog/test_rp_explain_costs.py::test_plan[a min over a desc index reads it backward]
      Backlog-ID: RP-1788
- [ ] **A GROUP BY key projected twice is unpriced.** `explain select
      upper(b), upper(b), count(*) from e group by upper(b)` over an
      analysed table is a HashAggregate and Seq Scan at `cost=0.00..0.00
      rows=0 width=0`; PostgreSQL 15.20 prices it `(cost=22.50..22.65
      rows=10 width=72)` over `(cost=0.00..17.50 rows=1000 width=35)`: the
      second entry carries no sortgroupref, so `make_group_input_target`
      hands the scan the column it reads (`b`, 3 bytes) rather than the
      expression, and the output target computes the expression twice a
      group. A bare column projected twice (`select b, b, count(*) ...
      group by b`) is `(cost=20.00..20.10 rows=10 width=14)` over the
      plain scan. `scan_estimate::grouped_select_is_plain` declines both,
      on both the plain path and the InitPlan one. Measured on a private
      15.20 cluster.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a group by key projected twice is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a group by column projected twice is priced]
      Backlog-ID: RP-1791

## Found by batch 54 (2026-10-24)

Found while building `pg_identify_object` and its siblings (RP-199), and
fixed in the same batch; their tests in `tests/backlog/test_rp_batch54.py`
are regression tests. RP-217: `CREATE POLICY`, `ALTER POLICY`, `CREATE
STATISTICS` and `CREATE` / `ALTER PUBLICATION` read a table in another
schema as `public`'s (42P01), and a statistics object was always in
`public`. RP-218: a `regprocedure` with a schema-qualified argument type
(`textlen(pg_catalog.text)`) was 42883. RP-219: `to_regoper` and
`to_regoperator` were refused. RP-220: `x.*` over a function in FROM was
refused. RP-221: a domain constraint's `connamespace` was `public`'s.
RP-222: an unnamed `CREATE STATISTICS` (PostgreSQL 16's) was accepted, and
`IS JSON`'s syntax error did not quote the token as written. RP-223:
`pg_options_to_table('{a=1,b=2}')`, an untyped array literal, listed no
options.

## Found by batch 52 (2026-10-24)

Found while building `pg_describe_object` (RP-199) and RP-200. The gap
tests are scenarios in `tests/backlog/test_rp_batch52.py` and
`tests/backlog/test_rp_batch51.py`, measured on a private 15.19 cluster.
RP-204 (an executor-answered function in a PL/pgSQL expression), RP-206 (a
view over another schema's table had no rule dependency), RP-207 (an index
in another schema was listed in `public`), RP-208 (a built-in row type
printed as its oid), RP-209 (`plpgsql`'s extension oid), RP-210 (the
visibility functions) and RP-211 (`pg_operator` and `pg_rewrite` listed
none of PostgreSQL's rows) were found and fixed in the same batch; their
tests are regression tests.


## Found by batch 51 (2026-10-23)

Found while building operator classes, subscriptions and transforms
(RP-169). The gap tests are scenarios in `tests/backlog/test_rp_batch51.py`,
measured on a private 15.19 cluster. RP-201 (`shobj_description` answered
NULL for a database's or role's comment) was found and fixed in the same
batch, and RP-200 (a block's own index definitions) in batch 52; their
tests there are regression tests.


## Found by batch 50 (2026-10-23)

Found while building extended statistics (RP-099). RP-197
(`pg_get_statisticsobjdef` and its siblings were refused) and RP-198 (a
`real` cast to text printed as the double it is kept in) were found and
fixed in the same batch; their tests in `tests/backlog/test_rp_batch50.py`
are regression tests.

## Found by batch 48 (2026-10-23)

Found while building VACUUM and the free space map (RP-193). The gap tests
are scenarios in `tests/backlog/test_rp_batch48.py`, measured on a private
15.19 cluster. RP-195 (`pg_relation_size`) was found and fixed in the same
batch; its test there is a regression test.


## Found by batch 46 (2026-10-23)

Found while building the system columns (RP-069). The gap tests are
scenarios in `tests/backlog/test_rp_batch46.py`, measured on a private 15.19
cluster. RP-194 was found and fixed in the same batch, RP-192 in batch 47
and most of RP-193 in batch 48; their tests there are regression tests.


## Found while working RP-443 (2026-11-07)

Measured on a private PostgreSQL 15.19 cluster with `fe(a int, b text)`
and `fs(a int, c text)`, one row each.


## Found while working RP-451 (2026-11-07)

Measured on a private PostgreSQL 15.19 cluster with `fe(a int, b text)` and
`fs(a int, c text)`, one row each (`(1, 'x')`, `(1, 'y')`).

## Found while working RP-465 (2026-11-07)

Measured on a private PostgreSQL 15.19 cluster.

## Found while working RP-501 (2026-11-07)

Measured on PostgreSQL 15.19 (the data-modifying WITH on a private cluster).


## Found while working RP-486 (2026-11-07)


## Found while working RP-485 (2026-11-11)



## Found while working RP-472 (2026-11-07)


## Found while working RP-454 (2026-11-07)



## Found while working RP-479 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with `fs(a int, c text)`
holding `(1, 'y')`.


## Found while working RP-519 (2026-11-14)

Measured on a private PostgreSQL 15.19 cluster.

## Found while working RP-527 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp527.py`.


## Found while working RP-532 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with `fs(a int, c text)`
holding `(1, 'y')` twice, `(2, 'z')` and `(null, null)`, and `fk(k fs)`
holding `row(null, null)`, `row(1, null)`, `row(1, 'a')` and `null`. The
gap tests are in `tests/backlog/test_rp_found_rp532.py`.


## Found while working RP-590 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with the `_SETUP` in
`tests/backlog/test_rp_found_rp590.py`.

- [ ] **The `record_image` operators refuse some anonymous `record`
      fields, and some other field types.** `*=` .. `*>=` compare a
      record's fields by their binary images (RP-650): the scalar types in
      `record_image.rs`, json and xml (their text as written, 2026-11-25),
      jsonb (its `JsonbContainer`), the ranges and multiranges, built-in or
      user, over a subtype the module models (`range_serialize`'s
      `datum_write` layout, 2026-11-25), named composites (the
      `HeapTupleHeader` `heap_form_tuple` builds, a dropped attribute's
      slot included, 2026-11-27), anonymous records whose row type is
      known (2026-12-01, below) and arrays of any of those but bit /
      varbit are modelled. Every other type is 0A000 `a record_image
      comparison over a field of type ... is not supported yet` (point,
      tsvector and the other geometric and text-search types among them).
      An anonymous record's image carries the typmod the session blessed
      its row type with (`assign_record_type_typmod`), shared by the records
      whose field names, types, typmods and collations are equal
      (`equalTupleDescs`). `RowTypes` in `record_image.rs` only tells the
      row types of one comparison apart. Remaining, measured on PostgreSQL
      15.20, both 0A000:
      (1) an ordering the typmods decide (two different row types). They
      are numbered per session in the order the types are blessed, which is
      when a statement is planned and its executor started, not when a row
      is evaluated: an `EXPLAIN` and a CASE arm that never runs both bless,
      a `PREPARE` alone does not, and ROLLBACK and DISCARD ALL keep the
      numbers. So the fix is a session registry filled from a walk of the
      planned statement; filling it as rows are evaluated gives wrong
      orders.
      (2) a row type with a field that could carry a typmod or a collation
      (text, varchar, numeric, time, ...; `settled` lists the types that
      cannot): `'a'::varchar(5)` and `'a'::varchar(6)`, or `'a'::text` with
      and without `collate "C"`, make different row types, and a record
      value here keeps its fields' names and types only. The fix carries
      both on the record from its ROW expression, a substituted column's
      included.
      Verify: tests/backlog/test_rp_found_rp590.py::test_record_image_over_still_refused_field_types, tests/backlog/test_rp_found_rp590.py::test_record_image_orders_row_types_as_the_session_blessed_them
      Backlog-ID: RP-976

## Found while working RP-569 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with the `_SETUP` in
`tests/backlog/test_rp_found_rp569.py`: `d569nv` over `int` with a CHECK
`value > 0` added `NOT VALID` after `t569nv(a d569nv)` took `-1` and `5`;
`t569c(c char(3))` holding `'xy'`; `d569c` over `char(3)` and `t569d(a
d569c, i int)` holding `('a b', 1)` and `('xy', 2)`.


## Found while working RP-657 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with `create domain d657c as
char(3)`, `t657d(a d657c, i int)` holding `('a b', 1)` and `('xy', 2)`, and
`t657e(a d657c, i int)` holding `('e', 1)`. The gap tests are in
`tests/backlog/test_rp_found_rp657.py`. Since RP-657 a domain column keeps
its domain through a join, a WITH, a FROM subquery and a set operation all
of whose branches are of the domain (`domain_scope.rs`).


## Found while working RP-1341 (2026-12-01)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8 and the
Rust server over the same statements. The gap tests are in
`tests/backlog/test_rp_found_rp1341.py`.

- [ ] **A failed ALTER TABLE leaves its rows rewritten.** Outside a
      transaction block, an ALTER TABLE whose later action fails keeps what
      its earlier ones did to the rows, while the catalog keeps the old
      shape. `create table c (a int, b int, v int, primary key (a, b))`
      with two rows of `v = 3`, then `alter table c drop constraint c_pkey,
      add primary key (v)`: 23505 on both, but here `a` and `b` then read
      NULL in every row and a duplicate key is admitted; 15.20 changes
      nothing. This loses data. Each `apply_alter_rows` rewrite is atomic
      on its own (`replace_table_rows`), the statement is not. The fix runs
      the whole statement as one transaction, as a block does; the pending
      catalog entries (`note_uncommitted`), the heap and B-tree models and
      the write-conflict retry have to follow its rollback. Other
      multi-write DDL has the same shape (not measured).
      Verify: tests/backlog/test_rp_found_rp1341.py::test_a_failed_alter_table_leaves_the_rows_alone
      Backlog-ID: RP-1579

- [ ] **ON UPDATE CASCADE into a column of the child's PRIMARY KEY is
      XX000.** With `ch (x int references p on update cascade, n int,
      primary key (x, n))`, updating the parent's key re-keys the child's
      row on 15.20, and goes on to the tables that reference `ch`. Here it
      is `Performing an update on the path '_id.x' would modify the
      immutable field '_id'` and nothing changes (an int key, composite or
      not, and a `bpchar` one). `apply_referential_action`'s `reset` writes
      the key with `update_rows`; it needs `rekey_rows`, and then
      `check_referencing_updates` on the child's old and new rows. The
      action runs BEFORE the parent's row is written, so a key that
      references itself, or two tables that reference each other, would
      recurse without end: the order of the writes has to be PostgreSQL's
      (the row first, then the triggers).
      Verify: tests/backlog/test_rp_found_rp1341.py::test_a_cascade_reaches_a_child_primary_key_column
      Backlog-ID: RP-1580

- [ ] **A parent key changed only in its trailing blanks fires no ON UPDATE
      action.** `update p set a = 'k    '` over a `bpchar` key holding
      `'k  '` cascades the new value to the child on 15.20, and under ON
      UPDATE RESTRICT is 23503: `ri_KeysEqual` compares the parent's key
      bytewise. Here `check_referencing_updates` compares the trimmed keys
      and stops. NO ACTION must still pass, as the new key still matches
      the child (`ri_Check_Pk_Match`). Do the item above first: a cascade
      into a child's key column would turn from a no-op into its XX000.
      Verify: tests/backlog/test_rp_found_rp1341.py::test_a_parent_key_changed_only_in_its_blanks_cascades, tests/backlog/test_rp_found_rp1341.py::test_a_restricted_key_changed_only_in_its_blanks_is_refused
      Backlog-ID: RP-1581

- [ ] **MERGE's WHEN MATCHED misses a `bpchar` row whose blanks differ.**
      `merge into c using d on c.a = d.a when matched then update ...` over
      `'m'` and `'m  '` is `MERGE 1` on 15.20 and changes nothing here, on
      a plain column and on a single-column key; the same join in a SELECT
      or an UPDATE ... FROM matches. A composite key whose blanks differ
      was matched (one case measured). The cause is not traced.
      Verify: tests/backlog/test_rp_found_rp1341.py::test_merge_updates_a_row_matched_without_its_blanks
      Backlog-ID: RP-1582

- [ ] **A `bpchar` key column under a dotted, `$` or `__` name loses its
      blanks.** `create table c ("x.y" bpchar, b bpchar, primary key
      ("x.y", b))` keeps `b`'s blanks and not `"x.y"`'s; 15.20 keeps both.
      Such a name cannot be a field a filter addresses, so the column is
      stored only in its key field, trimmed
      (`Column::takes_written_bpchar_key`), and renaming a key column to
      such a name drops its values' blanks. It needs a field name of its
      own, apart from the column's. The DETAIL of its 23505 also prints
      `x.y` where 15.20 prints `"x.y"`.
      Verify: tests/backlog/test_rp_found_rp1341.py::test_a_bpchar_key_under_a_dotted_name_keeps_its_blanks
      Backlog-ID: RP-1583

- [ ] **pg_get_constraintdef leaves out a PRIMARY KEY's INCLUDE.** Over
      `primary key (a) include (v)`, in CREATE TABLE or ALTER TABLE, it is
      `PRIMARY KEY (a) INCLUDE (v)` on 15.20 and `PRIMARY KEY (a)` here.
      The columns an ALTER TABLE records are in `pk_include`, which the
      constraint's text does not read; CREATE TABLE's were not traced.
      Verify: tests/backlog/test_rp_found_rp1341.py::test_a_primary_keys_definition_prints_its_include
      Backlog-ID: RP-1585

## Found while working RP-1340 (2026-12-01)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8 and the
Rust server over the same statements. The gap tests are in
`tests/backlog/test_rp_found_rp1340.py`.

- [ ] **A UNIQUE over an array column refuses rows that only share an
      element.** With `a int[] unique` holding `{1,2}`, inserting `{1,3}`
      is 23505 here and accepted on 15.20; so are an all-`=` EXCLUDE
      (23P01), a UNIQUE over `(a, b)`, `text[]`, and `create unique index`
      over rows already holding both (`Key (a)=(1) is duplicated.`). A
      PRIMARY KEY is right. The constraint is a plain storage unique index,
      which is MULTIKEY over an array as `mongod`'s is: one key per element,
      where `array_eq` / `array_cmp` compare the whole value. The fix keys
      the whole array: the hidden expression field `unique_needs_expression`
      gives an unsized `bpchar` would be multikey too unless it wraps the
      array. The DETAIL shows one element (`Key (a)=(1)`) for the same
      reason.
      Verify: tests/backlog/test_rp_found_rp1340.py::test_a_unique_array_compares_the_whole_value
      Backlog-ID: RP-1556

- [ ] **A UNIQUE admits equal intervals and equal wide numerics that are
      stored differently.** `'1 day'` then `'24:00'` in an `interval`
      UNIQUE, PRIMARY KEY or all-`=` EXCLUDE is 23505 (23P01) on 15.20 and
      accepted here: the stored `{mon, day, us}` documents differ where
      `interval_eq` compares the span. So are `1e41::numeric` and the same
      value at `numeric(60,2)` in a UNIQUE or an EXCLUDE, since a numeric
      too wide for Decimal128 is stored by its text; a PRIMARY KEY catches
      that one (`wide_numeric_pk_conflict`). Duplicates are stored. The fix
      keys each by its comparison value.
      Verify: tests/backlog/test_rp_found_rp1340.py::test_a_unique_sees_equal_intervals, tests/backlog/test_rp_found_rp1340.py::test_a_unique_sees_equal_wide_numerics
      Backlog-ID: RP-1557

- [ ] **A partition's 23505 names the root's constraint from COPY and
      UPDATE.** Over `t` partitioned with a UNIQUE `(a, b)` and leaf `t1`,
      a duplicate from `COPY t`, `COPY t1` or `UPDATE t1` names
      `t1_a_b_key` on 15.20 and `t_a_b_key` here. INSERT is relabelled
      (`relabel_partition_error`); these paths do not call it.
      Verify: tests/backlog/test_rp_found_rp1340.py::test_a_partitions_violation_names_the_leafs_constraint
      Backlog-ID: RP-1558

- [ ] **A 23505 from MERGE, PL/pgSQL or an index build has no schema, table
      or constraint field.** 15.20 sends `public`, `t` and `t_a_key` from a
      MERGE and a `DO` block, and the index's name from `create unique
      index` (plain or over an expression), `add unique` and `add primary
      key`; here all three fields are missing. `PlError` carries none of
      them, so a SQL error crossing it (and `merge_rows`, which runs its
      writes through it) loses them; the index builds' `could not create
      unique index` errors never set them (`errtableconstraint`).
      Verify: tests/backlog/test_rp_found_rp1340.py::test_a_violation_through_merge_or_plpgsql_keeps_its_fields, tests/backlog/test_rp_found_rp1340.py::test_an_index_builds_violation_names_its_index
      Backlog-ID: RP-1559

- [ ] **A unique violation prints an expression key unpretty.** Over a
      unique index on `((a::bpchar))`, 15.20's DETAIL is
      `Key ((a::bpchar))=(k) already exists.` and here
      `Key (((a)::bpchar))=(k)`: `BuildIndexValueDescription` prints the
      keys with `pg_get_indexdef_columns(indexrelid, true)`, the pretty
      form, and `sqlKeys` holds `pg_get_indexdef`'s.
      Verify: tests/backlog/test_rp_found_rp1340.py::test_an_expression_key_is_printed_pretty
      Backlog-ID: RP-1560


## Found while working RP-1070 (2026-11-30)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8, full
EXPLAIN with costs, over analysed tables. The gap tests are in
`tests/backlog/test_rp_found_rp1070.py`.

- [ ] **OPEN -- EXPLAIN does not price a range over a column under an ICU
      collation.** Over `t text collate "en-x-icu"`, indexed, 2,030
      analysed rows (`'x'||(i%100)` and ten one-letter words three times
      each), `t < 'b'` is a Bitmap Heap Scan (`cost=4.32..12.38 rows=5`)
      on 15.20, and here an unpriced Seq Scan. An ordering comparison
      under a locale collation compares sort keys (`__coll_key`), a
      residual no storage filter or index serves; the estimate needs the
      histogram, now in the collation's order (RP-1500), compared under
      it, and `convert_string_datum`'s `strxfrm` of the DATABASE's
      `LC_COLLATE` (not the column's ICU collation) to place a constant
      in its bin. Only the plan differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_range_under_an_icu_collation
      Backlog-ID: RP-1806
- [ ] **OPEN -- An index under one collation serves a comparison under
      another.** Over `t text collate "en-x-icu"` with an index on `t`,
      `t = 'x1' collate "C"` is a Seq Scan (`cost=0.00..34.38 rows=20`,
      `Filter: (t = 'x1'::text COLLATE "C")`) on 15.20, which reads an
      index only under the clause's collation
      (`IndexCollMatchesExprColl`). Here the clause is planned as a plain
      storage filter, its `COLLATE "C"` lost, and the ICU index serves
      it: a Bitmap Heap Scan with no `Recheck Cond` or `Index Cond`
      printed (an unpriced Index Scan before RP-1500). The rows are
      right, as `"C"` and the ICU collation both compare `=` by bytes.
      The fix carries the clause's collation to the scan's choice of
      index. Only the plan differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_an_icu_index_does_not_serve_a_c_comparison
      Backlog-ID: RP-1807
- [ ] **OPEN -- EXPLAIN does not price a Sort or Aggregate over an
      indexed array's `=`.** Over `t int[]` with a B-tree index, 2,000
      analysed rows `array[i%100, 1]`, `select count(*) ... where t =
      array[1, 1]` is an Aggregate (`cost=22.63..22.64`) over a Bitmap
      Heap Scan on 15.20, and `... and b < 500 order by b` a Sort
      (`cost=22.68..22.69 rows=5`) over one. Here both are unpriced over
      a Seq Scan, the Aggregate through a Subquery Scan, where the same
      WHERE alone is priced as 15.20's Bitmap Heap Scan (RP-1501). Not
      yet traced; an array comparison is evaluated per row
      (`array_compare_is_per_row`), the likely place to start. A scalar
      `int` key's Sort and Aggregate are priced. Only the plan differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_prices_an_aggregate_over_an_array_key
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_sort_over_an_array_key
      Backlog-ID: RP-1815
- [ ] **OPEN -- An `IN` list of arrays is one Bitmap Index Scan, not a
      BitmapOr.** Over the same indexed `t int[]`, `t in (array[1, 1],
      array[2, 1])` is an `OR` of two `=` on 15.20 (`transformAExprIn`
      finds no array type of `integer[]` for a ScalarArrayOpExpr): a
      BitmapOr of two Bitmap Index Scans, `cost=8.88..26.48 rows=40`.
      Here the `OR` is the Index Cond of one Bitmap Index Scan
      (`cost=8.87..26.37`). The Recheck Cond is 15.20's. Only the plan
      differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_an_in_list_of_arrays_is_a_bitmap_or
      Backlog-ID: RP-1816
- [ ] **OPEN -- A two-dimensional array constant is printed unfolded and
      not priced.** Over the same indexed `t int[]`, `t = array[[1, 1]]`
      is an Index Scan (`cost=0.28..8.29 rows=1`, `Index Cond: (t =
      '{{1,1}}'::integer[])`) on 15.20. Here it is an unpriced Seq Scan
      printing `Filter: (t = ARRAY['{1,1}'::integer[]])`: the inner
      `ARRAY[...]` is folded, the outer one not. `t = '{{1,1}}'` is
      also unpriced. Only the plan differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_a_two_dimensional_array_key
      Backlog-ID: RP-1817
- [ ] **OPEN -- EXPLAIN does not price an array built from a column.**
      Over the same `t int[]`, `t = array[b, 1]` is a Seq Scan at
      `cost=0.00..42.00 rows=10` on 15.20 (no index qual; `eqsel` with a
      non-constant). Here the Seq Scan is unpriced. Only the plan
      differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_prices_an_array_built_from_a_column
      Backlog-ID: RP-1818
- [ ] **OPEN -- EXPLAIN does not price a semi join of keys of two
      collations, nor relabel its key.** `exists (select from b where
      b.t = a.a)`, over a default-collation text PRIMARY KEY `a.a` and an
      indexed `collate "C"` `b.t` (2,000 and 5,000 analysed rows), is a
      `Hash Semi Join (cost=140.50..199.00 rows=2000 width=4)` on 15.20
      with `Hash Cond: ((a.a)::text = b.t)`, the default-collation member
      relabelled to the class's collation as an inner join's is
      (`canonicalize_ec_expression`, RP-1502). Here the semi join is
      unpriced, as `hash_semi_join_of` declines any side whose key is
      indexed (one collation too: over a default-collation indexed `c.t`
      15.20's `Hash Semi Join` is priced alike and this one is not), and
      `sublink_join`'s clause prints `(a.a = b.t)`. Only the plan
      differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_a_semi_join_of_two_collations
      Backlog-ID: RP-1819
- [ ] **OPEN -- A Sort Key under a non-default collation does not name
      it.** Over `t text collate "C"`, `order by b, t` prints `Sort Key:
      b, t COLLATE "C"` on 15.20, and `order by t || 'x'` `Sort Key: ((t
      || 'x'::text)) COLLATE "C"`: `show_sortorder_options` prints the
      sort's collation wherever it is not its type's default
      (`get_typcollation`), a column's declared one included. Here the
      key is printed bare; the costs match. Every sort-key printer (Sort,
      Incremental Sort, Merge Append, a join's ORDER BY) reads the same
      rule.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_sort_key_names_a_non_default_collation
      Backlog-ID: RP-1820
- [ ] **OPEN -- EXPLAIN does not price a join filter on an indexed
      string key.** `a join b on b.t > a.a where a.b = 5`, over a
      default-collation text `a.a` and an indexed `b.t` (2,000 and 5,000
      analysed rows), is 15.20's `Nested Loop (cost=0.28..106.12
      rows=1667 width=4)` probing `Index Only Scan using b_t_idx` with
      `Index Cond: (t > a.a)`, `b.t` under one collation or `collate "C"`
      alike (an inequality makes no class, so nothing is relabelled);
      here the loop is unpriced, with the comparison its Join Filter.
      `param_index_inner` returns `Unmodelled` for any key with a
      collation, as the clause's collation, which an index must share
      (`IndexCollMatchesExprColl`), turns on the other operand too, and a
      `KeyBound` does not carry it: the fix derives it from the bound's
      other operand (`JoinFilter::operands`, its column's collation) with
      `clause_collation` as the hash join reads it since RP-1502's first
      part (2026-12-03), and reads only an index under that collation.
      Where none is (`b join a on a.a > b.t where b.b = 5`, whose `"C"`
      clause `a_pkey` may not serve) 15.20 keeps the Join Filter:
      `Nested Loop (cost=0.00..146.50 rows=667 width=4)`. Only the plan
      differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_join_filter_on_an_indexed_string_key
      Backlog-ID: RP-1502

## Found while working RP-1503 (2026-12-03)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8, full
EXPLAIN with costs, over analysed tables `g(a int, b int)` of 2,000
rows (unless the item says otherwise). The gap tests are in
`tests/backlog/test_rp_found_rp1503.py`.

- [ ] **OPEN -- EXPLAIN keeps a GROUP BY key the primary key makes
      redundant.** Over `g(a int primary key, b int)`, 1,000 rows,
      `select b, a, count(*) from g group by b, a` is a HashAggregate
      with `Group Key: a` at `cost=20.00..30.00 rows=1000 width=16` on
      15.20 (`remove_useless_groupby_columns`); here the key prints
      `b, a` and the plan is unpriced. `explain::plan_tree` builds the
      Group Key with no catalog to read the primary key from; the row
      order already drops the key (`hash_agg_order_over`).
      Verify: tests/backlog/test_rp_found_rp1503.py::test_a_key_beside_the_primary_key_is_dropped
      Backlog-ID: RP-1826
- [ ] **OPEN -- EXPLAIN draws a GROUP BY over an ordered index range as a
      HashAggregate.** Indexed on `b`, rows `i/2`, `select b, count(*)
      from g where b < 100 group by b` is a GroupAggregate
      (`cost=0.28..15.09 rows=202`) over an Index Only Scan of `g_b` on
      15.20; here it is an unpriced HashAggregate over an Index Scan. The
      cost model already declines to price the hash here: the
      GroupAggregate over the index path wins (`grouping_choice`).
      Verify: tests/backlog/test_rp_found_rp1503.py::test_a_group_by_over_an_ordered_range_is_a_groupaggregate
      Backlog-ID: RP-1827
- [ ] **OPEN -- EXPLAIN does not price a GROUP BY whose first key leads
      an index alone.** Indexed on `b` only, `select b, a, count(*) from g
      group by b, a` (rows `i%30, i%50`) is a HashAggregate at
      `cost=44.00..46.00 rows=200 width=16` on 15.20; here the plan is
      the same, unpriced. PostgreSQL weighs an Incremental Sort over the
      index scan (`add_paths_to_grouping_rel`), which `user_paths` does
      not model, so the pricing declines.
      Verify: tests/backlog/test_rp_found_rp1503.py::test_a_group_by_led_by_an_index_alone_is_priced
      Backlog-ID: RP-1828

## Found while working RP-1499 (2026-12-02)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8, full
EXPLAIN with costs, over analysed tables. The gap tests are in
`tests/backlog/test_rp_found_rp1070.py`.

- [ ] **OPEN -- EXPLAIN prints an indexed `= ANY` of an array as a
      Filter.** Over `a(n int, b int)` indexed on `n`, 2,000 analysed rows
      `i%200`, `n = any(array[1,2]::int[])` (or `any(array[1,2])`, or
      `any('{1,2}'::int[])`) is a Bitmap Heap Scan at 15.20's costs
      (`8.71..17.96 rows=20`), but its `Recheck Cond: (n = ANY
      ('{1,2}'::integer[]))` is printed as a `Filter:` and its Bitmap Index
      Scan has no `Index Cond`. The same IN list, `n in (1, 2)`, prints
      both. A `text` column is the same. Only the plan's text differs.
      Verify: tests/backlog/test_rp_found_rp1070.py::test_explain_any_of_an_array_is_an_index_cond
      Backlog-ID: RP-1804

## Found while working RP-1070 (2026-12-02)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8, full
EXPLAIN with costs, over analysed tables `(a int, b int, t text)` of 2,000
rows `(i, i, 'x'||i)` unless an item says otherwise. The gap tests are in
`tests/backlog/test_rp_found_rp1070_expr.py`. Since RP-1070 ANALYZE keeps
each index expression's statistics (`analyze_index_expressions`), and a
comparison of an expression an index keys alone is priced as its hidden
field (`index_expression_fields`).

- [ ] **OPEN -- A comparison of an indexed expression written through an
      alias does not read the index.** With `x_l` on `lower(t)`, `select *
      from x x where lower(x.t) = 'x5'` is `Index Scan using x_l on x x`
      (`cost=0.28..8.29`, `Index Cond: (lower(t) = 'x5'::text)`) on 15.20,
      and here an unpriced Seq Scan filtering every row; a join's `where
      lower(f1.t) = 'x5'` is the same (15.20: the Index Scan under a Hash
      Join, `cost=8.31..63.57`). `expr_where::rewrite` compares the
      deparsed operand with the index's expression, and `lower(x.t)` is
      not `lower(t)`. The rows are right; the scan reads the whole table.
      Verify: tests/backlog/test_rp_found_rp1070_expr.py::test_a_qualified_indexed_expression_reads_its_index
      Backlog-ID: RP-1792
- [ ] **OPEN -- A comparison of an indexed expression the index cannot
      serve is not estimated from the expression's statistics.** `lower(t)
      like 'x1%'` (in C.UTF-8 no B-tree serves LIKE) is a Seq Scan at
      `rows=1111` on 15.20, `examine_variable` finding the index's
      `pg_statistic` row for `lower(t)`; here it is unpriced, since
      `expression_index_could_match` declines an `ExprQual` over an
      indexed expression. The fix gives `ExprQual` the expression's stored
      statistics where an index keys it.
      Verify: tests/backlog/test_rp_found_rp1070_expr.py::test_a_pattern_over_an_indexed_expression_reads_its_statistics
      Backlog-ID: RP-1793
- [ ] **OPEN -- An index expression that returns a column's own datum is
      measured with a 4-byte header.** With an index on `coalesce(t, '')`,
      `pg_stats.avg_width` is 5 on 15.20 and 8 here: `coalesce` (like
      `nullif`, `greatest`, a CASE branch, a binary-coercible cast)
      returns the heap's datum with its 1-byte header, where a call such
      as `lower` makes a new value. `analyze_index_expressions` takes
      every value as computed.
      Verify: tests/backlog/test_rp_found_rp1070_expr.py::test_a_passed_through_index_expression_keeps_its_width
      Backlog-ID: RP-1794
- [ ] **OPEN -- An expression index's `relpages` is not its B-tree's.**
      Over 5,000 rows inserted after the indexes were made, `pg_class`
      holds 24 pages for an index on `lower(t)` and 16 for one on `(a *
      2)` on 15.20, and 15 for each here: the B-tree model
      (`btree_shape`) finds no type for the hidden field it keys, and the
      size it records is not the model's. Plans over these indexes match
      at these sizes; a scan reading many of their pages would not.
      Verify: tests/backlog/test_rp_found_rp1070_expr.py::test_an_expression_index_has_its_pages
      Backlog-ID: RP-1796
- [ ] **OPEN -- An index keying a column and an expression serves
      neither.** Over an index on `(a, lower(t))`, `a = 5` is an Index Only
      Scan (`cost=0.28..8.29`) on 15.20 and a Seq Scan here, and `lower(t)
      = 'x50'` a Seq Scan at `cost=0.00..41.00` there and unpriced here.
      `key_fields` maps only an index keyed on one expression alone to its
      hidden field, which holds a document of every key for this one.
      Verify: tests/backlog/test_rp_found_rp1070_expr.py::test_an_index_keying_a_column_and_an_expression_serves_both
      Backlog-ID: RP-1797

## Found while working RP-665 (2026-11-10)

Measured on a private PostgreSQL 15.19 cluster with the `_SETUP` in
`tests/backlog/test_rp_found_rp665.py`: `t665(a d665, c dc665, b int)`
over `create domain d665 as int` and `create domain dc665 as char(4)`.


## Found while working RP-670 (2026-11-09)

Measured on a private PostgreSQL 15.19 cluster with the `_SETUP` in
`tests/backlog/test_rp_found_rp670.py`: `t687(a d687, v varchar(3), w
dv687, c char(3))`, `d687` an `int` with `check (value > 0)` and `dv687` a
`varchar(3)`.


## Found while working RP-750 (2026-11-14)

Measured on PostgreSQL 15.19 (port 5415) with statements that create
nothing. The gap tests are in `tests/backlog/test_rp_found_rp750.py`.


## Found while working RP-570 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with `create domain d570c as
char(3)` and `t570(k int, t text, ta text[])` holding `(1, 'ab', '{ab}')`
and `(2, 'abcd', '{abcd}')`. The gap tests are in
`tests/backlog/test_rp_found_rp570.py`.


## Found while working RP-607 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with `create domain d607q
as int`. The gap tests are in `tests/backlog/test_rp_found_rp607.py`.


## Found while working RP-612 (2026-11-14)

Measured on PostgreSQL 15.19; none of it needs DDL. The gap tests are in
`tests/backlog/test_rp_found_rp612.py`.


## Found while working RP-552 (2026-11-14)

Measured on PostgreSQL 15.19 with `create domain pint as int check (value >
0)`, `create domain nnint as int not null`, `create type ctp as (a pint, b
text)` and `create table tct (c ctp, d pint[])` holding `('(1,x)', null)`.
The gap tests are in `tests/backlog/test_rp_found_rp552.py`.


## Found while working RP-1087 (2026-11-27)

Measured on PostgreSQL 15.19. The gap tests are in
`tests/backlog/test_rp_found_rp1087.py`.


## Found while working RP-1095 (2026-11-28)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster over
`create table p (k int, t text)`. The gap tests are in
`tests/backlog/test_rp_found_rp1095.py`.


## Found while working RP-1353 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster over
`create domain dint as int`, `create domain dpos as int check (value > 0)`
and `u (k int, dd dint, ad dint[], a int[], ...)`. The gap tests are in
`tests/backlog/test_rp_found_rp1353.py`.

- [ ] **A view column of a scalar domain is its base type in
      `pg_attribute`.** `create view v as select dd as x from u` gives `x`
      as `dint` on PostgreSQL 15.20 and `integer` here; so do a domain over
      an array (`darr`, here `integer[]`), `ad[1]` and
      `(array[dd, dd])[1]`. The row is filled from the described fields,
      and a RowDescription sends a domain as its base. The view's recorded
      `row_fields`, which its row type and `CREATE OR REPLACE VIEW`'s type
      check read, come from the same fields. `select_output_domains` knows
      a table's domain columns but not a view's, so a view over a view
      needs its inner view's columns too.
      Verify: tests/backlog/test_rp_found_rp1353.py::test_view_column_of_a_scalar_domain
      Backlog-ID: RP-1623
- [ ] **A set operation of a domain's array and its base's array is
      refused.** `select ad from u union all select a from u` is `dint[]`
      on PostgreSQL 15.20, and `integer[]` with the sides swapped
      (`select_common_type` keeps the first of two types that coerce each
      way); here both are 42804 `UNION types dint[] and integer[] cannot
      be matched`. `unify_set_op_type` judges an array by its element's
      oid, not its element's base. The rows need `coerce_array_to`, or an
      element the domain's CHECK refuses is returned.
      Verify: tests/backlog/test_rp_found_rp1353.py::test_union_of_a_domain_array_and_its_base_array
      Backlog-ID: RP-1624
- [ ] **`dint[] || int[]` is typed `dint[]`.** `array[dd] || array[k]` is
      `integer[]` on PostgreSQL 15.20 (`anycompatiblearray` picks the
      elements' common type, a domain by its base); here it is `dint[]`.
      Verify: tests/backlog/test_rp_found_rp1353.py::test_domain_array_concatenated_with_its_base_array
      Backlog-ID: RP-1625
- [ ] **`pg_get_viewdef` relabels a domain element appended to its own
      array.** `array_append(ad, dd)` and `ad || dd` print as written on
      PostgreSQL 15.20, with `u.dd` bare, as `anycompatible` resolves to
      the domain; here they print `(u.dd)::integer`.
      Verify: tests/backlog/test_rp_found_rp1353.py::test_viewdef_of_a_domain_element_appended
      Backlog-ID: RP-1626
- [ ] **A `VALUES` list is evaluated whole, past a LIMIT.**
      `select x from (values (1::dpos), ((-1)::dpos)) v(x) limit 1` is `1`
      on PostgreSQL 15.20, whose Values Scan evaluates each row as it is
      fetched; here every row is evaluated first, so it is the second
      row's 23514.
      Verify: tests/backlog/test_rp_found_rp1353.py::test_values_rows_past_a_limit_are_not_evaluated
      Backlog-ID: RP-1628
- [ ] **`COALESCE` of an interval and a time is accepted.**
      `coalesce('1 day'::interval, '10:00'::time)` is 42804 `COALESCE types
      interval and time without time zone cannot be matched` on PostgreSQL
      15.20 (categories T and D); here it answers the interval.
      Verify: tests/backlog/test_rp_found_rp1353.py::test_coalesce_of_an_interval_and_a_time
      Backlog-ID: RP-1627

## Found while working RP-1363 (2026-12-01)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1363.py`; each runs in a transaction it
rolls back.

- [ ] **`MERGE` refuses a three-part column reference to its target.**
      `merge into w using (values (1)) q(a) on public.w.id = q.a when
      matched then delete` is `MERGE 1` on PostgreSQL 15.20; here it is
      42P01 `invalid reference to FROM-clause entry for table "w"`, and
      the same for `s.w.id` after `merge into s.w`. `merge::plan` gives
      the target an alias in the queries it builds, which hides the
      relation from `schema_refs::check`.
      Verify: tests/backlog/test_rp_found_rp1363.py::test_merge_three_part_reference
      Backlog-ID: RP-1664
- [ ] **`ALTER TABLE | SEQUENCE IF EXISTS` of a missing relation sends no
      notice.** `alter table if exists nosuch add column y int` (and
      `rename to`, `rename column`, and each as `alter foreign table`)
      and `alter sequence if exists nosuch restart` send `relation
      "nosuch" does not exist, skipping` on PostgreSQL 15.20, the name
      without its schema; here nothing.
      Verify: tests/backlog/test_rp_found_rp1363.py::test_alter_if_exists_notice
      Backlog-ID: RP-1665
- [ ] **A `DROP ... IF EXISTS` notice loses the schema its table was
      written with.** `drop trigger if exists zz on s.w` sends `trigger
      "zz" for relation "s.w" does not exist, skipping` on PostgreSQL
      15.20 (`NameListToString`, so as written; `DROP RULE` and `DROP
      POLICY` the same); here it is `relation "w"`. The plan carries only
      the table's key, which a name the path resolved has too.
      Verify: tests/backlog/test_rp_found_rp1363.py::test_drop_if_exists_notice_names_the_table_as_written
      Backlog-ID: RP-1666
- [ ] **Some statements accept a missing relation.** `alter sequence sq
      owned by nosuch.a`, `grant usage on sequence nosuch to public`,
      `comment on trigger g on nosuch is 'x'` and a `CREATE` or `ALTER
      POLICY` whose USING reads `nosuch` are 42P01 `relation "nosuch" does
      not exist` with no position on PostgreSQL 15.20; here each answers
      its command tag. So does a `'nosuch'::regclass` in a policy's USING,
      an index key over an empty table, a statistics expression, and a trigger's WHEN, a
      publication's WHERE or `COPY ... FROM`'s (not in the gap test); all
      but the policy's have the literal's position there.
      Verify: tests/backlog/test_rp_found_rp1363.py::test_missing_relation_refused
      Backlog-ID: RP-1667
- [ ] **A view, index or composite type is not found as the relation it
      is.** On PostgreSQL 15.20 `lock table v`, `create table c (like v)`
      (or a composite type), `comment on column v.x is 'x'` and `alter
      table ix rename to iy` (an index) work, `select * from ix` is 42809
      `"ix" is an index`, and `lock table ix` is 42809 `cannot lock
      relation "ix"`. Here each is 42P01, or 42809 for the composite's
      LIKE. `comment on column ix.a` of an index is 42809 `cannot set
      comment on relation "ix"` there and 42P01 here (not in the gap
      test).
      Verify: tests/backlog/test_rp_found_rp1363.py::test_relation_of_another_kind
      Backlog-ID: RP-1668
- [ ] **A `pg_catalog.`-qualified missing relation loses its schema.**
      `select * from pg_catalog.nosuch` is `relation "pg_catalog.nosuch"
      does not exist` at 15 on PostgreSQL 15.20; here it is `relation
      "nosuch"` at 26, the planner reading a catalog by its `relname`.
      `missing_in_public` (`schemas.rs`) is the check `public` has; a
      catalog's needs to know every catalog the server answers.
      Verify: tests/backlog/test_rp_found_rp1363.py::test_pg_catalog_qualified_missing_relation
      Backlog-ID: RP-1669
- [ ] **A relation's error is placed at the wrong mention, or nowhere.**
      On PostgreSQL 15.20 `create table n as select * from n` is 42P01 at
      the second `n` (here the first), `create table c (a int references
      nosuch, b int default nextval('nosuch'))` at the literal (here at the
      REFERENCES, looked up later), `select * from public.comp` of a
      composite type is 42809 at `public` (here at `comp`), and `do $$
      begin insert into nosuch values (1); end $$` has internal position
      13 (here none).
      Verify: tests/backlog/test_rp_found_rp1363.py::test_relation_error_position
      Backlog-ID: RP-1670

## Found while working RP-1362 (2026-12-01)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1362.py`; each runs in a transaction it
rolls back.

- [ ] **Any role may change or drop a table it does not own.** As a role
      that neither owns `t` nor is a superuser, `drop table t`, `alter table
      t ...`, `create index on t`, `create policy`, `comment on table t`,
      and `create` / `alter` / `drop rule` on it all succeed. PostgreSQL
      15.20 answers each with 42501 `must be owner of table t` (`view v`
      for a view, `relation t` for `DROP RULE`). This is a security gap:
      `TRUNCATE` is refused, by its privilege, but `DROP TABLE` is not.
      Each statement's check sits at its own point in PostgreSQL's order
      (`RangeVarCallbackForAlterRelation`, `RangeVarCallbackForDropRelation`,
      `DefineQueryRewrite`), so one helper is called from each place.
      `ALTER VIEW` has one to start from (`must be owner of view`).
      Verify: tests/backlog/test_rp_found_rp1362.py::test_ddl_needs_the_tables_owner
      Backlog-ID: RP-1655
- [ ] **The other DDL on a system catalog is accepted.** `ALTER TABLE` (add
      a column, rename, enable a rule or row level security), `DROP TABLE`,
      `TRUNCATE`, `CREATE INDEX`, `CREATE POLICY` and `CREATE STATISTICS` on
      `pg_class` are 42501 `permission denied: "pg_class" is a system
      catalog` on PostgreSQL 15.20, with no position; here each answers its
      command tag (`ENABLE RULE` is the rule's 42704).
      `refuse_system_catalog` (`rules.rs`), which `CREATE RULE` and `ALTER
      RULE` use, is the check; each statement needs it at its own place in
      PostgreSQL's order. `CREATE TRIGGER` is refused there too, but was
      not compared: the built-in trigger function the probe named,
      `suppress_redundant_updates_trigger`, is 42883 here.
      Verify: tests/backlog/test_rp_found_rp1362.py::test_ddl_on_a_system_catalog_refused
      Backlog-ID: RP-1656
- [ ] **`public` cannot hold a relation of a catalog's name.** `create
      table public.pg_class (x int)` makes a table on PostgreSQL 15.20;
      here it is 42P07, as `public`'s names and the catalogs' are both
      stored bare. (A reference to a missing `public.pg_class` is 42P01
      as there, since RP-1363.)
      Verify: tests/backlog/test_rp_found_rp1362.py::test_public_can_hold_a_catalogs_name
      Backlog-ID: RP-1657
- [ ] **`CREATE RULE` does not find some of PostgreSQL's own relations, or their rules.**
      A rule on `information_schema.tables` is `CREATE RULE` on PostgreSQL
      15.20, on `pg_class_oid_index` 42809 `"pg_class_oid_index" is an
      index`, and on `pg_toast.pg_toast_1255` 42809 `relation
      "pg_toast_1255" cannot have rules`; here each is 42P01
      (`plan_create_rule` keeps only the relation's `relname`). The rules
      `initdb` makes, which `pg_rewrite` lists, are not found by name
      either: `create rule pg_settings_u ... to pg_settings` is 42710 there
      and `CREATE RULE` here, and `drop rule pg_settings_u on pg_settings`
      is `DROP RULE` there and 42704 here.
      Verify: tests/backlog/test_rp_found_rp1362.py::test_rule_on_postgresqls_own_relation
      Backlog-ID: RP-1658
- [ ] **`COMMENT ON TABLE` of a system catalog is 42P01.** `comment on table
      pg_class is 'x'` is `COMMENT` on PostgreSQL 15.20; here it is
      `relation "pg_class" does not exist` at 18. `comment on column
      pg_class.relname` is the same (not in the gap test).
      Verify: tests/backlog/test_rp_found_rp1362.py::test_comment_on_a_catalog
      Backlog-ID: RP-1659

## Found while working RP-1370 (2026-12-01)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1370.py`.

- [ ] **A composite type and its relation share one oid.** After `create
      type c as (a int)`, `pg_type.typrelid = pg_type.oid` is true here;
      on PostgreSQL 15.20 the relation draws its own oid, before the
      type's, as a table's does (RP-205). So `col_description` of the
      type's oid answers the attribute's comment here, and NULL there.
      `Statement::CreateComposite` mints one; `composite_relid` already
      reads a `relid`. So `COMMENT ON TYPE c`'s row in `pg_description`
      has `classoid` `pg_class` here (the oid is a relation's), `pg_type`
      there.
      Verify: tests/backlog/test_rp_found_rp1370.py::test_composite_relation_has_its_own_oid
      Backlog-ID: RP-1693
- [ ] **`COMMENT ON COLUMN`'s missing column does not name the relation as
      written, and a system column is missing.** `comment on column s.t.z
      is 'x'` is 42703 `column "z" of relation "s.t" does not exist` on
      PostgreSQL 15.20 (`NameListToString`, so `public.t` too, and for a
      composite type or a sequence); here it is `relation "t"`, by
      `unqualify_error`. `comment on column t.ctid is 'x'` of a table is
      `COMMENT` there and 42703 here.
      Verify: tests/backlog/test_rp_found_rp1370.py::test_comment_on_column_name_as_written
      Backlog-ID: RP-1694
- [ ] **A view's, materialized view's or sequence's comment is kept by its
      name.** After `comment on view v is 'old'`, `drop view v` and a new
      `create view v`, `obj_description('v'::regclass)` is `old` here and
      NULL on PostgreSQL 15.20; a dropped materialized view's is on a new
      table of its name too, and `alter view v rename to w` loses it
      (`old` there). A sequence's is never read back: `relation_oids_of`,
      which resolves the names in `COMMENT_COLLECTION`, lists none.
      PostgreSQL keeps each by the relation's oid (`pg_description`), and
      deletes it with the relation; an index's comment is kept so here
      (RP-923), and a user-defined type's on its catalog document (RP-1399).
      Verify: tests/backlog/test_rp_found_rp1370.py::test_sequence_comment_is_read_back, tests/backlog/test_rp_found_rp1370.py::test_comment_follows_its_relation
      Backlog-ID: RP-1695
- [ ] **`pg_temp.c` of a temporary composite type is no `regclass`.** After
      `create type pg_temp.c as (a int)`, `'pg_temp.c'::regclass` is 42P01
      `relation "pg_temp.c" does not exist` and `to_regclass('pg_temp.c')`
      is NULL; PostgreSQL 15.20 finds it by each. `'c'::regclass` works
      here, as does `pg_temp.t` of a table.
      Verify: tests/backlog/test_rp_found_rp1370.py::test_temp_composite_regclass
      Backlog-ID: RP-1696
- [ ] **A system catalog has no system columns.** `select count(xmin) > 0
      from pg_type` (or of `pg_class` or `pg_description`, or `ctid`) is
      42703 `column "xmin" does not exist`; on PostgreSQL 15.20 a catalog
      is a table with them.
      Verify: tests/backlog/test_rp_found_rp1370.py::test_catalog_system_columns
      Backlog-ID: RP-1697

## Found while working RP-1369 (2026-12-01)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1369.py`.

- [ ] **A policy outlives its table, and does not follow its rename.**
      After `create policy p on t`, `drop table t` leaves `p` in
      `pg_policy` here, and a new table `t` has it (`create policy p on t`
      is then 42710 `policy "p" for table "t" already exists`); after
      `alter table t rename to u` the policy is `t`'s still, its
      `polrelid` naming no relation. On PostgreSQL 15.20 the policy goes
      with the table and follows the rename, being kept by the table's
      oid. `__sql_policies__` is keyed by the table's name, and neither
      DROP TABLE nor RENAME touches it.
      Verify: tests/backlog/test_rp_found_rp1369.py::test_policy_follows_its_table
      Backlog-ID: RP-1680
- [ ] **Some names still reach `public` with `public` off the path.**
      After `create table public.t (a int); set search_path = s`,
      `to_regclass('t')` is `public.t` and `pg_relation_size('t')` a size
      here; PostgreSQL 15.20 answers NULL, and 42P01 `relation "t" does
      not exist` at the literal. `regclass_literal` (`schemas.rs`) knows
      only `::regclass` and the sequence functions. A table's own bare
      name in its REFERENCES (`create table public.n (a int primary key, b
      int references n)`) is 42P01 there too, and is accepted here.
      Verify: tests/backlog/test_rp_found_rp1369.py::test_name_still_reaching_public_off_path
      Backlog-ID: RP-1681
- [ ] **A statement that names a composite type as a relation gets the
      wrong answer.** With `c` a composite type, `alter table c rename
      column a to b` and `create table k (like c)` succeed on PostgreSQL
      15.20; `truncate c`, `comment on table c` and `create policy p on c`
      are 42809 `"c" is not a table`, `alter sequence c` `"c" is not a
      sequence`, and `alter table c rename to d` and `grant` `"c" is a
      composite type`. Here most are 42P01, and LIKE and TRUNCATE 42809
      `"c" is a composite type`. (`analyze c` and `vacuum c`, `CLUSTER`,
      `REINDEX`, `CREATE TRIGGER`, `CREATE STATISTICS`' detail and `ALTER
      TABLE`'s hint `Use ALTER TYPE instead.` differ too; not in the gap
      test.) The other way round, `alter type t rename attribute a to b`
      of a table or a view is `ALTER TYPE` there and an error here, `alter
      type v add attribute` of a view is 42809 `"v" is not a composite
      type` there and 42P01 here, and an `ADD ATTRIBUTE` of a missing type
      has the type's position there and none here.
      Verify: tests/backlog/test_rp_found_rp1369.py::test_composite_type_as_a_relation
      Backlog-ID: RP-1682
- [ ] **A by-name statement on a missing schema's relation is 42P01, not
      3F000.** `alter table nosch.t add column z int` (and `rename`,
      `alter sequence nosch.q restart`, `create policy p on nosch.t`,
      `alter type nosch.c add attribute z int`) is 3F000 `schema "nosch"
      does not exist` with no position on PostgreSQL 15.20
      (`LookupExplicitNamespace`); here it is 42P01 `relation "nosch.t"
      does not exist`. A FROM item's and a DML target's are 42P01 there.
      Verify: tests/backlog/test_rp_found_rp1369.py::test_by_name_statement_of_a_missing_schema
      Backlog-ID: RP-1683

## Found while working RP-1365 (2026-12-01)

Measured on a private PostgreSQL 15.20 cluster. The tests are in
`tests/backlog/test_rp_found_rp1365.py`.

- [ ] **An `ALTER` or a `COMMENT` of a missing `public.` type loses the
      qualifier.** `alter domain public.nosuchd set not null`, `alter type
      public.nosucht owner to postgres` and `comment on domain
      public.nosuchd is 'x'` are 42704 `type "public.nosuchd" does not
      exist` (`"public.nosucht"` for the type) with no position on
      PostgreSQL 15.20 (`TypeNameToString`); here the name is bare, and the
      COMMENT's has position 19. A DROP's keeps it since RP-1365, whose
      `TypeTarget` carries the name as written, and `comment on type`'s
      since RP-1399.
      Verify: tests/backlog/test_rp_found_rp1365.py::test_alter_of_a_missing_public_type
      Backlog-ID: RP-1702

## Found while working RP-1048 (2026-11-25)

Measured on PostgreSQL 15.20 with `create domain pint48 as int check (value
> 0)`, `create domain dia48 as int[]`, `create domain vd48 as varchar(3)`,
`create table t48 (p pint48, a dia48)` and `create table t48v (x vd48[])`.
The gap tests are in `tests/backlog/test_rp_found_rp1048.py`.


## Found while working RP-534 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster with `fs(a int, c text)`,
`create domain dfs as fs` and `fd(k dfs)` holding `row(null, null)`,
`row(1, null)`, `row(1, 'a')` and `null`.


## Found while working RP-500 (2026-11-07)

Measured on a private PostgreSQL 15.19 cluster with `fe(a int, b text)`.

## Found while working RP-316 (2026-11-02)

- [ ] **Every CREATE VIEW takes over a second.** Each one rebuilds
      `rule_trees`' catalog snapshot by running internal queries over the
      whole of `pg_namespace`, `pg_class`, `pg_attribute`, `pg_type`,
      `pg_proc` and the rest (`rule_trees.rs`, `text_rows`), to render the
      view's `pg_rewrite` tree. On an M-series Mac, `CREATE VIEW v AS SELECT a
      FROM t` takes 1.3 s (1.6 s before `system_relation_columns` was
      built once). PostgreSQL 15.19 takes about a millisecond. On a loaded CI
      runner, `test_rp_found_pgtest.py::test_view_columns_name_their_base_columns`
      went past its client's 10 s socket timeout twice on PR #2265, and
      again on PR #2332's `pg-oracle (server)` job (2026-11-04; that PR
      changes EXPLAIN only, and locally the test took 3.5 s), and on
      snapshot PR #2497's `pg-oracle (backlog)` job (`b8976e15`,
      2026-11-08), waiting for ReadyForQuery after the test's `CREATE
      VIEW`. (This was RP-606.)
      Since 2026-11-05 PostgreSQL's own rows (oid below 16384) are read
      once per process and only the user's on each call: 0.5 s in a debug
      build (1.3 s before). What is left is the user rows' reads, each
      through a virtual catalog that builds its system rows too before the
      `>= 16384` filter, cold after every DDL (`pg_attribute` 0.39 s of it),
      and a CREATE VIEW reads them twice (`statement_rule_refusal`, then
      `statement_rule_trees`). The snapshot should hold only what the view's
      tree references, as `SearchSysCache` looks rows up one by one, or be
      kept up to date as DDL changes the catalogs.
      Backlog-ID: RP-336
      Verify: none -- a wall-clock cost; a timing assertion would flake, so the measurement above is the evidence
- [ ] **OPEN -- `pgbench -i -s 1` took over 120 s once in CI.**
      `tests/backlog/test_rp_found_2026_10_20.py::test_client_tools`
      (RP-071's regression test) failed on PR #2356's `pg-oracle (server)`
      job (run 42077464172, job 127421380691; EXPLAIN costing only):
      `pgbench -i -s 1` against the server hit the test's 120 s
      `TimeoutExpired`. The runner was slow throughout (installing
      PostgreSQL 15 took about 19 minutes; the backlog step ran 996 s
      against 580-654 s on `main`'s runs of the same day), and the same
      test passed on `main`'s next run. Locally (macOS, release build,
      idle) the whole test takes 27 s. Not diagnosed: which phase of
      `pgbench -i` (the 100,000-row COPY, VACUUM, the primary keys) used
      the time is not in the log, so the next step is the server's log of
      a slow run with each statement's duration. Seen a second time on
      PR #2397's `pg-oracle (backlog)` job (run on commit 05d7a19c, RP-404
      and RP-408; 2026-11-06): pgbench had printed `creating tables...` when
      the 120 s ran out, and that job's backlog step took 1102 s against
      476 s on PR #2395's. Locally, a debug build of the same commit runs
      `pgbench -i -s 1` in 22 s, as does the commit before it.
      Backlog-ID: RP-380
      Verify: none -- seen once in CI; a timing that does not fail on demand

## Found fixing the READ COMMITTED move race (2026-11-07)

- [ ] **A move made inside a running statement still has the write window.**
      A READ COMMITTED block's move to a new snapshot now installs its guard
      and rolls back holding the write lock of every collection it has
      written, so no writer is between its guard check and its write
      (`rebase_user_transaction_to`, crates/secantus-storage/src/lib.rs). A
      move made mid-statement -- `rebase_active_transaction_to`, from a
      PL/pgSQL EXCEPTION block -- skips those locks, because the statement
      may already hold one of them (they are not re-entrant). There a writer
      past its check can still write a guarded row after the rollback, and
      the mover's replay then fails with 40001 after its hundred attempts,
      an answer PostgreSQL never gives at READ COMMITTED. Measured only for
      the statement-start move, where a forced interleaving reproduced the
      CI failure in all six writer shapes.
      Verify: none -- a timing window reachable only by forcing the interleaving through the storage test hook (`secantus_storage::set_test_hook`, as embedded.rs::a_write_cannot_slip_in_under_a_moving_transactions_guard does); no client-side gap test can hit it
      Backlog-ID: RP-495

## Found by batch 34 (2026-10-23)

Found while building `CREATE TEXT SEARCH CONFIGURATION` (RP-072). The gap
tests are scenarios in `tests/backlog/test_rp_batch34.py`, measured on a
private 15.19 cluster. RP-166 and RP-167 were found and fixed in the same
batch; their tests there are regression tests.

## Found by batch 26 (2026-10-22)

Found while making PostgreSQL 15's `pg_dump`, `pg_dumpall` and `psql` answer
as they do against PostgreSQL 15.19 (RP-070, RP-071). The gap tests are
scenarios in `tests/backlog/test_rp_batch26.py`, measured on a private 15.19
cluster.


## Found by batch 28 (2026-10-22)

Found while measuring `pg_depend` (RP-105) against PostgreSQL 15.19. The gap
tests are scenarios in `tests/backlog/test_rp_batch26.py`.

- [ ] **OPEN — `information_schema.data_type_privileges` and
      `element_types` take a quarter to half a second** (optimised build
      without LTO, a fresh database, `count(*)`, interleaved runs):
      `routines` 0.046 s, `parameters` 0.11 s, `data_type_privileges`
      0.25 s, `element_types` 0.43 s, where PostgreSQL 15.19 takes 10-50
      ms. The same build took 0.09, 0.21, 0.49 and 0.85 s before the
      follow-up (2026-10-27: a LATERAL built-in function scan planned once,
      `ExecReScanFunctionScan`; `nameconcatoid` as `name.c` has it; call
      resolution, operator operand checks, value-less node types and
      declared parameter types kept per planned expression; unread
      FROM-subquery outputs left out of materialised rows, and join leaves
      holding only carried columns; system views not trial-planned before
      pruning), 0.85, 1.0, 2.0 and 13.7 s before the top-ten batch's second
      pass, and 3.1, 2.2, 5.6 and 62 s before its first. Every row of the
      four views is the same as before and as 15.19's. What is left:
      - `element_types`' row IN is still a hashed SubPlan run while the
        statement is planned. PostgreSQL pulls it up
        (`convert_ANY_sublink_to_join`) and hash-joins the unique-ified
        inner (Unique over Sort); here that needs a semi-join in `joins` /
        `join_search`. Since RP-306 the pulled-up form, a join to
        `(SELECT DISTINCT ...)`, keys on the domain columns and answers
        (about 6 s in a debug build), so it is no longer refused by
        memory. Either way `element_types` costs at
        least `data_type_privileges`;
      - each view layer still materialises documents
        (`materialise_sub_cells`, `lateral_rows`): building BSON documents
        is the largest share left, about 25% of `routines`;
      - the evaluator still asks operand types with the value in hand on
        operator paths (`static_json_type`, `typed_string_operand`, the
        bpchar check), and a domain cast clones the domain for every row
        (`domains::user_domain`).
      Backlog-ID: RP-131
      Verify: none -- a performance budget; every answer matches PostgreSQL's

## Found by the corpus test (2026-10-21)


## Code structure (2026-10-19)

- [ ] **Rust PG server: `PgHandler` holds every piece of session state in
      one flat struct, and one function runs most statement types.** Found
      by a graphify knowledge graph of the repository: `PgHandler` ranks
      second by edge count (660, all read from the code) and is the largest
      bridge in the graph, linking 24 communities. Measured on origin/main
      at 2026-10-19:
      - the struct (`crates/secantus-pg/src/lib.rs`) has 77 fields: login,
        TLS and hba state, transaction state (savepoints, deferred FKs and
        triggers, transaction-local GUCs), portals and cursors, plan and
        Describe caches, LISTEN/NOTIFY queues, temp tables and large-object
        descriptors;
      - `lib.rs` is 44,633 lines with about 650 functions, and 44
        `impl PgHandler` blocks across 29 files add roughly 300 more;
      - `execute_inner_keys` is a single 4,743-line `match` with 106
        `Statement` arms, and `virtual_rows` (the catalog views) is 2,848
        lines.
      The hub is not avoidable: pgwire wants one per-connection type
      implementing `StartupHandler`, `SimpleQueryHandler`,
      `ExtendedQueryHandler` and `CopyHandler`. Splitting the methods into
      separate files is already done. What is missing is ownership of the
      state, because any method can read or write any field. The likely
      shape: sub-structs that each own their own rules (transaction,
      portals and cursors, connection security, notifications), and
      `execute_inner_keys` split into one function per statement family.
      Three groups are done, all in `txn_state.rs`. The open transaction's
      uncommitted tables, types and sequences are `PendingCatalog`, with
      one `clear`. Its cache-bypass marks (catalog changed, role written)
      are `TxnMarks`, with one `end`. Its deferred constraint checks and
      `SET CONSTRAINTS` modes are `DeferredChecks`, with one `clear`.
      Every transaction-end path calls all three. Those paths had each
      kept their own list, and the lists had drifted apart three times
      (RP-050, RP-051, RP-052). `savepoints`, `txn_failed` and
      `in_transaction` are still reset path by path, and some of those
      differences are deliberate, so read each path's comments before
      merging them.
      Neither touches pgwire, the wire protocol or the on-disk format. No
      client sees a different answer, so this is not a divergence. It is
      here because a change to transaction or savepoint state currently has
      to be checked against the whole file.
      Backlog-ID: RP-049
      Verify: none -- internal code structure; no answer differs from PostgreSQL

## Found while working RP-619 (2026-11-14)

Measured on a private PostgreSQL 15.19 cluster.


## Found while working RP-573 (2026-11-08)

Measured on a private PostgreSQL 15.19 cluster, each statement in a new
session. The gap tests are in `tests/backlog/test_rp_found_rp573.py`. Since
RP-573 a DECLARE's type is looked up at CREATE FUNCTION and before a DO
block runs (`check_plpgsql_declarations`), from the type text libpg_query
keeps; what follows is what that lookup does not yet check.


## Found while working RP-458 (2026-11-08)

Measured on PostgreSQL 15.19; none needs an object.


## Found while working RP-697 (2026-11-09)

Measured on a private PostgreSQL 15.19 cluster with the `_SETUP` in
`tests/backlog/test_rp_found_rp697.py`: `rn697(k int, a int, c text)` and
`ch697(k int, c char(3), v varchar(4))`.


## Found while working RP-726 (2026-11-09)

Measured on a private PostgreSQL 15.19 cluster with the `_SETUP` in
`tests/backlog/test_rp_found_rp726.py`: `ch726(k int, c char(3), v
varchar(4), t text)` holding `(1, 'y', 'y', 'y')` and `(2, 'ab', 'ab ',
'ab ')`.


## Found while working RP-732 (2026-11-09)

Measured on PostgreSQL 15.19 (the shared reference on port 5415): every
statement is VALUES-only and runs there as written. The gap tests are in
`tests/backlog/test_rp_found_rp732.py`.


## Found while working RP-782 (2026-11-10)

Measured on a private PostgreSQL 15.19 cluster (locale C.UTF-8, built
with ICU) with the `_SETUP` in `tests/backlog/test_rp_found_rp782.py`:
`xu782f` a domain over `text` `collate "und-x-icu"`, `xc782f` one
`collate "C"`.


## Found while working RP-816 (2026-11-11)

Measured on a private PostgreSQL 15.19 cluster.


## Found while working RP-860 (2026-11-14)

Measured on a private, freshly initdb'd PostgreSQL 15.19 cluster with the
`_SETUP` in `tests/backlog/test_rp_found_rp860.py` (`t860 (x int)`).


## Found while working RP-939 (2026-11-17)

Measured on PostgreSQL 15.19 (the shared reference on port 5415).


## Found while working RP-1052 (2026-11-25)

Measured on PostgreSQL 15.19 (the shared reference on port 5415). The gap
tests are in `tests/backlog/test_rp_found_rp860.py`.

## Found while working RP-1418 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster, where
every test in `tests/backlog/test_rp_found_rp1418.py` passes.

- [ ] **A temporary or unlogged sequence is stored as a permanent one.**
      `pg_class.relpersistence` is `p` where PostgreSQL has `t` and `u`. A
      temporary one is told by its schema and goes with its session, but
      nothing keeps UNLOGGED, so an unlogged one's `nextval` and `setval`
      take an xid (`sequence_needs_wal` knows the persistence of the table
      a sequence belongs to, not its own).
      Verify: tests/backlog/test_rp_found_rp1418.py::test_a_sequence_keeps_its_persistence
      Backlog-ID: RP-1715

- [ ] **A sequence's CACHE is recorded and not applied.** PostgreSQL
      gives each session CACHE values at a time (`SeqTable`'s `last` and
      `cached`), so two sessions taking turns at a CACHE 5 sequence get 1, 6,
      2, 7; here 1, 2, 3, 4. `sequences::next` is `nextval_internal` for a
      cache of one; what is missing is the fetch count and the session's
      table, which `setval`, ALTER SEQUENCE, a new relfilenode and DISCARD
      SEQUENCES each clear or reset.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_a_sequence_hands_out_its_cache
      Backlog-ID: RP-1716

- [ ] **`ALTER SEQUENCE ... NO MAXVALUE` / `NO MINVALUE` changes
      nothing.** PostgreSQL puts the type's bound back (and forgets the
      values already logged). Here `SequenceOptions` cannot tell it from the
      option not being given.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_alter_sequence_no_maxvalue_removes_the_bound
      Backlog-ID: RP-1717

- [ ] **A row `INSERT ... ON CONFLICT` skips takes an xid.**
      PostgreSQL checks the arbiter (`ExecCheckIndexConstraints`) before it
      writes anything. Here `insert_on_conflict` stamps the row and inserts
      it, then takes it back when that conflicts.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_on_conflict_checks_its_arbiter_before_it_writes
      Backlog-ID: RP-1718

- [ ] **Every ALTER TABLE takes ACCESS EXCLUSIVE.** PostgreSQL takes
      what its actions need (`AlterTableGetLockLevel`): SHARE UPDATE
      EXCLUSIVE for VALIDATE CONSTRAINT or SET WITHOUT CLUSTER, SHARE ROW
      EXCLUSIVE for ENABLE TRIGGER, and so on. Here `ddl_locks` takes mode 8
      for all, so they wait for readers, and take an xid when they change
      nothing.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_alter_table_takes_the_lock_its_actions_need
      Backlog-ID: RP-1719

- [ ] **GRANT on a type, a language or a database records
      nothing.** It answers GRANT, and `typacl`, `lanacl` and `datacl` stay
      NULL where PostgreSQL 15.20 adds the role.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_a_grant_on_a_type_a_language_or_a_database_is_recorded
      Backlog-ID: RP-1720

- [ ] **`ALTER STATISTICS ... SET STATISTICS` changes nothing.** It
      answers ALTER STATISTICS, and `stxstattarget` does not change.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_alter_statistics_records_its_target
      Backlog-ID: RP-1721

- [ ] **`INSERT INTO t SELECT` of fewer columns than `t` has is
      42601 when `t` has a conditional rule.** It is `table "__rule_in" has 1
      columns available but 2 columns specified`; PostgreSQL inserts the row,
      its other columns their defaults. Naming the columns works.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_an_insert_select_of_fewer_columns_through_a_rule
      Backlog-ID: RP-1722

- [ ] **A `FOR UPDATE` cursor locks its rows before they are
      fetched.** PostgreSQL locks each row as FETCH reaches it (`ExecLockRows`),
      so DECLARE alone locks none and takes no xid. Here the rows are
      locked, and the xid taken, before the first FETCH.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_a_locking_cursor_locks_a_row_as_it_is_fetched
      Backlog-ID: RP-1723

- [ ] **`CREATE SCHEMA public` succeeds.** PostgreSQL 15.20 answers
      42P06, and does nothing with IF NOT EXISTS. Here `public` has no row in
      `__sql_schemas__`, the one place CREATE SCHEMA looks, so it makes one.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_the_public_schema_exists_to_create_schema
      Backlog-ID: RP-1724

- [ ] **`pg_stat_activity.client_addr` and `client_port` are NULL.**
      PostgreSQL shows the connection's. The addresses are on the backend's
      entry (`BackendEntry::addrs`), which `inet_client_addr()` reads.
      Verify: tests/backlog/test_rp_found_rp1418.py::test_pg_stat_activity_shows_the_client
      Backlog-ID: RP-1725

## Found while working RP-1230 (2026-11-30)

Measured on a private, freshly initdb'd PostgreSQL 15.19 cluster. The gap
tests are in `tests/backlog/test_rp_found_rp1230.py`, whose expected
answers all pass on that cluster.

- [ ] **ALTER TABLE, REFRESH MATERIALIZED VIEW and CREATE OR REPLACE VIEW
      count one command id, whatever they make.** The `cmin` of a row
      written after a statement in its block is how many times the
      statement moved the command counter. CREATE TABLE, CREATE TABLE AS,
      materialized views, sequences, indexes, TRUNCATE, MERGE and the
      DROPs replay their steps (`command_counter.rs`, RP-1419); the rest
      of `ddl_command_ids` (heap.rs) still counts one. On PostgreSQL
      15.20 against here: `alter table t add column b text` on a table
      with no toast table 5 (1), `add column b int default 1` 3 (1), `add
      primary key (a)` 3 (1), `alter column a type bigint` 6 (1), `refresh
      materialized view` 6 (2), and a `create or replace view` that adds
      a column 3 (2). The fix replays each one's steps in
      `command_counter.rs`, as `ATRewriteCatalogs`' passes and
      `refresh_by_heap_swap` make them.
      Verify: tests/backlog/test_rp_found_rp1230.py::test_alter_and_refresh_take_the_command_ids_their_steps_do
      Backlog-ID: RP-1734

- [ ] **Some of the backend's own DEBUG messages are missing.** Sent: the
      transaction trace (DEBUG5), the Parse and Bind messages (DEBUG2),
      `RangeVarGetRelidExtended`'s `relation "x" does not exist` (DEBUG1)
      for a query's relation and a DROP's, and `reportDependentObjects`'
      `drop auto-cascades to X` (DEBUG2), from `findDependentObjects`'
      walk of `pg_depend` (`dependency.rs`). Still different from
      PostgreSQL 15.20:
      - an index build's lines at DEBUG1 (`CREATE TABLE / PRIMARY KEY will
        create implicit index "t_pkey" for table "t"`, `building index
        "t_pkey" on table "t" serially`, `index "t_pkey" can safely use
        deduplication`), a serial column's `CREATE TABLE will create
        implicit sequence "t_a_seq" for serial column "t.a"`, and ALTER
        TABLE's `verifying table "t"` are not sent;
      - `to_regclass('nosuch')` and `ALTER TABLE IF EXISTS nosuch` report
        the relation at DEBUG1 there and not here, and so does a statement
        a PL/pgSQL block or function runs, with that statement as the
        report's internal query and the block's CONTEXT;
      - a DROP's objects are reported in oid order, and this server
        derives the oids of defaults (`attrdef_oid`), of some constraints
        and of the RI triggers from names, so those lines come out of
        place (`drop table t` of `(a int default 1 check (a > 0))`: the
        default after the constraint);
      - a DROP of a function, trigger, rule, policy, extension or any
        other kind than a relation, type, domain or schema, or a column
        or constraint of a table, does not run the walk;
      - ANALYZE's DEBUG2 lines (`analyzing "public.t"`, then `"t": scanned
        0 of 0 pages, containing 0 live rows and 0 dead rows; 0 rows in
        sample, 0 estimated total rows`) and VACUUM FULL's (`vacuuming
        "public.t"`, `"public.t": found 0 removable, 0 nonremovable row
        versions in 0 pages`, and its transient heap's `drop auto-cascades
        to type pg_temp_NNN`) are not sent.
      Verify: tests/backlog/test_rp_found_rp1230.py::test_the_debug_messages_still_missing
      Backlog-ID: RP-1420

- [ ] **A database-wide VACUUM or ANALYZE has no transaction for a
      catalog.** On PostgreSQL 15.20 `get_all_vacuum_rels` lists every
      table, materialized view and partitioned table in `pg_class`,
      PostgreSQL's own included, and each is a relation of the command
      with transactions of its own (`use_own_xacts`): in a database of 87
      a bare `ANALYZE` traces 89 at DEBUG5, and a bare `VACUUM` one more
      for each of the 45 with a toast table (134). Here a user's tables
      have theirs (`PgHandler::vacuum`, RP-1421) and the catalogs are
      analysed in the last one (`analyze_catalogs`), so the same commands
      trace 18 and 23. The fix takes each catalog through `vacuum_rel` /
      `analyze_rel` in `pg_class`'s order, under the xid and command ids
      its statistics take.
      Verify: tests/backlog/test_rp_found_rp1230.py::test_a_database_wide_analyze_traces_a_transaction_for_each_catalog
      Backlog-ID: RP-1741

## Found while working RP-1437 (2026-12-02)

Measured on PostgreSQL 15.20 (a private cluster, as each needs DDL). The
gap tests are in `tests/backlog/test_rp_found_rp1437.py`.

- [ ] **A partition bound is not coerced to the key's type modifier.**
      `transformPartitionBoundValue` coerces each datum to the key column's
      type AND typmod (`COERCION_ASSIGNMENT`), so under a `numeric(10,1)`
      key `from (1.54) to (2)` is stored as `(1.5) TO (2.0)` and a row of
      `1.5` routes into it; here the datum is cast to the bare type
      (`prepare_partition`'s `canonical`), the bound stays `1.54`, and the
      row is refused 23514 `no partition of relation "tm" found for row`.
      The same coercion raises 22001 for an over-long `varchar(n)` /
      `char(n)` datum (an explicit cast would truncate instead) and rounds
      a `timestamp(p)`: the fix needs assignment coercion, not a cast to
      `format_type_text(ty, typmod)`.
      Verify: tests/backlog/test_rp_found_rp1437.py::test_a_bound_is_coerced_to_the_keys_typmod
      Backlog-ID: RP-1758

## Found while working RP-1436 (2026-12-03)

Measured on PostgreSQL 15.20 (ICU 79, a private cluster, as each needs
DDL). The gap tests are in `tests/backlog/test_rp_found_rp1436.py`.

- [ ] **The hash functions ignore a nondeterministic collation.**
      `hashtext('A' collate ci)` equals `hashtext('a' collate ci)` on
      PostgreSQL, `ci` case-insensitive: `hashtext` / `hashtextextended`
      / `hashbpchar` take the call's collation (`PG_GET_COLLATION`) and
      hash ICU's sort key (`collation::hash_key`, which a hash partition
      key uses since RP-1436). `hashfn::call` gets the argument's type but
      not its collation, so it hashes the bytes. The fix carries the
      call's input collation to the builtin.
      Verify: tests/backlog/test_rp_found_rp1436.py::test_the_hash_functions_hash_under_a_nondeterministic_collation
      Backlog-ID: RP-1836

- [ ] **A hash index is planned as an Index Only Scan.** A hash index
      returns no tuples (`hashhandler` leaves `amcanreturn` NULL), so
      `select t from h where t = 'A'` over `using hash (t)` is an `Index
      Scan` on PostgreSQL; here `EXPLAIN` prints `Index Only Scan`.
      Verify: tests/backlog/test_rp_found_rp1436.py::test_a_hash_index_scan_is_never_index_only
      Backlog-ID: RP-1837

- [ ] **A hash index under a nondeterministic collation is never used.**
      PostgreSQL's hash index over a `collate ci` column hashes ICU's sort
      key, so `t = 'A'` is an Index Scan that finds `'a'`. Here the plan is
      a Seq Scan at `cost=0.00..0.00 rows=0` (the rows are right):
      `hash_index.rs` keys by `hashpart::standard_hash`, the bytes, so it
      cannot serve the collation's equality. Keying it by
      `collation::hash_key` would.
      Verify: tests/backlog/test_rp_found_rp1436.py::test_a_hash_index_serves_a_nondeterministic_collation
      Backlog-ID: RP-1838

## Found while working RP-1054 (2026-11-25)

Measured on PostgreSQL 15.19 (the shared reference on port 5415). The gap
test is in `tests/backlog/test_rp_found_rp860.py`.


## Found while working RP-1082 (2026-11-28)

Measured on PostgreSQL 15.19 (the shared reference on port 5415). The gap
test is in `tests/backlog/test_rp_found_rp860.py`.


## Found while working RP-1459 (2026-12-02)

Measured on PostgreSQL 15.20 (a private cluster, as each needs DDL). The
gap tests are in `tests/backlog/test_rp_found_rp860.py`.

- [ ] **A statement a function runs takes no lock on what it reads.**
      PostgreSQL takes ACCESS SHARE on every relation a statement reads,
      whoever runs it: a PL/pgSQL or SQL function's `select count(*) from
      d` holds it on `d` to the transaction's end, and a read through a
      view holds it on the view and on each table under it. Here only the
      relations the client's SQL names are locked (`wait_for_table_locks`
      reads them off its text), so a DROP TABLE or ALTER TABLE of a table a
      function or a view read goes ahead beside the reader, where
      PostgreSQL waits (55P03 under `lock_timeout`). Writes do lock since
      RP-1459, by the planned statement's target, except a function's
      write to a partitioned table: a write to a partition is planned
      against its tree's root, so the root is not locked for a planned
      target, and only the partition the row reaches is. The faithful fix
      locks each nested statement's relations as the top level does, in
      the PL host (`PlHost::query` / `execute` / `returning`), the rule and
      CTE paths, and a view's expansion; DDL a function runs (an ALTER, a
      CREATE INDEX) needs its `ddl_locks` too. Not modelled: PostgreSQL's
      first UPDATE of a partition on a connection also takes ACCESS SHARE
      on the partition's parent, as its relcache builds the partition
      constraint (`generate_partition_qual`); a second does not.
      Verify: tests/backlog/test_rp_found_rp860.py::test_a_statement_a_function_runs_locks_what_it_reads
      Backlog-ID: RP-1773
- [ ] **A REPEATABLE READ write leaves its row out of an index made after its snapshot.**
      A transaction under REPEATABLE READ that took its snapshot (`select
      1`), then wrote a row once another session's `create unique index
      on d ((a + 0))` had committed, left the row out of the index here, so
      a second row of the key went in (`INSERT 0 1`); PostgreSQL 15.20 (a
      private cluster) refuses it, 23505, whether the write is the client's
      or a function's. PostgreSQL reads its catalog apart from the
      transaction's snapshot (relcache, catalog snapshots); this server's
      storage reads the index list through it (`list_indexes_shared` on the
      transaction's session), and an index the snapshot does not see is
      not maintained. A silent loss of a UNIQUE guarantee. At READ
      COMMITTED the statement's fresh snapshot sees the index, and a write
      that waited for the index's lock moves onto one (RP-1459); under
      REPEATABLE READ the data snapshot must stay. The faithful fix reads
      the index catalog committed, not through the snapshot, for writes
      (as `CatalogSnapshot` is), in `secantus-storage`; the MongoDB server
      links it.
      Verify: tests/backlog/test_rp_found_rp860.py::test_a_repeatable_read_write_keys_an_index_made_after_its_snapshot
      Backlog-ID: RP-1775

## Found while working RP-751 (2026-11-10)

Measured on PostgreSQL 15.19; none of it needs DDL. The gap tests are in
`tests/backlog/test_rp_found_rp751.py`.


## Found while working RP-833 (2026-11-15)

Measured on PostgreSQL 15.19 (the shared reference on port 5415). The gap
test is in `tests/backlog/test_rp_found_rp833.py`.


## Found while working RP-1018 (2026-11-17)

Measured on PostgreSQL 15.19 (the shared reference on port 5415). The gap
test is in `tests/backlog/test_rp_found_rp833.py`.


## Found while working RP-1234 (2026-12-02)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster. The gap
test is in `tests/backlog/test_rp_found_rp1234.py`.

- [ ] **The session's PL/pgSQL compile cache is keyed by the routine
      alone, not by `compute_function_hashkey`.** PostgreSQL keeps one
      compile per key -- the routine, the trigger (`trigOid`), the call's
      input collation and the polymorphic arguments' resolved types -- and
      each new key compiles, labelling the function under the search path
      of the moment. Here every call after the first reuses the first
      label: one trigger function behind two triggers, `f(text)` called
      with `COLLATE "C"` after a default-collation call, and
      `fp(anyelement)` called with an enum after an int, are each
      relabelled on PostgreSQL once the path has moved. RP-1234 keeps the
      compile CREATE FUNCTION made only where the validator's key is every
      call's (no trigger, no collatable or polymorphic input), so a
      polymorphic function called with `int4` (the type `plpgsql_validator`
      resolves `anyelement` to) misses it here. A call would need its
      input collation and its arguments' resolved types to key it.
      Verify: tests/backlog/test_rp_found_rp1234.py::test_each_compile_key_labels_its_own_compile
      Backlog-ID: RP-1779

## Found while working RP-1233 (2026-11-30)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster.


## Found while working RP-689 (2026-11-10)

Measured on a private, freshly initdb'd PostgreSQL 15.19 cluster with the
`_SETUP` in `tests/backlog/test_rp_found_rp689.py`: `t689(a d689, v
varchar(3), w dv689, c char(3))`, `d689` an `int` with `check (value > 0)`.



## Found while working RP-845 (2026-11-11)

Measured on PostgreSQL 15.19 (the shared reference on port 5415) with the
`_SETUP` in `tests/backlog/test_rp_found_rp839.py` and `"Over845"` a domain
over its `"Mx839"`.


## Found while working RP-692 (2026-11-10)

Measured on a private, freshly initdb'd PostgreSQL 15.19 cluster with the
`_SETUP` in `tests/backlog/test_rp_found_rp692.py`: `t692j(x numeric, k
int)` holding `(1.0, 1)`, and an empty `t692e(x numeric, k int)`. Since
RP-692 an INTERSECT or EXCEPT runs the plan PostgreSQL makes for it
(`setop_order.rs`): the input with fewer estimated groups first, hashed or
sorted as `choose_hashed_setop` prices them, each group's row the first
its first input gave.


## Found while working RP-727 (2026-11-10)

Measured on PostgreSQL 15.19 (the shared reference on port 5415): every
statement is VALUES-only and runs there as written. The gap tests are in
`tests/backlog/test_rp_found_rp727.py`.


## Found while working RP-849 (2026-11-11)

Measured on PostgreSQL 15.19 (the shared reference on port 5415): every
statement is VALUES-only and runs there as written. The gap test is in
`tests/backlog/test_rp_found_rp849.py`.



## Found while working RP-423 (2026-11-17)

Measured on PostgreSQL 15.19 (the shared reference on port 5415): every
statement is VALUES-only and runs there as written. The gap test is in
`tests/backlog/test_rp_found_rp423.py`.

- [ ] **`clamp_row_est` rounds a half away from zero.** PostgreSQL 15.19's
      `clamp_row_est` is `rint`, ties to even: `select max(x) from hv group
      by k having max(x) <> 5` over 300 groups (`hv(x numeric, k int)`,
      3,000 rows, `k = g % 300`, analysed) is `HashAggregate (... rows=298
      ...)`, 300 x 0.995 = 298.5. `costsize::clamp_row_est` uses
      `f64::round`, which makes it 299; every estimate that lands on an
      exact half with an even integer part is one row high. Measured on
      the 15.19 reference on port 5415.
      Verify: none -- no EXPLAIN this server prints reaches an exact half yet (its HashAggregate over a HAVING prints zeros); `setop_order::tests::having_selectivity_is_postgres` notes the case
      Backlog-ID: RP-1023

## Found while working RP-423 (2026-11-26)

Measured on PostgreSQL 15.20 (the shared reference on port 5415, upgraded
from 15.19): every statement is VALUES-only. The gap tests are in
`tests/backlog/test_rp_found_rp423.py`.

- [ ] **A regex whose NFA walks recurse past `max_stack_depth` is
      accepted.** `select 'a' ~ '^(?:a{255}){255}'` and the same regex in
      `regexp_replace` are 2201B "invalid regular expression: regular
      expression is too complex" on PostgreSQL 15.20; here they run. It is
      not the space budget (`REG_MAX_COMPILE_SPACE` is ported since
      2026-12-02 and refuses where 15.20 does, to the byte): it is
      `STACK_TOO_DEEP`, which `duptraverse`, `deltraverse`,
      `markreachable`, `markcanreach`, `emptyreachable`,
      `findconstraintloop`, `clonesuccessorstates` and the other recursive
      walks of `regc_nfa.c` ask, and which answers `REG_ETOOBIG` once the
      C stack is deeper than `max_stack_depth`. Measured on 15.20
      (Homebrew, arm64): `(?:a{255}){168}` compiles and `{169}` does not
      at the default 2MB; at 1MB `{85}` is refused; at 4MB and 7MB `{255}`
      compiles -- about 48.5 bytes of stack per state of the chain the
      copy walks. The port walks iteratively, and gives up modelling (no
      error) only where `clonesuccessorstates` nests past 500
      (`MAX_CLONE_DEPTH`).
      **Decision needed (2026-12-02):** the refusal depends on the C
      frames of the build that compiled PostgreSQL, so any model stands
      in for it. Options, most faithful first: (1) count each recursive
      walk's depth as `regc_nfa.c` recurses, charge each frame the bytes
      measured on 15.20 per function, and refuse against the session's
      `max_stack_depth` less what the statement already uses -- refuses
      where this build does, and moves with the GUC; (2) one measured
      bytes-per-state constant for every walk; (3) leave it accepted.
      Recommended: (1); the walks are already ported and need only the
      depth count, and `MAX_CLONE_DEPTH` would become the same check.
      Verify: tests/backlog/test_rp_found_rp423.py::test_a_regex_too_complex_to_compile
      Backlog-ID: RP-1305

## Found while working RP-1236 (2026-12-02)

Measured on PostgreSQL 15.20 (port 5415); every statement is VALUES-only or
a bare expression. The gap tests are in
`tests/backlog/test_rp_jsonpath_input_errors.py`.

- [ ] **A jsonpath scanner error's text is not `jsonpath_yyerror`'s.**
      `select '1a'::jsonpath` is 42601 "syntax error, trailing junk after
      numeric literal at or near "1a" of jsonpath input" where 15.20 has no
      `syntax error, ` prefix; the scanner's other errors (`'$."\u12"'`
      invalid unicode sequence, `'$.a."b'` unexpected end of quoted string)
      add the prefix and quote the WHOLE input where 15.20 quotes the token
      the scanner was on (`"\u12"`) or says `at end of jsonpath input`.
      The grammar's errors quote the token text this lexer kept, where
      15.20 quotes flex's `yytext` for the rule that returned it: a keyword
      or name ended by a blank is reported at the blank (`'strict lax $'`
      is at `" "`), and one ended by a special character or the end of the
      input (`'x'`) at `end of jsonpath input`. A numeric literal
      `numeric_in` cannot hold (`'$.a[1.5e999999]'`) is 22003 "value
      overflows numeric format" on 15.20, not a 42601. The fix is a port of
      `jsonpath_scan.l`'s rules and `jsonpath_yyerror`, each token keeping
      the `yytext` its rule leaves.
      Verify: tests/backlog/test_rp_jsonpath_input_errors.py::test_jsonpath_scanner_error_text
      Backlog-ID: RP-1808
- [ ] **`jsonpath = unknown` is accepted.** `select '$.a'::jsonpath =
      '$.b'` is false here; PostgreSQL 15.20 has no `=` (or any comparison)
      for jsonpath and refuses it, 42883 "operator does not exist: jsonpath
      = unknown" at the operator (24).
      Verify: tests/backlog/test_rp_jsonpath_input_errors.py::test_jsonpath_has_no_equality_operator
      Backlog-ID: RP-1809
- [ ] **An untyped literal no row reaches is never read by its type's
      input function.** `select 'x'::int from (values (1)) s(k) where
      false` is zero rows here; on 15.20 it is 22P02 at the literal (8), as
      are `k + 'x'`, `'$ ?? x'::jsonpath` and `'{}'::jsonb @? '$ ?? x'`
      under the same WHERE. `coerce_type` reads an untyped literal with the
      target's input function during parse analysis, before any plan, so
      the error does not depend on a row. This is not the planning-time
      constant-folding scope decision above: that is
      `eval_const_expressions`, which PostgreSQL's manual calls a quirk;
      this is the literal's type being decided, which always happens.
      Verify: tests/backlog/test_rp_jsonpath_input_errors.py::test_untyped_literal_is_read_while_parsing
      Backlog-ID: RP-1810

## Found while working RP-1066 (2026-12-03)

- [ ] **EXPLAIN ANALYZE of an index scan under a Limit prints no counts.**
      `explain (analyze, costs off, timing off, summary off) select * from
      k where a < 50 and b = 'v1' order by a limit 2` (`k` analysed, 1,000
      rows, `a` the primary key) prints `Index Scan using k_pkey on k` with
      no `(actual rows=...)` and no `Rows Removed by Filter`; a private
      PostgreSQL 15.20 cluster prints `(actual rows=2 loops=1)` and `Rows
      Removed by Filter: 9`, the rows the scan read in the index's order
      before the Limit stopped it. Bare too with no ORDER BY (`where a <
      50 limit 5`), with no WHERE (`order by a limit 5`), backwards past an
      OFFSET (`order by a desc limit 5 offset 2`: `actual rows=7`), and on
      an Index Only Scan, which also lacks its `Heap Fetches: 5`.
      `analyze_plain_scan` (join_analyze.rs) counts only a Seq Scan under a
      Limit; an index scan's needs the rows in the index's order, its
      Index Cond's rows read until the Limit's offset plus count pass the
      Filter. Found while working RP-1066.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a filtered index scan under a limit]
      Backlog-ID: RP-1844

## Found while working RP-966 (2026-11-17)

- [ ] **A merge join's input Sorts do not read `enable_sort`.** After
      `set enable_sort = off`, a Sort over one table's rows, above a join,
      under a WindowAgg or a Limit carries `disable_cost`, as PostgreSQL
      15.20's `cost_sort` adds it (`SortGucs`, `join_sort_cost`), and an
      index read in the ORDER BY's order wins over it. The Sorts
      `secantus-pgplan`'s join search prices for a merge join's inputs
      (`joincost::cost_sort` in `joincost.rs`, and the semi- and
      anti-join merges in scan_estimate.rs) read no setting, as that
      search reads no `work_mem` either (`WORK_MEM_BYTES`). Weighed
      against those, a join ordered by its key prints unpriced
      (`cost=0.00..0.00`) where PostgreSQL's plan is priced: `explain
      select * from e join k on e.a = k.a order by e.a` (`e`, `k` 1,000
      rows, `k.a` the primary key, analysed) is `Nested Loop
      (cost=0.28..15060.77 rows=1000 width=14)` with `Join Filter: (e.a =
      k.a)` over `Index Scan using k_pkey on k` and a `Materialize` of
      `e`, every Sort avoided; `select * from e e1 join e e2 on e1.a =
      e2.a order by e1.a` is `Sort (cost=10000000106.08..10000000108.58
      rows=1000 width=14)` over the Hash Join. Found while working RP-1066.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join ordered by its key under enable sort off reads the primary key], tests/backlog/test_rp_explain_costs.py::test_plan[a sort above a join ordered by its key under enable sort off carries the disable cost]
      Backlog-ID: RP-1315

## Found while working RP-1315 (2026-12-03)

- [ ] **A window ordered by a primary-key column prints `Sort Key: _id`.**
      `explain (costs off) select b, row_number() over (order by a) from k
      where b = 'v1'` (`k.a` the primary key) prints `Sort Key: _id`, the
      stored field; PostgreSQL 15.20 prints `Sort Key: a`. A PARTITION BY
      it is the same. ORDER BY's Sort maps the field back only through the
      select list (`order_key_text`), a window's not at all
      (`sort_key_text`, explain.rs), and neither knows the table's
      primary-key column. Unfiltered, `select a, sum(a) over (order by a)
      from k` is a `WindowAgg` over `Index Only Scan using k_pkey on k` on
      PostgreSQL; this server Sorts a Seq Scan by `_id`, and prices
      neither plan.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a window ordered by a primary key column sorts by its name], tests/backlog/test_rp_explain_costs.py::test_plan[a window ordered by a primary key column reads its index]
      Backlog-ID: RP-1847

- [ ] **A merge reading a unique index presorted against a sorted
      expression key is not drawn.** Since RP-1032 a join of an expression
      key against a unique column weighs, as PostgreSQL does, the merge
      reading the column's index in order against the expression side
      sorted (`unique_key_other_paths`), and the nested loop probing that
      index by the expression. Where either is the cheapest path,
      `hash_join_of` declines (`if expr_key { return None }` before the
      presorted merge, `!expr_key` on the parameterized nested loop): the
      plan prints unpriced rather than with an `Index Cond` or `Sort Key`
      never compared with PostgreSQL's. Neither was reached at any size
      measured: with no statistics on the expression `mergejoinscansel`
      reads the whole index, and the hash wins at 1,000 and at 100,000 rows
      a side, and at `work_mem = 64kB` (private 15.20 cluster,
      2026-11-26); the nested loop needs an outer side small enough that
      PostgreSQL still hashes it (`where e.a < 10`: Hash Join 37.70 against
      the loop's 60.16).
      Verify: none -- no shape measured reaches it: PostgreSQL hashes every join of an expression key against a unique column built so far, up to 100,000 rows a side and at the smallest work_mem
      Backlog-ID: RP-1128
- [ ] **EXPLAIN ANALYZE of a Sort under a computed select list, past
      `work_mem`, or over a join or an aggregate prints no `Sort Method`,
      and no counts below it.** Since RP-1296 a Sort over one table's Seq
      Scan (bare or with its Filter), at the top of the plan or under its
      Limit, prints them as a private PostgreSQL 15.20 cluster does
      (`join_analyze::analyze_plain_sort`: the quicksort, the bounded
      heap under a LIMIT, WITH TIES' extra row), on column keys and on
      ORDER BY expressions, each computed into the Sort's tuple as a
      column of the expression's type after the select list's (2026-12-03).
      Still bare: a select list with a computed column (`select a % 7 as m,
      b from w order by 1 limit 3`, PostgreSQL `top-N heapsort  Memory:
      25kB`; `count_plain_sort` declines any `sel.casts` entry, whose
      value and type the tuple would carry in its select-list place); a
      volatile or correlated ORDER BY expression, which the count would
      evaluate a second time; a sort past `work_mem` (`set work_mem =
      '64kB'`, 5,000 rows: `Sort Method: external merge  Disk: 328kB`, the
      tapes not modelled); and a Sort over a join or an aggregate.
      Found while working RP-1033.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a sort on a computed output column]
      Backlog-ID: RP-1296


## Found while working RP-1356 (2026-12-03)

- [ ] **EXPLAIN ANALYZE of a join to a pulled-up subquery draws a
      Subquery Scan with no counts.** `explain (analyze, costs off, timing
      off, summary off) select e.b, s.x from e left join (select a as x
      from e where a < 10) s on s.x = e.a` is in PostgreSQL 15.20 (a
      private cluster) the plain EXPLAIN's plan with counts: `Hash Cond:
      (e.a = e_1.a)`, the Hash's `Buckets` line, and `Seq Scan on e e_1
      (actual rows=9 loops=1)` with its Filter and `Rows Removed by
      Filter: 991`. Here `Hash Cond: (e.a = s.x)` over `Subquery Scan on
      s` over `Seq Scan on e`, no counts below the join and no Filter,
      though the plain EXPLAIN is PostgreSQL's (since RP-1356 for an
      indexed key's bound too).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a left join to a pulled-up subquery]
      Backlog-ID: RP-1855

## Found while working RP-1237 (2026-11-29)

- [ ] **A LEFT join on two hash clauses to, or from, a side keyed by a
      B-tree, whose WHERE tests one `IS NULL`, is an unpriced anti join.**
      `explain select * from e left join k on e.a = k.a and e.b = k.b
      where k.b is null` is in PostgreSQL 15.20 (a private cluster, the
      gap tests' analysed `e` and `k`) `Hash Anti Join (cost=30.00..52.50
      rows=1 width=14)` over two Seq Scans, `k` hashed; with `k`
      preserved (`k left join e ... where e.b is null`) the same costs.
      Here both print zeros: `hash_anti_join_of` prices several hash
      clauses (RP-1237) only where no key is a B-tree's, since over them
      `match_unsorted_outer` weighs a loop probing `k_pkey` on its one
      indexed clause with the other a qual of the probe, and a merge
      reading `k_pkey` presorted on its first clause, neither modelled
      for more than one clause.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on two hash clauses to a primary key is priced], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on two hash clauses from a primary key is priced]
      Backlog-ID: RP-1859

## Found while working RP-1071 (2026-11-26)


## Found while working RP-1387 (2026-12-03)

- [ ] **A domain column cast to its base type is planned as no cast.**
      `explain select * from dd join e on dd.a::int = e.a`, `dd.a` of a
      domain over `int`, is in PostgreSQL 15.20 (a private cluster, the gap
      tests' analysed `e` and `dd`) `Hash Join (cost=27.50..56.25 rows=1000
      width=14)`, `Hash Cond: ((dd.a)::integer = e.a)`: the cast is a
      RelabelType, which EXPLAIN prints and `examine_variable` looks
      through to the column's statistics. Here an unpriced Nested Loop
      (`explicit_cast_cost` prices no same-oid cast, and the column's
      `pg_type` is the base type). A WHERE prints `Filter: (a = 5)` for
      PostgreSQL's `Filter: ((a)::integer = 5)`, unpriced; a cast to the
      domain itself (`a::dint`) prints the same. RP-1387's EXPLAIN pass
      treats a domain column as of its domain, so it leaves these casts in.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join on a domain column cast to its base type is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a domain column cast to its base type prints the cast]
      Backlog-ID: RP-1920

## Found while working RP-1241 (2026-11-30)

- [ ] **EXPLAIN does not fold a numeric or text operator over constants.**
      `explain select * from e where a < 1.5 * 2` prints `Filter:
      ((a)::numeric < (1.5 * '2'::numeric))` under an unpriced `Seq Scan
      on e (cost=0.00..0.00 rows=0 width=0)`, and `... where b = 'v' ||
      '1'` prints `Filter: (b = ('v'::text || '1'::text))`. PostgreSQL
      15.20 (a private cluster, the gap tests' analysed `e`) prints
      `((a)::numeric < 3.0)` (cost=0.00..20.00 rows=333 width=7) and `(b =
      'v1'::text)`: `eval_const_expressions` folds any immutable operator
      over constants. Integer arithmetic is folded since RP-1391
      (`int_fold.rs`); `numeric_mul`'s scale rules, float output and `||`
      are not modelled there. A concatenation of a non-string constant is
      the same: `where 1 || 'x' = b` is `Filter: ('1x'::text = b)` there
      (`cost=0.00..17.50 rows=1`), here `(('1'::text || 'x'::text) = b)`
      unpriced; `true || 'x'` prints `((true)::text || 'x'::text)`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a filter's numeric constant operand is folded], tests/backlog/test_rp_explain_costs.py::test_plan[a filter's text constant operand is folded]
      Backlog-ID: RP-1937
- [ ] **A join on an expression over two columns of one side, or on a
      non-strict key under an `IS NULL`, is unpriced.** `explain select *
      from e join k on k.a + length(k.b) = e.a` is in PostgreSQL 15.20 (a
      private cluster, the gap tests' analysed `e` and `k`) `Hash Join
      (cost=27.50..58.75 rows=1000 width=14)`, `Hash Cond: ((k.a +
      length(k.b)) = e.a)`; here an unpriced Nested Loop: `expr_key_pair`
      (`scan_estimate.rs`) takes an expression over one column. `explain
      select * from e left join e e2 on e.a = coalesce(e2.a, 0) where e2.a
      is null` is there `Hash Right Join (cost=27.50..56.25 rows=1
      width=14)` under `Filter: (e2.a IS NULL)`: COALESCE is not strict,
      so the join stays outer (`reduce_outer_joins`). Here an unpriced
      Nested Loop Left Join: a LEFT join's WHERE over its nullable side is
      priced only where it makes the join an anti join
      (`left_anti_tests`). A call, COALESCE, CASE, NULLIF and GREATEST /
      LEAST over one column are hash and merge keys already.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression over two columns of one side is a hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a left join on a coalesce key under an is null is a hash right join]
      Backlog-ID: RP-1393

## Found while working RP-1393 (2026-12-03)

- [ ] **EXPLAIN prints a CASE across lines.** `explain (costs off) select
      * from e where case when a > 0 then a else 0 end = 5` is in
      PostgreSQL 15.20 (a private cluster, the gap tests' analysed `e`)
      `Filter: (CASE WHEN (a > 0) THEN a ELSE 0 END = 5)`; here the CASE
      is laid out on four lines, as `pg_get_viewdef` prints it. EXPLAIN
      deparses with no pretty flags (`deparse_expression`'s
      `prettyFlags` 0), so `appendContextKeyword` adds no newline, and the
      CASE code adds a space before each WHEN, ELSE and END itself;
      `ruleutils::Printer::keyword` always indents
      (`PRETTYFLAG_INDENT`), whichever `explain_*` entry point built it.
      A Hash Cond or Join Filter over a CASE is the same.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a case in a filter is printed on one line]
      Backlog-ID: RP-1946

## Found while working RP-1390 (2026-12-03)

- [ ] **A select-list or ORDER BY expression is not charged for the
      coercions its operators add or for its casts.** `explain select a ||
      'x' from e` is in PostgreSQL 15.20 (a private cluster, the gap tests'
      analysed `e`) `Seq Scan on e (cost=0.00..22.50 rows=1000 width=32)`:
      the inlined `anytextcat` casts `a` to text, an `int4out` and a
      `textin` a row beside `textcat`. Here 17.50; `a + 1.5` is 20.00 there
      (`numeric(int4)`) and 17.50 here, and `a::text || 'x'` is unpriced.
      An ORDER BY on `a || 'x'` under a select list of `b || 'x'` is a
      `Sort (cost=74.83..77.33 ...)` over a 25.00 Seq Scan there, 69.83 and
      20.00 here. `scan_estimate::expr_ops` prices a select-list entry
      untyped, every operator one `cpu_operator_cost`, and declines a cast.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a select list concatenating an integer is charged its cast], tests/backlog/test_rp_explain_costs.py::test_plan[a select list adding a numeric to an integer is charged its coercion], tests/backlog/test_rp_explain_costs.py::test_plan[a select list concatenating a cast integer is priced]
      Backlog-ID: RP-1933
- [ ] **An equality of two expressions of one row that shares a member
      with another equality is not merged into one equivalence class.**
      `explain select * from e where a || 'x' = b and b = 'v1'` is in
      PostgreSQL 15.20 (a private cluster, the gap tests' analysed `e`)
      `Seq Scan on e (cost=0.00..27.50 rows=1 width=7)`, `Filter: ((b =
      'v1'::text) AND (((a)::text || 'x'::text) = 'v1'::text))`:
      `process_equivalence` merges the two classes and
      `generate_base_implied_equalities` derives a clause of each member
      with the constant. `a || 'x' = b and upper(b) = b` is `Filter: ((b =
      upper(b)) AND (((a)::text || 'x'::text) = b))` (cost 30.00). Here
      each prints its WHERE as written, unpriced (RP-1390 prices such an
      equality only alone in its class, `merges_class`). The same
      merge over constants is wrong already: `a + 1 = 5 and a + 1 = 3` is
      a `Result` with `One-Time Filter: false` there, and `a * 2 = a + 1
      and a + 1 = 5` filters by `((a * 2) = 5) AND ((a + 1) = 5)`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an expression equal to a column fixed by a constant is merged into its class], tests/backlog/test_rp_explain_costs.py::test_plan[two expression equalities sharing a column are one class]
      Backlog-ID: RP-1934
- [ ] **A join on a bare key the comparison coerces is unpriced.** `explain
      select * from e join e e2 on e.a = e2.a::numeric` is in PostgreSQL
      15.20 (a private cluster, the gap tests' analysed `e`) `Merge Join
      (cost=129.66..239.66 rows=5000 width=14)`, `Merge Cond:
      (((e.a)::numeric) = ((e2.a)::numeric))`, each side Sorted on its
      numeric key; `e.a + 1.5 = e2.a` is the same at 254.66. Here an
      unpriced Nested Loop with that condition as its Join Filter:
      `expr_equalities` takes a bare column as a key only uncoerced, and
      the `=` between an `int4` and a `numeric` makes `(e.a)::numeric` of
      it (`make_fn_arguments`). `e.a = round(e2.a)` is the same over
      `float8` (`round(float8)`, a Merge Join at 254.66 there).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join on an integer key equal to a numeric cast is a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[a join on an integer key equal to a numeric expression is a merge join]
      Backlog-ID: RP-1935

## Found while working RP-1389 (2026-12-03)

- [ ] **An anti join on an expression key beside a second merge clause is
      unpriced.** `explain select * from e left join e e2 on e.a = e2.a +
      1 + 1 and e.b = e2.b where e2.b is null` is in PostgreSQL 15.20 (the
      gap tests' analysed `e`) `Merge Anti Join (cost=129.66..155.66
      rows=500 width=14)`, `Merge Cond: ((e.a = (((e2.a + 1) + 1))) AND
      (e.b = e2.b))`, both inputs sorted on both keys; here an unpriced
      `Hash Anti Join`. `hash_anti_join_of` prices a merge on one clause
      only (RP-1389): over several, `sort_inner_and_outer` leads with each
      clause in turn, each with its own `mergejoinscansel`. With `where
      e2.a is null` it is not an anti join here at all (RP-1924).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on an expression key and a second clause is a merge anti join]
      Backlog-ID: RP-1930
- [ ] **An anti join on an expression key whose preserved side's key
      leads a B-tree is unpriced.** `explain select * from k left join e
      on k.a = e.a + 1 + 1 where e.a is null` is in PostgreSQL 15.20 (the
      gap tests' analysed `e` and `k`) `Merge Anti Join
      (cost=65.10..135.60 rows=500 width=14)`, reading `k_pkey` presorted
      (`match_unsorted_outer`) against a Sort of `e` on the expression;
      with one operator (`e.a + 1`), `(cost=65.10..130.60 rows=500
      width=14)`. Here both are an unpriced `Nested Loop Anti Join`:
      `hash_anti_join_of` weighs a merge only where neither key leads an
      index (RP-1389).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on an expression key from a primary key is a merge reading its index]
      Backlog-ID: RP-1931

## Found while working RP-1388 (2026-12-03)

- [ ] **An anti join on a cast or expression key beside a column pair is
      a LEFT join, unpriced.** `explain select * from e left join e e2 on
      e.a::bigint = e2.a and e.b = e2.b where e2.a is null` is in
      PostgreSQL 15.20 (a private cluster, the gap tests' analysed `e`)
      `Hash Anti Join (cost=30.00..57.06 rows=500 width=14)`, as is `e.a
      + 1 = e2.a` in the cast's place; here a `Hash Left Join` with
      `Filter: (e2.a IS NULL)` and every cost zero. `left_anti_tests`
      takes an expression key as strict in the tested column only where it
      is the ON's one clause (`equi.is_empty()`), and `left_anti_key` is
      read by the executor's plan as well as EXPLAIN, so widening it moves
      more than the estimate. `hash_anti_join_of` also still declines a
      further clause of two types (`x.pg_type != y.pg_type`), which the
      inner join's `hash_join_of_with` no longer does (RP-1388). The
      column-pair form is priced (RP-1237).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on a cast key beside a column pair is a hash anti join], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on an expression key beside a column pair is a hash anti join]
      Backlog-ID: RP-1924

## Found while working RP-980 (2026-11-17)

## Found while working RP-981 (2026-11-17)


## Found while working RP-971 (2026-11-17)


## Found while working RP-1413 (2026-12-03)

- [ ] **A join side whose OR is on its own join key, which an index
      leads, is unpriced.** `explain select * from e join k on e.a = k.a
      where (k.a = 7 or k.a = 5)` (`k (a int primary key, b text)`, 1000
      analysed rows) is in PostgreSQL 15.20 `Hash Join (cost=12.83..30.46
      rows=2 width=14)` over a hashed `Bitmap Heap Scan on k
      (cost=8.57..12.80 rows=2 width=7)` of a BitmapOr of two `k_pkey`
      scans. Here every cost is zero over a Seq Scan. The side takes the
      BitmapOr where its OR is on another column (RP-1413), but over its
      join key the side's index leads with the key (`key_indexed`), and
      `key_index_by` declines a WHERE whose OR names an indexed column:
      the key index's ordered and parameterized paths under that OR (a
      Filter on a plain index scan, a BitmapAnd beside the join's
      parameter) are not modelled, so `hash_join_of_with` has no
      `key_index` to weigh and declines.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join side's or on its own indexed key]
      Backlog-ID: RP-1952

- [ ] **A join side whose key a constant fixes, read through a BitmapOr,
      is unpriced.** `explain select * from e join i on e.a = i.a where
      i.a = 5 and (i.b = 'v1' or i.b = 'v2')` (an index on `i.b`) is in
      PostgreSQL 15.20 `Nested Loop (cost=9.80..35.81 rows=1 width=14)`
      over `Seq Scan on e` (`Filter: (a = 5)`) and `Bitmap Heap Scan on i
      (cost=9.80..18.30 rows=1 width=7)` of a BitmapOr, `Filter: (a =
      5)`; `e.a = 5` in place of `i.a = 5` plans alike. Here an unpriced
      Hash Join over Seq Scans. The constant joins the key's equivalence
      class, so the side is priced by `fixed_side`, whose
      `cheapest_side_scan` / `cheapest_filtered_scan` decline a BitmapOr;
      their other consumers (the nested loops') name an index alone.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join side its key's constant fixes read through a bitmap or]
      Backlog-ID: RP-1953

- [ ] **A side read through a bitmap scan is unpriced in a semi join and
      a three-table chain.** With an index on
      `i.b`, PostgreSQL 15.20 reads `i` through a Bitmap Heap Scan in
      `explain select * from e where e.a in (select i.a from i where (i.b
      = 'v1' or i.b = 'v2'))` (`Hash Semi Join (cost=20.27..40.01
      rows=190 width=7)`) and in `... from e join i on e.a = i.a join e e3 on
      e3.a = i.a where (i.b = 'v1' or i.b = 'v2')` (`Hash Join
      (cost=43.30..63.95 rows=190 width=21)`); a single index's
      bitmap (`i.b = 'v1'`) too. Here each is unpriced over a Seq Scan.
      (A two-table join under a LIMIT over a bitmap side is priced since
      RP-1375.)
      Only a two-table join's hash side takes a bitmap path
      (`hash_side_or`, RP-1413): the semi join's drawing
      (`name_index_scans`, `inner_quals_on_semi_join`), the chain search's
      scans (`AnalysedSide::scan_index`, `merge_chain_joins`) and the
      nested pair's preserved scan name an index alone, and would draw a
      BitmapOr as `Index Scan using  on i`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a semi join's inner read through a bitmap or], tests/backlog/test_rp_explain_costs.py::test_plan[a chain's side read through a bitmap or]
      Backlog-ID: RP-1954

- [ ] **A two-table join reading only the other side's columns over a
      bitmap side is unpriced.** `explain select e.b from e join i on e.a
      = i.a where i.b = 'v1'` (an index on `i.b`) is in PostgreSQL 15.20
      `Hash Join (cost=12.43..32.17 rows=100 width=3)` over a hashed
      `Bitmap Heap Scan on i (cost=4.93..11.18 rows=100 width=4)`; here
      every cost is zero over a Seq Scan, though `select *` of the same
      join is priced (RP-1413). Which estimator declines the narrower
      target is not traced.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join reading the other side's columns over a bitmap side]
      Backlog-ID: RP-1955

- [ ] **A hash join over an index scan's side starts 0.01 early.**
      `explain select * from e join k on e.b = k.b where k.a < 100` is in
      PostgreSQL 15.20 `Hash Join (cost=27.78..149.13 rows=9900
      width=14)`; here `cost=27.77..149.13`, every child alike (the outer
      `Index Scan using k_pkey on k (cost=0.28..10.01 rows=99 width=7)`,
      the hashed `Seq Scan on e`). `k.a < 30` likewise (27.78..68.98).
      Measured on the build before RP-1413 too.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a hash join over an index scan's side]
      Backlog-ID: RP-1956

## Found while working RP-1242 (2026-11-30)

- [ ] **An ordering of rows in a scan's WHERE is unpriced.** `explain
      select * from e where (a, b) < (3, 'x')` is in PostgreSQL 15.20 `Seq
      Scan on e (cost=0.00..20.00 rows=2 width=7)`, `Filter: (ROW(a, b) <
      ROW(3, 'x'::text))`: `make_row_comparison_op` keeps any operator but
      `=` / `<>` over rows of two or more columns as a `RowCompareExpr`,
      which `clause_selectivity` prices by its first columns' operator
      (`rowcomparesel`). Here the Filter is right and every cost zero. (A
      row `=` / `<>` and a row's IN list are the columns' comparisons since
      RP-1415.)
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by an ordering of rows]
      Backlog-ID: RP-1959

- [ ] **IS DISTINCT FROM in a scan's WHERE is unpriced, and over rows is
      drawn as `(...)`.** `explain select * from e where (a is distinct
      from 3) or (b is distinct from 'x')` is in PostgreSQL 15.20 `Seq
      Scan on e (cost=0.00..20.00 rows=1000 width=7)`; here every cost is
      zero (`NOT (a IS DISTINCT FROM 3)` alike). `(a, b) is not distinct
      from (3, 'x')` is there `Filter: ((NOT (a IS DISTINCT FROM 3)) AND
      (NOT (b IS DISTINCT FROM 'x'::text)))` (`make_row_distinct_op`, an OR
      of the columns' DistinctExprs, under a NOT that `negate_clause`
      pushes down), `rows=1`; here `Filter: (...)` and every cost zero, and
      `(a, b) is distinct from (3, 'x')` alike. The rows' answers are
      right (1 and 999 rows over `(3, 'v3')`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by is distinct from], tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by rows not distinct]
      Backlog-ID: RP-1960

- [ ] **A row compared within a compared row is drawn as its columns.**
      `explain select * from e where ((a, b), a) = ((3, 'x'), 3)` is in
      PostgreSQL 15.20 `Filter: ((ROW(a, b) = '(3,x)'::record) AND (a =
      3))`, `cost=0.00..20.00 rows=1 width=7`: `make_row_comparison_op`
      compares the inner rows with `record_eq`, once, and does not recurse
      (`in_single.rs` keeps it so since RP-1415). Here `Filter: (((a = 3)
      AND (b = 'x'::text)) AND (a = 3))` and every cost zero.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a row compared within a row]
      Backlog-ID: RP-1961

- [ ] **A join whose WHERE restricts its float8, numeric or timestamp key
      is unpriced.** Over analysed `m (c numeric, d timestamp, f float8)`
      and a 500-row `j` of the same columns, `explain select * from m join
      j on m.c = j.c where m.c = 3` is in PostgreSQL 15.20 `Nested Loop
      (cost=0.00..61.06 rows=2500 width=40)` over `m`'s scan and a
      `Materialize` of `j`'s, each filtered by `c = '3'::numeric` (the
      equality joins the key's equivalence class); `m.f = j.f where m.f >
      3` is `Hash Join (cost=15.25..205.00 rows=15000 width=40)` and `m.d =
      j.d where m.d > '2020-01-05'` `Hash Join (cost=15.25..176.62
      rows=12500 width=40)`. Here each is that plan with every cost zero.
      The scans alone are priced, their stored filter an `$or` of storage
      forms that `secantus_pgplan::storage_comparison` reads back as the
      one comparison, and `keeps_join_clause` already takes a numeric `=`
      as an equality; the same joins without the WHERE are priced, so a
      join path declines the side's `$or` before it reaches the scan's
      pricing. Also unpriced: a comparison no value passes by PostgreSQL's
      order (`f > 'NaN'`, `c > 'NaN'`, `d > 'infinity'`, 15.20's `rows=1`),
      stored as `{$nor: [{}]}`, which names no column.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join whose where fixes its numeric key], tests/backlog/test_rp_explain_costs.py::test_plan[a join whose where bounds its float8 key], tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered past a float8 nan]
      Backlog-ID: RP-1416

- [ ] **A scan filtered by a comparison over a cast column is unpriced.**
      `explain select a from e where a = 5.0` (`e (a int, b text)`
      analysed, 1000 rows) prints `Seq Scan on e (cost=0.00..0.00 rows=0
      width=0)` over its `Filter: ((a)::numeric = 5.0)`; a private
      PostgreSQL 15.20 cluster prints `cost=0.00..20.00 rows=5 width=4` (no
      statistics on the cast expression: `eqsel`'s default 0.005), and a
      Sort over it (`order by b`) is unpriced too where PostgreSQL's is
      `cost=20.06..20.07 rows=5 width=7`. The cast keeps the column out of
      the constant's equivalence class (`constant_in_class`), so an ORDER
      BY of the column keeps its Sort: only the estimate is missing. Found
      while working RP-1348.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a comparison over a cast column]
      Backlog-ID: RP-1769

## Found while working RP-1027 (2026-11-26)


## Found while working RP-1134 (2026-11-28)

## Found while working RP-1243 (2026-11-30)


- [ ] **An OR over both sides of a hash join is unpriced beside an IN
      list, another join filter, a comma join's or a LEFT join's WHERE.**
      Measured on PostgreSQL 15.20 (`e` analysed, 1,000 rows), each a
      Hash Join priced and all zeros here: `where (e2.b in ('v1','v2') or
      e.b = 'v2')` (61.25, rows=280: the IN arm's `FilterKind` is
      `Other`); `where (e2.b = 'v1' or e.b = 'v2') and e2.b > e.b`
      (63.75, rows=63), whose Join Filter PostgreSQL also prints cheaper
      qual first, `((e2.b > e.b) AND ((e2.b = 'v1'::text) OR ...))`
      (`order_qual_clauses`), where this server keeps the written order;
      the comma join `from e e1, e e2 where e1.a = e2.a and (e2.b = 'v1'
      or e1.b = 'v2')` (61.25, rows=190); and above a LEFT join, the
      Hash Left Join's Filter `where (e2.b = 'v1' or e.b = 'v2')` (61.25,
      rows=190) and `where coalesce(e2.b, 'zz') = 'zz'` (58.75, rows=5).
      An OR whose arms each restrict one table is priced since RP-1432
      (`JoinFilter::or_arms`) as an inner join's WHERE or ON filter, and
      one with an arm joining the two tables since RP-1374 (`OrArm::Join`),
      in a comma join's WHERE too, beside an inequality there or not; the
      comma join and the inequality left here are ORs of restrictions.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a hash join filtered by an or with an in list arm is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a hash join filtered by an or beside an inequality is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a comma join filtered by an or over both sides is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join filtered above by an or over both sides is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a left join filtered above by a coalesce of its nullable side is priced]
      Backlog-ID: RP-1981

## Found while working RP-1431 (2026-12-04)

- [ ] **`NOT NOT EXISTS (...)` reduces an outer join.** `... e left join s
      on e.a = s.a where not not exists (select 1 from e e9 where e9.a =
      s.a)` stays a Hash Left Join on PostgreSQL 15.20:
      `pull_up_sublinks_qual_recurse` looks through no NOT but the one of
      a NOT EXISTS, so the sublink is a SubPlan, and only
      `eval_const_expressions` folds the double NOT away, after the pull
      up. Here the WHERE is folded first (`const_quals.rs`), the EXISTS is
      pulled up and the join made inner (the rows are the same, 300).
      Verify: tests/backlog/test_rp_nonnullable.py::test_a_double_not_exists_is_not_pulled_up
      Backlog-ID: RP-1976

- [ ] **A correlated reference in a subquery's JOIN ON beside one in its
      WHERE raises 42P02.** `select count(*) from e where exists (select
      1 from e e9 join e e8 on e8.a = e.a where e9.a = e.a)` raises `there
      is no parameter $1`; PostgreSQL 15.20 answers 1000. Either reference
      alone is answered.
      Verify: tests/backlog/test_rp_nonnullable.py::test_a_subquery_reads_the_outer_row_in_its_on_and_its_where
      Backlog-ID: RP-1977

- [ ] **`anyarray || NULL` of the element type drops the element.**
      `select array['v1'] || null::text` is `{v1}` here and `{v1,NULL}` on
      PostgreSQL 15.20: `text[] || text` is `array_append`, which appends
      a NULL element, as `array_cat` with a NULL array does not. So
      `select count(*) from e left join s on e.a = s.a where exists
      (select 1 from e e9 where e9.ar || s.b = array['v1'])` answers 794
      where PostgreSQL answers 34.
      Verify: tests/backlog/test_rp_nonnullable.py::test_an_array_appends_a_null_element
      Backlog-ID: RP-1978

- [ ] **`LIKE ANY` is refused.** `select 'v1' like any (select b from
      e)` and `select 'v1' like any (array['v1', 'x'])` each raise 42883
      `operator does not exist: text ~~ text`; PostgreSQL 15.20 answers
      true to both (`~~` over each element or row).
      Verify: tests/backlog/test_rp_nonnullable.py::test_like_any
      Backlog-ID: RP-1979

- [ ] **A FULL join a WHERE reduces to RIGHT is drawn as a LEFT join with
      its sides swapped.** `explain (costs off) select 1 from e full join
      s on e.a = s.a where s.a > 0` (`e` 1000 rows, `s` 300, analysed)
      prints `Hash Left Join` with `Hash Cond: (s.a = e.a)` over `s`'s
      scan and a Hash of `e`; PostgreSQL 15.20 prints `Hash Right Join`,
      `Hash Cond: (e.a = s.a)`, over `Seq Scan on e` and a Hash of `s`
      with its `Filter: (a > 0)`. The rows are the same.
      Verify: tests/backlog/test_rp_nonnullable.py::test_a_full_join_reduced_to_right_is_drawn_right
      Backlog-ID: RP-1980

## Found on another session's gate (2026-11-26)

- [ ] **The Python test that `stop()` does not wait on an open connection
      times the close-checkpoint too.**
      `tests/test_pgserver_embedded.py::test_stop_does_not_wait_on_an_open_connection`
      bounds the whole of `stop()` at 3 s, and has failed at 3.05 s and
      3.4 s under load. `Teardown::run` (server.rs) timed by phase on a
      debug build on the M1 (2026-12-01, 20 stops: alone, in the whole
      `embedded` file at `--test-threads=4`, and beside six processes
      using a CPU each): the drain took 15 ms or less in every one, the
      runtime, heaps and statistics under 10 ms together, and the store's
      close-checkpoint 0.28 to 2.3 s. The 2.3 s was the test alone, with
      another lane at work on the machine (load about 3); the CPU load did
      not slow it, so its cost is probably the disk's, which was not
      measured. The Rust test of the same name in `tests/embedded.rs`
      overran the same bound about a dozen times, on changes that never
      reach `stop()`; it now times how soon the server hangs up, and fails
      with the shutdown watch disabled. The Python one needs the same:
      time when its connection's socket reads end of file (`stop` releases
      the GIL), and bound the whole of `stop()` by the 10 s drain timeout
      only. Left because it needs the `_secantus_server` extension, which
      the session that fixed the Rust one had not built. (This was RP-690
      and RP-1079 too.)
      Verify: none -- an intermittent wall-clock bound; the Python test is the check
      Backlog-ID: RP-1132

## The storage model is not mongod's (tasks/mongod-storage-model-plan.md, 2026-11-19)

- [ ] **The oplog holds a SQL row with its tuple header.** The collection
      holds the row alone since RP-1074 (the header is beside it, in
      `secantus_pg_tuple_headers`), but the row's oplog entry is still
      written from the whole row: an insert's `o` is `{_id: 1, name:
      'bolt', qty: 40, __sys_xmin: 724, __sys_cid: 0, __sys_xmax: 0,
      __sys_ctid: 1}` (measured 2026-11-30, read by mongod 8.2.11), and an
      update's diff sets `__sys_xmin` and `__sys_ctid`. mongod's `o` is the
      document, and a change stream on mongod shows the extra fields.
      Taking them out is not enough by itself: in a store whose data tables
      are not logged (one `secantusd-mdb --replSet` made or opened),
      recovery replays the oplog, and the entries are the only place it
      gets the headers from. A replayed insert can get another RecordId
      and a replayed create another ident, so logging the header table
      does not replace them: its keys would not match. The header has to
      reach the replay some other way mongod ignores. For the same reason
      a replayed row holds the fields in its document, where mongod sees
      them, until `secantusd-pg` next writes it
      (`tuple_headers::Replaying`), and a killed store handed to mongod
      gets them from the replay mongod does itself. Until that write such
      a row's `dataSize` is counted without the fields' 79 bytes.
      Verify: tests/backlog/test_rp_storage_model.py::test_the_oplog_holds_a_sql_row_without_its_tuple_header
      Backlog-ID: RP-1522
- [ ] **A filtered scan reads the header of every row it rejects.** Since
      RP-1074 a SQL scan steps `secantus_pg_tuple_headers` beside the
      collection and puts each row's header on the row before the filter
      sees it (`DocCursor::get_value_u`). Measured 2026-11-30 over 50,000
      rows, release builds without LTO, five alternating rounds, another
      lane running: `select count(*) from t where k = 5` ten times took 137
      ms before and 205 ms after (1.50x, about 140 ns a row); `select id, k
      from t` ten times 567 and 651 ms (1.15x); a 50,000-row load 865 and
      935 ms (1.08x). A 2,000-row run of primary-key updates took 419 and
      454 ms, and 3,000 primary-key reads 258 and 276 ms. PostgreSQL's
      header is on the tuple it has already read, so it costs nothing
      there. A filter that names no system column could be matched on the
      bare record, and the header read for the rows it keeps. That is a
      change to each scan loop that matches in the storage crate, and the
      loops must still give a filter on `__sys_ctid` the whole row.
      Verify: none -- a performance budget; no test times a scan
      Backlog-ID: RP-1529
- [ ] **`pg_relation_filepath` of a system catalog is NULL.** PostgreSQL
      15.19 gives every catalog a file (`pg_class` is `base/5/1259`,
      `pg_database` `global/1262`); this server computes its catalogs, keeps
      no file for them, and answers NULL, the answer for a relation with no
      storage. Naming a file the catalog is not read from would be a
      stand-in; which file, if any, is Joe's call (RP-112 decided only that
      a relation's file is WiredTiger's). Found working phase 6 of
      `tasks/mongod-storage-model-plan.md`.
      **Decided (Joe, 2026-12-01): option (1)** below. Each system
      catalog becomes a relation of its own, read and written through its
      own WiredTiger table as PostgreSQL reads its heaps, and
      `pg_relation_filepath` names that file. Options (2) and (3) are not
      to be taken. It rebuilds the catalog layer, so it is sequenced as its
      own plan (`tasks/plan-rp1075-catalog-relations.md`) over several PRs.
      The item stays open until every catalog table and catalog index has a
      file, and no batch takes it before the plan exists.
      **Plan reviewed (Joe, 2026-12-02)**, section 3 of the plan: direct
      catalog writes built faithfully as its last phase (the item stays
      open until then); no release of either Rust server from phase 1 to
      the last phase; generated `_id`s for `pg_depend`/`pg_shdepend`;
      `--database` names persisted through `createdb`; bootstrap rows
      written untimestamped plus a checkpoint; catalog TOAST in scope.
      Work it phase by phase from the plan, not as one `/fix-one` item.
      Question was (2026-11-26) which file, if any; measured on this server: all 64
      `pg_catalog` tables (11 of them shared, which PostgreSQL keeps under
      `global/`) and all 122 catalog indexes answer NULL; the 75 catalog
      views answer NULL on both sides, as they should. The catalogs are
      computed per query from about 58 `__sql_*__` collections plus the
      baked PostgreSQL 15 rows (`pg15_catalog_rows.txt`, 8,135 lines), so
      no single file holds any one of them. Options, most faithful first:
      (1) store each system catalog as a relation of its own, read and
      written through its own WiredTiger table as PostgreSQL reads its
      heaps, and name that file. This is the PostgreSQL model, but it
      rebuilds the catalog layer, and it reaches the scope decision that
      makes direct catalog writes 0A000. Recommended as the faithful
      answer; sequence it as its own plan. (2) name the `__sql_*__`
      collection a catalog is mostly computed from (`pg_class` from
      `__sql_catalog__`'s `collection-<UUID>.wt`). This is a stand-in:
      the catalog is not read from that file alone, and catalogs built
      only from baked rows have none. (3) keep NULL as a written scope
      decision. What is lost: a client asking for a catalog's file gets
      the no-storage answer. No gauge or corpus reaches it: only the
      server's own slice and gap tests, and the two catalog-dump probes,
      call `pg_relation_filepath`.
      Backlog-ID: RP-1075
      Verify: tests/backlog/test_rp_storage_model.py::test_a_catalog_has_a_file

## Found while working RP-1074 (2026-11-26)

- [ ] **A fresh `secantusd-pg` once printed nothing for 30 s at start.**
      In the backlog step of a `gate_pg.sh --fast` run (4 workers, the
      other pg-batch lane also running), `tests/backlog/test_rp_found_rp530.py`'s
      module server (`rust_pg`, a fresh store) gave no `listening on` line
      within `_Server`'s 30 s and no output after its stop, so all 32 of
      the module's tests errored at setup as `REGRESSED`. Not reproduced:
      the module alone passed (32 in 138 s), the step's full rerun had no
      start failure, and 24 fresh starts eight at a time took 7.8-9.5 s
      each (a lone debug start is about 4.2 s). Again on 2026-11-26, in
      the backlog step of another lane's `gate_pg.sh --fast` (RP-028's,
      load average about 2.6): `tests/backlog/test_rp_found_rp921.py`'s
      module server gave `''` for its first line, so its 6 tests were
      `REGRESSED`; the module alone passed (6 in 105 s), and the same
      commit's gate before a rebase had no start failure. A third time on
      2026-11-27, in RP-1145's `gate_pg.sh --fast` backlog step (load
      average about 4 at its end, the other lane running):
      `tests/backlog/test_rp_found_rp726.py`'s module server gave `''`
      for its first line and nothing after its stop, so its 22 tests were
      `REGRESSED`; no crash report was written, so it did not die of a
      signal, and the module alone passed (22 in 153 s), where three lone
      fresh starts took 4.1-4.3 s each. A fourth time on 2026-11-27, in
      RP-1102's `gate_pg.sh --fast` backlog step after a rebase (load
      average about 3.3, the other lane running): `rust_pg` in
      `tests/backlog/conftest.py`, for
      `tests/backlog/test_rp_batch70.py::test_each_encoding_is_its_databases_server_encoding`,
      gave `''` for its first line, so the test was `REGRESSED`; it passed
      alone three times (110 s, 6.1 s, 6.0 s), and the same change's gate
      before the rebase had no start failure. A fifth time on 2026-11-27,
      in RP-1089's `gate_pg.sh --fast` backlog step (load average about
      2.5, the other lane running): `rust_pg` for
      `tests/backlog/test_rp_catalog_reads.py::test_a_catalog_joins_method_decides_its_reads`
      gave `''` for its first line, so RP-290 was `REGRESSED`; it passed
      alone three times (149 s, 10 s, 9 s), and three lone fresh starts of
      that build took 3.8-4.3 s each. A sixth time on 2026-11-27,
      in RP-1084's targeted run of `tests/test_rust_pgserver_slice.py`
      and 20 backlog files at `-n 4` against a debug build (load average
      about 3.4, the other lane running): two slice tests
      (`test_group_by_an_expression_or_a_position`,
      `test_a_grouping_set_query_computes_expressions_over_its_keys`),
      reported together, each gave `''` for the first line and nothing
      after, and both passed alone (2 in 19 s). A seventh time on
      2026-11-28, in RP-1094's `gate_pg.sh --fast` backlog step after a
      rebase (load average about 3-4, the other lane running):
      `tests/backlog/test_rp_found_rp707.py`'s module server gave `''`
      for its first line and nothing after its stop, so its 31 tests were
      `REGRESSED`; the module alone passed (31 in 37 s), and the same
      change's gate before the rebase had no start failure. An eighth
      time on 2026-11-28, in RP-1135's `gate_pg.sh --fast --storage`
      backlog step (load average about 3-3.5, the other lane running):
      `tests/backlog/test_rp_found_rp522.py`'s module server gave `''`
      for its first line, so its 39 checked tests were `REGRESSED`; the
      module alone passed (85 in 28 s). A ninth time on 2026-11-28, in
      RP-1126's run of the pg-suites list at `-n 4` (about 91% through,
      load average about 5, the other lane running):
      `tests/test_rust_pgserver_slice.py::test_full_create_type_checks_its_shell_and_io_functions`
      gave `''` for its first line and nothing after its stop; it passed
      alone three times (3.3-3.9 s). A tenth time on 2026-11-30, in
      RP-1074's `gate_pg.sh --fast --storage` touched-tests step (`-n 4`,
      load average about 2.4-3.8, the other lane running):
      `test_rust_pgserver_slice.py::test_refusals_carry_the_right_sqlstate`
      (its `USING @@` case) gave `''` for its first line and nothing after
      its stop (874 others passed); it passed alone three times (3.1-3.3
      s), and eight lone starts of the same binary took 1.9-2.9 s. A rerun of that
      step failed the same way in another test (874 others passed), so the
      harness now samples a server that missed its deadline before
      stopping it (`tests/server_pipes.py::stacks`). A third run of the
      file (873 passed) caught two, launched at 20:49:06 and 20:49:09 and
      sampled 30 s later. Both were in the kernel on the main thread, every
      other thread idle: one in `open` (`__posix_open_file`, from a
      WiredTiger create), one in `fcntl` (`__posix_file_sync` of the
      log, from a create's metadata commit), both under
      `place_new_collection` as a catalog collection was made. So a start
      stalls on file I/O, not on a lock of this server's, and two servers
      stalled at once: the disk was held up for at least 30 s by something
      not identified (Time Machine was not running when checked
      afterwards). A fresh start is exposed to it because it makes every
      catalog collection one at a time, each with its files and a log
      sync. 120 starts four at a time with nothing else running did not
      stall (median 4.8 s, at most 6.0). Not yet known: what holds the disk
      up, and whether making the catalog collections in one transaction
      would shorten what a start waits on. Seen again while working RP-1323
      (2026-11-30, 17 backlog files at `-n 3`, load average 3-4): the
      server of `test_rp_batch30.py`, 1 error beside 227 passes. Sampled
      30 s after its launch, its main thread was making a catalog
      collection (`ensure_catalog_collections`, `place_new_collection`),
      its samples spread over `open`, `pwrite`, `ftruncate` and `fcntl`,
      so it was moving, slowly, rather than stuck in one call. The file
      passed alone (18 of 18), its server up in 2.7 s. And while working
      RP-1322 (2026-12-01, the corpora and slice files at `-n 3` beside
      another lane, load average 4): 1 failure beside 1,192 passes,
      sampled 30 s after its launch at the same place, making a catalog
      collection. Of its 741 samples, 472 were in the table's create (164
      in `ftruncate`, 112 in `fcntl`, 92 in `open`, 73 in `pwrite`), so
      again moving, slowly. Alone the test passed in 4.0 s.
      Perhaps again while working RP-1100 (2026-12-01, 19 backlog files at
      `-n 3` beside another lane, load average 3-4): two servers of
      `test_rp_catalog_reads.py`, pids 73879 and 73889, printed nothing in
      30 s, 2 failures beside 377 passes. `sample` itself timed out after
      60 s on both, so where they were stuck was not seen. The two tests
      passed alone 3 of 3, their file passed at `-n 3` (69 of 69), and a
      start took 2.79 s without RP-1100's change and 2.77 s with it
      (medians of 12, interleaved).
      And while working RP-1421 (2026-12-01, 1,415 tests of 60 files at
      `-n 3`, load average 2-3): two servers of
      `test_rust_pgserver_differential.py`, pids 37623 and 37625, printed
      nothing in 30 s, 2 errors beside 1,413 passes, and `sample` timed
      out after 60 s on both again. The two tests passed alone 3 of 3.
      And while working RP-1349 (2026-12-02, the M1, the slice and
      set-op-positions files at `-n 3`, load average 3-4): pid 27580 of
      `test_uncorrelated_subqueries_match_postgres` printed nothing in
      30 s, 1 failure beside 905 passes, and `sample` timed out after
      60 s. Its 20 cases passed alone (20 of 20).
      And while working RP-1469 (2026-12-02, the M1, the slice, corpora,
      client-min-messages and bpchar-key files at `-n 3` beside another
      lane, load average 4): pid 27255 of
      `test_constant_select_columns_are_named_as_postgresql_names_them`
      printed nothing in 30 s, 1 failure beside 1,235 passes, and `sample`
      timed out after 60 s. It passed alone 3 of 3 (2.8-3.3 s).
      And while working RP-1470 (2026-12-02, the M1, 16 slice,
      differential and backlog files at `-n 3` beside another lane, load
      average about 4): pid 14519 of
      `test_rust_pgserver_differential.py::test_query_matches_postgres[SELECT
      repeat('ab',3)]` printed nothing in 30 s, 1 error beside 2,290
      passes, and `sample` timed out after 60 s. It passed alone.
      And while working RP-1472 (2026-12-02, the M1, `gate_pg.sh --fast`'s
      backlog verify of `test_rp_found_rp1233.py` at 4 workers beside
      another lane, load average about 4, right after a rebuild): EVERY
      worker's module server stalled at once (pid 77129 among them), all
      52 tests errored at setup, and `sample` timed out after 60 s. The
      same step rerun a minute later passed in 8 s, and the file alone
      passed 48 of 48.
      And while working RP-1473 (2026-12-02, the M1, 59 slice and backlog
      files at `-n 4` beside another lane, load average about 3): pid 17423
      of `test_batch64_distinct_order_by_must_name_the_select_list`
      printed nothing in 30 s, 1 failure beside 3,624 passes, and `sample`
      timed out after 60 s. It passed alone 3 of 3 (2.8-4.8 s).
      And while working RP-1475 (2026-12-02, the M1, the full
      `gate_pg.sh`'s `pg-suites` at `-n 4`, no other lane building, load
      average about 3, the step 52 min against its usual 20-27): pids
      53912, 45475 and 45478, the last two started together, printed
      nothing in 30 s, 2 failures and 1 error beside 2,130 passes, and
      `sample` timed out after 60 s on each. The three passed alone
      (16.6 s together).
      And while working RP-1499 (2026-12-02, the M1, the `pg-suites` list
      at `-n 3` beside another lane, load average about 3-4, the run 65
      min): pids 64465 and 64467, started together, printed nothing in 30
      s, 1 failure and 1 error beside 2,131 passes, and `sample` timed out
      after 60 s on each. Both passed alone (6.2 s together).
      And while working RP-1140 (2026-12-03, the M1, the `pg-suites` list
      less the corpora at `-n 3` beside another lane, load average about
      3, the run 48 min): two servers printed nothing in 30 s, 1 failure
      and 1 error beside 1,809 passes, and `sample` timed out after 60 s
      on each. Both passed alone (29.6 s together).
      Verify: none -- an intermittent start stall under load, not reproduced; tests/test_rust_pgserver_slice.py::_Server's start deadline is the check
      Backlog-ID: RP-1136

## Found while working RP-1293 (2026-12-03)

- [ ] **An INSERT or UPDATE of a mistyped expression is accepted, and a
      boolean is written as an integer.** `update pt set a = 1 < 0` over
      an `int` column writes 0 here; PostgreSQL 15.20 refuses it before
      any row is read as 42804 ("column "a" is of type integer but
      expression is of type boolean") at the column (19). `insert into
      pt (a) values (1 > 0)` is written too (PostgreSQL: 42804 at 28),
      where `insert ... select t || 'x'` is already refused. `set a = t
      || 'x'` is tried as an integer row by row here (22P02, or nothing
      over an empty table), and `set (a, b) = (1, t || 'x')` likewise
      (PostgreSQL: 42804 at 28).
      Verify: tests/backlog/test_rp_found_rp1293.py::test_an_assignment_of_a_mistyped_expression_is_refused
      Backlog-ID: RP-1839

- [ ] **A LIMIT / OFFSET with a column reference or a text argument is
      refused with the wrong error.** `select * from pt limit a+1` is 0A000
      "ColumnRef is not supported yet" here; PostgreSQL 15.20 says 42P10
      "argument of LIMIT must not contain variables" at 24
      (`transformLimitClause` / `checkExprIsVarFree`). `offset 'x' || 'y'`
      and `offset 'x'::text` are 22P02 with no position here, 42804
      "argument of OFFSET must be type bigint, not type text" at 33 there
      (`coerce_to_specific_type`).
      Verify: tests/backlog/test_rp_found_rp1293.py::test_a_limit_with_a_variable_or_a_text_argument_is_refused
      Backlog-ID: RP-1840

- [ ] **VALUES rows and ARRAY elements of types `select_common_type`
      cannot match are cast row by row instead of refused.** `values (1),
      (1 + 1.5), ('a' || 'b')` is 22P02 (`invalid input syntax for type
      numeric: "ab"`) here; PostgreSQL 15.20 refuses it in parse analysis
      as 42804 "VALUES types numeric and text cannot be matched" at 25.
      `select array[a, t || 'x'] from pt` is 22P02 over a row and no error
      over an empty table here, 42804 "ARRAY types integer and text cannot
      be matched" at 17 there either way.
      Verify: tests/backlog/test_rp_found_rp1293.py::test_values_and_array_of_unmatched_types_are_refused
      Backlog-ID: RP-1841

- [ ] **A CASE/WHEN condition that is not boolean is accepted.** `select
      case when a then 1 end from pt` (`a int`) returns a NULL per row
      here; PostgreSQL 15.20 refuses it as 42804 "argument of CASE/WHEN
      must be type boolean, not type integer" at 18 (`coerce_to_boolean`
      in `transformCaseExpr`).
      Verify: tests/backlog/test_rp_found_rp1293.py::test_a_case_when_condition_that_is_not_boolean_is_refused
      Backlog-ID: RP-1842

- [ ] **`integer = text` is not refused as an undefined operator in a row
      comparison, an IN list or `= ANY(array)`.** PostgreSQL 15.20 has no
      such operator: `select row(1,2) = row(1, 'x'||1)` is 42883 at 17,
      `where a in (1, 'x' || 'y')` and `where a = any(array['x'||'y'])`
      42883 at 26. Here the row comparison is 0A000 ("comparing int32 with
      string using = is not supported yet"), the IN list casts the text to
      integer (22P02), and `= ANY` compares and returns no row.
      Verify: tests/backlog/test_rp_found_rp1293.py::test_integer_equals_text_is_an_undefined_operator
      Backlog-ID: RP-1843

## Found while working RP-1140 (2026-12-03)

- [ ] **A TOAST table cannot be named.** Since RP-1140 a table that needs
      one has its TOAST table and index in `pg_class`, `pg_index`,
      `pg_attribute` and `pg_depend`, but nothing resolves the name
      `pg_toast.pg_toast_<oid>`: `reltoastrelid::regclass` prints the bare
      oid where PostgreSQL 15.20 prints `pg_toast.pg_toast_<oid>`,
      `to_regclass` of that name is NULL, and a superuser's `select
      count(*) from pg_toast.pg_toast_<oid>` is 42P01 (`relation
      "pg_toast_<oid>" does not exist`, the schema dropped) where
      PostgreSQL returns 0. `resolve_regclass` (secantus-pgplan) finds
      only PostgreSQL's own relations in `pg_toast`, and the planner's
      user relations do not include TOAST tables. Also left: a table a
      store created before RP-1140 has no TOAST table recorded, so it
      keeps `reltoastrelid` 0. Its oid would have come from the counter
      when the table was made.
      Verify: tests/backlog/test_rp_found_rp1140.py::test_a_toast_table_is_named_by_regclass_and_readable
      Backlog-ID: RP-1845

## Found while working RP-1104 (2026-11-27)

- [ ] **A GROUP BY over a join with no constant fixing its key is an
      unpriced HashAggregate.** RP-1151 prices a GROUP BY of bare columns
      over a join a WHERE constant's class fixes
      (`class_join_grouping`). Left, against a private PostgreSQL 15.20
      cluster (`e`, `k` analysed, 1000 rows): `explain (costs off) select
      count(*) from e join k on e.a = k.a where e.a < 3 group by e.b` is
      a `GroupAggregate` over a `Sort` over a Nested Loop whose `Index Only
      Scan using k_pkey on k` is parameterized (`Index Cond: (a = e.a)`)
      there, an unpriced HashAggregate over a Hash Join here; and over the
      class-constant join, a key a further ON equality compares (`... on
      e.a = k.a and e.b = k.b where e.a = 3 group by k.b`, a GroupAggregate
      over a Sort over the Nested Loop with `Join Filter: (e.b = k.b)`
      there) is declined, as are a key an index reads (a path in its
      order) and keys holding a unique index's columns beside others
      (RP-1826's `remove_useless_groupby_columns`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a group by over a parameterized nested loop is a sorted group aggregate], tests/backlog/test_rp_explain_costs.py::test_plan[a group by of a further join key over a join a constant fixes]
      Backlog-ID: RP-1982

- [ ] **EXPLAIN VERBOSE of an Aggregate over a join prints no `Output`
      lists.** `explain (verbose, costs off) select count(*) from e join k
      on e.a = k.a where e.a = 3` (`e`, `k` analysed, 1000 rows) prints the
      plain plan; a private PostgreSQL 15.20 cluster prints `Output:
      count(*)` on the Aggregate, `Seq Scan on public.e` with `Output: e.a,
      e.b` and `Filter: (e.a = 3)`, and `Index Only Scan using k_pkey on
      public.k` with `Output: k.a` and `Index Cond: (k.a = 3)`. Grouped
      over a Hash Join, the Join prints `Output: e.b` (the Agg's input
      target), the Hash and its scan `Output: k.a`. An aggregate over ONE
      relation prints its lists since 2026-12-04
      (`ruleutils::explain_verbose_agg`, `explain::attach_verbose_agg`);
      RP-966 is the joins' lists without an aggregate.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[explain verbose of an aggregate over a join prints its output]
      Backlog-ID: RP-1152

## Found while working RP-1107 (2026-11-27)

- [ ] **A FROM-less subquery left beside a table is a Subquery Scan in
      the written order, unpriced, in EXPLAIN.** RP-1107 and RP-1161 pull
      up a FROM-less subquery of literal targets (and a WHERE of
      constants) beside another FROM item (`dml_pullup.rs`,
      `pull_up_select_constant_subqueries`). One PostgreSQL does not pull
      up, a volatile target (`(select random() r) x`, `is_simple_subquery`),
      is a `Nested Loop` of a bare `Result` (setrefs removes the trivial
      Subquery Scan) and `Seq Scan on e` there, the cheaper side outer:
      `select e.b from e, (select random() r) x` is `Nested Loop
      (cost=0.00..25.02 rows=1000 width=3)` over `Result (cost=0.00..0.01
      rows=1 width=8)` then the scan, against a private PostgreSQL 15.20
      cluster; `where e.a = 5` makes the scan one row, and the two orders
      cost the same, so the written order is kept (`Nested Loop
      (cost=0.00..17.53 rows=1 width=3)`). Here it is an unpriced `Nested
      Loop` over `Seq Scan on e` and `Subquery Scan on x` in the written
      order (`explain::join_tree` renames a Result leaf to a Subquery
      Scan). A plain two-table cross join (`from e, k`, `e cross join k
      where e.a = 5`) is unpriced in the written order too, so the side
      choice belongs to pricing a clauseless two-way nested loop. A WHERE
      in the subquery that is not of constants (`(select 1 where random()
      > 0.5) x`, a `Result` with that `One-Time Filter` outer there) is
      left as written. Not pulled up either, and pulled up there: a target
      that is not a literal (`select 1 + 1`), a bare reference to one of
      its columns (`select e.b, c from e, (select 1 c) x`), a reference
      inside a sublink (`where e.a in (select a from k where k.a = x.c)`,
      a hashed SubPlan with `Index Cond: (a = 1)` there), one in a key
      clause, and a star over a join with USING or NATURAL.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a volatile one-row subquery is a result under the nested loop]
      Backlog-ID: RP-1161

- [ ] **A relation a constant-false WHERE makes dummy is mis-priced in
      EXPLAIN.** `explain select e.b, count(*) from e where false group by
      e.b` is `HashAggregate (cost=0.00..0.01 rows=1 width=40)` over the
      `Result` with `One-Time Filter: false` on a private PostgreSQL 15.20
      cluster; here the HashAggregate is unpriced (`cost=0.00..0.00 rows=0
      width=0`). `explain select 1 from e where false` is `Result
      (cost=0.00..0.00 rows=0 width=4)` there and `width=0` here, as is
      `select *, 1` (`width=40` there), where `select * from e where
      false` has its width. Reached through RP-1161's pull-up too: `from
      e, (select 1 where false) x group by e.b` is `HashAggregate
      (cost=0.00..0.01 rows=1 width=11)` over a `Result` of `width=3`
      there (`explain::dummy_relation`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over a false where is priced], tests/backlog/test_rp_explain_costs.py::test_plan[a constant over a false where has its width]
      Backlog-ID: RP-1984

## Found while working RP-1108 (2026-11-27)

- [ ] **EXPLAIN of an UPDATE or DELETE drops its alias, and under VERBOSE
      its Output, schema and Filter.** `explain (costs off) delete from e
      as x where x.a = 3` prints `Delete on e` over `Seq Scan on e` here;
      a private PostgreSQL 15.20 cluster prints `Delete on e x` over `Seq
      Scan on e x` (`ExplainTargetRel` adds the alias that differs from
      the name; the JSON `Alias` is `x` too). `explain (verbose, costs
      off) update e set b = 'x' where a = 3` prints `Update on e` over a
      bare `Seq Scan on e`, the Filter gone; PostgreSQL prints `Update on
      public.e` over `Seq Scan on public.e` with `Output: 'x'::text,
      ctid` and `Filter: (e.a = 3)` (the scan's target list is the new
      values and the row's `ctid`). `plan_tree`'s `Statement::Update` /
      `Delete` arms in `explain.rs` build both nodes from the table name
      alone.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an aliased delete names its alias], tests/backlog/test_rp_explain_costs.py::test_plan[a verbose update prints its scan's output and filter]
      Backlog-ID: RP-1990

## Found while working RP-1167 (2026-11-29)

- [ ] **The four servers of one live gate died of a WiredTiger panic,
      unexplained.**
      23 of the 24 `secantusd-pg` panics on this Mac (2026-11-25..29, in
      `~/Library/Logs/DiagnosticReports/`) and 14 of the 20 `secantusd-mdb`
      ones were ORPHANS (`parentProc` launchd): their test run had died
      without stopping them, its pytest tree then read as dead, and the
      temp sweep deleted the store under the running server, which
      panicked in its log server or checkpoint. Fixed 2026-11-29: a sweep
      leaves a tree any process names on its command line, and sends an
      orphan SIGTERM (`tests/test_clean_pytest_tmp.py::test_a_dead_run_whose_server_still_runs_is_not_swept`,
      `::test_an_orphaned_server_is_stopped_and_its_tree_kept`); a panic's
      cause is kept in `secantus-panic.log` and the harness's report
      (`tests/test_rust_pgserver_slice.py::test_a_wiredtiger_panic_names_its_cause`).
      Since 2026-11-29 a server the PG tests start does not outlive its
      test process either: `tests/server_pipes.py::watch_server` starts
      RM-804's watchdog beside every `secantusd-pg` the harness spawns
      (`_Server` and the six files that spawn it themselves), which stops it
      and removes a temp store when the owner dies
      (`tests/test_rust_pgserver_slice.py::test_a_killed_owner_takes_its_server_with_it`;
      `secantusd-mdb`'s side is RM-897). What remains: at 13:39:41 on
      2026-11-29 the four module servers of
      `tests/backlog/test_rp_explain_costs.py` in RP-1167's gate died
      together while their gate ran (verify: 136 `REGRESSED`, 12 `BROKEN`;
      the rerun was green). The one report from that second is an
      orphan's (launched 13:34:10, parent launchd), so whether the live
      servers died of the same deletion is not shown; the next such gate
      log or `secantus-panic.log` names the file and errno.
      Verify: none -- intermittent, not reproduced on demand; the crash reports' `parentProc` and the store's `secantus-panic.log` are the check
      Backlog-ID: RP-1344

## Found while working RP-1171 (2026-11-29)

- [ ] **An expression class beside a WHERE restricting one of its columns
      other than by one constant is unpriced.** `e`, `k` analysed (1000
      rows, `k.a` the primary key), `e join k on e.a = k.a - 1 and e.a =
      k.a`. A WHERE constant fixing a class column, a range over one read
      sequentially, and a WHERE over other columns of any cost are priced
      (RP-1347 in part: `expr_class_constant`, `classes_modelled`,
      `attach_scan_filters`). Still unpriced, each measured on PostgreSQL
      15.20: `where k.a <> 3` is a Hash Join with `k` filtered by `((a <>
      3) AND ((a - 1) = a))` (`adds_no_constant` admits a `$ne`; where
      this one is refused is not yet traced); a range its index serves
      (`between 3 and 100`), an IN list (`in (3, 4)`: `Index Cond: (a =
      ANY ('{3,4}'::integer[]))`) and an OR (`k.a = 3 or k.a = 4`: a
      BitmapOr of `k_pkey`) each put an index path under the Hash; a
      second constant for a member (`and k.a - 1 = 2`) makes two unequal
      constants in one class, `Result` with `One-Time Filter: false`; and
      an index on a member's expression (`create index on k ((a - 1))`),
      which `expr_class_constant` refuses although PostgreSQL's plan does
      not use it (the Nested Loop over `k_pkey`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where not equal over its column], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where range its index serves], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where in list over its column], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class beside a where or over its column], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class with two constants is a one-time false filter], tests/backlog/test_rp_explain_costs.py::test_plan[an expression class constant beside an index on its member]
      Backlog-ID: RP-1347

## Found while working RP-1380 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1380.py`.

- [ ] **ALTER COLUMN TYPE and CREATE TYPE AS take a shell type.**
      `alter table t alter column a type s.sh` over a shell `s.sh` is 42804
      `column "a" cannot be cast automatically to type s.sh` here, and
      `create type s.co as (a s.sh)` succeeds. PostgreSQL 15.20 looks both
      types up (`ATPrepAlterColumnType`, `BuildDescForRelation` through
      `DefineCompositeType`) and refuses the shell with no position: 42704
      `type "s.sh" is only a shell`, and `s.sh[]` is 42704 `type "s.sh[]"
      does not exist`. `refuse_shell_column_type` in `secantus-pgplan` is
      the CREATE TABLE / ADD COLUMN check, positioned; these two want it
      unpositioned, ALTER COLUMN TYPE's in the prep pass (before any
      command runs).
      Verify: tests/backlog/test_rp_found_rp1380.py::test_shell_type_refused_by_alter_column_type_and_composite
      Backlog-ID: RP-1869
- [ ] **A type named `database.schema.type` does not exist.**
      `1::postgres.pg_catalog.int4` and a column `x postgres.pg_catalog.int4`
      are 42704 `type "postgres.pg_catalog.int4" does not exist` here.
      PostgreSQL 15.20 takes the current database's name
      (`DeconstructQualifiedName`) and refuses another's with 0A000
      `cross-database references are not implemented: other.pg_catalog.int4`;
      a shell named so is `type "postgres.s.sh" is only a shell`. DROP TYPE
      already deconstructs the three parts (`drop_type_target`); the type
      lookups in casts and column definitions do not.
      Verify: tests/backlog/test_rp_found_rp1380.py::test_three_part_type_name
      Backlog-ID: RP-1870
- [ ] **CREATE TABLE resolves `LIKE` ahead of the columns before it.**
      `create table t (x s.sh, like nosuch)` is 42P01 `relation "nosuch"
      does not exist` here; PostgreSQL 15.20 transforms the table elements
      in order (`transformCreateStmt`), so the shell column is refused
      first, 42704 `type "s.sh" is only a shell`.
      Verify: tests/backlog/test_rp_found_rp1380.py::test_like_expanded_in_place
      Backlog-ID: RP-1871
- [ ] **A later ALTER TABLE command's planning error loses an earlier
      command's skip notice.** `alter table t add column if not exists a
      s.sh, add column b s.sh` with `a` present: PostgreSQL 15.20 runs the
      commands in turn, so the first raises its NOTICE 42701 `column "a"
      of relation "t" already exists, skipping` and then the second fails,
      42704 `type "s.sh" is only a shell`. Here the second's error is
      raised while planning, before any command runs, so the notice is
      never sent. The skip is decided in the executor
      (`check_alter_action`); the planner's notices
      (`fts::planner_notice`) carry no SQLSTATE.
      Verify: tests/backlog/test_rp_found_rp1380.py::test_later_command_keeps_an_earlier_skip_notice
      Backlog-ID: RP-1872

## Found while working RP-1377 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1377.py`.

- [ ] **A range's constructors are renamed with it.** They are functions
      `DefineRange` names when the range is made, in the range's schema:
      after `alter type s.r rename to r2`, PostgreSQL 15.20 still runs
      `s.r(1, 3)` and lists `r` in `pg_proc`, and `s.r2(1, 3)` is 42883.
      This server resolves a constructor call by the type's current name
      (`range_constructor_type`) and lists `pg_proc` from it
      (`range_constructors`), so the old name is 42883 and the new one
      runs. The multirange's constructors keep their name the same way
      through an `alter type ... rename` of the multirange. The names
      belong in the range's catalog row, as the multirange's name now is.
      Verify: tests/backlog/test_rp_found_rp1377.py::test_range_constructors_keep_their_names
      Backlog-ID: RP-1858

## Found while working RP-1376 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1376.py`.

- [ ] **An unnamed UNIQUE constraint's index keeps its table's schema in
      its name.** `create table s.u (a int unique)` makes the constraint
      `u_a_key`, but its index's `pg_class.relname` (and its regclass)
      is `s.u_a_key` here; PostgreSQL 15.20 names both `u_a_key`
      (`ChooseConstraintName` over the bare relation name). The
      `{table}_{cols}_key` names in `secantus-pgplan` are built from the
      relation's catalog key, schema and all; `pg_constraint` and
      `pg_indexes` strip it, `pg_class` does not.
      Verify: tests/backlog/test_rp_found_rp1376.py::test_unique_index_named_without_schema
      Backlog-ID: RP-1851
- [ ] **A PL/pgSQL assignment written with `=` assigns the comparison.**
      `x = 5` (and `new.a = 42` in a trigger) is evaluated as the boolean
      `x = 5` and assigned: `x int` gets 22P02 `invalid input syntax for
      type integer: "f"`, and a trigger's `new.a = 42` leaves `a` NULL.
      PostgreSQL 15.20 takes `=` as `:=` (`assign_operator` in pl_gram.y).
      `split_assignment` in `plpgsql_fn.rs` splits at either, but `eval`,
      `assign_field`, `eval_output` and `assign_record` strip only `:=`.
      Verify: tests/backlog/test_rp_found_rp1376.py::test_plpgsql_assignment_with_equals
      Backlog-ID: RP-1852
- [ ] **A relation cannot be moved into `pg_catalog`.** `alter table s.c
      set schema pg_catalog` is 0A000 `moving a relation into schema
      "pg_catalog" is not supported` here; PostgreSQL 15.20 moves it for
      a superuser (`AlterTableNamespace`; it is then `pg_catalog.c`).
      A relation keyed in `pg_catalog` is not one the catalog readers
      look for, so it is refused by name until they are.
      Verify: tests/backlog/test_rp_found_rp1376.py::test_set_schema_into_pg_catalog
      Backlog-ID: RP-1853

## Found while working RP-1375 (2026-12-04)

Measured on a private PostgreSQL 15.20 cluster, over the gap tests'
analysed `e` and `k`.

- [ ] **A LIMIT with no ORDER BY over a two-table join is still unpriced
      in three shapes.** Since RP-1375 the LIMIT's fractional path is
      weighed over the hash, merge and nested-loop paths of a plain inner
      or LEFT join (`limited_join_estimate`, `hash_join_of_with`'s
      `KeyedPaths::limit`), and since RP-1615's first part over a unique
      key's index paths too (`unique_key_other_paths` with startup
      costs); these are declined, an unpriced Limit over the join drawn
      without one. (1) A FULL join: `e full join e e2 on e.b = e2.b limit
      5` is `Limit (cost=27.50..27.56 rows=5 width=14)` over the Hash Full
      Join (`hash_full_join_of` takes no limit). (2) Join filters of
      different costs: `on e.b = e2.b and e.a < e2.a and e.a > e2.a - 100
      limit 5` is a Nested Loop whose `Join Filter: ((e.a < e2.a) AND
      (e.b = e2.b) AND (e.a > (e2.a - 100)))` is `order_qual_clauses`'
      stable sort by each conjunct's cost; `JoinFilterCost` keeps only
      their total. (3) A LEFT join's `IS NULL` filter (RP-1130): `e left
      join e e2 on e.b = e2.b where e2.a is null limit 5` is `Limit
      (cost=27.50..1170.00 rows=1 width=14)` over the Hash Left Join and
      its `Filter`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a full join], tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a join with filters of different costs], tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a left join with an is null filter]
      Backlog-ID: RP-1997

## Found while working RP-1222 (2026-11-30)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1222.py`.

- [ ] **`has_table_privilege` on a system catalog is true for any role and
      any privilege.** As a role that is not a superuser,
      `has_table_privilege('pg_class', 'select')`, `('pg_authid',
      'select')` and `('pg_class', 'insert')` are all true; PostgreSQL 15.20
      answers true, false, false, and false for `pg_class` once PUBLIC's
      SELECT on it is revoked. The planner answers every catalog oid true
      itself (`has_table_privilege` in `secantus-pgplan/src/lib.rs`: "a
      catalog relation is readable by everyone") and sends only a user
      relation to the executor's `has_table_privilege_call`. The fix maps a
      catalog oid back to its key (`CATALOG_RELATIONS`, `SYSTEM_RELATIONS`)
      and asks `privilege_held`, which since RP-1395 knows a catalog's
      PUBLIC SELECT and owner; `privilege_held` also needs the restricted
      catalogs' predefined-role grants (`restricted_system_relation`). It is
      a per-row executor call wherever a catalog scan asks it
      (`xml_catalog.rs`), so measure that. The same early answer skips the
      role check: `has_table_privilege('nobody', 'pg_class', 'select')`
      is true here, 42704 `role "nobody" does not exist` (no position) on
      PostgreSQL 15.20; a user table's call checks it.
      Verify: tests/backlog/test_rp_found_rp1222.py::test_has_table_privilege_on_catalog
      Backlog-ID: RP-1923
- [ ] **CREATE / DROP OPERATOR and CREATE / DROP AGGREGATE do not find a
      type on a non-public path.** With `e` an enum of `s` and `s` on the
      path, `create operator ### (leftarg = e, rightarg = e, function = eq)`
      and `create aggregate ag(e) (sfunc = sf, stype = int)` are 42883 on
      their support function, `drop operator ### (e, e)` and `drop aggregate
      ag(e)` 42883; PostgreSQL 15.20 makes and drops each. And with a type
      only `public` holds and `public` off the path, DROP OPERATOR / DROP
      AGGREGATE IF EXISTS notice `operator ... does not exist, skipping`
      where PostgreSQL notices `type "h" does not exist, skipping`.
      `resolve_type_names` (`schemas.rs`) resolves a routine's signature
      since RP-1396, not a DefineStmt's `leftarg` / `rightarg` / argument
      types or an operator's / aggregate's ObjectWithArgs; the executor's
      operator and aggregate catalogs would then key the resolved names, as
      functions' do.
      Verify: tests/backlog/test_rp_found_rp1396.py::test_path_type_in_operator_and_aggregate
      Backlog-ID: RP-1927
- [ ] **CREATE OPERATOR does not check its FUNCTION's signature.**
      `create operator #-# (leftarg = text, rightarg = text, function =
      int4eq)` is made; PostgreSQL 15.20 refuses it 42883 `function
      int4eq(text, text) does not exist` (`DefineOperator` looks the
      function up by the operand types, `LookupFuncName`).
      Verify: tests/backlog/test_rp_found_rp1396.py::test_create_operator_checks_the_function_signature
      Backlog-ID: RP-1928
- [ ] **A `public` type prints bare when `public` is off the path.** With
      `public` off the path, `drop function f(public.h)` is 42883 `function
      f(h) does not exist`; PostgreSQL 15.20 names it `f(public.h)`
      (`format_type_be` qualifies a type `TypeIsVisible` does not find).
      `display_type_name` (`secantus-pg`) prints every `public` type bare;
      its bare keys are ambiguous (`enums()` keeps every schema's enum by
      its bare name), so the check needs the type's own schema, not
      `type_oid_by_name`.
      Verify: tests/backlog/test_rp_found_rp1396.py::test_public_type_off_the_path_prints_qualified
      Backlog-ID: RP-1929
- [ ] **DROP ... CASCADE's notice names its dependents unquoted.** `drop
      schema s cascade` over `s."Qy"` and `s."T"` notices `drop cascades to
      type s.Qy` / `table s.T`; PostgreSQL 15.20 quotes each part as an
      identifier needs (`getObjectDescription`,
      `quote_qualified_identifier`): `type s."Qy"`, `table s."T"`. The
      dependents' descriptions are built in `secantus-pg` (DROP SCHEMA's
      walk), each kind by its own `format!`, so every object kind's
      description needs the quoting, not only these two.
      Verify: tests/backlog/test_rp_found_rp1222.py::test_drop_cascade_detail_quotes_names
      Backlog-ID: RP-1945

## Found while working RP-1394 (2026-12-03)

Measured on PostgreSQL 15.20. The gap tests are in
`tests/backlog/test_rp_found_rp1394.py`.

- [ ] **A function of `information_schema` is not found by its qualified
      name.** `create function information_schema.f() returns int language
      sql as 'select 1'` is made there, but `select information_schema.f()`
      is 42883 `function information_schema.f() does not exist` and `drop
      function information_schema.f()` 42883 `function f() does not
      exist`; PostgreSQL 15.20 calls and drops it. Unqualified, with
      `information_schema` on the path, both work. `routine_name`
      (`schemas.rs`) drops the `information_schema.` qualifier, as that
      schema was taken to hold only built-ins (RP-143), so the lookup asks
      for a bare `f` the function is not stored under; keeping it needs
      the built-ins of that schema (`_pg_expandarray`, ...) told apart.
      Verify: tests/backlog/test_rp_found_rp1394.py::test_information_schema_function_by_qualified_name
      Backlog-ID: RP-1874
- [ ] **A view of `information_schema` is not found by its bare name on the
      path.** After `set search_path = information_schema` (or `public,
      information_schema`), `select count(*) > 0 from tables` is 42P01
      `relation "tables" does not exist`; PostgreSQL 15.20 reads the view.
      `resolve_unqualified` (`schemas.rs`) looks only for user relation
      keys on the path, and `path_is_trivial` reads `public,
      information_schema` as a path with nothing to rewrite; the system
      view is reached only as `information_schema.tables`. Resolving it has
      to keep the path's order (a `public.tables` first on the path wins).
      Verify: tests/backlog/test_rp_found_rp1394.py::test_information_schema_view_by_bare_name
      Backlog-ID: RP-1875

## Found while working RP-1444 (2026-12-04)

- [ ] **The join planner ignores `enable_hashjoin`, `enable_mergejoin`,
      `enable_nestloop` and `enable_material`.** Over `e` and `k` (1,000
      analysed rows each), `set enable_hashjoin = off; explain select e.b
      from e join k on e.b = k.b` still prints a `Hash Join (cost=27.50..
      1170.00 ...)`; PostgreSQL 15.20 (a private cluster) prints `Merge Join
      (cost=129.66..1634.66 rows=100000 width=3)` over two Sorts. With
      `enable_material = off`, `explain select e.b from e join c2 on e.a <
      c2.y where c2.x = 5` keeps its Materialize over a Bitmap Heap Scan;
      PostgreSQL makes no Materialize path at all (`match_unsorted_outer`
      tests `enable_material`) and takes the parameterized `Index Only
      Scan using c2_xy`, `Index Cond: ((x = 5) AND (y > e.a))`, `Nested
      Loop (cost=0.28..758.50 rows=13333 width=3)`. `enable_hashjoin`,
      `enable_mergejoin` and `enable_nestloop` add `disable_cost` to their
      paths (`initial_cost_*`); no join costing here reads any of the four.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[enable_hashjoin off makes a merge join], tests/backlog/test_rp_explain_costs.py::test_plan[enable_material off makes no materialize]
      Backlog-ID: RP-1999

## Found while working RP-1451 (2026-12-03)

Measured on PostgreSQL 15.20. The gap tests are in
`tests/backlog/test_rp_found_rp1451.py`.

- [ ] **DROP TABLE of a partitioned table reports each partition's
      dependants on their own.** With a view `xv` over `xk` and `xv2` over
      its partition `xk2`, PostgreSQL's RESTRICT `drop table xk` is one
      refusal, `cannot drop table xk because other objects depend on it`,
      DETAIL `view xv2 depends on table xk2` then `view xv depends on table
      xk`, and CASCADE is one notice, `drop cascades to 2 other objects`.
      Here the RESTRICT refusal is the partition's own (`cannot drop table
      xk2`, `xv` unnamed), and CASCADE sends one notice per table: the DROP
      TABLE arm drops each partition by a DROP TABLE of its own before it
      walks the parent's dependants. The fix walks the whole tree first, as
      DROP SCHEMA now does through `partitions_of` (RP-1451), and settles
      the order PostgreSQL's `findDependentObjects` reaches them in.
      Verify: tests/backlog/test_rp_found_rp1451.py::test_drop_table_reports_its_partitions_dependants_once
      Backlog-ID: RP-1968

## Found while working RP-1449 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1449.py`.

- [ ] **ALTER TABLE on a partition is refused as an ALTER VIEW.** `alter
      table p1449a drop column y` (and `alter column y type bigint`) on a
      partition of `p1449` is 0A000 `ALTER VIEW ... this action is not
      supported yet` here; PostgreSQL 15.20 says 42P16 `cannot drop
      inherited column "y"` (`cannot alter inherited column "y"`).
      `refuse_partition_shape_change` in `partition.rs` has those messages,
      but the statement never reaches it: the planner sees the partition as
      the view over its parent it is installed as.
      Verify: tests/backlog/test_rp_found_rp1449.py::test_a_partitions_inherited_column_is_refused_by_name
      Backlog-ID: RP-1963

- [ ] **ALTER COLUMN TYPE to a type that does not exist is 42804.** `alter
      table t alter column x type nosuchtype` is 42804 `column "x" cannot
      be cast automatically to type nosuchtype` here; PostgreSQL 15.20
      looks the type up in `ATPrepAlterColumnType` and says 42704 `type
      "nosuchtype" does not exist`. The lookup comes after the inherited
      and partition-key checks there, so over a partition key column the
      42P16 wins (`refuse_partition_key_change` runs in the executor, after
      the planner's 42804 today). The shell-type case is RP-1380's find
      beside it.
      Verify: tests/backlog/test_rp_found_rp1449.py::test_alter_column_type_to_an_unknown_type_is_42704
      Backlog-ID: RP-1964

- [ ] **`pg_partitioned_table.partexprs` is always NULL.** For `partition
      by range (x, (x + y))`, PostgreSQL's `partexprs` is the expression's
      `nodeToString` tree, and `pg_get_expr(partexprs, partrelid)` prints
      `(x + y)`; here the column is NULL. The catalog keeps each key
      expression's SQL in `partition_by.columns` (flagged by
      `partition_by.expression`), so the text is there; the tree, and
      `pg_get_expr` over it, are what is missing.
      Verify: tests/backlog/test_rp_found_rp1449.py::test_partexprs_holds_a_key_expression
      Backlog-ID: RP-1965

## Found while working RP-1295 (2026-11-30)

Measured on a private PostgreSQL 15.20 cluster over the gap tests'
analysed `e` and `k`.

- [ ] **An anti join probing a primary key beside an ON filter of its
      preserved side alone is unpriced.** `explain select * from e left
      join k on k.a = e.a and e.b = 'v1' where k.a is null and e.a < 5` is
      in PostgreSQL `Nested Loop Anti Join (cost=0.28..42.72 rows=4
      width=14)` with `Join Filter: (e.b = 'v1'::text)` over `Index Scan
      using k_pkey on k (cost=0.28..6.29 rows=1 width=7)`: the clause reads
      no column of `k`, so it cannot move into the probe, stays the loop's
      qual, and leaves `has_indexed_join_quals` false; its `eqsel` is in
      the JOIN_ANTI selectivity (`rows=4`). Here an unpriced `Hash Anti
      Join`, the hash path unpriced too, so the clause is refused before
      `hash_anti_join_of` (which also still refuses a probe beside it:
      `nullable_reads != count`). A join filter reading `k` moves into
      the probe as its `Filter` and is priced since RP-1465's first part.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an anti join probing a primary key beside a filter of its outer side is priced]
      Backlog-ID: RP-1465

- [ ] **A Merge Anti Join of two primary keys is unpriced.** Over `k9 (a
      int primary key, b text)` of 9000 rows, `explain select * from k
      left join k9 on k9.a = k.a where k9.a is null` is in PostgreSQL
      `Merge Anti Join (cost=0.56..90.34 rows=1 width=13)` over both
      primary keys' index scans; here an unpriced `Hash Anti Join`.
      `hash_anti_join_of` only bounds a merge by its inputs, and answers
      nothing where that bound is under its own cheapest path. RP-1389 is
      the merge on an expression.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a merge anti join of two primary keys is priced]
      Backlog-ID: RP-1468

- [ ] **A merge join sorting a side whose key an index leads with starts
      too early.** Over ten analysed rows `e.a` = 2 to 11 with `create
      index e_a on e (a)`, and `k (a int primary key)` of 1,000, `explain
      select * from e join k on k.a = e.a` is in PostgreSQL `Merge Join
      (cost=1.59..2.19 rows=10 width=14)`, reading `k_pkey` against a Sort
      of `e`; here its startup is `1.54`, the total right. Without `e_a`
      PostgreSQL's is `1.54` too, as is one where `e.a` starts at 1. The
      difference is about one row of `k`'s scan skipped before the first
      match; why the index changes it is not yet known. Such a pair is
      left unpriced where it is nested in a LEFT join keyed on an index
      (`nested_search`, RP-978) rather than carry the error.
      Measured on a private PostgreSQL 15.20 cluster (found while working
      RP-978).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a merge join sorting an indexed side starts after the rows it skips]
      Backlog-ID: RP-1480
- [ ] **A LEFT join to a nested pair returns its rows in another order
      where PostgreSQL probes or reads the pair by an index.** With two
      rows of `s` (2, then 1), `e_a` on `e (a)` and `k`'s primary key,
      `select * from s left join (e join k on k.a = e.a and e.b = 'v3') on
      s.a = k.a` is in PostgreSQL a Nested Loop Left Join into a Nested
      Loop of both index scans, `k`'s probed by `s.a`: `s`'s order, 2 then
      1; here 1 then 2. `select * from s left join (e join k on k.c = e.a)
      on s.a = k.a` over skewed keys is a Merge Right Join over a Nested
      Loop outer on `k_pkey`, so every row of 1 comes before any of 2; here
      they alternate. `three_table_plan` asks `nested_search` for one such
      plan only (the pair hash joined to the probed key table); the plans
      it does not draw run in the three-table search's order (RP-978 has
      their EXPLAIN).
      Measured on a private PostgreSQL 15.20 cluster (found while working
      RP-978).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[rows of a left join into a pair of index scans keep the outer order], tests/backlog/test_rp_explain_costs.py::test_plan[rows of a merge right join over a nested loop come in key order]
      Backlog-ID: RP-1481

## Found while working RP-411 (2026-11-30)

Measured on PostgreSQL 15.20 (a private cluster), over the gap tests'
analysed tables.

- [ ] **A join whose `=` coerces a side is unpriced.** `explain select e.*
      from e join f on e.a = f.a` (`f.a` a float8) is in PostgreSQL `Hash
      Join (cost=28.50..58.50 rows=1000 width=7)` on `((e.a)::double
      precision = f.a)`; here it is the same plan with every cost zero, and
      so are the LEFT join and its anti-join form (`where f.a is null`,
      28.50..52.38 rows=500), and a numeric key. (A varchar key against a
      text one, a RelabelType that keeps its column's statistics, is
      priced since RP-1595.) Written with the cast
      (`e.a::float8 = f.a`) the float8 joins are priced. The ON's bare
      pair goes to `equi` uncoerced, and `hash_key_types_match` declines
      its two types. Parse analysis casts the operand
      (`make_fn_arguments`), so the coerced side has to be an expression
      key (`ExprEquality`) and its class member the cast, as
      `sublink_join::coerced` makes a sublink's; the rows a join returns,
      its merge order and EXPLAIN ANALYZE's recount read `equi` too.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join coercing a side to float8 is a priced hash join], tests/backlog/test_rp_explain_costs.py::test_plan[a left join coercing a side to float8 is a priced hash join], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join coercing a side to float8 is priced]
      Backlog-ID: RP-1491
- [ ] **`pg_locks` does not list predicate locks.** In a SERIALIZABLE
      transaction, after `select * from t`, PostgreSQL's `pg_locks` has a
      row with mode `SIReadLock` (locktype `relation`, `page` or `tuple`,
      granted, not fastpath) for each predicate lock
      (`GetPredicateLockStatusData`); here it has none, though `ssi.rs`
      holds them (`State::targets`). A committed transaction's locks stay
      until they are cleared, with its pid and virtual transaction, which
      an `Sxact` does not keep (`by_pid` forgets it), and a target names
      its database by a hash, not its OID.
      Verify: tests/backlog/test_rp_287_found.py::test_pg_locks_lists_predicate_locks
      Backlog-ID: RP-1504
- [ ] **ANALYZE keeps other elements than PostgreSQL where they tie.**
      `compute_array_stats` keeps at most ten times the statistics target
      (1,000) most common elements. Where the cut falls among elements of
      one frequency, PostgreSQL 15.20 keeps the ones its hash table's scan
      (`dynahash`, its buckets and splits) and `pg_qsort` by frequency alone
      leave first; `statistic::array_element_stats` breaks the tie by the
      element's key, so it keeps the least. 3,000 rows of
      `array[g % 50, g]`: PostgreSQL keeps 950 of the 2,951 elements of one
      array each (56, 62, 63, ..., 3000, the same at each run; `1234` is
      one), this server 50 to 999. So `most_common_elems` differs, and
      `a && '{7,1234}'` is estimated at 60 rows for PostgreSQL's 61. The
      fix is PostgreSQL's own order: each element type's hash function,
      `dynahash`'s table and `pg_qsort` (found while working RP-1514).
      Verify: tests/backlog/test_rp_1514.py::test_tied_elements_past_the_mcelem_cutoff_are_postgresqls
      Backlog-ID: RP-1518
- [ ] **A call written in some places is not rewritten.** `func_cast::rewrite`
      turns a built-in's named arguments, an operator's function (`int4pl`)
      and a cast in call form (`date('2020-01-02')`) into what PostgreSQL
      resolves them to, but not in `ARRAY[...]`, `VALUES`, `xmlelement`, an
      aggregate's `FILTER`, a window's `ORDER BY` or `DISTINCT ON`: `select
      array[make_interval(secs => 5)]` is 42883 (`function
      make_interval(text) does not exist`), `select array[int4pl(1, 2)]`
      and `select array[date('2020-01-02')]` 0A000. `rewrite` first looks
      for such a call in `node.nodes()`; that it misses these is why
      `select make_interval(secs => 1), array[make_interval(secs => 5)]`
      answers: the first call makes it run, and it does rewrite an
      `AArrayExpr`'s elements. For the others it may also have no slot.
      Verify: tests/backlog/test_rp_287_found.py::test_a_call_is_rewritten_wherever_it_is_written
      Backlog-ID: RP-1505
- [ ] **DISTINCT ON does not find an output column's name.** PostgreSQL
      15.20 looks a bare name in `DISTINCT ON` up among the output columns
      first (`findTargetlistEntrySQL92`), as it does for ORDER BY: `select
      distinct on (y) x as y from t` answers, and a name two different
      outputs have is 42702 (`DISTINCT ON "q" is ambiguous`). Here
      `plan_distinct` resolves it as an input column, so the first is 42703;
      over a join, `joins::rewrite_query` keeps every output's name as
      written, so `select distinct on (i) i, d from generate_series(1, 3) i,
      generate_series(1, 2) d` is 42703 too (`distinct on (i.i)` answers).
      Replacing the key by the output's expression is not enough:
      `plan_select` plans its own rewrites again, and in `select distinct on
      (a) b as a, a as b` the replaced key `b` names an output too (found
      while working RP-1521).
      Verify: tests/backlog/test_rp_function_join_order.py::test_distinct_on_names_an_output_column
      Backlog-ID: RP-1524
- [ ] **A join of a stored table with no clause runs in FROM order.** A
      table beside a function (`from t, generate_series(1, 3) i`) or another
      table (`from ta a, t b`) is nested in the order written; PostgreSQL's
      search weighs the table's scan and a Material of it, so over a
      never-analysed `t` of two rows (2550 estimated) the function is
      outermost. `func_join::reorder` (RP-1521) orders functions and VALUES
      lists while planning, where no table's estimate is known:
      `general_join_method` prices two tables in the executor, and takes no
      join without an equality or an equivalence class. The search itself,
      `joincost::cross_join_order`, takes any relation's one path.
      Verify: tests/backlog/test_rp_function_join_order.py::test_a_table_beside_a_function_is_searched
      Backlog-ID: RP-1525
- [ ] **A join of functions with a WHERE, a LATERAL item or a subquery runs
      in FROM order.** `func_join::reorder` (RP-1521) takes functions and
      VALUES lists with no clause only. PostgreSQL 15.20 searches these
      too, and the rows come out in its order: a WHERE (`where i <> d`, a
      join filter each pair pays and whose selectivity sizes the join; `g >
      2`, a filter in the scan), a function reading another item
      (`generate_series(1, a)`, a parameterized scan under a Memoize),
      and a subquery that is not a lone function or VALUES list (`select 3
      union all ...`, an Append; `select generate_series(1, 3)`, a
      ProjectSet). So is a FROM of more than eight items, or one planned
      under another `enable_material`, `enable_nestloop`,
      `join_collapse_limit`, `from_collapse_limit`, `work_mem` or cost
      setting, and one with a user's function.
      Verify: tests/backlog/test_rp_function_join_order.py::test_a_filtered_join_of_functions_is_searched, tests/backlog/test_rp_function_join_order.py::test_a_lateral_function_is_searched, tests/backlog/test_rp_function_join_order.py::test_a_union_beside_a_function_is_searched
      Backlog-ID: RP-1526
- [ ] **EXPLAIN does not price a join of functions or VALUES.** `explain
      select i, d from generate_series(1, 3) i, generate_series(1, 2) d`
      prints each line `(cost=0.00..0.00 rows=0 width=0)` and no alias;
      PostgreSQL 15.20 prints `Nested Loop  (cost=0.01..0.15 rows=6
      width=8)` over `Function Scan on generate_series d
      (cost=0.00..0.02 rows=2 width=4)` and `i`'s, and a Materialize over
      an inner VALUES list or join. `joincost::cross_join_order` (RP-1521)
      finds that plan and keeps only its order, and the tree is built
      left-deep in it, so a plan whose inner side is a join (`a x (b x c)`)
      would not be drawn as PostgreSQL nests it.
      Verify: tests/backlog/test_rp_function_join_order.py::test_explain_prices_a_join_of_functions
      Backlog-ID: RP-1527
- [ ] **An unknown function's unknown argument is reported second.**
      PostgreSQL transforms a FROM function's arguments before it looks the
      function up, so `select 1 from no_such_fn(y)` is 42703 (`column "y"
      does not exist`). Here it is 42883 (`function no_such_fn(text) does
      not exist`); found while working RP-1521.
      Verify: tests/backlog/test_rp_function_join_order.py::test_a_from_functions_arguments_are_resolved_first
      Backlog-ID: RP-1528

## Found while working RP-1302 (2026-12-01)

All measured on a private PostgreSQL 15.20 cluster (`e`, `k` analysed, 1000
rows each, `k.a` the primary key).

- [ ] **A LEFT JOIN with an `IS NULL` filter beside an expression
      comparison is unpriced.** `explain select e.b from e left join k on
      e.a = k.a where length(e.b) > 1 and k.b is null` is a Hash Right
      Join on PostgreSQL, `cost=24.16..46.24 rows=1`; here it is an
      unpriced join in its written order. (A cross join, a `<>` join and
      a `<` join beside such a comparison are priced since RP-2128, and
      `on e.a = k.a where e.b || 'x' = 'v1x' and k.a < 50`, a Merge Join,
      since RP-1714.)
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's is null filter beside an expression qual is priced]
      Backlog-ID: RP-1565

- [ ] **A HAVING prints no `Filter`.** `explain (costs off) select count(*)
      from e having count(*) > 0` prints `Aggregate` over `Seq Scan on e`;
      PostgreSQL prints `Filter: (count(*) > 0)` under the Aggregate, and
      under a HashAggregate's `Group Key` for `group by e.b having count(*)
      > 0`. With costs on, the plan is unpriced too. With no FROM, `select
      count(*) having count(*) > 0` prints no `Filter` either, and `select
      1 having count(*) > 0` or `having false` reads the Aggregate through
      a `Subquery Scan on *grp*` (`__grp`); PostgreSQL prints `Aggregate`
      with `Filter:` straight over the `Result`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a having prints its filter], tests/backlog/test_rp_explain_costs.py::test_plan[a grouped having prints its filter], tests/backlog/test_rp_found_rp303.py::test_a_from_less_having_is_the_aggregates_filter
      Backlog-ID: RP-1566

- [ ] **An aggregate over a subquery that joins prints a `Result`.**
      `explain (costs off) select count(*) from (select e.b from e join k
      on e.a = k.a) s` prints `Aggregate` over `Result`, with no join or
      scan; PostgreSQL pulls the subquery up and prints the `Hash Join` on
      `(e.a = k.a)` of both scans. Such a source is `Aggregate::join`,
      which `plan_tree` does not draw. With `where length(e.b) > 1` in the
      subquery it is drawn as `Subquery Scan on s` instead.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over a joined subquery prints the join]
      Backlog-ID: RP-1567

- [ ] **An aggregate over a chain of three tables keeps its written
      order.** `explain (costs off) select count(*) from e join k on e.a =
      k.a join x on x.a = k.a` (setup in the gap test) hashes `x` onto the
      pair on `(k.a = x.a)`; PostgreSQL hashes the pair and probes it with
      `x`, on `(x.a = e.a)`. The same chain under a plain select (`select
      e.b, k.b, x.c`) is right: the join search runs for `Statement::Select`
      alone, as does the class-constant chain (`chain_class_constant`)
      where the WHERE fixes the key.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate over a three-table chain is searched]
      Backlog-ID: RP-1568

- [ ] **An aggregate over a join is unpriced where it reads an
      expression.** `explain select sum(e.a + k.a) from e join k on e.a =
      k.a` prices the Hash Join but prints the Aggregate at zero,
      `(cost=50.14..50.15 rows=1 width=8)` there: `agg_clause_costs`
      declines an expression argument. (One over a join of an index range
      is priced since RP-1356.)
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an aggregate of an expression over a join is priced]
      Backlog-ID: RP-1569

## Found while working RP-1313 (2026-12-01)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8 over
2,000 analysed rows `('x'||i, i)`. The gap tests are in
`tests/backlog/test_rp_found_rp1313.py`, each checked to pass on 15.20.

- [ ] **A `char(n)` column compared with `text` is estimated from its statistics.** `c >= 'x19  '::text`
      (`c char(5)`) is `(cost=0.00..36.00 rows=981)` here; 15.20 says
      `(cost=0.00..41.00 rows=667)`. The comparison casts the column
      (`(c)::text`, `rtrim1`): an expression with no statistics, whose
      call `cost_qual_eval` charges. Only the estimate differs.
      Verify: tests/backlog/test_rp_found_rp1313.py::test_a_text_constant_has_no_statistics
      Backlog-ID: RP-1586

- [ ] **EXPLAIN prints a `char(n)` column's cast constant unfolded.** `c >=
      'x19'::char(5)` prints `'x19'::character(5)` and `c >= 'x19
      '::varchar` prints `('x19  '::character varying)::bpchar`; 15.20
      prints the folded constants `'x19  '::character(5)` and `'x19
      '::bpchar`. An `ARRAY[...]` of constants is folded (RP-1312, fixed,
      `folded_array_values` in ruleutils, which pads and truncates a
      `char(n)` member). Only the text differs.
      Verify: tests/backlog/test_rp_found_rp1313.py::test_explain_folds_a_cast_constant
      Backlog-ID: RP-1587

- [ ] **A comparison of an unsized `bpchar` column is unpriced.** `d >= 'x19'`
      (`d bpchar`) prints `(cost=0.00..0.00 rows=0 width=0)`; 15.20 says
      `(cost=0.00..36.00 rows=981 width=4)`. The cell keeps its blanks, so
      the WHERE runs per row (`references_blank_keeping_bpchar`) and the
      estimate has no filter to read.
      Verify: tests/backlog/test_rp_found_rp1313.py::test_a_range_on_an_unsized_bpchar_is_priced
      Backlog-ID: RP-1588

- [ ] **Two `char(n)` bounds alike but for their blanks are estimated alike.** `(c >= 'x19  ' and b < 1000) or (c >= 'x19' and b > 1500)` is
      `(cost=0.00..46.00 rows=613)` here and `(cost=0.00..51.00 rows=676)`
      in 15.20. The filter holds both as `x19`, so `where_or` takes them
      out of the OR as one clause where `equal()` compares the datums, and
      `explain_bpchar_bound`, which cannot tell them apart, reads the
      key. The two arms of a UNION ALL over one table also read the key.
      The fix carries each constant as written with its own clause. (What
      is left of RP-1313. Outside EXPLAIN, where the planner's estimates
      also choose a grouping's order, a bound is still read trimmed.)
      Verify: tests/backlog/test_rp_found_rp1313.py::test_two_bounds_alike_but_for_their_blanks
      Backlog-ID: RP-1589

- [ ] **EXPLAIN does not price BETWEEN SYMMETRIC or a range against ANY.** `b between symmetric 19 and 15` and `b >= any(array[1900])` print
      `(cost=0.00..0.00 rows=0 width=0)`; 15.20 says `(cost=0.00..51.00
      rows=5)` and `(cost=0.00..33.50 rows=101)` (`scalararraysel`). A
      `char(n)` column is the same.
      Verify: tests/backlog/test_rp_found_rp1313.py::test_a_symmetric_or_any_range_is_priced
      Backlog-ID: RP-1591

- [ ] **EXPLAIN leaves out a Filter that compares with a bound parameter.** Sent
      with a Bind value, `explain select b from t where c >= $1` prints
      the `Seq Scan` alone, priced; 15.20 prints the value below it,
      `Filter: (c >= 'x19  '::bpchar)`.
      Verify: tests/backlog/test_rp_found_rp1313.py::test_explain_prints_a_bound_parameters_filter
      Backlog-ID: RP-1593

- [ ] **EXPLAIN EXECUTE of a prepared SELECT is refused.** After `prepare p(int)
      as select b from t where a = $1`, `explain (costs off) execute p(5)`
      is 0A000 `EXPLAIN of this statement is not supported yet`; 15.20
      prints `Seq Scan on t` and `Filter: (a = 5)`.
      Verify: tests/backlog/test_rp_found_rp1313.py::test_explain_execute_prints_the_prepared_plan
      Backlog-ID: RP-1594

## Found while working RP-1352 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster over
`create type ct as (a int, b int[])` and `t (k int, s smallint, txt text,
arr int[], ta text[], j jsonb, c ct)`. The gap tests are in
`tests/backlog/test_rp_found_rp1352.py`.

- [ ] **A field of a composite value cannot be subscripted in one step.**
      `select (c).b[2] from t` is 0A000 `this field selection is not
      supported yet`, as are `(c).b[1:1]` and `(row(1, array[2,
      3])::ct).b[1]`; PostgreSQL 15.20 answers 7, `{6}` and 2 (`((c).b)[2]`
      works here). A view over it is created, with the column typed
      `integer[]` where 15.20 says `integer`, and fails when read.
      Verify: tests/backlog/test_rp_found_rp1352.py::test_a_subscripted_field_of_a_composite
      Backlog-ID: RP-1605
- [ ] **`pg_get_viewdef` prints a COLLATE as written.** Over `select txt
      collate "C" as x from t` it answers ` SELECT txt COLLATE "C" AS x
      FROM t;`; 15.20 prints `(t.txt COLLATE "C")` (the printer has no
      `CollateClause` arm).
      Verify: tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_of_a_collate
      Backlog-ID: RP-1607
- [ ] **`pg_get_viewdef` prints a call of a user's function as written.**
      Over `select fi(k) as x from t`, with `fi(int)` a SQL function, it
      answers ` SELECT fi(k) AS x FROM t;`; 15.20 prints `fi(t.k)`.
      Verify: tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_of_a_users_function
      Backlog-ID: RP-1608
- [ ] **An untyped literal is not an array subscript.** `select arr['1']
      from t` is 42804 `array subscript must have type integer`; 15.20
      coerces the literal to `integer` and answers the element, and
      `arr['x']` is 22P02 `invalid input syntax for type integer: "x"` at
      the literal. Both are decided from the value here
      (`arrays::subscript_index`), not from the subscript's type.
      Verify: tests/backlog/test_rp_found_rp1352.py::test_an_untyped_literal_array_subscript
      Backlog-ID: RP-1609
- [ ] **`pg_get_expr` of a DEFAULT that was folded prints its value.**
      `default (array[4, 5])[2]` reads back as `5`, `default array[4, 5]`
      as `'{4,5}'::integer[]` and `default coalesce(null, 3)` as `3`;
      15.20 prints the expression: `(ARRAY[4, 5])[2]`, `ARRAY[4, 5]`,
      `COALESCE(NULL::integer, 3)`.
      Verify: tests/backlog/test_rp_found_rp1352.py::test_pg_get_expr_of_a_constant_expression_default
      Backlog-ID: RP-1610
- [ ] **EXPLAIN puts a subscripted qual before a cheaper one.** `where
      arr[1] = 5 and txt is null` prints `Filter: ((arr[1] = 5) AND (txt
      IS NULL))`; 15.20 sorts the cheaper qual first (`order_qual_clauses`),
      `((txt IS NULL) AND (arr[1] = 5))`, as this server does for
      `k = 5 and txt is null`.
      Verify: tests/backlog/test_rp_found_rp1352.py::test_explain_orders_a_subscripted_qual_by_cost
      Backlog-ID: RP-1611

## Found while working RP-1314 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster over the
gap tests' analysed `e` and `k` (1000 rows, `k.a` the primary key) and an
`f` like `e`.

- [ ] **A join on a type whose `=` is not mergejoinable is drawn as a Merge
      Join.** Over `x1` and `x2 (x xid, b box)`, `explain (costs off)
      select 1 from x1 join x2 on x1.x = x2.x` is a `Merge Join` over two
      Sorts here; PostgreSQL 15.20 prints a `Hash Join` (`xid`'s `=` hashes
      and does not merge: `oprcanhash`, `oprcanmerge`), and for `x1.b =
      x2.b` a `Nested Loop` with a Join Filter over a Materialize (`box`'s
      does neither). The other such types are `cid` and `aclitem`, which
      hash, and `path`, `circle`, `lseg` and `line`, which do not.
      No planner code reads `oprcanmerge`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join on an xid hashes], tests/backlog/test_rp_explain_costs.py::test_plan[a join on a box is a nested loop]
      Backlog-ID: RP-1631
- [ ] **`x = x` is not made `x IS NOT NULL`.** `explain (costs off) select
      1 from e where a = a` prints `Filter: (a = a)`; PostgreSQL 15.20
      prints `Filter: (a IS NOT NULL)`, as `process_equivalence` replaces
      a strict `=` of one expression with itself, once for each time it
      is written (`b = b and b = b` is `((b IS NOT NULL) AND (b IS NOT
      NULL))`). Beside a join it leaves the plan unpriced.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a column equal to itself is not null]
      Backlog-ID: RP-1632
- [ ] **A LEFT join on two or more clauses ordered by its nullable
      side's join key is unpriced.** Since RP-1757 such a join is priced
      alone and under an ORDER BY of a column no clause names; ordered by a
      join key of the nullable side it is not. Its merge on an expression
      pair and a column pair (`e left join e e2 on e.a + 1 = e2.a + 2 and
      e.b = e2.b order by e2.b`) is, in PostgreSQL 15.20, `Sort
      (cost=209.49..211.99 rows=1000 width=14)` over a `Merge Left Join
      (cost=129.66..159.66 rows=1000 width=14)`; on two column pairs
      (`on e.a = e2.a and e.b = e2.b order by e2.b`) `Sort
      (cost=103.33..105.83 rows=1000 width=14)` over the `Hash Left Join
      (cost=30.00..53.50 rows=1000 width=14)`. Here a Sort over a Hash
      Left Join, every cost zero: `joined_sort_select` takes an ORDER BY
      of a join key only for a join on ONE clause (`clauses.len() +
      expr_keys.len() != 1` declines), where `key_order_of` weighs the
      Sort against paths in the key's order.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join on an expression pair and a column pair ordered by the inner column]
      Backlog-ID: RP-1633
- [ ] **An UPDATE's FROM join is joined before the target.** `explain
      (costs off) update e set b = 'x' from k join f on k.a = f.a where
      e.a = k.a` hashes `(k join f)` under a join with `e`; PostgreSQL
      15.20 joins `e` and `k` first and hashes `f`, as its join search
      takes the target with the FROM's tables.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an update's from join is searched with its target]
      Backlog-ID: RP-1634
- [ ] **EXPLAIN of an EXISTS over a join prints `Filter: (...)`.** `explain
      (costs off) select e.b from e where exists (select 1 from k join f
      on k.a = f.a where k.b = e.b)` prints a Seq Scan with `Filter:
      (...)`; PostgreSQL 15.20 pulls the sublink up, a Hash Join of `e`
      with a HashAggregate (`Group Key: k.b`) over the join. The sublinks
      pulled up here read one table (RP-411).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an exists over a join is pulled up]
      Backlog-ID: RP-1635
- [ ] **A name a sibling FROM item hides has no HINT.** `select 1 from e
      join k on e.a = k.a, f join k k2 on e.a = k2.a` is 42P01 `missing
      FROM-clause entry for table "e"`; PostgreSQL 15.20's is `invalid
      reference to FROM-clause entry for table "e"`, with the HINT `There
      is an entry for table "e", but it cannot be referenced from this
      part of the query.` (`errorMissingRTE`). So is a join nested on the
      other side of a JOIN.
      Verify: tests/backlog/test_rp_found_rp1314.py::test_a_sibling_items_name_is_an_invalid_reference
      Backlog-ID: RP-1636
- [ ] **An ON naming an outer query's table that a later item shadows is
      42P01.** `select e.a, (select count(*) from (f join k on e.a = k.a)
      join (select 7 as a) e on e.a = k.a) from e where e.a in (7, 8)` is
      42P01 `missing FROM-clause entry for table "e"`; PostgreSQL 15.20
      reads the inner ON's `e` as the outer query's, the only `e` in view
      there, and the outer ON's as the subquery's, and answers (7, 1000)
      and (8, 0). Where the name is taken for the local one is not yet
      known.
      Verify: tests/backlog/test_rp_found_rp1314.py::test_an_on_names_the_outer_table_a_later_item_shadows
      Backlog-ID: RP-1637
- [ ] **An equality repeated with and without its table's name is two
      clauses.** Over an analysed `g (x int, y text)`, `explain select g.y,
      k.b from g join k on g.x = k.a and x = k.a` prints `Hash Cond: ((g.x
      = k.a) AND (g.x = k.a))` and `rows=1`; PostgreSQL 15.20 prints `Hash
      Join (cost=27.50..45.14 rows=1000 width=6)`, `Hash Cond: (g.x =
      k.a)`. With one spelling in the ON and the other in the WHERE the
      join is unpriced. `drop_redundant_equalities` compares the names as
      written, where `process_equivalence` compares the resolved columns;
      resolving a bare name there must respect a CTE's name and an
      ambiguous one's 42702. The rows are right.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an on equality repeated by its bare name], tests/backlog/test_rp_explain_costs.py::test_plan[an on's bare equality repeated by the where]
      Backlog-ID: RP-1638

## Found while working RP-1361 (2026-12-01)

Measured on PostgreSQL 15.20 (a private cluster). The gap tests are in
`tests/backlog/test_rp_found_rp1361.py`.

- [ ] **A rule action's missing function, type or operator is
      accepted.** `create rule r as on insert to t do instead select
      nosuchfn(1)` is 42883 `function nosuchfn(integer) does not exist` at
      the call on PostgreSQL, with its HINT; `1::nosuchtype` is 42704 and
      `1 === 2` is 42883, each at its name or operator. Here each answers
      `CREATE RULE`. The analysis (`nodetostring`'s `func.rs`, `types.rs`,
      `oper.rs`) still returns `unsupported` for a name it cannot find, so
      the statement goes ahead; RP-1361 made a missing relation or column
      refuse. `func_get_detail`'s errors need their DETAIL and HINT
      (`ParseFuncOrColumn`, `op_error`), and the user rows of `pg_proc`,
      `pg_type` and `pg_operator` need checking for completeness first (the
      built-in `pg_proc` rows match but for
      `binary_upgrade_set_next_attribute_versions`).
      Verify: tests/backlog/test_rp_found_rp1361.py::test_rule_action_missing_function_type_operator
      Backlog-ID: RP-1644
- [ ] **A user table cannot take a system catalog's name.** `create
      table public.pg_class (zz int)` is `CREATE TABLE` on PostgreSQL (the
      name is looked up in the schema it is created in); here it is 42P07
      `relation "pg_class" already exists`.
      Verify: tests/backlog/test_rp_found_rp1361.py::test_table_named_as_a_catalog
      Backlog-ID: RP-1645
- [ ] **WITH RECURSIVE does not see a later item that is not recursive.** `with
      recursive a1 as (select * from a2), a2 as (select 1 as q) select q
      from a1` is one row on PostgreSQL, which sorts the items by what they
      refer to (`makeDependencyGraph`); here it is 42P01 `relation "a2"
      does not exist`. The analysis already sorts them
      (`cte_walk::dependency_order`); the planner does not.
      Verify: tests/backlog/test_rp_found_rp1361.py::test_with_recursive_forward_reference
      Backlog-ID: RP-1646
- [ ] **A recursive query's own errors have no position.** A recursive
      term that changes a column's type (42804) or holds an aggregate
      (42P19), and an item not of the recursive form (42P19), are
      positioned on PostgreSQL (at the column, the aggregate and the item's
      name); here they have none. `recursive_select_refusal` sends the
      location an analysis error has, so what is missing is `.at(...)` in
      `analyze_cte_target_list`, `agg_check.rs` and `cte_walk.rs`.
      Verify: tests/backlog/test_rp_found_rp1361.py::test_recursive_query_errors_positioned
      Backlog-ID: RP-1647
- [ ] **An error in a PL/pgSQL block's own DDL may lack its internal
      query.** `do $$ begin create table t2(x nosuchtype); end $$` reports
      internal query `create table t2(x nosuchtype)` and internal position
      19 on PostgreSQL; here the 42704 has neither. A `CREATE RULE`
      statement's refusal is the same, though one run by `EXECUTE` has
      both, and so does a `CREATE VIEW` statement's.
      Verify: tests/backlog/test_rp_found_rp1361.py::test_plpgsql_ddl_error_internal_query
      Backlog-ID: RP-1648
- [ ] **A view over a temporary table is made permanent.** `create temp
      table tt(p int); create view v as select p from tt` makes a temporary
      view on PostgreSQL (`DefineView`, `isQueryUsingTempRelation`, with a
      NOTICE; `relpersistence` is `t`), and in a named permanent schema is
      42P16 `cannot create temporary relation in non-temporary schema`.
      Here it is a permanent view (`p`) that outlives its table. The
      analysis now records whether a query opened a temporary relation
      (`Analyzer::uses_temp`), but `CREATE TEMP VIEW` itself is refused
      (0A000), and needs building first.
      Verify: tests/backlog/test_rp_found_rp1361.py::test_view_over_temp_table_is_temporary
      Backlog-ID: RP-1649
- [ ] **A join's ON, or a NATURAL join's column pair, is not analysed.**
      A statement PostgreSQL refuses returns rows here. `select e.b from e
      left join (select distinct a from k) s on s.nosuch = e.a` is 42703
      `column s.nosuch does not exist` on a private PostgreSQL 15.20
      cluster; `select e.b from e left join k on k.a` (`a` an int) is 42804
      `argument of JOIN/ON must be type boolean, not type integer`; and
      `select e.b from e natural left join (select 'x' as a) s` is 42804
      `JOIN/USING types integer and text cannot be matched`. Here each runs
      and returns every row of `e`, and EXPLAIN plans it. Found while
      working RP-1106.
      Verify: tests/backlog/test_rp_found_rp1106.py::test_a_joins_condition_is_analysed
      Backlog-ID: RP-1687
- [ ] **A LEFT JOIN ON TRUE to a one-row subquery read outside the select
      list is not removed.** RP-1106 substitutes such a subquery's columns
      where the select list alone reads them and the join is the whole
      FROM. Elsewhere PostgreSQL's PlaceHolderVar (`pull_up_simple_subquery`
      wraps it, `remove_result_refs` moves it) is not its constant: `order
      by s.a` prints `Sort Key: (1)`, `group by s.a` prints `Group Key: 1`,
      and `where s.a = e.a` prints `Filter: (1 = a)`, which is never an
      Index Cond, as the PlaceHolderVar counts as a reference to `e`. Here
      each is still a Nested Loop over `Subquery Scan on s` (a private
      PostgreSQL 15.20 cluster prints the scan of `e` alone). Closing it
      needs an expression the planner does not fold, sort away or match to
      an index: the ORDER BY lowering drops a key that is a pseudoconstant
      (`correlated::pseudoconstant`, RP-1747), so the substitute must not
      plan as a literal there. Left as well: an aggregate or a sublink over the column, its
      whole row, and one with another join above it. Found while working
      RP-1106.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a one-row subquery sorted on is removed], tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a one-row subquery grouped on is removed], tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a one-row subquery a where reads is removed]
      Backlog-ID: RP-1688
- [ ] **A LEFT JOIN to a distinct LATERAL subquery, or one whose distinct
      column is a set-returning call, is not removed.** `explain (costs
      off) select e.b from e left join lateral (select distinct k.a from k
      where k.b = e.b) s on s.a = e.a`, and the same over `(select distinct
      generate_series(1, 2) as g from k) s on s.g = e.a`, print a join; a
      private PostgreSQL 15.20 cluster prints `Seq Scan on e`.
      `join_removal.rs` takes no LATERAL item (what it reads of the outer
      side stays in that scan's target list, RP-1486), and `optype` does
      not type the call, so its equality is not compared. Found while
      working RP-1106.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a distinct lateral subquery is removed], tests/backlog/test_rp_explain_costs.py::test_plan[a left join to a distinct set-returning call is removed]
      Backlog-ID: RP-1689
- [ ] **EXPLAIN does not inline a CTE named as the table it reads.**
      `explain (costs off) with k as (select * from k) select k.a from k`
      prints a `CTE Scan on k`; a private PostgreSQL 15.20 cluster inlines
      the CTE and prints `Seq Scan on k`. `statement_ctes` counts every
      relation of the CTE's name in the statement, so the table its own
      body reads makes it two references; a plain WITH's body sees only the
      CTEs before it. Found while working RP-1106.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a cte named as the table it reads is inlined]
      Backlog-ID: RP-1690

## Found while working RP-798 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster (locale
C.UTF-8).

- [ ] **`LIKE` and `ILIKE` are wrong for a text holding a newline.** Over the
      rows 1 `E'a\nb'`, 2 `'a b'` and 3 `E'a b\n'`, PostgreSQL 15.20 answers
      `t like '%b'`, `t like 'a_b'` and `t ilike 'A%B'` with 1 and 2, and
      `t not like '%b'` with 3; here 2 and 3, and 1. So a multi-line value
      is missed and one ending in a newline wrongly found, in a WHERE and
      in an expression (`select E'a\nb' like '%b%'` is false here), except
      that `E'a\n' like 'a'` is right in an expression. `%` and `_`
      match any character in PostgreSQL's `MatchText`, and the pattern
      spans the whole text. `like_to_regex` writes them as `.*` and `.`,
      which stop at a newline, and ends the pattern with `$`, which the
      `$regex` filter reads as PCRE (RP-1235 was the same `$` for `~`, fixed
      by spelling it `\z`, `regex_flavour::end_anchors`). The
      lowered regex also reaches `ScanPattern` and the storage layer's
      prefix scan, so a new spelling (`(?s)`, `\z`) has to keep those
      reading its fixed prefix; `like_match::like_match` is already the port
      of `MatchText` for the per-row path.
      Verify: tests/backlog/test_rp_found_rp798.py::test_like_matches_across_a_newline
      Backlog-ID: RP-1709
- [ ] **`pg_views` lists no system view.** PostgreSQL 15.20 has a row for
      each of the 140 views of `pg_catalog` and `information_schema`, its
      definition `pg_get_viewdef`'s; here only the database's own views
      (`catalog_rows`' `"pg_views"` arm reads `VIEW_COLLECTION` alone, and
      names every schema `public`). `PgHandler::system_viewdef` now prints
      the definitions.
      Verify: tests/backlog/test_rp_found_rp798.py::test_pg_views_lists_the_system_views
      Backlog-ID: RP-1710
- [ ] **`pg_get_viewdef` of a user view over `generate_series(1, <int2
      column>)` is as written.** For `select c.relname, g.n from pg_class c,
      generate_series(1, c.relnatts) g(n)` PostgreSQL 15.20 prints `LATERAL
      generate_series(1, (c.relnatts)::integer) g(n)`, the implicit cast to
      the overload chosen; `ruleutils` does not add it and refuses the
      view. The system views are printed from their analysed query
      (`nodetostring::deparse`, a port of `get_query_def`), which prints
      it: a user view's query printed the same way would close this.
      Verify: tests/backlog/test_rp_found_rp798.py::test_viewdef_of_a_series_to_a_smallint_column
      Backlog-ID: RP-1711
- [ ] **`pg_stat_get_replication_slot` is not supported.** `select
      s.slot_name, s.spill_txns from pg_replication_slots r, lateral
      pg_stat_get_replication_slot(slot_name) s` is no rows on PostgreSQL
      15.20; here 0A000, and a view over it is 42703 `column s.slot_name
      does not exist`, as `s` has no columns.
      Verify: tests/backlog/test_rp_found_rp798.py::test_a_lateral_pg_stat_get_replication_slot
      Backlog-ID: RP-1712

## Found while working RP-1420 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster. The gap
tests are in `tests/backlog/test_rp_found_rp1420.py`.

- [ ] **ALTER TABLE DROP COLUMN drops a column a view reads.** `create
      view v as select a from t; alter table t drop column a` is 2BP01
      `cannot drop column a of table t because other objects depend on
      it` on PostgreSQL 15.20, DETAIL `view v depends on column a of
      table t`, and the view still answers. Here the column goes and
      `select * from v` is 42703 from then on; with CASCADE PostgreSQL
      drops the view (`drop cascades to view v`). `dependency.rs`' walk
      (RP-1420) already finds the view from the column: the targets it
      reaches by a normal dependency are the ones to refuse or cascade
      to, as `reportDependentObjects` does.
      Verify: tests/backlog/test_rp_found_rp1420.py::test_a_column_a_view_reads_is_not_dropped_without_cascade
      Backlog-ID: RP-1739

- [ ] **A dropped column's UNIQUE index stays in `pg_index`.** `create
      table t (a int, c int unique); alter table t drop column c`: on
      PostgreSQL 15.20 the constraint and its index go with the column
      and `pg_index` has no row for the table. Here `pg_constraint` and
      `pg_class` lose theirs and `pg_index` still lists `t_c_key`, so
      `pg_depend` has the index depending on the table and a later DROP
      TABLE reports `drop auto-cascades to index t_c_key`.
      Verify: tests/backlog/test_rp_found_rp1420.py::test_a_dropped_columns_index_leaves_pg_index
      Backlog-ID: RP-1740

## Found while working RP-1435 (2026-12-01)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster. The gap
tests are in `tests/backlog/test_rp_found_rp1435.py`.

- [ ] **Two explicit collations conflict only as the operands of one
      comparison.** `select 'a' collate "C" || 'b' collate "POSIX"` is
      42P21 `collation mismatch between explicit collations "C" and
      "POSIX"` on PostgreSQL 15.20, at the second COLLATE (position 31),
      and so is `select ('a' collate "C" || 'x') < ('b' collate "POSIX")`
      (40): `assign_collations_walker` carries an explicit collation up
      through every operator and function, and two different ones
      conflict wherever they meet. Here `enum_order`'s `coll_between`
      reads only the direct operands of a comparison or an ordering, so
      the first answers `ab` and the second `t`. The same expressions are
      accepted where they are stored: a CHECK (`check ((a collate "C" ||
      'x') < (b collate "POSIX"))`), a column DEFAULT (position at the
      clause), a generated column, an index expression, a domain's CHECK
      and a partition key (the last two with no position on PostgreSQL).
      The fix derives each expression's collation and its strength
      bottom-up as `parse_collate.c` does, and reports the conflict from
      there.
      Verify: tests/backlog/test_rp_found_rp1435.py::test_explicit_collations_conflict_below_an_operator, tests/backlog/test_rp_found_rp1435.py::test_a_stored_expressions_explicit_collations_conflict
      Backlog-ID: RP-1755

## Found while working RP-1454 (2026-12-02)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster. The gap
tests are in `tests/backlog/test_rp_found_rp1454.py`.

- [ ] **ADD CONSTRAINT UNIQUE USING INDEX ignores the index it names.**
      On PostgreSQL 15.20 `alter table x add constraint k unique using
      index i` makes `i` the constraint's index, renamed to `k` with the
      NOTICE `ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index
      "i" to "k"`, and refuses an index that is not unique (42809 `"i" is
      not a unique index`, DETAIL `Cannot create a primary key or unique
      constraint using such an index.`) or not valid (55000 `index "i" is
      not valid`), both at the constraint (position 23 in the test). Here
      the planner reads `ConstrUnique` without its `indexname`: the
      constraint is built over no columns, so over a unique index it is
      23505 `could not create unique index "k"`, `Key ()=() is
      duplicated.`, and over a plain one it answers ALTER TABLE. ADD
      PRIMARY KEY USING INDEX, which does take the index, raises the same
      two refusals with no position and the 42809 with no DETAIL.
      Verify: tests/backlog/test_rp_found_rp1454.py::test_add_unique_using_index_takes_the_index_over
      Backlog-ID: RP-1766

- [ ] **`pg_get_indexdef(oid, 0, true)` keeps an operator key's extra
      parentheses.** psql's `\d` lists an index by the pretty form, which
      on PostgreSQL 15.20 prints `((10 / (a - 1)))` for the key that the
      plain form prints `(((10 / (a - 1))))`. Here both print the plain
      form's, so `\d` shows `"dz" btree (((10 / (a - 1))))`. A function
      key (`lower(b)`) prints the same in both. RP-1560 is the same
      mechanism in a unique violation's DETAIL.
      Verify: tests/backlog/test_rp_found_rp1454.py::test_pretty_indexdef_prints_an_operator_key_once_parenthesised
      Backlog-ID: RP-1767

## Found while working RP-411 (2026-12-02)

Measured on a private, freshly initdb'd PostgreSQL 15.20 cluster, over the
gap tests' `_COERCED` tables.


## Found while working RP-1312 (2026-12-02)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8. The gap
tests are in `tests/backlog/test_rp_found_rp1312.py`.

- [ ] **A WHERE comparing an `ARRAY[...]` of one column is refused.**
      `select x from t where array[x] = array[1]` over `t (x int, b int)`
      is 42883 `operator does not exist: text[] = integer[]`, and so are
      `array[1, 2] @> array[x]`, `array[b] <@ array[1, 2]`, and the same
      WHERE in an UPDATE or a DELETE; 15.20 compares two `integer[]`s.
      The same comparison is accepted ANDed with another (`1 = 1 and
      ...`), in the select list, over `array[x, 1]` or `array[x]::int[]`:
      some path that types a lone WHERE comparison reads a one-column
      `ARRAY[...]` as `text[]`. Not diagnosed.
      Verify: tests/backlog/test_rp_found_rp1312.py::test_a_where_of_an_array_of_one_column
      Backlog-ID: RP-1801

## Found while working RP-1077 (2026-12-03)

Measured against PostgreSQL 15.20 (port 5415).

- [ ] **A relation's `relfilenode` never moves.** PostgreSQL gives a
      relation a new filenode whenever it rewrites its storage: `TRUNCATE`,
      `VACUUM FULL`, `CLUSTER`, `REINDEX`, and an `ALTER TABLE ... ALTER
      COLUMN ... TYPE` that rewrites the table each leave `pg_class.relfilenode`
      different from the relation's oid (`RelationSetNewRelfilenode`), and
      `VACUUM FULL pg_class` moves a mapped catalog's entry in the relation
      mapper (`pg_relation_filenode('pg_class')` 1259 becomes a new oid).
      Here `relfilenode` is computed from the oid on every read
      (`catalog_fill.rs`, `"relfilenode"`), so after each of those statements
      it still equals the oid, and `pg_relation_filenode` (RP-1077, which
      reads it) answers the oid too. The faithful model is a persisted
      `relfilenode` per relation that each rewrite assigns from the oid
      counter (`GetNewRelFileNode`) and a relation map for the mapped
      catalogs, which is where `tasks/plan-rp1075-catalog-relations.md`
      section 2.4 puts "the relfilenode's place"; whether a rewrite here
      also moves the relation to a new WiredTiger ident (as PostgreSQL's
      file moves) is part of that design.
      Verify: tests/backlog/test_rp_storage_model.py::test_a_rewrite_moves_the_relfilenode
      Backlog-ID: RP-1829

## Found while working RP-1378 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1220.py`.

- [ ] **A PL/pgSQL function takes or returns a pseudo-type.** `create
      function f(cstring) returns int language plpgsql as 'begin return
      1; end'` makes the function, as does `returns cstring`, and a shell
      type (whose `typtype` is `p`) passes the same way; on PostgreSQL
      15.20 each is 0A000 `PL/pgSQL functions cannot accept type cstring`
      / `cannot return type cstring` (`plpgsql_validator`: a pseudo-type
      argument only when polymorphic, a pseudo-type result only for
      `trigger`, `event_trigger`, `record`, `void` or a polymorphic one).
      A shell is first a NOTICE 42809
      `argument type s.c is only a shell` (`return type ...` for the
      result) from `interpret_function_parameter_list` /
      `compute_return_type`, which the planner has no way to send.
      Verify: tests/backlog/test_rp_found_rp1220.py::test_plpgsql_function_refuses_a_pseudo_type
      Backlog-ID: RP-1860

## Found while working RP-1358 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster, the gap tests' analysed
`e` and `k`; the gap tests are in `tests/backlog/test_rp_explain_costs.py`.

- [ ] **A filtered subquery or view in a comma FROM list is not pulled
      up.** `explain select e.a, s.b from e, (select * from k where b =
      'v1') s where s.a = e.a` is in PostgreSQL 15.20 a `Hash Join` with
      `Hash Cond: (e.a = k.a)` over `Seq Scan on k` with `Filter: (b =
      'v1'::text)`; through a view `ev` (`select * from e where b =
      'v1'`) the same over `Seq Scan on e e_1`. Here the costs are
      PostgreSQL's, but the scan is drawn `Seq Scan on k s` (`e s` for the
      view), with no Hash Cond and no Filter: `pull_up_join_sides`
      (`subquery_pullup.rs`) takes only a JOIN's sides
      (`take_side`), so a comma item is left as written.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a comma join to a filtered subquery is pulled up], tests/backlog/test_rp_explain_costs.py::test_plan[a comma join to a filtered view is pulled up]
      Backlog-ID: RP-1864

- [ ] **A LEFT join's ON repeating a restriction of its nullable side
      filters its scan twice.** `explain select * from e left join k on
      k.a = e.a and k.b = 'v1' and k.b = 'v1'` is in PostgreSQL 15.20
      `Hash Left Join (cost=18.75..36.39 rows=1000 width=14)` over `Seq
      Scan on k (cost=0.00..17.50 rows=100 width=7)` with `Filter: (b =
      'v1'::text)`: both are one equivalence class, one clause. Here the
      scan's Filter is the AND of both, `rows=10` (each selectivity
      applied again) and `cost=0.00..20.00`. The same where a pulled-up
      subquery's WHERE (`(select * from k where b = 'v1') s`) and the ON's
      `s.b = 'v1'` say it once each, which with `where s.b is null` is
      PostgreSQL's `Hash Anti Join (cost=18.75..45.49 rows=900)`; here
      `rows=990`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on repeating its nullable side's restriction filters once], tests/backlog/test_rp_explain_costs.py::test_plan[a left join's on repeating a filtered subquery's where filters once]
      Backlog-ID: RP-1865

## Found while working RP-1397 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster.

- [ ] **An unknown function over a user range's constructor is reported
      as the constructor.** With `r` a user range, `select nosuch(r(1,
      3))` is 42883 `function r(integer, integer) does not exist` at
      position 18 here; PostgreSQL 15.20 says `function nosuch(r) does
      not exist` at 8, as both do for `nosuch(int4range(1, 3))` (a
      misspelt multirange constructor over `r(1, 3)` is the same). The
      inner call is refused before the outer one is looked up; which of
      the dozen 42883 sites in `secantus-pgplan` does it is not traced.
      Verify: tests/backlog/test_rp_found_rp1397.py::test_unknown_function_over_a_user_range_constructor
      Backlog-ID: RP-1932

## Found while working RP-1399 (2026-12-03)

Measured on a private PostgreSQL 15.20 cluster. The gap tests are in
`tests/backlog/test_rp_found_rp1399.py`.

- [ ] **`DROP SCHEMA ... CASCADE` leaves a `language internal` function of
      the schema.** After `create function s.g(s.sh) returns cstring
      language internal ... as 'int4out'`, `drop schema s cascade` lists
      only the shell here (`drop cascades to 2 other objects` with an
      ordinary function beside it) and `g` stays in `pg_proc`, printed
      unqualified; PostgreSQL 15.20 drops it with the schema. An ordinary
      SQL function of the schema is dropped.
      Verify: tests/backlog/test_rp_found_rp1399.py::test_drop_schema_cascade_drops_its_internal_functions
      Backlog-ID: RP-1941
- [ ] **A shell is not completed with schema-qualified I/O functions.**
      `create type s.sh (input = s.sh_in, output = s.sh_out, like = int4)`
      over `s.sh_in(cstring)` and `s.sh_out(s.sh)` is 42883 `function
      s.sh_in(cstring) does not exist` here and `CREATE TYPE` on
      PostgreSQL 15.20.
      Verify: tests/backlog/test_rp_found_rp1399.py::test_shell_completed_with_qualified_io_functions
      Backlog-ID: RP-1942

## Found while working RP-1412 (2026-12-03)

- [ ] **A clause a partial index's predicate implies through an operator
      is left on the scan.** With `create index p_part on p (a) where b =
      'v1'`, `explain select * from p where b = 'v1' and b <> 'v2'` is in
      PostgreSQL 15.20 `Index Scan using p_part on p (cost=0.14..13.64
      rows=90 width=7)` and nothing more: `check_index_predicates` drops
      `b <> 'v2'` from `indrestrictinfo` too, as `predicate_implied_by`'s
      B-tree proof shows `b = 'v1'` implies it. Here a `Seq Scan on p
      (cost=0.00..20.00 rows=90 width=7)`: `implied_partials` proves only
      conjuncts the WHERE holds as written (and `IS NOT NULL` from a strict
      clause), and declines a further clause on a predicate's column; so
      does a predicate of a range (`a > 0`) a narrower one (`a > 5`)
      implies, and an `OR` whose every arm implies it (`b = 'v1' or b =
      'v1'`, left unpriced). The scan's `Filter` needs the clause's text
      left out, which `quals_on_scan` matches only against the predicate's
      own conjuncts.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a clause a partial index's predicate implies by its operator]
      Backlog-ID: RP-1949

- [ ] **A join side's partial index is no key index, and no join clause
      proves a predicate.** With `p_part` on `p (a) where b = 'v1'`,
      `explain select * from k join p on k.a = p.a where p.b = 'v1'` is in
      PostgreSQL 15.20 `Hash Join (cost=14.89..34.64 rows=100 width=14)`
      over the hashed `Index Scan using p_part on p (cost=0.14..13.64
      rows=100 width=7)`. Here the join is unpriced: `p_part` leads with
      the join key, so the side is `key_indexed`, but `key_index_by` sizes
      only full B-trees, and a side keyed by an index it cannot size is
      declined (RP-1133). The merge and nested-loop paths through the
      partial index are not weighed. A side whose partial index's predicate
      reads the join key is declined too (`hash_side_with`): PostgreSQL
      proves `a IS NOT NULL` from the strict `e.a = q.a`
      (`check_index_predicates` takes the join clauses movable to the
      relation) and reads that index.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a join side keyed by a partial index its where implies]
      Backlog-ID: RP-1950

## Found while working RP-1416 (2026-12-03)

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8. The gap
test is in `tests/backlog/test_rp_found_rp1416.py`.

- [ ] **`pg_stats` has no row for a timestamp or numeric column.** After
      `analyze m` over `m (c numeric, d timestamp, f float8)` of 1,000 rows
      (ten values each), PostgreSQL's `pg_stats` has a row per column:
      `c` with `avg_width` 4, `n_distinct` 10 and `most_common_vals`
      `{0,...,9}`, `d` with 8, 10 and the ten instants. Here only `f` has
      one. ANALYZE records both columns' statistics, which the planner
      reads (RP-1416), but `statistic::operators` names no `=` / `<` for
      `numeric` (1752 / 1754), `timestamp` (2060 / 2062) or `timestamptz`
      (1320 / 1322), so `statistic_row` shows none; showing them needs
      `value_of` to render a key back: a timestamp's in the session's
      DateStyle and TimeZone, a numeric's with the scale of the value
      ANALYZE kept, which its key (`numeric_sort_key`) does not hold.
      Verify: tests/backlog/test_rp_found_rp1416.py::test_pg_stats_has_a_row_for_timestamp_and_numeric_columns
      Backlog-ID: RP-1969

## Found while working RP-1429 (2026-12-03)

- [ ] **A user function's call in an EXPLAIN qual prints `(...)`, or not
      at all.** With `create function uloose(text) returns int language
      plpgsql immutable as ...`, `explain (costs off) select count(*) from
      s where uloose(s.b) > 0` is in PostgreSQL 15.20 `Seq Scan on s` with
      `Filter: (uloose(b) > 0)`; here `Filter: (...)` (under a Subquery
      Scan: an aggregate over a qual EXPLAIN does not price keeps the FROM
      subquery the executor filters in). Over an inner join the scan's Filter reads `(...)`
      too, and over a LEFT join (`e left join s ... where uloose(s.b) >
      0`) the join's `Filter: (uloose(s.b) > 0)` is missing outright. A
      field of one, `(tobox(s.b)).w > 0`, is the same. The ruleutils
      printer types a call through `function_sig` and `funcsig`, which do
      not know a user function's result type, so the qual is not printed.
      Verify: tests/backlog/test_rp_nonnullable.py::test_explain_prints_a_user_functions_call
      Backlog-ID: RP-1970

- [ ] **A COLLATE in an EXPLAIN qual prints `(...)`, or not at all.**
      `explain (costs off) select count(*) from s where s.b collate "C" >
      'v3'` is in PostgreSQL 15.20 `Seq Scan on s` with `Filter: ((b)::text
      > 'v3'::text)`; here `Filter: (...)`. Over `e left join s` (which it
      reduces to a Hash Join, as here) PostgreSQL prints that Filter on
      `s`'s scan and here there is none. The ruleutils printer has no arm
      for a `CollateClause`, as RP-1607 finds through `pg_get_viewdef`.
      Verify: tests/backlog/test_rp_nonnullable.py::test_explain_prints_a_collate
      Backlog-ID: RP-1971

- [ ] **EXPLAIN plans a ROW cast the statement refuses.** With `create
      type box2 as (w int)`, `explain (costs off) select count(*) from s
      where (row(s.a, s.b)::box2).w > 0` is in PostgreSQL 15.20 42846
      `cannot cast type record to box2` (two columns to a one-field type),
      as the statement itself is here too; here EXPLAIN prints a plan, over
      one table, an inner join and a LEFT join alike. Parse analysis
      (`coerce_record_to_complex`) refuses it before any planning, so
      EXPLAIN never gets as far.
      Verify: tests/backlog/test_rp_nonnullable.py::test_explain_refuses_a_row_cast_of_the_wrong_width
      Backlog-ID: RP-1972

## Found while working RP-1430 (2026-12-03)

Measured on PostgreSQL 15.20 (port 5415) with the objects of
`tests/backlog/test_rp_nonnullable.py`'s `_SETUP`.

- [ ] **A user function called with named arguments is 0A000.** With
      `create function unamed(x int) returns int language sql as 'select x
      * 2'`, `select unamed(x => 3)` is 6 in PostgreSQL 15.20 and
      `NamedArgExpr is not supported yet` here, in a select list or a
      WHERE alike. A built-in's named arguments are served
      (`make_interval(days => ...)`); a user function's are not bound to
      its parameter names. The non-NULL walk (`nonnullable.rs`) does not
      inline such a call either, and should once it is served: PostgreSQL
      makes `unamed(x => s.a) > 5` an inner join.
      Verify: tests/backlog/test_rp_nonnullable.py::test_a_user_function_called_with_named_arguments
      Backlog-ID: RP-1974

- [ ] **A SQL function recursing more than 200 deep is 54001.** `create
      function urec(int) returns int language sql as 'select case when $1
      > 0 then urec($1 - 1) else 0 end'`: `select urec(2000)` is 0 in
      PostgreSQL 15.20, whose `max_stack_depth` of 2MB refuses
      `urec(10000)` but not `urec(2000)`; here `with_call_depth` refuses
      past 200 nested user-function calls on every build, with the CONTEXT
      `SQL function "urec" during inlining` where PostgreSQL's frames are `SQL function "urec"
      statement 1`. PostgreSQL's limit is the bytes of stack its frames
      take (`check_stack_depth`), which no fixed count models.
      Verify: tests/backlog/test_rp_nonnullable.py::test_a_sql_function_recursing_two_thousand_deep
      Backlog-ID: RP-1975

## Found while working RP-1163 (2026-12-04)

- [ ] **A Sort prints a key an inner join's ON equates with an earlier
      one.** `explain (costs off) select e.b, k.b from e join k on e.a =
      k.a order by e.a, k.a` (both analysed, 1000 rows) prints `Sort Key:
      e.a, k.a` here; a private PostgreSQL 15.20 cluster prints `Sort
      Key: e.a`: the ON equality merges `e.a` and `k.a` into one
      equivalence class, so `k.a` is a redundant pathkey
      (`pathkey_is_redundant`). A repeated column or an equal expression
      prints once since RP-1163 (`drop_redundant_order_keys`, the two
      `explain_*sort_keys`), which compare keys alone and know no join
      clause. The rows come back in the same order.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a sort key the on equates with an earlier one prints once]
      Backlog-ID: RP-1985

- [ ] **A Sort Key under an explicit COLLATE prints its synthetic
      field.** `explain (costs off) select a, b from e order by b collate
      "C", b` prints `Sort Key: __order0, b` here; a private PostgreSQL
      15.20 cluster prints `Sort Key: b COLLATE "C", b`
      (`show_sortorder_options` names a collation that is not the key's
      type default). `explain_sort_keys` gives up on the `CollateClause`
      and the plan's own text, the computed key's `__order0`, prints.
      The second `b` is no redundant pathkey there: its collation makes
      it another equivalence class. RP-1820 is a column's declared
      collation.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a sort key under an explicit collate prints the collation]
      Backlog-ID: RP-1986

## Found while working RP-1162 (2026-12-04)

Measured on PostgreSQL 15.20.

- [ ] **A GROUP BY ordered by a prefix of its keys returns the rest in
      hash order.** `select e.b, e.a % 3, count(*) from e group by e.b,
      e.a % 3 order by 2` (`e` analysed, 1000 rows into an estimated 1000
      groups): PostgreSQL 15.20 runs a GroupAggregate over a Sort by
      `((a % 3)), b`, so each `a % 3` comes back ordered by `b`; here the
      rows of each come back in the HashAggregate's order. EXPLAIN draws
      the GroupAggregate since RP-1162, but the executor's choice
      (`hash_agg_order_over`, which weighs the sorted plan for bare-column
      keys only) does not follow it for an expression key.
      Verify: tests/backlog/test_rp_found_rp1162.py::test_an_order_by_prefix_of_the_group_keys_orders_the_rest
      Backlog-ID: RP-1987

- [ ] **A LIMIT over a GROUP BY's ORDER BY is unpriced.** `explain
      select e.b, count(*) from e group by e.b order by 1 limit 3` is
      `Limit (cost=20.23..20.24 rows=3 width=11)` over a `Sort
      (cost=20.23..20.25 rows=10 width=11)` (a top-N heap sort) over the
      `HashAggregate (cost=20.00..20.10 rows=10 width=11)` on PostgreSQL
      15.20; here every node prints zeros. The ordered grouping is priced
      without a LIMIT since RP-1162 (the `ordered_agg` branch of the
      HashAggregate pricing in `lib.rs`); under one PostgreSQL also weighs
      the sorted path by its first rows (`limited_grouping_sorted`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a sort above a hash aggregate is priced]
      Backlog-ID: RP-1988

## Found while working RP-1165 (2026-12-04)

Measured on PostgreSQL 15.20 (port 5415), with the objects of
`tests/backlog/test_rp_explain_costs.py`'s `_ANALYSED`.

- [ ] **EXPLAIN of a GROUP BY ordered by an aggregate draws a Subquery
      Scan, unpriced.** `explain select e.b, count(*) from e group by e.b
      order by count(*)` prints a `Sort` over `Subquery Scan on __agg`
      over the `HashAggregate`, every node zeros; PostgreSQL prints `Sort
      (cost=20.27..20.29 rows=10 width=11)`, `Sort Key: (count(*))`,
      straight over `HashAggregate (cost=20.00..20.10 rows=10 width=11)`.
      The executor runs such an ORDER BY over the aggregate as a FROM
      subquery, which PostgreSQL's plan has no node for; the pricing of
      the ordered grouping (the RP-322 block's `ordered_agg` branch in
      `lib.rs`) reads only a Sort straight over the HashAggregate. Under
      a WHERE constant fixing the key (`where e.b = 'v1'`) PostgreSQL
      draws the Sort over a `GroupAggregate (cost=0.00..18.10 ...)`.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a group by ordered by its aggregate is a sort over the aggregate]
      Backlog-ID: RP-1992

- [ ] **A GROUP BY ordered by a key an index leads with is not drawn as a
      GroupAggregate over the index.** `explain select k.a, count(*) from
      k where k.a < 900 group by k.a order by k.a` (`k.a` the primary
      key) prints an unpriced `Sort` over a `HashAggregate` over a
      filtered `Seq Scan`; PostgreSQL prints `GroupAggregate
      (cost=0.28..57.49 rows=899 width=12)` straight over `Index Only Scan
      using k_pkey on k (cost=0.28..44.01 rows=899 width=4)`, `Index
      Cond: (a < 900)`. The `ordered_agg` branch declines an index leading
      with the ORDER BY's first key (no Sort, or an Incremental Sort, is
      then the sorted path), and an index whose leading keys a WHERE
      constant fixes (in the order of the next key).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a group by ordered by a key an index leads with reads the index]
      Backlog-ID: RP-1993

- [ ] **EXPLAIN ANALYZE of a GROUP BY over one table counts nothing below
      the aggregate.** `explain (analyze, costs off, timing off, summary
      off) select e.b, count(*) from e group by e.b` prints the
      HashAggregate's `(actual rows=10 loops=1)` over a bare `Seq Scan on
      e`; PostgreSQL also prints `Batches: 1  Memory Usage: 24kB` on the
      HashAggregate and `(actual rows=1000 loops=1)` on the scan. A
      GroupAggregate's Sort (`Sort Method`, actual rows) and a Sort above
      the aggregate's children are bare the same way, and so is a grouped
      aggregate over a join: only an ungrouped Aggregate over a two-table
      join is counted (RP-1675, `analyze_aggregate_join`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a group by counts the rows below the aggregate]
      Backlog-ID: RP-1994

## Found while working RP-1338 (2026-12-04)

Measured on PostgreSQL 15.20.

- [ ] **A GROUP BY over a join ordered by its keys is hashed then
      sorted.** `explain (costs off) select e.a, count(*) from e join k
      on e.a = k.a group by e.a order by e.a` (`e`, `k` analysed) prints a
      `Sort` over a `HashAggregate` over the Hash Join; PostgreSQL 15.20
      prints a `GroupAggregate` over a `Sort` (`Sort Key: e.a`) of the
      join, and the same over a FULL join and for a FULL USING join's
      merged key (`Group Key: (COALESCE(e.a, k.a))`, the Sort's output
      parenthesised). The single-table case weighs the sorted path since
      RP-1162 (`grouping_choice`); a joined source's grouping
      (`explain::plan_tree`'s `Statement::Aggregate` over `JoinRows`) is
      always hashed, unpriced.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a grouping over a join ordered by its key is sorted below the aggregate]
      Backlog-ID: RP-1996

## Found while working RP-1466 (2026-12-04)

Measured on a private PostgreSQL 15.20 cluster over the gap tests'
analysed `e` and `k` (`k.a` the primary key).

- [ ] **EXPLAIN ANALYZE of a two-table join under a LIMIT prints the
      hash join the executor runs, and counts nothing below the Limit.**
      `explain (analyze, costs off, timing off, summary off) select * from
      e left join k on k.a = e.a where e.a < 5 limit 1` prints `Limit
      (actual rows=1 loops=1)` over a bare `Hash Left Join`; 15.20 prints
      the `Nested Loop Left Join` plain EXPLAIN draws here too, each node
      counted (`Seq Scan on e (actual rows=1 loops=1)`, as the Limit stops
      it at the first row). Over `where k.a is null` the join is also
      drawn LEFT with `Filter: (k.a IS NULL)` where 15.20 prints `Hash Anti
      Join (actual rows=0 loops=1)`. `limit_lifted` (lib.rs), which draws
      the join's fractional path under a Limit, is skipped under ANALYZE
      but for a class-constant join with no ORDER BY, whose loop stops
      where the Limit stops it since RP-1571 (`run_class_loop`'s `stop`);
      the same counts are wanted here.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a left join under a limit], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of an anti join under a limit]
      Backlog-ID: RP-2000

## Found while working RP-1571 (2026-12-05)

Measured on a private PostgreSQL 15.20 cluster over the gap tests'
analysed `e` and `k` (`k.a` the primary key).

- [ ] **EXPLAIN ANALYZE of a class-constant join with an ORDER BY under a
      LIMIT prints the hash join the executor runs, and counts nothing
      below the Sort.** `explain (analyze, costs off, timing off, summary
      off) select e.b, k.b from e join k on e.a = k.a where e.a = 3 order
      by k.b limit 1` prints `Limit (actual rows=1 loops=1)` over a bare
      `Sort` and `Hash Join`; 15.20 prints the `Nested Loop` plain EXPLAIN
      already draws, `Sort (actual rows=1 loops=1)` with `Sort Method:
      quicksort  Memory: 25kB`, and each scan counted to its end (`Rows
      Removed by Filter: 999`: the Sort reads the whole join). The Limit's
      lift (`limit_lifted`, lib.rs) runs under ANALYZE only with no ORDER
      BY since RP-1571, and `count_class_loop` (join_analyze.rs) counts a
      Limit straight over the loop or a Sort with none above it.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a class constant join ordered under a limit]
      Backlog-ID: RP-2018

- [ ] **A class-constant chain of three tables under a LIMIT is drawn as
      Hash Joins.** `explain (costs off) select e.b, k.b, k2.b from e join
      k on e.a = k.a join k k2 on k2.a = k.a where e.a = 3 limit 1` prints
      `Limit` over two `Hash Join`s on `(e.a = k.a)` and `(k.a = k2.a)`
      over Seq Scans; 15.20 prints the two Nested Loops it draws without
      the LIMIT (RP-1065), `Seq Scan on e` and `Index Scan using k_pkey`
      on `k` and `k2`, each `Index Cond: (a = 3)`, and under ANALYZE each
      node counted where the Limit stopped it (`Rows Removed by Filter:
      2`). `chain_class_constant` (scan_estimate.rs) declines a select
      with a LIMIT, and the Limit's lift (`limit_lifted`) takes only a
      two-table join, which it puts back over the join's estimate: the
      chain has none (RP-1059 (5)).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a class constant chain under a limit], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a class constant chain under a limit]
      Backlog-ID: RP-2019

## Found while working RP-1714 (2026-12-05)

Measured on a private PostgreSQL 15.20 cluster.

- [ ] **A Merge Right Join under an ORDER BY is unpriced.** Over `sm`
      (20 rows) and `kx` (1000 rows, `kx_a` on `a`), analysed, `explain
      select sm.b, kx.b from sm left join kx on kx.a = sm.a and kx.a = 3
      where sm.a < 2 order by sm.a` prints an unpriced `Sort` over a
      `Hash Left Join`; 15.20 prints `Sort  (cost=6.37..6.37 rows=1
      width=9)` over the `Merge Right Join  (cost=1.54..6.36 rows=1
      width=9)` it draws without the ORDER BY (RP-1714). A merge right
      join's rows are in no order (`build_join_pathkeys`), so the Sort
      goes over it; `hash_join_of_with` weighs the merge against the hash
      paths only with no ORDER BY, since elsewhere a keyed merge's
      pathkeys keep it beside a cheaper path (`compare_pathkeys`), which
      `unique_key_other_paths`' kept paths do not record.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a merge right join under an order by is sorted]
      Backlog-ID: RP-2044

- [ ] **A LEFT join whose WHERE fixes its outer key to a constant other
      than its ON's is not a one-time false inner.** `explain select sm.b,
      kx.b from sm left join kx on kx.a = sm.a and kx.a = 3 where sm.a =
      1` prints an unpriced `Hash Left Join`; 15.20 prints `Nested Loop
      Left Join  (cost=4.35..10.74 rows=1 width=5)` with `Join Filter:
      (kx.a = sm.a)`, its inner a `Result` with `One-Time Filter: false`
      over the `Bitmap Heap Scan on kx` (`Recheck Cond: (a = 3)`, `rows=1`).
      `reconsider_outer_join_clauses` gives the nullable side `kx.a = 1`
      beside its ON's `kx.a = 3`: two constants in one class, whose
      `generate_base_implied_equalities_const` is a constant-false qual.
      `carry_outer_constants` (scan_estimate.rs) carries the WHERE's
      constant without weighing the ON's.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's where constant against its on's is a false inner]
      Backlog-ID: RP-2045

- [ ] **A LEFT join's nested pair's hash join startup rounds a cent
      low.** `explain select e.b from e left join (k join k k2 on k.a =
      3) on e.a = k.a` (`e`, `k` 1000 rows analysed) prints `Hash Right
      Join  (cost=27.77..74.54 rows=1000 width=3)`; 15.20 prints
      `cost=27.78..74.54`, the rest alike. The startup is the hashed `e`'s
      15.00, its 1000 rows at `cpu_operator_cost + cpu_tuple_cost`, and
      the outer Nested Loop's 0.275 (`initial_cost_hashjoin` adds them in
      that order from the outer's startup); the sum is 27.775, so the
      order of the additions decides the printed cent. Not yet traced to
      the nested pair's estimate (`nested_pair_plan`).
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[a left join's nested pair hashes its preserved side]
      Backlog-ID: RP-2046

## Found while working RP-1745 (2026-12-05)

Measured on a private PostgreSQL 15.20 cluster (`initdb --no-locale -E
UTF8`), with the objects of `tests/backlog/test_rp_explain_costs.py`'s
`_REMOVABLE`. The rows of every statement here already match; only the
plan differs.

- [ ] **An aggregate with a computed target entry is unpriced.** `explain
      select count(*), 1 from e` prints `Aggregate (cost=0.00..0.00 rows=0
      width=0)` over a zero `Seq Scan on e`; PostgreSQL prints `Aggregate
      (cost=17.50..17.51 rows=1 width=12)` over `Seq Scan on e
      (cost=0.00..15.00 rows=1000 width=0)`. The same for `count(*) + 1`
      (`width=8`) and `select 1 from e group by a` (`HashAggregate
      (cost=17.50..27.50 rows=1000 width=8)`). Every aggregate pricing
      site declines an `Aggregate` whose `exprs` is not empty
      (`agg.exprs.is_empty()`, `grouped_select_is_plain`); a target entry
      costs its `cost_qual_eval` per output row and adds its type's width
      (a constant costs nothing). Found while working RP-1745, which put
      a constant beside an aggregate in `exprs`.
      Verify: tests/backlog/test_rp_found_rp1745.py::test_a_computed_target_entry_is_priced
      Backlog-ID: RP-2065

- [ ] **A grouping ordered by its key is a Sort over a HashAggregate when
      the select list computes, and a GroupAggregate when it aggregates
      nothing.** `explain (costs off) select a, count(*) + 1 from e group
      by a order by a` prints `Sort` over `HashAggregate`; PostgreSQL
      prints `GroupAggregate`, `Group Key: a`, over a `Sort` by `a`, as it
      does (and this server does) for `select a, count(*)`. `select a, 7
      from e group by a order by a` prints the same Sort over a
      HashAggregate, and `select a from e group by a order by a` a
      `GroupAggregate`; PostgreSQL prints a `Group` node for both, as a
      grouping with no aggregate is (`create_group_path`). Found while
      working RP-1745.
      Verify: tests/backlog/test_rp_found_rp1745.py::test_an_ordered_grouping_node
      Backlog-ID: RP-2066

- [ ] **An ORDER BY of an aggregate's constant output is a Sort over a
      `Subquery Scan on __agg`.** `explain (costs off) select count(*), 1
      c from e order by c` prints `Sort`, `Sort Key: (1)`, over `Subquery
      Scan on __agg` over the `Aggregate`; PostgreSQL prints the
      `Aggregate` alone: a constant is no pathkey
      (`make_pathkeys_for_sortclauses` drops it), and `__agg` is this
      server's rewrite. Found while working RP-1745.
      Verify: tests/backlog/test_rp_found_rp1745.py::test_an_order_by_of_a_constant_beside_an_aggregate
      Backlog-ID: RP-2067

- [ ] **A DISTINCT over a grouping draws a `Subquery Scan on __don`, or no
      node of its own.** `explain (costs off) select distinct 1 from e
      group by a` prints `Unique` over `Subquery Scan on __don` over the
      `HashAggregate`; PostgreSQL prints the `Unique` straight over the
      `HashAggregate`. `select distinct count(*) from e group by a` prints
      the `HashAggregate` on `a` alone; PostgreSQL prints a second
      `HashAggregate`, `Group Key: count(*)`, over it. Found while working
      RP-1745.
      Verify: tests/backlog/test_rp_found_rp1745.py::test_a_distinct_over_a_grouping
      Backlog-ID: RP-2068

- [ ] **EXPLAIN of a ROLLUP draws a HashAggregate.** `explain (costs off)
      select count(*) from e group by rollup(a)` prints `HashAggregate`,
      `Group Key: a`; PostgreSQL prints `MixedAggregate` with `Hash Key: a`
      and `Group Key: ()` (the empty set is the sorted phase,
      `consider_groupingsets_paths`). Found while working RP-1745.
      Verify: tests/backlog/test_rp_found_rp1745.py::test_a_rollup_is_a_mixed_aggregate
      Backlog-ID: RP-2069

## Found while working RP-1750 (2026-12-06)

Measured on a private PostgreSQL 15.20 cluster (`initdb --no-locale -E
UTF8`), with the objects of `tests/backlog/test_rp_explain_costs.py`'s
`_REMOVABLE`. The rows of every statement here already match; only the plan
differs.

- [ ] **A pulled-up subquery or view leaves its keys and outputs
      unqualified.** `explain select a from kv order by b` (`kv` the view
      `select * from k`) prints `Sort Key: b`, and `explain verbose select
      a from kv` prints `Output: a`; PostgreSQL prints `Sort Key: k.b` and
      `Output: k.a`: `pull_up_subqueries` leaves the subquery's entry in
      the range table, so it holds more than one and `show_sort_group_keys`
      and `show_plan_tlist` prefix (`useprefix`). The same for a FROM
      subquery (`select a from (select * from k) s order by b`, RP-422's
      pull-up), a GROUP BY's `Group Key`, a DISTINCT's, and a VERBOSE
      aggregate's `Output`. The `joins_removed` mode that prefixes for a
      removed join (RP-1060) and a pulled-up constant subquery (RP-1107)
      is the mechanism, but `explain_verbose_agg` has no prefixed form and
      the server qualifies only an `Aggregate`'s group keys under it, so
      planning a pull-up under it drops a VERBOSE aggregate's `Output`
      lines and leaves a DISTINCT's key bare. Found while working RP-1750.
      Verify: tests/backlog/test_rp_found_rp1750.py::test_a_pulled_up_subquerys_keys_are_qualified
      Backlog-ID: RP-2095

- [ ] **A subquery or view under a WHERE sublink is not pulled up.**
      `explain select a from kv where a in (select a from k)` prints
      `Subquery Scan on kv (cost=0.00..0.00 rows=0 width=0)` over a zero
      `Seq Scan on k`; PostgreSQL pulls the view up and the sublink into a
      semi join it reduces to `Hash Join (cost=27.50..45.14 rows=1000
      width=4)` on `(k.a = k_1.a)`. The same for a FROM subquery (`select
      a from (select * from k) s where a in (select a from k)`) and a
      scalar subquery (`where a = (select 3)`, PostgreSQL's `Index Only
      Scan using k_pkey` with `Index Cond: (a = $0)` and its InitPlan):
      `pull_up_simple_subquery` refuses any parent reference inside a
      SubLink. Found while working RP-1750.
      Verify: tests/backlog/test_rp_found_rp1750.py::test_a_subquery_under_a_where_sublink_is_pulled_up
      Backlog-ID: RP-2096

## Found while working RP-1771 (2026-12-06)

- [ ] **EXPLAIN ANALYZE of a correlated NOT EXISTS answers 0A000, or
      draws no anti join beside a WHERE.** With `e`, `k` analysed (1000
      rows, `k.a` the primary key), `explain (analyze, timing off, summary
      off, costs off) select e.b from e where not exists (select 1 from k
      where k.a = e.a and k.b = 'zz')` answers 0A000 `SubLink is not
      supported yet`, though the same statement without ANALYZE draws
      the `Hash Anti Join` PostgreSQL does; a private 15.20 cluster
      prints it with its counts (`Seq Scan on e (actual rows=1000
      loops=1)`, `Hash (actual rows=0 loops=1)`, `Memory Usage: 8kB`,
      `k`'s `Rows Removed by Filter: 1000`). `... where e.b = 'zz' and
      not exists (select 1 from k where k.a = e.a)` prints a bare `Seq
      Scan on e` with `Filter: (...)`; 15.20 prints `Nested Loop Anti
      Join (actual rows=0 loops=1)` over the filtered `Seq Scan on e`
      and `Index Only Scan using k_pkey on k (never executed)` with
      `Heap Fetches: 0`. Found while working RP-1771.
      Verify: tests/backlog/test_rp_explain_costs.py::test_analyze_of_a_correlated_not_exists_hashes_its_subquery, tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a not exists beside a where draws an anti join]
      Backlog-ID: RP-2107

- [ ] **EXPLAIN ANALYZE of a join whose class holds two unequal
      constants runs a Hash Join, not EXPLAIN's one-time false Result.**
      `explain (analyze, timing off, summary off, costs off) select e.b,
      k.b from e join k on e.b = k.b where e.b = 'v5' and k.b = 'zz'`
      (`e`, `k` analysed) prints a `Hash Join (actual rows=0 loops=1)`
      of two filtered Seq Scans; the same statement without ANALYZE
      prints PostgreSQL's `Result` with `One-Time Filter: false`, which a
      private 15.20 cluster prints under ANALYZE too, `(actual rows=0
      loops=1)`. Found while working RP-1771.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a class with two constants is a one-time false result]
      Backlog-ID: RP-2108

- [ ] **EXPLAIN ANALYZE prints no counts below a hash right join with a
      WHERE, a hash left join with a WHERE and an ON constant, a nested
      loop whose inner index scan has a Filter, or a scan whose Filter is
      an expression.** With `e`, `k` analysed (1000 rows, `k.a` the
      primary key), each of these prints actuals on the join's own line
      only, where a private PostgreSQL 15.20 cluster counts every node:
      `select e.b, k.b from e right join k on e.a = k.a where k.b = 'v1'`
      (`Hash Right Join`, `Seq Scan on e (actual rows=1000 loops=1)`,
      `Hash (actual rows=100 loops=1)`, 12kB, `Rows Removed by Filter:
      900`); with `e`'s `v1` and `v2` rows deleted after its ANALYZE,
      `select e.b, k.b from e left join k on e.a = k.a and k.b = 'v3'
      where e.b in ('v1', 'v2', 'v4')` (`Hash Left Join`, `e`'s `Rows
      Removed by Filter: 700`); `... from e join k on e.a = k.a
      where e.a < 3 and k.b <> 'zz'` (`Index Scan using k_pkey on k
      (actual rows=1 loops=2)` with its `Filter`); and `... where e.a + 0
      > 500 and k.b = 'v1'` (`Filter: ((a + 0) > 500)`, `Rows Removed by
      Filter: 500`). `count_hash_join` finds no rows for the scans
      (`scan_rows`, `hash_join_reads`), and `analyze_param_nest_loop`
      counts an inner scan whose Index Cond is its only qual. `... where
      k.b = 'zz'` under the RIGHT join is 15.20's `Hash Right Join` with
      `Seq Scan on e (never executed)` and the empty Hash's `Memory
      Usage: 8kB` (a join filling its inner side builds the hash first,
      then stops on the empty table), which `count_hash_join` models
      since RP-1771 but cannot reach here. Found while working RP-1771.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a hash right join with a where counts its scans], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a hash left join with a where and an on constant counts its scans], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a nested loop into a filtered index scan counts it], tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a hash join over an expression filter counts its scans]
      Backlog-ID: RP-2109


## Found while working RP-1778 (2026-12-06)

- [ ] **A Seq Scan whose Filter calls a volatile function is unpriced,
      and its Filter prints the volatile qual last.** `explain select *
      from e where random() < 2` (`e` analysed, 1,000 rows) prints `Seq
      Scan on e  (cost=0.00..0.00 rows=0 width=0)`; a private PostgreSQL
      15.20 cluster prints `(cost=0.00..20.00 rows=333 width=7)`: the
      call's comparison is `DEFAULT_INEQ_SEL` (`scalarineqsel` over no
      Var), its cost the call's and the operator's `procost`. Beside an
      equality (`where a % 3 = 0 and random() < 2`) 15.20 prints
      `((random() < '2'::double precision) AND ((a % 3) = 0))`: the
      equality joins an EquivalenceClass with its constant and is
      regenerated after the other quals (`generate_base_implied_equalities`),
      the order this server already prints beside a stable call (`abs(a) <
      2`), but a volatile qual is written after the document filter.
      Found while working RP-1778.
      Verify: tests/backlog/test_rp_found_rp1778.py::test_a_volatile_filter_is_priced
      Backlog-ID: RP-2113

## Found while working RP-390 (2026-12-06)

- [ ] **An ON's OR with an equality arm over both tables is unpriced,
      and beside an expression key it is no hash join.** With `e`, `k`
      analysed (1000 rows, `k.a` the primary key), a private PostgreSQL
      15.20 cluster prints `select e.b from e join k on e.a = k.a and
      (k.b > e.b or k.b = e.b)` as `Hash Join (cost=27.50..45.12 rows=400
      width=3)` with that OR its Join Filter; here every node is
      `cost=0.00..0.00`, and EXPLAIN ANALYZE counts none below the join
      (`count_hash_join` takes its keys and the hashed side's reads from
      the pricing path, `hash_join_reads`). On `e.a = k.a - 1` 15.20 is
      `Hash Join (cost=27.50..62.50 rows=400 width=3)` on `((k.a - 1) =
      e.a)`; this server draws a Nested Loop whose Join Filter holds the
      equality too, `((e.a = (k.a - 1)) AND ((k.b > e.b) OR (k.b =
      e.b)))`. An OR arm joining the two tables is priced only as an
      inequality or a `<>` (`OrArm::Join`, RP-1374); an equality arm is
      `eqjoinsel`, which `clause_selectivity` runs on it inside the OR.
      Verify: tests/backlog/test_rp_explain_costs.py::test_plan[an or with an equality arm over a hash join is priced], tests/backlog/test_rp_explain_costs.py::test_plan[an or with an equality arm beside an expression key is a hash join]
      Backlog-ID: RP-2114

- [ ] **OPEN — `test_pg_temp_types_live_in_the_temp_namespace_and_go_with_the_session` fails intermittently: a connection opened right after a session closes can still see its temp types.** CI on PR #3750 (job `pg-oracle (server)`, 2026-12-14 about 12:26 UTC; the rerun passed, job 151696075899 of run 49282989985) failed `tests/test_rust_pgserver_slice.py` at the last assertion (about line 17561): a fresh connection opened straight after the creating session's `with` block counted 3 `pg_type` rows for `c971`, `e971` and `_e971`, expected 0. Suspected cause, not yet proven: `drop_own_temp_types` (RP-971) runs as session-end cleanup after the client has gone, so the next connection can read before it commits. PostgreSQL clears the temp namespace in `RemoveTempRelations` from an `on_shmem_exit` callback in the exiting backend, also after the client disconnects, so PostgreSQL 15 can show the same window; the first step is to measure how wide it is on a private 15.19 cluster (connect, create the types, close, reconnect at once, in a loop) and decide whether the test (poll or wait for the backend to exit) or the server (finish the cleanup before the socket closes) is the one to move. Reproduce with the test in a loop under load. No gap test: the failure is a race, not a deterministic wrong answer, so no test fails on every run.
  **Second sighting (2026-12-17):** main run 50041784412, job 154265743839 (`pg-oracle (server)`,
  `ae35e9f6`, a merge of two MongoDB-only PRs): the same assertion, `(3,) == (0,)`.
  Read from the code: the cleanup is `PgHandler::drop`, which runs when the
  connection task ends, after the client has closed, and it drops tables,
  then functions, then types, so the types are the LAST step and the widest
  window. psycopg's `close` sends Terminate and does not wait, so the next
  connection can read first; `test_pg_temp_function_is_session_private_and_dropped_at_disconnect`
  has the same shape and a shorter window. The remedy the entry proposes
  stands: measure PostgreSQL 15.19's window first, then move the test (poll)
  or the server (finish the drop before the socket closes).
  Verify: none -- an intermittent race; the existing regression test tests/test_rust_pgserver_slice.py::test_pg_temp_types_live_in_the_temp_namespace_and_go_with_the_session is the evidence and fails only occasionally
  Backlog-ID: RP-2117
