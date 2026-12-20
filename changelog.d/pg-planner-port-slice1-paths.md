### The PostgreSQL server's planner port plans single-table SELECTs, compared beside the old planner

The port of PostgreSQL 15's optimizer (`tasks/plan-pg-planner-port.md`)
now plans a single-table SELECT end to end:
- the sequential scan;
- each index's plain or index-only scan, in either direction;
- `create_index_paths`' bitmap candidates, including a BitmapOr for an
  `OR`, under one Bitmap Heap Scan over `choose_bitmap_and`'s pick;
- `add_path` with PostgreSQL's fuzzy cost and pathkey comparison;
- a presorted path or a Sort for ORDER BY, and a Limit over each;
- `create_plan`.

The old planner still plans and runs every statement.

#### Added

- `SECANTUS_PG_PLANNER=diff`: an EXPLAIN of a SELECT the port takes is also
  planned by the port, and its plan is appended as one JSON line, beside the
  statement's text, to the file `SECANTUS_PG_PLANNER_DIFF_FILE` names. On a
  27-EXPLAIN probe, the port's plans match PostgreSQL 15.19's exactly
  (nodes, indexes, costs, rows, widths) on all 27; the old planner's match
  on 24. `tests/planner_port_diff.rs` pins the 27.
- The server's `PlannerCatalog` (`get_relation_info`): a plain table's size,
  each column's statistics and selectivity facts, and its B-tree and hash
  indexes with their real pages and heights. Anything else (a view, a
  partitioned or inheritance parent, row-level security, another index
  kind) is declined by name.

#### Changed

- `predtest`, the conjunction selectivity and the cost model's quals move to
  `secantus-pgplan`'s optimizer, and the old planner calls the moved code.
  No behaviour change.
- RP-202's and RP-286's cancel tests print the server's cancel trace when
  the statement does not answer 57014 at all, not only when it answers
  late (RP-571's watch item: one gate run answered `ok` under load).
