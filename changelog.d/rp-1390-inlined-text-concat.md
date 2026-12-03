### EXPLAIN prints and prices a concatenation of a non-string value

`a || 'x'` over an integer `a` is PostgreSQL's `anytextcat`, a SQL
function the planner inlines to `(a)::text || 'x'::text`. The Rust
PostgreSQL server's EXPLAIN now prints that cast, as PostgreSQL does, and
charges it. A join on such a concatenation printed no condition at all
under an unpriced Hash Join; it is now PostgreSQL's priced Merge Join. A
WHERE printed `Filter: (...)`; it now prints the condition, priced. A scan
filter comparing two expressions of one row (`upper(b) = b`, `(a + 1) <
a`) is now priced with the selectivities PostgreSQL gives a comparison
with no constant side, and placed after cheaper quals as PostgreSQL
places it.

#### Fixed

- `secantus-pgplan` (`ruleutils`): under the planner's constant folding,
  `anynonarray || text` and `text || anynonarray` print the non-string
  operand cast to text, and an untyped literal beside an integer types
  as text. A type with a `||` of its own (`bytea`, `varbit`, `tsvector`)
  keeps it (`funcsig::has_own_concat`).
- `secantus-pgplan` (`joins::concat_coercions`, `key_expr_ops`): a join
  key or join filter is charged the cast the inlined function adds (an
  output and an input function for `int4`), and a join key the coercions
  its operators add.
- `secantus-pgplan` (`expr_side`, `expr_qual`) / `secantus-pg`
  (`expr_selectivity`): a scan filter whose two sides both read the row,
  one an expression, is priced at `eqsel`'s `DEFAULT_EQ_SEL`, `neqsel`'s
  complement or `DEFAULT_INEQ_SEL`. An equality of that kind that shares
  a member with another equality, which PostgreSQL merges into one
  equivalence class, stays unpriced (`merges_class`).
- Fixes RP-1390 (tests/backlog/test_rp_explain_costs.py::test_plan[a join on an integer concatenated with a literal prints its condition],
  tests/backlog/test_rp_explain_costs.py::test_plan[a filter on an integer concatenated with a literal is printed]),
  with `ruleutils::inlined_concat` and `funcsig::tests::own_concatenations`.
- Fixes RP-1936 (tests/backlog/test_rp_explain_costs.py::test_plan[a merge join on two numeric expressions is charged their coercions]):
  a merge join on `e.a + 1.5 = e2.a + 0.5` charged neither key's
  `numeric(int4)`.
- Filed RP-1933 (a select list's coercions and casts are not charged),
  RP-1934 (equalities sharing a member are not merged into one class)
  and RP-1935 (a join on a bare key the comparison coerces is unpriced).
