### A `$near` find counts its density estimate's scan on the operation's line

A `find` reading `$near` through a `2d` index now reports the keys examined
that mongod 8.2.11 reports on its slow-query line and profile entry: what the
search's rings examined, plus the density estimator's last index scan, which
mongod's `explain` leaves out (38 keys where `explain` says 37, for a `$near`
limited to 3 over ten points). `explain` is unchanged.

#### Fixed

- A `$near` find's `keysExamined` on the operation's line was one key short
  of mongod's.

Fixes RM-363 in part (tests/backlog/test_rm_355_364.py::test_a_near_read_counts_what_it_examined, tests/backlog/test_rm_355_364.py::test_a_near_read_counts_the_estimators_last_scan)
