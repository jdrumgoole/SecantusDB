### Rust PG server: CREATE TABLE's schema refusal points at the table name

A role without `CREATE` on a schema now gets CREATE TABLE's 42501
`permission denied for schema s` positioned at the relation's name, as
PostgreSQL 15.20 reports it (`transformCreateStmt` resolves the name under
a parser error-position callback). Every form of CREATE TABLE is
positioned, qualified or not; CREATE TABLE AS, SELECT INTO, views,
sequences and types stay unpositioned, as they are on PostgreSQL.

#### Fixed

- Fixes RP-1402 (tests/backlog/test_rp_found_rp1222.py::test_schema_create_refusal_is_positioned,
  tests/backlog/test_rp_found_rp1222.py::test_schema_create_refusal_positions_only_create_table)
