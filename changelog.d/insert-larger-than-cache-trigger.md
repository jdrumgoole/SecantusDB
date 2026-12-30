### A large insert no longer hangs a server with a small cache

With a WiredTiger cache of 128 MB or less, a retryable 15 MB insert into
`secantusd-mdb` never returned. The insert's own uncommitted document was more
than the 20% of the cache WiredTiger lets be dirty, and the same thread then
read the session's `config.transactions` row on a second WiredTiger session.
One with no transaction of its own waits, without limit, for the dirty content
to be written out, which could not happen before the insert committed: the
thread waited for itself. `mongod` does an operation's work on one session,
which WiredTiger knows to be in a transaction and does not hold up that way.

A session opened by a thread that has a transaction running now never waits
for room in the cache. Six 15 MB inserts into a server with a 64 MB cache take
about half a second each. The change is in the storage crates, which
`secantusd-pg` links too.

#### Fixed

- `secantus-wt`: `TransactionScope` marks a thread that has a transaction
  running; `Connection::open_session` opens a session with
  `ignore_cache_size` inside one.
- `secantus-storage`: statements, multi-document transactions, their commits
  and prepares run in that scope, and the sessions they open besides their own
  come from a pool of their own (`tests/small_cache.rs`).
