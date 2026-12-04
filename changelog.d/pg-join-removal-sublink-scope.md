### Rust PG server: a subquery's own column no longer keeps a removable LEFT JOIN

PostgreSQL removes a LEFT JOIN whose inner table is unique on its ON's
columns and read nowhere else. The Rust PostgreSQL server checked "read
nowhere else" over the whole statement at once, so a subquery's own column
counted as a read of the joined table when the two shared a column name:
`select e.b from e left join k on e.a = k.a where e.a in (select a from s)`
kept the join to `k` because `s` has an `a`, and EXPLAIN printed a Hash Left
Join with the sublink as a filter where PostgreSQL 15 removes the join and
plans a Hash Semi Join of `e` and `s`.

The check now resolves each column reference in a sublink, a FROM subquery
or a CTE against that subquery's own FROM first, as PostgreSQL's
`transformColumnRef` does, so only a reference that reaches the joined
table counts.

#### Fixed

- `secantus-pgplan` (`join_removal.rs`): a column a subquery's own FROM
  resolves -- a bare name one of its relations shows, a name qualified by
  one of its relations, a `*` -- no longer reads a LEFT JOIN's inner
  relation, so the join is removed as PostgreSQL removes it. A reference
  this cannot place still keeps the join.

Fixes RP-1339 (tests/backlog/test_rp_explain_costs.py::test_plan[an in sublink over a removable left join is a semi join], crates/secantus-pgplan/src/join_removal.rs::a_subquerys_own_column_does_not_read_the_inner_relation)
