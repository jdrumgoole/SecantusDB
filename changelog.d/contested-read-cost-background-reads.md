### The RM-610 read-cost test no longer counts another thread's reads

The test that holds a contested `explain` to a flat cost counts the storage
engine's cursor reads, which are the whole server's. Both servers read in
the background while idle (mongod 8.2.11 too), and three runs at 100,000
documents could all carry one of those reads (CI run 46623998385: 3,520
against 3,519). It now takes the fewest of fifteen runs at each size.

#### Fixed

- `tests/backlog/test_rm_found_2026_11_13_contested_reads.py::test_a_contested_read_costs_what_it_returns`
  measures the explain's own reads (RM-610).
