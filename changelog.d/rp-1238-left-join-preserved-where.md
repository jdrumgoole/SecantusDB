### Rust PG server: a LEFT join's WHERE over its preserved side alone is priced

`EXPLAIN` of a LEFT join whose WHERE restricts only its preserved side --
`e left join e e2 on e.a = e2.a where e.b is null`, `where e.b = 'v1'`,
`where e.b is not null`, with a join filter, an expression key or an
expression comparison beside it -- printed the right shape with every cost
zero. Such a conjunct is the preserved relation's restriction, run in its
scan below a join it leaves outer, so the join is now priced as PostgreSQL
15.20 prices it, a `Hash Right Join` hashing the preserved side where its
scan is the smaller.

#### Fixed

- Fixes RP-1238 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join whose where tests its preserved side is null is priced]), with the regression scenarios beside it.
- Files RP-1364: a side's WHERE test of its own join key `IS NULL` is still unpriced; RP-1317 gains the case of a null test cutting the preserved side before an index of the nullable one.
