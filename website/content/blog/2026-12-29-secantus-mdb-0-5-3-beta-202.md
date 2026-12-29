Title: secantus-mdb 0.5.3-beta.202
Date: 2026-12-29 18:00:00
Slug: secantus-mdb-0-5-3-beta-202
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.202: transactions no longer stall behind waiting writers, single-document writes let others in, and hard resets measured on a real machine.

The MongoDB server has a new release, on PyPI, crates.io and the GitHub
releases page. It is a recommended upgrade for any application that uses
transactions:

```bash
pip install --upgrade SecantusDB
```

## A transaction no longer stalls behind the writers waiting for it

A write that needs a document an open transaction has changed waits for that
transaction to end. In earlier releases it kept its place among the
operations allowed to run at once while it waited. With enough writers
waiting, no place was left for the transaction itself: its next statement or
its commit stood still until its 60-second lifetime ran out, and could then
fail. Machines with few cores reached this soonest.

A waiting write now gives its place up, as in `mongod`, and the transaction
goes straight through. Three related behaviours follow `mongod` too:

- A transaction's lifetime runs from its start. Every statement used to
  begin it again, so a busy transaction never expired.
- `killOp` ends a write that is waiting on a conflict.
- `writeConflicts` is reported in slow query lines, profiler entries,
  `currentOp` and `serverStatus`.

## One slow write no longer holds up the collection

An `updateOne`, `deleteOne` or `findAndModify` that took a long time to find
its document used to keep every other write to that collection waiting. It now
lets them in while it is still looking, and acts on what they changed: it
takes a document another client has just made a match, and passes over one
that has stopped matching.

## Hard resets, measured

`--sync-on-commit` promises that a write the server has acknowledged survives
a sudden loss of the machine. We tested that on a DigitalOcean server running
0.5.3-beta.201: 64 clients wrote to it while it was reset nine times, by an
immediate kernel restart or by a power cycle. **None of 1,146,956
acknowledged writes was lost.** Three more resets without the option each
lost some of the last writes, which shows that the test can see a loss.

A reset of a virtual machine leaves the host's storage running, so this does
not cover a disk that loses data it has said it wrote. The
[results and the method](https://github.com/jdrumgoole/SecantusDB/tree/main/bench/results/hard-reset/2026-12-29-0.5.3-beta.201)
are in the repository, with what the option costs in throughput.

## Also in the server

- **Sessions** belong to the user who opened them. With `--auth` on, two
  users who send the same session id have separate transactions and cursors,
  and ending another user's session needs `killAnySession`.
- **Cursors**: the server no longer stops at 10,000 open cursors; `mongod`
  has no such limit.
- **Background work** such as checkpoints and TTL expiry carries on after an
  internal error, and logs it, where it used to stop.
- **Restore and crash recovery** keep a SQL row's version fields as the
  PostgreSQL server wrote them.
- **Upserts** that are refused give `mongod`'s error, and an invalid `sort`
  in `update` or `findAndModify` is refused.

## In Python

Starting an in-process `MongoServer()` no longer stops the program's other
threads while the data directory opens. A program can also close a server and
open its data directory again straight away without being told that it is
still locked.

The server remains a beta: single-node, measured against `mongod` 8.2, with
the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b202/) ·
[secantus-mdb on crates.io](https://crates.io/crates/secantus-mdb/0.5.3-beta.202) ·
[secantusdb-v0.5.3-beta.202](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.202)
