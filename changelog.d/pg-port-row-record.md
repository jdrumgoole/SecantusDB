### A row compared within a row is one record comparison

A row comparison whose pair is itself two rows, `((a, b), a) = ((3, 'x'),
3)`, was expanded into the inner rows' columns, printed as `(((a = 3) AND
(b = 'x'::text)) AND (a = 3))` with every cost zero, and run column by
column. PostgreSQL resolves each pair with `make_op`, so the inner pair is
one `record_eq`: the plan prints `(ROW(a, b) = '(3,x)'::record) AND (a =
3)`, a row of constants folded to the record constant `record_out` prints,
and the comparison is priced an operator a pair and sorted by that cost.
Executed, the inner comparison checks every field pair it reaches, as
`record_eq` does, and two such rows in one equivalence class are compared
while planning.

#### Fixed

- `explain select * from e where ((a, b), a) = ((3, 'x'), 3)` prints
  `cost=0.00..20.00 rows=1` and `Filter: ((ROW(a, b) = '(3,x)'::record)
  AND (a = 3))`, as PostgreSQL 15.20 does; a row of constants prints as its
  record constant (`'(1,"x y")'::record`, `'(,"")'::record`) and one that
  reads the table as `ROW(a, 'x')`. `((a, b), a) < ((3, 'x'), 3)` costs
  two operators. Fixes RP-1961
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a scan filtered by a
  row compared within a row]`, `tests/backlog/test_rp_row_record.py`).
- `((a, b), a) = ((3, 'v3'), 3)` raises 42804 `cannot compare dissimilar
  column types text and unknown at record column 2`, and an inner row
  holding an untyped NULL 42883, where they answered as though each column
  were compared alone; two NULL fields of an inner row compare equal.
- Two inner rows equated to different constants gate the plan with
  `One-Time Filter: false` and return no row; two whose fields cannot be
  compared raise `record_eq`'s error while planning.
- A row cast to a composite prints `ROW(e.a, e.b)::w2`, where it was
  parenthesised, each untyped literal as its field's type (`ROW(1,
  'x'::text)::w2`), and a row of constants cast to one is that type's
  constant in a plan (`'(1,x)'::w2`). A stored expression keeps the row
  unfolded: `pg_get_viewdef` prints `ROW(3, 'x')`, as PostgreSQL does.
