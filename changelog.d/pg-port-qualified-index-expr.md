### An indexed expression written through an alias reads its index

`select * from x y where lower(y.t) = 'x5'`, with an index on
`lower(t)`, was a Seq Scan filtering every row: the operand was matched
with the index's expression by its text, and `lower(y.t)` is not
`lower(t)`. A column written with its relation's name or alias now
matches, as PostgreSQL's `match_index_to_operand` compares expressions,
so the scan reads the index and EXPLAIN prints PostgreSQL 15.20's `Index
Scan` with its `Index Cond: (lower(t) = 'x5'::text)`. A join's scan reads
the index the same way.

#### Fixed

- A comparison of an indexed expression qualified by its table's name or
  alias is the index's condition. Fixes RP-1792
  (`tests/backlog/test_rp_found_rp1070_expr.py::test_a_qualified_indexed_expression_reads_its_index`).
