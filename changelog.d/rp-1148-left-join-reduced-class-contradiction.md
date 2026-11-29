### A LEFT JOIN made inner by its WHERE explains as the empty Result when its class holds two constants

PostgreSQL's `reduce_outer_joins` makes a LEFT JOIN inner when a strict
WHERE conjunct proves its nullable side non-NULL, before the equivalence
classes are built. `explain (costs off) select * from e left join k on e.a
= k.a where e.a = 3 and k.a = 4` therefore has one class holding `3` and
`4`, and PostgreSQL plans it as `Result` with `One-Time Filter: false`. The
Rust PostgreSQL server judged the join as written, refused the outer join,
and printed a Hash Join of two filtered scans. It now reads the join kinds
as `reduce_outer_joins` leaves them, so the reduced join's ON joins the
classes as an inner join's does. A LEFT JOIN its WHERE does not reduce is
still left out of the classes.

#### Fixed

- Fixes RP-1148 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join a strict where makes inner with its class fixed to two constants]); the reduced and unreduced cases are pinned by `join_const_contradiction_reads_the_reduced_join` in `crates/secantus-pgplan/src/tests.rs`.
