### Rust PG server: EXPLAIN prices a LIMIT over a two-table join

`EXPLAIN` of a two-table join under a LIMIT with no ORDER BY (`select * from
e join e e2 on e.b = e2.b limit 5`) printed an unpriced Limit over the join
drawn as it would be with no LIMIT. It now prints PostgreSQL 15's plan and
costs. The LIMIT's fraction of each path is weighed: each direction's merge
join, its nested loop (the inner plain or materialised) and its hash join,
as `add_paths_to_joinrel` builds them. The plan is the one the Limit reads
least of (`get_cheapest_fractional_path`), usually a Nested Loop over a
Materialize, since it returns its first rows at once. The Join Filter
lists the ON's other conjuncts before its equalities unless those cost more
(`build_joinrel_restrictlist`, `order_qual_clauses`). This covers inner and
LEFT joins, a column or an expression key, a narrow select list, tables
analysed or never analysed, a LIMIT past an OFFSET, and a LIMIT 0, which
PostgreSQL plans for one row. A LIMIT near the join's rows keeps the hash
join. An OFFSET with no LIMIT, which reads the whole join, is now priced
too.

#### Fixed

- Fixes RP-1375 (tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a join on an expression key is a nested loop], tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a join on a column key is priced])
- A two-table join under a LIMIT over a side read through a bitmap scan
  is priced too. Fixes RP-1954 in part (tests/backlog/test_rp_explain_costs.py::test_plan[a join under a limit over a bitmap side])
- Fixes RP-1998 (tests/backlog/test_rp_explain_costs.py::test_plan[an offset with no limit over a join])
- Filed RP-1997: four shapes still unpriced under a LIMIT (a key a B-tree
  leads with, a FULL join, join filters of different costs, a LEFT join's
  `IS NULL` filter).
