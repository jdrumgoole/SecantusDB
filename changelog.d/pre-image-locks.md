### Rust MongoDB server: each stored pre-image takes its own locks

A write to a collection that records change-stream pre-images now takes,
for each pre-image it stores in `config.system.preimages`, one more round
of the replication state transition, global, `config` database and
collection locks in IX, as mongod 8.2.11 does; a profile entry's and slow
query line's `locks` show them (a deleteMany of 5 documents: 6 of each).
A retryable write's pre-images take no database lock of their own.

#### Fixed

- Fixes RM-976 (tests/backlog/test_rm_found_rm914.py::test_each_pre_image_takes_its_locks)
- Filed RM-1083: a retryable deleteOne counts the transition lock once too often.
