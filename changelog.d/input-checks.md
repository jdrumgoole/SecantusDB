### The Rust MongoDB server refuses the names and arguments mongod refuses

Several admin commands took input `mongod` refuses, and some of it did harm: a
step-down period past the last date, or a NUL in a namespace of an `applyOps`
entry, panicked the request's thread. All of it now gets `mongod`'s answer,
measured on 8.2.12. Two renames in opposite directions no longer block each
other.

#### Fixed

- `replSetStepDown` reads its period, `force` and `secondaryCatchUpPeriodSecs`
  as `mongod` does, and refuses a period no date can hold with
  `DurationOverflow`. After the panic that one caused, every later step-down
  answered `ok` and did nothing (#1661).
- `replSetFreeze` works on a node that has stepped down: it holds the node a
  secondary for longer, and `{replSetFreeze: 0}` ends the step-down (#1661).
- Two `renameCollection` commands that rename `a` to `b` and `b` to `a` at the
  same time take their locks in one order. Each used to wait for the other for
  ever, and so did every later command on either collection (#2075).
- `insert`, `update` and `delete` refuse more than 100,000 statements (#1746).
- `applyOps` refuses a NUL in a namespace, with `mongod`'s two codes.
- Role, user and privilege documents: a database name that is too long, or
  holds a `.` or a NUL, and a collection name that is not valid are refused.
  A built-in role no longer exists on a name no database can have.
- `$setField` and `$unsetField` refuse a NUL in a name given as a `$literal`,
  and take `{$const: ...}` as a constant (#2202).
- `$listSessions` and `$listLocalSessions` check `allUsers` and `users`.
