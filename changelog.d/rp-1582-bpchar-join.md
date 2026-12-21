### A join on `bpchar` columns ignores their trailing blanks

A two-table join that listed its columns, with an ON comparing `bpchar`
columns, compared the stored values bytewise, so `'m'` met no `'m  '`;
PostgreSQL's `bpchareq` ignores trailing blanks. MERGE's WHEN MATCHED,
which runs that join, missed the row too.

#### Fixed

- A join whose ON names a `bpchar` column is planned by the general join
  planner, which resolves `bpchareq` (or `texteq` over the `rtrim1` cast).
  Fixes RP-1582 (tests/backlog/test_rp_found_rp1341.py::test_merge_updates_a_row_matched_without_its_blanks),
  with tests/backlog/test_rp_found_rp1341.py::test_a_join_on_bpchar_columns_ignores_their_blanks.
