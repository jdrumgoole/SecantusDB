### A covered front paged with `$skip` or `$limit` beside a `$lookup`, in SBE

mongod 8.2.11 runs a `$lookup` behind a covered projection that a `$skip`
or `$limit` pages, before the join, after it or both, as one slot-based
plan: the join's outer side is the `PROJECTION_COVERED` over `SKIP` /
`LIMIT` and the `IXSCAN`, a `limitskip` over the `ixseek`. `secantusd-mdb`
explained these classic; it now builds them as mongod does.

#### Fixed

- `explain` of a `$lookup` behind a covered projection with a skip or a
  limit (part of RM-827, `tests/mongod_live/test_lookup_pushed_matrix.py`:
  the eight shapes leave its open list).
