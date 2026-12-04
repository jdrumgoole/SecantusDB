### Rust PG server: EXPLAIN of a GROUP BY ordered by its keys weighs a GroupAggregate over a Sort

Under an ORDER BY of its group keys, EXPLAIN drew every grouping of one
table as a Sort over a HashAggregate and printed zeros for every cost.
PostgreSQL also weighs a GroupAggregate over a Sort by the group keys,
with the ORDER BY's keys first, and keeps it when it costs no more once
the hashed plan has paid for its own Sort. For `select e.b, e.a % 3,
count(*) from e group by e.b, e.a % 3 order by 2, 1` over 1000 analysed
rows, the two plans end at the same cost, 89.83, and PostgreSQL keeps the
GroupAggregate because it starts sooner. EXPLAIN now draws and prices
whichever plan PostgreSQL 15.20 keeps.

#### Fixed

- EXPLAIN of a grouping by counts over one table, under an ORDER BY of
  group keys and with no LIMIT, prices both plans. It draws a
  `GroupAggregate` over a `Sort` where PostgreSQL keeps that plan, with
  the Group Key and Sort Key in the ORDER BY's order, its directions on the
  Sort, and computed keys in parentheses. Otherwise it prices the `Sort`
  over the `HashAggregate`. Two plans of the same order that tie on total
  cost go to the one with the cheaper startup, as in `add_path`.
- EXPLAIN VERBOSE of that GroupAggregate prints each node's `Output`, and
  the scan under the Sort returns only the columns the grouping reads.
- A HashAggregate under such an ORDER BY lists its Group Key with the
  ORDER BY's keys first (`preprocess_groupclause`): `Group Key: (a % 3), b`.
- Fixes RP-1162
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by of a column and a computed key ordered by both]`).
- A one-row grouping under an ORDER BY of its key is a GroupAggregate
  over a Sort, priced. Part of RP-1165
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by of one row ordered by its key sorts below a group aggregate]`).

#### Known gaps

- Filed RP-1987: tied rows under an ORDER BY that covers only some of the
  group keys come back in the HashAggregate's order
  (`tests/backlog/test_rp_found_rp1162.py::test_an_order_by_prefix_of_the_group_keys_orders_the_rest`).
- Filed RP-1988: a LIMIT over such a plan is still unpriced
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a limit over a sort above a hash aggregate is priced]`).
