### The Rust MongoDB server logs a new store's first FCV as mongod does

As a new store gets its feature compatibility version, `secantusd-mdb` now
writes `Setting featureCompatibilityVersion` (20459), `current
featureCompatibilityVersion value` (5853300, `setFCV`) and `Updated wire
specification` (4915702), as mongod 8.2.11 does: on `ReplCoord-0` after
`mongod startup complete` for a replica set, and on `initandlisten` for a
standalone.

#### Fixed

- A new store's log lacked the lines of its first FCV, and a new
  standalone's startup FCV line said `"unset"` where mongod says `"8.2"`
  (RM-305 in part).
  Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_a_new_set_reports_its_fcv_and_wire_specification, tests/backlog/test_rm_001_028.py::test_a_new_standalone_reports_its_fcv_and_wire_specification)
