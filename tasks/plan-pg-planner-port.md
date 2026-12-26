# Plan: the PostgreSQL planner as one port (D1, families 1 to 5)

**Decided (Joe, 2026-12-20, `plan-final.md` D1):** `secantus-pgplan` builds
paths and costs as PostgreSQL 15's `allpaths.c`, `joinpath.c`,
`joinrels.c`, `costsize.c`, `pathkeys.c` and `equivclass.c` do, and EXPLAIN
prints the plan that was chosen. This replaces per-shape fixes: from
2026-11-25 to 12-06 those closed 318 items and filed 623.

Read the `rust-pg-server` skill before any slice. PostgreSQL 15.20 on port
5415 is the reference, as is a private 15.x cluster for anything that needs
DDL (`private-pg15-reference-cluster`). The source to port is
PostgreSQL's `REL_15_STABLE` `src/backend/optimizer/`.

## What is there today (surveyed 2026-12-20)

The map is from a read of `SecantusDB-final-p0` at `3e8198d88`.

- **No Path or Plan layer.** The planner's output is `Statement`
  (`secantus-pgplan/src/lib.rs`): a semantic description whose WHERE is
  lowered to an MQL filter plus a residual expression. General joins are
  `joins::JoinRows { tree: JoinNode }`, the written order and kind with no
  method and no cost.
  - The executor (`secantus-pg` `execute_statement`, `join_rows`,
    `join_rows_core`) runs every join the same way: hash the right side on
    the equalities, loop the left, and test ON on each pair. It also has a
    streamed variant and a grace/spill variant.
  - Scans go through the storage layer's index router, not a cost model.
- **EXPLAIN is a second planner.** The `Statement::Explain` arm (about 3,800
  lines of `secantus-pg/src/lib.rs`) builds a PostgreSQL-shaped `PlanNode`
  skeleton (`explain.rs` `plan_tree`).
  - It then patches the skeleton by shape: `apply_join_pick`,
    `price_hash_join`, `price_merge_join`, `price_nest_loop`,
    `draw_class_join` and others.
  - About 60 pre-rendered side channels on `ExplainOptions` feed it.
  - Several rewrites exist only for EXPLAIN: `join_removal`,
    `sublink_join`, `initplan`, `subquery_pullup` and `dml_pullup`.
