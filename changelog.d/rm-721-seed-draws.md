### An upsert's field order follows mongod's per-connection seed sequence

The server now draws absl's per-table seeds on a connection thread as mongod does around each command (an inserting upsert four, its table the fourth; `find`, `update`, `delete`, `aggregate`, `findAndModify` as measured on 8.2.11), so a connection's upsert field orders repeat in runs, not strictly alternate.

#### Fixed

- Upsert field order over one connection (RM-721; `tests/backlog/test_rm_721_seed_sequence.py`).
