### EXPLAIN ANALYZE counts a comma join's Hash memory in its target list's order

The Rust PostgreSQL server's `EXPLAIN ANALYZE` of a join planned as joined
rows (`select e.b, k.b from e, k where e.a = k.a`) now prints the Hash's
`Memory Usage` PostgreSQL 15.20 prints, as it already did for the same join
written with `JOIN ... ON`.

#### Fixed

- The scan under a joined-rows Hash or Sort laid out its stored tuples in
  the table's column order. PostgreSQL lays them out in the target list's
  order: the columns the query reads above the join, in the order its
  text reads them (`build_base_rel_tlists`), then the join's keys
  (`distribute_qual_to_rels`). For `k (a int primary key, b text)` that is
  `(b, a)`, which aligns the integer and stores a byte more per tuple than
  `(a, b)`, so 1,000 rows printed `Memory Usage: 47kB` for PostgreSQL's
  `48kB`, under a Sort over the join as well.
- Fixes RP-1173 (`tests/backlog/test_rp_explain_costs.py::test_plan[analyze of a comma join counts its hash table's memory]`).
