### `secantusd-mdb` reads a command's options in mongod's order

A command with something wrong in it is now refused for the reason mongod
gives, on every command. The fields are checked in the order they were sent,
then the options every command takes, then the collection's name, then what
the command looks at as it runs. Before, each command checked its fields in an
order of its own, and several options were accepted and ignored.

The options that had no effect now have mongod's: `collectionUUID` refuses a
command whose collection has been replaced, `find`, `count`, `distinct` and
`listIndexes` take a collection's UUID in place of its name, `help: true`
answers the command's help, and `createIndexes` checks its `commitQuorum`.

#### Added

- `collectionUUID` on `aggregate`, `collMod`, `createIndexes`, `delete`,
  `drop`, `dropIndexes`, `find`, `insert`, `renameCollection` and `update`,
  with error 361 naming the collection that has the UUID.
- `find`, `count`, `distinct` and `listIndexes` by UUID.
- `help: true` on every command.
- `dropTarget` as a UUID in `renameCollection`.
- `create` takes `temp`, `recordIdsReplicated` and `clusteredIndex: false`, and
  refuses `encryptedFields` by name: Queryable Encryption collections are not
  supported.

#### Changed

- `createIndexes` refuses a `commitQuorum` one member cannot give, one out of
  range, and any on a standalone server or in `local`. It now takes a number of
  any type, and `null`.
- The values inside a field are checked when the field is: a bad value in
  `create`, `setDefaultRWConcern`, `setQuerySettings`, `createSearchIndexes`,
  `dropConnections`, `createUser`, `createRole`, `bulkWrite` and others is
  reported ahead of anything wrong in a later field.
- `let` is checked before a command runs, in `find`, `aggregate`, `update`,
  `delete` and `findAndModify`: a name mongod does not allow, a value that
  reads a document's field (`$$ROOT` and `$getField` included), and a variable
  that has no value yet, such as `$$NOW` in a `find`.
- `createIndexes` refuses an index that matches an existing one apart from
  options that do not tell two indexes apart (error 85), where it built a
  second copy. A conflict is reported before a bad `expireAfterSeconds`.

#### Fixed

- Creating a `2dsphere` index that already exists is no longer error 86: as on
  mongod, nothing happens.
- `mapReduce` in the counting form that runs without JavaScript ignored
  `query`, `sort` and `limit`, and counted every document. It also ignored
  `finalize` and `collation`, which are now refused by name.
- `mapReduce` checks its own options, and refuses a view or a time-series
  collection, as mongod does.
- `fsync` with a `lock` that is not a boolean or a number is refused, where it
  synced and took no lock.
- `collStats` of a missing collection has `indexDetails`, and
  `listCollections` shows no UUID for a time-series collection.
- A `system.profile` entry for a read counted one global lock too many unless
  the read was also logged as slow.
