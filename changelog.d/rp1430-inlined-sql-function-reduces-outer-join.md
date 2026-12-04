### A WHERE on an inlinable SQL function reduces an outer join

`secantusd-pg` reads a call of a `LANGUAGE sql` function in a WHERE as the
expression PostgreSQL 15.20's `inline_function` makes of it before
`reduce_outer_joins` runs. With `create function usql(int) returns int
language sql as 'select $1 * 2'`, `e left join s on e.a = s.a where
usql(s.a) > 5` now plans a Hash Join as PostgreSQL's does, where it planned
a Hash Left Join. The rows were already right.

#### Fixed

- A call of a SQL function whose body is one `SELECT <expression>` (not
  SECURITY DEFINER, no SET, no aggregate or subquery, and, when STRICT,
  strict and reading every parameter) proves what its body proves, its
  arguments in place of its parameters: a boolean body counts at the top
  level and under NOT, a parameter's name or DEFAULT counts, and a body
  calling another such function is inlined in turn (but not in itself).
- As in PostgreSQL, a call is not inlined when an IMMUTABLE or STABLE
  function's body calls a VOLATILE one, or when a parameter used more than
  once is handed an argument dearer than ten operators (a plpgsql
  function's COST of 100). Such a call is judged by its strictness, as
  before.

Fixes RP-1430 (tests/backlog/test_rp_nonnullable.py::test_an_inlined_function_reduces_the_join).
Files RP-1974 (tests/backlog/test_rp_nonnullable.py::test_a_user_function_called_with_named_arguments)
and RP-1975 (tests/backlog/test_rp_nonnullable.py::test_a_sql_function_recursing_two_thousand_deep).
