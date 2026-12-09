### A multi-document write lets other commands in while it scans, as mongod's does

A running `updateMany` or `deleteMany` on the Rust MongoDB server held the
collection's lock, and its statement locks, for its whole scan, so a `drop`,
`collMod` or `dropIndexes` waited for it to finish. mongod yields: the write
lets its locks and its execution ticket go, and takes them again. An `update`
did not yield at all (`numYields` 0 over two seconds of scanning), where a
`delete` did.

#### Fixed

- A multi-document `update` or `delete` holds the collection's `IX` only
  while it writes a pull's documents, and its statement locks are released at
  each yield and taken again, so a DDL command is admitted during its scan.
  An `update` now yields at its executor's work boundaries.
- A collection dropped while such a write scans ends it with
  `QueryPlanKilled` (175), "collection dropped. UUID ...", the documents
  before it kept, as mongod does. Part of RM-843
  (tests/backlog/test_rm_843_concurrent_write.py::test_a_ddl_command_does_not_wait_for_a_running_multi_write).
