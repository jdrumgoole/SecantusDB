### secantusd-mdb: a skip and a limit too large to add up

A `skip` and a `limit`, or two `$skip` stages, whose sum is more than a 64-bit
integer holds were added all the same. Two `$skip`s of 2^62 then returned every
document instead of none, and a sorted read of a time-series collection with a
limit of 2^63 - 1 behind a skip was refused.

#### Fixed

- Pipelines, `find` and `count` with a `skip` and a `limit` of any size return
  what `mongod` 8.2 returns, on collections, views and time-series collections.
- `explain` shows two such stages apart, as `mongod` does.
