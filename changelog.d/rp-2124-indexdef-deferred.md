### A new session no longer lists every index to start

A new connection's first statement, and every session's first statement
after a catalog change, derived the `pg_get_indexdef` text of every index
of every table, whether or not anything would ask for one. The table is
now derived when a statement first looks an index up, as PostgreSQL's
backend loads a relation's cache entry when a statement first names it.

A fresh session's first INSERT into an unrelated table, with 400 tables
each holding a `serial` primary key (debug build, Windows 11, two rounds
each): 46.5 and 45.5 ms before, 32.0 and 32.9 ms after. A statement that
calls `pg_get_indexdef` for 400 indexes now pays for the derivation it
asks for: 214 ms before, 225 ms after.

#### Changed

- `secantus-pg`: the server records the `Arc` it holds each connection's
  handler in (`PgHandler::remember_self`), weakly, so the derivation never
  outlives the connection or delays its end-of-session cleanup.
  `publish_user_types` defers the index definitions through it; a handler
  that never learns it (an embedded one) publishes them as before. The
  derivation runs inside the statement that asks, so an index an open
  block created is read through the block's transaction, as before.
- `secantus-pgplan`: the index definitions are a deferred table
  (`defer_index_defs`), read through `deferred::read`.
- RP-2124 stays open for the user relations block, measured in the item.
