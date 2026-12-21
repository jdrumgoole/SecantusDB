### The PostgreSQL server answers and prints `= ANY` of an array as PostgreSQL does

An untyped array compared with an integer primary key returned the wrong
rows: `id = any('{1,3}')` returned none and `id <> all('{1,3}')` every
row, because the key is stored under another name and the literal's
element type was looked up by the column's name, missed, and read as
`text`. EXPLAIN now prints an indexed `= ANY` of an array, the IN list's
own form, as the index condition PostgreSQL 15 prints, and keeps an index
column's conditions in the order the WHERE wrote them.

#### Fixed

- `col <op> ANY / ALL ('{...}')` over an integer primary key reads the
  literal as integers: `= ANY`, `<> ALL`, `< ANY`, `= ALL` and `> ALL`
  return PostgreSQL's rows
  (`tests/test_rust_pgserver_slice.py::test_an_untyped_array_over_an_integer_key_is_read_as_integers`).
- Fixes RP-1804: an indexed `n = ANY (array)` is the scan's `Index Cond`
  (a Bitmap Heap Scan's `Recheck Cond` and its Bitmap Index Scan's
  `Index Cond`), not a `Filter`
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_any_of_an_array_is_an_index_cond`).
- An untyped `= ANY ('{...}')` prints as the array of the column's type,
  `'{1,2}'::integer[]`; it printed no condition at all, the rest of the
  WHERE included.
- `= ANY` of an empty array is priced as `scalararraysel` prices it, one
  row and no operator a row, where it was a zero-cost, zero-row scan; and
  as an index condition it proves every other clause, which leaves the
  scan's `Filter` (`predtest` reads `= ANY` of a constant array as the OR
  of its elements' equalities, an empty one FALSE).
- Fixes RP-1787: an index scan's `Index Cond` lists a column's conditions
  in `baserestrictinfo`'s order, as written with each `column = constant`
  after the rest, not by cost
  (`tests/backlog/test_rp_explain_costs.py::test_plan[an index cond keeps the where's order]`).
