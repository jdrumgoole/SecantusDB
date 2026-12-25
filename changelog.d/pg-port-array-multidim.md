### A multi-dimensional array constant is folded and priced

`select b from a where t = array[[1, 1]]`, over an indexed `t int[]`, printed
`Filter: (t = ARRAY['{1,1}'::integer[]])` with every cost zero, and the
literal `'{{1,1}}'` was unpriced too. PostgreSQL folds an `ARRAY[...]` of
constant arrays to one constant, `'{{1,1}}'::integer[]`, and estimates the
comparison over the column's statistics: PostgreSQL 15.20's `Index Scan using
a_t on a (cost=0.28..8.29 rows=1)`, as now here.

#### Fixed

- A multi-dimensional `ARRAY[...]` of constants prints as the one array
  constant it folds to, and its comparison with an array column is
  estimated: its statistics key orders it as `array_cmp` does, the elements
  then the dimensions. Fixes RP-1817
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_a_two_dimensional_array_key`,
  `tests/backlog/test_rp_array_multidim.py`).
