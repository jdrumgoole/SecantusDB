### A column under an ICU collation is planned from its statistics and its index

On the Rust PostgreSQL server, an equality, `<>` or `IN` list over a text
column declared with a deterministic ICU or libc collation (`text collate
"en-x-icu"`) now runs as a byte comparison, as PostgreSQL's `texteq` does
under a deterministic collation. Its index serves it, and `EXPLAIN` prices it
from the column's statistics, as PostgreSQL 15 does: a Bitmap Heap Scan at
15.20's costs, where it was an unpriced Seq Scan. ANALYZE now sorts such a
column's sample under its collation, so `pg_stats` shows its histogram and
correlation in that collation's order and `pg_statistic` records the
column's collation.

#### Fixed

- `secantus-pgplan` (`enum_order`): `=`, `<>` and `IN` under a deterministic
  locale collation are no longer rewritten to compare sort keys
  (`__coll_key`). They compare the bytes, which a storage filter and an index
  serve; a nondeterministic collation, citext and arrays still compare keys.
- `secantus-pgplan` (`colstats::scalar_slots_ordered`) and `secantus-pg`
  (`statistic::sort_collation`): ANALYZE sorts a string column under its own
  deterministic collation (`varstr_cmp`), which orders its histogram, measures
  its correlation and orders the tied values of its MCV list. The planner
  reads that correlation (`stats_correlations`), and an equality reads an
  incomplete MCV list sorted this way (`Slots::sorted`).
- `pg_statistic.stacollN` of such a column is its own collation (12860 for
  `en-x-icu`), where it was the default collation's 100.
- Fixes RP-1500 (`tests/backlog/test_rp_found_rp1070.py::test_explain_prices_an_icu_collated_column`,
  `test_explain_prices_icu_comparisons_past_the_mcv_list`,
  `test_analyze_orders_an_icu_column_by_its_collation`; and
  `secantus-pgplan`'s `colstats::tests::a_sample_sorted_by_a_collation_orders_its_slots`).
- Fixes RP-1805 (`tests/backlog/test_rp_found_rp1070.py::test_analyze_records_an_icu_columns_collation`).
- Files RP-1806 (a range over an ICU column is not priced) and RP-1807 (an
  ICU column's index serves a comparison under `COLLATE "C"`, where
  PostgreSQL reads an index only under its clause's collation).
