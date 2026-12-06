### A FULL or LEFT join to a joined pair with a filter in its ON returns PostgreSQL's row order

`secantusd-pg` now plans `t5 z FULL JOIN (u1 x JOIN t4 y ON x.b = y.b) ON
z.b = x.a AND z.a > 0` the way PostgreSQL 15 does: a Hash Full Join that
hashes the Merge Join of `x` and `y`. Its rows come out in PostgreSQL's
order. A join filter does not stop the three-table join search any more.

#### Fixed

- The three-table join search declined a FULL join whose ON held a
  conjunct besides its equality, and the general search then hashed a
  different pair, so the hash table held the pair's rows in another order.
  The search now weighs such a join as a hash full join only, because a
  merge full join cannot apply the filter (`select_mergejoin_clauses`). An
  ON reading either of the pair's tables is accepted over a FULL join, and
  over a LEFT join of a table to the pair: each joins the pair whole.
- Fixes RP-1762
  (`tests/backlog/test_rp_chain_order_large.py::test_a_full_join_to_a_pair_with_an_on_filter_returns_rows_in_postgres_order`,
  `test_a_join_to_a_pair_with_an_on_filter_returns_rows_in_postgres_order`).
  Files RP-2101 (the same join over tables whose hash table splits into
  batches), RP-2102 (a lower FULL join with an ON filter that an inner join
  above reduces to a LEFT one), RP-2103 (an inner join, or a LEFT join
  preserving the pair, whose ON reads all three tables) and RP-2105 (a
  LIMIT over the filtered FULL join).