- **Real path comparison exists, but only inside recognised shapes.**
  `joincost.rs` already ports `add_path` (fuzzy cost compare, pathkeys,
  `req_outer`, rows), Memoize, Material and Limit. It is reached only for:
  - two plain tables;
  - three-table chains of column equalities (`join_search.rs`);
  - four- to eight-table chains on one integer equality (`join_order.rs`,
    `standard_join_search`'s DP).

  Anything else runs as written and is drawn unpriced.
- **The executor reproduces the chosen plan's row order** by permuting its
  inputs (`order_general_join_inputs`, `reorder_join_inputs`,
  `hash_table_order`) rather than by running that plan.
- **No general PathKeys or EquivalenceClasses.** Pieces exist:
  - `JoinEc` / `EcPlan`;
  - the classes in `join_order.rs`;
  - `expr_class_constant`;
  - per-path `keyed` / `ordered` flags.
- **Statistics are good.** There is ANALYZE into `__sql_relstats__` and
  `pg_statistic`. `colstats.rs` ports `eq_sel`, `ineq_sel`, `in_sel`,
  `null_sel`, `pattern_sel` and `clauselist`. `joincost.rs` ports
  `eqjoinsel_*`, `mergejoinscansel` and `estimate_hash_bucket_stats`.
  `array_selfuncs.rs` ports `arraycontsel`.
  - The survey found no costing that reads extended statistics (not
    certain).
  - `planner_table_*` returns `None` for a table whose statistics came from
    a VACUUM or from an ANALYZE over a partial sample; such tables are
    unmodelled today.
- **Size.** The modules that choose or draw plans are about 92,000 lines:

  | module | lines |
  | --- | --- |
  | `scan_estimate.rs` | 18,000 |
  | `ruleutils.rs` | 12,000 |
  | `explain.rs` | 10,600 |
  | `joins.rs` | 8,000 |
  | `joincost.rs` | 5,300 |
  | `join_analyze.rs` | 4,200 |
  | `join_order.rs` | 3,200 |
  | `join_search.rs` | 3,200 |
  | the sublink, pullup and removal modules | about 13,000 |

- **The regression net:**
  - `tests/backlog/test_rp_explain_costs.py`: about 2,133 scenarios against
    PostgreSQL 15.
  - `test_rp_explain_join_json.py` and `test_rp_explain_bounds.py`.
  - (Not `tests/test_sql_explain.py`, which drives the deprecated Python
    SQL layer, nor `tests/test_explain_shapes.py`, which is MongoDB's.)
  - The 640 `pg_corpora` files (`tests/test_rust_pg_corpora.py`). Few of
    them EXPLAIN, but the join corpora pin row order, which a planner
    change moves.

## The design

PostgreSQL's pipeline is `subquery_planner` → `grouping_planner` →
`query_planner` → `make_one_rel` → `create_plan`, then the executor runs the
`Plan` and EXPLAIN prints that same `Plan`. The port keeps that shape.

1. **`PlannerInfo`, `RelOptInfo`, `RestrictInfo` and `Path`** in
   `secantus-pgplan`, from `pathnodes.h`. `Path` is an enum over the 15 path
   kinds this server can run:
   - scans: Seq, Index, IndexOnly, Bitmap, Function, Values, Cte, Subquery;
   - joins: Hash, Merge, NestLoop;
   - Material, Memoize, Sort, IncrementalSort, Agg, Group, Unique, SetOp,
     Limit, LockRows, Append and MergeAppend;
   - ProjectSet, Result and WindowAgg.

   Each path carries `rows`, `startup_cost`, `total_cost`, `pathkeys` and
   `param_info`, as `Path` does. `RestrictInfo` caches its selectivity
   (`clause_selectivity`) and its EC membership.
2. **EquivalenceClasses and PathKeys** from `equivclass.c` and `pathkeys.c`,
   whole: `process_equivalence`, `generate_base_implied_equalities`,
   `generate_join_implied_equalities`, `make_pathkeys_for_sortclauses`,
   `pathkeys_contained_in`, `truncate_useless_pathkeys`. They replace
   `JoinEc`, `EcPlan`, the `join_order.rs` classes and the `keyed` /
   `ordered` flags.
3. **Base relations** from `allpaths.c` `set_base_rel_sizes` /
   `set_base_rel_pathlists`, `indxpath.c`, `costsize.c` and `plancat.c`.
   `costsize.rs` and `colstats.rs` already hold most of the formulas; they
   move under the path builders unchanged. The storage router becomes an
   implementation of the chosen `IndexPath`, not a second chooser: the
   executor scans the index the plan names. Family 5 lives here.
4. **Join search** from `allpaths.c` `make_rel_from_joinlist` /
   `standard_join_search`, `joinrels.c` `join_search_one_level` /
   `make_join_rel` / `join_is_legal` with the `SpecialJoinInfo` rules, and
   `joinpath.c` `add_paths_to_joinrel` (hash, merge, nestloop, Memoize,
   Material). GEQO stays out: PostgreSQL uses it from 12 FROM items, and a
   query that reaches it is refused by name until it is ported.
   `joincost.rs`'s `add_path` and formulas are the start.
5. **`create_plan`** from `createplan.c`: the cheapest path becomes a `Plan`
   tree with `setrefs.c`'s target lists. This is what EXPLAIN prints and
   what the executor runs.
6. **The executor runs the `Plan`:**
   - a Hash Join node builds its hash table on the inner side, batches as
     `nodeHash.c` does, and probes in outer order;
   - Merge Join merges sorted inputs;
   - Nested Loop rescans its inner side, parameterised or not.

   That retires `order_general_join_inputs`, `reorder_join_inputs` and
   `hash_table_order`: rows come out in the plan's order because that plan
   ran. `join_rows` stays as long as a statement shape still plans the old
   way, and goes at the end.
7. **The upper planner** (family 4) from `planner.c` `grouping_planner`:
   - `create_grouping_paths`, `create_distinct_paths`,
     `create_ordered_paths`, `create_limit_path`, `create_window_paths`;
   - `prepunion.c` for set operations;
   - `LockRows` for FOR UPDATE.
8. **Before the join search** (family 2): `prepjointree.c`
   `pull_up_sublinks`, `pull_up_subqueries`, `reduce_outer_joins` and
   `remove_useless_joins`; `subselect.c` for InitPlan, SubPlan and hashed
   SubPlans; `initsplan.c` for qual placement and `SpecialJoinInfo`. These
   then run for execution too, not only for EXPLAIN, so the EXPLAIN-only
   rewrites go.
9. **EXPLAIN prints the `Plan`** (family 3) as `explain.c` does: node by
   node. VERBOSE `Output`, `Sort Key` and quals come from the plan's
   expressions through the existing `ruleutils.rs`; ANALYZE counts come
   from instrumenting the executor's nodes (`instrument.c`'s loops, rows
   and removed counts), not from replaying the statement. The
   `ExplainOptions` side channels and `explain.rs`'s patchers go.

## Migration

One planner at a time per statement, never two answers. A statement is
planned by the new planner when every construct in it is covered, and by
the old path otherwise. Coverage grows by construct, and each slice deletes
the old code for what it took over. D1 rules out building per-shape
patches beside the recognisers; a statement-level switch with a shrinking
old side is how the port reaches the end without breaking `main` between
slices.

- **Measure first, every slice:**
  - `test_rp_explain_costs.py`'s pass count;
  - the backlog verify of families 1 to 5;
  - the corpora's row-order files;
  - the psycopg, sqllogictest and SQLAlchemy gauges, which see row order.
- **A slice lands when it moves no passing scenario to failing**, and
  closes the family items whose gap tests now pass. A scenario that only
  passed because a recogniser drew the right picture over a wrong plan is
  a real regression of the drawing, not of the answer. It is still not
  allowed to land red: the slice fixes it or does not take that construct
  yet.
- **Row order moves** where the old executor emitted a different order
  from the plan PostgreSQL chooses. PostgreSQL's order is the target, and
  each corpus change is checked against PostgreSQL 15, never accepted
  because it is new.

## Slice 0, done (2026-12-20)

`plan-pg-planner-port-items.tsv` lists the 221 planner candidates. Each
entry was read in full and tagged with its family, its kind and the
PostgreSQL 15 function its faithful fix lives in (a `?` marks an
inference).

| family | items | kind | items |
| --- | --- | --- | --- |
| 1 join paths | 55 | choice (the wrong plan is chosen) | 106 |
| 2 sublinks and outer joins | 39 | draw (the plan is right, printed wrong) | 46 |
| 3 what EXPLAIN prints | 43 | cost (a number is wrong) | 39 |
| 4 the upper planner | 36 | rows (row order or result is wrong) | 20 |
| 5 index and base-rel paths | 33 | refuse | 10 |
| X not planner work | 15 | | |

- Almost half are `choice`: the case a cost-compared path search fixes and
  a recogniser cannot.
- The 13 single-table estimate items sit in family 5, the base-rel paths of
  slice 1.
- The X items go to the `fix_one` lanes with families 6 to 11.
- The baseline pass counts are still to record. They need a build, so they
  wait for a free builder (two lanes are running).

## Slices

| # | slice | takes over | closes, roughly |
| --- | --- | --- | --- |
| 0 | inventory: list families 1 to 5's open items exactly, each tagged with the PostgreSQL function its fix needs, and record the baseline pass counts above | nothing | none; this table is corrected from it |
| 1 | `PlannerInfo` / `RelOptInfo` / `RestrictInfo` / `Path`, ECs and PathKeys, base-rel paths for a single table with no join, `create_plan`, EXPLAIN of that `Plan` | single-table SELECT with WHERE, ORDER BY, LIMIT | family 5 and family 3's single-table items |
| 2 | executor nodes for scans, Sort, Limit, Result; the router as an IndexPath's implementation | single-table execution | family 5's ordering items |
| 3 | join search and `add_paths_to_joinrel`, inner joins only; executor Hash / Merge / NestLoop nodes; Memoize and Material | inner joins of any count up to the GEQO threshold | most of family 1 |
| 4 | `SpecialJoinInfo`, `join_is_legal`, outer, semi and anti joins; `reduce_outer_joins`, `pull_up_sublinks`, `remove_useless_joins` | outer joins and sublinks | family 2, rest of family 1 |
| 5 | `subselect.c`: InitPlan, SubPlan, hashed SubPlan; subquery and CTE scans; `pull_up_subqueries` | subqueries and CTEs | family 2's remainder |
| 6 | `grouping_planner`: Agg (hash, sorted, mixed), Group, Unique, DISTINCT, window, set operations, LockRows, ProjectSet | grouped and set-operation queries | family 4 |
| 7 | EXPLAIN ANALYZE from executor instrumentation; VERBOSE from the plan; delete `explain.rs`'s patchers, `scan_estimate.rs`'s pickers, the side channels and the old join executor | everything | family 3's remainder |

Each slice is several PRs, each one gated (`gate_pg.sh`) and measured as
above. Slices 1 and 2 are the foundation, and nothing else starts before
they land. Slices 3 to 6 then go one at a time per lane, in order.

## Slice 1 design (2026-12-20)

Read at `41a00bb5c`; nothing was built for it.

**What routes.** A `Statement::Select` takes the new planner when all of
these hold:
- `sub`, `series` and `join` are all `None`, and `table` is a user table:
  not a catalog, a view, a partitioned or inheritance parent, or a table
  with RLS;
- it has no windows, no DISTINCT, no locking and no WITH TIES;
- it has no casts, and its ORDER BY keys are plain columns;
- it has no `residual`, no InitPlan params, and no volatile conjunct;
- every conjunct prints and `clausesel` estimates it;
- it is top level and not ANALYZE.

**Runtime decline.** `get_relation_info` declines, and the old path runs
(counted), in two cases:
- `planner_table_sized` is `None`, which covers VACUUM and partial-sample
  statistics;
- the table has an index other than a plain-column btree or hash: GIN,
  GiST, BRIN or an expression index.

That covers about 350 non-ANALYZE single-table scenarios of
`test_rp_explain_costs.py` (a heuristic count).

**Where it lives.** `secantus-pgplan/src/optimizer/`, one file per
PostgreSQL file:

| file | contents |
| --- | --- |
| `pathnodes.rs` | `PlannerInfo`, `RelOptInfo`, `RestrictInfo` (cached selectivity and `QualCost`), `EquivalenceClass`, `PathKey`, `Path` (Seq, Index, BitmapHeap, Sort, IncrementalSort, Limit, Result) and `Plan` |
| `plancat.rs` | the `PlannerCatalog` trait |
| `relnode.rs` | building the rel |
| `initsplan.rs` | qual distribution |
| `restrictinfo.rs` | `RestrictInfo` |
| `clausesel.rs` | lifted from secantus-pg |
| `equivclass.rs` | ECs |
| `pathkeys.rs` | PathKeys |
| `allpaths.rs` | base-rel sizes and paths |
| `indxpath.rs` | index and bitmap paths |
| `pathnode.rs` | a generic `add_path` over PathKeys and Relids, `set_cheapest` |
| `planner.rs` | ordered, limit and fractional paths |
| `createplan.rs` | `create_plan` |
| `explain_node.rs` | `ExplainNode` labels and quals |
| `predtest.rs` | moved from secantus-pg, where it is pure |

The cost formulas are reused unchanged and wrapped as `cost_*`:
- costsize.rs: the seq, index and bitmap formulas and `choose_bitmap_and`;
- joincost.rs: `cost_sort`, `cost_incremental_sort` and `limit_choice_of`;
- colstats.rs: the selectivity functions.

`WhereClause`, `where_clauses` and `analyzed_where_with`'s conjunction
logic move into `clausesel.rs`, and the old path calls the moved code, so
the two cannot drift.

**Purity.** pgplan builds an analysed `optimizer::Query` at plan time.
Path building runs at execute time, because statistics change and
`plan_cache` templates must not freeze them. It reads through a trait
that secantus-pg implements over `planner_table_sized`, `cost_indexes`,
`planner_index_relations` and `setting_is`:

```rust
pub trait PlannerCatalog {
    fn relation_info(&self, table: &str) -> Result<RelationInfo, Decline>;
    fn actual_range(&self, table: &str, field: &str) -> Option<(Vec<u8>, Vec<u8>)>; // lazy
    fn settings(&self) -> PlannerSettings;
}
```

**EXPLAIN.** `explain_node.rs` turns the `Plan` into a neutral tree:
- Index Cond in index-column order;
- Filter after `predtest` drops what the index quals imply, ordered by
  `order_qual_clauses`;
- Sort Key, One-Time Filter, and VERBOSE `Output`.

secantus-pg maps that tree onto `PlanNode` with every patch field at its
default, and prints it with the existing renderers. A new
`Statement::ExplainPlanned { query, flags, old }` arm runs before
`Statement::Explain`. A first refactor gives the renderers `RenderFlags`
in place of `ExplainOptions`, so the compiler proves no side channel
reaches a routed tree.

**Execution.** Slice 1 has no new executor nodes (that is slice 2). It
must, though, make the executor's scan follow the routed `Plan`, or EXPLAIN
and row order become two answers again (RP-1120). The plan's scan maps to
the `PricedScan` that `scan_table` → `in_scan_order` already takes, and
`portal_stream`'s `executor_scan` call does the same. SERIALIZABLE lock
granularity stays on the old chooser for now.

**Switch.** `SECANTUS_PG_PLANNER=old|auto|new|diff`:
- `old` is the baseline;
- `new` turns a decline into an error, which counts coverage;
- `diff` plans both, runs the old one, and appends `{sql, old, new}` to a
  JSONL file.

Each diff on the scenarios is sorted into one of three: a regression (old
matched PostgreSQL), a fix (new matches), or both wrong.

| PR | content | size | behaviour |
| --- | --- | --- | --- |
| 1 | types, `PlannerCatalog` and its secantus-pg impl, the `predtest` move, the switch, the `RenderFlags` refactor, the routing predicate (dark) | ~1.5k lines | none |
| 2 | `clausesel` lift (old path moved onto it), `RestrictInfo`, `initsplan`, ECs (constant classes; contradictory constants become a `false` pseudoconstant), PathKeys (`build_index_pathkeys` with DESC / NULLS, `pathkeys_contained_in`, `truncate_useless_pathkeys`) | ~2.5k | none |
| 3 | `allpaths`, `indxpath` (plain, index-only, bitmap And / Or), `add_path`, `set_cheapest`, ordered / limit / fractional paths, `createplan`; `diff` works and the baseline is recorded | ~3k | none |
| 4 | `explain_node`, `ExplainPlanned`, `auto` routes non-ANALYZE EXPLAIN; closes the family 3 and 5 items whose gap tests pass | ~1.5k | EXPLAIN |
| 5 | the executor's scan follows the routed plan; corpora and gauges | ~0.5k | row order |
| 6 | delete the single-relation side channels no unrouted statement reads | negative | none |

**PR 3's baseline (2026-12-20).** `tools/probes/planner_port_baseline.py`
runs the 325 single-table scenarios of `test_rp_explain_costs.py` under
`diff` and compares node lines (quals are PR 4's).

| result | scenarios |
| --- | --- |
| planned, PostgreSQL's plan | 149 (1 of them a fix the old planner misses: RP-1788) |
| planned, both wrong | 2 (RP-2016: a bare boolean column; the lowering loses the bare form) |
| regressions | 0 |
| declined: partial index | 8 (its predicate needs `predtest` over printed quals: PR 4) |
| declined: not a plain table, or unmodelled | 16 |
| not routed (residual, computed column or order, source) | 112 |
| not a SELECT | 38 |

Six mechanisms were missing from the first run, which had 37 regressions,
and are now built:
- the resjunk ORDER BY column's width;
- an OFFSET with no LIMIT is a Limit;
- `work_mem` in the sort cost;
- the false gate from the analysis's constant classes;
- an IN list's NULLs in its cost;
- the relation named as `ExplainTargetRel` names it.

The partial indexes are declined, not planned wrong.

**PR 4 (2026-12-20).** `secantus-pg/src/explain_planned.rs` draws the
port's plan as `PlanNode`s; the old path's `attach_scan_quals`,
`attach_scan_alias` and `attach_verbose` put the analysed clauses on it,
and the old renderers print it. The neutral `explain_node.rs` tree this
plan names is not built: drawing straight onto `PlanNode` keeps one
printer for each clause. A statement whose `ExplainOptions` carry a side
channel the drawing does not draw stays with the old planner
(`undrawn`), as does an EXPLAIN inside another (a barrier view's). With
`auto` the default, `planner_port_baseline.py --full` compares whole
output, `auto` against `old`, on 401 scenarios: 366 unchanged and right,
34 unchanged and wrong, 1 fix (RP-1788's ORDER BY), 0 regressions.

**PR 5 (2026-12-20).** The client's routed SELECT is kept while it runs
(`enter_statement`, outermost statement only), and `client_scan` maps its
plan's scan to the `PricedScan` that `in_scan_order` and `portal_stream`
already take. That plan is made from the statement alone
(`plan_for_executor`). EXPLAIN routes only where that plan reads the table
the way EXPLAIN's plan does: the whole-output baseline is unchanged
(366 / 34 / 1 fix / 0 regressions).

**PR 6 (2026-12-20).** The renderers take `RenderFlags` (`verbose`,
`costs`, `timing`, `summary`), not `ExplainOptions`: the compiler now holds
them to the flags, so no side channel reaches a routed tree's printing.
No side channel is deleted in slice 1. `routes` declines a single-table
statement by its shape alone (a residual, a computed column, DISTINCT, a
window, a lock), and the analysis that fills `one_time_false`,
`dummy_relation`, `scan_in_lengths`, `scan_alias`, `scan_quals`,
`sort_keys` and `verbose_scan` runs before routing, so each channel the
port reads is also filled for the same statement with a residual added,
which the old planner still draws. The single-table aggregates read them
too. A channel is deleted in the slice that routes its last reader.

**Base-rel items, PR 7 (2026-12-21).** Slice 1 closes family 5 and
family 3's single-table items one mechanism at a time. This PR prints an
index column's conditions in `baserestrictinfo`'s order (RP-1787), makes
an `= ANY` of a constant array an index qual (RP-1804), prices an empty
`= ANY` as `scalararraysel` does, and gives `predtest` the OR an `= ANY`
of a constant array is. Its probe found a wrong answer on `main`, fixed
here: an untyped array over an integer primary key was read as text.

It also found what PR 8 takes: every `ANY` / `ALL` with an operator other
than `= ANY` and `<> ALL` is planned by both planners as its separate
comparisons. `a < ANY (array[3, 5])` over a key is a BitmapOr where
PostgreSQL 15.20 reads one Index Scan (`Index Cond: (a < ANY (...))`,
`0.28..12.66 rows=6`); `a = ALL (...)` and `a < ALL (...)` are index scans
where it reads a Seq Scan (`17.50 rows=1`); `a > ALL ('{3,5}')` is 995
rows where it estimates 992. The port needs the node itself: a lowered
form that keeps the ScalarArrayOpExpr (`$comment` is a clause the matcher
passes, so it can carry it beside the evaluable form), `scalararraysel`
with its disjoint estimate, `cost_qual_eval`'s half an operator an
element for ANY and ALL alike, an index qual only for ANY of a B-tree
operator, `btcostestimate`'s `num_sa_scans`, and the executor's bound
from `_bt_preprocess_array_keys` (`a < ANY (3, 5)` is `a < 5`).

**PR 8 (2026-12-21).** The ScalarArrayOpExpr above, built:
- **The node.** `lower_scalar_array` puts it beside its comparisons as a
  `$comment` (`ScalarArrayOpExpr ANY < 2`), and `clausesel` reads it as
  one `WhereClause::ScalarArray`; `= ANY` / `<> ALL` stay `In` /
  `NotIn`.
- **The estimate.** `scalararraysel` gives its selectivity.
- **The cost.** `Qual::RangeIn` is an `ANY` of a B-tree ordering operator:
  an index qual with `num_sa_scans`.
- **The drawing.** `qual_column` names its column.

The executor's index bound is the storage router's, and its rows were
right before and after.

**PR 9 (2026-12-21): boolean quals (RP-2016, RP-2017).**
- `const_quals` (the `eval_const_expressions` model) gains
  `simplify_boolean_equality`, and `negate` inverts a BooleanTest.
- The port reads a boolean column's equality as `WhereClause::BoolVar`
  (`boolvarsel`, no operator), and a BooleanTest the lowering marks as
  `WhereClause::BoolTest` (`booltestsel`).
- **Finding, for a later PR:** a boolean column an index holds is an index
  clause of its own (`match_boolean_index_clause`). PostgreSQL 15.20 then
  draws a Bitmap Heap Scan with `Index Cond: (t = true)` and keeps `Filter:
  t` (`predicate_implied_by` cannot prove `t` from `t = true`), where the
  old planner draws an Index Scan. The port declines such a column ("a
  boolean column an index holds"), so these plans are unchanged.

**PR 10 (2026-12-21): IS DISTINCT FROM (RP-1960).**
- The lowering marks `col IS [NOT] DISTINCT FROM <constant>` with a
  `$comment` (`DistinctExpr`, `DistinctExpr NOT`). `lower_negated` flips
  one into the other.
- The port reads it as `WhereClause::Distinct`: the complement of its
  `=`'s selectivity (and the NOT that complement's), one operator, never
  an index qual or an equality.
- `const_quals` expands two ROW constructors as `make_row_distinct_op`
  does.
- **Wrong answer fixed here:** the per-row evaluator compared two ROW
  constructors by the rows' `=`, so a NULL field made `(n, s) IS NOT
  DISTINCT FROM (NULL, 's2')` false. It is now the OR of the pairs' IS
  DISTINCT FROM.
- **Findings, for a later PR:**
  - The row expansion and PostgreSQL's `make_nulltest_from_distinct` (`a
    IS DISTINCT FROM NULL` is `(a IS NOT NULL)`) belong to parse analysis,
    so a view stores them. This server still prints both as written. The
    NULL one needs a NullTest with `argisrow = false`, which our evaluator
    does not distinguish (a composite column's fields would be tested).
  - RP-1959's RowCompareExpr (`rowcomparesel`, and an index qual from its
    leading column, `Index Cond: (a <= 3)`) is the next base-rel
    mechanism.

**PR 11 (2026-12-21): orderings of rows (RP-1959).**
- `(a, b) < (3, 'x')` and its kin, over two ROW constructors of two or
  more columns, were refused by the lowering, so they ran row by row as
  a residual, and the plan was the old planner's unpriced one.
- They are now lowered to the exact three-valued expansion (the OR over
  the columns of the equalities before one and its strict comparison),
  marked `RowCompareExpr <op> <n>[ NOT]`. The port reads that as
  `WhereClause::RowCompare`:
  - `rowcomparesel`: the first pair under the row's own operator, never
    range-paired;
  - one operator a column, in `cost_qual_eval` and in `order_qual_clauses`'
    pricing too;
  - a NOT stays a NOT, in `const_quals` as in `negate_clause`.
- The executor's estimates for a table never analysed read the mark as
  DEFAULT_INEQ_SEL.
- **Findings, for a later PR:**
  - An ordering whose first column an index holds is an index clause
    (`match_rowcompare_to_indexcol`, `expand_indexqual_rowcompare`:
    `Index Cond: (ROW(a, b) > ROW(8, 'x5'::text))`). The port declines
    it, and the old planner prints a priced Seq Scan.
  - A row with an expression or a column on both sides is still a
    residual.

**PR 12 (2026-12-21): a residual of expression clauses.**
- A WHERE whose residual is only comparisons of expressions with
  constants (`ExplainOptions::scan_expr_quals`, the analysis'
  `clause_selectivity` reading of each conjunct) now routes to the port
  for EXPLAIN (`optimizer::routes_with`). Each is a clause with no
  statistics of its own (`examine_variable`): `eqsel`'s, `scalarineqsel`'s
  or `patternsel`'s default, two bounds on one expression a range, a null
  or boolean test's own estimate; `cost_qual_eval` charges its operators
  per row as a qpqual, since no index the port plans holds an expression.
- `expr_selectivity` and its two helpers moved from `scan_estimate.rs` to
  `optimizer::clausesel`, which both planners now call.
- The executor plans no residual (it has no analysis), so it keeps the old
  planner's scan; EXPLAIN keeps the port's plan only where its scan is
  the one `executor_scan` reads (RP-1120's rule).
- Measured: `planner_port_baseline.py --full` unchanged (400 same and
  right, 27 same and wrong, 10 fixes, 0 regressions); the node-line run
  leaves 25 `not routed Residual`, the residuals the analysis does not
  read.
- **Findings, for a later PR:** the analysis reads no decimal literal
  (`(a)::numeric = 5.0`, RP-1769; `(a * 1.5) > 3`, RP-423), no
  comparison of a type it does not compare (`c::tsquery = 'a'`, RP-423),
  and no volatile call over no column (`random() < 2`, RP-2113): those
  residuals stay with the old planner, unpriced.

**PR 13 (2026-12-21): a column cast to its constant's type, and the
analysis' constants and other types.** Closes RP-1769 and RP-423.
- `a = 5.0` lowers to `{a: Decimal128}`, the column's own comparison, but
  the parser wraps the Var in a cast (`(a)::numeric = 5.0`), so
  `examine_variable` finds no statistics. `clausesel::coerced_columns`
  makes each such comparison a `WhereClause::Coerced` by
  `initplan::coercion`'s rule (`Coercion::Column`): estimated as an
  expression with no statistics, two bounds on one cast paired as a
  range, the cast and operator charged per row, no index qual, and no
  pathkey fixed by it.
- The expression analysis reads a decimal literal as `make_const` types
  it (`numeric`; `int8` when `scanint8` reads it), folds a number cast to
  a float or numeric into that type's constant (`float8out`'s plain
  notation only), and compares two sides of one other type
  (`same_type_sides`) when the operator's `oprrest` is the estimator
  `clause_selectivity`'s defaults model: `pg_binary_operators.tsv` carries
  `oprrest` now, read from 15.20.
- Left: a float output in exponent notation, and estimators other than
  `eqsel`, `neqsel` and `scalar*sel` (`areasel`, `matchingsel`, ...),
  which decline.

**PR 14 (2026-12-21): a volatile call in a Filter.** Closes RP-2113.
- A comparison whose side is a call of a VOLATILE built-in over
  constants (`random() < 2`) is an expression clause the analysis reads
  (`volatile_call_side`): no constant side, the call's `procost` charged
  per row, and estimated with `examine_variable`'s no-relation defaults
  (`DEFAULT_INEQ_SEL`, `DEFAULT_EQ_SEL`, no range pairing). The port now
  routes such a residual.
- Filter order prices the call too (`joins::filter_qual_cost`), and a
  clause with a volatile call joins no equivalence class
  (`check_mergejoinable`), so `a % 3 = 0` is regenerated after it.
- Left: a volatile call inside an expression (`a + random() < 2`) still
  declines.
**PR 15 (2026-12-21): an indexed expression written through an
alias.** Closes RP-1792.
- `expr_where::rewrite` matched a comparison's operand with an index's
  expression by deparsed text, so `lower(x.t)` was not `lower(t)`
  (`match_index_to_operand` compares the expression, not its spelling).
  A reference to one of the table's columns now has its qualifier taken
  off first, as the filter already reads such a column.
- `explain_conjuncts_ranked` takes the stored relation's name beside a
  def in scope under its alias (RP-967), so an aliased scan's indexes are
  found and the clause prints as its `Index Cond`.
- **Finding, for the join slice:** a join over a scan of an expression
  index is unpriced whether or not its expression is qualified (`from x,
  z where lower(t) = 'x5' and x.a = z.c` is all zeros, 15.20
  `cost=8.31..44.82`): the join's leaf is read through the index now, but
  the join cost model prices no expression-index leaf.

**PR 16 (2026-12-22): a pattern match of an indexed expression.**
Closes RP-1793.
- `expr_where::rewrite` reads a LIKE, ILIKE or regex match of an indexed
  expression with a constant pattern as a match of its hidden field, as
  it reads a comparison; `where_patterns` applies the same rewrite. So
  `patternsel` finds the statistics ANALYZE kept of the expression
  (`examine_variable` matching an index expression), and a filter reads
  the field, which every write stores (`expr_index`). Measured: rows as 15.20 for
  LIKE, NOT LIKE, ILIKE, `~`, `!~`, and beside a range served by the
  index; a pattern on the left (`'x1' ~ lower(t)`) is not rewritten.
- Comparing against the shared reference needs its collation in mind: it
  is `en_US.UTF-8`, so `lower(t) < 'x15'` there is 558 rows to the
  `C.UTF-8` gap tests' 559, and under `COLLATE "C"` a B-tree serves a
  LIKE prefix, which under `C.UTF-8` it does not.

**PR 17 (2026-12-22): an index keying columns and expressions.** Closes
RP-1797.
- An index keying several columns keeps each expression key in a hidden
  field of its own (`__sqlexpr<k>_<index>`), and a bare column in its own
  field: its storage key is the B-tree's key, a NULL expression value
  included, so `key_fields` maps every key and both the column and the
  expression are index columns the planner weighs. UNIQUE, NULLS NOT
  DISTINCT, ON CONFLICT, rename, REINDEX CONCURRENTLY and DROP move with
  the fields. An index made before this keeps the old one-field layout
  and is not planned; no store is relaid when it opens.
- A clause on a later key column alone is a whole-index path
  (`btcostestimate` with the leading column unbounded), so it is priced
  and weighed rather than declined.
- Found on the way and fixed here (plan rule 1): an ORDER BY key the
  WHERE sets equal to a constant is redundant when it is computed too
  (`pathkey_is_redundant`, matched by expression); a Sort by keys both
  ways is priced over the cheapest path; an ORDER BY of an indexed
  expression reads the index's order; an index gives the ORDER BY's
  order past leading columns an equality fixes (`build_index_pathkeys`),
  each key column's direction read from its B-tree; a `NULLS NOT
  DISTINCT` build duplicate prints its NULL as `null`.
- RP-2056 in part: a join of a CTE Scan ordered `b desc, a` with an
  analysed table is priced, and in PostgreSQL's order, with the Sort by
  keys both ways priced; the item keeps the Sort above such a join.
- Still open beside it: the index's pages (RP-1796) and a pass-through
  expression's width (RP-1794), which move costs over these indexes.

**PR 18 (2026-12-22): a min or max over a DESC index.** Closes RP-1788.
- The min/max InitPlan reads an index forwards where its first key runs
  the way the aggregate wants (a `min` ascending, a `max` descending) and
  backwards otherwise, the key's direction from its B-tree shape
  (`indoption`), where it declined any index not ascending.
- Its ordered path takes either NULLS ordering (`PathWant::any_nulls`):
  `build_minmax_path` is tried with NULLS LAST and then NULLS FIRST, the
  `IS NOT NULL` it adds leaving no NULL to place. A plain ORDER BY still
  needs the index's NULLS ordering, which PR 17's direction check had
  made the presorted paths require, so an index `(x nulls first)` no
  longer served `min(x)`: restored here.

**PR 19 (2026-12-22): a `char(n)` column met with `text`.** Closes RP-1586.
- PostgreSQL's parser casts a `bpchar` operand meeting `text` or `name`
  to `text` (`rtrim1`): the comparison is an expression of the column.
  The lowering leaves it to the residual (no `bpchar` index serves it),
  `comparison_sides` casts the column side, so it is estimated with no
  statistics and its cast's call is charged, and the Filter's cost order
  charges `bpchar`'s and `name`'s cast to `text` a call. The WHERE's
  conjuncts take a plain BETWEEN apart as `transformAExprBetween` does,
  so one `text` bound leaves the other the column's. A `name` meets the
  column through `text`'s cross-type operators.
- Found and fixed: `op ANY/ALL (array)` and an IN list over an expression
  were unpriced. `ExprClause::ScalarArray` is `scalararraysel` of each
  element's default selectivity, with half an operator an element in the
  cost and in the Filter's order (a hashed list declined); a `char(n)`
  column against a `text` array is the `(c)::text` expression.
- Found and fixed: one relation's equality of two columns under two
  collations printed bare; `canonicalize_ec_expression` relabels the
  default-collation member to its own type (`(t)::text = n`, `(b)::
  character(3) = bc`), as a join's already was.
- Left to RP-1587: the folding of a cast constant (`('x19'::character
  varying)::bpchar`, an IN list's `ARRAY[('x1'::text)::bpchar, ...]`).

**PR 20 (2026-12-22): a cast constant is one constant.** Closes RP-1587.
- `eval_const_expressions` runs a chain of casts over a literal, with the
  last cast's modifier applied (`coerce_type_typmod`, explicit: a
  `char(n)` truncated and padded, a `numeric(p,s)` rounded), and an
  operator's coercion of it, leaving one Const that `get_const_expr`
  prints: `'x19'::char(5)` is `'x19  '::character(5)`, `c >=
  'x19'::varchar(2)` is `c >= 'x1'::bpchar`, `1.234::numeric(5,1)` is
  `1.2::numeric(5,1)`. The deparser evaluates the chain with the
  executor's constant evaluator (`const_value`).
- Found and fixed: an IN list or `ARRAY[...]` whose members are casts to
  another string type folds to the element type's array constant
  (`'{x19,x2}'::bpchar[]`, not `character[]`); a view's `get_coercion_
  expr` prints a constant of the cast's type bare
  (`1.234::numeric(5,1)`).
- Left to RP-1937: an operator over constants (`-1.25::numeric(4,1)`,
  `'x'::char(3)::text || 'y'`).

**PR 21 (2026-12-22): a `bpchar` clause run per row is its column's.**
Closes RP-1588.
- A clause over a `bpchar` column whose cells keep their blanks runs per
  row here, and a pattern match of a `char(n)` must see the padded
  value; on PostgreSQL each is a column's clause, estimated from its
  statistics. `ExprClause::Column` lowers it for the estimate only, as
  the column read trimmed (or as its string, for a pattern), and costs
  it as the filter's own clauses (`ExprQual::cost_quals`), an IN list by
  its elements, hashed past eight.
- Found and fixed: a comparison over an indexed such column, or an
  unsized `bpchar` PRIMARY KEY, reads the key held trimmed in a field of
  its own (`expr_where`), which had no statistics and no index: the
  estimate's table now carries each such field with the column's
  statistics, an index reports it as its key (`key_fields`, the PK's
  B-tree shape and `cost_indexes`), so `k = 'k5'` is the PK's Index Scan
  and `d >= 'x19'` a Seq Scan chosen over the index, as on 15.20.

**PR 22 (2026-12-24): two `char(n)` bounds alike but for their blanks
are two clauses.** Closes RP-1589.
- A `char(n)` range bound's key drops its blanks, so `c >= 'x19  '` and
  `c >= 'x19'` lowered alike, and `process_duplicate_ors` took them out
  of an OR as one clause where PostgreSQL's `equal()` compares the
  datums. The lowering now puts the datum as written beside its
  comparison (`BPCHAR_BOUND_MARK`, a `$comment` storage ignores), and
  the estimator reads it back as the clause's own: its statistics key
  trimmed, its datum padded. The side channel keyed by (table, field,
  op, key), which could not tell the two apart, is now only a fallback.
- The mark is put outside EXPLAIN too; a GROUP BY under a text range
  is still declined by the row-order item, so no order moves yet.

**PR 23 (2026-12-24): EXPLAIN prints a bound parameter as its
constant.** Closes RP-1593.
- The unnamed statement's plan is a custom plan: `eval_const_expressions`
  replaces each external Param by a Const of its bound value, and EXPLAIN
  prints that Const. An EXPLAIN sent with values now has each of the
  client's `$n` in place as `('value'::type)`, its declared type, or an
  untyped `('value')` where the client sent none
  (`explain_with_bound_constants`), before it is parsed: every later step
  reads it as written SQL. Left to RP-1937: `$1::int + 1` folded to `5`.
- Found and fixed: an IN list's member cast to another integer type
  (`b in ('3'::smallint, 4)`) folds into the array constant,
  `'{3,4}'::integer[]` (`folded_cast_member`).

**PR 23, second commit (2026-12-24): one relation's equivalence classes.**
Closes RP-1934, which RP-1593's probes reached (`b = $1 and b = $1`).
- `equivclass.rs` ports `process_equivalence` and
  `generate_base_implied_equalities` for a single-relation SELECT's
  conjuncts, replacing RP-350's integer-and-text `reduce_const_classes`:
  members are any expression of the row or a folded constant, keyed as
  `equal()` keys them (a constant by its type and value, a `varchar`
  constant as the `text` Const its coercion makes); classes merge on a
  shared member; a class with a constant equates each other member with
  its first, a constant member folding to nothing or to a `false` gate;
  one without equates each member with the one before it. The integer,
  float, numeric, text, `bpchar`, boolean and date/time families are
  modelled, each clause's sides in one family without a coercion; any
  other shape leaves the WHERE as written.
- Where the classes are modelled, the clauses they leave share members
  by construction: `qual_permutations` orders them by cost and the
  estimate prices them (`merges_class` declines only unmodelled ones).

**PR 24 (2026-12-24): an operator over constants is one Const.** Closes
RP-1937.
- `const_quals::fold_calls` (this server's `eval_const_expressions`)
  runs an immutable operator of the integer, numeric, float, string and
  boolean types over constants, as `simplify_function` does, and puts its
  result in its place as a Const of the operator's type
  (`int_fold::folded_const_op`, `ruleutils::constant_expr_type`): `1.5 *
  2` is `3.0`, `'v' || '1'` `'v1'::text`, `1 || 'x'` `'1x'::text`; a
  comparison of constants folds to its boolean. The deparser prints the
  same fold where a tree is not simplified first.
- Found by its probes and fixed with it: an integer column IN a list of
  numerics is `(a)::numeric = ANY (...)`, an expression with no
  statistics (`WhereClause::CoercedIn`, `transformAExprIn`'s common
  type); a cast with a type modifier costs its length coercion function
  (`coerce_type_typmod`); an IN list of nine or more over an expression
  is a hashed ScalarArrayOpExpr (`costsize::Qual::Hashed`); a folded
  numeric member of an IN list is one array constant.

**PR 25 (2026-12-24): EXPLAIN deparses with no pretty flags.** Closes
RP-1946.
- EXPLAIN's `deparse_expression` passes `prettyFlags` 0, so
  `appendContextKeyword` adds no newline and the CASE code puts one
  space before each WHEN, ELSE and END: the Printer's `pretty_indent` is
  off wherever it folds constants for a plan, on for `pg_get_viewdef` /
  `pg_get_expr`.
- Found by its probes and fixed with it: a CASE is priced as a filter
  (`cost_qual_eval` charges a CaseExpr nothing, `CASE x WHEN v` one `=`
  a WHEN) and is named by its planned text; a CASE over one table is
  that table's conjunct under a join (`conjunct_table` scans a CASE's
  `arg`, which pg_query's `nodes()` skips); an `=` or `<>` between an
  expression over two tables and a constant is a join filter, never a
  join clause, at `eqjoinsel`'s no-statistics `1/200`
  (`FilterKind::ExprConst`), moved into a parameterized scan at the
  inner's `var_eq_const`; and a LEFT join's WHERE comparison over its
  nullable side that is not strict in it (`COALESCE(k.b, 'x') = 'v1'`)
  is the join's Filter, a `pushed_down` qual beside the null tests.

**PR 26 (2026-12-24): a user function's call is priced at its
`procost`.** Closes RP-1970.
- `cost_qual_eval` charges a FuncExpr of a user function its `procost`
  over its arguments' operators and coercions, typed by its return type
  (`get_func_expr` through the session's `pg_proc`); a field of a
  composite it returns is a FieldSelect, nothing more. `inline_function`
  runs first: a `LANGUAGE sql` body replaces the call when its rules
  allow (a strict function only where its body is strict in every
  parameter, `contain_nonstrict_functions`), so only the calls it leaves
  are priced. `order_qual_clauses` sorts by that cost, and a field
  selection's conjunct is pushed to its relation like any other.
- Found by its probes and fixed with it: a table with a `jsonb` column
  was never priced. Its heap widths and ANALYZE statistics are modelled
  (`jsonb_cmp`'s order as a sort key, `jsonb_ops` 3240/3242), `eqsel` /
  `scalarineqsel` read them (`convert_to_scalar` fails for jsonb, so a
  bin counts half), its containment, key and path operators are
  `matchingsel` (`generic_restriction_selectivity`), a scan's column
  clauses are one clause list (so `j >= x and j < y` pairs as a range),
  and `->`, `->>`, `#>`, `#>>` are typed and priced. `j ?| ARRAY[...]`
  and `?&` were refused as `jsonb ?| text[]`; a commuted `<@` constant
  and a `jsonpath` constant print as PostgreSQL prints them. A table
  with an array column took a WHERE with no array comparison for one
  (`scan_array_cmp_filter`), which left an aggregate over a mixed WHERE
  unpriced; an array `=` beside an expression comparison is priced.
- RP-1980 (a FULL join a WHERE reduces to RIGHT, drawn as a LEFT join
  with its sides swapped) passes with this PR, found by its gate:
  closed, with five FULL-join plans priced as 15.20 prices them.
- Left as they are, each already recorded: an index over a `jsonb`
  column (GIN `jsonb_ops` scans; the scope decision that jsonb equality
  uses no B-tree), and an array subscript's qual (RP-1611, next).

**PR 27 (2026-12-24): a subscript is a SubscriptingRef.** Closes
RP-1611.
- `cost_qual_eval` charges a SubscriptingRef nothing of its own: an
  element or a slice (`ar[1]`, `ar[1:1]`, `ar[a]`) costs its array's and
  its bounds' operators, and is an expression with no statistics, so
  `order_qual_clauses` runs a cheaper qual before it and its estimate
  takes the defaults. A column's subscript prints bare, any other
  array's in parentheses (`((ar || '{q}'::text[]))[2]`).
- Found by its probes and fixed with it: an array's comparisons are
  `anyarray`'s (`array_eq`'s `eqsel`); `ARRAY[...]` of literals folds to
  one constant; `||` with an array is one `array_cat` /
  `array_append` / `array_prepend` call. `'p' || null::text[]` answered
  NULL, where `array_prepend` takes the NULL array as empty and answers
  `{p}` (and `array_append` the same).

**PR 28 (2026-12-24): a COLLATE is what `eval_const_expressions`
leaves.** Closes RP-1971, and with it RP-1820, RP-1986 and RP-1807.
- A COLLATE over a constant is its `constcollid` (`'v3'::text COLLATE
  "C"`); one of its argument's own collation is dropped; any other is a
  RelabelType, printed `(b)::text` where `showimplicit` applies (an
  operator's operand, a grouping key, a reference to a resjunk entry)
  and bare at the top of a target list.
- A comparison of a column under a collation other than its statistics'
  is estimated by `ineq_histogram_selectivity`'s count of the histogram
  bounds that satisfy it, clamped as PostgreSQL clamps it; under the
  column's own collation, as the bare column. An index of another
  collation is not used.
- A sort key's COLLATE (or binary-coercible cast) is a resjunk entry of
  the scan's, its width counted, printed `b COLLATE "C"` where the
  select list holds the column (`tlist_member_ignore_relabel`) and
  `((b)::text) COLLATE "C"` where it does not; a key on a `"C"` column
  prints its collation too. Every sort-key printer names a collation
  not the key's type's (`show_sortorder_options`): a join's Sort and
  VERBOSE keys too; a GroupAggregate's Group Key does not.
- A COLLATE of a column's own collation is dropped whatever the
  collation, so an ICU column's index serves `t collate "en-x-icu" =
  'x1'`; under another collation the index is not read
  (`IndexCollMatchesExprColl`).
- A join equality with a deterministic COLLATE on one side is an
  equivalence-class key: hashed and priced as the bare equality, an inner
  join's members both relabelled to the class's collation
  (`canonicalize_ec_expression`).
- Seen by its probes and left, each showing with no COLLATE too: a
  DISTINCT over a computed select-list entry (RP-2098), the Output lists
  of a join under VERBOSE (the item that names them), a GROUP BY with
  no aggregate (unpriced), and a plain DISTINCT under VERBOSE (no
  Output lists), a range or LIKE over an ICU column (RP-1806), and a
  join's Sort under a LIMIT, or by two keys (unpriced).

**PR 29 (2026-12-24): a text-search constant is its type's output.**
Closes RP-1781.
- A tsquery or tsvector Const prints as `get_const_expr` prints it,
  the type's output quoted again (`'''a'''::tsquery`).
- The text-search operators resolve from `pg_binary_operators.tsv`,
  PostgreSQL 15's `pg_operator` (`@@`, `@@@`, `@>`, `<@`, `&&`, `||`,
  `<->`, `text @@ text`; `@@@` takes no text), an untyped literal taking
  the one candidate the other operand leaves (`oper_select_candidate`),
  a string operand coerced to text. Executed, an untyped document of
  `@@@` is a tsvector, of `@@` text.
- `T || unknown` for a type with its own `T || T` (bytea, varbit,
  tsvector, tsquery, jsonb) is a T (`binary_oper_exact`), not
  `textanycat`'s text; comparing its result was refused with 42883.
- Seen by its probes and left, each showing with no text-search
  constant too: the text-search operators' estimators (`tsmatchsel`,
  `matchingsel` over a text column, each function's `procost`) leave a
  plan over one unpriced, and a select list's `jsonb || constant` is
  not folded to a constant under VERBOSE (no Output list).

**PR 30 (2026-12-24): a row compared within a row is one `record_eq`.**
Closes RP-1961.
- `make_row_comparison_op` resolves each pair with `make_op`, so a pair
  of two rows is one `record_eq` / `record_cmp`, never expanded again. A
  row of constants is the record Const `eval_const_expressions` folds it
  to, printed through `record_out`'s quoting; a row reading the relation
  prints as `ROW(...)`. `cost_qual_eval_walker` charges a
  RowCompareExpr an operator a pair and a RowExpr nothing, and
  `order_qual_clauses` sorts by that.
- Found by its probes and fixed with it: executed, the inner pair
  compared column by column, so it raised none of `record_eq`'s field
  checks (42804 for two types, 42883 for `unknown`) and took two NULL
  fields as unknown rather than equal. And a class of `record_ops` was
  not modelled: two record constants in one equivalence class are
  compared while planning, a `false` gate when unequal and `record_eq`'s
  error when a field pair cannot be compared.
  A row cast to a composite was parenthesised and its literals untyped
  (`coerce_record_to_complex`); a constant one now folds in a plan.
- Seen by its probes and left, each outside this mechanism: a view whose
  output is a row (`select row(a, b)::w2 from e`) is not pulled up, a
  Subquery Scan where PostgreSQL scans `e`; and a pulled-up view's VERBOSE
  Output prints its columns unqualified (`Output: a` for `e.a`), for any
  view.

**PR 31 (2026-12-25): a select-list entry is charged its coercions and
casts.** Closes RP-1933.
- A select-list entry or computed sort key is priced over its typed
  tree, as a join key already was (`key_expr_ops`): its operators, the
  coercions they add to their operands (`make_fn_arguments`), its calls'
  `procost` and its casts. A cast is its function's `procost` or a
  CoerceViaIO's two functions; a binary-coercible one is a RelabelType,
  free, and a chain of them back to the column's own type is the column
  (`applyRelabelType`). A type modifier adds the length-coercion function
  (`coerce_type_typmod`), and `get_typavgwidth` sizes a numeric or bit
  modifier as it sizes a varchar's (`type_maximum_size`).
- Found by its probes and fixed with it: a select list's plain cast of a
  column (a cast chain) left the whole plan unpriced, and a sort key
  equal to one was counted twice. Its gate found RP-1920's join closed
  by the same change: `dd join e on dd.a::int = e.a`, `dd.a` of a domain
  over `int`, is PostgreSQL's Hash Join; that scenario is marked fixed,
  and RP-1920 stays open for the WHERE's printed cast.
- Seen by its probes and left, each showing with no cast too: a grouped
  select whose output is its computed key (`select a + 1 from e group by
  a + 1`) is unpriced, and so is a join whose select list computes
  (`select e.a + 1 from e join e e2 on ...`).

**PR 32 (2026-12-25): a partial index's predicate is proved through its
operator.** Closes RP-1949.
- `operator_predicate_proof` and `BT_implic_table`
  (`crate::predtest`, `optimizer::predtest::constants_imply`): a
  predicate conjunct is implied by a clause on its column whose
  constants compare, under the column's operator family (`integer_ops`,
  `float_ops` / `numeric_ops` by value, text under its collation), as the
  table says. A ScalarArrayOpExpr of at most `MAX_SAOP_ARRAY_SIZE`
  elements is the OR (`= ANY`) or AND (`<> ALL`) of its comparisons. A
  clause the predicate implies is left out of the scan's quals and its
  printed Filter (`indrestrictinfo`), by kind of qual.
- Found by its probes and fixed with it: a partial index whose predicate
  is computed (no storage filter expresses a text range under an ICU
  collation) made `implied_partials` give up on its whole table, so a
  `float8` or `numeric` partial index beside it was never weighed. A
  predicate on no column the WHERE names is now skipped first, its columns
  read from the computed predicate too (`IndexShape::predicate_reads`).
- Seen by its probes and left, each outside this mechanism:
  `canonicalize_qual`'s `process_duplicate_ors` folds `b = 'v1' or b =
  'v1'` to `b = 'v1'` before any proof, and `(b = 'x' and a < 10) or (b =
  'x' and a > 990)` to `b = 'x' AND (...)`; the planned and printed WHERE
  keeps the OR, with full indexes too (`e2 where a = 5 or a = 5` prints a
  Filter, not an Index Cond). RP-1949's own text cited `b = 'v1' or b =
  'v1'` as an OR the proof should take: PostgreSQL never reaches the
  proof with it. A BitmapOr over a partial index's arms
  (`generate_bitmap_or_paths` / `build_paths_for_OR` with `indpred`) is
  not built: `r where a > 900 or a > 950` is a Seq Scan. A cross-type
  comparison on a table with a partial index (`r where a > 900.5`) is
  unpriced, the storage router's index drawn, as on `main`. A partial
  index with a computed predicate is never priced (`f where t > 'w9' and
  a < 10`, an ICU text predicate).

**PR 33 (2026-12-25): an array built from a column is priced.** Closes
RP-1818.
- `ARRAY[b, 1]` reading the row is an ArrayExpr (`transformArrayExpr`),
  which `cost_qual_eval_walker` charges nothing over its elements: an
  expression side of its own (`array_side`), its elements of one type, a
  literal meeting it as `select_common_type` resolves an integer beside
  a wider number (folded, `'2'::bigint`). Compared with the relation on
  both sides, `eqsel` / `neqsel` / `scalarineqsel` take their defaults
  (RP-1390's no-constant clause). An equality of two such sides is a
  class of its own, printed after the other clauses: a filter's qual
  cost now prices an ARRAY's elements (`priced_by_calls`) where no
  coercion meets one.
- Seen by its probes and left, each outside this mechanism: `b = ANY
  (ARRAY[b, 1])` (`scalararraysel` over an ArrayExpr, element by element)
  and `t @> ARRAY[b]` (`arraycontsel`'s default) are unpriced; two
  equalities sharing a member that reads the row (`t = ARRAY[b, 1] and t
  = ARRAY[1, b]`, and `t[1] = b and t[1] = b + 1` over scalars) do not
  merge into one class; a join's `a.t = ARRAY[k.w, 1]` is a Join Filter
  where PostgreSQL hashes it; and `t = t` over an array column is not
  `t IS NOT NULL` (`MERGEJOINABLE_EQ_TYPES` holds no array type).

**PR 34 (2026-12-25): a node over an array comparison is planned.**
Closes RP-1815.
- An array column's comparison with a constant runs per row, by
  `array_cmp` (RP-733). A plain EXPLAIN lowers a WHERE that lowers whole
  with its array comparisons as filters (`ArrayCompareAsFilter`) to that
  filter, which the estimate already read for the bare scan (RP-1501).
  The port then routes the statement as any other, so a Sort or Limit over
  the scan is the port's, and an Aggregate loses the FROM subquery the
  residual needed, as `pull_up_simple_subquery` merges it. GROUP BY and
  DISTINCT follow. The executor's statement is untouched, and EXPLAIN
  ANALYZE runs it as written. As for the bare scan since RP-1501, EXPLAIN
  prints the index plan while the executor reads by Seq Scan.
- Found by its probes and fixed with it: under VERBOSE a Bitmap Heap Scan
  over one Bitmap Index Scan printed no Output and its quals unqualified,
  for any column. It prints its target list, the physical one under an
  Aggregate unless it returns nothing (`use_physical_tlist` keeps a bitmap
  scan's empty target), and both conditions prefixed.
- Seen by its probes and left, each showing with no array comparison too:
  `min` / `max` of an array column is an unpriced Aggregate where
  PostgreSQL draws the min/max InitPlan, even with no WHERE; a join with a
  WHERE that an index serves (`s join x on ... where s.t = 1`) is
  unpriced; and VERBOSE over a BitmapOr prints its quals unqualified, an
  arm being part of a conjunct.

**PR 35 (2026-12-25): an IN list of arrays is the OR of its
comparisons.** Closes RP-1816.
- `transformAExprIn` builds a ScalarArrayOpExpr only over the members'
  array type, and an array type has none, so an array column's `IN` list
  is the OR of its `=`s, a `NOT IN` the AND of its `<>`s, one member its
  comparison alone. EXPLAIN's statement is rewritten so before anything
  reads it (`in_lists_of_arrays_as_ors`), and every later step sees the
  OR written out, already PostgreSQL's: a BitmapOr with an arm per member,
  a NULL member folded, a NOT IN with one a `false` gate. The two forms are
  one expression in PostgreSQL, so EXPLAIN ANALYZE returns the same rows.
- Seen by its probes and left, each showing with the OR written out or with
  a scalar key too: EXPLAIN ANALYZE of a BitmapOr over an array column
  prints no `Heap Blocks` and no actual rows on its bitmap nodes, since the
  executor reads an array comparison per row by Seq Scan (RP-733), where a
  scalar key's is right; VERBOSE over a BitmapOr prints its quals
  unqualified (PR 34); and `EXPLAIN EXECUTE` of a prepared statement is
  refused for any key.

**PR 36 (2026-12-25): a multi-dimensional array constant is folded and
priced.** Closes RP-1817.
- `ARRAY[[1, 1], [2, 2]]` of constants is the one array constant
  `eval_const_expressions` folds it to, printed as `array_out` writes it
  (`'{{1,1},{2,2}}'::integer[]`), where only its inner arrays were folded.
  Sub-arrays of different dimensions are left unfolded, the error the
  statement raises when it runs.
- Its statistics key orders it as `array_cmp` does: the elements in
  row-major order, keyed as a one-dimensional array's are, then the
  dimensions, so it sorts after the one-dimensional array of the same
  elements and before one with more. A one-dimensional key is unchanged.
  `eqsel` and `scalarineqsel` then estimate it, written as `ARRAY[...]` or
  as a literal.
- Seen by its probes and left, outside this mechanism: ANALYZE does not
  model a column holding a multi-dimensional array (`analyze_sample`
  declines one), so a table of them is estimated without statistics.

**PR 37 (2026-12-25): a range under a column's ICU collation is
estimated.** Closes RP-1806.
- While EXPLAIN plans a statement for its estimate only, a column's
  ordering comparison with a string constant under its declared,
  deterministic locale collation is left as the comparison (the
  `CollatedRangeAsFilter` guard), which lowers to the filter the estimate
  reads; the statement, when it runs, still compares sort keys. The port
  then plans it, and PostgreSQL's Bitmap Heap Scan over the column's index.
- `scalarineqsel` under that collation: the constant is compared with the
  most common values, the histogram's bounds (ANALYZE sorts them in the
  collation's order, RP-1500) and the B-tree's ends (sorted under the
  collation too, in both planners) by the collation's comparator;
  `convert_string_datum` places it in its bin by `strxfrm` of the
  database's `LC_COLLATE`, `C` here, so by the bytes. A clause's explicit
  `COLLATE` still reads the column bytewise (RP-1971). The old planner's
  estimate reads the same collation, so a GROUP BY over such a range is
  priced too.
- Seen by its probes and left, outside this mechanism: an ORDER BY over a
  column under an ICU collation is unpriced with no WHERE at all, and its
  Sort prints `Sort Key: t COLLATE "en-x-icu"` where PostgreSQL prints
  `t` (or reads the index); `min` / `max` of such a column is unpriced
  with no WHERE; a nondeterministic collation's comparisons, equality
  included, are unpriced; DELETE / UPDATE and a join over an indexed range
  are unpriced under the `C` collation too; a partial index whose predicate
  is a text range is never proven (`predtest` decides text by equality
  alone), under `C` too.

**PR 38 (2026-12-25): a column under a nondeterministic collation is
estimated, and its indexes serve it.** Closes RP-1838, and the
nondeterministic collation PR 37's probes left.
- CREATE INDEX over such a column stores its sort key (`__coll_key('c',
  t)`), which the storage index compares. PostgreSQL's index is the
  column's under the collation: the port's catalog lists it so
  (`collated_key_column`), its quals drawn as the index's, and the hash
  index's shape hashes the column's value as `hashtext` does there --
  `hash_any` of ICU's sort key -- so its buckets are PostgreSQL's.
- The EXPLAIN-only guard of PR 37 takes a nondeterministic collation's
  comparisons too, equality and an IN list of constants included, and the
  estimate compares under the collation with no byte tie-break
  (`varstr_cmp`): `var_eq_const` finds the first MCV the collation calls
  equal.
- ANALYZE sorts the sample under a nondeterministic ICU collation as well,
  and counts the values it calls equal as one (`compute_scalar_stats`'s
  runs, the first by tuple standing for them), its distinct count too: on
  mixed-case data the statistics are PostgreSQL's, where they were the
  bytes' and only coincided on single-case data.
- Seen by its probes and left: as PR 37's -- ORDER BY, min/max, DML and
  joins over such a column.
**PR 39 (2026-12-25): VERBOSE names a catalog's schema `pg_catalog`.**
Closes RP-2007.
- A catalog's storage key is its bare name, which `split_key` gives the
  schema `public`, and `name_relations` and the VERBOSE scan target
  (`verbose_scan`) both took it from there. A bare key naming a
  `pg_catalog` relation is the catalog -- a `public` relation of the name
  is keyed `public.name` (RP-1657) -- so `schemas::relation_namespace`
  gives it `pg_catalog`, as `get_rel_namespace` does, and both read it.
- Seen by its probes and left: a view over the catalogs (`pg_tables`,
  `information_schema.tables`) scanned as one relation; an ORDER BY over
  a catalog's index column sorts a Seq Scan, where 15.20 reads the index;
  a DELETE from a catalog prints its target unqualified (RP-1990's).

**PR 40 (2026-12-25): EXPLAIN EXECUTE explains the prepared plan.**
Closes RP-1594.
- EXPLAIN of an `EXECUTE` was refused. pgplan plans it as
  `Statement::ExplainExecute` (its name, its evaluated arguments, the
  EXPLAIN's options), and the server does what `ExplainExecuteQuery`
  does: it finds the prepared statement, evaluates the arguments against
  its parameters' types (`EvaluateParams`, shared with EXECUTE), and plans
  and runs `EXPLAIN (options)` of its query with them bound -- the custom
  plan, ANALYZE included. Its describe is EXPLAIN's `QUERY PLAN` column.
- EXECUTE's wrong-count error carries `EvaluateParams`' DETAIL
  (`Expected 1 parameters but got 2.`), which it lacked.
- Seen by its probes and left: an `EXPLAIN ANALYZE` of an INSERT prints
  no actuals on its Result, EXECUTE or not; `PREPARE p(unknown)` refuses
  the type where 15.20 takes it, and takes `select 1` where 15.20 says
  `could not determine data type of parameter $1`; a prepared statement
  is replanned on every EXECUTE (`force_custom_plan`'s behaviour), and
  `pg_prepared_statements` reports fixed plan counts, where 15.20's
  `choose_custom_plan` moves to a generic plan after five custom ones.
**PR 41 (2026-12-25): a built-in FROM function's scan is priced, its
Filter drawn.** Closes RP-2137.
- A built-in set-returning function answered at plan time is planned as
  its rows' VALUES list, drawn as its Function Scan (RP-475), and priced
  only when it was a user function. `func_join::builtin_scan` gives a
  built-in's `cost_functionscan` inputs: its `procost` and rows from
  `func_join::call` (its support function's -- an array's length -- else
  `prorows`), and its result columns, `pg_proc`'s OUT parameters or its
  SETOF type, a polymorphic one resolved from its argument
  (`enforce_generic_type_consistency`); the server prices the scan from
  it where no user function of the name matches.
- A function whose result is one scalar names that column by its
  relation's name too (its whole-row Var is the scalar): `j::text` is
  `(value)::text`.
- The no-statistics qual pricing shared with a series and a CTE Scan
  charges a cast of a column (`cost_qual_eval` of the FuncExpr or
  CoerceViaIO `find_coercion_pathway` builds), an integer column compared
  with a float constant (`int4_numeric`, the column no longer bare), and
  `[NOT] BETWEEN` as `transformAExprBetween` builds it. A series' column
  is typed for it, so `g < 2.5` over an integer series is priced right.
- Seen by its probes and left: BETWEEN SYMMETRIC (an OR of ANDs, which the
  pricing does not model); WITH ORDINALITY and a multi-argument `unnest`
  drawn as a WindowAgg or unpriced; `pg_get_keywords()` drawn as a Seq
  Scan; a `generate_series` of timestamps drawn as a Values Scan; a
  `generate_series` under a Sort and Limit unpriced; a CTE over a computed
  text column unpriced.

**PR 42 (2026-12-25): VERBOSE prints a FROM function's schema, Output
and Function Call.** Closes RP-2064.
- `explain_verbose_scan` takes a FROM function: its relation is the
  function's result (`addRangeTableEntryForFunction`), named by its schema
  (a built-in's `pg_catalog`, a user function's own, keyed bare in
  `public` as a relation is), its columns the OUT columns or one column
  of its SETOF type named by the alias, else the function, each renamed by
  the alias's column list. `VerboseScan::function_call` is the call as
  `show_expression` prints it after the target list; a user function's
  set-returning call prints through `user_call` (`get_func_expr`). A
  temporary function's or a `record` result's is not modelled.
- An aggregate over a series is RP-2144's drawing under VERBOSE too, and
  `explain_verbose_agg` takes the function's relation, its scan printing
  the call.
- Seen by its probes and left (each wrong without VERBOSE too): a cross
  join of two FROM functions drawn without their aliases; a numeric
  `generate_series` drawn as a Values Scan; an ORDER BY over a computed
  column of a series drawn over a Values Scan; a GROUP BY over a series
  drawn as the executor's subquery.
**PR 43 (2026-12-25): an aggregate over a FROM function is priced; a
bigint series answers in bigint.** Closes RP-2144 (its VERBOSE shape
landed with PR 42).
- `explain::function_aggregate`: a plain aggregate over a built-in
  answered at plan time is `cost_agg`'s AGG_PLAIN over its Function Scan
  (priced by PR 41), the scan's width 0 where no aggregate reads its
  column.
- `explain::series_grouped_aggregate`: a GROUP BY over a series reads the
  Function Scan, which computes an expression key
  (`make_group_input_target`); its groups are `estimate_num_groups`' with
  no statistics (`no_stats_groups`: the relation's rows under 200, else
  200, scaled by `1 - ((tuples - rows) / tuples) ^ (tuples / distinct)`
  under a restriction); `grouping_choice` weighs the HashAggregate against
  a GroupAggregate over a Sort, under an ORDER BY the hashed path with a
  Sort over it.
- `series_source`: a WHERE the series does not take is the executor's
  residual over a subquery that is the series alone (a lowered filter
  beside it), drawn as two Subquery Scans; both aggregates read the
  Function Scan through it.
- Found by its probes and fixed: a bigint series' values were emitted as
  `integer` and its column typed `int4` (`select_output_def`, the series
  select's expression typing), so values past the `int4` range wrapped and
  `sum` was typed as an `integer`'s. Now `bigint` throughout.
- Seen by its probes and left (each the same over a table): an aggregate
  of a cast `jsonb` argument (`sum(value::int)`) unpriced, as
  `agg_clause_costs_of` refuses the cast; `sum` and `avg` of one `bigint`
  column charged two transition calls where PostgreSQL shares one state
  (`find_compatible_trans`). Also left: a HAVING, a LIMIT or a WHERE
  constant fixing a key over a series' grouping (RP-2139's mechanism),
  `count(distinct ...)`, a LIKE (`no_stats_qual` does not price it), and a
  GROUP BY over a built-in other than a series.

**PR 44 (2026-12-25): a sort by a column its WHERE fixes is redundant,
over a FROM function and under a table's InitPlan.** Closes RP-2139 and
RP-2094 (one mechanism: `ec_has_const` with a constant or an InitPlan's
Param).
- `plan_series_select` clears the ORDER BY of a series whose WHERE
  equates its column with a constant of `integer_ops` or an InitPlan's
  Param (`series_column_fixed`); a set-returning built-in's FROM-subquery
  select drops each such key (`function_column_fixed`). PostgreSQL drops
  the pathkey under a DISTINCT and a WITH TIES too (measured).
- `expr_where::where_fixes_expression`: `residual_fixes_expression` over a
  WHERE as written. An InitPlan's Param is a class member where its type
  shares the column's btree family (`same_btree_family`); the lowered
  filter cannot tell the marked Param from a NULL.
- Found by its probes and fixed: `optype`'s parse-analysis scope named a
  one-column function's column after the alias, so `select value from
  jsonb_array_elements_text(...) e where ...` (any WHERE) was 42703; the
  function's own column name (`function_column_name`,
  `chooseScalarFunctionAlias`) now wins.
- RP-2094: a table's WHERE InitPlans are RP-440's `init_plans_of`, not
  lifted into the statement, so the planner never sees the Param; the
  EXPLAIN's InitPlan scan block drops each ORDER BY column an InitPlan
  equality of `Coercion::None` or `Param` fixes (`init_plan_fixed_keys`),
  beside the WHERE constants `order_keys_fixed` finds, then prices the
  Sort by the rest, a WITH TIES Limit, the dropped column as a resjunk
  entry of the scan's width, and a DISTINCT's Result above its Unique
  (`create_ordered_paths` projecting it).
- Seen by its probes and left: `pg_partition_ancestors` of a relation
  that is neither a partition nor partitioned answers the relation where
  PostgreSQL answers no rows (`check_rel_can_be_partition`), and an index
  partition is missing from `pg_inherits` with `relispartition` false, so
  its ancestors stop at itself; `pg_partition_tree` and
  `pg_partition_root` are refused, in FROM too. Also left (each older than
  this change): a GROUP BY over a constant-fixed series key (RP-2144's
  grouping declines it), an ORDER BY of an expression over a function
  source printed as `__order0`, `WITH ORDINALITY` drawn as a WindowAgg
  over a Values Scan, and a computed series column under ORDER BY drawn
  over a Values Scan. Under a table's InitPlan (each older than RP-2094's
  change): a DISTINCT with a key left to sort, or under a LIMIT, is
  unpriced; a WHERE InitPlan inside an OR, or one over a table (`a =
  (select max(b) from k)`), is no InitPlan here; an index on the column
  is not used for its Param (PostgreSQL's Bitmap Heap Scan); and a
  constant-fixed key under a DISTINCT still sorts (PostgreSQL: a Result
  over the Unique, no Sort).

**PR 45 (2026-12-26): a WHERE conjunct that reads no column gates the
scan.** Closes RP-2138.
- `split_gating_quals`: before the equivalence classes, a one-relation
  select's pseudoconstant conjuncts (`correlated::pseudoconstant`) leave
  the WHERE planned and become `ExplainOptions::gating_qual`, their text
  (`explain_one_time_qual`) and `cost_qual_eval` (`one_time_qual_cost`,
  which now prices `now()` and its kin, `CURRENT_USER`-style
  SQLValueFunctions, an `IS [NOT] NULL` and the operators over an
  InitPlan's Param). The relation's estimate does not count them.
- The planner port charges the cost once at a sequential or bitmap heap
  scan's startup (`seq_scan_path_gated`, `bitmap_heap_gated`), none at an
  index scan's (`extract_nonindex_conditions`), and `create_plan` gates
  the scan with a Result (`PlannerInfo::gated`) whose `One-Time Filter`
  `draw_planned` prints. The old drawing path does the same
  (`explain::gate_scan_qual`) for a FROM function, whose `cost_functionscan`
  takes the cost in its startup, and for a statement the port declines.
- `lift_targets`: over one table, a conjunct whose sublinks lift as
  InitPlans and that is then pseudoconstant (`1 = (select 1)`, `exists
  (select 1 from k where ...)`) is lifted, as a FROM-less WHERE's was
  (RP-2131); the InitPlans are drawn on the gating Result, and charged to
  the scan too when it is the final path (`SS_charge_for_initplans`).
- Found by its probes and fixed: a FROM-less WHERE's gating qual over two
  InitPlans was priced without its operators.
- Found by its CI and fixed: `test_pg_temp_types_live_in_the_temp_namespace_and_go_with_the_session`
  counted a closed session's temp types from a session opened at once
  (3, not 0, on Linux): the end of a session runs after its client has
  gone, as a PostgreSQL backend's does, so the test now waits for it.
- A conjunct after one whose sublink RP-440 keeps is not lifted: RP-440's
  InitPlans are numbered after the lifted ones, where PostgreSQL numbers a
  WHERE's in its order, so `a < (select 3) and 1 = (select 1)` stays the
  unpriced Filter it was.
- Seen by its probes and left: a min/max aggregate's own InitPlan inside
  an InitPlan is numbered after it (`InitPlan 1` twice; PostgreSQL numbers
  the inner one first), in the select list too, which is RP-2073; RP-440's
  InitPlans numbered among the lifted ones, in the WHERE's order; a
  partitioned table is one
  Seq Scan, not an Append of gated partitions; a table's `a = (select
  max(b) from k)` is not an InitPlan (RP-440 lifts only constant
  subqueries); an OR over a sublink and a column is not an InitPlan;
  `cpu_operator_cost` and the other cost settings are not read; `explain
  execute` of a prepared select is refused.

**PR 46 (2026-12-26): a min/max subquery's own InitPlan is numbered
before it.** Closes RP-2073.
- The select-list InitPlans' numbers come from the planner, which does not
  know a subquery's `min` / `max` becomes InitPlans of its own: that is
  `minmax_agg_plan`'s cost comparison when the subquery is drawn. So once
  each is drawn, `explain::renumber_subplans` moves its number, the
  InitPlans after it and every later Param a WHERE, a select list or a
  gating qual prints, by the InitPlans it holds beyond the planner's count
  (`init_plans_within`), and its own subplans by those before it.
- Plan numbers and Param numbers move apart: `preprocess_minmax_aggregates`
  makes each aggregate's output Param once every one has its path, before
  `add_path` compares it with the plain Aggregate, so a min/max path that
  loses still takes a Param (`minmax_params`, counted while each InitPlan
  is drawn). `(select max(a) from h), (select max(a) from k)` is `InitPlan
  1 (returns $1)` there.
- Found by its probes and fixed: a min/max InitPlan inside a later
  select-list InitPlan was numbered from 0, not after its earlier
  siblings (`subplan_base`).
- Seen by its probes and left: a never-analysed table's min/max scan
  prints `rows=1270` where PostgreSQL prints 1264 (the `IS NOT NULL`
  selectivity, 0.995, is not applied to its rows); `min(a) + max(a)` in
  one subquery is drawn as an Aggregate over a Seq Scan, not two
  InitPlans; a statement's own `max(a)` beside a select-list InitPlan is
  drawn as an Aggregate.

**PR 47 (2026-12-26): an expression over an InitPlan's Param is drawn,
and a constant decides before a sublink is planned.** Closes RP-2136.
- A FROM-less select list is folded to the constants the plan computed
  (`result_output`); one that reads an InitPlan is printed as written,
  its sublinks as their Params: `1 + (select 2)` is `Output: (1 + $0)`.
- `preprocess_expression` runs `eval_const_expressions` before
  `SS_process_sublinks`, so `simplify_and_arguments` /
  `simplify_or_arguments` drop an arm a constant cannot decide and make
  the clause the constant that does, before any sublink is an InitPlan:
  `(select true) and true` is `$0`, `(select true) and false` is `false`
  with no InitPlan. EXPLAIN simplifies each target, and a FROM-less
  WHERE, before its sublinks are lifted (`initplan::simplify_bool_constants`).
- Found by its probes and fixed: the statement run kept the arm, so its
  sublink ran: `select (select 1/0) > 0 and false` raised `division by
  zero` where PostgreSQL answers `false`. A select list, a WHERE, a HAVING
  and a JOIN's ON that hold a sublink are simplified the same way before
  the sublinks resolve (`initplan::simplify_statement_bools`), each
  sublink's query in turn, a target keeping the name it was written with.
- Seen by its probes and left: `(select 2) between 1 and 3` is two
  InitPlans in PostgreSQL (`transformAExprBetween` copies the operand),
  one here; the cost of a second operator or a cast over an InitPlan's
  Param in a FROM-less select list is not charged (`(select 2)::bigint +
  1` is `0.01..0.02` where PostgreSQL has `0.01..0.03`); a table's select
  list `(select true) and a > 1` is drawn priced at zeros.

**PR 48 (2026-12-26): a FROM-less SELECT's LIMIT is a Limit node.**
Closes RP-2063.
- `create_limit_path` puts a Limit over the one-row Result wherever
  `limit_needed` holds: a non-NULL count, or an OFFSET other than 0 (a
  `LIMIT ALL`, a `LIMIT NULL` and an `OFFSET 0` alone draw none). The
  planned statement carries `preprocess_limit`'s estimates
  (`SelectConstant::limit`: a count of 0 or less counted as 1), and
  `adjust_limit_rows_costs` (`limit_estimate`, RP-319) prices it from the
  Result's estimate (`explain::price_select_constant`). The select list's
  InitPlans hang on the Limit, the top node, and VERBOSE prints the
  `Output` on both. A subquery drawn as an InitPlan gets its Limit too.
- Found by its probes and fixed: a subquery in a LIMIT or an OFFSET was
  never resolved (`resolve_sublinks_in_select` read the targets, WHERE,
  HAVING and ORDER BY), so `limit (select 1)` was typed as text and
  refused with 42804 for every statement.
- Seen by its probes and left: EXPLAIN refuses a negative LIMIT or OFFSET
  (2201W / 2201X), which PostgreSQL raises only when the Limit runs
  (`ExecLimit`), for every statement; EXPLAIN of a LIMIT holding a
  subquery is still refused with 42804, where PostgreSQL draws its
  InitPlan on the Limit; a union arm, a FROM subquery and a CTE over a
  FROM-less LIMIT are drawn unpriced (`Subquery Scan` kept), as without
  one; a table's `a = (select 1 limit 1)` is not an InitPlan (RP-440
  lifts constant subqueries only).

**PR 49 (2026-12-26): a constant ORDER BY key under WITH TIES is no
Sort.** Closes RP-2071.
- `make_pathkeys_for_sortclauses` drops a pseudoconstant key's pathkey
  (`pathkey_is_redundant`, `ec_has_const`) whatever the LIMIT; the planner
  and the plain plan's Sort Key now drop it under WITH TIES too (a
  DISTINCT still keeps it, RP-2072). The Limit finds its ties by the whole
  sort clause (`create_limit_plan`'s `uniqColIdx`, from
  `parse->sortClause`): a pseudoconstant key is equal on every row, so the
  executor's tie test over the keys kept finds the same rows, and with
  none kept every row ties.
- Found by its probes and fixed: under VERBOSE a Limit straight over the
  scan printed a constant output as `(1)`, as the Sort and Limit over a
  scan always had. `set_dummy_tlist_references` keeps a Const entry as
  the Const, not a Var over the scan's entry, so it prints as itself
  (`VerboseScan::constants`, from `folds_to_constant`). An InitPlan's
  output parameter is a Param, not a Const, however its marker folds:
  above the scan it still prints `($0)`, and `(($0 + 1))` for an
  expression over it (`reads_init_plan`; the first cut printed both bare,
  which the targeted run caught in `test_rp_target_initplans.py`).
- Seen by its probes and left: a WITH TIES Limit is drawn unpriced
  (zeros) with or without a constant key; a scan's `1 + 1` output prints
  unfolded, where PostgreSQL prints `2`.

**PR 50 (2026-12-26): an ORDER BY a scalar subquery is an InitPlan.**
Closes RP-2061.
- An ORDER BY key matching no select-list entry is a resjunk target entry
  (`findTargetlistEntrySQL99`), and `SS_process_sublinks` runs over the
  whole target list, so `initplan::lift_targets` now lifts a key's
  uncorrelated sublinks after the select list's and before the WHERE's.
  A key matching a written target takes that target's lifted form. The
  key is the InitPlan's Param, a pseudoconstant whose pathkey
  `make_pathkeys_for_sortclauses` drops.
- The resjunk entry stays in the target list when its pathkey is dropped:
  `Select::junk_keys` carries it into the scan's width and cost
  (`target_cost`), and `VerboseScan::junk_keys` into its VERBOSE Output,
  in sort-clause order. The ported optimizer declines such a plan
  (ComputedOrder) until it carries resjunk entries itself.
- Found by its probes and fixed: a key like `(select true) and false`
  simplified to a bare constant and was refused as "non-integer constant
  in ORDER BY" (it is kept as a `bool` cast, as the select list's are);
  `same_expression` took the `$0` and `$1` markers for one expression (it
  now compares their Param numbers); a dropped constant key such as
  `1 + 1` or `now()` (RP-1747's) was missing from the width and the
  VERBOSE Output; above the scan a resjunk key's `$0` printed bare, where
  PostgreSQL prints `($0)` (it was flagged a Const, as its marker folds;
  `reads_init_plan` now says it is a Param, as PR 49 does for the select
  list).
- Seen by its probes and left: a correlated ORDER BY subquery is not a
  SubPlan, and its Sort Key prints an internal name, `__order0`, where
  PostgreSQL prints `((SubPlan 1))` over the SubPlan (the same before this
  change; RP-2060's mechanism, slice 5); a target `now()` is not
  charged its per-row cost (15.00 against PostgreSQL's 17.50); a scan's
  `1 + 1` output prints unfolded.

**Slice-1 risks:**
- **Selectivity drift** between lowering each conjunct and lowering the
  whole WHERE (`$ne: null` guards, OR forms, the bpchar-bounds
  thread-local).
- **Real `add_path` fuzz.** It can flip exact-tie scenarios that today's
  "cheapest total, then startup" chooser pins.
- **Declines.** Every `planner_table` `None` declines until `estimate_rel_size`
  is modelled.
- **EXPLAIN against EXPLAIN ANALYZE.** They may print different plans until
  slice 2.
- **Planning cost on every driver SELECT.** It is kept under today's guard.
- **Plan-cache templates.** They must substitute parameters into `Query`
  too.
- **Sort ties** fed in a new scan order.

## Risks

- **Row order.** Users and three gauges see the order rows come out in.
  Slice 3 onwards changes it everywhere a join runs. That is the point of
  the port, and also the largest blast radius; the gauges run at every
  slice, not only at the end.
- **Performance.** The current hash-and-loop join is fast for the common
  case. A Merge Join or a NestLoop the cost model picks can be slower here
  than in PostgreSQL, because this server's storage is not PostgreSQL's
  heap. The cost model prices PostgreSQL's machine, so a plan can be right
  and slow. The concurrency and latency benchmarks run at slice 3, and a
  gap is reported to Joe, not tuned away by changing costs.
- **Statistics this server does not keep the same way:** `relpages` /
  `reltuples` after VACUUM, partial samples. Today `planner_table_*` returns
  `None` for them. The port models them as `estimate_rel_size` /
  `vac_update_relstats` do, before slice 3 depends on them.
