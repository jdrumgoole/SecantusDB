### A lock comparison with a yield-free mongod runs this server yield-free too

RM-357's regression test for a collectionless `aggregate` with a correlated
`$lookup` failed once on Linux CI (run 47556308827): this server's line
counted `Global: {r: 4}` where mongod's counted 3. The server was right
for what it did. Its plan executors keep mongod's 10 ms
`internalQueryExecYieldPeriodMS` (RM-360), a yield re-takes the global IS,
and on a loaded runner the aggregate ran past the period and yielded once
(`numYields: 1`); a period of 0 reproduces `r: 4` every run. The test ran
mongod with timed yields off (`mongod_rs_no_yield`) and this server with
them on. Every test that compares `rust_mongo` with `mongod_rs_no_yield`
now runs both servers without timed yields
(`rust_mongo_no_yield_beside_mongods` in `tests/backlog/conftest.py`,
used by `tests/mongod_live/` as well).

#### Fixed

- Fixes RM-1085 (`tests/backlog/test_rm_355_364.py::test_rust_mongo_does_not_yield_on_the_clock_beside_a_yield_free_mongod`).
- `tests/backlog/test_rm_844_startup_yield_parameter.py`: the comparison
  that the default 10 ms period yields more now starts a default-period
  server of its own, since `rust_mongo` beside `mongod_rs_no_yield` no
  longer yields on the clock.
