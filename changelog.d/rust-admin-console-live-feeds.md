### The admin console: a live dashboard and the change stream viewer

The console `secantusd-mdb --admin-port` serves gains the fifth slice of
`tasks/plan-rust-admin-ui.md`: its two live feeds, as Server-Sent Events.
The Python console sent them over WebSockets; these are one-way, plain HTTP,
and need no dependency.

**The dashboard** opens `/events/metrics` and is sent one sample of
`serverStatus` a second: uptime, the connections now and ever made, the six
`opcounters` and the requests counted, each with how far it moved since the
sample before. The tiles and the four charts follow it. Every figure the
Python dashboard showed is one this server keeps, so none is left out and
none is made up. A feed samples for its own page only: the charts start
empty when the page is loaded, where the Python console kept the last five
minutes for every page.

**The change stream page** (linked from the sidebar now) watches a
collection, a database or the whole server. It opens the stream with
`aggregate` and reads it with `getMore`, and shows each event as the server's
canonical Extended JSON, where every value names its type, newest first, at
most 200. `fullDocument`, `fullDocumentBeforeChange`, `resumeAfter`,
`startAfter`, `startAtOperationTime` and a pipeline of further stages go to
the server as they were given, and what it will not take it refuses in its
own words, shown on the page. An event's resume token can be copied, and the
stream opened again from just after it. The page's address says what is
watched, so a reload watches the same thing. A stream that fails or ends is
not opened again by the page itself.

**What a feed may see.** A feed is a `GET`, which is all a browser's
`EventSource` can send, so it is guarded as every page is: by the console's
token, and on a server started with `--auth` by the session. It runs as the
session's user on a connection of its own, which carries that user and
nothing else, so a feed never waits on a page nor a page on a feed, and the
console still has no privileges of its own: a stream or a `serverStatus` the
user may not have is the server's refusal, sent as the feed's one event. A
feed does not keep a session alive, and a session that is logged out or
expires ends its feeds within about half a second, each with an event that
says so.

**What a feed costs.** The cursor of a change stream is killed when its feed
ends for any reason: the page was left, the session ended, the server closed
the stream, or the console stopped. At most 16 feeds are served at once and
one more is answered `503` with `Retry-After`, so feeds cannot take the
console's 64 connections from its pages. A feed that has nothing to say
sends a comment line every five seconds, which is how a client that has gone
is noticed; nothing is queued for a client that does not read, which is
dropped when a write to it has waited five seconds. The console stops with
feeds open, without waiting for them.

#### Added

- Routes: `GET /events/metrics`, `GET /events/changes/coll?db=&coll=`,
  `GET /events/changes/db?db=`, `GET /events/changes/cluster` and
  `GET /changestream`.
- The feeds' events: `tick` (a sample), `watching` (the stream is open),
  `change` (one event of it), `failed` (the server's refusal) and `ended`.

#### Changed

- The dashboard's tiles move with the server instead of showing one
  snapshot, and its charts are drawn.

#### Fixed

- `serverStatus.opcounters.insert` counts a batch by its documents when the
  driver sends them as an `OP_MSG` document sequence, which is how every
  driver sends `insert_many`: five documents moved it by 1 here and move it
  by 5 on mongod 8.2.11. Found by the console's dashboard, whose insert rate
  is this counter (`tests/mongod_live/test_opcounters.py`, nine shapes of
  write compared with mongod).
