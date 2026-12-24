### Rust PG server: two `char(n)` bounds alike but for their blanks are estimated apart

`c >= 'x19  '` and `c >= 'x19'` over a `char(n)` column compare alike, but
PostgreSQL's planner keeps them as two clauses, each estimated from its own
datum. The Rust PostgreSQL server held both as the trimmed key, so an OR of
the two had one of them taken out as a duplicate, and EXPLAIN priced it as
`rows=613` where PostgreSQL 15.20 prints `rows=676`.

#### Fixed

- A `char(n)` range bound carries its datum as written beside its lowered
  comparison, and the estimator reads it back, so `(c >= 'x19  ' and b <
  1000) or (c >= 'x19' and b > 1500)` is `(cost=0.00..51.00 rows=676)` as
  on 15.20. Fixes RP-1589
  (`tests/backlog/test_rp_found_rp1313.py::test_two_bounds_alike_but_for_their_blanks`).
