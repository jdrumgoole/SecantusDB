### A profiled write no longer counts a global `r` lock

The profile entry of a write (deleteMany, a delete of one, updateMany,
findAndModify) counted `Global: {r: 1}` beside its `w`, from the global IS
taken to read the operation's storage statistics for its `Slow query` line.
mongod 8.2.11 takes that lock for a write only when the line is written;
this server now decides the line (sampled once) before the profile entry,
and counts the `r` only then.

#### Fixed

Fixes RM-977 (tests/backlog/test_rm_found_rm914.py::test_a_profiled_write_takes_no_global_is)
