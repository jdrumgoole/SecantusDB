Title: secantus-mdb 0.5.3-beta.200
Date: 2026-12-21 22:00:00
Slug: secantus-mdb-0-5-3-beta-200
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.200: mongod 8.2 opens a SecantusDB store and SecantusDB opens mongod's, the admin console ships as its own program, and pip install works on Windows.

The MongoDB server has a new release, on PyPI and the GitHub releases page:

```bash
pip install --upgrade SecantusDB
```

## One store, two servers

The data directory is now the one `mongod` 8.2 writes, and it moves in both
directions as a hand-off, one server at a time:

- **`mongod` opens a store SecantusDB wrote.** It starts on the directory as
  the replica set's one member, steps up, and `validate({full: true})`
  passes on every collection. That holds for a store the server was killed
  on, too.
- **SecantusDB opens a store `mongod` wrote**, stopped cleanly or killed,
  and serves its collections, indexes, oplog and replica set under the
  set's own name. What it cannot serve yet (a time-series collection, an
  unfinished index build, users and roles) is refused by name before
  anything is written.
- **Resume tokens are `mongod`'s own bytes**, so a change stream opened on
  one server resumes on the other.
- **Indexes are keyed as `mongod` keys them**: `2d`, `2dsphere`, wildcard
  and compound wildcard indexes, `v: 1` indexes, and hashed indexes, which
  are new in this release.

A store in an older SecantusDB layout is refused by name, with
dump-and-restore advice.

## The admin console

`secantus-mdb-admin` is a web console for a running server: databases,
collections and documents, indexes and `explain`, a query page with its
history, users and roles, current operations, a live dashboard, a change
stream viewer, maintenance and backup.

It is a program of its own. It connects over the MongoDB wire protocol, as a
driver does, and it is in the release archives beside `secantusd-mdb` and in
the PyPI wheels:

```bash
secantus-mdb-admin mongodb://127.0.0.1:27017
# admin console on http://127.0.0.1:53212/?t=TOKEN
```

The [admin console page](/docs/admin.html) has its options and security
notes.

## Windows

- **`pip install SecantusDB` works on Windows.** The `win_amd64` wheels
  carry the MongoDB server, with `MongoServer()` running in process. They
  carry no PostgreSQL server: no `secantusd-pg` release has a Windows build
  yet.
- **A Windows service.** `secantusd-mdb service install` registers one with
  the Service Control Manager, and `mongod`'s own `--install`,
  `--serviceName` and related flags are accepted.
- **The Windows binary is built with profile-guided optimisation**, as the
  Linux and macOS ones are.

## Also in the server

- **A Unix domain socket.** The server listens on
  `/tmp/mongodb-<port>.sock` beside its TCP address, as `mongod` does.
- **`mongod`'s WiredTiger compression options**
  (`--wiredTigerCollectionBlockCompressor` and its siblings), so a script
  written for `mongod` starts this server too.
- **Closer to `mongod`'s planner**: `$or` plans, partial-index implication,
  clustered collections, Boolean simplification of a filter, and more of
  the slot-based `explain` shapes.
- **`$scoreFusion`** runs as the stages `mongod` desugars it into.

The server remains a beta: single-node, measured against `mongod` 8.2, with
the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b200/) ·
[secantusdb-v0.5.3-beta.200](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.200)
