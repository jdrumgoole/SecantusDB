### Pipeline updates are logged, and odd strings keyed, as mongod does

An update written as a pipeline names no fields, so what the oplog and a
change stream say about it comes from comparing the two documents. For about
one in ten changes, mostly ones that drop a field, this server logged a
replacement where mongod logs a description, or a description with other
fields in it. The comparison is new and gave mongod 8.2.11's answer for each
of 3,433 such changes run on both.

The code that writes and reads index keys, walks a document's arrays for its
keys, and reads a resume token is new too. For ordinary values the keys are
the same bytes as before, so the store format does not change.

#### Fixed

- Pipeline updates: the oplog entry, and the change event's
  `updateDescription` or its being a `replace`, are mongod's when a field is
  dropped, moved or changed inside an array.
- Index keys of three rare kinds of value nested in a document are now
  mongod's: a string that is not UTF-8, a field name that is not UTF-8, and a
  binary of the old subtype 2. An index that already holds such a value keeps
  the entry it has; rebuild the index to correct it.
- A resume token of the version before this one that is only a point in time
  resumes the stream from there. It used to fail at the first event with 280. One whose
  event was split is refused by a pipeline without
  `$changeStreamSplitLargeEvent` (280), as on mongod.
- The message of the ambiguous array index refusal (16746) prints `undefined`
  and long arrays as mongod prints them.

#### Changed

- `secantus-core`: `index_key`, `array_keys`, `update_log` and `resume_token`
  are the modules for this, and `hashed_key` makes a hashed index's number
  (the same one as before). They are shared by the MongoDB and PostgreSQL servers
  through `secantus-storage`. Answers recorded from mongod 8.2.11 are under
  `tests/fixtures/mongod_recorded/` and run as `secantus-core` tests.
