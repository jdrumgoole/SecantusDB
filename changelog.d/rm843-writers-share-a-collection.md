### Writers to one collection run together, as on mongod

The Rust MongoDB server held a collection's write lock as an exclusive mutex
for a whole statement, so an `update` of a document waited for a running
`deleteMany` of the same collection to finish. mongod 8.2.11 takes the
collection lock in `IX` for a write and lets WiredTiger's snapshots and write
conflicts arbitrate two writers of one document. The collection lock now has
both modes: an update, a delete, a replace by `_id` and an insert into an
existing, non-capped, non-time-series collection hold `IX` together; DDL,
index builds, capped inserts, implicit creates and every write inside a
transaction still hold `X`, which excludes them.

#### Fixed

- A deleteMany of a slow document, and an `update` of that document sent
  while it runs, now answer as mongod does: the update is admitted at once
  (`nModified` 1) and the delete finds the document changed and deletes
  nothing (`n` 0). Fixes part of RM-843
  (tests/backlog/test_rm_843_concurrent_write.py::test_an_update_does_not_wait_for_a_running_delete_many).
- An insert into a collection no longer waits for a running `updateMany`.
