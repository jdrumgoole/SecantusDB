### The Rust PostgreSQL server: EXPLAIN pulls up a view read alone

`EXPLAIN` of a SELECT that reads one view, such as `select 1 from kv`
where `kv` is `select * from k`, now draws PostgreSQL 15.20's plan: `Seq
Scan on k (cost=0.00..15.00 rows=1000 width=4)`. Before, it drew an
unpriced `Subquery Scan on kv` over the table. PostgreSQL's rewriter makes
the view the subquery its definition is, and `pull_up_subqueries` merges
it. This server now does the same, using the pull-up it already made for a
FROM subquery. A view over a view pulls up from the inside out. A WHERE on
the view reaches the table's index (`select 1 from kv where a = 3` is an
`Index Only Scan using k_pkey`).

A `*` over a subquery's column list now pulls up too, so `select * from
kv` works. A view is stored as that list (`SELECT k.a, k.b FROM k`).

#### Fixed

- `secantus-pgplan` `subquery_pullup`: a view read alone is planned as its
  definition's FROM subquery and merged into the statement, under the same
  conditions that `pull_up_simple_subquery` sets for a written one. These
  views are left as written:
  - a `security_barrier` view (RP-1704);
  - a view with a column alias list or `ONLY`;
  - a view whose name a WITH could shadow;
  - any view while row-level security is in force;
  - any view under ANALYZE.
- `secantus-pgplan` `subquery_pullup`: `*` and `s.*` over a FROM
  subquery's column list expand to that list (`ExpandColumnRefStar`) before
  the subquery is merged.

Two gaps found while working this are filed, open:
- RP-2095: after a pull-up, the keys and VERBOSE outputs print without
  their prefix (`useprefix`).
- RP-2096: a subquery under a WHERE sublink is not pulled up.

Fixes RP-1750 (`tests/backlog/test_rp_target_initplans.py::test_a_view_read_for_a_constant_is_pulled_up`).
Fixes RP-2043 (`tests/backlog/test_rp_explain_costs.py::test_plan[a view read alone is its table]`, `tests/backlog/test_rp_explain_costs.py::test_plan[a view over a view read alone is its table]`).
