# Conformance

The MongoDB server is measured with **unmodified upstream driver test suites**
run against it, exactly as the driver maintainers run them against a real
`mongod`.

- **The numbers** are in the
  [cross-driver conformance summary](validation-summary.md): tests run,
  passed, failed and skipped for each driver, with every expected failure
  and its reason.
- **Each driver's detail** is in its own report, linked from the summary. The
  [pymongo report](validation-report-rust-server.md) regenerates weekly with
  the exact failing-test list.
- **Feature by feature**, the
  [feature comparison](feature-comparison.md) maps the server against real
  MongoDB: commands, query/update/expression operators, aggregation stages,
  indexes, change streams, transactions, auth, and backup/PITR.
- **What the server does not have** is listed in
  [The servers](servers.md#rust-mongodb-server).

Besides the features listed there, a handful of operator edge cases are
deliberately rejected rather than risk diverging from `mongod` (some
`$dateFromString` / `$dateToString` format directives, Decimal128
arithmetic edges, mixed-type sort orderings).

Everything else — CRUD, aggregation, change streams with pre-images and
resume, multi-document transactions, indexes (compound, unique, partial,
sparse, TTL, hashed, wildcard, geo), auth/RBAC/TLS, backup/PITR — is covered
by the gauges above.

How much of the server's own source those gauges and the project's test
suites execute is measured separately, in [Test coverage](coverage.md).

```{note}
This page is about `secantusd-mdb`. The PostgreSQL server's gauges (psycopg,
SQLAlchemy, pgx, pgjdbc and the SQL suites) have their own reports, listed
in the contents.
```
