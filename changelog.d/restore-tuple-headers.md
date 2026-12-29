### A restore and a crash recovery put a SQL row's header back where it was

A row written by `secantusd-pg` carries PostgreSQL's row-version fields
(`xmin`, `ctid` and the like), kept beside the document, and an update made
through `secantusd-mdb` drops them. Replaying the oplog did not always follow
either rule.

#### Fixed

- `secantusd-mdb restore` left the old version fields on a row that MongoDB
  had updated since. Fixes #3849.
- So did crash recovery and a point-in-time restore, when the update wrote a
  text value beginning `__sys_`. Fixes #3850.
- A replayed SQL row keeps its version fields beside its document, as the
  PostgreSQL server writes it, not inside it. An update made through
  `secantusd-mdb` after a recovery then drops them as any other does.

All three kinds of replay now share one path. Pinned by
`crates/secantus-storage/tests/tuple_headers.rs`.
