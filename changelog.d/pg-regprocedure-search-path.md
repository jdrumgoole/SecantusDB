### `regprocedure` resolves and prints functions along the search path

On the Rust PostgreSQL server, `'f(int)'::regprocedure` now finds `f` as
PostgreSQL 15.20's `regprocedurein` does, and prints a function as its
`regprocedureout` does.

#### Fixed

- A bare name found only a function of `public`, even with `public` off
  the path, so a function of a schema on the path was 42883. It now walks
  the search path (`pg_catalog` first unless placed), and the first schema
  holding the signature wins.
- A qualified name found a built-in of that name in any schema
  (`'s.abs(int)'::regprocedure` was `abs(integer)`). It now looks only in
  the schema it names. A schema that does not exist is 3F000, and a
  database other than the session's is 0A000, both at the literal.
- `regprocedure` output printed every `public` function bare. Now a
  function prints bare only when its bare name finds it (`FunctionIsVisible`):
  it is qualified when its schema is off the path or an earlier schema
  holds the same signature.
- Fixes RP-1401 (`tests/backlog/test_rp_found_rp1222.py::test_regprocedure_on_the_path`,
  `test_regprocedure_walks_the_path`).
