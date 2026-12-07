### Rust MongoDB server: a `dbCheck` batch write concern one node cannot satisfy ends the run

A `batchWriteConcern` of `w: 2`, an unknown mode or a tag set used to be
waited for as though it succeeded. As on mongod 8.2.11, the run now writes a
"dbCheck failed waiting for writeConcern" health-log record carrying the
wait's error (`UnsatisfiableWriteConcern`, `UnknownReplWriteConcern`,
`NoSuchKey`) in place of the batch's record, and stops.

#### Fixed

- Fixes RM-688, in part (tests/backlog/test_rm_688_db_check.py::test_an_unsatisfiable_batch_write_concern_fails_the_batch).
