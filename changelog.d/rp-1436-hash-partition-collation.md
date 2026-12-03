### A hash partition key hashes under its nondeterministic collation, into PostgreSQL's partition

`secantusd-pg` now routes a row of a table `PARTITION BY HASH` over a key
with a nondeterministic ICU collation to the partition PostgreSQL 15 puts
it in. Values the collation calls equal now share a partition.

#### Fixed

- A hash partition key under a nondeterministic collation hashed the
  text's own bytes, so `'a'` and `'A'` under a case-insensitive collation
  could land in two partitions. It now hashes what PostgreSQL's
  `hashtextextended` / `hashbpcharextended` hash: ICU4C's
  `ucol_getSortKey` bytes with their terminating NUL. ICU4X's sort key
  carries the same weights in a different layout (each level after the
  primary keeps its closing `01`, with no terminator), and it is now
  rewritten into ICU4C's. The bytes were checked against ICU4C 79 at every
  strength, with `ka-shifted` and with `kc`. A `char(n)` key is keyed with
  its padding, as PostgreSQL 15 keys it under such a collation. Characters
  whose collation data differs between ICU versions (some emoji, `ß` at
  the tertiary level) can still hash differently, as they do between two
  PostgreSQL builds on different ICU versions.
- An ICU collation's `kc` keyword (the case level) was ignored, so under
  `und-u-ks-level1-kc-true` `'a'` and `'A'` compared equal. It now tells
  case apart and still ignores accents.
- Under a locale collation, an untyped literal compared with a `char(n)`
  kept its trailing blanks, so `k = 'R  '` was false for a `char(3)` `'r'`
  under a case-insensitive collation. PostgreSQL resolves the literal to
  `bpchar` and compares without the blanks, in `IN` lists too; the server
  now does the same.
- Fixes RP-1436 (`tests/backlog/test_rp_found_rp1228.py::test_a_hash_key_hashes_under_its_collation`,
  `test_a_collated_hash_key_lands_where_postgresql_puts_it`).
- Fixes RP-1831 (`tests/backlog/test_rp_found_rp1228.py::test_an_icu_case_level_tells_case_apart`).
- Fixes RP-1832 (`tests/backlog/test_rp_found_rp1228.py::test_a_literal_against_a_char_n_drops_its_blanks`).
