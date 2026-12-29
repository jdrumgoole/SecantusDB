### Rust PG server: on Windows, every ordering use of a libc collation compares as PostgreSQL does

On Windows PostgreSQL compares under a libc collation with `_wcscoll_l`, an
order no Windows sort key reproduces, so `secantusd-pg` compares there
instead of keying. Four uses were still refused with `0A000`: the
`ORDER BY` of a grouped query, an ordered-set aggregate's `WITHIN GROUP`,
`IN` over arrays, and a partition's bounds. Each now answers as PostgreSQL
15.20 for Windows does, which closes the item.

Three things found on the way are wrong on every platform and are fixed
with it: an ordered-set aggregate ordered under any collation answered the
collation's internal sort key in place of the value, a number under
`COLLATE` in an `ORDER BY` was read as an output position, and a window
function over a grouped query lost a grouped expression, a `GROUP BY`
position and an `ORDER BY` naming an output column.

#### Fixed

- A grouped query's `ORDER BY x COLLATE "en_US.utf8"` on Windows (also
  beside `HAVING`, `ROLLUP`, a grouped expression, a `GROUP BY` position,
  `LIMIT` / `OFFSET` and a column declared under the collation): the
  grouping runs as a query of its own and the sort above it compares its
  keys, as PostgreSQL's Sort above the aggregate does.
- `percentile_disc`, `mode` and the hypothetical-set aggregates (`rank`,
  `dense_rank`, `percent_rank`, `cume_dist`) `WITHIN GROUP (ORDER BY x
  COLLATE ...)`: the rows sort by the collation's key, kept beside the
  argument, and the aggregate answers from the argument. Under an ICU
  collation `percentile_disc` and `mode` returned the key's hex text, and a
  hypothetical row compared its text with the keys, on every platform.
- `ARRAY[...] COLLATE "en_US.utf8" IN (...)` and `NOT IN` on Windows: the
  OR of the `=`s (the AND of the `<>`s), each `array_eq`'s.
- `PARTITION BY RANGE` / `LIST` over a column of such a collation on
  Windows: bounds are compared by `_wcscoll_l` for the overlap and empty-
  range checks, and a row is routed the same way. A comparison that raises
  is the statement's error.
- `ORDER BY 2 COLLATE "C"` is `42804 collations are not supported by type
  integer` (`numeric`, `bigint`, `boolean` likewise): it sorted by nothing
  and answered.
- A window function over a grouped query: `GROUP BY lower(x)` with
  `lower(x)` in the select list (`42803`), `GROUP BY 2` where the second
  target is not the first one read, and `ORDER BY n` naming an output
  column (`42703`).

Fixes RP-2116
(tests/backlog/test_rp_2116_windows_libc_collation.py::test_every_ordering_use_of_a_moved_libc_collation_compares_on_windows,
`::test_a_partition_bound_under_a_moved_libc_collation_compares_on_windows`,
`::test_what_closing_rp_2116_found_on_every_platform`).
