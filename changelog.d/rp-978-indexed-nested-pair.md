### Rust PG server: EXPLAIN prices a LEFT join to a nested pair keyed on an indexed column

`s LEFT JOIN (e JOIN k ON k.a = e.a) ON s.a = k.a`, with a primary key on
`k.a`, printed zero costs: the pair can be read in the index's order or
probed by `s.a`, and neither was weighed. It is now searched as PostgreSQL
searches it, the pair's whole list of paths first, then the LEFT join over
each of them. EXPLAIN prices a hash join over the pair, or, when `s` has only
a row or two, a nested loop into the pair with `k` probed by each row of `s`.
The executor asks the same search, so that nested loop's rows come back in
`s`'s order. The other plans the search can pick still print zero costs.

#### Fixed

- `EXPLAIN` of such a join prints PostgreSQL 15.20's plan and costs where it
  is one of those two. The nested loop prints its `Output` under `VERBOSE`
  and returns its rows in PostgreSQL's order.
- A merge join input priced as an index-only scan is drawn as an Index Only
  Scan, not an Index Scan.
- A merge join that reads a side through its key's index counts the keys'
  NULLs when it estimates its matching rows.

Fixes RP-978, in part (tests/backlog/test_rp_explain_costs.py::test_plan[a nested join keyed on an indexed column under a left join], tests/backlog/test_rp_explain_costs.py::test_plan[a left join loops into a pair probed by its key])
Fixes RP-1299 (tests/backlog/test_rp_explain_costs.py::test_plan[a two-table merge join reads an index-only side], tests/backlog/test_rp_explain_costs.py::test_plan[a presorted merge join input is read index-only], tests/backlog/test_rp_explain_costs.py::test_plan[a merge under a left join's hash reads an index-only side])
Fixes RP-1483 (tests/backlog/test_rp_explain_costs.py::test_plan[a presorted merge join counts its keys' nulls])
