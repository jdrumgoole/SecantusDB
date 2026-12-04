### Rust PG server: EXPLAIN raises a subquery's missing relation as PostgreSQL does

`explain select * from e where a in (select a from nosuch)` printed a
`Seq Scan` with a `Filter` over the subquery, where PostgreSQL raises
`relation "nosuch" does not exist` (42P01) at parse analysis, before
anything is planned. The statement itself, unexplained, was already
refused. EXPLAIN now analyses every subquery in the statement as running
it does, so an `IN`, `EXISTS`, scalar or nested subquery, a correlated
one, one in the select list and one in an `UPDATE`'s `WHERE` all raise
the relation or column they cannot resolve.

#### Fixed

- `secantus-pgplan`: `EXPLAIN` resolves the explained statement's
  sublinks with the execution path's resolver (`resolve_sublinks`), under
  analysis only and with a runner that runs nothing, and raises the
  parse-analysis error it finds. An error the EXPLAIN planner raises
  itself in parse analysis stands first. Fixes RP-1306
  (`tests/backlog/test_rp_found_rp411.py::test_explain_of_a_subquery_over_a_missing_relation`,
  `tests/backlog/test_rp_found_rp411.py::test_explain_resolves_every_sublink_as_parse_analysis_does`).
