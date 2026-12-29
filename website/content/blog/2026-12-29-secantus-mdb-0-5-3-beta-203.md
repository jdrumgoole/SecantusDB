Title: secantus-mdb 0.5.3-beta.203
Date: 2026-12-29 21:00:00
Slug: secantus-mdb-0-5-3-beta-203
Author: Joe Drumgoole
Category: Releases
Tags: release

Summary: secantus-mdb 0.5.3-beta.203: a recommended upgrade for any server that other machines can reach.

This is a small release of the MongoDB server. **We recommend it for every
server that other machines can reach**, whether or not it runs with `--auth`:

```bash
pip install --upgrade SecantusDB
```

## Connections do not wait for each other's messages

A connection that was slow to finish sending a large message could keep other
connections waiting. Each connection's messages are now read on their own, as
in `mongod`, and a message with an impossible length ends only the connection
that sent it.

## currentOp

- With `--auth` on, a user without the `inprog` privilege sees only their own
  operations, whatever value they pass for `$ownOps`. Some values used to
  list other users' operations as well.
- The entry for a running `getMore` always has its cursor's details. They
  could be missing when the `getMore` was the cursor's last.

These came from running every open security report about the server against
both it and `mongod` 8.2. That work goes on, and further fixes will follow in
the next releases.

The server remains a beta: single-node, measured against `mongod` 8.2, with
the open gaps listed in the backlog.

[MongoDB server](/rust-db.html) ·
[PyPI](https://pypi.org/project/SecantusDB/0.5.3b203/) ·
[secantus-mdb on crates.io](https://crates.io/crates/secantus-mdb/0.5.3-beta.203) ·
[secantusdb-v0.5.3-beta.203](https://github.com/jdrumgoole/SecantusDB/releases/tag/secantusdb-v0.5.3-beta.203)
