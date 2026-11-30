### Rust PG server: EXPLAIN prints a USING join's Hash Cond, and a WHERE on its merged column

PostgreSQL's parse analysis rewrites a USING (or NATURAL) join into an ON
join. The join's quals become each side's column equal
(`transformJoinUsingClause`). Each merged column becomes the left side's
column, the right side's under a RIGHT join, or `COALESCE` of both under
a FULL join (`buildMergedJoinVar`). EXPLAIN prints those planned quals.
This server worked out EXPLAIN's join text from the statement as written.
It found no ON there and printed no `Hash Cond`. It could not resolve a
bare merged column, so a WHERE that named one printed no `Filter` at all.
EXPLAIN now rewrites a USING or NATURAL join over tables and unaliased
joins as parse analysis does before it prints the join's quals, WHERE,
GROUP BY and ORDER BY. The plan itself is unchanged.

#### Fixed

- `explain (costs off) select e.b, k.b from e left join k using (b)`
  prints `Hash Cond: (e.b = k.b)` under `Hash Left Join`. A multi-column
  or NATURAL join prints `((e.a = k.a) AND (e.b = k.b))`, and a join over
  a FULL USING join prints `(COALESCE(e.a, k.a) = m.a)`.
- `... from e full join k using (a) where a > 0` prints `Filter:
  (COALESCE(e.a, k.a) > 0)` on the `Hash Full Join`. `... from e left join
  k using (a) where a > 5` prints `Filter: (a > 5)` on `e`'s scan, where
  it runs. Before, neither printed anything.
- An ORDER BY over a merged column prints its Sort Key as the column it
  reads: `e.a` for an inner join, `(COALESCE(e.a, k.a))` for a FULL one,
  and `k.a` for `select k.a ... order by a`.

Fixes RP-1167 (tests/backlog/test_rp_explain_costs.py::test_plan[a using join prints its hash cond], tests/backlog/test_rp_explain_costs.py::test_plan[a full using join prints its hash cond and its merged column's filter])

#### Filed

- RP-1337: a USING join is planned unlike the same join written with ON.
  The cases are a RIGHT join's sides, the join order beside a one-side
  WHERE, a merged column's constant reaching both sides, and a filtered
  subquery side left un-pulled-up
  (tests/backlog/test_rp_explain_costs.py::test_plan[a right using join hashes its preserved side as its on form does]
  and three more).
- RP-1338: a FULL join's merged column, or a `COALESCE` of its two sides'
  columns, prints as a joined-row key in `Group Key`
  (tests/backlog/test_rp_explain_costs.py::test_plan[a full using join's merged group key prints its coalesce],
  tests/backlog/test_rp_explain_costs.py::test_plan[a coalesce group key over a full join prints its columns]).
- RP-1339: an IN sublink over a LEFT JOIN that can be removed is not
  pulled up into a semi join
  (tests/backlog/test_rp_explain_costs.py::test_plan[an in sublink over a removable left join is a semi join]).
- RP-1344: during concurrent pg-batch gates, WiredTiger panics on its
  log server and in checkpoint, and the server aborts before it can
  print the panic's message.
