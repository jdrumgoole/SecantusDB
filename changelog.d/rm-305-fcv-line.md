### The Rust MongoDB server writes mongod's FCV startup line

`secantusd-mdb` now writes `current featureCompatibilityVersion value`
(5853300) on `initandlisten`, between the durable catalog's lines and
`Clearing temp directory`, as mongod 8.2.11 does: `"unset"` on a new store,
the stored version on a restart.

#### Fixed

- The startup log lacked mongod's FCV line (RM-305 in part).
  Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_reports_the_feature_compatibility_version)
