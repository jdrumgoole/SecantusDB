Title: secantus-mdb 0.5.3-beta.201
Date: 2026-12-29 12:00:00
Slug: secantus-mdb-0-5-3-beta-201
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.201: mongod's input limits, indexes used by queries with a collation, and the PostgreSQL server in the Windows wheel.

The MongoDB server has a new release, on PyPI, crates.io and the GitHub
releases page. It is a recommended upgrade for any server that clients you do
not control can reach:

```bash
pip install --upgrade SecantusDB
```

## mongod's input limits

A request is now held to the limits `mongod` 8.2.11 sets, and refused with
the same codes and messages:

- **Nesting**: 200 levels in a request or an aggregation result, 180 in a
  stored document, whether it was inserted or an update made it.
- **Field paths**: 200 components in an expression or a stage, 180 in a
  filter, 255 in an update or an index key.
- **Pipelines**: 1,000 stages, and 20 levels of sub-pipeline.
- **Malformed BSON**: every document of a message is checked before the
  command runs, so a bad one is refused by name and nothing of its batch is
  stored.

Earlier releases did not apply these limits everywhere. An application that
stays inside what `mongod` accepts sees no difference.

The comparison with `mongod` behind this found other requests that were
accepted and should not have been. `create` now checks `idIndex`, and
`$setWindowFields` refuses an argument it does not know.

## Queries with a collation use an index

A `find`, `count`, `update` or `delete` that carries a collation now reads an
index built with the same collation. Before, any collation on the command
meant a scan of the whole collection. The answers were right, but slow on a
large one. A query that names the index with `hint` still scans.

## Windows

The `win_amd64` wheel now carries both servers: `secantusd-pg` 0.1.0-beta.22
is in it beside the MongoDB server, as in the Linux and macOS wheels.

## Also in the server

- **`--repair`** moves a duplicate that a salvage brought back into
  `local.lost_and_found.<collection UUID>`, as `mongod` does, instead of
  leaving it in the collection.
- **Periodic no-ops** keep the oplog and change streams up with the clock
  while the server is idle, as on `mongod`.
- **`currentOp`** shows a running update's or delete's plan, and counts a
  running `find`'s yields as it reads.
- **`$min` and `$max`** compare deeply nested values in one pass.
- **`explain`** matches `mongod` for more pipelines that join and group.
- **The admin console**'s buttons work as soon as a refreshed table shows
  them.

The server remains a beta: single-node, measured against `mongod` 8.2, with
the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b201/) ·
[secantus-mdb on crates.io](https://crates.io/crates/secantus-mdb/0.5.3-beta.201) ·
[secantusdb-v0.5.3-beta.201](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.201)
