### secantusd-mdb: an explained write is checked like one that runs

`explain` of an `update`, `delete` or `findAndModify` answered with a plan for
a write that `mongod` refuses: an unknown operator operand, a pipeline stage
that is not allowed, an unused array filter, a sort or hint that cannot be.
It is now refused with the same code and message as on `mongod` 8.2.11.

The slow-query line and the profile entry of an explain, and of a write that
is refused or fails, now say what `mongod`'s say: the plan, the locks, the
error, and one line for each refused statement of an `update` or `delete`.

#### Changed

- An `explain`'s slow-query line and profile entry name the plan, its cache
  key, its planning time and its locks, and no longer count documents the
  command itself did not examine.
- Each refused statement of an `update` or `delete` has a slow-query line of
  its own, ahead of the command's.
- A profile entry has a `storage` section only when the operation's
  slow-query line is written too.

#### Fixed

- `explain` of an `update`, `delete` or `findAndModify` refuses what the
  command would refuse. An explained `findAndModify` of a database that does
  not exist is refused (26).
- A `hint` of `{$natural: n}` with `n` other than 1 or -1 is refused (2) by
  `findAndModify`, which ran it.
- `findAndModify` reads `fields` only when the collection exists, so a bad
  projection no longer fails a command that finds nothing to change.
- A projection's `$elemMatch` that is not a document is refused with 31274.
- An update's bad operand (`$inc` by a string, `$pop: 5`) is refused before
  any document is read, and a time-series update that cannot be parsed is
  refused even when it matches nothing.
- A bad `hint` on a time-series update or delete names the buckets collection
  and the query on it, as `mongod` does.
