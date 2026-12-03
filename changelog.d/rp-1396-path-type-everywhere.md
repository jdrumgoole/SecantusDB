### Rust PG server: a type on the search path is found in every expression and routine signature

With `e` a type of schema `s` and `s` on the search path, `secantusd-pg`
now finds `e` by its bare name wherever PostgreSQL 15.20 does: inside an
`ARRAY[...]`, a VALUES list, an aggregate's FILTER or ORDER BY, a window's
PARTITION BY, `IS TRUE`, XML arguments, `x IN (subquery)` and COLLATE, and
in the signature of DROP / ALTER / COMMENT ON / GRANT on a function.

#### Fixed

- `select array['a'::e]`, `values ('a'::e)`, `count(*) filter (where
  'a'::e ...)`, `sum(1) over (partition by 'a'::e)` and the other
  expressions the statement walk did not enter were 42704 `type "e" does
  not exist`. `x collate "C"` over such a type now refuses with
  PostgreSQL's 42804, naming the type bare at the clause.
- `drop function f(e)`, `alter function f(e) ...`, `comment on function
  f(e)` and `grant ... on function f(e)` were 42883; DROP FUNCTION also
  refused any argument type of a schema other than `public`, written
  qualified or not. A `public` type the path does not reach is 42704 with
  no position, and under DROP's IF EXISTS its `type "h" does not exist,
  skipping` notice; an IF EXISTS notice names the types as written.
- A DROP FUNCTION's 42704 for a missing argument type has no position, as
  `LookupFuncWithArgs` gives it none.
- `pg_get_function_arguments` and the routine signatures in error
  messages print a type the search path reaches bare (`format_type_be`),
  where they qualified it.
- Fixes RP-1396 (`tests/backlog/test_rp_found_rp1222.py::test_path_type_in_array_and_signature`,
  `tests/backlog/test_rp_found_rp1396.py::test_path_type_in_every_expression`,
  `test_path_type_in_routine_signatures`).
- Fixes RP-1398 (`tests/backlog/test_rp_found_rp1222.py::test_function_arguments_print_visible_type_bare`).
- Files RP-1927 (CREATE / DROP OPERATOR and AGGREGATE over a type on the
  path), RP-1928 (CREATE OPERATOR does not check its function's signature)
  and RP-1929 (a `public` type prints bare with `public` off the path).
