### Rust MongoDB server: a change stream shows a time-series collection's DDL as mongod does

A database or cluster change stream no longer shows the events of a
time-series collection's buckets (`system.buckets.<name>`), and the
`create` of a time-series collection carries `nsType: "timeseries"`, as on
mongod 8.2.11.

#### Fixed

- With `showExpandedEvents`, creating, writing and dropping a time-series
  collection shows only its `create` (described by its view definition) and
  its `drop`; without it, no event. The buckets' `create`,
  `createIndexes`, inserts, `modify` and `drop` no longer appear.

Fixes RM-891 (tests/backlog/test_rm_740_timeseries_ddl_log.py::test_a_time_series_collections_ddl_shows_mongods_change_events)
