### The Rust PG server estimates a blank-keeping bpchar column's clauses

An unsized `bpchar` column keeps its trailing blanks, so the Rust PostgreSQL
server compares it per row; PostgreSQL estimates the same clause from the
column's statistics. EXPLAIN now prices it that way, where it printed an
unpriced plan.

#### Fixed

- `d >= 'x19'` over a `d bpchar` is estimated from the column's statistics,
  `(cost=0.00..36.00 rows=981 width=4)` as on PostgreSQL 15.20, and so are an IN
  list, a LIKE and a range over it. Fixes RP-1588
  (`tests/backlog/test_rp_found_rp1313.py::test_a_range_on_an_unsized_bpchar_is_priced`).
- A LIKE or regex match of a `char(n)` column is estimated by `patternsel`, and
  a comparison over an indexed unsized `bpchar` column or an unsized `bpchar`
  PRIMARY KEY chooses between the index and a sequential scan by cost, as
  PostgreSQL does
  (`test_a_bpchar_clause_run_per_row_is_estimated_from_its_column`).
