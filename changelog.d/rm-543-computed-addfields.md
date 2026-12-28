### A computing `$addFields` under `queryFramework: "sbe"`, explained in SBE

Under `queryFramework: "sbe"`, mongod 8.2.11 runs an `aggregate`'s
`$addFields` that sets a field to an `$add` or a `$multiply` of fields and
numbers in its slot-based engine: a `project` of the same `$add` /
`$multiply` program a computing `find` projection uses, over the scan's
field slots, then `makeBsonObj`. `secantusd-mdb` now explains those the
same way, alone or beside fields set to constants and field paths, and
reads more than one field in the scan, in name order as mongod does.

#### Fixed

- `explain` of an `aggregate` whose `$addFields` compute an `$add` or a
  `$multiply`, under `queryFramework: "sbe"` (part of RM-543,
  `tests/backlog/test_rm_543_computed_addfields.py`).
