### ANALYZE keeps PostgreSQL's tied most common elements

Where the cut at 1,000 most common elements of an array column fell among
elements of one frequency, the Rust PostgreSQL server kept the least ones;
PostgreSQL keeps the ones its elements' hash table and `qsort` leave first.

#### Fixed

- `compute_array_stats`' element table is now kept as PostgreSQL's dynahash
  keeps it -- the element type's own hash function, `init_htab`'s bucket
  count, bucket splits as entries are added, chain order -- and the sort by
  frequency is PostgreSQL's `qsort`, so `most_common_elems` and the
  estimates read from it match PostgreSQL 15. An element type whose hash is
  not modelled keeps ordering ties by element.

Fixes RP-1518 (tests/backlog/test_rp_1514.py::test_tied_elements_past_the_mcelem_cutoff_are_postgresqls)
