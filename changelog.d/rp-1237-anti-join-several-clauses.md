### Rust PG server: a LEFT join on several hash clauses whose WHERE keeps only its unmatched rows is a priced anti join

`EXPLAIN` of `select * from e left join e e2 on e.a = e2.a and e.b = e2.b
where e2.b is null` printed PostgreSQL's `Hash Anti Join` shape with every
cost zero. It now prints PostgreSQL 15's costs and rows.

#### Fixed

- The anti join that `reduce_outer_joins` makes of a LEFT join is priced
  over any number of hash clauses up to the three a join prices. As
  `compute_semi_anti_join_factors` does, the anti join's selectivity
  multiplies each clause's `eqjoinsel_semi`, and the inner selectivity
  multiplies each clause's `eqjoinsel_inner`. As `cost_hashjoin` does,
  every clause is charged per built and per probed row, and the bucket
  size is the smallest of the clauses' `estimate_hash_bucket_stats`.
- A clause whose keys both have most-common-values lists (a `text` column
  of ten values, say) was left unpriced, even on its own. It is now priced
  through `eqjoinsel_semi`'s comparison of the two lists, as semi joins
  already were.

Fixes RP-1237 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join on two hash clauses whose where tests one is null is an anti join])

#### Filed

- RP-1859: the same anti join is still unpriced where a key is a B-tree's
  (`e left join k on e.a = k.a and e.b = k.b where k.b is null`).
