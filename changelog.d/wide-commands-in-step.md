### Very wide commands cost in step with their width on the Rust MongoDB server

A command that names tens of thousands of fields, values or collections could
take the square of that number: each name was looked for among the ones before
it. Four times the fields took sixteen times as long, and one request could
hold a CPU core for half a minute. Each is now looked up once.

#### Fixed

- A `find` projection or `$project` of 100,000 fields took 21 s, and its
  `explain` 31 s; they take 0.1 s and 0.2 s.
- `$group` with 100,000 accumulators, alone or behind a `$lookup`, and its
  `explain`: 26 s to 38 s, now under 5 s.
- `$in` and `$nin` checked their whole list again for every document. A `find`
  of 100,000 values over an index took 10 s, now 1.5 s.
- A `bulkWrite` naming 100,000 collections that do not exist: 10 s, now 2.4 s.
  The server no longer keeps what it found of such a collection in memory.
- Tests: `tests/mongod_live/test_wide_commands.py`.
- A `$match` on a `$getField` with no `input` was run ahead of a stage that
  makes or drops the field, and so matched the stored value: wrong documents
  came back. It stays behind that stage now, as in `mongod`.
- `planCacheShapeHash` of a `find` whose projection has nested, computed,
  positional, `$slice` or `$elemMatch` fields is `mongod`'s.
