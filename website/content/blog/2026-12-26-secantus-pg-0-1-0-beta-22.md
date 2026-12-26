Title: secantus-pg 0.1.0-beta.22
Date: 2026-12-26 12:00:00
Slug: secantus-pg-0-1-0-beta-22
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-pg 0.1.0-beta.22: the first Windows binary, EXPLAIN with PostgreSQL's costs, and stores in the layout mongod writes.

The PostgreSQL server has a new release, on crates.io and the GitHub
releases page:

```bash
cargo install secantus-pg --version 0.1.0-beta.22
```

## Windows

- **A Windows x86_64 binary.** The release carries
  `secantusd-pg-0.1.0-beta.22-x86_64-pc-windows-msvc` as a `.zip` and a
  `.tar.gz`, each with its `.sha256`, beside the Linux x86_64 and macOS
  arm64 archives. It needs no Visual C++ redistributable.
- **Built as the other two are**: link-time optimisation and a profile
  collected from the binary on the build machine.
- **In the PyPI wheel from the next MongoDB server release.** The
  `win_amd64` wheel on PyPI today was built before this release and carries
  no PostgreSQL server.

## The planner

`EXPLAIN` now prints costs, row counts and widths, checked against
PostgreSQL 15's for the shapes below:

- **Scans** over one table: sequential, index, index-only and bitmap scans,
  with their filters, over integer, text, numeric, timestamp and float
  columns, columns under an ICU collation, and expression and partial
  indexes.
- **Joins**: nested loops, hash joins and merge joins of two and three
  tables, in the order PostgreSQL's join search picks; `LEFT`, `FULL`, semi
  and anti joins; joins that a `WHERE` constant fixes; and a `LEFT JOIN`
  nothing reads is removed.
- **Above the join**: sorts, limits, `GROUP BY`, `HAVING`, `DISTINCT`, CTE
  scans and InitPlans.
- **Row order follows the plan.** A hash join or a sort that outgrows
  `work_mem` returns its rows in the order PostgreSQL's does.

`ANALYZE` keeps the statistics PostgreSQL keeps, and a new store starts from
the ones `initdb` leaves.

## The store

- **`mongod`'s on-disk layout**, as the MongoDB server has used since
  0.5.3-beta.200. A store in an older layout is refused by name, with
  dump-and-restore advice.
- **A row keeps its `xmin`, `cmin`, `xmax` and `ctid`**, and a
  subtransaction takes a transaction id of its own.
- **A table that needs one has a TOAST table.**

## Also in the server

- **`COPY ... FROM STDIN` through the extended protocol** is answered at
  its `Sync`.
- **Temporary views**, and `ALTER TABLE ... SET SCHEMA`.
- **Named arguments** in a call of a user's function.
- **`client_min_messages`** decides which notices reach the client.
- **`pg_locks` lists predicate locks**, and `pg_stat_activity` shows each
  connection's client address and port.
- **`GRANT` on a type, a language or a database** is recorded.

The server remains a beta: single-node, measured against PostgreSQL 15, with
the open gaps listed in the backlog.

[PostgreSQL server](/rust-pg.html) ·
[secantus-pg on crates.io](https://crates.io/crates/secantus-pg/0.1.0-beta.22) ·
[secantusd-pg-v0.1.0-beta.22](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusd-pg-v0.1.0-beta.22)
