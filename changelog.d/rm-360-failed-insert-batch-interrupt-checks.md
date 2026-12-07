### A failed insert batch's line counts its interrupt checks

When a batch of several documents fails, mongod inserts it again a document
at a time, and its slow-query line counts an interrupt check for each lock
those rounds take. The Rust MongoDB server has taken the same rounds since
RM-357, but its line still printed no `numInterruptChecks` for such an
insert. It now prints the count, which matches mongod 8.2.11 for ordered and
unordered batches failing at any position.

#### Fixed

- `insert` lines for a batch with a failing document carry mongod's
  `numInterruptChecks` (ten shapes in
  `tests/mongod_live/test_interrupt_checks.py`).

Trims RM-360 (tests/backlog/test_rm_355_364.py::test_every_line_counts_its_interrupt_checks)
