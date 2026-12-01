### Rust PG server: EXPLAIN of a plan with a CTE Scan qualifies its Sort and Group Keys, and filters the scan by an outer join's ON

A CTE PostgreSQL does not inline is a range table entry of the plan, and
its body's relations follow it there, so `show_sort_group_keys` prefixes
every key of the plan (`useprefix`: more than one entry). EXPLAIN printed
them bare: `with c as materialized (select * from k) select * from c
order by a` was `Sort Key: a` for PostgreSQL's `Sort Key: c.a`, and a Sort
in the CTE's own plan `Sort Key: b, a` for `Sort Key: k.b, k.a`. A
computed key over the scan printed the executor's name for it
(`__order0`) and one by an output name that name (`z`); they are now
`((c.a + 1))` and the column read, `c.a`. A `Group Key` and a window's
Sort are prefixed the same way, in the statement and in each CTE's plan,
by the alias a scan goes by.

An outer join's ON conjunct that reads only its nullable side, a CTE
Scan, was printed nowhere: `e left join c x on x.a = e.a and x.a > 0`
drew `CTE Scan on c x` alone. It is now that scan's `Filter: (a > 0)`,
where PostgreSQL's `distribute_qual_to_rels` runs it, as it already was
for a table's scan (RP-395).

Every answer was measured on a private PostgreSQL 15.20 cluster.

#### Fixed

- EXPLAIN prefixes each Sort Key and Group Key of a plan that holds a CTE
  PostgreSQL does not inline, and prints an outer join's nullable-side ON
  conjunct as the Filter of the CTE Scan it reads.
  Fixes RP-1331 (tests/backlog/test_rp_cte_scan.py::test_a_sort_over_a_cte_scan_qualifies_its_key, tests/backlog/test_rp_cte_scan.py::test_a_sort_in_a_cte_qualifies_its_key, tests/backlog/test_rp_cte_scan.py::test_an_on_conjunct_over_a_cte_alone_filters_its_scan, tests/backlog/test_rp_cte_scan.py::test_a_plan_with_a_cte_qualifies_its_sort_and_group_keys, tests/backlog/test_rp_cte_scan.py::test_each_nullable_side_conjunct_over_a_cte_filters_its_scan)

#### Known gaps

- A key in a CTE's plan over a relation the query reads too is prefixed
  `k`, where PostgreSQL numbers the CTE's `k_1` (RP-1737).
