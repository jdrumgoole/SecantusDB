### A built-in FROM function's scan is priced, and its Filter drawn

`explain select * from unnest(array[1,2]) u where u = 2` printed `Function
Scan on unnest u (cost=0.00..0.00 rows=0 width=0)` with no Filter; PostgreSQL
15.20 prints `(cost=0.00..0.03 rows=1 width=4)` and `Filter: (u = 2)`. The
same held for `jsonb_array_elements`, `json_each`, `regexp_split_to_table` and
the other built-in set-returning functions answered while planning.

#### Fixed

- A built-in set-returning function in FROM is priced as PostgreSQL prices
  it: its cost, its rows (an array's length for `unnest`, else the
  function's declared rows) and its result columns' widths, with its WHERE
  drawn as the scan's Filter.
- A Filter over a function scan, a series or a CTE Scan prices a cast, an
  integer compared with a float constant, and BETWEEN as PostgreSQL does.

Fixes RP-2137
(`tests/backlog/test_rp_found_rp303.py::test_a_function_answered_at_plan_time_draws_its_filter`,
`tests/backlog/test_rp_builtin_function_scan.py`).
