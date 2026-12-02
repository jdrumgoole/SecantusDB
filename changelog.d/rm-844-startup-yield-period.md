### `--setParameter internalQueryExecYieldPeriodMS` at startup, and whole numbers read as mongod reads them

`secantusd-mdb` now takes `internalQueryExecYieldPeriodMS` on its command line, as mongod 8.2.11 does, and statements yield by it from the start. It refused the parameter and exited, though `setParameter` took it at run time.

#### Fixed

- `--setParameter internalQueryExecYieldPeriodMS=<n>` starts the server with that yield period: an int of at least 0, refused in mongod's words otherwise. Fixes RM-844 (tests/backlog/test_rm_844_startup_yield_parameter.py::test_the_yield_period_is_a_startup_parameter).
- Every whole-number `--setParameter` value is read as mongod reads it. The base is inferred (`0x10` is 16 and `010` is 8, where this server refused the first and read the second as 10), a value with no digits is `No digits`, and one too large is `Overflow`. Fixes RM-1001 (tests/backlog/test_rm_844_startup_yield_parameter.py::test_a_startup_whole_number_is_read_as_mongod_reads_it).
