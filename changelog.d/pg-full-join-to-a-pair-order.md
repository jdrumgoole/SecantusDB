### Rust PG server: a FULL join of a table to a joined pair returns its rows in PostgreSQL's order

`select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b) on
z.b = x.a` (over tables never analysed) returned the same 536,908 rows as
PostgreSQL 15.20 in a different order. PostgreSQL hashes the Merge Join of `x`
and `y` under a Hash Full Join, and that hash table splits into batches as it
grows, so each batch's unmatched pair rows come out after that batch's probes.
The three-table search, which models that table, only took a chain written
with the pair first. This shape went to the general search instead, which
hashed `y` and gave the FULL step no tuple layout. Its table never split, so
every unmatched row came last.

A FULL join whose first side is a table and whose second is an inner join of
two tables is now searched as the chain `(x JOIN y) FULL JOIN z`, as a LEFT
join of the same shape already was. The table written first stays the join's
first side. PostgreSQL weighs that side as the outer one first and keeps it
when the two sides cost the same (`make_join_rel` puts a `reversed` pair back
in written order). Because of this, a Merge Full Join that costs the same
either way round gives different row orders for its two written forms, as it
does in PostgreSQL.

#### Fixed

- `secantus-pg`: `right_chain` also rewrites `z FULL JOIN (x JOIN y)`, and
  `three_table_plan` keeps `z` as the FULL join's first side.

Fixes RP-1333 (tests/backlog/test_rp_chain_order_large.py::test_a_full_chain_over_a_batched_pair_returns_rows_in_postgres_order, tests/backlog/test_rp_chain_order_large.py::test_a_full_join_to_a_pair_returns_rows_in_postgres_order).

Filed RP-1761: a LIMIT over a FULL join of a table and a pair returns other
rows (PostgreSQL starts from a nested-loop pair). Filed RP-1762: a FULL join
of a table and a pair whose ON holds a filter returns its rows in another
order.
