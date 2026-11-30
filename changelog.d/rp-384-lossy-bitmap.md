### EXPLAIN ANALYZE of a bitmap past `work_mem` prints its lossy pages and recheck count

`secantusd-pg` now builds a Bitmap Heap Scan's page counts as PostgreSQL's
`tidbitmap.c` does: once the bitmap outgrows `work_mem`, pages go lossy in
the order `tbm_lossify` folds them, and every tuple of a lossy page the
Recheck Cond rejects is counted, as PostgreSQL 15.20 prints them.

#### Fixed

- `explain (analyze) select * from big where b = 7` over 300,000 rows at
  `work_mem = '64kB'` printed `Heap Blocks: exact=1328` and no recheck
  line. It now prints `Rows Removed by Index Recheck: 114504` and `Heap
  Blocks: exact=811 lossy=517`, as PostgreSQL does. This also holds for a
  BitmapOr (its arms share one bitmap), a range qual (whose TIDs arrive in
  B-tree key order) and the structured formats (`Exact Heap Blocks` /
  `Lossy Heap Blocks`). The page table is a slot-for-slot port of
  `simplehash.h`: `murmurhash32`, Robin Hood insertion, backward-shift
  deletion and growth, because the walk order decides which pages fold.
- A bitmap scan that read no page printed `Heap Blocks: exact=0`, where
  PostgreSQL prints no such line.
- A Bitmap Heap Scan with a Filter printed no `Rows Removed by Filter`, and
  a BitmapOr under a WHERE with another conjunct printed no counts at all.
- An Index Scan without a Filter left out `Rows Removed by Index Recheck: 0`
  in a structured format's ANALYZE.
- Fixes RP-384 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a bitmap past work_mem]`,
  with `[analyze of a BitmapOr past work_mem]`, `[analyze of a range bitmap past work_mem]`,
  `[analyze of a bitmap past work_mem, json]`, `[analyze of an empty bitmap]`).
- Fixes RP-1298 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a bitmap heap scan's filter]`,
  with `[analyze of a BitmapOr's filter]`, `[analyze of a lossy bitmap's filter]`,
  `[analyze of an index scan without a filter, json]`).
