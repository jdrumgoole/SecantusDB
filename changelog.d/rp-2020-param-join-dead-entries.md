### A parameterized Nested Loop's inner index scan marks the dead entries it meets

A join run as a Nested Loop into an index scan parameterized by the outer
row (`Index Cond: (a = e.a)`) now marks the dead index entries each run of
that scan meets, as PostgreSQL 15's `kill_prior_tuple` / `_bt_killitems`
do, so a later index-only scan fetches no more heap tuples than
PostgreSQL's would.

#### Fixed

- After `update k set b = 'z' where a = 3`, `select k.b from e join k on
  e.a = k.a where e.a in (3, 4)` left the old version's `k_pkey` entry
  unmarked, and `explain analyze select a from k where a = 3` printed
  `Heap Fetches: 2` where PostgreSQL prints 1. The same holds under an
  aggregate (an Index Only Scan inner) and for a LEFT join, whose WHERE
  over the preserved side filters the outer scan.

Fixes RP-2020 (tests/backlog/test_rp_explain_costs.py::test_a_parameterized_join_marks_the_dead_entries_it_meets)
