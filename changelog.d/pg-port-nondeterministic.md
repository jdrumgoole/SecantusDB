### A column under a nondeterministic collation is estimated, and its indexes serve it

Over `t text collate ci` (`deterministic = false`), a hash index on `t` was
never used: `select t from h where t = 'A'` was a Seq Scan priced at nothing,
where PostgreSQL 15.20 reads the index, `Index Scan using h_t (cost=0.00..8.02
rows=1)`, and finds `'a'`. A B-tree over such a column was not used either,
and its comparisons were unpriced. ANALYZE also counted `'A1'` and `'a1'` as
two values, where the collation calls them one.

#### Fixed

- An index over a column under a nondeterministic collation is planned as
  the column's, as PostgreSQL's is, and a hash index over one hashes as
  `hashtext` does under the collation, ICU's sort key.
- EXPLAIN estimates such a column's comparisons with constants, equality and
  IN lists included, under the collation.
- ANALYZE sorts such a column's sample under the collation and counts the
  values it calls equal as one, so `pg_stats` is PostgreSQL's on mixed-case
  data.

Fixes RP-1838
(`tests/backlog/test_rp_found_rp1436.py::test_a_hash_index_serves_a_nondeterministic_collation`,
`tests/backlog/test_rp_nondeterministic_collation.py`).
