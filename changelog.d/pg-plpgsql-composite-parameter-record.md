### A PL/pgSQL parameter of a composite type is a record

On `secantusd-pg`, a PL/pgSQL parameter whose type is a composite (a
`CREATE TYPE ... AS (...)` or a table's row type) is now a record, as
PostgreSQL compiles it: the body reads `x.b`, assigns `x.a := 5`, selects
into it and assigns it whole. Before, the parameter was a plain variable,
so `x.b` was `missing FROM-clause entry for table "x"` and CREATE refused
`x.a := 5`. This holds for IN, OUT, INOUT and `RETURNS TABLE` parameters
and a procedure's, and for `$1.b` and `f.x.b`.

A `SELECT ... INTO x, y` whose list started with the function's first
parameter also skipped it, and moved the first value into the next
variable; it now fills each one.

#### Fixed

- `secantus-pg` (`plpgsql_fn/row_type.rs`): a parameter whose type the
  catalog says is composite is written with two name parts outside
  `pg_catalog` before the body is parsed, so libpg_query compiles it as a
  `PLpgSQL_rec`; the argument fills its fields. Fixes RP-1469
  (`tests/backlog/test_rp_found_rp1233.py::test_composite_parameter_is_a_record`,
  `tests/backlog/test_rp_found_rp1233.py::test_composite_parameter_record_shapes`).
- `secantus-pg` (`plpgsql_fn.rs`): a record of a declared row type is
  assigned whole (`x := row(...)`, `y := x`, `x := null`), its fields moved
  by position by the assignment rule; a value of no composite type goes
  through the row type's input (`x := 5` is 22P02, `malformed record
  literal`), as on PostgreSQL. `$1.b` selects a field of the parameter
  rather than naming a type `c.b`, and `f.x` / `f.x.b` reach a record
  parameter by the function's label.
- `secantus-pg` (`plpgsql_fn.rs`): libpg_query's dump leaves a zero datum
  number out, so the first parameter, datum 0, was dropped from an INTO
  list and was no target of `SELECT ... INTO x`. Fixes RP-1780
  (`tests/backlog/test_rp_found_rp1233.py::test_into_a_list_with_the_first_parameter`).
