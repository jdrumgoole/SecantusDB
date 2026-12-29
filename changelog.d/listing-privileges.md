### Listing and freeing what belongs to others needs mongod's privileges

With `--auth` on, three commands of the Rust MongoDB server answered users who
had no right to ask. `$listCatalog` gave any user the names, options and
indexes of every collection of every database. `$listSessions` and
`$listLocalSessions` listed the sessions of any user named. `releaseMemory`
acted on other users' cursors. Each now needs the privileges mongod asks for.

#### Fixed

- `$listCatalog` over every database needs `listDatabases` on the cluster and
  `listCollections` and `listIndexes` on any collection; over one collection it
  needs the last two on that collection. Inside `$lookup` and `$unionWith` the
  privileges are asked on the collection the stage names.
- `$listSessions` and `$listLocalSessions` naming anyone but the caller need
  `listSessions`. An empty `users` means the caller.
- `releaseMemory` needs `releaseMemoryAnyCursor` on the cluster or on each
  cursor's collection, and reports a cursor of another session with 13.

Tests: `tests/mongod_live/test_listing_privileges.py`.
