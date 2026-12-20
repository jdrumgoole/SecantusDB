### The admin console: indexes, explain, and the query page with its history

The console `secantusd-mdb --admin-port` serves gains the third and fourth
slices of `tasks/plan-rust-admin-ui.md`. A collection's page now links its
indexes and its explain page, and the sidebar links the query page.

**Indexes.** The page lists a collection's indexes with their keys and what
each is (unique, sparse, hidden, partial, TTL, collation, `2dsphere` and the
other kinds), creates one, and drops one after its name has been typed in a
modal. The create form's key, name, unique, sparse, TTL, partial filter and
collation, and any other option given as JSON, go to the server as they were
given: whether this server has that kind of index or takes that option is the
server's to say, and its refusal is shown in its words (a text index, for
one, which this server does not have). `_id_` is not offered for dropping,
and `*`, which to `dropIndexes` means every index, is never sent.

**Explain.** The page runs `explain` of a `find` (filter, sort, and a hint
that is an index's name or its key) with `executionStats`, and shows the
server's whole reply as canonical Extended JSON under what can be read off
it: the winning plan's stages as a tree, the indexes they name, and the
documents returned, keys examined and documents examined. A plan of the
slot-based engine is read from its `queryPlan`.

**The query page** runs a `find` (limit 50, at most 200), an `aggregate`
(limit 200, at most 1,000) or any command, typed as Extended JSON, and shows
the result in canonical Extended JSON, where every value names its type. A
query is a POST and is checked as every write is: it carries the console's
token, and on a server started with `--auth` it runs as the logged-in user.
The runCommand box is a shell: nothing is filtered, and a refusal is shown
with the server's whole reply. An `aggregate` is run as typed, and the cursor
of a result longer than the limit is killed, so the page leaves no cursor
open; a cursor a typed command opens is the operator's own, and the page says
it is open. A `shutdown` typed there is answered with a page before the
server stops. On a server without access control each query runs on a
connection of its own, so a command that takes minutes does not hold up the
other pages.

**The history** of the query page is kept in the server's own store, in
`local.secantus.adminQueryHistory`, the last 50 submissions the server
accepted for each user (the page lists 20). `local` is not replicated: an
entry makes no oplog entry and no change stream sees one. The server writes
it itself rather than as a command of the logged-in user, so a user who may
only read has a history too; a user sees only their own. Credentials are
never kept: what is under a key named like one (`pwd`, `password`, `secret`,
`token`, `apiKey` and the like, at any depth) and the payload of a
`saslStart`, `saslContinue` or `authenticate` is stored as `"<redacted>"`,
and so is the console's own token wherever it was typed. The Python console
kept its history in SQLite under `~/.secantus/`, unredacted.

#### Added

- Routes: `GET /db/{db}/{coll}/indexes`, `GET /db/{db}/{coll}/indexes/_rows`,
  `POST /db/{db}/{coll}/indexes`,
  `GET /db/{db}/{coll}/indexes/{name}/drop-confirm`,
  `DELETE /db/{db}/{coll}/indexes/{name}`, `GET /db/{db}/{coll}/explain`,
  `GET /query`, `GET /query/_collections`, `POST /query/find`,
  `POST /query/aggregate`, `POST /query/runCommand` and
  `GET /query/history/{id}`.
- The collection `local.secantus.adminQueryHistory`, created when the first
  query is run from the console.

#### Changed

- The index drop modal compares what is typed with the index's name held in
  an attribute; the Python console wrote the name into a script expression,
  where a quote in it ran as script.
- A refused index is the server's message as plain text with status 400 (403
  when access control refused it); the Python console answered a JSON
  `detail`.

#### Tests

- `crates/secantus-admin`: unit tests of the index form, the plan summary
  (classic and slot-based replies), the limits and the redaction, and
  `tests/console.rs` cases for every new route over the fake backend.
- `crates/secantus-server/tests/admin.rs`: under `--auth` a query runs as the
  session's user and its history is that user's; a command made slow with the
  `failCommand` fail point holds up only its own session, with and without
  access control.
- `tests/test_rust_admin_console.py`: each new route against `secantusd-mdb`,
  read back with pymongo; refusals compared with what the server tells a
  driver; no cursor left open (`serverStatus`); the history in `local`, not
  in the oplog, trimmed to 50, there after a restart, and without any
  credential; the cookie-only refusals on every new write route; a shutdown
  from the console.

#### Fixed

- `shutdown` under `--auth` is allowed to a user whose roles carry the
  cluster action `shutdown` (`root`, `clusterAdmin`, `hostManager`), as on
  mongod 8.2.11. It was refused with 13 to every user, `root` included, so a
  server that asks for a login could not be stopped by a command
  (`tests/test_rust_admin_console.py::test_under_auth_shutdown_is_for_a_user_whose_roles_allow_it`).
