### Rust PG server: an IN, EXISTS or NOT EXISTS that coerces a side is planned as a join

Where `=` has no operator over the two types as they are, PostgreSQL casts
one side (`int4 = float8` is `float8 = float8`) and plans the subquery as a
join on that cast. The server's EXPLAIN declined the comparison and printed
an unpriced Seq Scan. It now resolves the operator as PostgreSQL does and
puts the cast over the side it coerces. The join is priced where both
columns have statistics; a numeric column's values have none here, so its
join is drawn unpriced. The rows returned do not change.

#### Fixed

- `explain select * from e where a in (select a from f)`, over a float8
  `f.a`, prints PostgreSQL 15's `Hash Semi Join (cost=28.50..52.38 rows=500
  width=7)` on `((e.a)::double precision = f.a)`. The EXISTS form prints
  the same plan and the NOT EXISTS form a priced `Hash Anti Join`. With the
  inner side coerced, the IN is the `Hash Join` over its `HashAggregate`,
  grouped by the cast.
- A side may be a cast of a column to any built-in type (`a::real in
  (select a from f)`), and an expression may be coerced (`a + 1 in (select
  a from f)`).
- A `varchar` side prints as PostgreSQL's `(s.b)::text`. Against a `text`
  side it was not planned as a join; against another `varchar` the cast was
  missing.
- A join or a subquery comparing a `real` with a `double precision` column
  is priced, where every cost printed zero.
- A join or a subquery comparing an expression over a table of fewer than
  200 rows takes the table's rows as its distinct count, as
  `get_variable_numdistinct` does, not 200: `t join t t2 on t.a + 1 = t2.a`
  over 30 rows estimates `rows=30`, not 4.
- A subquery comparing two values of a type with no hashable `=` (`money`,
  `bit`, the geometric types, `tsvector`) no longer prints a `Hash Semi
  Join`, which PostgreSQL cannot use there.

Fixes RP-411, in part (tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery coercing its outer side is a hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery coercing its inner side is a hash join over its aggregate], tests/backlog/test_rp_explain_costs.py::test_plan[an exists coercing its outer side is a hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[a not exists coercing its outer side is a hash anti join], tests/backlog/test_rp_explain_costs.py::test_plan[a not exists coercing its inner side is a hash anti join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery coercing an expression is a hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery comparing a cast to real with a float8 is a hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery across the float types is a priced hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[a join across the float types is a priced hash join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery of an integer over a real is a hash semi join], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery relabelling its inner side keeps its statistics], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery over two varchar columns relabels both])
Fixes RP-1490 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on an expression over a small table], tests/backlog/test_rp_explain_costs.py::test_plan[a join hashing an expression over a small table], tests/backlog/test_rp_explain_costs.py::test_plan[an in subquery coercing a small table's column], tests/backlog/test_rp_explain_costs.py::test_plan[an anti join on an expression over a small table])
