### Rust PG server: a LEFT JOIN whose WHERE fixes several of its outer keys, or a varchar key joined to a text one, is PostgreSQL's priced plan

`explain select * from e left join k on e.a = k.a and e.b = k.b where
e.a = 3 and e.b = 'v3'` now prints the plan PostgreSQL 15 chooses, with its
costs: a `Nested Loop Left Join` whose nullable side is filtered by both
constants (`Index Cond: (a = 3)`, `Filter: (b = 'v3'::text)`). Both clauses
count as redundant, so each has selectivity 1, and they print ahead of the
clauses nothing fixes, in the ON's order. The same holds where one outer
key is joined to several inner columns (`t.a = u.a and t.a = u.c where
t.a = 3` filters `u` by `((a = 3) AND (c = 3))`), and for the anti join
that `u.a is null` reduces such a join to. A `varchar` key joined to a
`text` one is compared as `text`, as PostgreSQL's `texteq` compares it, so
a LEFT join of the two whose outer key the WHERE fixes now carries the
constant to the other side. Each side's filter casts the key only where
the key is a `varchar` (`(a)::text = 'v3'::text`). Before, each of these
was an unpriced Hash Left Join, and the varchar/text join left the
nullable side unfiltered.

#### Fixed

- Fixes RP-1595 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join's fixed outer key beside another fixed one])
  in part, with [a left join's fixed outer key joined to two inner
  columns] and [a left join's fixed varchar outer key and a text inner
  one]. Four more scenarios pin the variants that were measured. Still
  open in RP-1595: a fixed outer key beside an index that offers a
  parameterized or presorted path, and an ORDER BY on a further join key.
  Filed while working it: RP-2022 (two keys a WHERE sets equal to one
  constant print in the order written, not their merged class's) and
  RP-2023 (a class constant over a `varchar` key joined to a `text` one
  is an unpriced Hash Join).
- Fixes RP-1491 (tests/backlog/test_rp_explain_costs.py::test_plan[a join relabelling a varchar is a priced hash join])
  in part: a join of a `varchar` key to a `text` one is a priced Hash
  Join on `((s.b)::text = e.b)`. Joins that coerce a side to `float8` or
  `numeric` stay open.
