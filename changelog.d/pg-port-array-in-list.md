### An IN list of arrays is the OR of its comparisons

`select b from a where t in (array[1, 1], array[2, 1])`, over an indexed
`t int[]`, was one Bitmap Index Scan with the whole OR as its Index Cond.
PostgreSQL builds a list compared as one array only over the members' array
type, and an array type has none, so it makes the list the OR of its `=`
comparisons. EXPLAIN now plans it as that OR: PostgreSQL 15.20's BitmapOr,
an arm per member (`cost=8.88..26.48 rows=40`). A NOT IN is the AND of its
`<>` comparisons, and a NULL member folds as it does in the OR written out.

#### Fixed

- An IN or NOT IN list over an array column is planned as the OR or AND of
  its comparisons, as PostgreSQL 15.20's `transformAExprIn` builds it.
  Fixes RP-1816
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_an_in_list_of_arrays_is_a_bitmap_or`,
  `tests/backlog/test_rp_array_in_list.py`).
