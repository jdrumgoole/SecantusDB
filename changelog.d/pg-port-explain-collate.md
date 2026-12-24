### Rust PG server: EXPLAIN prints and prices a COLLATE as PostgreSQL does

`where b collate "C" > 'v3'` printed its Filter as `(...)` in EXPLAIN,
and a COLLATE anywhere in a query left its plan unpriced. The Rust
PostgreSQL server now holds a COLLATE as PostgreSQL 15.20's planner
does. A COLLATE over a constant becomes the constant's collation, and
one of a column's own collation is dropped. Any other becomes a
relabelling, printed `(b)::text`. Each part of a plan prints and prices
it the same way: a filter, a sort key, a grouping key and a join
equality.

#### Fixed

- EXPLAIN prints a COLLATE in a qual, and estimates a comparison under
  another collation than its column's statistics from the histogram's
  bounds, as `ineq_histogram_selectivity` does. Fixes RP-1971
  (`tests/backlog/test_rp_nonnullable.py::test_explain_prints_a_collate`,
  `tests/backlog/test_rp_collate_explain.py::test_explain_of_a_collate`).
- A sort key with a COLLATE, or with a binary-coercible cast, prints
  as PostgreSQL prints it (`b COLLATE "C"`), and is priced. Under
  VERBOSE it is a resjunk entry of the scan's
  (`tests/backlog/test_rp_collate_explain.py::test_explain_verbose_of_a_collate`).
- A sort key names a collation that is not its type's, as
  `show_sortorder_options` does: a column's declared one too, at a
  single table's Sort, a join's Sort and under VERBOSE, while the Group
  Key above it does not. Fixes RP-1820
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_sort_key_names_a_non_default_collation`,
  `tests/backlog/test_rp_collate_explain.py::test_explain_a_sort_key_names_its_collation`).
- `order by b collate "C", b` prints `Sort Key: b COLLATE "C", b`, not
  its synthetic field. Fixes RP-1986
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a sort key under an explicit collate prints the collation]`).
- An index serves a comparison only under the index's collation
  (`IndexCollMatchesExprColl`): `t = 'x1' collate "C"` over an ICU
  column's index is a Seq Scan, and a COLLATE of the column's own ICU
  collation is dropped, so the index serves it with its `Index Cond`.
  Fixes RP-1807
  (`tests/backlog/test_rp_found_rp1070.py::test_an_icu_index_does_not_serve_a_c_comparison`,
  `tests/backlog/test_rp_collate_explain.py::test_explain_an_index_serves_only_its_collation`).
- A GROUP BY key with a COLLATE prints its relabelling (`Group Key:
  (b)::text`).
- A join on `e.b = s.b collate "C"` is a priced Hash Join with `Hash
  Cond: ((s.b)::text = (e.b)::text)`, not an unpriced Nested Loop. Its
  rows are unchanged
  (`tests/backlog/test_rp_collate_explain.py::test_a_collates_rows`).
