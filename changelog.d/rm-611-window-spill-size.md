### A window stage's spill takes mongod's size on disk

A `$setWindowFields` that spills now reports the size mongod 8.2 reports for
its spill table. Both servers run the same WiredTiger 12.0 spill engine, so
the remaining difference was how the stage used its table. mongod empties the
table at each new partition and measures it once more when the stage ends,
by when the engine may have written pages out. This server kept every
partition's records in the table and measured it only after the last spill.

#### Fixed

- `secantus-core` (`$setWindowFields`): the spill table is truncated at each
  new partition and its record ids start over, as mongod's
  `PartitionIterator::resetCache` clears its `SpillableDeque`. The table is
  measured again as the stage ends, and `spilledDataStorageSize` keeps the
  larger size, as `SpillableDeque::finalize` and
  `SpillingStats::updateSpilledDataStorageSize` do.
- `secantus-storage`: a spill table can be truncated, from the least record
  id to the greatest in one transaction, as mongod's
  `WiredTigerRecordStore::wtTruncate` does.
- Fixes RM-611
  (`tests/backlog/test_rm_found_2026_11_13_rm325.py::test_a_window_spill_the_engine_writes_out_is_mongods_size`):
  a 28 MB spill's table now measures 73728 bytes, mongod 8.2.11's answer,
  where it measured 4096.
