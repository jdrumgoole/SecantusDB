### A backward natural scan, an index on a path and string bounds explain and run as mongod's SBE plans

The Rust MongoDB server now explains and runs three more `find` shapes as
mongod 8.2.11's slot-based plans, each measured against it.

#### Added

- A `$natural: -1` hint or sort reads the collection backward: the plan of
  the forward scan with its `COLLSCAN` `backward` and the `scan` stage's
  first flag `false`, under a filter, a skip, a limit, a projection or a
  sort (RM-543, tests/backlog/test_rm_found_2026_11_10_rm418.py).
- A `find` fetching through an index on a path, alone or in a compound key,
  is the `nlj` of an `ixseek` and a `seek` as an index on a top-level field
  is (RM-543, tests/backlog/test_rm_found_2026_11_10_rm418.py).

#### Fixed

- An `ixscan_generic` prints a plain index's string bound as
  `CollationKey(0x<hex bytes>)`, the empty string as `CollationKey(0x)`,
  not the quoted string (RM-543,
  tests/backlog/test_rm_found_2026_11_10_rm418.py).

#### Changed

- The shapes of RM-543 mongod runs in SBE and this server does not yet
  build are filed with gap tests: RM-10074 to RM-10080
  (tests/backlog/test_rm_sbe_find_shapes_2026_12_18.py).
