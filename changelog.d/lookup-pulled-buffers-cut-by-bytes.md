### A `$lookup`'s pulled buffers are cut by what the results weigh

The cursor stage behind a slot-based `$lookup` loads its buffers until they
hold 4 MB, adding up the in-memory size mongod gives each result document
(`Document::getApproximateSize()`), not its BSON size, so a result holding a
joined array of a few hundred documents fills a buffer of 64 long before 64
results. This server cut its buffers by count alone: over 200 results with
300 joined documents each mongod 8.2.11 counted 13 interrupt checks on the
`aggregate` and 6 on the `getMore`, this server 13 and 4. The weight is now
ported from r8.2.11's `Document` and `Value` (the Linux x86-64 sizes: a
`DocumentStorage` of 96 bytes, a joined document held as a `Document` over
its BSON, the cache's power-of-two growth), and matches mongod's counts over
joined arrays of 20 to 1,500 documents, including where the `getMore` first
moves (between 282 and 286).

The RM-219 test of the diagnostic archive's parameter changes runs the
reference again, up to five times, when a delta names a parameter the test
did not change, and fails with the whole reference otherwise.

#### Fixed

- A `$lookup`'s pulled buffers are cut by the results' approximate size
  (Fixes RM-1101 in part,
  tests/backlog/test_rm_1101_aggregate_checks.py::test_a_lookup_whose_joined_arrays_fill_the_pulled_buffers_by_their_bytes).
