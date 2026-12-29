### A write that touches one document no longer makes others wait

On the Rust MongoDB server, an `updateOne`, `deleteOne` or `findAndModify`
that took a long time to find its document kept every other write to the
collection, and every `drop` or `collMod`, waiting until it finished. mongod
lets them in while the write is still looking, and now this server does too.
The write then sees what changed: it takes a document another client has just
made a match, passes over one that has stopped matching, and ends with error
175 if its collection or index is dropped or renamed. Updates and deletes of
many documents inside a transaction no longer hold up other writers either.

#### Fixed

- Single-document writes yield during their scan, and a transaction's writes
  share the collection with other writers. Fixes RM-843
  (tests/backlog/test_rm_843_single_write_yield.py).
- A rename during a write's scan is reported as a rename, and dropping the
  index a write is reading ends it with 175; it used to stop early and report
  success.
- `findAndModify` with `remove` returns the document as it was when removed,
  including a change made after it was first read.
