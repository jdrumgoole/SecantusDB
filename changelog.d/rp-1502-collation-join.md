### Rust PostgreSQL server: EXPLAIN prices a join of keys of two collations, and prints its relabelled key

An inner join of a default-collation text column with a `collate "C"` one
(`a.a = b.t`) compares under `"C"`, the collation PostgreSQL derives when
the default meets another implicit one. `EXPLAIN` now prices that join as
PostgreSQL 15.20 does and prints its clause as `((a.a)::text = b.t)`.

#### Fixed

- A hash join of keys of two collations was unpriced whenever either key
  was indexed. An index serves a clause only under the clause's own
  collation (`IndexCollMatchesExprColl`). The join now derives that
  collation (`select_common_collation`: the default yields to any other
  implicit collation). It drops the index of the side that does not share
  it and weighs the other side's index, so the hash, merge and
  parameterized paths are priced: `Hash Join (cost=90.51..129.02 rows=1
  width=4)`, and a `Nested Loop` probing the `"C"` index where that is
  cheaper.
- An inner join's equality (an ON, or a comma join's WHERE) between two
  such columns is printed as its equivalence class leaves it
  (`canonicalize_ec_expression`): the default-collation member is
  relabelled to the class's collation, `Hash Cond: ((a.a)::text = b.t)`
  and `Index Cond: (t = (a.a)::text)`. An outer join's clause, which makes
  no class, is printed as written.
- `42P22 could not determine which collation to use for string
  comparison` now carries PostgreSQL's hint, "Use the COLLATE clause to
  set the collation explicitly."
- Fixes RP-1502 in part
  (`tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_join_of_two_collations`,
  `test_a_join_of_two_collations_probes_the_shared_index`). Its join filter
  on an indexed string key stays open. Fixes RP-1821
  (`tests/backlog/test_rp_found_rp1070.py::test_an_indeterminate_collation_carries_its_hint`).
  Files RP-1819: a semi join of keys of two collations is unpriced and its
  key not relabelled. Files RP-1820: a Sort Key under a non-default
  collation does not print `COLLATE "C"`.
