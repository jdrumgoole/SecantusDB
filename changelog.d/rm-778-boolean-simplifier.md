### Rust MongoDB server: `explain` simplifies a filter by mongod's own steps

The Boolean simplifier behind `parsedQuery` was fitted to measurements and
differed from mongod 8.2.11 on about 0.3 percent of random filters, and 0.7
percent with nested `$nor`. It now follows mongod's algorithm.

#### Fixed

- The filter is expanded once, not simplified at every node. Absorption,
  Quine-McCluskey and Petrick's method then run once over the whole result.
- The sizes that decide whether the result is kept are counted as mongod
  counts them, and a filter of 64 distinct predicates is left alone (63 is
  the most mongod simplifies). Over 20,000 random filters, the one that
  differs is one mongod itself answers both ways.
  Fixes RM-778 (tests/backlog/test_rm_found_2026_11_24_rm774.py::test_a_random_tree_is_simplified_as_mongod_does).
