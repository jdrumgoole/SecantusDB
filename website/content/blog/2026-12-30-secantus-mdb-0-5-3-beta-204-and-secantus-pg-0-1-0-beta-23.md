Title: secantus-mdb 0.5.3-beta.204 and secantus-pg 0.1.0-beta.23
Date: 2026-12-30 18:00:00
Slug: secantus-mdb-0-5-3-beta-204-and-secantus-pg-0-1-0-beta-23
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.204 and secantus-pg 0.1.0-beta.23: large sorts and compound indexes over arrays return every document whole. Recommended for everyone; upgrade both servers together.

Both servers have a new release today, and **we recommend it to everyone**. It
corrects wrong answers, and it ends a review of 71 security reports about the
MongoDB server, each checked against `mongod` 8.2.

```bash
pip install --upgrade SecantusDB
```

**Upgrade both servers together if they share a data directory.** The store
format is now 16. A directory in the previous format is upgraded the first time
either new server opens it, which reads the collections whose indexes change.
After that, earlier releases of both servers refuse it by name.

## Answers that were wrong

- **A sort over 100 MB** is written to disk and read back. When its documents
  came from a stage that builds new ones, such as `$group`, they returned
  without the fields that stage had made, and with no error. Smaller sorts were
  right, and stored data was never affected.
- **A compound index over fields of one array**, such as
  `{"items.sku": 1, "items.qty": 1}`, left out the later elements of long
  arrays (120 or more, 25 with three fields), so a query through it could miss
  documents. Its keys are now the ones `mongod` keeps, and an existing index is
  corrected by the upgrade.
- **Geometry:** points and shapes that touch or share an edge are decided by
  the same rules as in `mongod`, and polygons whose rings overlap are refused.
- **Time series:** reads bounded by a date before 1970 or after 2106 return
  the measurements they should.
- A `$match` on a `$getField` no longer runs ahead of the stage that makes the
  field.

## The MongoDB server under load

- `--maxConns` limits connections, with `mongod`'s default, and
  `serverStatus` reports how many are left.
- The server stops in under a second when clients are not reading their
  replies. It took 20 seconds, and did not close its store cleanly.
- Long filters, wide documents and large write batches cost in step with their
  length. 8,000 updates in one `bulk_write` took 23 seconds because of the
  bookkeeping around them.
- Aggregations keep to `mongod`'s memory budgets, and `--repair` needs far less
  memory.

## Security

- With `--auth` on, listing collections, sessions and cursors that belong to
  others needs the privileges `mongod` asks for.
- Only a driver's handshake is accepted in the oldest message format.
- `secantusd-mdb` creates its files for its own user alone. Files that already
  exist keep their permissions: to close an existing directory to other users,
  run `chmod -R go-rwx` on it.

## The PostgreSQL server

`EXPLAIN` gives PostgreSQL's plan for more queries: a `LIMIT` that holds a
subquery, `ORDER BY` a scalar subquery, and constant keys under `WITH TIES`. It
also has the storage fixes above, and a restore puts each row's header back as
it was.

**Known problem:** a sequence, and so a `serial` or identity column, can hand
out the same value more than once when several sessions draw from it at the same
time, or after the server is killed. Under a primary key the second insert is
refused as a duplicate, and can be retried. Where values must be unique and
several sessions write, keep a unique constraint on the column. A fix is being
worked on.

Both servers remain betas: single-node, measured against `mongod` 8.2 and
PostgreSQL 15, with the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PostgreSQL server](/rust-pg.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b204/) ·
[secantus-mdb on crates.io](https://crates.io/crates/secantus-mdb/0.5.3-beta.204) ·
[secantus-pg on crates.io](https://crates.io/crates/secantus-pg/0.1.0-beta.23) ·
[secantusdb-v0.5.3-beta.204](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.204) ·
[secantusd-pg-v0.1.0-beta.23](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusd-pg-v0.1.0-beta.23)
