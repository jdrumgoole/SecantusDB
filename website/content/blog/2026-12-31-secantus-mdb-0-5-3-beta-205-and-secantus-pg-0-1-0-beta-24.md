Title: secantus-mdb 0.5.3-beta.205 and secantus-pg 0.1.0-beta.24
Date: 2026-12-31 12:00:00
Slug: secantus-mdb-0-5-3-beta-205-and-secantus-pg-0-1-0-beta-24
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.205 and secantus-pg 0.1.0-beta.24: findAndModify changes the document it returns, and PostgreSQL timestamps, sequences and string parameters behave as they should. PostgreSQL databases need a dump and restore.

Both servers have a new release today, and **we recommend it to everyone**. It
corrects wrong answers and wrong writes on both.

```bash
pip install --upgrade SecantusDB
```

## Before you upgrade

**A PostgreSQL database has to be dumped and restored.** The way timestamps are
stored in keys has changed (store format 17). Both new servers refuse a data
directory from an earlier release that holds SQL tables, by name, and leave it
untouched. While the old server is still running, dump every database and role:

```bash
pg_dumpall -h 127.0.0.1 -p 25434 -U postgres > backup.sql
```

Stop it, start the new server on an empty directory, and restore:

```bash
psql -h 127.0.0.1 -p 25434 -U postgres -d postgres -f backup.sql
```

Use your own port if it is not the default, 25434. One error is expected:
`role "postgres" already exists`. Use `pg_dumpall` from PostgreSQL 15 or later;
version 14 refuses a newer server. Keep the old directory until you have checked
the restored data.

**A MongoDB data directory is upgraded when the new server first opens it.**
After that, earlier releases refuse it, so take a copy first if you may want to
go back.

**Then check your MongoDB indexes.** In earlier releases, an update that
changed only a number's type (`1.0` to `1`) could drop the document from an
index on that field. The document itself was never lost. Upgrading stops this
but does not repair an index that already lost entries: run `validate` on a
collection, and drop and recreate any index it reports.

## The MongoDB server

- **`findAndModify` could change a different document from the one it
  returned.** It needed a collation that ignores case or accents, and string
  `_id`s that differ only that way, such as `"k"` and `"K"`.
- A `hint` is followed under any collation. `count` used to ignore a hint to a
  sparse or partial index and count documents the index does not hold.
- Geo indexes are keyed and read as in `mongod`, including the order of `$near`
  results.
- Change streams describe pipeline updates as `mongod` does. About one change
  in ten was reported as a replacement, or with different fields.
- Time series: many clients writing one collection no longer block each other
  for good when buckets fill up, and inserts that race a drop answer with
  `mongod`'s errors.
- `$unwind` of a long array takes time in step with its length, not its square.
- A large insert no longer hangs a server with a cache of 128 MB or less.

## The PostgreSQL server

- **Sequences hand out each value once**, however many sessions draw from
  them. This was the known problem in the last release.
- **Timestamps keep their microseconds everywhere.** A row keyed by one could
  not be found by its key, and values loaded with `COPY` or filled in by a
  column default were stored but never matched. `MERGE` could shift a
  `timestamptz` by the session's offset from UTC.
- **String parameters made of digits match text.** `where phone = %s` with
  `"5551234"` found no row.
- `sum()` of a `bigint` is a `numeric`, so `sum(b) / 2` keeps its fraction.
- A statement reads all its tables at one moment, and `ALTER TABLE` or
  `CREATE INDEX` in a `REPEATABLE READ` transaction handles rows that other
  sessions committed meanwhile.
- `SET column = DEFAULT` works for every column type. For a `bytea` it stored
  the wrong bytes.
- `'1 2:00:00'` is an interval of one day and two hours.

The dump and restore corrects timestamps that `COPY` or a default stored. It
cannot recover a value that `MERGE` shifted, or a `bytea` that `SET column =
DEFAULT` overwrote. If you used either, check those columns.

Both servers remain betas: single-node, measured against `mongod` 8.2 and
PostgreSQL 15, with the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PostgreSQL server](/rust-pg.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b205/) ·
[secantus-mdb on crates.io](https://crates.io/crates/secantus-mdb/0.5.3-beta.205) ·
[secantus-pg on crates.io](https://crates.io/crates/secantus-pg/0.1.0-beta.24) ·
[secantusdb-v0.5.3-beta.205](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.205) ·
[secantusd-pg-v0.1.0-beta.24](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusd-pg-v0.1.0-beta.24)
