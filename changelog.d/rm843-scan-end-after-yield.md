### A write's collection scan reaches a document inserted during its yield

An `updateMany` (or any collection scan that yields) on the Rust MongoDB
server no longer decides it has reached the end from a short read taken
before a yield: it records the statement's yield count at the short read and
reads on once more when it changed, as `mongod` 8.2.11's scan, which resumes
at a fresh snapshot, does. A document inserted while the update yielded is
now modified too (`nModified` 2, as `mongod`).

#### Fixed

- `CollScan` (`explain/stream.rs`) reads on after a yield past a short read.
- Closes the scan-end part of RM-843
  (`tests/backlog/test_rm_843_concurrent_write.py::test_an_update_many_reaches_a_document_inserted_during_its_yield`);
  a single-document write measured against `mongod` already answers as it
  does (`test_an_update_one_does_not_hold_the_collection_against_an_insert`),
  and RM-843 stays open for its structure.
