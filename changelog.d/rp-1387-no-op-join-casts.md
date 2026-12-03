### Rust PostgreSQL server: EXPLAIN plans a join on a cast that adds no work as PostgreSQL does

`secantusd-pg`'s EXPLAIN now plans and prices a join whose key is cast to
the type it already has (`e.a::int = e2.a` over an integer `a`), or
relabelled between `text` and `varchar` (`(e.b || 'x')::varchar = e2.b`),
as PostgreSQL 15 does: as a Hash or Merge Join on the operand itself.

#### Fixed

- A join on a cast to the operand's own type was an unpriced Nested Loop.
  PostgreSQL's `coerce_type` builds no node for such a cast, so the key is
  the column or expression itself: `Hash Join (cost=27.50..56.25 rows=1000
  width=14)`, `Hash Cond: (e.a = e2.a)`. EXPLAIN's pass that collapses
  relabels now drops these casts too, in a join's ON and in the WHERE, a
  cast of a cast included. Casts that change something are kept: one that
  drops a column's type modifier (`n2::numeric` over a `numeric(10,2)`), and
  one from a domain column to its base type.
- A binary-coercible string cast of an operator expression compared as
  `text` (`(e.b || 'x')::varchar = e2.b`) was an unpriced Nested Loop. The
  relabel collapse took only a column, and now also takes an operator
  expression: `Merge Join (cost=129.66..224.66 rows=5000 width=14)`.
- Fixes RP-1387 (`tests/backlog/test_rp_explain_costs.py::test_plan[a join on a cast of a column to its own type is a hash join]`,
  `[a join on a cast of an expression to its own type is a hash join]`,
  `[a join on a binary coercible cast of an expression is a merge join]`).
  Files RP-1920: a domain column cast to its base type is planned as no
  cast (an unpriced Nested Loop, and a WHERE that does not print the cast).
