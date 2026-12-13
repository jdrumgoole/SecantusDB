### A time-series aggregate counts its interrupt checks for the slot-based engine's shapes

An aggregate over a time-series collection now prints `numInterruptChecks` as `mongod` 8.2.11 does for a `$match` beside an inclusion or computed `$project`, a `$count` behind a `$match`, a `$group` behind a `$group`, row-by-row and block-processed `$group`s with the stages behind them, a hint of the default index, and a `$match` on the meta field or an indexed field, under a collation too.

#### Fixed

- A `$match` ahead of a computed `$project` over a time-series collection printed a wrong count; it now matches `mongod`. A `$match` on the meta field under a collation printed one check too few; it now matches. Partly fixes RM-1101 (`tests/backlog/test_rm_1101_aggregate_checks.py`, the `backlog_fixed` tests).
