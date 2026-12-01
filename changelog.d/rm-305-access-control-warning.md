### The Rust MongoDB server warns at startup that access control is off

Started without authorization, `secantusd-mdb` now writes mongod 8.2.11's
startup warning `Access control is not enabled for the database. ...`
(22120), and `getLog: "startupWarnings"` returns it, as `mongosh` shows on
connecting.

#### Fixed

- The startup log lacked mongod's access-control warning, and
  `getLog: "startupWarnings"` read from the global log, whose later lines
  would have pushed a warning out; startup warnings now have a log of their
  own (RM-305 in part).
  Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_warns_that_access_control_is_off, tests/backlog/test_rm_001_028.py::test_startup_warnings_outlive_the_global_log, tests/backlog/test_rm_001_028.py::test_startup_with_auth_does_not_warn_of_access_control)
