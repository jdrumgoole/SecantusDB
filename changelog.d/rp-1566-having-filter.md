### EXPLAIN prints a HAVING as its aggregate's Filter, priced

The Rust PostgreSQL server's EXPLAIN now draws a HAVING clause the way
PostgreSQL does: as the `Filter` of the Aggregate or HashAggregate, after
its `Group Key`. It is priced as `cost_agg` prices it, with the qual cost
per group and the operators' default selectivity over the groups.

#### Fixed

- A HAVING printed no `Filter`, and the aggregate under it was unpriced.
  Over no FROM, `select 1 having count(*) > 0` and `having false` read the
  Aggregate through a `Subquery Scan on *grp*`; the Aggregate now reads
  the statement's `Result` straight. A HAVING with no aggregate in it also
  gates that Result's `One-Time Filter`.
- A grouped statement's HAVING conjunct with no aggregate in it, over
  group keys only, is now moved into the WHERE before planning, as
  `subquery_planner` moves it. The scan applies it, so it can use an
  index: `group by k.a having k.a = 5` is a GroupAggregate over an Index
  Only Scan, as on PostgreSQL. The answer is the same.
- A comparison of a `numeric` column with an exact constant is estimated
  as the one clause it is to PostgreSQL, not as the arms its two storage
  forms lower it to, which no estimate read. `select x from t group by x
  having x > 0 intersect select 1.000` (and its `where x > 0` spelling)
  now returns the constant's `1.000`, as PostgreSQL does.

Fixes RP-1566 (tests/backlog/test_rp_explain_costs.py::test_plan[a having prints its filter], tests/backlog/test_rp_explain_costs.py::test_plan[a grouped having prints its filter], tests/backlog/test_rp_found_rp303.py::test_a_from_less_having_is_the_aggregates_filter)
