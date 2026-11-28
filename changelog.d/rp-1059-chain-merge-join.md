### EXPLAIN draws a three-way chain whose first join is a merge join

The Rust PostgreSQL server's `EXPLAIN` now draws a chain of three tables
whose first join the join order search makes a merge join under a hash
join, as PostgreSQL plans it. Before, it drew the chain in its written
order. Each merge input is read through the index leading with its key,
or sorted on it. The scan is an `Index Only Scan` when the index holds
every column the side reads, its WHERE included. The inner input is read
through a `Materialize` when the search's path is. An index-only scan of
a vacuumed table is priced with its heap fetches cut by the visibility
map, as `cost_index` does. The search no longer keeps a merge join at
the top of the chain for an order nothing above uses. Like PostgreSQL,
it now keeps the plan that starts sooner when the totals tie. In
randomised sweeps of 500 chains against PostgreSQL 15.20, plans matching
rose from 283 to 365 and from 271 to 364 over analysed tables, and from
292 to 379 over vacuumed ones. No plan or row order that matched before
stopped matching.

#### Fixed

- `explain select e.b, s.c from e join s on e.a = s.a join k on k.a = e.a`
  over analysed tables, `s` thirty rows, was drawn as written. It is now
  `e` against a Hash of the Merge Join of `k`'s Index Only Scan and a
  sorted `s`, as PostgreSQL draws it. Fixes RP-1059, part
  (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges a pair whose key ranges differ],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges a pair through an index scan],
  tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join merges a pair with a filtered sorted side],
  tests/backlog/test_rp_explain_costs.py::test_a_three_way_chain_over_vacuumed_tables)
- A three-way chain over vacuumed tables could return its rows in the
  order of a merge join at the top of the chain. That plan ties with
  PostgreSQL's on total cost, and PostgreSQL keeps the hash join, which
  starts sooner. It now returns them in PostgreSQL's order
  (tests/backlog/test_rp_explain_costs.py::test_a_three_way_chain_over_vacuumed_tables).

#### Filed

- RP-1299: a priced two-table merge join prints `Index Scan` for an input
  PostgreSQL reads with an index-only scan.
