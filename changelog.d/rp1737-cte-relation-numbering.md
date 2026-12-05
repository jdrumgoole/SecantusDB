### Rust PG server: EXPLAIN names a CTE's relations after the query's own

A materialized CTE's plan is drawn as the InitPlan `CTE c`, and a table
it scans that the query scans too printed under the same name as the
query's: `Seq Scan on k` twice, with the CTE's Sort Key `k.b` reading as
though it were the query's. PostgreSQL names every relation of the final
range table uniquely (`select_rtable_names_for_explain`), the query's
own first and each CTE's after, so the CTE's is `Seq Scan on k k_1` with
`Sort Key: k_1.b`.

#### Fixed

- A relation in a CTE's plan whose name the query's own scans already
  use is numbered `_1`, `_2`, ... as `set_rtable_names` numbers it (two
  CTEs over the query's `k` are `k_1` and `k_2`; an alias `kk` becomes
  `kk_1`), and every column the CTE's plan qualifies by it follows.
- A WITH inside a CTE is planned before the CTE that holds it, so its
  relations are named first: its `k` is `k_1` and the outer CTE's own
  `k` is `k_2`. A CTE's body reading a CTE the query reads too shows
  `CTE Scan on c c_1`.

Fixes RP-1737 (tests/backlog/test_rp_cte_scan.py::test_a_cte_bodys_relation_is_numbered_after_the_querys, tests/backlog/test_rp_cte_scan.py::test_a_ctes_relations_take_the_next_free_name)

#### Filed

- RP-2053: a semi join over a sublink reading the query's own table or a
  CTE is drawn as `Filter: (...)`.
- RP-2054: a three-way join over two CTE Scans is unpriced.
- RP-2055: EXPLAIN VERBOSE with a CTE prints no Output.
