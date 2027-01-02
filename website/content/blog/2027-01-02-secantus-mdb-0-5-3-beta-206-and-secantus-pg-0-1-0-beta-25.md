Title: secantus-mdb 0.5.3-beta.206 and secantus-pg 0.1.0-beta.25
Date: 2027-01-02 12:00:00
Slug: secantus-mdb-0-5-3-beta-206-and-secantus-pg-0-1-0-beta-25
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.206 and secantus-pg 0.1.0-beta.25: explaining a pipeline no longer writes, a store keeps what mongod changed in it, and PostgreSQL counts over grouped joins are right. No dump and restore is needed.

Both servers have a new release today, and **we recommend it to everyone**. It
fixes faults in both that could change or lose data, or give a wrong answer.

```bash
pip install --upgrade SecantusDB
```

**No dump and restore is needed** coming from the last release
(0.5.3-beta.205 or 0.1.0-beta.24): the data format is the same. From an older
release, follow the
[steps in the last post](/blog/secantus-mdb-0-5-3-beta-205-and-secantus-pg-0-1-0-beta-24.html)
first.

## The MongoDB server

- **Explaining a pipeline could write.** `explain` with `executionStats` or
  `allPlansExecution`, on a pipeline ending in `$out` or `$merge`, really did
  the write, and could replace a collection that was already there. This
  affects 0.5.3-beta.184 to 0.5.3-beta.205. An `explain` now writes nothing.
- **A store keeps what `mongod` changed in it.** If a `mongod` started without
  `--replSet` had opened a SecantusDB store and added to it, our server deleted
  the new collections when it next opened the store, and ignored new indexes
  and views. This affects releases since 0.5.3-beta.200.
- **Creating a collection beside busy writers** could leave the server
  answering nobody until it was restarted.
- **Majority reads show only what will survive.** A read with
  `readConcern: "majority"` could return a write that was not in the journal
  yet, and that a crash then lost.
- **Change streams no longer drop events.** Pieces of a split event could go
  missing, and a batch too large to send was skipped.
- A cursor opened in a session stays open while your program works through a
  batch, however long that takes. It was closed after ten idle minutes.
- A time-series insert that the driver retries after a server restart is no
  longer stored twice.
- `$group` on a field with a sparse index keeps its `null` group, and
  `$graphLookup` no longer stops after 100 levels.
- Reads no longer wait for another client's large transaction. They could wait
  for more than a minute.
- `$graphLookup`, and `$lookup` with a pipeline, use the joined collection's
  indexes.
- New: `rawData` on time-series collections, `collectionUUID`,
  `$listClusterCatalog`, and many more `serverStatus` sections for monitoring
  tools.
- `explain` of an `update`, `delete` or `findAndModify` refuses what the command
  itself would refuse.

## The PostgreSQL server

Many of these were found by running the test suites of Django, LangGraph,
LangChain, DBOS, Keyv and Feathers against it.

- **Counts over a grouped join were wrong.** `select count(*) from (select a.id
  from a left join b on ... group by a.id) s` counted the joined rows, not the
  groups. Django's `.count()` can send this.
- **An `OR` on an indexed text column could miss rows.** `p = 'foo' or p =
  'foobar'` returned the `foo` rows only.
- **An `INSERT` could report success and store nothing** when a trigger on the
  table caught an error in an `EXCEPTION` block.
- **A statement that waited for another session's row** now rechecks that row
  alone, as PostgreSQL does. It used to start again, and could change or delete
  rows that had only just been added.
- A `timestamp` compared with a `timestamptz` is read in the session's time
  zone, not in UTC.
- A database with a dot in its name opens again after the server was killed.
- `CREATE TABLE` takes the same time however many tables there are, also inside
  a transaction, which is how migration tools run.
- `DROP DATABASE ... WITH (FORCE)` works, and only the owner or a superuser can
  drop a database.
- Errors name the source file, line and routine PostgreSQL reports. Some
  libraries read them.

## A known problem

On the PostgreSQL server, an `UPDATE` or `DELETE` of a table that other tables
inherit from (`INHERITS`) can change the wrong rows or store wrong values when
the same statement also reads those tables, as in `update p set v = (select
count(*) from p q where q.v < p.v)`. Each inheriting table is changed in turn,
and a later one can see the changes made to an earlier one. Partitioned tables
gave the right answers in the same tests. Until this is fixed, put what the
statement reads into a temporary table first; a `WITH` item is not enough.

Both servers remain betas: single-node, measured against `mongod` 8.2 and
PostgreSQL 15, with the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PostgreSQL server](/rust-pg.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b206/) ·
[secantus-mdb on crates.io](https://crates.io/crates/secantus-mdb/0.5.3-beta.206) ·
[secantus-pg on crates.io](https://crates.io/crates/secantus-pg/0.1.0-beta.25) ·
[secantusdb-v0.5.3-beta.206](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.206) ·
[secantusd-pg-v0.1.0-beta.25](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusd-pg-v0.1.0-beta.25)
