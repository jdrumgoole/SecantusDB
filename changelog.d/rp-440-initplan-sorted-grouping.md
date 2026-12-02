### Rust PostgreSQL server: EXPLAIN prices a sorted GROUP BY or DISTINCT above an InitPlan's scan

When a WHERE compares a column with an uncorrelated scalar subquery,
`secantusd-pg` now draws and prices the grouping that PostgreSQL 15.20 reads
sorted. Before, it printed zeros, or a HashAggregate where PostgreSQL keeps a
GroupAggregate.

#### Fixed

- A GROUP BY whose input PostgreSQL reads sorted is a GroupAggregate. Over a
  few rows it sits on a Sort by the keys, and over an index scan already in
  their order it reads that scan directly. A key the InitPlan's equality
  fixes (`b = (select 'v3'::text)`) is no pathkey. Neither is one a WHERE
  constant fixes. Where every key is fixed, the GroupAggregate is straight
  over the scan with no Sort, and where some keys are fixed the Sort is by
  the others. Over a table without an index, such a key used to be priced
  as a HashAggregate.
- A SELECT DISTINCT above an InitPlan's scan is a Unique over a Sort, or
  over an index scan in the columns' order, where that is cheaper than
  hashing. A column the InitPlan's equality fixes leaves a Unique straight
  over the scan.
- Fixes RP-440 in part
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by an initplan's equality fixes is a groupaggregate]`,
  `test_plan[a group by over one initplan row is a sorted groupaggregate]`,
  `test_plan[a distinct above an initplan's scan in index order is a unique]`,
  and six neighbouring scenarios marked `RP-440:fixed`). What is left of
  RP-440 is a DISTINCT of several columns, a key the primary key
  determines, a subquery with a FROM and an aggregate argument with a
  function call, each with its gap test.
