### The Rust MongoDB server writes mongod's wire specification line on a restart

`secantusd-mdb` now writes `Updated wire specification` (4915702) on
`initandlisten`, just before the FCV line, when its store already holds a
feature compatibility version, as mongod 8.2.11 does. A new store writes no
such line there, as a new `--replSet` mongod's does not.

#### Fixed

- The startup log of a restart lacked mongod's wire specification line
  (RM-305 in part).
  Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_reports_the_wire_specification)
