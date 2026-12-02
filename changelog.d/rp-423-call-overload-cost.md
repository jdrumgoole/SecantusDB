### The PostgreSQL server prices a scan filtered by any built-in call or cast

EXPLAIN of a scan whose WHERE compares a call or a cast with a constant now
prints PostgreSQL's estimate where it printed zeros: a call is charged the
`procost` of the overload its arguments' types resolve, as
`cost_qual_eval` does (`ts_rewrite(tsquery, text)` is 100 a row, its
three-argument form 1), and the expression's nodes are typed as
PostgreSQL types them. A cast through text I/O (`c::tsquery`) costs its
output and input functions, a cast to the same or a binary-coercible type
nothing, and an argument cast to its parameter's type its cast function.
Calls with an untyped literal argument (`lpad(c, 6, 'x')`) and calls
over other types (`numnode(c::tsquery)`) are priced too.

#### Fixed

- `secantus-pgplan`: `expr_side` types its nodes (`ExprSide::ty`) and
  takes the resolved overload's `procost`
  (`funcsig::call_overload`, `sort_input::builtin_overload_procost`, read
  by oid from `pg_regprocedure.tsv` and `pg15_function_defs.tsv`).
- Fixes RP-423 in part (tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a call whose overloads differ in cost]):
  a comparison or arithmetic over a type other than an integer or a string
  is still unpriced, and stays open under RP-423.
- Filed RP-1781 (a tsquery constant prints as written in EXPLAIN), RP-1782
  (`length(tsvector)` prints its argument cast to text) and RP-1783
  (planning a cast to tsquery sends the empty-query NOTICE).
