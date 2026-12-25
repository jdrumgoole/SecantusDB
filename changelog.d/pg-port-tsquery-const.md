### Rust PG server: a text-search constant prints as its output, and its operators resolve as PostgreSQL's

EXPLAIN printed a tsquery constant as written (`'a'::tsquery`), and a
filter on a text-search operator (`c::tsvector @@ 'a & !b'::tsquery`)
as `(...)`. The Rust PostgreSQL server now prints such a constant as
PostgreSQL 15.20 does, the type's output quoted again
(`'''a'''::tsquery`). It resolves the text-search operators from
PostgreSQL's operator catalogue: `@@`, `@@@`, `@>`, `<@`, `&&`, `||`,
`<->` and `text @@ text`. An untyped literal takes the type the
operator's other operand leaves it.

#### Fixed

- A tsquery or tsvector constant prints as `tsqueryout` /
  `tsvectorout` give it, in EXPLAIN and in a view's definition. Fixes
  RP-1781
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a tsquery constant prints as its output]`,
  `tests/backlog/test_rp_text_search_explain.py::test_explain_prints_a_text_search_constant`).
- A filter or select-list entry on a text-search operator prints as
  PostgreSQL prints it, its operands coerced to the operator's inputs
  (`(v)::text @@ '''a'''::tsquery` over a varchar, `'a b'::text @@
  (c)::tsquery`), not as `(...)`
  (`tests/backlog/test_rp_text_search_explain.py::test_explain_verbose_prints_a_text_search_constant`).
- `tsvector || 'x'`, `tsquery || 'b'`, `jsonb || '{...}'` and `bytea ||
  '\x02'` keep their type beside an untyped literal, as
  `binary_oper_exact` resolves them, where they were typed as text: a
  comparison of the result (`(c::tsvector || 'x') = 'a'::tsvector`) was
  refused with `42883 operator does not exist: text = tsvector`
  (`tests/backlog/test_rp_text_search_explain.py::test_a_text_search_operators_answer`).
- `'a b' @@@ 'a'::tsquery` reads its untyped document as a tsvector, the
  only `@@@` candidate over a tsquery, and is true; it was parsed as text
  by `to_tsvector`, whose stop words left it false. `text @@@ tsquery` is
  42883 `operator does not exist`, as PostgreSQL's catalogue has no `@@@`
  over text
  (`tests/backlog/test_rp_text_search_explain.py::test_a_text_search_operator_is_refused_over_text`).
