### The PostgreSQL server's planner port begins: the optimizer's data model, behind a switch

The Rust PostgreSQL server is starting to port PostgreSQL 15's optimizer
(`tasks/plan-pg-planner-port.md`): Paths built and costed as
`allpaths.c` / `costsize.c` build them, the cheapest kept by `add_path`, and
the Plan `create_plan` makes of it both executed and printed by EXPLAIN.
Nothing is routed to it yet, so no query plans or EXPLAIN output change.

#### Added

- `secantus-pgplan`'s `optimizer` module: `PlannerInfo`, `RelOptInfo`,
  `RestrictInfo`, equivalence classes, path keys, `Path` and `Plan` after
  `pathnodes.h`; the `PlannerCatalog` trait the server answers
  `get_relation_info` through; and the `SECANTUS_PG_PLANNER` switch
  (`old`, the default, `auto`, `new`, `diff`) with the predicate that says
  which single-table SELECTs the first slice takes.

#### Changed

- The model of a WHERE as the conjunction of clauses the planner estimates
  (`WhereClause`, the `canonicalize_qual` treatment of `OR`, the clause cost
  counts) moves from `secantus-pg` to `secantus-pgplan`'s
  `optimizer::clausesel`, so the existing planner and the port read a WHERE
  through one model. No behaviour change.
