### An array built from a column is priced

A comparison of an array column with an `ARRAY[...]` that reads the row,
`t = array[b, 1]`, was drawn with every cost zero. PostgreSQL makes the
constructor an ArrayExpr, charged nothing over its elements, and with the
relation on both sides of the comparison estimates it by `eqsel`'s default:
`Seq Scan on a (cost=0.00..42.00 rows=10)` over 2,000 rows, as now here.
The equality joins an equivalence class of its own and is printed after
the WHERE's other clauses.

#### Fixed

- `explain select b from a where t = array[b, 1]` is `Seq Scan on a
  (cost=0.00..42.00 rows=10 width=4)`, as PostgreSQL 15.20 plans it; `<>`
  is `rows=1990`, `<` `rows=667`, and `array[(b + 1), 1]` costs the `+`
  too. Fixes RP-1818
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_prices_an_array_built_from_a_column`,
  `tests/backlog/test_rp_array_from_a_column.py`).
- `t = array[b, 1] and b < 100` prints `Filter: ((b < 100) AND (t =
  ARRAY[b, 1]))`, PostgreSQL's order; a text array (`u = array[c, 'y']`)
  and a bigint one with an integer literal (`e = array[d, 2]`, printed
  `ARRAY[d, '2'::bigint]`) are priced alike, and so are an Aggregate, a
  Limit and a join over such a scan.
