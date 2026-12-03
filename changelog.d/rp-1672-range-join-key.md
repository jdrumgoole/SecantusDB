### A three-way join with a range on an indexed join key returns its rows in PostgreSQL's order

Fixes RP-1672
(`tests/backlog/test_rp_found_rp1322.py::test_a_range_on_a_join_key_is_searched`).

#### Fixed

- `select e.a, k.a, k2.a from e join k on e.b = k.b join k k2 on k2.a =
  e.a where k2.a < 3 and k.a < 25` ran in its written order and returned
  `(1, 1, 1), (1, 11, 1), ...`; with RP-1356's Index Only Scan on a side
  bounded on an indexed key it returns PostgreSQL 15.20's `(1, 1, 1),
  (2, 2, 2), (1, 11, 1), ...`.
