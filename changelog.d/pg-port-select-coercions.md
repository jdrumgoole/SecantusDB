### A select-list expression is charged its coercions and casts

EXPLAIN priced a select-list entry or a computed sort key as though every
operator were one function over its operands as written. PostgreSQL also
charges the coercions an operator adds: `a || 'x'` over an integer is the
inlined `anytextcat`, an `int4out` and a `textin` beside `textcat`, and
`a + 1.5` converts `a` to numeric first. It charges the entry's casts too. The
Rust PostgreSQL server now prices an entry over its typed tree, as it already
priced a join key. A cast is priced at its function's `procost`, or at an I/O
conversion's two functions; a binary-coercible relabelling costs nothing, and
a type modifier adds its length-coercion function.

#### Fixed

- `explain select a || 'x' from e` over an integer `a` is `cost=0.00..22.50`,
  `a + 1.5` `0.00..20.00`, and `a::text || 'x'` is priced, as PostgreSQL
  15.20 prices them; an ORDER BY on `a || 'x'` under a select list of `b ||
  'x'` is its `Sort (cost=74.83..77.33)` over a `25.00` Seq Scan. Fixes
  RP-1933
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a select list concatenating an integer is charged its cast]`,
  `tests/backlog/test_rp_select_list_costs.py`).
- A select-list cast of a column (`a::text`, `a::int8`, `a::text::int4`) is
  priced, where the whole plan printed zero costs; `b::text` over a text
  column is the column itself, its width its statistics'; `b::varchar(3)` and
  `a::numeric(10,2)` cost their length coercion and are 16 bytes wide, as
  `get_typavgwidth` sizes a numeric or bit type's modifier.
- `select a::text from e order by a::text` counts the key once, as the
  select-list entry it is.
- A join on a domain column cast to its base type, `dd join e on dd.a::int
  = e.a`, is PostgreSQL 15.20's `Hash Join (cost=27.50..56.25 rows=1000)`,
  `Hash Cond: ((dd.a)::integer = e.a)`, where it was an unpriced Nested
  Loop: the cast is a RelabelType of the column. Fixes RP-1920 in part
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a join on a domain
  column cast to its base type is a hash join]`); a WHERE's cast is still
  printed without it.
