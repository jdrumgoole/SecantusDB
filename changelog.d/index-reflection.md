### The Rust PostgreSQL server: an index is reflected as PostgreSQL describes it

Tools that read an index's definition from the catalogs (SQLAlchemy, Alembic,
psql) saw the wrong column names for an index with an expression key, and
neither its order nor its collation.

#### Fixed

- `generate_subscripts` over an `int2vector` or `oidvector` starts at 0.
- `pg_index.indoption` has `NULLS FIRST` / `NULLS LAST` and an expression
  key's `DESC`; `indclass` and `indcollation` have an expression key's class
  and collation, and the class of the index's own access method.
- `pg_get_indexdef(index, column, true)` prints an expression, and the
  index's condition, without the parentheses precedence makes needless.
- `CREATE INDEX` keeps the collation and the operator class given to an
  expression key: they were dropped, so a server that opened the store later
  could not know them.
- `REFERENCES t` in `create table s.t (...)` names the `t` that the
  `search_path` finds. It named the table being created whatever the path.
