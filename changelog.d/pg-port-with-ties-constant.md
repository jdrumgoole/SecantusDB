### A constant ORDER BY key under WITH TIES is no Sort

`EXPLAIN select a, 1 as x from e order by x fetch first 1 rows with ties`
drew a `Sort` by `(1)` under the `Limit`. PostgreSQL leaves a constant's
sort key out under WITH TIES as it does under any other LIMIT, and its
Limit finds the ties by the whole ORDER BY; a constant is equal on every
row, so the rows are the same. The PostgreSQL server's `EXPLAIN` now draws
the `Limit` straight over the scan, or a `Sort` by the other keys.

Under `EXPLAIN (VERBOSE)` a constant in the select list now prints as
itself on the `Sort` and `Limit` above the scan (`Output: a, 1`), where it
printed in parentheses as a reference to the scan's entry. A scalar
subquery's `$0` is not a constant, and keeps its parentheses.

#### Fixed

- Fixes RP-2071 (`tests/backlog/test_rp_found_rp1747.py::test_with_ties_over_a_constant_key_sorts_nothing`,
  `tests/backlog/test_rp_with_ties_constant_key.py`).
