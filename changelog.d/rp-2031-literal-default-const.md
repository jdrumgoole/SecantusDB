### Rust PG server: an integer DEFAULT past its type's range prints as PostgreSQL's Const

`create table ty (a int default 5000000000)` kept the default as an
expression and `pg_get_expr` printed a bare `5000000000`; PostgreSQL prints
the literal's own Const, `'5000000000'::bigint` (a literal past `int8`,
`'...'::numeric`), from CREATE TABLE and ALTER ... SET DEFAULT alike.

#### Fixed

- Fixes RP-2031 (tests/backlog/test_rp_explain_costs.py::test_plan[an integer column default past int4 prints as a bigint], tests/backlog/test_rp_explain_costs.py::test_plan[an integer column default past int8 or set by alter prints its const])
