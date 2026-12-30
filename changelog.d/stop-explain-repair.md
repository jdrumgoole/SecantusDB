### A connection limit, a prompt stop, and a repair that fits in memory

`secantusd-mdb` had no connection limit of its own, took 20 seconds to stop
and exited with an error when a client had stopped reading its replies, and
held a whole collection in memory while `--repair` rebuilt its `_id` index.
Measured against mongod 8.2.12.

#### Added

- `--maxConns` (`[server] max_conns`), with mongod's bounds, messages and
  default: 80% of half the open-file limit, or of one connection for each
  64 KiB of memory if that is less. A connection over it is closed unanswered.
  `serverStatus().connections` reports `available`, which was always 0, and
  `rejected`.

#### Fixed

- Stopping the server closes every connection first. Ten clients that did not
  read their replies held it for 20 seconds, and the store was then left
  without its closing checkpoint; it now stops in under a second.
- `--repair` rebuilds the `_id` index a chunk at a time: 661 MB at its peak
  for 100,000 documents of 300 fields, where it took 4,690 MB.
- `explain` with `executionStats` of a `$lookup` inside a `$lookup` honours
  `maxTimeMS` and `killOp`. It ran to its end whatever the limit.
- `dbCheck`'s health log buffer is bounded. A check that logs faster than the
  log is written now writes records itself; none is dropped.
