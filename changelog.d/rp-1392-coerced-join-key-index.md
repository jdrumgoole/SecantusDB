### EXPLAIN no longer probes an index with a join key its comparison coerces

`e.a + 1.5 < k.a` is PostgreSQL's `numeric < numeric`, so the integer
key `k.a` is compared as `(k.a)::numeric`, which no index on `k.a`
serves. The Rust PostgreSQL server's EXPLAIN priced that join as a
probe of `k_pkey`. It now plans PostgreSQL's Nested Loop over a
Materialize of a Seq Scan, with the comparison as the Join Filter. A
cross-type comparison that leaves the key uncoerced (`int48gt`) still
probes the index. A join inequality whose other operand casts the other
side's key (`e.a::bigint < k.a`) was unpriced; it is now PostgreSQL's
priced index probe, `Index Cond: (a > (e.a)::bigint)`.

#### Fixed

- `secantus-pgplan` (`joins::key_bounds`, `inequality_keys`,
  `operator_coerces`): a key the operator coerces to an input type that
  is not binary coercible from its own (`oper_select_candidate`) is
  neither a bound nor an index operand, as `match_index_to_operand`
  strips only a RelabelType. A cast of a key counts as the key only when
  it is binary coercible.
- `secantus-pgplan` (`joins::cast_bound_operand_cost`): an index bound
  whose operand casts a column is charged the cast's function and its
  operators' coercions.
- Fixes RP-1392 (tests/backlog/test_rp_explain_costs.py::test_plan[a join inequality that coerces an indexed key does not probe its index]),
  with `test_plan[a join inequality over a wider integer still probes the key's index]`
  and the two `float8` scenarios beside it.
- Fixes RP-1943 (tests/backlog/test_rp_explain_costs.py::test_plan[a join inequality of a cast key probes the other key's index],
  tests/backlog/test_rp_explain_costs.py::test_plan[a join inequality of a key cast narrower probes the other key's index]),
  found while working RP-1392: a join inequality over a function cast of
  a key was unpriced.
