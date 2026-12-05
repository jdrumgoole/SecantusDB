### EXPLAIN ANALYZE's Hash memory counts the columns the query above the join reads

`secantusd-pg`'s `EXPLAIN ANALYZE` of a two-table hash join now sizes the
hashed tuples from the join's target list as PostgreSQL 15 builds it
(`build_base_rel_tlists`): the select list's columns once each, then an
ORDER BY column the select list does not take, then the join key.

#### Fixed

- `explain (analyze) select e5.c from e5 join k5 on e5.c = k5.c order by
  k5.b` printed the Hash over `k5` with `Memory Usage: 44kB`, hashing the
  join key alone; PostgreSQL 15.20 prints 48kB, its tuples holding `k5.b`
  for the Sort above. A merge join's sorted sides read the same list.
- A column the select list named twice (`select k5.b, k5.b, e5.c ...`)
  was hashed twice, 51kB where PostgreSQL prints 48kB.
- Fixes RP-1676 (`tests/backlog/test_rp_explain_costs.py::test_hash_memory_of_a_join_sorted_on_its_hashed_side`).
- Fixes RP-2040 (`tests/backlog/test_rp_explain_costs.py::test_hash_memory_of_a_column_selected_twice`).
