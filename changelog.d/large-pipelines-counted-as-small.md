### A pipeline too large to hold is counted as a small one is

The Rust MongoDB server streams an aggregation whose input outgrows memory. Such a pipeline now
moves `serverStatus`'s plan-cache counters and `$indexStats` as the same pipeline over a few
documents does, and as mongod 8.2 moves them.

#### Fixed

- `secantusd-mdb`: a `$setWindowFields` at the front of a pipeline counts the plan its sort is read
  by: a miss in the plan cache, and a use of the index that gives the order.
- `secantusd-mdb`: each search a `$graphLookup` makes counts a use of the index it reads.
- `secantusd-mdb`: each query of a `$lookup` counts what it finds in the plan cache when the
  pipeline streams.
