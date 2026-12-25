### A partial index's predicate is proved through its operator

A partial index was a path only where the WHERE held its predicate's
conjuncts as written. PostgreSQL's `predicate_implied_by` proves a conjunct
from a clause on its column through the B-tree implication table
(`operator_predicate_proof`): with `create index r_pos on r (a) where a >
500`, `where a > 600` reads `r_pos`, and with `p_part on p (a) where b =
'v1'`, `where b = 'v1' and b <> 'v2'` reads `p_part` with no filter at all,
since the predicate implies the `<>` too (`check_index_predicates` leaves
an implied clause out of `indrestrictinfo`). The constants are compared
under the column's operator family: integers, `float8` and `numeric` by
value, text under the column's collation; an `IN` list of at most 100
values is the OR of its equalities, a `NOT IN` the AND of its `<>`.

#### Fixed

- `explain select * from p where b = 'v1' and b <> 'v2'` is `Index Scan
  using p_part on p (cost=0.14..13.64 rows=90 width=7)`, as PostgreSQL
  15.20 plans it, where it was a Seq Scan. Fixes RP-1949
  (`tests/backlog/test_rp_explain_costs.py::test_plan[a clause a partial
  index's predicate implies by its operator]`,
  `tests/backlog/test_rp_partial_predicate_proof.py`).
- A range implies a wider one (`a > 600`, `a between 600 and 700`, `a in
  (600, 700)` reading `r_pos`), an equality implies a `<>` and an `IS NOT
  NULL` of its column, and a predicate the WHERE contradicts or does not
  prove is no path, each planned and priced as PostgreSQL does.
- A partial index whose predicate the storage filter cannot express (a
  text range under an ICU collation) no longer stops every other partial
  index of its table from being weighed: `f where a > 900`, with `f_a on f
  (a) where a > 500` beside such an index, is PostgreSQL's `Index Scan using
  f_a`, where it was a Seq Scan. A predicate on columns the WHERE does not
  name is no path, whatever it says.
